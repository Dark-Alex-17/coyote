use super::RequestContext;
use crate::client::{Model, ModelType};
use crate::config::macros::Macro;
use crate::config::session::Session;
use crate::config::{
    AppConfig, MacroAllowlistLevel, MacroPolicy, MacroState, RESERVED_MACRO_NAMES, Role, RoleLike,
    TEMP_ROLE_NAME, ensure_parent_exists, paths,
};
use crate::prompt::{NeedsHuman, PromptAction, human_present};
use crate::utils::edit_file;
use anyhow::{Context, Result, bail};
use std::env;
use std::fs::{self, read_to_string};

pub(super) fn toggled_enabled_macros(
    current: Option<&[String]>,
    all_active: &[String],
    name: &str,
    enable: bool,
) -> Option<Vec<String>> {
    match (current, enable) {
        (None, true) => None,
        (Some(list), true) => {
            if list.iter().any(|v| v == name) {
                None
            } else {
                let mut list = list.to_vec();
                list.push(name.to_string());
                Some(list)
            }
        }
        (None, false) => Some(
            all_active
                .iter()
                .filter(|v| v.as_str() != name)
                .cloned()
                .collect(),
        ),
        (Some(list), false) => {
            if list.iter().any(|v| v == name) {
                Some(
                    list.iter()
                        .filter(|v| v.as_str() != name)
                        .cloned()
                        .collect(),
                )
            } else {
                None
            }
        }
    }
}

impl RequestContext {
    pub fn retrieve_role(&self, app: &AppConfig, name: &str) -> Result<Role> {
        let names = paths::list_roles(false);
        let mut role = if names.contains(&name.to_string()) {
            let path = paths::role_file(name);
            let content = read_to_string(&path)?;
            Role::new(name, &content)
        } else {
            Role::builtin(name)?
        };
        let current_model = self.current_model().clone();
        match role.model_id() {
            Some(model_id) => {
                if current_model.id() != model_id {
                    let model = Model::retrieve_model(app, model_id, ModelType::Chat)?;
                    role.set_model(model);
                } else {
                    role.set_model(current_model);
                }
            }
            None => {
                role.set_model(current_model);
                if role.temperature().is_none() {
                    role.set_temperature(app.temperature);
                }
                if role.top_p().is_none() {
                    role.set_top_p(app.top_p);
                }
            }
        }
        Ok(role)
    }

    /// Returns `Ok(true)` if a role-like was mutated, `Ok(false)` if
    /// the model was set on `ctx.model` directly (no role-like active).
    pub fn set_model_on_role_like(&mut self, app: &AppConfig, model_id: &str) -> Result<bool> {
        let model = Model::retrieve_model(app, model_id, ModelType::Chat)?;
        match self.role_like_mut() {
            Some(role_like) => {
                role_like.set_model(model);
                Ok(true)
            }
            None => {
                self.model = model;
                Ok(false)
            }
        }
    }

    #[allow(dead_code)]
    pub fn reload_current_model(&mut self, app: &AppConfig, model_id: &str) -> Result<()> {
        let model = Model::retrieve_model(app, model_id, ModelType::Chat)?;
        self.model = model;
        Ok(())
    }

    pub fn use_temp_role(&mut self, _app: &AppConfig, prompt: &str) -> Result<()> {
        let mut role = Role::new(TEMP_ROLE_NAME, prompt);
        role.set_model(self.current_model().clone());
        self.use_role_obj(role)?;
        self.refresh_mcp_tool_filters();
        Ok(())
    }

