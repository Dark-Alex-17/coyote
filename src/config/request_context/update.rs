use super::{RequestContext, configured_mcp_server_ids, is_configured_mcp_server};
use crate::client::{Model, ModelType};
use crate::config::mcp_tool_policy::expand_mcp_server_alias;
use crate::config::skill_registry::AgentToolGate;
use crate::config::{AppConfig, RoleLike, paths};
use crate::function::todo::TodoAccess;
use crate::utils::AbortSignal;
use anyhow::{Context, Result, bail};
use indexmap::IndexMap;
use std::sync::Arc;

impl RequestContext {
    pub fn rag_sources(&self) -> Result<String> {
        match self.rag.as_ref() {
            Some(rag) => match rag.get_last_sources() {
                Some(v) => Ok(v),
                None => bail!("No sources"),
            },
            None => bail!("No RAG"),
        }
    }

    pub async fn update(&mut self, data: &str, abort_signal: AbortSignal) -> Result<()> {
        const SET_USAGE: &str = "Usage: .set <key> <value>. If value is null, unset key.";
        const MCP_TOOLS_USAGE: &str = "Usage: .set mcp_tools.<server> <patterns> to set patterns, .set mcp_tools.<server> null to remove an entry, or .set mcp_tools null to clear this layer's map";
        let (key, raw_value) = match data.split_once(char::is_whitespace) {
            Some((k, v)) => (k, v.trim()),
            None => bail!("{}", self.render_hints(SET_USAGE)),
        };

        if raw_value.is_empty() {
            bail!("{}", self.render_hints(SET_USAGE));
        }

        let value = match key {
            "continuation_prompt" | "skill_instructions" => raw_value,
            _ => {
                if raw_value.contains(char::is_whitespace) {
                    bail!("{}", self.render_hints(SET_USAGE));
                }
                raw_value
            }
        };
        match key {
            "temperature" => {
                let value = super::super::parse_value(value)?;
                if !self.set_temperature_on_role_like(value) {
                    self.update_app_config(|app| app.temperature = value);
                }
            }
            "top_p" => {
                let value = super::super::parse_value(value)?;
                if !self.set_top_p_on_role_like(value) {
                    self.update_app_config(|app| app.top_p = value);
                }
            }
            "reasoning_effort" => {
                let value: Option<String> = super::super::parse_value(value)?;
                if let Some(ref level) = value {
                    let levels = self.current_model().reasoning_levels();
                    if levels.is_empty() {
                        bail!("The current model does not support reasoning effort configuration");
                    }
                    if !levels.iter().any(|l| l == level) {
                        bail!(
                            "Invalid reasoning effort '{level}'. Supported levels for this model: {}",
                            levels.join(", ")
                        );
                    }
                }
                if !self.set_reasoning_effort_on_role_like(value.clone()) {
                    self.update_app_config(|app| app.reasoning_effort = value);
                }
            }
            "enabled_tools" => {
                if self.agent.as_ref().is_some_and(|a| a.is_graph()) {
                    bail!(
                        "Graph agents define tools per-node via `tools:` in graph.yaml; agent-level enabled_tools has no effect"
                    );
                }
                let raw: Option<String> = super::super::parse_value(value)?;
                let parsed: Option<Vec<String>> = raw.map(|s| super::super::csv_to_vec(&s));
                if !self.set_enabled_tools_on_role_like(parsed.clone()) {
                    self.update_app_config(|app| app.enabled_tools = parsed.clone());
                }
            }
            "enabled_skills" => {
                let raw: Option<String> = super::super::parse_value(value)?;
                let parsed: Option<Vec<String>> = raw.map(|s| super::super::csv_to_vec(&s));
                if let Some(names) = parsed.as_ref() {
                    let visible = self.app.config.visible_skills.as_deref();
                    for name in names {
                        paths::validate_skill_name(name)?;
                        match visible {
                            Some(vs) => {
                                if !vs.iter().any(|s| s == name) {
                                    bail!(
                                        "skill '{name}' is not in the global 'visible_skills' allow-list"
                                    );
                                }
                            }
                            None => {
                                if !paths::has_skill(name) {
                                    bail!("skill '{name}' is not installed");
                                }
                            }
                        }
                    }
                }
                self.update_app_config(|app| app.enabled_skills = parsed.clone());
            }
            "enabled_macros" => {
                let raw: Option<String> = super::super::parse_value(value)?;
                let parsed: Option<Vec<String>> = raw.map(|s| super::super::csv_to_vec(&s));
                if let Some(names) = parsed.as_ref() {
                    let policy = self.macro_policy();
                    for name in names {
                        if !policy
                            .macros
                            .iter()
                            .any(|m| m.source.is_some() && &m.name == name)
                        {
                            bail!("macro '{name}' is not installed");
                        }
                    }
                }
                self.update_app_config(|app| app.enabled_macros = parsed.clone());
            }
            "skills_enabled" => {
                let value: Option<bool> = super::super::parse_value(value)?;
                if let Some(session) = self.session.as_mut() {
                    session.set_skills_enabled(value);
                } else {
                    self.update_app_config(|app| app.skills_enabled = value.unwrap_or(true));
                }
                self.refresh_tool_scope(abort_signal.clone()).await?;
            }
            "enabled_mcp_servers" => {
                if self.agent_accepting_mcp_additions().is_some() {
                    bail!(
                        "Under an agent, add or remove MCP servers for now with `{}` or `{}`; \
                         the agent's own servers come from its config, edit it with `{}`.",
                        self.render_hints(".mcp enable"),
                        self.render_hints(".mcp disable"),
                        self.render_hints(".edit agent-config")
                    );
                }
                if self.session.is_none()
                    && let Some(agent) = &self.agent
                {
                    bail!(
                        "The MCP servers of agent '{}' come from its config; edit them with `{}` instead.",
                        agent.name(),
                        self.render_hints(".edit agent-config")
                    );
                }
                let raw: Option<String> = super::super::parse_value(value)?;
                let parsed: Option<Vec<String>> = raw.map(|s| super::super::csv_to_vec(&s));
                if let Some(servers) = parsed.as_ref() {
                    let Some(mcp_config) = &self.app.mcp_config else {
                        bail!(
                            "No MCP servers are configured. Please configure MCP servers first before setting 'enabled_mcp_servers'."
                        );
                    };
                    if configured_mcp_server_ids(mcp_config).is_empty() {
                        bail!(
                            "No MCP servers are configured. Please configure MCP servers first before setting 'enabled_mcp_servers'."
                        );
                    }

                    if !servers.iter().all(|s| {
                        let server = s.trim();
                        server == "all" || is_configured_mcp_server(mcp_config, server)
                    }) {
                        bail!(
                            "Some of the specified MCP servers in 'enabled_mcp_servers' are not fully configured. Please check your MCP server configuration."
                        );
                    }
                }
                if !self.set_enabled_mcp_servers_on_role_like(parsed.clone()) {
                    self.update_app_config(|app| app.enabled_mcp_servers = parsed.clone());
                }
                if self.app.config.mcp_server_support {
                    let app = Arc::clone(&self.app.config);
                    self.bootstrap_tools(app.as_ref(), true, abort_signal.clone())
                        .await?;
                }
            }
            k if k.starts_with("mcp_tools.") => {
                if self.agent.as_ref().is_some_and(|a| a.is_graph()) {
                    bail!(
                        "Graph agents define MCP tool filters per-node via 'mcp_tools:' in graph.yaml"
                    );
                }
                let server = k.strip_prefix("mcp_tools.").expect("guarded by match arm");
                if server.is_empty() {
                    bail!("{}", self.render_hints(MCP_TOOLS_USAGE));
                }
                let is_configured = self
                    .app
                    .mcp_config
                    .as_ref()
                    .is_some_and(|c| is_configured_mcp_server(c, server));
                let is_alias = self.app.config.mapping_mcp_servers.contains_key(server);
                if !is_configured && !is_alias {
                    bail!(
                        "MCP server '{server}' is not configured. Run `{}` to see what's available",
                        self.render_hints(".list mcp-servers")
                    );
                }
                if let Some(agent) = self.agent_accepting_mcp_additions()
                    && AgentToolGate::new(agent, &self.app.config).allows_mcp_entry(server)
                {
                    bail!(
                        "MCP server '{server}' and its tool filters come from the config of agent '{}'; \
                         edit them there with `{}` instead.",
                        agent.name(),
                        self.render_hints(".edit agent-config")
                    );
                }
                let enabled: Option<Vec<String>> = if self.agent_accepting_mcp_additions().is_some()
                {
                    Some(self.user_mcp_additions())
                } else if let Some(session) = &self.session {
                    session.enabled_mcp_servers()
                } else if let Some(role) = &self.role {
                    role.enabled_mcp_servers()
                } else {
                    self.app.config.enabled_mcp_servers.clone()
                };
                let is_enabled = self.skill_mcp_servers().contains(server)
                    || matches!(&enabled, Some(list) if list.iter().any(|s| s.trim() == "all") || self.mcp_list_covers(list, server));
                if !is_enabled {
                    bail!(
                        "MCP server '{server}' is not enabled in this context. Run `{}` to see what's available",
                        self.render_hints(".list mcp-servers")
                    );
                }

                let raw: Option<String> = super::super::parse_value(value)?;
                let patterns: Option<Vec<String>> = raw.map(|s| super::super::csv_to_vec(&s));

                let current: Option<IndexMap<String, Vec<String>>> =
                    if let Some(session) = &self.session {
                        session.mcp_tools()
                    } else if let Some(agent) = &self.agent {
                        agent.mcp_tools()
                    } else if let Some(role) = &self.role {
                        role.mcp_tools()
                    } else {
                        self.app.config.mcp_tools.clone()
                    };
                let mut map = current.unwrap_or_default();
                match &patterns {
                    Some(list) => {
                        map.insert(server.to_string(), list.clone());
                    }
                    None => {
                        map.shift_remove(server);
                    }
                }
                let new = (!map.is_empty()).then_some(map);
                if !self.set_mcp_tools_on_role_like(new.clone()) {
                    self.update_app_config(|app| app.mcp_tools = new.clone());
                }
                self.refresh_mcp_tool_filters();

                if let Some(set_patterns) = &patterns {
                    let ids: Vec<String> = if is_configured {
                        vec![server.to_string()]
                    } else {
                        expand_mcp_server_alias(&self.app.config.mapping_mcp_servers, server)
                    };
                    for id in ids {
                        let Some(handle) = self.tool_scope.mcp_runtime.servers.get(&id).cloned()
                        else {
                            continue;
                        };
                        let Ok(tools) = handle.list_all_tools().await else {
                            continue;
                        };
                        let Some(filter) = self.tool_scope.mcp_runtime.tool_filters.get(&id) else {
                            continue;
                        };
                        let advertised: Vec<String> =
                            tools.iter().map(|tool| tool.name.to_string()).collect();
                        for (_, pattern) in filter.dead_context_patterns(&advertised) {
                            if set_patterns.iter().any(|p| p == pattern) {
                                println!(
                                    "Note: pattern '{pattern}' matches no allowed tools on '{server}'."
                                );
                            }
                        }
                    }
                }
            }
            "mcp_tools" => {
                let raw: Option<String> = super::super::parse_value(value)?;
                if raw.is_some() {
                    bail!("{}", self.render_hints(MCP_TOOLS_USAGE));
                }
                if self.agent.as_ref().is_some_and(|a| a.is_graph()) {
                    bail!(
                        "Graph agents define MCP tool filters per-node via 'mcp_tools:' in graph.yaml"
                    );
                }
                if let Some(agent) = self.agent_accepting_mcp_additions() {
                    bail!(
                        "The MCP servers of agent '{}' and their tool filters come from its config; \
                         edit them with `{}` instead. For a server you added, use `{}`.",
                        agent.name(),
                        self.render_hints(".edit agent-config"),
                        self.render_hints(".set mcp_tools.<server>")
                    );
                }
                if !self.set_mcp_tools_on_role_like(None) {
                    self.update_app_config(|app| app.mcp_tools = None);
                }
                self.refresh_mcp_tool_filters();
            }
            "max_output_tokens" => {
                let value = super::super::parse_value(value)?;
                if !self.set_max_output_tokens_on_role_like(value) {
                    self.model.set_max_tokens(value, true);
                }
            }
            "save_session" => {
                let value = super::super::parse_value(value)?;
                if !self.set_save_session_on_session(value) {
                    self.update_app_config(|app| app.save_session = value);
                }
            }
            "compression_threshold" => {
                let value = super::super::parse_value(value)?;
                if !self.set_compression_threshold_on_session(value) {
                    self.update_app_config(|app| {
                        app.compression_threshold = value.unwrap_or_default();
                    });
                }
            }
            "compression_keep_last" => {
                let value = super::super::parse_value(value)?;
                if !self.set_compression_keep_last_on_session(value) {
                    self.update_app_config(|app| {
                        app.compression_keep_last = value.unwrap_or_default();
                    });
                }
            }
            "rag_reranker_model" => {
                let value = super::super::parse_value(value)?;
                let app = Arc::clone(&self.app.config);
                if !self.set_rag_reranker_model(app.as_ref(), value.clone())? {
                    self.update_app_config(|app| app.rag_reranker_model = value);
                }
            }
            "rag_top_k" => {
                let value: usize = value.parse().with_context(|| "Invalid value")?;
                if value == 0 {
                    bail!(
                        "rag_top_k must be >= 1; a top_k of 0 makes every query return no results."
                    );
                }
                if !self.set_rag_top_k(value)? {
                    self.update_app_config(|app| app.rag_top_k = value);
                }
            }
            "dry_run" => {
                let value = value.parse().with_context(|| "Invalid value")?;
                self.update_app_config(|app| app.dry_run = value);
            }
            "function_calling_support" => {
                let value: bool = value.parse().with_context(|| "Invalid value")?;
                if value && self.tool_scope.functions.is_empty() {
                    bail!("Function calling cannot be enabled because no functions are installed.")
                }
                if !value && self.app.mesh.get().is_some() {
                    bail!(
                        "Cannot disable function calling: the mesh is running and sends and receives messages through tools. Run .mesh off first, then .set function_calling_support false."
                    );
                }
                if !value && self.app.config.mesh.enabled {
                    bail!(
                        "Cannot disable function calling: mesh.enabled is true and the mesh needs function calling. Run .mesh off first (or set mesh.enabled: false in config.yaml for the next start), then .set function_calling_support false."
                    );
                }
                self.update_app_config(|app| app.function_calling_support = value);
            }
            "mcp_server_support" => {
                let value = value.parse().with_context(|| "Invalid value")?;
                self.update_app_config(|app| app.mcp_server_support = value);
                let app = Arc::clone(&self.app.config);
                self.bootstrap_tools(app.as_ref(), value, abort_signal.clone())
                    .await?;
            }
            "stream" => {
                let value = value.parse().with_context(|| "Invalid value")?;
                self.update_app_config(|app| app.stream = value);
            }
            "save" => {
                let value = value.parse().with_context(|| "Invalid value")?;
                self.update_app_config(|app| app.save = value);
            }
            "highlight" => {
                let value = value.parse().with_context(|| "Invalid value")?;
                self.update_app_config(|app| app.highlight = value);
            }
            "raw_markdown" => {
                let value = value.parse().with_context(|| "Invalid value")?;
                self.update_app_config(|app| app.raw_markdown = value);
            }
            "tui_command_hints" => {
                let value = value.parse().with_context(|| "Invalid value")?;
                self.update_app_config(|app| app.tui_command_hints = value);
            }
            "tui_mesh_card_refresh_minutes" => {
                let value = value.parse().with_context(|| "Invalid value")?;
                self.update_app_config(|app| app.tui_mesh_card_refresh_minutes = value);
            }
            "command_prefix" => {
                let value = value.parse()?;
                self.update_app_config(|app| app.command_prefix = value);
            }
            "auto_continue" => {
                let value: bool = value.parse().with_context(|| "Invalid value")?;
                if value && !self.app.config.function_calling_support {
                    bail!(
                        "Cannot enable auto_continue: function calling is disabled. Set 'function_calling_support: true' first."
                    );
                }
                if let Some(session) = self.session.as_mut() {
                    session.set_auto_continue(Some(value));
                } else {
                    self.update_app_config(|app| app.auto_continue = value);
                }
                let should_register = self.agent.is_none() && TodoAccess::of(self).tools.is_ok();
                let already_registered = self.tool_scope.functions.contains("todo__init");

                if should_register && !already_registered {
                    self.tool_scope.functions.append_todo_functions();
                } else if !should_register && already_registered {
                    self.tool_scope.functions.remove_todo_functions();
                }
            }
            "max_auto_continues" => {
                let value: usize = value.parse().with_context(|| "Invalid value")?;
                if let Some(session) = self.session.as_mut() {
                    session.set_max_auto_continues(Some(value));
                } else {
                    self.update_app_config(|app| app.max_auto_continues = value);
                }
            }
            "inject_todo_instructions" => {
                let value: bool = value.parse().with_context(|| "Invalid value")?;
                if let Some(session) = self.session.as_mut() {
                    session.set_inject_todo_instructions(Some(value));
                } else {
                    self.update_app_config(|app| app.inject_todo_instructions = value);
                }
            }
            "continuation_prompt" => {
                let value: Option<String> = super::super::parse_value(value)?;
                if let Some(session) = self.session.as_mut() {
                    session.set_continuation_prompt(value);
                } else {
                    self.update_app_config(|app| app.continuation_prompt = value);
                }
            }
            "inject_skill_instructions" => {
                let value: bool = value.parse().with_context(|| "Invalid value")?;
                if let Some(session) = self.session.as_mut() {
                    session.set_inject_skill_instructions(Some(value));
                } else {
                    self.update_app_config(|app| app.inject_skill_instructions = value);
                }
            }
            "skill_instructions" => {
                let value: Option<String> = super::super::parse_value(value)?;
                if let Some(session) = self.session.as_mut() {
                    session.set_skill_instructions(value);
                } else {
                    self.update_app_config(|app| app.skill_instructions = value);
                }
            }
            "memory" => {
                let value: bool = value.parse().with_context(|| "Invalid value")?;

                if let Some(session) = self.session.as_mut() {
                    session.set_memory(Some(value));
                } else {
                    self.update_app_config(|app| app.memory = Some(value));
                }

                let should_register = self.should_register_memory_tools();
                let already_registered = self.tool_scope.functions.contains("memory__read");

                if should_register && !already_registered {
                    self.tool_scope.functions.append_memory_functions();
                } else if !should_register && already_registered {
                    self.tool_scope.functions.remove_memory_functions();
                }
            }
            _ => bail!("Unknown key '{key}'"),
        }
        Ok(())
    }

    /// Returns `Ok(true)` if the active RAG was mutated, `Ok(false)` if
    /// no RAG is active (caller should fall back to the `AppConfig` default).
    pub fn set_rag_reranker_model(
        &mut self,
        app: &AppConfig,
        value: Option<String>,
    ) -> Result<bool> {
        if let Some(id) = &value {
            Model::retrieve_model(app, id, ModelType::Reranker)?;
        }
        match &self.rag {
            Some(_) => {
                let mut rag = self.rag.as_ref().expect("checked above").as_ref().clone();
                rag.set_reranker_model(value)?;
                self.rag = Some(Arc::new(rag));
                Ok(true)
            }
            None => Ok(false),
        }
    }

    pub fn set_rag_top_k(&mut self, value: usize) -> Result<bool> {
        match &self.rag {
            Some(_) => {
                let mut rag = self.rag.as_ref().expect("checked above").as_ref().clone();
                rag.set_top_k(value)?;
                self.rag = Some(Arc::new(rag));
                Ok(true)
            }
            None => Ok(false),
        }
    }
}

#[cfg(test)]
mod tests;
