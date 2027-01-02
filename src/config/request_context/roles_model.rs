#[cfg(test)]
use super::SYSTEM_PROMPT_SHARE_WARNINGS_PRINTED;
use super::{RequestContext, SYSTEM_PROMPT_SHARE_WARNING, tool_loop_checkpoint_tokens};
use crate::client::{Message, Model, ModelType};
use crate::config::memory::{
    self, DEFAULT_MEMORY_DRILL_CAP, DEFAULT_MEMORY_FACTS_CAP, MemorySection, MemoryStore,
    WorkspaceMemory,
};
use crate::config::prompts::{self, DEFAULT_SKILL_INSTRUCTIONS};
use crate::config::session::{
    CompressionInfo, Session, SystemPromptSplit, keep_token_budget, min_reclaim_tokens, valve_limit,
};
use crate::config::skill_policy::SkillPolicy;
use crate::config::skill_registry::SkillBodyMode;
use crate::config::todo_state::ContinuePolicy;
use crate::config::{Agent, AppConfig, Role, RoleLike, instructions, paths};
use crate::function::todo::TodoAccess;
use crate::graph;
use crate::utils::{estimate_token_length, worker_run_exec};
use anyhow::{Result, bail};
use log::warn;
use std::env;
use std::sync::OnceLock;

pub struct AutoContinueConfig {
    pub enabled: bool,
    pub max_continues: usize,
    pub inject_instructions: bool,
    pub continuation_prompt: Option<String>,
}

pub struct SkillInstructionsConfig {
    pub inject: bool,
    pub instructions: Option<String>,
}

#[derive(Debug, Clone)]
pub struct MemoryConfig {
    pub enabled: bool,
    pub workspace: Option<WorkspaceMemory>,
}

impl MemoryConfig {
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            workspace: None,
        }
    }
}

/// Must stay in sync with the predicate that registers `skill__*` tools in `rebuild_tool_scope`
/// (and in `graph::llm::run_llm_node`). Telling the model to call tools that are not exposed
/// is a footgun. `compatible_enabled` is the post-filter universe that `skill__list` would
/// actually return (cascade-allowed AND surviving `Skill::is_compatible` for current
/// `mcp_server_support`), so an empty set means the hint has nothing to point at.
pub fn should_inject_skill_instructions(app: &AppConfig, policy: &SkillPolicy) -> bool {
    app.function_calling_support && policy.skills_enabled && !policy.compatible_enabled.is_empty()
}

/// Set by the first memory injection of the process; the notice about what
/// the section holds is logged once, not on every turn. It goes to the log
/// only, never to the terminal.
/// The once-only property has no in-process unit pin: the gate is process
/// wide, so whichever test injects first consumes it. The cold-start binary
/// suite in tests/memory_section_binary.rs pins it across two injections.
static MEMORY_SECTION_NOTICE: OnceLock<()> = OnceLock::new();

pub(super) fn memory_section_notice(section: &MemorySection, cap: usize) -> String {
    let MemorySection {
        facts_chars,
        catalogue_chars,
        truncated,
        ..
    } = section;
    match truncated {
        Some(cut) => format!(
            "memory: {facts_chars} fact chars + {catalogue_chars} catalogue chars; {} lines / {} chars truncated at memory_facts_cap={cap} (global {}, workspace {}); run memory__lint",
            cut.lines, cut.chars, cut.global_lines, cut.workspace_lines
        ),
        None => format!(
            "memory: {facts_chars} fact chars + {catalogue_chars} catalogue chars injected under memory_facts_cap={cap}"
        ),
    }
}

/// Above this share of the model window the system prompt draws a warning.
const SYSTEM_PROMPT_SHARE_WARN_PERCENT: usize = 25;

pub(super) fn system_prompt_share_warning(
    split: &SystemPromptSplit,
    window: Option<usize>,
) -> Option<String> {
    let pct = split
        .share_percent(window)
        .filter(|pct| *pct > SYSTEM_PROMPT_SHARE_WARN_PERCENT)?;
    Some(format!(
        "system prompt is at least {pct}% of the model window ({} memory tokens); prune memory or lower memory_facts_cap",
        split.memory_tokens
    ))
}

