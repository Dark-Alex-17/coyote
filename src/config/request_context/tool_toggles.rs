use super::{
    McpTogglePlan, RequestContext, agent_mcp_servers_with, blocked_requested_ids,
    configured_mcp_server_ids, normalized_mcp_additions,
};
use crate::config::session::Session;
use crate::config::skill_registry::AgentToolGate;
use crate::config::{Agent, AppConfig, RoleLike};
use crate::function::FunctionDeclaration;
use crate::function::mesh::MESH_FUNCTION_PREFIX;
use crate::utils::AbortSignal;
use anyhow::{Result, bail};
use indexmap::IndexMap;
use std::sync::Arc;

impl RequestContext {
    pub fn set_temperature_on_role_like(&mut self, value: Option<f64>) -> bool {
        match self.role_like_mut() {
            Some(role_like) => {
                role_like.set_temperature(value);
                true
            }
            None => false,
        }
    }

    pub fn set_top_p_on_role_like(&mut self, value: Option<f64>) -> bool {
        match self.role_like_mut() {
            Some(role_like) => {
                role_like.set_top_p(value);
                true
            }
            None => false,
        }
    }

    pub fn set_reasoning_effort_on_role_like(&mut self, value: Option<String>) -> bool {
        match self.role_like_mut() {
            Some(role_like) => {
                role_like.set_reasoning_effort(value);
                true
            }
            None => false,
        }
    }

    pub fn set_enabled_tools_on_role_like(&mut self, value: Option<Vec<String>>) -> bool {
        match self.role_like_mut() {
            Some(role_like) => {
                role_like.set_enabled_tools(value);
                true
            }
            None => false,
        }
    }

    pub fn set_enabled_mcp_servers_on_role_like(&mut self, value: Option<Vec<String>>) -> bool {
        match self.role_like_mut() {
            Some(role_like) => {
                role_like.set_enabled_mcp_servers(value);
                true
            }
            None => false,
        }
    }

    pub fn set_mcp_tools_on_role_like(
        &mut self,
        value: Option<IndexMap<String, Vec<String>>>,
    ) -> bool {
        match self.role_like_mut() {
            Some(role_like) => {
                role_like.set_mcp_tools(value);
                true
            }
            None => false,
        }
    }

    pub(super) fn concrete_tool_names(&self) -> Vec<String> {
        let declarations: Vec<&FunctionDeclaration> = self
            .tool_scope
            .functions
            .declarations()
            .iter()
            .chain(
                self.agent
                    .iter()
                    .flat_map(|agent| agent.functions().declarations()),
            )
            .collect();
        declarations
            .iter()
            .filter(|v| {
                !v.name.starts_with("user__")
                    && !v.name.starts_with("mcp_")
                    && !v.name.starts_with("todo__")
                    && !v.name.starts_with("agent__")
                    && !v.name.starts_with("memory__")
                    && !v.name.starts_with("skill__")
                    && !v.name.starts_with("rag__")
                    && !v.name.starts_with("job__")
                    && !v.name.starts_with(MESH_FUNCTION_PREFIX)
            })
            .map(|v| v.name.clone())
            .collect()
    }

    pub(super) fn tool_list_covers(&self, list: &[String], name: &str) -> bool {
        for item in list {
            let item = item.trim();
            if item == name {
                return true;
            }

            if let Some(values) = self.app.config.mapping_tools.get(item)
                && values.split(',').any(|v| v.trim() == name)
            {
                return true;
            }
        }

        false
    }

    pub(super) fn mcp_list_covers(&self, list: &[String], name: &str) -> bool {
        for item in list {
            let item = item.trim();
            if item == name {
                return true;
            }

            if let Some(values) = self.app.config.mapping_mcp_servers.get(item)
                && values.split(',').any(|v| v.trim() == name)
            {
                return true;
            }
        }

        false
    }

