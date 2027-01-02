use super::{McpTogglePlan, RequestContext, configured_mcp_server_ids};
use crate::client::{ModelType, list_models};
use crate::config::bundles::installed_bundle_names;
use crate::config::install_remote::DEFAULT_GIT_HOST;
use crate::config::macros::Macro;
use crate::config::session::{AUTONAME_LABEL_PREFIX, labeled_session_names, session_scope_dirs};
use crate::config::skill::Skill;
use crate::config::tool_scope::sanitize_display_text;
use crate::config::{
    AssetCategory, CommandPrefix, InstallFilter, MacroState, RoleLike, list_agents_for_humans,
    paths,
};
use crate::graph;
use crate::utils::fuzzy_filter;
use std::collections::HashSet;

fn complete_skills_with_descriptions(names: Vec<String>) -> Vec<(String, Option<String>)> {
    names
        .into_iter()
        .map(|name| {
            let description = Skill::load(&name)
                .ok()
                .map(|s| s.description().to_string())
                .filter(|d| !d.is_empty());
            (name, description)
        })
        .collect()
}

pub(super) const SET_COMPLETION_KEYS: [&str; 31] = [
    "auto_continue",
    "command_prefix",
    "continuation_prompt",
    "temperature",
    "top_p",
    "enabled_macros",
    "enabled_skills",
    "enabled_tools",
    "enabled_mcp_servers",
    "inject_todo_instructions",
    "inject_skill_instructions",
    "skill_instructions",
    "max_auto_continues",
    "mcp_tools",
    "memory",
    "save_session",
    "compression_threshold",
    "compression_keep_last",
    "rag_reranker_model",
    "rag_top_k",
    "max_output_tokens",
    "dry_run",
    "function_calling_support",
    "mcp_server_support",
    "skills_enabled",
    "stream",
    "save",
    "highlight",
    "raw_markdown",
    "tui_command_hints",
    "tui_mesh_card_refresh_minutes",
];

