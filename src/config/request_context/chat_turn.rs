use super::{
    Parked, RequestContext, chat_agent_engage_failure, seed_delegate_shared_variables,
    tool_loop_checkpoint_tokens,
};
use crate::config::input::TOOL_LOOP_CHECKPOINT_TEXT;
use crate::config::session::valve_limit;
use crate::config::tool_scope::sanitize_display_text;
use crate::config::{
    Agent, AppConfig, Input, LastMessage, MessageContentToolCalls, RoleLike, ensure_parent_exists,
};
use crate::function::ToolResult;
use crate::graph;
use crate::utils::now;
use anyhow::{Context, Result};
use log::warn;
use std::fs::{File, OpenOptions};
use std::io::Write;

pub(super) fn chat_agent_mismatch_warning(session_name: &str, previous: Option<&str>) -> String {
    let session_name = sanitize_display_text(session_name);
    match previous {
        Some(previous) => {
            let previous = sanitize_display_text(previous);
            format!(
                "Warning: session '{session_name}' was born with chat agent '{previous}'; its recorded system prompt stays as is"
            )
        }
        None => format!(
            "Warning: session '{session_name}' was born with inline chat instructions; its recorded system prompt stays as is"
        ),
    }
}

impl RequestContext {
    /// The agent whose configuration answers a chat turn: the delegate while
    /// one is engaged and not swapped in, otherwise whatever sits in `agent`.
    pub(crate) fn chat_agent(&self) -> Option<&Agent> {
        match &self.delegate {
            Some(delegate) if delegate.parked.is_none() => Some(&delegate.agent),
            _ => self.agent.as_ref(),
        }
    }

    /// Swaps the delegate into the agent slot, tool scope and RAG for one
    /// chat turn, parking the graph agent's in the `Delegate`. The tool
    /// tracker, session and supervisor stay put. Returns false when there is
    /// no delegate or it is already swapped in.
    pub(crate) fn enter_delegate_turn(&mut self) -> bool {
        let Some(delegate) = self.delegate.as_mut() else {
            return false;
        };
        if delegate.parked.is_some() {
            return false;
        }
        let agent = self
            .agent
            .as_mut()
            .expect("a delegate is only engaged under a graph agent");
        std::mem::swap(agent, &mut delegate.agent);
        delegate.parked = Some(Parked {
            functions: std::mem::replace(
                &mut self.tool_scope.functions,
                std::mem::take(&mut delegate.functions),
            ),
            mcp_runtime: std::mem::replace(
                &mut self.tool_scope.mcp_runtime,
                std::mem::take(&mut delegate.mcp_runtime),
            ),
            rag: std::mem::replace(&mut self.rag, delegate.rag.take()),
            rag_key: std::mem::replace(&mut self.rag_key, delegate.rag_key.take()),
        });
        self.refresh_mcp_tool_filters();
        true
    }

    /// Undoes `enter_delegate_turn`; a no-op when the delegate is not
    /// swapped in.
    pub(crate) fn leave_delegate_turn(&mut self) {
        let Some(delegate) = self.delegate.as_mut() else {
            return;
        };
        let Some(parked) = delegate.parked.take() else {
            return;
        };
        let agent = self
            .agent
            .as_mut()
            .expect("a delegate is only engaged under a graph agent");
        std::mem::swap(agent, &mut delegate.agent);
        delegate.functions = std::mem::replace(&mut self.tool_scope.functions, parked.functions);
        delegate.mcp_runtime =
            std::mem::replace(&mut self.tool_scope.mcp_runtime, parked.mcp_runtime);
        delegate.rag = std::mem::replace(&mut self.rag, parked.rag);
        delegate.rag_key = std::mem::replace(&mut self.rag_key, parked.rag_key);
        self.refresh_mcp_tool_filters();
    }

    /// The delegate agent from whichever slot currently holds it: `agent`
    /// while it is swapped in for a turn, `delegate.agent` otherwise.
    pub(super) fn delegate_agent_mut(&mut self) -> Option<&mut Agent> {
        let delegate = self.delegate.as_mut()?;
        if delegate.parked.is_some() {
            self.agent.as_mut()
        } else {
            Some(&mut delegate.agent)
        }
    }

