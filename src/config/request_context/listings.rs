use super::{
    RequestContext, blocked_requested_ids, configured_mcp_server_ids, expand_enabled_mcp_server_ids,
};
use crate::config::mcp_tool_policy::expand_mcp_server_alias;
use crate::config::skill::Skill;
use crate::config::skill_policy::SkillPolicy;
use crate::config::tool_scope::{McpPromptCompletion, format_prompt_arguments};
use crate::config::{
    AppConfig, MacroAllowlistLevel, MacroSource, MacroState, ResolvedMacro, RoleLike, bundles,
    list_agents_for_humans, paths,
};
use crate::function::undeclared_mcp_server_error;
use crate::mcp::{CatalogItem, McpMissingSecrets, McpServersConfig};
use anyhow::{Result, bail};
use colored::Colorize;
use comfy_table::presets::UTF8_FULL;
use comfy_table::{ContentArrangement, Table};
use log::warn;
use std::collections::{BTreeSet, HashSet};

fn asset_names_listing(kind: &str, names: &[String]) -> String {
    if names.is_empty() {
        return format!("No {kind} found.\n");
    }

    let mut header: Vec<char> = kind.chars().collect();
    header[0] = header[0].to_ascii_uppercase();
    let header: String = header.into_iter().collect();

    let mut out = format!("{header}:\n");
    for name in names {
        out.push_str(&format!("  • {name}\n"));
    }

    out
}

pub(crate) fn asset_table(header: &[&str]) -> Table {
    fitted_table(header, crate::tui::table_width())
}

/// A listing table; with a `width`, long cells wrap so the table fits it.
pub(super) fn fitted_table(header: &[&str], width: Option<u16>) -> Table {
    let mut table = Table::new();
    table.load_preset(UTF8_FULL);
    table.set_content_arrangement(ContentArrangement::Dynamic);
    if let Some(width) = width {
        table.set_width(width);
    }
    table.set_header(header.to_vec());
    table
}

// Never empty: the built-ins are always listed after the user agents.
pub(super) fn agents_table_rows() -> Vec<[String; 2]> {
    list_agents_for_humans()
        .into_iter()
        .map(|listing| {
            let help = listing.help_text();
            [listing.name, help]
        })
        .collect()
}

pub(super) fn mcp_prompt_rows(items: &[CatalogItem]) -> Vec<[String; 4]> {
    items
        .iter()
        .map(|item| {
            [
                item.server.clone(),
                item.name.clone(),
                item.description.clone(),
                format_prompt_arguments(item.arguments.as_deref().unwrap_or_default()),
            ]
        })
        .collect()
}

pub(super) fn macro_state_display(
    row: &ResolvedMacro,
    lock_owner: impl Fn(MacroAllowlistLevel) -> String,
) -> String {
    match &row.state {
        MacroState::Enabled => "enabled".to_string(),
        MacroState::DisabledRuntime => "disabled (runtime)".to_string(),
        MacroState::Locked { level } => format!("locked ({} enabled_macros)", lock_owner(*level)),
        MacroState::Missing => "missing".to_string(),
        MacroState::ShadowedBuiltin => "shadowed (built-in)".to_string(),
        MacroState::Invalid { reason } => format!("invalid ({reason})"),
    }
}

pub(super) fn macro_source_display(source: Option<MacroSource>) -> String {
    match source {
        Some(source) => source.to_string(),
        None => "-".to_string(),
    }
}

