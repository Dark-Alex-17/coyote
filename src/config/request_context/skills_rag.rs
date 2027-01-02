use super::RequestContext;
use crate::config::rag_cache::RagKey;
use crate::config::skill::{SKILL_SCAFFOLD, Skill};
use crate::config::skill_policy::SkillPolicy;
use crate::config::skill_registry::skill_instructions_block;
use crate::config::{AppConfig, WorkingMode, ensure_parent_exists, paths};
use crate::events::{AgentOutcome, Event, Origin};
use crate::function::skill::report_withheld_tools;
use crate::hooks::{self, RagSyncHooks};
use crate::rag::{Rag, RagInitRun};
use crate::utils::{AbortSignal, OutputSink, edit_file, temp_file};
use anyhow::{Context, Error, Result, anyhow, bail};
use log::warn;
use rand::distr::{Alphanumeric, SampleString};
use std::fs::{self, remove_file};
use std::sync::Arc;

impl RequestContext {
    pub fn top_level_agent_started(&mut self) {
        if self.top_level_agent_id.is_some() {
            return;
        }

        let Some(agent) = self.agent.as_ref() else {
            return;
        };
        let nonce = Alphanumeric.sample_string(&mut rand::rng(), 8);
        let id = format!("top-{}-{nonce}", agent.name());
        self.top_level_agent_id = Some(id.clone());

        hooks::emit(
            self,
            Event::AgentStarted {
                origin: Origin::from(&*self),
                agent_id: id,
                name: None,
                session_id: None,
                parent_agent_id: None,
                parent_session_id: None,
            },
        );
    }

    pub fn top_level_agent_finished(
        &mut self,
        error: Option<&Error>,
        abort_signal: Option<&AbortSignal>,
    ) {
        let Some(id) = self.top_level_agent_id.take() else {
            return;
        };

        let outcome = if abort_signal.is_some_and(|signal| signal.aborted_ctrlc()) {
            AgentOutcome::Interrupted
        } else {
            match error {
                None => AgentOutcome::Completed,
                Some(err) => AgentOutcome::Failed(format!("{err:#}")),
            }
        };
        hooks::emit(
            self,
            Event::AgentFinished {
                origin: Origin::from(&*self),
                agent_id: id,
                name: None,
                session_id: None,
                outcome,
            },
        );
    }