impl RequestContext {
    /// Completion rows for a command's arguments: the value, its
    /// description, and a kind (`session` or `variable`) on the rows
    /// offered after `.agent <name> `, where sessions and variables
    /// share a list; other rows have none.
    pub fn repl_complete(
        &self,
        cmd: &str,
        args: &[&str],
        _line: &str,
    ) -> Vec<(String, Option<String>, Option<&'static str>)> {
        let app = self.app.config.as_ref();
        let filter = args.last().unwrap_or(&"");
        if cmd == ".agent" && args.len() >= 2 {
            let mut values = vec![];
            if args.len() == 2
                && (!graph::agent_has_graph(args[0]) || graph::graph_supports_sessions(args[0]))
            {
                let (workspace_dir, global_dir) = session_scope_dirs(Some(args[0]));
                values.extend(
                    labeled_session_names(&workspace_dir, &global_dir)
                        .into_iter()
                        .map(|(name, scope)| {
                            (
                                sanitize_display_text(&name),
                                Some(scope.to_string()),
                                Some("session"),
                            )
                        }),
                );
            }
            values.extend(super::super::complete_agent_variables(args[0]));
            return fuzzy_filter(values, |v| v.0.as_str(), filter);
        }
        let mut values: Vec<(String, Option<String>)> = vec![];
        if args.len() == 1 {
            values = match cmd {
                ".role" => super::super::map_completion_values(paths::list_roles(true)),
                ".model" => list_models(app, ModelType::Chat)
                    .into_iter()
                    .map(|v| (v.id(), Some(v.description())))
                    .collect(),
                ".session" => {
                    if graph::active_agent_graph_name(self)
                        .is_some_and(|name| !graph::graph_supports_sessions(&name))
                    {
                        vec![]
                    } else if args[0].starts_with(AUTONAME_LABEL_PREFIX) {
                        self.labeled_autoname_sessions()
                    } else {
                        self.labeled_sessions()
                    }
                }
                ".rag" => super::super::map_completion_values(paths::list_rags()),
                ".authenticate" => super::super::map_completion_values(
                    crate::client::oauth::list_oauth_capable_clients(&app.clients),
                ),
                ".agent" => list_agents_for_humans()
                    .into_iter()
                    .map(|listing| {
                        let help = listing.help_option();
                        (listing.name, help)
                    })
                    .collect(),
                ".install" => {
                    let mut names: Vec<String> =
                        AssetCategory::NAMES.iter().map(|s| s.to_string()).collect();
                    names.extend(installed_bundle_names());
                    let mut values = super::super::map_completion_values(names);
                    values.push((
                        "--filter".to_string(),
                        Some("Restrict a remote install to one category".to_string()),
                    ));
                    values.push((
                        "--force".to_string(),
                        Some("Overwrite all conflicts without prompting".to_string()),
                    ));
                    values.push((
                        "--git-host".to_string(),
                        Some("Host the owner/repo shorthand expands against".to_string()),
                    ));
                    values.push((
                        "--help".to_string(),
                        Some(self.render_hints("Show usage for .install").into_owned()),
                    ));
                    values
                }
                ".uninstall" => {
                    let mut values = super::super::map_completion_values(installed_bundle_names());
                    values.push((
                        "--yes".to_string(),
                        Some("Skip the uninstall confirmation".to_string()),
                    ));
                    values.push((
                        "--help".to_string(),
                        Some(self.render_hints("Show usage for .uninstall").into_owned()),
                    ));

                    values
                }
                ".macro" => {
                    let policy = self.macro_policy();
                    let mut values: Vec<(String, Option<String>)> = policy
                        .macros
                        .iter()
                        .filter(|row| {
                            row.source.is_some()
                                && !row.shadowed_by_workspace
                                && row.state.is_invocable()
                        })
                        .map(|row| (row.name.clone(), row.description.clone()))
                        .collect();
                    values.push((
                        "enable ".to_string(),
                        Some("Re-enable a runtime-disabled macro".to_string()),
                    ));
                    values.push((
                        "disable ".to_string(),
                        Some("Disable a macro for the rest of this process".to_string()),
                    ));
                    values
                }
                ".reasoning" => {
                    let levels = self.current_model().reasoning_levels();
                    levels.iter().map(|v| (v.clone(), None)).collect()
                }
                ".starter" => match &self.agent {
                    Some(agent) => agent
                        .conversation_starters()
                        .iter()
                        .enumerate()
                        .map(|(i, v)| ((i + 1).to_string(), Some(v.to_string())))
                        .collect(),
                    None => vec![],
                },
                ".set" => {
                    let mut values: Vec<String> =
                        SET_COMPLETION_KEYS.iter().map(|v| v.to_string()).collect();
                    if !self.current_model().reasoning_levels().is_empty() {
                        values.push("reasoning_effort".to_string());
                    }
                    if let Some(mcp_config) = &self.app.mcp_config {
                        values.extend(
                            mcp_config
                                .mcp_servers
                                .keys()
                                .map(|name| format!("mcp_tools.{name}")),
                        );
                    }
                    values.extend(
                        self.app
                            .config
                            .mapping_mcp_servers
                            .keys()
                            .map(|name| format!("mcp_tools.{name}")),
                    );
                    values.sort_unstable();
                    values.dedup();
                    values
                        .into_iter()
                        .map(|v| (format!("{v} "), None))
                        .collect()
                }
                ".delete" => super::super::map_completion_values(vec![
                    "role",
                    "session",
                    "rag",
                    "macro",
                    "skill",
                    "agent-data",
                ]),
                ".list" => super::super::map_completion_values(vec![
                    "roles",
                    "sessions",
                    "agents",
                    "rags",
                    "macros",
                    "skills",
                    "prompts",
                    "tools",
                    "mcp-servers",
                    "bundles",
                    "todo",
                    "runs",
                ]),
                ".vault" => {
                    let mut values = vec!["add", "get", "update", "delete", "list"];
                    values.sort_unstable();
                    values
                        .into_iter()
                        .map(|v| (format!("{v} "), None))
                        .collect()
                }
                ".client" => super::super::map_completion_values(vec!["add"]),
                ".runs" => crate::repl::runs::completions(args),
                _ => self.macro_variable_completions(cmd, &[]),
            };
        } else if cmd == ".mcp" && args.first() == Some(&"auth") && args.len() == 2 {
            if let Some(mcp_config) = &self.app.mcp_config {
                values = super::super::map_completion_values(
                    mcp_config
                        .mcp_servers
                        .iter()
                        .filter(|(_, spec)| spec.is_remote())
                        .map(|(name, _)| name.clone())
                        .collect(),
                );
            }
        } else if cmd == ".mesh" && args.len() >= 2 {
            values = self.mesh_completion(args);
        } else if cmd == ".runs" && args.len() >= 2 {
            values = crate::repl::runs::completions(args);
        } else if cmd == ".list" && args.first() == Some(&"runs") && args.len() == 2 {
            values = super::super::map_completion_values(crate::runs::completion::group_names());
        } else if cmd == ".info" && args.first() == Some(&"mcp-server") && args.len() == 2 {
            let mut names: Vec<String> = self
                .tool_scope
                .mcp_runtime
                .servers
                .keys()
                .cloned()
                .collect();
            names.sort_unstable();
            values = super::super::map_completion_values(names);
        } else if cmd == ".mcp"
            && (args.first() == Some(&"enable") || args.first() == Some(&"disable"))
            && args.len() == 2
            && self.agent.is_some()
        {
            let candidates: Vec<String> = match self.agent_accepting_mcp_additions() {
                Some(agent) if args.first() == Some(&"enable") => {
                    let mut candidates: Vec<String> = vec![];
                    if let Some(mcp_config) = &self.app.mcp_config {
                        candidates.extend(mcp_config.mcp_servers.keys().cloned());
                    }
                    candidates.extend(self.app.config.mapping_mcp_servers.keys().cloned());
                    candidates.sort_unstable();
                    candidates.dedup();
                    candidates.retain(|v| {
                        matches!(
                            self.plan_agent_mcp_toggle(agent, true, v),
                            Ok(McpTogglePlan::Apply { .. })
                        )
                    });

                    candidates
                }
                Some(_) => {
                    let mut candidates = self.user_mcp_additions();
                    candidates.sort_unstable();
                    candidates
                }
                None => vec![],
            };
            values = super::super::map_completion_values(candidates);
        } else if cmd == ".mcp"
            && (args.first() == Some(&"enable") || args.first() == Some(&"disable"))
            && args.len() == 2
        {
            let current = if let Some(session) = &self.session {
                session.enabled_mcp_servers()
            } else if let Some(role) = &self.role {
                role.enabled_mcp_servers()
            } else {
                self.app.config.enabled_mcp_servers.clone()
            }
            .unwrap_or_default();
            let has_all = current.iter().any(|s| s.trim() == "all");

            let candidates: Vec<String> = if args.first() == Some(&"enable") {
                if has_all {
                    vec![]
                } else {
                    let mut candidates: Vec<String> = vec![];
                    if let Some(mcp_config) = &self.app.mcp_config {
                        candidates.extend(configured_mcp_server_ids(mcp_config));
                    }
                    candidates.extend(self.app.config.mapping_mcp_servers.keys().cloned());
                    candidates.sort_unstable();
                    candidates.dedup();
                    candidates.retain(|v| !self.mcp_list_covers(&current, v));

                    candidates
                }
            } else if has_all {
                self.app
                    .mcp_config
                    .as_ref()
                    .map(configured_mcp_server_ids)
                    .unwrap_or_default()
            } else {
                current
                    .iter()
                    .map(|s| s.trim().to_string())
                    .filter(|s| s != "all" && !s.is_empty())
                    .collect()
            };
            values = super::super::map_completion_values(candidates);
        } else if cmd == ".tool"
            && (args.first() == Some(&"enable") || args.first() == Some(&"disable"))
            && args.len() == 2
        {
            let current = if let Some(session) = &self.session {
                session.enabled_tools()
            } else if let Some(agent) = &self.agent {
                agent.enabled_tools()
            } else if let Some(role) = &self.role {
                role.enabled_tools()
            } else {
                self.app.config.enabled_tools.clone()
            };
            let agent_unfiltered = self.agent.is_some() && current.is_none();
            let current = current.unwrap_or_default();
            let has_all = agent_unfiltered || current.iter().any(|s| s.trim() == "all");

            let candidates: Vec<String> = if args.first() == Some(&"enable") {
                if has_all {
                    vec![]
                } else {
                    let pool = self.concrete_tool_names();
                    let mut candidates = pool.clone();
                    candidates.extend(
                        self.app
                            .config
                            .mapping_tools
                            .iter()
                            .filter(|(_, expansion)| {
                                expansion
                                    .split(',')
                                    .map(str::trim)
                                    .any(|v| pool.iter().any(|p| p.as_str() == v))
                            })
                            .map(|(k, _)| k.clone()),
                    );
                    candidates.sort_unstable();
                    candidates.dedup();
                    candidates.retain(|v| !self.tool_list_covers(&current, v));

                    candidates
                }
            } else if has_all {
                self.concrete_tool_names()
            } else {
                current
                    .iter()
                    .map(|s| s.trim().to_string())
                    .filter(|s| s != "all" && !s.is_empty())
                    .collect()
            };
            values = super::super::map_completion_values(candidates);
        } else if cmd == ".macro"
            && (args.first() == Some(&"enable") || args.first() == Some(&"disable"))
            && args.len() == 2
        {
            let enable = args.first() == Some(&"enable");
            values = self
                .macro_policy()
                .macros
                .into_iter()
                .filter(|row| row.source.is_some() && !row.shadowed_by_workspace)
                .filter(|row| {
                    if enable {
                        row.state == MacroState::DisabledRuntime
                    } else {
                        row.state.is_invocable()
                    }
                })
                .map(|row| (row.name, row.description))
                .collect();
        } else if cmd == ".macro"
            && args.len() >= 2
            && args.first() != Some(&"enable")
            && args.first() != Some(&"disable")
        {
            if let Ok(macro_value) =
                Macro::load(args[0], app.no_workspace_macros, app.command_prefix)
            {
                values = macro_value.variable_completions(&args[1..args.len() - 1]);
            }
        } else if (cmd == ".edit" && args.first() == Some(&"skill") && args.len() == 2)
            || (cmd == ".skill" && args.first() == Some(&"load") && args.len() == 2)
        {
            values = complete_skills_with_descriptions(paths::list_skills());
        } else if cmd == ".skill" && args.first() == Some(&"unload") && args.len() == 2 {
            values = complete_skills_with_descriptions(self.skill_registry.loaded_names());
        } else if cmd == ".install" && args.len() >= 2 {
            let prev = args.get(args.len() - 2).copied().unwrap_or("");
            if prev == "--filter" {
                values = super::super::map_completion_values(
                    InstallFilter::NAMES.iter().map(|s| s.to_string()).collect(),
                );
            } else if prev == "--git-host" {
                values = super::super::map_completion_values(vec![DEFAULT_GIT_HOST.to_string()]);
            } else {
                let has_filter = args.iter().enumerate().any(|(i, a)| {
                    a.starts_with("--filter=") || (*a == "--filter" && i < args.len() - 1)
                });
                let has_force = args.contains(&"--force");
                let has_git_host = args.iter().enumerate().any(|(i, a)| {
                    a.starts_with("--git-host=") || (*a == "--git-host" && i < args.len() - 1)
                });
                let mut available: Vec<&str> = vec![];

                if !has_filter {
                    available.push("--filter");
                }
                if !has_force {
                    available.push("--force");
                }
                if !has_git_host {
                    available.push("--git-host");
                }
                if !args.contains(&"--help") {
                    available.push("--help");
                }

                values = super::super::map_completion_values(available);
            }
        } else if cmd == ".set" && args.len() == 2 {
            let candidates = match args[0] {
                "max_output_tokens" => match self.current_model().max_output_tokens() {
                    Some(v) => vec![v.to_string()],
                    None => vec![],
                },
                "dry_run" => super::super::complete_bool(app.dry_run),
                "stream" => super::super::complete_bool(app.stream),
                "save" => super::super::complete_bool(app.save),
                "function_calling_support" => {
                    super::super::complete_bool(app.function_calling_support)
                }
                "command_prefix" => CommandPrefix::NAMES.map(String::from).to_vec(),
                "enabled_tools" => {
                    let mut prefix = String::new();
                    let mut ignores = HashSet::new();
                    if let Some((v, _)) = args[1].rsplit_once(',') {
                        ignores = v.split(',').collect();
                        prefix = format!("{v},");
                    }
                    let mut values = vec![];
                    if prefix.is_empty() {
                        values.push("all".to_string());
                    }
                    values.extend(
                        self.tool_scope
                            .functions
                            .declarations()
                            .iter()
                            .filter(|v| {
                                !v.name.starts_with("user__")
                                    && !v.name.starts_with("mcp_")
                                    && !v.name.starts_with("todo__")
                                    && !v.name.starts_with("agent__")
                            })
                            .map(|v| v.name.clone()),
                    );
                    values.extend(app.mapping_tools.keys().map(|v| v.to_string()));
                    values
                        .into_iter()
                        .filter(|v| !ignores.contains(v.as_str()))
                        .map(|v| format!("{prefix}{v}"))
                        .collect()
                }
                "mcp_server_support" => super::super::complete_bool(app.mcp_server_support),
                "skills_enabled" => {
                    let current = if let Some(session) = &self.session {
                        session.skills_enabled()
                    } else {
                        Some(app.skills_enabled)
                    };
                    super::super::complete_option_bool(current)
                }
                "enabled_mcp_servers" => {
                    let mut prefix = String::new();
                    let mut ignores = HashSet::new();
                    if let Some((v, _)) = args[1].rsplit_once(',') {
                        ignores = v.split(',').collect();
                        prefix = format!("{v},");
                    }
                    let mut values = vec![];
                    if prefix.is_empty() {
                        values.push("all".to_string());
                    }

                    if let Some(mcp_config) = &self.app.mcp_config {
                        values.extend(configured_mcp_server_ids(mcp_config));
                    }
                    values.extend(app.mapping_mcp_servers.keys().map(|v| v.to_string()));
                    values.sort();
                    values.dedup();
                    values
                        .into_iter()
                        .filter(|v| !ignores.contains(v.as_str()))
                        .map(|v| format!("{prefix}{v}"))
                        .collect()
                }
                "save_session" => {
                    let save_session = if let Some(session) = &self.session {
                        session.resolved_save_session(app.save_session)
                    } else {
                        app.save_session
                    };
                    super::super::complete_option_bool(save_session)
                }
                "rag_reranker_model" => list_models(app, ModelType::Reranker)
                    .iter()
                    .map(|v| v.id())
                    .collect(),
                "highlight" => super::super::complete_bool(app.highlight),
                "raw_markdown" => super::super::complete_bool(app.raw_markdown),
                "tui_command_hints" => super::super::complete_bool(app.tui_command_hints),
                "tui_mesh_card_refresh_minutes" => {
                    vec![app.tui_mesh_card_refresh_minutes.to_string()]
                }
                "auto_continue" => {
                    let config = self.auto_continue_config();
                    super::super::complete_bool(config.enabled)
                }
                "max_auto_continues" => {
                    let config = self.auto_continue_config();
                    vec![config.max_continues.to_string()]
                }
                "inject_todo_instructions" => {
                    let config = self.auto_continue_config();
                    super::super::complete_bool(config.inject_instructions)
                }
                "continuation_prompt" => vec!["null".to_string()],
                "inject_skill_instructions" => {
                    let config = self.skill_instructions_config();
                    super::super::complete_bool(config.inject)
                }
                "skill_instructions" => vec!["null".to_string()],
                "memory" => super::super::complete_bool(self.should_inject_memory()),
                "reasoning_effort" => {
                    let levels = self.current_model().reasoning_levels();
                    levels.to_vec()
                }
                _ => vec![],
            };
            values = candidates.into_iter().map(|v| (v, None)).collect();
        } else if cmd == ".vault" && args.len() == 2 && args[0] != "list" {
            values = self
                .app
                .vault
                .list_secrets(false)
                .unwrap_or_default()
                .into_iter()
                .map(|v| (v, None))
                .collect();
        } else if cmd == ".save" && args.first() == Some(&"session") {
            if !args.contains(&"--workspace") && !args.contains(&"--global") {
                values.push((
                    "--workspace".to_string(),
                    Some(format!(
                        "Save the session under {}/ in the current workspace",
                        paths::workspace_config_dir_name()
                    )),
                ));
                values.push((
                    "--global".to_string(),
                    Some("Save the session under the global config dir".to_string()),
                ));
            }
        } else if args.len() >= 2 {
            values = self.macro_variable_completions(cmd, &args[..args.len() - 1]);
        };
        let values = values
            .into_iter()
            .map(|(value, description)| (value, description, None))
            .collect();
        fuzzy_filter(values, |v| v.0.as_str(), filter)
    }
}

#[cfg(test)]
mod tests;