impl RequestContext {
    /// What `.list <kind>` prints.
    pub fn assets_listing(&self, kind: &str) -> Result<String> {
        match kind {
            "roles" => Ok(asset_names_listing("roles", &paths::list_roles(true))),
            "sessions" => {
                let rows = self.session_list_rows();
                if rows.is_empty() {
                    return Ok("No sessions found.\n".to_string());
                }

                let mut table = asset_table(&["name", "scope", "state"]);
                for (name, scope, shadowed) in &rows {
                    let scope = scope.to_string();
                    let state = if *shadowed { "shadowed" } else { "-" };
                    table.add_row(vec![name.as_str(), &scope, state]);
                }

                Ok(format!("Sessions:\n{table}\n"))
            }
            "rags" => Ok(asset_names_listing("RAGs", &paths::list_rags())),
            "macros" => {
                let policy = self.macro_policy();
                if policy.macros.is_empty() {
                    return Ok("No macros found.\n".to_string());
                }

                let mut table =
                    asset_table(&["name", "source", "isolated", "state", "description"]);

                for row in &policy.macros {
                    let source = macro_source_display(row.source);
                    let isolated = match row.isolated {
                        Some(true) => "yes",
                        Some(false) => "no",
                        None => "-",
                    };
                    let state = macro_state_display(row, |level| self.macro_lock_owner(level));
                    let description = row.description.as_deref().unwrap_or_default();
                    table.add_row(vec![
                        row.name.as_str(),
                        &source,
                        isolated,
                        &state,
                        description,
                    ]);
                }

                Ok(format!("Macros:\n{table}\n"))
            }
            "agents" => {
                let mut table = asset_table(&["name", "description"]);
                for row in agents_table_rows() {
                    table.add_row(row.to_vec());
                }

                Ok(format!("Agents:\n{table}\n"))
            }
            "skills" => {
                let policy = SkillPolicy::effective(
                    &self.app.config,
                    self.role.as_ref(),
                    self.agent.as_ref(),
                    self.session.as_ref(),
                )?;

                if !policy.skills_enabled {
                    bail!("Skills are disabled in this context");
                }

                let visible_names: Vec<String> = match self.app.config.visible_skills.as_deref() {
                    Some(list) => list.to_vec(),
                    None => paths::list_skills(),
                };

                let mut entries = Vec::new();
                for name in visible_names {
                    if !policy.compatible_enabled.contains(&name) {
                        continue;
                    }
                    let skill = match Skill::load(&name) {
                        Ok(s) => s,
                        Err(e) => {
                            warn!("Failed to open skill '{name}' for listing: {e}");
                            continue;
                        }
                    };

                    let loaded = self.skill_registry.is_loaded(skill.name());
                    entries.push((
                        skill.name().to_string(),
                        skill.description().to_string(),
                        loaded,
                    ));
                }

                if entries.is_empty() {
                    return Ok("No skills found.\n".to_string());
                }

                let mut table = asset_table(&["loaded", "name", "description"]);
                for (name, description, loaded) in entries {
                    let marker = if loaded {
                        "✓".green().bold().to_string()
                    } else {
                        "✗".red().bold().to_string()
                    };
                    table.add_row(vec![marker, name, description]);
                }

                Ok(format!("Skills:\n{table}\n"))
            }
            "tools" => {
                let mut names = self.concrete_tool_names();
                let aliases: Vec<String> = self
                    .app
                    .config
                    .mapping_tools
                    .iter()
                    .filter(|(_, expansion)| {
                        expansion
                            .split(',')
                            .map(str::trim)
                            .any(|v| names.iter().any(|p| p.as_str() == v))
                    })
                    .map(|(k, _)| k.clone())
                    .collect();
                names.extend(aliases);
                names.sort_unstable();
                names.dedup();

                let active: HashSet<String> = if self.app.config.function_calling_support {
                    let (role, _) = self.extract_role_impl(&self.app.config, false)?;
                    match self.select_functions(&role) {
                        None => HashSet::new(),
                        Some(functions) => functions.iter().map(|f| f.name.clone()).collect(),
                    }
                } else {
                    HashSet::new()
                };

                if names.is_empty() {
                    return Ok("No tools found.\n".to_string());
                }

                let mut out = String::from("Tools:\n");
                for name in &names {
                    let marker = if active.contains(name.as_str()) {
                        "✓".green().bold().to_string()
                    } else {
                        "✗".red().bold().to_string()
                    };
                    out.push_str(&format!("  {marker} {name}\n"));
                }
                Ok(out)
            }
            "mcp-servers" => Ok(self
                .mcp_servers_listing()
                .unwrap_or_else(|| "No MCP servers found.\n".to_string())),
            "bundles" => bundles::installed_bundles_listing(),
            _ => bail!(
                "Unknown kind '{kind}'. Valid kinds: roles, sessions, agents, rags, macros, skills, prompts, tools, mcp-servers, bundles"
            ),
        }
    }

    fn mcp_server_is_filtered(&self, name: &str) -> bool {
        let filters = &self.tool_scope.mcp_runtime.tool_filters;
        let has_layers = |id: &str| filters.get(id).is_some_and(|f| f.layers().next().is_some());
        has_layers(name)
            || expand_mcp_server_alias(&self.app.config.mapping_mcp_servers, name)
                .iter()
                .any(|id| has_layers(id))
    }

    pub(crate) fn mcp_missing_secrets_message(&self, server: &str, secrets: &[String]) -> String {
        self.render_hints(&McpMissingSecrets::new(server, secrets).to_string())
            .into_owned()
    }