    pub fn init_agent_shared_variables(&mut self) -> Result<()> {
        let agent = match self.agent.as_mut() {
            Some(v) => v,
            None => return Ok(()),
        };
        if !agent.defined_variables().is_empty() && agent.shared_variables().is_empty() {
            let new_variables = Agent::init_agent_variables(
                agent.defined_variables(),
                self.agent_variables.as_ref(),
                self.info_flag,
                self.self_agent_id.is_none(),
                self.prompter.as_ref(),
            )?;
            agent.set_shared_variables(new_variables);
        }
        if !self.info_flag {
            agent.update_shared_dynamic_instructions(false, self.app.config.tool_timeout)?;
        }
        Ok(())
    }

    pub fn init_agent_session_variables(&mut self, new_session: bool) -> Result<()> {
        // Between turns the graph agent owns the slot; the leave makes sure.
        self.leave_delegate_turn();
        let (agent, session) = match (self.agent.as_mut(), self.session.as_mut()) {
            (Some(agent), Some(session)) => (agent, session),
            _ => return Ok(()),
        };
        if new_session {
            let shared_variables = agent.shared_variables().clone();
            let session_variables =
                if !agent.defined_variables().is_empty() && shared_variables.is_empty() {
                    let new_variables = Agent::init_agent_variables(
                        agent.defined_variables(),
                        self.agent_variables.as_ref(),
                        self.info_flag,
                        self.self_agent_id.is_none(),
                        self.prompter.as_ref(),
                    )?;
                    agent.set_shared_variables(new_variables.clone());
                    new_variables
                } else {
                    shared_variables
                };
            agent.set_session_variables(session_variables);
            if !self.info_flag {
                agent.update_session_dynamic_instructions(None, self.app.config.tool_timeout)?;
            }
            session.sync_agent(agent);
        } else {
            let variables = session.agent_variables();
            agent.set_session_variables(variables.clone());
            agent.update_session_dynamic_instructions(
                Some(session.agent_instructions().to_string()),
                self.app.config.tool_timeout,
            )?;
        }
        self.init_delegate_session_variables(new_session)
    }

    /// Seats the delegate's session variables the way the graph agent's are
    /// seated above. Runs after `sync_agent` so the session's prompt ends as
    /// the delegate's. A resumed session that was born under a different
    /// chat agent (or inline instructions) keeps its recorded prompt; the
    /// delegate answers with its shared variables from here on.
    ///
    /// The delegate's shared variables are seeded here rather than at engage
    /// when a session name was given, so a resumed session seats its recorded
    /// values without ever prompting for them. Whether seeding may prompt is
    /// the delegate's engage-time `interactive`, not the context's current
    /// child identity: `use_agent` resets that identity before seating, and a
    /// child context's delegate must stay non-interactive through it.
    pub(super) fn init_delegate_session_variables(&mut self, new_session: bool) -> Result<()> {
        // `init_agent_session_variables` has already left before calling
        // this; the leave here is the belt to that one's braces.
        self.leave_delegate_turn();
        let (Some(delegate), Some(session)) = (self.delegate.as_mut(), self.session.as_mut())
        else {
            return Ok(());
        };
        let agent = &mut delegate.agent;
        let tool_timeout = self.app.config.tool_timeout;
        let graph_agent = self.agent.as_ref();
        let chat_variables = graph_agent
            .and_then(|graph_agent| graph_agent.graph_session())
            .map(|block| &block.chat.variables);
        // A missing variable is the chat agent's, not the graph agent's; the
        // error says so the way the engage-time failure does.
        let graph_agent_name = graph_agent.map(Agent::name).unwrap_or_default();
        let engage_failure = || chat_agent_engage_failure(&delegate.name, graph_agent_name);
        let interactive = delegate.interactive;
        let prompter = self.prompter.as_ref();
        if new_session {
            seed_delegate_shared_variables(
                agent,
                chat_variables,
                self.info_flag,
                interactive,
                prompter,
            )
            .with_context(engage_failure)?;
            agent.set_session_variables(agent.shared_variables().clone());
            if !self.info_flag {
                agent.update_session_dynamic_instructions(None, tool_timeout)?;
            }
            session.sync_chat_agent(agent);
        } else if session.chat_agent() == Some(delegate.name.as_str()) {
            agent.set_session_variables(session.chat_agent_variables().clone());
            agent.update_session_dynamic_instructions(
                Some(session.chat_agent_instructions().to_string()),
                tool_timeout,
            )?;
        } else {
            let previous = session.chat_agent().map(str::to_string);
            seed_delegate_shared_variables(
                agent,
                chat_variables,
                self.info_flag,
                interactive,
                prompter,
            )
            .with_context(engage_failure)?;
            agent.set_session_variables(agent.shared_variables().clone());
            if !self.info_flag {
                agent.update_session_dynamic_instructions(None, tool_timeout)?;
            }
            session.sync_chat_agent(agent);
            // Without a new exchange nothing else dirties the session, and
            // the re-seated triple would never reach disk.
            session.mark_dirty();
            let warning = chat_agent_mismatch_warning(session.name(), previous.as_deref());
            eprintln!("{warning}");
            warn!("{warning}");
        }
        Ok(())
    }