    /// Opens the config in the editor; returns the reminder to show after.
    #[expect(
        clippy::disallowed_methods,
        reason = "calls edit_file, which borrows the terminal from the TUI"
    )]
    pub fn edit_config(&self) -> Result<String> {
        let config_path = paths::config_file();
        let editor = self.app.config.editor()?;
        edit_file(&editor, &config_path)?;
        Ok(format!(
            "NOTE: Remember to restart {} if there are changes made to '{}'\n",
            env!("CARGO_CRATE_NAME"),
            config_path.display(),
        ))
    }

    /// Opens the MCP config in the editor; returns the reminder to show
    /// after.
    #[expect(
        clippy::disallowed_methods,
        reason = "calls edit_file, which borrows the terminal from the TUI"
    )]
    pub fn edit_mcp_config(&self) -> Result<String> {
        let mcp_path = paths::mcp_config_file();
        let editor = self.app.config.editor()?;
        edit_file(&editor, &mcp_path)?;
        Ok(format!(
            "NOTE: Remember to restart {} for changes to '{}' to take effect\n",
            env!("CARGO_CRATE_NAME"),
            mcp_path.display(),
        ))
    }

    pub fn new_role(&self, app: &AppConfig, name: &str) -> Result<()> {
        if self.macro_flag {
            // `.role <new>` inside a macro step never opens an editor. With
            // no human on the run the refusal names what could not be
            // created and who is missing, raised before any prompt is built
            // so the prompter is never reached; an interactive macro keeps
            // the terse `No role`.
            if !human_present() {
                return Err(NeedsHuman::for_creating("role", name).into());
            }
            bail!("No role");
        }
        crate::tui::ensure_terminal_lendable()?;
        let ans = self
            .prompt(self.prompt_request(
                PromptAction::Confirm,
                "Create a new role?",
                Vec::new(),
                Some(serde_json::json!(true)),
            ))?
            .into_confirmed()?;
        if ans {
            self.upsert_role(app, name)?;
        } else {
            bail!("No role");
        }
        Ok(())
    }

    pub fn save_role(&mut self, name: Option<&str>) -> Result<()> {
        let mut role_name = match &self.role {
            Some(role) => {
                if role.has_args() {
                    bail!("Unable to save the role with arguments (whose name contains '#')")
                }
                match name {
                    Some(v) => v.to_string(),
                    None => role.name().to_string(),
                }
            }
            None => bail!("No role"),
        };
        if role_name == TEMP_ROLE_NAME {
            let mut question = "Role name:".to_string();
            role_name = loop {
                let input = self
                    .prompt(self.prompt_request(PromptAction::Input, &question, Vec::new(), None))?
                    .into_text()?;
                let input = input.trim();
                if input.is_empty() {
                    question = "Role name (required):".to_string();
                    continue;
                }
                if input == TEMP_ROLE_NAME {
                    question = format!("Role name ('{TEMP_ROLE_NAME}' is reserved):");
                    continue;
                }
                break input.to_string();
            };
        }
        let role_path = paths::role_file(&role_name);
        if let Some(role) = self.role.as_mut() {
            role.save(&role_name, &role_path, self.working_mode.is_repl())?;
        }
        Ok(())
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "calls edit_file, which borrows the terminal from the TUI"
    )]
    pub fn edit_session(&mut self, app: &AppConfig) -> Result<()> {
        let (name, scope) = match &self.session {
            Some(session) => (session.name().to_string(), session.scope()),
            None => bail!("No session"),
        };
        crate::tui::ensure_terminal_lendable()?;
        let session_path = self.session_file_for(&name, scope);
        self.save_session(Some(&name), None)?;
        let editor = app.editor()?;
        edit_file(&editor, &session_path).with_context(|| {
            format!(
                "Failed to edit '{}' with '{}'",
                session_path.display(),
                editor
            )
        })?;
        self.session = Some(Session::load_from_ctx(
            self,
            app,
            &name,
            &session_path,
            scope,
        )?);
        self.discontinuous_last_message();
        Ok(())
    }

    /// Opens the agent's config in the editor, writing a stub first when
    /// it has none; returns the reminder to show after.
    #[expect(
        clippy::disallowed_methods,
        reason = "calls edit_file, which borrows the terminal from the TUI"
    )]
    pub fn edit_agent_config(&self, app: &AppConfig) -> Result<String> {
        let agent_name = match &self.agent {
            Some(agent) => agent.name(),
            None => bail!("No agent"),
        };
        crate::tui::ensure_terminal_lendable()?;
        let config_path = paths::agent_config_file(agent_name);
        let graph_path = paths::agent_graph_file(agent_name);
        let target_path = if !config_path.exists() && graph_path.exists() {
            graph_path
        } else {
            config_path
        };

        ensure_parent_exists(&target_path)?;
        if !target_path.exists() {
            fs::write(
                &target_path,
                "# see https://github.com/Dark-Alex-17/coyote/blob/main/config.agent.example.yaml\n",
            )
            .with_context(|| format!("Failed to write to '{}'", target_path.display()))?;
        }

        let editor = app.editor()?;
        edit_file(&editor, &target_path)?;
        Ok(format!(
            "NOTE: Remember to reload the agent if there are changes made to '{}'\n",
            target_path.display()
        ))
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "calls edit_file, which borrows the terminal from the TUI"
    )]
    pub fn new_macro(&self, app: &AppConfig, name: &str) -> Result<()> {
        if RESERVED_MACRO_NAMES.contains(&name) {
            bail!("'{name}' is a reserved macro name");
        }
        if self.macro_flag {
            // `.macro <new>` inside a macro step: the same pre-prompt
            // refusal as `new_role`, nothing reaches the prompter.
            if !human_present() {
                return Err(NeedsHuman::for_creating("macro", name).into());
            }
            bail!("No macro");
        }
        crate::tui::ensure_terminal_lendable()?;
        let ans = self
            .prompt(self.prompt_request(
                PromptAction::Confirm,
                "Create a new macro?",
                Vec::new(),
                Some(serde_json::json!(true)),
            ))?
            .into_confirmed()?;
        if ans {
            let macro_path = paths::macro_file(name);
            ensure_parent_exists(&macro_path)?;
            let editor = app.editor()?;
            edit_file(&editor, &macro_path)?;
        } else {
            bail!("No macro");
        }
        Ok(())
    }

    pub fn in_non_isolated_macro(&self) -> bool {
        self.macro_flag && self.macro_non_isolated
    }

    pub(super) fn in_isolated_macro(&self) -> bool {
        self.macro_flag && !self.macro_non_isolated
    }

    pub fn macro_policy(&self) -> MacroPolicy {
        MacroPolicy::effective(
            &self.app.config,
            self.role.as_ref(),
            self.agent.as_ref(),
            self.session.as_ref(),
            &crate::repl::builtin_command_names(),
            self.app.config.no_workspace_macros,
        )
    }

    pub(super) fn macro_variable_completions(
        &self,
        cmd: &str,
        completed_args: &[&str],
    ) -> Vec<(String, Option<String>)> {
        let Some(name) = cmd.strip_prefix('.') else {
            return vec![];
        };
        if !self
            .visible_macro_completions()
            .iter()
            .any(|(macro_name, _)| macro_name == name)
        {
            return vec![];
        }
        match Macro::load(
            name,
            self.app.config.no_workspace_macros,
            self.command_prefix(),
        ) {
            Ok(macro_value) => macro_value.variable_completions(completed_args),
            Err(_) => vec![],
        }
    }

    pub fn macro_lock_owner(&self, level: MacroAllowlistLevel) -> String {
        let name = match level {
            MacroAllowlistLevel::Session => self.session.as_ref().map(|s| s.name()),
            MacroAllowlistLevel::Agent => self.agent.as_ref().map(|a| a.name()),
            MacroAllowlistLevel::Role => self.role.as_ref().map(|r| r.name()),
            MacroAllowlistLevel::Global => return "global config".to_string(),
        };
        match name {
            Some(name) => format!("{level}:{name}"),
            None => level.to_string(),
        }
    }

    pub fn macro_toggle(&mut self, name: &str, enable: bool) -> Result<()> {
        let restricting_level = if self
            .session
            .as_ref()
            .and_then(|s| s.enabled_macros())
            .is_some()
        {
            Some(MacroAllowlistLevel::Session)
        } else if self
            .agent
            .as_ref()
            .and_then(|a| a.enabled_macros())
            .is_some()
        {
            Some(MacroAllowlistLevel::Agent)
        } else if self
            .role
            .as_ref()
            .and_then(|r| r.enabled_macros())
            .is_some()
        {
            Some(MacroAllowlistLevel::Role)
        } else {
            None
        };
        if let Some(level) = restricting_level {
            bail!(
                "Macro toggles are restricted by {} enabled_macros; edit enabled_macros there",
                self.macro_lock_owner(level)
            );
        }

        let policy = self.macro_policy();
        match policy.find(name).map(|row| &row.state) {
            None => bail!("Unknown macro '{name}'"),
            Some(MacroState::Invalid { reason }) => bail!("Macro '{name}' is invalid: {reason}"),
            Some(_) => {}
        }
        let all_active: Vec<String> = policy
            .macros
            .iter()
            .filter(|row| {
                row.source.is_some()
                    && !row.shadowed_by_workspace
                    && !matches!(row.state, MacroState::Missing | MacroState::Invalid { .. })
            })
            .map(|row| row.name.clone())
            .collect();

        let action = if enable { "enabled" } else { "disabled" };

        match toggled_enabled_macros(
            self.app.config.enabled_macros.as_deref(),
            &all_active,
            name,
            enable,
        ) {
            Some(list) => {
                self.update_app_config(|app| app.enabled_macros = Some(list));
                println!("Macro '{name}' {action}");
            }
            None => println!("Macro '{name}' is already {action}"),
        }

        Ok(())
    }

    pub fn visible_macro_completions(&self) -> Vec<(String, Option<String>)> {
        self.macro_policy()
            .macros
            .into_iter()
            .filter(|row| row.state == MacroState::Enabled && !row.shadowed_by_workspace)
            .map(|row| (row.name, row.description))
            .collect()
    }
}

#[cfg(test)]
mod tests;