    pub(super) fn blocked_server_warning_lines(
        &self,
        app: &AppConfig,
        mcp_config: &McpServersConfig,
        enabled_mcp_servers: &[String],
    ) -> Vec<String> {
        blocked_requested_ids(app, mcp_config, enabled_mcp_servers)
            .into_iter()
            .map(|(id, secrets)| {
                format!(
                    "Warning: {}",
                    self.mcp_missing_secrets_message(&id, &secrets)
                )
            })
            .collect()
    }

    pub fn mcp_servers_listing(&self) -> Option<String> {
        let mut names: Vec<String> = vec![];
        if let Some(mcp_config) = &self.app.mcp_config {
            names.extend(configured_mcp_server_ids(mcp_config));
        }
        names.extend(
            self.app
                .config
                .mapping_mcp_servers
                .keys()
                .map(|v| v.to_string()),
        );
        names.sort_unstable();
        names.dedup();

        if names.is_empty() {
            return None;
        }

        let enabled: Option<Vec<String>> = if self.agent_accepting_mcp_additions().is_some() {
            self.agent_effective_mcp_servers()
        } else if let Some(session) = &self.session {
            session.enabled_mcp_servers()
        } else if let Some(role) = &self.role {
            role.enabled_mcp_servers()
        } else {
            self.app.config.enabled_mcp_servers.clone()
        };
        let skill_mcps = self.skill_mcp_servers();

        let mut out = String::from("MCP servers:\n");
        for name in &names {
            let active = skill_mcps.contains(name.as_str())
                || matches!(&enabled, Some(list) if list.iter().any(|s| s.trim() == "all") || self.mcp_list_covers(list, name));
            let marker = if active {
                "✓".green().bold().to_string()
            } else {
                "✗".red().bold().to_string()
            };
            let mut tag = if self.mcp_server_is_filtered(name) {
                " [filtered]"
            } else {
                ""
            }
            .to_string();
            if let Some(secrets) = self
                .app
                .mcp_config
                .as_ref()
                .and_then(|config| config.blocked.get(name))
            {
                let missing = McpMissingSecrets::new(name, secrets);
                tag.push_str(&format!(" ({})", missing.missing_tag()));
            }
            out.push_str(&format!("  {marker} {name}{tag}\n"));
        }

        Some(out)
    }

    pub(crate) fn skill_mcp_servers(&self) -> BTreeSet<String> {
        let agent_gate = self.agent_tool_gate(&self.app.config);
        self.skill_registry.loaded_mcp_servers(agent_gate.as_ref())
    }

    /// A server the user added to a top-level agent, on the session or in
    /// memory, stays usable even when the agent does not declare it, as does
    /// one the session enables under any other agent; anything else (in
    /// practice a skill grant) is refused.
    pub(crate) fn mcp_server_refusal(&self, server: &str) -> Option<String> {
        let gate = self.agent_tool_gate(&self.app.config)?;
        if gate.allows_mcp_server(server) {
            return None;
        }
        if self.agent_accepting_mcp_additions().is_none()
            && let Some(list) = self
                .session
                .as_ref()
                .and_then(|session| session.enabled_mcp_servers())
            && (list.iter().any(|item| item.trim() == "all") || self.mcp_list_covers(&list, server))
        {
            return None;
        }
        Some(undeclared_mcp_server_error(server, gate.agent_name()))
    }

    pub fn mcp_prompt_completion(&self, args: &[&str]) -> McpPromptCompletion {
        let app = self.app.config.as_ref();
        let enabled_ids = match &self.app.mcp_config {
            Some(mcp_config) => {
                let mut servers = self
                    .enabled_mcp_servers_for_current_scope(app, true)
                    .unwrap_or_default();
                servers.extend(self.skill_mcp_servers());
                expand_enabled_mcp_server_ids(app, mcp_config, &servers)
            }
            None => vec![],
        };
        self.tool_scope
            .mcp_runtime
            .prompt_completion(&enabled_ids, args)
    }

    /// What `.list prompts` prints.
    pub async fn mcp_prompts_listing(&self) -> String {
        let items = self.tool_scope.mcp_runtime.prompt_catalog().await;
        if items.is_empty() {
            return "No prompts found.\n".to_string();
        }

        let mut table = asset_table(&["server", "name", "description", "args"]);
        for row in mcp_prompt_rows(&items) {
            table.add_row(row.to_vec());
        }

        format!("Prompts:\n{table}\n")
    }
}

#[cfg(test)]
mod tests;