    pub async fn edit_role(&mut self, app: &AppConfig, abort_signal: AbortSignal) -> Result<()> {
        let role_name;
        if let Some(session) = self.session.as_ref() {
            if let Some(name) = session.role_name().map(|v| v.to_string()) {
                if session.is_empty() {
                    role_name = Some(name);
                } else {
                    bail!("Cannot perform this operation because you are in a non-empty session")
                }
            } else {
                bail!("No role")
            }
        } else {
            role_name = self.role.as_ref().map(|v| v.name().to_string());
        }
        let name = role_name.ok_or_else(|| anyhow!("No role"))?;
        self.upsert_role(app, &name)?;
        self.use_role(app, &name, abort_signal).await
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "calls edit_file, which borrows the terminal from the TUI"
    )]
    pub(super) fn upsert_role(&self, app: &AppConfig, name: &str) -> Result<()> {
        crate::tui::ensure_terminal_lendable()?;
        let role_path = paths::role_file(name);
        ensure_parent_exists(&role_path)?;
        let editor = app.editor()?;
        edit_file(&editor, &role_path)?;
        if self.working_mode.is_repl() {
            println!("✓ Saved the role to '{}'.", role_path.display());
        }
        Ok(())
    }

    /// Opens the skill in the editor, scaffolding it first when missing;
    /// returns the confirmation to show after.
    #[expect(
        clippy::disallowed_methods,
        reason = "calls edit_file, which borrows the terminal from the TUI"
    )]
    pub fn upsert_skill(&self, app: &AppConfig, name: &str) -> Result<String> {
        paths::validate_skill_name(name)?;
        crate::tui::ensure_terminal_lendable()?;
        let path = paths::skill_file(name);
        ensure_parent_exists(&path)?;
        let is_new = !path.exists();
        if is_new {
            fs::write(&path, SKILL_SCAFFOLD)
                .with_context(|| format!("Failed to scaffold skill at {}", path.display()))?;
        }
        let editor = app.editor()?;
        edit_file(&editor, &path)?;
        let verb = if is_new { "Created" } else { "Saved" };
        Ok(format!("✓ {verb} skill at '{}'.\n", path.display()))
    }

    /// Loads `skill` and rebuilds the tool scope around it, unloading it
    /// again when the rebuild fails. Callers run their own pre-checks and
    /// deliver the instructions.
    pub(crate) async fn activate_skill(
        &mut self,
        skill: Skill,
        abort_signal: AbortSignal,
    ) -> Result<super::super::skill_registry::ActivatedSkill> {
        let name = skill.name().to_string();
        let warnings = self
            .agent_tool_gate(&self.app.config)
            .map(|gate| gate.warnings(&skill))
            .unwrap_or_default();
        let instructions = skill_instructions_block(&skill);
        self.skill_registry.insert(skill)?;
        if let Err(e) = self.refresh_tool_scope(abort_signal).await {
            if let Err(unload_err) = self.skill_registry.unload(&name) {
                warn!("Failed to unload skill '{name}' during error recovery: {unload_err}");
            }
            bail!("Loaded skill '{name}' but failed to refresh tool scope: {e}");
        }
        self.sync_session_loaded_skills();
        Ok(super::super::skill_registry::ActivatedSkill {
            instructions,
            warnings,
        })
    }

    /// Unloads skill `name` and rebuilds the tool scope without it, loading
    /// it back when the rebuild fails.
    pub(crate) async fn deactivate_skill(
        &mut self,
        name: &str,
        abort_signal: AbortSignal,
    ) -> Result<()> {
        let skill = self.skill_registry.unload(name)?;
        if let Err(e) = self.refresh_tool_scope(abort_signal).await {
            if let Err(restore_err) = self.skill_registry.insert(skill) {
                warn!(
                    "Failed to restore skill '{name}' after tool-scope refresh failure: {restore_err}"
                );
            }
            bail!("Unloaded skill '{name}' but failed to refresh tool scope; restored: {e}");
        }
        self.sync_session_loaded_skills();
        Ok(())
    }

    pub async fn load_skill_repl(&mut self, name: &str, abort_signal: AbortSignal) -> Result<()> {
        paths::validate_skill_name(name)?;
        if !self.app.config.function_calling_support {
            bail!(
                "Skills require function calling, which is disabled. Enable function calling in your config then try again."
            );
        }

        if !paths::has_skill(name) {
            bail!(
                "Skill '{name}' is not installed (expected at {})",
                paths::skill_file(name).display()
            );
        }

        let policy = SkillPolicy::effective(
            &self.app.config,
            self.role.as_ref(),
            self.agent.as_ref(),
            self.session.as_ref(),
        )?;

        if !policy.skills_enabled {
            bail!("Skills are disabled in this context");
        }

        if !policy.allows(name) {
            bail!("Skill '{name}' is not enabled in this context");
        }

        let skill = Skill::load(name)?;
        let needs_mcps = skill
            .enabled_mcp_servers()
            .map(|v| !v.is_empty())
            .unwrap_or(false);

        if needs_mcps && !self.app.config.mcp_server_support {
            bail!("Skill '{name}' requires MCP servers, which are disabled");
        }

        let has_body = !skill.body().is_empty();
        let activated = self.activate_skill(skill, abort_signal).await?;
        // A session sends its first system message for good, so the
        // instructions ride on the next user turn instead.
        if let Some(session) = self.session.as_mut().filter(|_| has_body) {
            session.queue_skill_instructions(name, activated.instructions);
        }

        OutputSink::diagnostic().println(format_args!("✓ Loaded skill '{name}'."));
        report_withheld_tools(&activated.warnings, true);
        Ok(())
    }

    pub async fn unload_skill_repl(&mut self, name: &str, abort_signal: AbortSignal) -> Result<()> {
        self.deactivate_skill(name, abort_signal).await?;
        println!("✓ Unloaded skill '{name}'.");
        Ok(())
    }

    /// What `.skill loaded` prints.
    pub fn loaded_skills_listing(&self) -> String {
        let names = self.skill_registry.loaded_names();

        if names.is_empty() {
            return "No skills loaded.\n".to_string();
        }
        let mut out = String::from("Loaded skills:\n");
        for name in names {
            out.push_str(&format!("  • {name}\n"));
        }
        out
    }

    pub async fn apply_prelude(
        &mut self,
        app: &AppConfig,
        abort_signal: AbortSignal,
    ) -> Result<()> {
        if self.macro_flag || !self.state().is_empty() {
            return Ok(());
        }
        let prelude = match self.working_mode {
            WorkingMode::Repl => app.repl_prelude.as_ref(),
            WorkingMode::Cmd => app.cmd_prelude.as_ref(),
        };
        let prelude = match prelude {
            Some(v) => {
                if v.is_empty() {
                    return Ok(());
                }
                v.to_string()
            }
            None => return Ok(()),
        };

        let err_msg = || format!("Invalid prelude '{prelude}");
        match prelude.split_once(':') {
            Some(("role", name)) => {
                self.use_role(app, name, abort_signal)
                    .await
                    .with_context(err_msg)?;
            }
            Some(("session", name)) => {
                self.use_session(app, Some(name), abort_signal)
                    .await
                    .with_context(err_msg)?;
            }
            Some((session_name, role_name)) => {
                self.use_session(app, Some(session_name), abort_signal.clone())
                    .await
                    .with_context(err_msg)?;
                if let Some(true) = self.session.as_ref().map(|v| v.is_empty()) {
                    self.use_role(app, role_name, abort_signal)
                        .await
                        .with_context(err_msg)?;
                }
            }
            _ => {
                bail!("{}", err_msg())
            }
        }
        Ok(())
    }

    pub async fn use_rag(&mut self, rag: Option<&str>, abort_signal: AbortSignal) -> Result<()> {
        if self.agent.is_some() {
            bail!("Cannot perform this operation because you are using a agent")
        }

        let app = self.app.config.clone();
        let vault = self.app.vault.clone();
        let rag_cache = self.rag_cache();
        let working_mode = self.working_mode;
        let sync_hooks = RagSyncHooks::resolve(self);
        let prompter = Arc::clone(&self.prompter);

        let (rag, rag_key): (Arc<Rag>, Option<RagKey>) = match rag {
            None => {
                Rag::require_human_for_init(prompter.as_ref(), super::super::TEMP_RAG_NAME)?;
                let rag_path = self.rag_file(super::super::TEMP_RAG_NAME);
                // A temp rag is never saved, so the wizard can run with
                // the previous one still on disk; it is removed only once
                // the wizard has answered, so a refusal or a cancelled
                // question keeps it.
                let rag = Rag::init(
                    &app,
                    super::super::TEMP_RAG_NAME,
                    &rag_path,
                    &[],
                    false,
                    RagInitRun {
                        abort_signal: abort_signal.clone(),
                        sync_hooks,
                        prompter: prompter.as_ref(),
                    },
                )
                .await?;
                if rag_path.exists() {
                    remove_file(&rag_path).with_context(|| {
                        format!(
                            "Failed to cleanup previous '{}' rag",
                            super::super::TEMP_RAG_NAME
                        )
                    })?;
                }
                (Arc::new(rag), None)
            }
            Some(name) => {
                let rag_path = self.rag_file(name);
                let key = RagKey::Named(name.to_string());

                let loaded = rag_cache
                    .load_with(key.clone(), || {
                        let app = app.clone();
                        let vault = vault.clone();
                        let rag_path = rag_path.clone();
                        let abort_signal = abort_signal.clone();
                        let prompter = Arc::clone(&prompter);
                        async move {
                            if !rag_path.exists() {
                                if working_mode.is_cmd() {
                                    // --json relies on this to keep first-time RAG setup off stdout.
                                    bail!("Unknown RAG '{name}'");
                                }
                                Rag::init(
                                    &app,
                                    name,
                                    &rag_path,
                                    &[],
                                    true,
                                    RagInitRun {
                                        abort_signal: abort_signal.clone(),
                                        sync_hooks,
                                        prompter: prompter.as_ref(),
                                    },
                                )
                                .await
                            } else {
                                Rag::load_async(&app, &vault, name, &rag_path).await
                            }
                        }
                    })
                    .await?;
                (loaded, Some(key))
            }
        };
        self.rag = Some(rag);
        self.rag_key = rag_key;
        self.refresh_tool_scope(abort_signal).await?;
        Ok(())
    }

    pub async fn attach_rag(&mut self, name: &str, abort_signal: AbortSignal) -> Result<()> {
        let rag_path = self.rag_file(name);
        if rag_path.exists() {
            bail!(
                "RAG '{name}' already exists at '{}'. \
                 Use a different name, or delete the existing file first.",
                rag_path.display()
            );
        }
        let app = self.app.config.as_ref();
        let vault = self.app.vault.clone();
        let rag = Rag::attach(app, &vault, name, &rag_path, self.prompter.as_ref()).await?;
        let rag = Arc::new(rag);
        let key = RagKey::Named(name.to_string());
        self.rag_cache().insert(key.clone(), &rag);
        self.rag = Some(rag);
        self.rag_key = Some(key);
        self.refresh_tool_scope(abort_signal).await?;
        Ok(())
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "calls edit_file, which borrows the terminal from the TUI"
    )]
    pub async fn edit_rag_docs(&mut self, abort_signal: AbortSignal) -> Result<()> {
        let mut rag = match self.rag.clone() {
            Some(v) => v.as_ref().clone(),
            None => bail!("No RAG"),
        };

        if rag.is_attached() {
            bail!(
                "Cannot edit documents on an attached RAG; Coyote does not own its source documents."
            );
        }

        let document_paths = rag.document_paths();
        crate::tui::ensure_terminal_lendable()?;
        let temp_file = temp_file(&format!("-rag-{}", rag.name()), ".txt");
        tokio::fs::write(&temp_file, &document_paths.join("\n"))
            .await
            .with_context(|| format!("Failed to write to '{}'", temp_file.display()))?;
        let editor = self.app.config.editor()?;
        edit_file(&editor, &temp_file)?;
        let new_document_paths = tokio::fs::read_to_string(&temp_file)
            .await
            .with_context(|| format!("Failed to read '{}'", temp_file.display()))?;
        let new_document_paths = new_document_paths
            .split('\n')
            .filter_map(|v| {
                let v = v.trim();
                if v.is_empty() {
                    None
                } else {
                    Some(v.to_string())
                }
            })
            .collect::<Vec<_>>();
        if new_document_paths.is_empty() || new_document_paths == document_paths {
            bail!("No changes")
        }

        if let Some(key) = self.rag_key.clone() {
            self.rag_cache().invalidate(&key);
        }

        rag.refresh_document_paths(
            &new_document_paths,
            false,
            false,
            &self.app.config,
            RagInitRun {
                abort_signal,
                sync_hooks: RagSyncHooks::resolve(self),
                prompter: self.prompter.as_ref(),
            },
        )
        .await?;
        self.rag = Some(Arc::new(rag));
        Ok(())
    }

    pub async fn rebuild_rag(&mut self, abort_signal: AbortSignal) -> Result<()> {
        let mut rag = match self.rag.clone() {
            Some(v) => v.as_ref().clone(),
            None => bail!("No RAG"),
        };

        if rag.is_attached() {
            bail!(
                "Cannot rebuild an attached RAG; Coyote does not own its source documents. \
                 Re-index from the system that originally created '{}'.",
                rag.name()
            );
        }

        if let Some(key) = self.rag_key.clone() {
            self.rag_cache().invalidate(&key);
        }

        let document_paths = rag.document_paths().to_vec();
        println!(
            "Rebuilding re-embeds every document ({} files). \
             This will call the embedding API and may take a while.",
            rag.file_count()
        );
        rag.refresh_document_paths(
            &document_paths,
            true,
            true,
            &self.app.config,
            RagInitRun {
                abort_signal,
                sync_hooks: RagSyncHooks::resolve(self),
                prompter: self.prompter.as_ref(),
            },
        )
        .await?;
        self.rag = Some(Arc::new(rag));
        Ok(())
    }
}

#[cfg(test)]
mod tests;