    /// The agent `.mcp enable` may add servers to: a top-level config agent
    /// with no chat delegate engaged, in the root context. Graph agents,
    /// delegates and spawned children keep only the servers they declare.
    pub(super) fn agent_accepting_mcp_additions(&self) -> Option<&Agent> {
        // A built-in agent's tool set is part of what it is, so the user never
        // adds servers to it or takes them away.
        self.agent.as_ref().filter(|agent| {
            !agent.is_graph()
                && !agent.is_builtin()
                && self.delegate.is_none()
                && self.self_agent_id.is_none()
        })
    }

    /// The servers the user enabled on top of the agent's declaration, from
    /// the session while one is active, otherwise from memory.
    pub(super) fn user_mcp_additions(&self) -> Vec<String> {
        if self.agent_accepting_mcp_additions().is_none() {
            return Vec::new();
        }
        self.stored_mcp_additions()
    }

    pub(super) fn agent_effective_mcp_servers(&self) -> Option<Vec<String>> {
        let agent = self.agent.as_ref()?;
        agent_mcp_servers_with(agent, &self.user_mcp_additions())
    }

    /// The skill gate for the active agent, which also lets through the
    /// servers the user added when the agent accepts additions.
    pub(crate) fn agent_tool_gate<'a>(&'a self, app: &'a AppConfig) -> Option<AgentToolGate<'a>> {
        let agent = self.agent.as_ref()?;
        let gate = AgentToolGate::new(agent, app);
        Some(match self.agent_accepting_mcp_additions() {
            Some(_) => {
                gate.with_extra_mcp_servers(&self.user_mcp_additions(), self.command_prefix())
            }
            None => gate,
        })
    }