impl RequestContext {
    pub fn compression_info(&self, app: &AppConfig) -> Result<CompressionInfo> {
        let session = self.session.as_ref();
        let threshold = session
            .and_then(Session::compression_threshold)
            .unwrap_or(app.compression_threshold);
        let valve = app.compression_safety_valve;
        let (window, system_prompt) = match session {
            Some(session) => (
                session.model().max_input_tokens(),
                *self.system_prompt_split.lock(),
            ),
            None => {
                let (role, split) = self.extract_role_impl(app, true)?;
                (role.model().max_input_tokens(), split)
            }
        };
        let keep = self.compression_keep_policy(None);
        let tail = session.map(|session| session.kept_tail(keep));
        Ok(CompressionInfo {
            threshold,
            keep_last: keep.last,
            safety_valve: valve,
            model: self.compression_model(),
            valve_limit: valve_limit(valve, window),
            keep_tokens: keep_token_budget(threshold, valve, window),
            checkpoint_tokens: tool_loop_checkpoint_tokens(window),
            min_reclaim: min_reclaim_tokens(threshold),
            last_prompt_tokens: self.last_prompt_token_usage,
            reclaimable_tokens: session.map(|session| session.reclaimable_tokens(keep)),
            kept_tail_messages: tail.map(<[Message]>::len),
            kept_tail_tokens: session
                .zip(tail)
                .map(|(session, tail)| session.model().total_tokens(tail)),
            archived_messages: session.map(|session| session.compressed_messages().len()),
            system_prompt,
            max_input_tokens: window,
        })
    }

    pub fn role_like_mut(&mut self) -> Option<&mut dyn RoleLike> {
        if let Some(session) = self.session.as_mut() {
            Some(session)
        } else if let Some(agent) = self.agent.as_mut() {
            Some(agent)
        } else if let Some(role) = self.role.as_mut() {
            Some(role)
        } else {
            None
        }
    }

    pub fn use_role_obj(&mut self, role: Role) -> Result<()> {
        if self.agent.is_some() {
            bail!("Cannot perform this operation because you are using a agent")
        }
        let prefix = self.command_prefix();
        if let Some(session) = self.session.as_mut() {
            session.guard_empty(prefix)?;
            session.set_role(role);
        } else {
            self.role = Some(role);
        }
        Ok(())
    }

    pub fn exit_role(&mut self) -> Result<()> {
        let prefix = self.command_prefix();
        if let Some(session) = self.session.as_mut() {
            session.guard_empty(prefix)?;
            session.clear_role();
        } else if self.role.is_some() {
            self.role = None;
        }
        Ok(())
    }

    pub fn current_model(&self) -> &Model {
        if let Some(session) = self.session.as_ref() {
            session.model()
        } else if let Some(agent) = self.agent.as_ref() {
            agent.model()
        } else if let Some(role) = self.role.as_ref() {
            role.model()
        } else {
            &self.model
        }
    }

