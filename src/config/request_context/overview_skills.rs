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
    /// way `load_skill_repl` checks. The pop-up lists loaded skills first,
    /// then workspace first within each group, and relies on this order.
    /// Fails when the skill settings do not resolve, which fails every load
    /// too.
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AppConfig, AppState, WorkingMode};
    use crate::testing::{EnvVarGuard, TestConfigDirGuard};
    use crate::utils::get_env_name;
    use serial_test::serial;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Arc;

    /// Pins the skills dir inside the guard too: a skills dir override left
    /// in the environment would otherwise win over the guard's config dir.
    fn isolated(label: &str) -> (TestConfigDirGuard, EnvVarGuard) {
        let guard = TestConfigDirGuard::new(label);
        let skills = EnvVarGuard::set(get_env_name("skills_dir"), guard.path.join("skills"));
        (guard, skills)
    }

    fn write(file: PathBuf, contents: &[u8]) {
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, contents).unwrap();
    }

    fn global_skill(name: &str, front_matter: &str) {
        write(
            paths::skill_file(name),
            format!("---\n{front_matter}\n---\nBody.\n").as_bytes(),
        );
    }

    fn workspace_skill(name: &str, front_matter: &str) {
        write(
            paths::workspace_skill_file(name),
            format!("---\n{front_matter}\n---\nBody.\n").as_bytes(),
        );
    }

    fn context(config: AppConfig) -> RequestContext {
        let app = AppState {
            config: Arc::new(config),
            ..AppState::test_default()
        };
        RequestContext::new(Arc::new(app), WorkingMode::Repl)
    }

    fn reasons(ctx: &RequestContext) -> Vec<(String, Option<&'static str>)> {
        ctx.skill_rows()
            .unwrap()
            .into_iter()
            .map(|row| (row.name, row.disallowed))
            .collect()
    }

    #[test]
    #[serial]
    fn workspace_skills_come_first_and_shadow_global_ones() {
        let _guard = isolated("skill-rows-order");
        global_skill("alpha", "description: Global alpha");
        global_skill("shared", "description: Global shared");
        workspace_skill("shared", "description: Workspace shared");
        workspace_skill("zeta", "description: Workspace zeta");

        let rows = context(AppConfig::default()).skill_rows().unwrap();
        let listed: Vec<(&str, bool, &str)> = rows
            .iter()
            .map(|row| (row.name.as_str(), row.workspace, row.description.as_str()))
            .collect();
        assert_eq!(
            listed,
            [
                ("shared", true, "Workspace shared"),
                ("zeta", true, "Workspace zeta"),
                ("alpha", false, "Global alpha"),
            ]
        );
        assert_eq!(
            rows[0].path,
            shown_path(&paths::workspace_skill_file("shared"))
        );
        assert!(rows.iter().all(|row| row.disallowed.is_none()));
    }

    #[test]
    #[serial]
    fn function_calling_off_refuses_every_load() {
        let _guard = isolated("skill-rows-no-functions");
        global_skill("alpha", "description: Alpha");
        let ctx = context(AppConfig {
            function_calling_support: false,
            ..AppConfig::default()
        });
        assert_eq!(
            reasons(&ctx),
            [("alpha".to_string(), Some("function calling is disabled"))]
        );
    }

    #[test]
    #[serial]
    fn a_skill_needing_mcp_is_refused_while_mcp_is_off() {
        let _guard = isolated("skill-rows-no-mcp");
        global_skill("alpha", "description: Alpha");
        global_skill("beta", "description: Beta\nenabled_mcp_servers: github");
        let ctx = context(AppConfig {
            mcp_server_support: false,
            ..AppConfig::default()
        });
        assert_eq!(
            reasons(&ctx),
            [
                ("alpha".to_string(), None),
                (
                    "beta".to_string(),
                    Some("needs MCP servers, which are disabled")
                ),
            ]
        );
    }

    #[test]
    #[serial]
    fn an_unreadable_skill_file_refuses_the_load() {
        let _guard = isolated("skill-rows-unreadable");
        global_skill("alpha", "description: Alpha");
        write(paths::skill_file("broken"), &[0xff, 0xfe, 0x00, 0x80]);
        let ctx = context(AppConfig::default());
        assert_eq!(
            reasons(&ctx),
            [
                ("alpha".to_string(), None),
                ("broken".to_string(), Some("its SKILL.md can't be read")),
            ]
        );
    }

    #[test]
    #[serial]
    fn a_loaded_skill_gets_no_load_reason() {
        let _guard = isolated("skill-rows-loaded");
        global_skill("alpha", "description: Alpha");
        global_skill("beta", "description: Beta");
        let mut ctx = context(AppConfig {
            function_calling_support: false,
            ..AppConfig::default()
        });
        ctx.skill_registry
            .insert(Skill::load("alpha").unwrap())
            .unwrap();
        let rows = ctx.skill_rows().unwrap();
        assert!(rows[0].loaded);
        assert_eq!(
            reasons(&ctx),
            [
                ("alpha".to_string(), None),
                ("beta".to_string(), Some("function calling is disabled")),
            ]
        );
    }
}
