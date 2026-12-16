//! What the skills pop-up lists, read from the context.

use super::RequestContext;
use crate::config::paths;
use crate::config::skill::Skill;
use crate::config::skill_policy::SkillPolicy;
use crate::repl::command_allowed;
use crate::utils::home_relative;
use anyhow::Result;
use std::env;
use std::path::Path;

/// An installed skill and whether this context lets it be loaded or
/// unloaded now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SkillRow {
    pub(crate) name: String,
    /// Installed in the workspace rather than globally; a workspace copy
    /// shadows a global one of the same name.
    pub(crate) workspace: bool,
    pub(crate) loaded: bool,
    pub(crate) description: String,
    pub(crate) tools: Vec<String>,
    pub(crate) mcp_servers: Vec<String>,
    /// The SKILL.md path for display: relative to the current directory
    /// when under it, else with the home directory as `~`.
    pub(crate) path: String,
    /// Why the load, or for a loaded skill the unload, would be refused.
    pub(crate) disallowed: Option<&'static str>,
}

impl RequestContext {
    /// Every installed skill, workspace ones first, each with the reason
    /// `.skill load` or `.skill unload` would refuse it here, checked the
    /// way `load_skill_repl` checks. Fails when the skill settings do not
    /// resolve, which fails every load too.
    pub(crate) fn skill_rows(&self) -> Result<Vec<SkillRow>> {
        let flags = self.state();
        let policy = SkillPolicy::effective(
            &self.app.config,
            self.role.as_ref(),
            self.agent.as_ref(),
            self.session.as_ref(),
        )?;
        let config = &self.app.config;
        let mut rows: Vec<SkillRow> = paths::list_skills()
            .into_iter()
            .map(|name| {
                let workspace = paths::workspace_skill_file(&name).is_file();
                let file = if workspace {
                    paths::workspace_skill_file(&name)
                } else {
                    paths::skill_file(&name)
                };
                let skill = Skill::load(&name).ok();
                let loaded = self.skill_registry.is_loaded(&name);
                let tools = skill
                    .as_ref()
                    .and_then(Skill::enabled_tools)
                    .map(<[String]>::to_vec)
                    .unwrap_or_default();
                let mcp_servers = skill
                    .as_ref()
                    .and_then(Skill::enabled_mcp_servers)
                    .map(<[String]>::to_vec)
                    .unwrap_or_default();
                let disallowed = if loaded {
                    (!command_allowed(".skill unload", flags))
                        .then_some("skills are disabled in this context")
                } else if !config.function_calling_support {
                    Some("function calling is disabled")
                } else if !command_allowed(".skill load", flags) || !policy.skills_enabled {
                    Some("skills are disabled in this context")
                } else if !policy.allows(&name) {
                    Some("not enabled in this context")
                } else if skill.is_none() {
                    Some("its SKILL.md can't be read")
                } else if !mcp_servers.is_empty() && !config.mcp_server_support {
                    Some("needs MCP servers, which are disabled")
                } else {
                    None
                };
                SkillRow {
                    description: skill
                        .as_ref()
                        .map(|skill| skill.description().to_string())
                        .unwrap_or_default(),
                    name,
                    workspace,
                    loaded,
                    tools,
                    mcp_servers,
                    path: shown_path(&file),
                    disallowed,
                }
            })
            .collect();
        rows.sort_by_key(|row| !row.workspace);
        Ok(rows)
    }
}

fn shown_path(path: &Path) -> String {
    env::current_dir()
        .ok()
        .and_then(|cwd| {
            path.strip_prefix(cwd)
                .ok()
                .map(|rest| rest.display().to_string())
        })
        .unwrap_or_else(|| home_relative(path))
}