    pub fn set_save_session_on_session(&mut self, value: Option<bool>) -> bool {
        match self.session.as_mut() {
            Some(session) => {
                session.set_save_session(value);
                true
            }
            None => false,
        }
    }

    pub fn set_compression_threshold_on_session(&mut self, value: Option<usize>) -> bool {
        match self.session.as_mut() {
            Some(session) => {
                session.set_compression_threshold(value);
                true
            }
            None => false,
        }
    }

    pub fn set_compression_keep_last_on_session(&mut self, value: Option<usize>) -> bool {
        match self.session.as_mut() {
            Some(session) => {
                session.set_compression_keep_last(value);
                true
            }
            None => false,
        }
    }

    pub fn set_max_output_tokens_on_role_like(&mut self, value: Option<isize>) -> bool {
        match self.role_like_mut() {
            Some(role_like) => {
                let mut model = role_like.model().clone();
                model.set_max_tokens(value, true);
                role_like.set_model(model);
                true
            }
            None => false,
        }
    }

    pub fn save_message(&mut self, app: &AppConfig, input: &Input, output: &str) -> Result<()> {
        let mut input = input.clone();
        input.clear_patch();
        if let Some(session) = input.session_mut(&mut self.session) {
            session.add_message(&input, output)?;
            return Ok(());
        }

        if !app.save {
            return Ok(());
        }
        let mut file = self.open_message_file()?;
        if output.is_empty() && input.tool_calls().is_none() {
            return Ok(());
        }
        let now = now();
        let summary = input.summary();
        let raw_input = input.raw();
        let scope = if self.agent.is_none() {
            let role_name = if input.role().is_derived() {
                None
            } else {
                Some(input.role().name())
            };
            match (role_name, input.rag_name()) {
                (Some(role), Some(rag_name)) => format!(" ({role}#{rag_name})"),
                (Some(role), _) => format!(" ({role})"),
                (None, Some(rag_name)) => format!(" (#{rag_name})"),
                _ => String::new(),
            }
        } else {
            String::new()
        };
        let tool_calls = match input.tool_calls() {
            Some(MessageContentToolCalls {
                tool_results, text, ..
            }) => {
                let mut lines = vec!["<tool_calls>".to_string()];
                if !text.is_empty() {
                    lines.push(text.clone());
                }
                lines.push(serde_json::to_string(&tool_results).unwrap_or_default());
                lines.push("</tool_calls>\n".to_string());
                lines.join("\n")
            }
            None => String::new(),
        };
        let output = format!(
            "# CHAT: {summary} [{now}]{scope}\n{raw_input}\n--------\n{tool_calls}{output}\n--------\n\n",
        );
        file.write_all(output.as_bytes())
            .with_context(|| "Failed to save message")
    }

    fn open_message_file(&self) -> Result<File> {
        let path = self.messages_file();
        ensure_parent_exists(&path)?;
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .with_context(|| format!("Failed to create/append {}", path.display()))
    }

    pub fn after_chat_completion(
        &mut self,
        app: &AppConfig,
        input: &Input,
        output: &str,
        tool_results: &[ToolResult],
    ) -> Result<()> {
        if !tool_results.is_empty() {
            return Ok(());
        }
        self.record_chat_completion(app, input, output, tool_results)?;
        if input.session(&self.session).is_some() {
            self.checkpoint_session_to_disk(app.dry_run)?;
        }
        Ok(())
    }

    pub(crate) fn record_chat_completion(
        &mut self,
        app: &AppConfig,
        input: &Input,
        output: &str,
        tool_results: &[ToolResult],
    ) -> Result<()> {
        if !tool_results.is_empty() {
            return Ok(());
        }
        self.last_message = Some(LastMessage::new(input.clone(), output.to_string()));
        if !app.dry_run {
            self.save_message(app, input, output)?;
        }
        self.skill_registry.sweep_auto_unload();
        Ok(())
    }