    pub(super) fn write_layer_label(&self) -> &'static str {
        if self.session.is_some() {
            "session"
        } else if self.agent.is_some() {
            "agent"
        } else if self.role.is_some() {
            "role"
        } else {
            "global, in-memory"
        }
    }

    /// The enabled-tools list of the layer `.tool` writes to.
    pub(super) fn layer_enabled_tools(&self) -> Option<Vec<String>> {
        if let Some(session) = &self.session {
            session.enabled_tools()
        } else if let Some(agent) = &self.agent {
            agent.enabled_tools()
        } else if let Some(role) = &self.role {
            role.enabled_tools()
        } else {
            self.app.config.enabled_tools.clone()
        }
    }

    /// Why `.tool disable` refuses `name`: `list` turns it on only through
    /// an alias in `mapping_tools`.
    pub(super) fn tool_alias_refusal(&self, list: &[String], name: &str) -> Option<String> {
        let named = list
            .iter()
            .any(|s| matches!(s.trim(), "all") || s.trim() == name);
        (!named && self.tool_list_covers(list, name)).then(|| {
            format!(
                "Tool '{name}' is enabled via an alias in 'mapping_tools'. \
                 Disable the alias instead, or set the list explicitly with `{}`.",
                self.render_hints(".set enabled_tools")
            )
        })
    }

    pub fn toggle_tool(&mut self, action: &str, name: &str) -> Result<()> {
        println!("{}", self.toggle_tool_message(action, name)?);
        Ok(())
    }

    /// Runs `.tool <action> <name>` and gives back what it reports.
    pub(crate) fn toggle_tool_message(&mut self, action: &str, name: &str) -> Result<String> {
        let name = name.trim();
        let enable = match action {
            "enable" => true,
            "disable" => false,
            _ => bail!(
                "Unknown action '{action}'. Usage: {} <enable|disable> <name>",
                self.render_hints(".tool")
            ),
        };

        if self.agent.as_ref().is_some_and(|a| a.is_graph()) {
            bail!(
                "Graph agents define tools per-node via `tools:` in graph.yaml; agent-level enabled_tools has no effect"
            );
        }

        let pool = self.concrete_tool_names();
        let is_alias = self
            .app
            .config
            .mapping_tools
            .get(name)
            .is_some_and(|values| {
                values
                    .split(',')
                    .map(str::trim)
                    .any(|v| pool.iter().any(|p| p.as_str() == v))
            });
        if !pool.iter().any(|v| v == name) && !is_alias {
            bail!(
                "Unknown tool '{name}'. Run `{}` to see what's available",
                self.render_hints(".list tools")
            );
        }

        let current = self.layer_enabled_tools();
        let layer = self.write_layer_label();

        let mut note = None;
        let new_list: Vec<String> = if enable {
            match current {
                Some(list) if list.iter().any(|s| s.trim() == "all") => {
                    return Ok(format!("Tool '{name}' is already enabled ('all' is set)."));
                }
                Some(list) if self.tool_list_covers(&list, name) => {
                    return Ok(format!("Tool '{name}' is already enabled."));
                }
                Some(mut list) => {
                    list.push(name.to_string());
                    list
                }
                None => {
                    if self.agent.is_some() {
                        return Ok(format!(
                            "Tool '{name}' is already enabled (no filter is set; the agent's full tool pool is active)."
                        ));
                    }
                    vec![name.to_string()]
                }
            }
        } else {
            match current {
                None => {
                    if self.agent.is_some() {
                        let mut materialized = pool;
                        materialized.retain(|v| v != name);
                        note = Some(format!(
                            "Note: no filter was set; materialized the agent's pool into {} concrete tools.",
                            materialized.len()
                        ));

                        materialized
                    } else {
                        return Ok(
                            "No tools are enabled in this context; nothing to disable.".to_string()
                        );
                    }
                }
                Some(list) if list.is_empty() => {
                    return Ok(
                        "No tools are enabled in this context; nothing to disable.".to_string()
                    );
                }
                Some(list) if list.iter().any(|s| s.trim() == "all") => {
                    let mut materialized = pool;
                    materialized.retain(|v| v != name);
                    note = Some(format!(
                        "Note: expanded 'all' into {} concrete tools.",
                        materialized.len()
                    ));

                    materialized
                }
                Some(mut list) => {
                    if list.iter().any(|s| s.trim() == name) {
                        list.retain(|s| s.trim() != name);
                        list
                    } else if let Some(refusal) = self.tool_alias_refusal(&list, name) {
                        bail!("{refusal}");
                    } else {
                        return Ok(format!("Tool '{name}' is not enabled; nothing to do."));
                    }
                }
            }
        };

        let new_list = Some(new_list);

        if !self.set_enabled_tools_on_role_like(new_list.clone()) {
            self.update_app_config(|app| app.enabled_tools = new_list.clone());
        }

        let verb = if enable { "Enabled" } else { "Disabled" };
        let done = format!("✓ {verb} tool '{name}' ({layer})."); // debris-exempt: the command's own output glyph
        Ok(match note {
            Some(note) => format!("{note}\n{done}"),
            None => done,
        })
    }

    pub async fn toggle_mcp_server(
        &mut self,
        action: &str,
        name: &str,
        abort_signal: AbortSignal,
    ) -> Result<()> {
        let name = crate::repl::unquote_word(name.trim());
        let enable = match action {
            "enable" => true,
            "disable" => false,
            _ => bail!(
                "Unknown action '{action}'. Usage: {} <enable|disable> <server_name>",
                self.render_hints(".mcp")
            ),
        };

        if let Some(agent) = self.agent.as_ref().filter(|agent| agent.is_builtin()) {
            bail!(
                "Agent '{}' is built in, so its MCP servers cannot be enabled or disabled.",
                agent.name()
            );
        }
        if self.agent.is_some() && self.agent_accepting_mcp_additions().is_none() {
            bail!(
                "User-enabled MCP servers are only available to a top-level agent; this agent's MCP servers come from its config. \
                 Edit it with `{}` instead.",
                self.render_hints(".edit agent-config")
            );
        }
        if enable
            && name == "all"
            && let Some(agent) = self.agent_accepting_mcp_additions()
        {
            bail!(
                "MCP servers can only be added to agent '{}' one at a time; 'all' is not accepted.",
                agent.name()
            );
        }

        let configured_keys: Vec<String> = match &self.app.mcp_config {
            Some(mcp_config) => configured_mcp_server_ids(mcp_config),
            None => vec![],
        };
        if configured_keys.is_empty() {
            bail!("No MCP servers are configured. Please configure MCP servers first.");
        }
        let is_alias = self.app.config.mapping_mcp_servers.contains_key(name);
        // 'all' is never an addition, so disabling it under an agent goes on
        // to the usual nothing-to-do answer.
        let agent_all = name == "all" && self.agent_accepting_mcp_additions().is_some();
        if !configured_keys.iter().any(|v| v == name) && !is_alias && !agent_all {
            bail!(
                "MCP server '{name}' is not configured. Run `{}` to see what's available",
                self.render_hints(".list mcp-servers")
            );
        }
        if enable
            && name != "all"
            && let Some(mcp_config) = &self.app.mcp_config
        {
            let blocked = blocked_requested_ids(&self.app.config, mcp_config, &[name.to_string()]);
            if !blocked.is_empty() {
                let messages: Vec<String> = blocked
                    .iter()
                    .map(|(id, secrets)| self.mcp_missing_secrets_message(id, secrets))
                    .collect();
                bail!("{}", messages.join("\n"));
            }
        }

        if self.agent_accepting_mcp_additions().is_some() {
            for message in self
                .toggle_agent_mcp_server(enable, name, abort_signal)
                .await?
            {
                println!("{message}");
            }
            return Ok(());
        }

        let current: Option<Vec<String>> = if let Some(session) = &self.session {
            session.enabled_mcp_servers()
        } else if let Some(role) = &self.role {
            role.enabled_mcp_servers()
        } else {
            self.app.config.enabled_mcp_servers.clone()
        };
        let layer = self.write_layer_label();

        let new_list: Vec<String> = if enable {
            match current {
                Some(list) if list.iter().any(|s| s.trim() == "all") => {
                    println!("MCP server '{name}' is already enabled ('all' is set).");
                    return Ok(());
                }
                Some(list) if self.mcp_list_covers(&list, name) => {
                    println!("MCP server '{name}' is already enabled.");
                    return Ok(());
                }
                Some(mut list) => {
                    list.push(name.to_string());
                    list
                }
                None => vec![name.to_string()],
            }
        } else {
            match current {
                None => {
                    println!("No MCP servers are enabled in this context; nothing to disable.");
                    return Ok(());
                }
                Some(list) if list.is_empty() => {
                    println!("No MCP servers are enabled in this context; nothing to disable.");
                    return Ok(());
                }
                Some(list) if list.iter().any(|s| s.trim() == "all") => {
                    let mut materialized = configured_keys;
                    materialized.retain(|v| v != name);
                    materialized
                }
                Some(mut list) => {
                    if list.iter().any(|s| s.trim() == name) {
                        list.retain(|s| s.trim() != name);
                        list
                    } else if self.mcp_list_covers(&list, name) {
                        bail!(
                            "MCP server '{name}' is enabled via an alias in 'mapping_mcp_servers'. \
                             Disable the alias instead, or set the list explicitly with `{}`.",
                            self.render_hints(".set enabled_mcp_servers")
                        );
                    } else {
                        println!("MCP server '{name}' is not enabled; nothing to do.");
                        return Ok(());
                    }
                }
            }
        };

        if !enable && self.skill_mcp_servers().contains(name) {
            println!(
                "Note: '{name}' is granted by a loaded skill and will keep running until that skill is unloaded."
            );
        }

        let new_list = Some(new_list);
        if !self.set_enabled_mcp_servers_on_role_like(new_list.clone()) {
            self.update_app_config(|app| app.enabled_mcp_servers = new_list.clone());
        }

        if self.app.config.mcp_server_support {
            let app = Arc::clone(&self.app.config);
            self.bootstrap_tools(app.as_ref(), true, abort_signal)
                .await?;
        }

        let verb = if enable { "Enabled" } else { "Disabled" };
        println!("✓ {verb} MCP server '{name}' ({layer}).");

        Ok(())
    }

    /// `.mcp enable|disable` under a top-level agent: the agent's declared
    /// servers are fixed, so only the user's additions change. Returns the
    /// messages to show the user.
    pub(super) async fn toggle_agent_mcp_server(
        &mut self,
        enable: bool,
        name: &str,
        abort_signal: AbortSignal,
    ) -> Result<Vec<String>> {
        let Some(agent) = self.agent_accepting_mcp_additions() else {
            bail!("No top-level agent is active to add MCP servers to.");
        };
        if !self.app.config.mcp_server_support {
            if enable {
                bail!(
                    "MCP support is disabled, so MCP server '{name}' cannot be enabled.\n\
                     To enable it, set 'mcp_server_support: true', then try again."
                );
            }
            return Ok(vec![format!(
                "MCP support is disabled, so MCP server '{name}' is not running; nothing to do."
            )]);
        }
        let (updated, mut messages) = match self.plan_agent_mcp_toggle(agent, enable, name)? {
            McpTogglePlan::NoOp(notice) => return Ok(vec![notice]),
            McpTogglePlan::Apply { updated, notes } => (updated, notes),
        };
        let agent_name = agent.name().to_string();
        let previous = self.stored_mcp_additions();
        let layer = self.store_mcp_additions(updated);

        let app = Arc::clone(&self.app.config);
        // `bootstrap_tools` reads the stored additions, so the change is
        // stored first and undone when the servers fail to start.
        if let Err(err) = self.bootstrap_tools(app.as_ref(), true, abort_signal).await {
            self.store_mcp_additions(previous);
            return Err(err);
        }

        let verb = if enable { "Enabled" } else { "Disabled" };
        messages.push(format!(
            "✓ {verb} MCP server '{name}' for agent '{agent_name}' ({layer})."
        ));
        Ok(messages)
    }

    pub(super) fn stored_mcp_additions(&self) -> Vec<String> {
        let stored = match &self.session {
            Some(session) => session.mcp_server_additions(),
            None => &self.agent_mcp_additions,
        };
        normalized_mcp_additions(stored)
    }

    /// Returns the label of the layer the additions were written to.
    fn store_mcp_additions(&mut self, additions: Vec<String>) -> &'static str {
        match self.session.as_mut() {
            Some(session) => {
                session.set_mcp_server_additions(additions);
                "session"
            }
            None => {
                self.agent_mcp_additions = additions;
                "agent, in-memory"
            }
        }
    }

    /// Decides a toggle under an agent without changing anything: the notice
    /// for one that changes nothing, the refusal of one that may not happen,
    /// or the additions to store with the notes to show first. The caller has
    /// already checked that `agent` accepts additions.
    pub(super) fn plan_agent_mcp_toggle(
        &self,
        agent: &Agent,
        enable: bool,
        name: &str,
    ) -> Result<McpTogglePlan> {
        debug_assert!(self.agent_accepting_mcp_additions().is_some());
        let agent_name = agent.name();
        let declared = AgentToolGate::new(agent, &self.app.config).allows_mcp_entry(name);
        let additions = self.stored_mcp_additions();
        if enable {
            if declared {
                return Ok(McpTogglePlan::NoOp(format!(
                    "MCP server '{name}' is already enabled (declared by agent '{agent_name}')."
                )));
            }
            if self.mcp_list_covers(&additions, name) {
                return Ok(McpTogglePlan::NoOp(format!(
                    "MCP server '{name}' is already enabled."
                )));
            }
            let mut updated = additions;
            updated.push(name.to_string());
            return Ok(McpTogglePlan::Apply {
                updated,
                notes: Vec::new(),
            });
        }
        if declared {
            bail!(
                "MCP server '{name}' comes from the config of agent '{agent_name}' ('mcp_servers'); \
                 edit it there with `{}` instead.",
                self.render_hints(".edit agent-config")
            );
        }
        if !additions.iter().any(|s| s == name) && !self.mcp_list_covers(&additions, name) {
            return Ok(McpTogglePlan::NoOp(format!(
                "MCP server '{name}' is not enabled; nothing to do."
            )));
        }
        let mut updated = additions;
        updated.retain(|s| s != name);
        // An alias among the remaining additions keeps the server running,
        // so removing this entry alone would change nothing.
        if self.mcp_list_covers(&updated, name) {
            bail!(
                "MCP server '{name}' is enabled via an alias in 'mapping_mcp_servers'. Disable the alias instead."
            );
        }
        let mut notes = Vec::new();
        if self.skill_mcp_servers().contains(name) {
            notes.push(format!(
                "Note: '{name}' is granted by a loaded skill, which will no longer be offered the server."
            ));
        }
        Ok(McpTogglePlan::Apply { updated, notes })
    }

    /// The additions `session` holds once seated under a top-level agent,
    /// with the notices to show: the additions the session itself brought,
    /// and the servers its `enabled_mcp_servers` snapshot names that no
    /// longer run because the agent's list and the additions decide instead.
    /// `None` when no top-level agent is active.
    pub(super) fn seated_session_mcp_additions(
        &self,
        app: &AppConfig,
        session: &Session,
    ) -> Option<(Vec<String>, Vec<String>)> {
        let agent = self.agent_accepting_mcp_additions()?;
        // An addition the agent has since declared would otherwise be stuck:
        // `.mcp disable` refuses declared servers.
        let gate = AgentToolGate::new(agent, app);
        let mut brought = normalized_mcp_additions(session.mcp_server_additions());
        brought.retain(|entry| !gate.allows_mcp_entry(entry));
        let mut additions = brought.clone();
        // With MCP support off the in-memory additions cannot start, so they
        // stay in memory, unmerged.
        if !app.mcp_server_support {
            return Some((additions, Vec::new()));
        }
        for server in normalized_mcp_additions(&self.agent_mcp_additions) {
            if !self.mcp_list_covers(&additions, &server) && !gate.allows_mcp_entry(&server) {
                additions.push(server);
            }
        }

        let mut notices = Vec::new();
        if !brought.is_empty() {
            notices.push(format!(
                "MCP servers enabled for this session in addition to agent '{}': {}. Run `{}` to remove one.",
                gate.agent_name(),
                brought.join(", "),
                self.render_hints(".mcp disable <server>")
            ));
        }
        let snapshot = session.enabled_mcp_servers().unwrap_or_default();
        let dropped = normalized_mcp_additions(&snapshot)
            .into_iter()
            .filter(|entry| {
                !gate.allows_mcp_entry(entry) && !self.mcp_list_covers(&additions, entry)
            })
            .collect::<Vec<_>>();
        if !dropped.is_empty() {
            notices.push(format!(
                "This session's 'enabled_mcp_servers' names MCP servers agent '{}' does not use: {}. Run `{}` to add one for this session.",
                gate.agent_name(),
                dropped.join(", "),
                self.render_hints(".mcp enable <server>")
            ));
        }
        Some((additions, notices))
    }

    /// The warning for seating `session` while MCP support is off, naming the
    /// servers added for the agent that stay in memory; `None` when neither
    /// the session nor memory names an MCP server.
    pub(super) fn mcp_support_off_session_warning(&self, session: &Session) -> Option<String> {
        let in_memory = normalized_mcp_additions(&self.agent_mcp_additions);
        if session.enabled_mcp_servers().is_none()
            && session.mcp_server_additions().is_empty()
            && in_memory.is_empty()
        {
            return None;
        }
        let mut warning = "This session uses MCP servers, but MCP support is disabled.\n\
                           To enable it, exit the session and set 'mcp_server_support: true', then try again."
            .to_string();
        if let Some(agent) = self.agent_accepting_mcp_additions()
            && !in_memory.is_empty()
        {
            warning.push_str(&format!(
                "\nThe MCP servers added for agent '{}' ({}) stay in memory and are not added to this session.",
                agent.name(),
                in_memory.join(", ")
            ));
        }
        Some(warning)
    }
}

#[cfg(test)]
mod tests;