    pub fn extract_role(&self, app: &AppConfig) -> Result<Role> {
        let (role, split) = self.extract_role_impl(app, true)?;
        if let Some(split) = split {
            *self.system_prompt_split.lock() = Some(split);
            if let Some(warning) =
                system_prompt_share_warning(&split, role.model().max_input_tokens())
                && SYSTEM_PROMPT_SHARE_WARNING.set(()).is_ok()
            {
                eprintln!("{warning}");
                warn!("{warning}");
                #[cfg(test)]
                SYSTEM_PROMPT_SHARE_WARNINGS_PRINTED
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
        Ok(role)
    }

    /// `base_role_before_mcp_additions` with the user's MCP additions folded
    /// into `enabled_mcp_servers`.
    pub(crate) fn base_role(&self, app: &AppConfig) -> Role {
        let mut role = self.base_role_before_mcp_additions(app);
        // The session's snapshot and the agent's own list both miss the
        // servers the user added, and the request offers MCP functions only
        // for the servers the role enables.
        if self.agent_accepting_mcp_additions().is_some() {
            role.set_enabled_mcp_servers(Some(
                self.agent_effective_mcp_servers().unwrap_or_default(),
            ));
        }
        role
    }

    /// The role a request starts from: the session's, else the agent's, else
    /// the active role, else a default one, with the model and knob overlays
    /// but none of the prompt additions `extract_role` layers on per request.
    /// A new session stores this, so the additions are not sent twice.
    pub(crate) fn base_role_before_mcp_additions(&self, app: &AppConfig) -> Role {
        if let Some(session) = self.session.as_ref() {
            let mut role = session.to_role();
            // A swapped-in delegate answers with its own knobs; they overlay
            // the request only and are never written into the session.
            if self.delegate.as_ref().is_some_and(|d| d.parked.is_some())
                && let Some(delegate) = self.agent.as_ref()
            {
                role.set_model(delegate.model().clone());
                role.set_temperature(delegate.temperature());
                role.set_top_p(delegate.top_p());
                role.set_enabled_tools(delegate.enabled_tools());
                role.set_enabled_mcp_servers(delegate.enabled_mcp_servers());
                role.set_reasoning_effort(
                    delegate
                        .reasoning_effort()
                        .or_else(|| app.reasoning_effort.clone()),
                );
            }
            role
        } else if let Some(agent) = self.agent.as_ref() {
            let mut role = agent.to_role();
            if role.reasoning_effort().is_none() {
                role.set_reasoning_effort(app.reasoning_effort.clone());
            }

            role
        } else if let Some(role) = self.role.as_ref() {
            role.clone()
        } else {
            let mut role = Role::default();
            role.batch_set(
                &self.model,
                app.reasoning_effort.clone(),
                app.temperature,
                app.top_p,
                app.enabled_tools.clone(),
                app.enabled_mcp_servers.clone(),
            );

            role
        }
    }

    /// Builds the effective role and, when `inject_memory` is set, the split
    /// of its system prompt. The split is not stored and the share warning is
    /// not printed; memory injection may still log its own notices.
    pub(super) fn extract_role_impl(
        &self,
        app: &AppConfig,
        inject_memory: bool,
    ) -> Result<(Role, Option<SystemPromptSplit>)> {
        let mut role = self.base_role(app);

        if self.agent.is_none() && TodoAccess::of(self).instructions {
            role.append_to_prompt(prompts::DEFAULT_TODO_INSTRUCTIONS);
        }

        let policy = SkillPolicy::effective(
            app,
            self.role.as_ref(),
            self.chat_agent(),
            self.session.as_ref(),
        )?;

        if app.workspace_instructions.unwrap_or(true)
            && !self.agent.as_ref().is_some_and(Agent::is_builtin)
            && let Ok(cwd) = env::current_dir()
        {
            let file_names = app
                .workspace_instructions_files
                .clone()
                .unwrap_or_else(instructions::default_workspace_instructions_files);
            if let Some(found) = instructions::discover_workspace_instructions(&cwd, &file_names) {
                let separator = if role.is_empty_prompt() { "" } else { "\n\n" };
                role.append_to_prompt(separator);
                role.append_to_prompt(&instructions::build_instructions_section(&found));
            }
        }

        if should_inject_skill_instructions(app, &policy) {
            let config = self.skill_instructions_config();

            if config.inject {
                let separator = if role.is_empty_prompt() { "" } else { "\n\n" };

                role.append_to_prompt(separator);
                role.append_to_prompt(
                    config
                        .instructions
                        .as_deref()
                        .unwrap_or(DEFAULT_SKILL_INSTRUCTIONS),
                );
            }
        }

        let mut prompt_split = None;
        if inject_memory {
            let mut split = SystemPromptSplit {
                role_tokens: estimate_token_length(role.prompt()),
                ..SystemPromptSplit::default()
            };
            let memory_config = self.memory_config();
            if memory_config.enabled {
                let store = MemoryStore {
                    global_dir: paths::global_memory_dir(),
                    workspace: memory_config.workspace,
                };
                let with_tools =
                    app.function_calling_support && self.graph_chat_model_supports_fc(app, &role);
                let facts_cap = app.memory_facts_cap.unwrap_or(DEFAULT_MEMORY_FACTS_CAP);
                let drill_cap = app.memory_drill_cap.unwrap_or(DEFAULT_MEMORY_DRILL_CAP);
                match memory::build_memory_section(&store, with_tools, facts_cap, drill_cap) {
                    Ok(Some(section)) => {
                        if MEMORY_SECTION_NOTICE.set(()).is_ok() {
                            warn!("{}", memory_section_notice(&section, facts_cap));
                        }
                        let separator = if role.is_empty_prompt() { "" } else { "\n\n" };
                        let instructions = if with_tools {
                            prompts::DEFAULT_MEMORY_INSTRUCTIONS
                        } else {
                            prompts::DEFAULT_MEMORY_INSTRUCTIONS_READONLY
                        };
                        role.append_to_prompt(separator);
                        role.append_to_prompt(&section.text);
                        role.append_to_prompt("\n\n");
                        role.append_to_prompt(instructions);
                        split.memory_tokens = estimate_token_length(&section.text);
                        split.instructions_tokens = estimate_token_length(instructions);
                        split.truncated = section.truncated;
                    }
                    Ok(None) => {}
                    Err(e) => warn!("memory injection failed: {}", e),
                }
            }
            prompt_split = Some(split);
        }

        let agent_gate = self.agent_tool_gate(app);
        let body_mode = if self.session.is_some() {
            SkillBodyMode::Omit
        } else {
            SkillBodyMode::Append
        };
        Ok((
            self.skill_registry
                .effective_role(&role, &policy, agent_gate.as_ref(), body_mode),
            prompt_split,
        ))
    }

    /// Whether the model that answers a chat turn can call the memory tools.
    /// Only a graph agent with a session block answers with a model other
    /// than the role's: the block's `chat.model` when set (resolved the way
    /// `build_chat_input` resolves it), else the role's model. A `chat.model`
    /// that fails to resolve falls back to the role's model; `use_agent` has
    /// already refused such an agent, so that branch is defensive only.
    pub(super) fn graph_chat_model_supports_fc(&self, app: &AppConfig, role: &Role) -> bool {
        let Some(block) = self.chat_agent().and_then(|a| a.graph_session()) else {
            return true;
        };
        match &block.chat.model {
            Some(id) => Model::retrieve_model(app, id, ModelType::Chat)
                .map(|model| model.supports_function_calling())
                .unwrap_or_else(|_| role.model().supports_function_calling()),
            None => role.model().supports_function_calling(),
        }
    }

    pub fn skill_instructions_config(&self) -> SkillInstructionsConfig {
        if let Some(agent) = self.chat_agent() {
            return SkillInstructionsConfig {
                inject: agent.inject_skill_instructions(),
                instructions: agent.skill_instructions_value(),
            };
        }

        let app = &self.app.config;
        let inject = self
            .session
            .as_ref()
            .and_then(|s| s.inject_skill_instructions())
            .or_else(|| {
                self.role
                    .as_ref()
                    .and_then(|r| r.inject_skill_instructions())
            })
            .unwrap_or(app.inject_skill_instructions);
        let instructions = self
            .session
            .as_ref()
            .and_then(|s| s.skill_instructions().map(|v| v.to_string()))
            .or_else(|| {
                self.role
                    .as_ref()
                    .and_then(|r| r.skill_instructions().map(|v| v.to_string()))
            })
            .or_else(|| app.skill_instructions.clone());

        SkillInstructionsConfig {
            inject,
            instructions,
        }
    }

    /// A graph agent reads memory only through its session block: with
    /// `chat.memory: true` the config cascade applies as for any other agent
    /// and `should_register_memory_tools()` holds, so the memory tools are
    /// also executable inside the graph's own llm nodes; without the flag (or
    /// without a block) memory is off regardless of the cascade.
    /// A worker exec run serves a peer's task, so the operator's memory stays out of it.
    pub fn memory_config(&self) -> MemoryConfig {
        if worker_run_exec() {
            return MemoryConfig::disabled();
        }
        if let Some(agent) = self.chat_agent()
            && (agent.is_builtin()
                || (graph::agent_has_graph(agent.name())
                    && !agent.graph_session().is_some_and(|b| b.chat.memory)))
        {
            return MemoryConfig::disabled();
        }

        let agent_pref = self.chat_agent().and_then(|a| a.memory());
        let session_pref = self.session.as_ref().and_then(|s| s.memory());
        let role_pref = self.role.as_ref().and_then(|r| r.memory());
        let app_pref = self.app.config.memory;

        let resolved = agent_pref
            .or(session_pref)
            .or(role_pref)
            .or(app_pref)
            .unwrap_or(true);
        if !resolved {
            return MemoryConfig::disabled();
        }

        let store = env::current_dir().ok().map(|cwd| MemoryStore::new(&cwd));
        let workspace = store.as_ref().and_then(|s| s.workspace.clone());

        let global_exists = paths::global_memory_index_file().exists();
        let workspace_exists = workspace.is_some();

        if !global_exists && !workspace_exists {
            return MemoryConfig::disabled();
        }

        MemoryConfig {
            enabled: true,
            workspace,
        }
    }

    pub fn should_inject_memory(&self) -> bool {
        self.memory_config().enabled
    }

    pub fn should_register_memory_tools(&self) -> bool {
        self.should_inject_memory() && self.app.config.function_calling_support
    }

    pub fn auto_continue_config(&self) -> AutoContinueConfig {
        if let Some(agent) = &self.agent {
            return AutoContinueConfig {
                enabled: agent.auto_continue_enabled(),
                max_continues: agent.max_auto_continues(),
                inject_instructions: agent.inject_todo_instructions(),
                continuation_prompt: agent.continuation_prompt_value(),
            };
        }
        let app = &self.app.config;
        let enabled = self
            .session
            .as_ref()
            .and_then(|s| s.auto_continue())
            .or_else(|| self.role.as_ref().and_then(|r| r.auto_continue()))
            .unwrap_or(app.auto_continue);
        let max = self
            .session
            .as_ref()
            .and_then(|s| s.max_auto_continues())
            .or_else(|| self.role.as_ref().and_then(|r| r.max_auto_continues()))
            .unwrap_or(app.max_auto_continues);
        let inject = self
            .session
            .as_ref()
            .and_then(|s| s.inject_todo_instructions())
            .or_else(|| {
                self.role
                    .as_ref()
                    .and_then(|r| r.inject_todo_instructions())
            })
            .unwrap_or(app.inject_todo_instructions);
        let prompt = self
            .session
            .as_ref()
            .and_then(|s| s.continuation_prompt().map(|v| v.to_string()))
            .or_else(|| {
                self.role
                    .as_ref()
                    .and_then(|r| r.continuation_prompt().map(|v| v.to_string()))
            })
            .or_else(|| app.continuation_prompt.clone());
        AutoContinueConfig {
            enabled,
            max_continues: max,
            inject_instructions: inject,
            continuation_prompt: prompt,
        }
    }

    pub fn continue_policy(&self) -> ContinuePolicy {
        let config = self.auto_continue_config();
        ContinuePolicy {
            enabled: self.app.config.function_calling_support && config.enabled,
            max: config.max_continues,
            prompt: config
                .continuation_prompt
                .unwrap_or_else(|| prompts::DEFAULT_CONTINUATION_PROMPT.to_string()),
        }
    }
}

#[cfg(test)]
mod tests;