    /// Records a graph run as a chat exchange plus the session's `last_run`;
    /// `None` clears a stale record from an earlier run.
    pub(crate) fn record_graph_run(
        &mut self,
        app: &AppConfig,
        input: &Input,
        output: &str,
        last_run: Option<graph::LastRun>,
    ) -> Result<()> {
        self.record_chat_completion(app, input, output, &[])?;
        if !app.dry_run
            && let Some(session) = input.session_mut(&mut self.session)
        {
            session.set_last_run(last_run);
        }
        if input.session(&self.session).is_some() {
            self.checkpoint_session_to_disk(app.dry_run)?;
        }
        Ok(())
    }

    /// Whether the in-flight tool rounds have grown large enough to commit
    /// mid-loop: either on their own (a quarter of the model window) or
    /// because the whole prompt they belong to is already at the safety
    /// valve, where only committed messages can be compressed. The valve
    /// branch is latched: once it has checkpointed, it stays quiet until
    /// the session shrinks below `valve_checkpoint_floor`, since committing
    /// more rounds cannot lower a prompt that is already over the valve.
    pub(super) fn tool_loop_checkpoint_due(&self, input: &Input) -> Option<CheckpointTrigger> {
        let tool_calls = input.tool_calls().as_ref()?;
        let session = input.session(&self.session)?;
        if self.app.config.dry_run || input.regenerate() || input.continue_output().is_some() {
            return None;
        }
        let model = session.model();
        let in_flight = model.tool_calls_tokens(tool_calls);
        if in_flight < TOOL_LOOP_CHECKPOINT_MIN_TOKENS {
            return None;
        }
        if in_flight >= tool_loop_checkpoint_tokens(model.max_input_tokens()) {
            return Some(CheckpointTrigger::InFlightShare);
        }
        if self
            .valve_checkpoint_floor
            .is_some_and(|floor| session.tokens() >= floor)
        {
            return None;
        }
        let limit = valve_limit(
            self.app.config.compression_safety_valve,
            model.max_input_tokens(),
        )?;
        (self
            .last_prompt_token_usage
            .unwrap_or(0)
            .max(session.tokens() + in_flight)
            >= limit)
            .then_some(CheckpointTrigger::SafetyValve)
    }

    /// Commits the in-flight tool rounds to the session as a completed turn
    /// (User + Tool + Assistant checkpoint text) so the next auto-compress
    /// can fold them, and returns the input that resumes the loop. Returns
    /// the input unchanged with `None` when no checkpoint is due.
    pub fn maybe_checkpoint_tool_loop(
        &mut self,
        input: Input,
    ) -> Result<(Input, Option<ToolLoopCheckpoint>)> {
        let Some(trigger) = self.tool_loop_checkpoint_due(&input) else {
            return Ok((input, None));
        };
        let mut committed = input.clone();
        committed.clear_patch();
        let Some(session) = committed.session_mut(&mut self.session) else {
            return Ok((input, None));
        };
        let committed_results = committed
            .tool_calls()
            .as_ref()
            .map_or(0, |v| v.tool_results.len());
        session.add_message(&committed, TOOL_LOOP_CHECKPOINT_TEXT)?;
        let committed_tokens = committed
            .tool_calls()
            .as_ref()
            .map_or(0, |v| session.model().tool_calls_tokens(v));
        if trigger == CheckpointTrigger::SafetyValve {
            self.valve_checkpoint_floor = Some(session.tokens());
        }
        // A mid-loop checkpoint; `Session::save` leaves the session dirty,
        // so the final flush at the end of the turn reports the failure.
        let _ = self.checkpoint_session_to_disk(self.app.config.dry_run);
        self.last_message = Some(LastMessage::new(
            committed,
            TOOL_LOOP_CHECKPOINT_TEXT.to_string(),
        ));
        debug!(
            "tool-loop checkpoint: {committed_results} tool results ({committed_tokens} est tokens) committed"
        );
        Ok((
            input.into_checkpoint_continuation(self),
            Some(ToolLoopCheckpoint {
                committed_results,
                committed_tokens,
            }),
        ))
    }
}

/// Floor below which a mid-loop checkpoint never fires, so short tool
/// loops on small-window models keep their single-turn shape.
pub(super) const TOOL_LOOP_CHECKPOINT_MIN_TOKENS: usize = 2_000;

/// Which bound the in-flight tool rounds crossed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CheckpointTrigger {
    InFlightShare,
    SafetyValve,
}

/// What a mid-loop checkpoint committed to the session.
pub struct ToolLoopCheckpoint {
    pub committed_results: usize,
    pub committed_tokens: usize,
}

#[cfg(test)]
mod tests;
