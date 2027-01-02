use super::{RequestContext, check_builtin_session_name, effective_max_concurrent_jobs};
use crate::config::notices::NoticeChange;
use crate::config::rag_cache::RagCache;
use crate::config::run_stats::{RunCallOutcome, RunStats};
use crate::config::session::{SessionScope, session_scope_dirs};
use crate::config::todo_state::TodoState;
use crate::config::{
    AGENTS_DIR_NAME, AppConfig, CommandPrefix, MESSAGES_FILE_NAME, McpListing, McpToolAccess,
    RoleLike, StateFlags, UiKind, UiMode, paths,
};
use crate::events::{self, Event, Origin};
use crate::function::FunctionDeclaration;
use crate::prompt::{PromptAction, PromptAnswer, PromptRequest};
use crate::supervisor::Supervisor;
use crate::supervisor::escalation::EscalationQueue;
use crate::supervisor::mailbox::Inbox;
use crate::supervisor::notification::MID_TURN_REPLY_RULE;
use crate::utils::{AbortSignal, UserInterrupt, create_abort_signal, get_env_name};
use anyhow::{Result, bail};
use colored::Colorize;
use parking_lot::RwLock;
use std::borrow::Cow;
use std::env;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::SystemTime;

/// Why a wait on background work hands the turn back early.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wake {
    UserMessage,
    Steer,
}

impl Wake {
    pub(crate) fn status(self) -> &'static str {
        match self {
            Wake::UserMessage => "user_message",
            Wake::Steer => "steer",
        }
    }

    /// The message of a `tool` wait that returned early: why, then `still_running`, then
    /// when to `resume` the wait.
    pub(crate) fn early_return_message(
        self,
        tool: &str,
        still_running: &str,
        resume: &str,
    ) -> String {
        match self {
            Wake::UserMessage => format!(
                "{tool} returned early because the user sent you a message. \
                 {MID_TURN_REPLY_RULE} {still_running}: after your reply, {resume}."
            ),
            Wake::Steer => format!(
                "{tool} returned early because a steer from another session arrived; it is \
                 in this tool round's notifications. {still_running}: once you have dealt \
                 with the steer, {resume}."
            ),
        }
    }
}

impl RequestContext {
    /// Asks the human through this context's prompter, unless an earlier
    /// "Yes for this session" already answered the same tool confirm; that
    /// answer is replayed and published as automatic.
    pub(crate) fn prompt(&self, req: PromptRequest) -> Result<PromptAnswer> {
        if self.prompt_memory.auto_answer(&req) == Some(true) {
            let answer = PromptAnswer::Confirmed(true);
            events::bus().publish(req.requested_event());
            events::bus().publish(req.answered_event(&answer, true));
            return Ok(answer);
        }
        crate::prompt::ask(self.prompter.as_ref(), req)
    }

    /// A request from this context: fresh id, no tool or job, this origin.
    pub(crate) fn prompt_request(
        &self,
        action: PromptAction,
        question: impl Into<String>,
        options: Vec<String>,
        default: Option<serde_json::Value>,
    ) -> PromptRequest {
        PromptRequest {
            options,
            default,
            ..PromptRequest::new(action, question, Origin::from(self))
        }
    }

    pub(crate) fn update_app_config(&mut self, update: impl FnOnce(&mut AppConfig)) {
        let mut app_config = (*self.app.config).clone();
        update(&mut app_config);

        let mut app_state = (*self.app).clone();
        app_state.config = Arc::new(app_config);
        self.app = Arc::new(app_state);
        self.app
            .mesh
            .command_prefix()
            .store(self.app.config.command_prefix);
    }

    pub fn command_prefix(&self) -> CommandPrefix {
        self.app.config.command_prefix
    }

    /// What kind of surface answers this run's prompts, exported to tools
    /// as `COYOTE_UI`: headless when no human is present, the full-screen
    /// UI while it owns the terminal, the REPL otherwise. An interactive
    /// run configured for the full-screen UI already counts as `Tui`
    /// before the loop takes the terminal, so the dispatch in `main` and
    /// the tools it starts on the way agree with what is about to start.
    /// A prompt run with a human present stays `Repl` whatever the config
    /// says. Who owns the interrupt is a separate question, answered by
    /// `interrupt_policy` from the terminal's actual owner.
    pub(crate) fn ui_kind(&self) -> UiKind {
        match UiKind::current() {
            UiKind::Repl
                if self.working_mode.is_repl() && self.app.config.ui == Some(UiMode::Tui) =>
            {
                UiKind::Tui
            }
            kind => kind,
        }
    }

    pub fn render_hints<'a>(&self, text: &'a str) -> Cow<'a, str> {
        self.command_prefix().render_hints(text)
    }

    pub fn root_escalation_queue(&self) -> Option<&Arc<EscalationQueue>> {
        self.escalation_queue.as_ref()
    }

    /// A context that carries a session signal was handed the turn's interrupt
    /// on purpose: the root turn, or an agent node running inline in a graph
    /// turn. A background child from `agent__spawn` carries none, so a bare
    /// SIGINT is not its interrupt; its completions and collects end only when
    /// the work finishes, it is cancelled, or an escalation is pending.
    pub(crate) fn user_interrupts_here(&self) -> bool {
        self.self_agent_id.is_none() || self.session_abort.is_some()
    }

    /// Why a wait on background work should hand the turn back now, if it should: the
    /// user sent a message mid-turn, or a steer was filed that the model has not been
    /// handed, and this context answers the user. The work waited on keeps running.
    pub(crate) fn wake_reason(&self) -> Option<Wake> {
        if !self.user_interrupts_here() {
            return None;
        }
        if self.notification_queue.has_user_message() {
            Some(Wake::UserMessage)
        } else if self.steer_waiting() {
            Some(Wake::Steer)
        } else {
            None
        }
    }

    /// Whether the steer epoch moved since this context last looked and an open steer
    /// is unhanded. Finding none settles the epoch, so the store is read again only once
    /// it moves; the epoch restarts with its store, so it is compared only for change.
    fn steer_waiting(&self) -> bool {
        if self.steers_withheld() {
            return false;
        }
        let epoch = self.app.mesh.steer_epoch();
        if epoch == self.steers_seen_epoch.load(Ordering::Relaxed) {
            return false;
        }
        let waiting = !self.unhanded_steers(SystemTime::now()).is_empty();
        if !waiting {
            self.steers_seen_epoch.store(epoch, Ordering::Relaxed);
        }
        waiting
    }

    /// The full-screen UI reads the keyboard itself and turns Esc into an
    /// abort, so the derivation says `NotOwned` while it runs; the spinner
    /// entry point enforces the same rule for sites that pass a literal.
    /// Until the loop has taken the terminal nothing else answers a key,
    /// so a run merely configured for the full-screen UI keeps SIGINT
    /// armed on the spinners it starts on the way in.
    pub(crate) fn interrupt_policy(&self) -> UserInterrupt {
        if self.user_interrupts_here() && !crate::tui::active() {
            UserInterrupt::Owned
        } else {
            UserInterrupt::NotOwned
        }
    }

    /// The signal to run a long operation under when the caller has none of
    /// its own. A background child's work must stay cancellable through the
    /// signal `agent__cancel` and the idle-prompt Ctrl-C set, since its
    /// spinners carry no SIGINT listener; the root turn gets a fresh signal
    /// that nothing sets, so only the user's Ctrl-C ends the operation. The
    /// spinner consults the signal only when stdout is a terminal; headless
    /// runs (`-e`, ACP, non-TTY parents) are bounded by the MCP initialize
    /// bound instead.
    pub(crate) fn work_abort(&self) -> AbortSignal {
        self.task_abort.clone().unwrap_or_else(create_abort_signal)
    }

    pub fn ensure_root_escalation_queue(&mut self) -> Arc<EscalationQueue> {
        self.escalation_queue
            .get_or_insert_with(|| Arc::new(EscalationQueue::new()))
            .clone()
    }

    pub fn begin_run_stats(&mut self) -> Arc<RunStats> {
        self.run_stats.clone()
    }

    /// Records one attempted model call on the run's accumulator.
    pub fn record_run_call(&self, outcome: RunCallOutcome) {
        self.run_stats.record_outcome(outcome);
    }

    pub fn ensure_inbox(&mut self) -> Arc<Inbox> {
        self.inbox
            .get_or_insert_with(|| Arc::new(Inbox::new()))
            .clone()
    }

    /// The supervisor this context holds, installing a budget-less one when it has none:
    /// no agent spawns, jobs capped as the config for this context allows. That is the
    /// shape a top-level context gets the first time it backgrounds a job.
    pub fn ensure_supervisor(&mut self) -> Arc<RwLock<Supervisor>> {
        self.ensure_supervisor_with_jobs_cap(None)
    }

    /// `max_jobs` is for a caller that has already resolved the cap, as the driver has for
    /// a child whose agent config it holds; `None` falls back to this context's own config.
    pub fn ensure_supervisor_with_jobs_cap(
        &mut self,
        max_jobs: Option<usize>,
    ) -> Arc<RwLock<Supervisor>> {
        if let Some(sup) = self.supervisor.as_ref() {
            return Arc::clone(sup);
        }
        let max_jobs = max_jobs.unwrap_or_else(|| {
            effective_max_concurrent_jobs(self.agent.as_ref(), &self.app.config)
        });
        let sup = Arc::new(RwLock::new(
            Supervisor::new(0, 0).with_max_concurrent_jobs(max_jobs),
        ));
        self.supervisor = Some(Arc::clone(&sup));
        sup
    }

    pub fn rag_cache(&self) -> &Arc<RagCache> {
        &self.app.rag_cache
    }

    pub fn todo(&self) -> &TodoState {
        &self.todo
    }

    /// The only way to change todo state. Afterwards it always mirrors the
    /// state into the session (Session::sync_todo_state is equality-guarded,
    /// so an unchanged state never dirties it), and publishes TodoUpdated
    /// (root context only) when the list changed.
    pub fn edit_todos<R>(&mut self, f: impl FnOnce(&mut TodoState) -> R) -> R {
        let before = self.todo.list_rev();
        let out = f(&mut self.todo);
        self.sync_todo_state_to_session();
        if self.todo.list_rev() != before {
            self.publish_todo_update();
        }
        out
    }

    /// Eagerly mirrors todo state into the session copy so every save path
    /// (`.save session`, exit-time dirty save, flush) serializes the current
    /// state without each needing its own sync step.
    fn sync_todo_state_to_session(&mut self) {
        if let Some(session) = self.session.as_mut() {
            session.sync_todo_state(&self.todo);
        }
    }

    /// A read or dismiss that changed the store marks the session
    /// incidentally dirty: it reaches a file the session already has on the
    /// next flush or exit, but never asks to save or creates a file on its
    /// own. A notice that only arrived rides along with whatever saves the
    /// session next.
    pub(crate) fn apply_notice_changes(&mut self, changes: impl IntoIterator<Item = NoticeChange>) {
        let mut changed = false;
        let mut user_changed = false;
        for change in changes {
            let filed = matches!(change, NoticeChange::Filed(_));
            if self.notices.apply(change) {
                changed = true;
                user_changed |= !filed;
            }
        }
        if !changed {
            return;
        }
        if let Some(session) = self.session.as_mut() {
            session.sync_notices(&self.notices);
            if user_changed {
                session.mark_incidental_dirty();
            }
        }
    }

    /// Only the root context drives the todo panel; a child agent's todo list
    /// is its own and would otherwise overwrite the user's.
    fn publish_todo_update(&self) {
        if self.self_agent_id.is_none() {
            events::bus().publish(Event::TodoUpdated {
                list: self.todo.list().clone(),
            });
        }
    }

    pub fn state(&self) -> StateFlags {
        let mut flags = StateFlags::empty();
        if let Some(session) = &self.session {
            if session.is_empty() {
                flags |= StateFlags::SESSION_EMPTY;
            } else {
                flags |= StateFlags::SESSION;
            }
            if session.role_name().is_some() {
                flags |= StateFlags::ROLE;
            }
        } else if self.role.is_some() {
            flags |= StateFlags::ROLE;
        }
        if self.agent.is_some() {
            flags |= StateFlags::AGENT;
        }
        if self.rag.is_some() {
            flags |= StateFlags::RAG;
        }
        if self.app.config.function_calling_support {
            flags |= StateFlags::FUNCTION_CALLING;
        }
        if self.auto_continue_config().enabled {
            flags |= StateFlags::AUTO_CONTINUE;
        }
        if self.resolved_skills_enabled() {
            flags |= StateFlags::SKILLS_ENABLED;
        }
        flags
    }

    pub fn resolved_skills_enabled(&self) -> bool {
        if let Some(agent) = &self.agent
            && let Some(value) = agent.skills_enabled()
        {
            return value;
        }
        let app = &self.app.config;
        self.session
            .as_ref()
            .and_then(|s| s.skills_enabled())
            .or_else(|| self.role.as_ref().and_then(|r| r.skills_enabled()))
            .unwrap_or(app.skills_enabled)
    }

    pub fn messages_file(&self) -> PathBuf {
        match &self.agent {
            None => match env::var(get_env_name("messages_file")) {
                Ok(value) => PathBuf::from(value),
                Err(_) => paths::cache_dir().join(MESSAGES_FILE_NAME),
            },
            Some(agent) => paths::cache_dir()
                .join(AGENTS_DIR_NAME)
                .join(agent.name())
                .join(MESSAGES_FILE_NAME),
        }
    }

    pub fn sessions_dir(&self) -> PathBuf {
        self.sessions_dir_for(SessionScope::Global)
    }

    pub fn sessions_dir_for(&self, scope: SessionScope) -> PathBuf {
        let (workspace, global) = session_scope_dirs(self.agent.as_ref().map(|a| a.name()));
        match scope {
            SessionScope::Workspace => workspace,
            SessionScope::Global => global,
        }
    }

    pub(super) fn refuse_builtin_named_session(&self, name: Option<&str>) -> Result<()> {
        match &self.agent {
            Some(agent) => check_builtin_session_name(agent, name),
            None => Ok(()),
        }
    }

    pub fn session_file(&self, name: &str) -> PathBuf {
        self.session_file_for(name, SessionScope::Global)
    }

    pub fn session_file_for(&self, name: &str, scope: SessionScope) -> PathBuf {
        let dir = self.sessions_dir_for(scope);
        match name.split_once("/") {
            Some((subdir, name)) => dir.join(subdir).join(format!("{name}.yaml")),
            None => dir.join(format!("{name}.yaml")),
        }
    }

    /// Workspace shadows global; a name found in neither resolves to the
    /// global path so new sessions default to the global scope.
    pub fn resolve_session_file(&self, name: &str) -> (PathBuf, SessionScope) {
        let workspace = self.session_file_for(name, SessionScope::Workspace);
        if workspace.exists() {
            return (workspace, SessionScope::Workspace);
        }
        (
            self.session_file_for(name, SessionScope::Global),
            SessionScope::Global,
        )
    }

    pub fn rag_file(&self, name: &str) -> PathBuf {
        match &self.agent {
            Some(agent) => paths::agent_rag_file(agent.name(), name),
            None => paths::rags_dir().join(format!("{name}.yaml")),
        }
    }

    pub fn role_info(&self) -> Result<String> {
        if let Some(session) = &self.session {
            if session.role_name().is_some() {
                let role = session.to_role();
                Ok(role.export())
            } else {
                bail!("No session role")
            }
        } else if let Some(role) = &self.role {
            Ok(role.export())
        } else {
            bail!("No role")
        }
    }

    pub fn agent_info(&self) -> Result<String> {
        if let Some(agent) = &self.agent {
            agent.export()
        } else {
            bail!("No agent")
        }
    }

    pub fn agent_banner(&self) -> Result<String> {
        if let Some(agent) = &self.agent {
            Ok(agent.banner())
        } else {
            bail!("No agent")
        }
    }

    pub fn rag_info(&self) -> Result<String> {
        if let Some(rag) = &self.rag {
            rag.export()
        } else {
            bail!("No RAG")
        }
    }

    fn ensure_auto_continue_enabled(&self) -> Result<()> {
        if !self.auto_continue_config().enabled {
            bail!(
                "{}",
                self.render_hints(
                    "Auto-continuation is disabled. Enable it by setting `auto_continue: true` in your config or running `.set auto_continue true`."
                )
            );
        }
        Ok(())
    }

    pub fn todo_info(&self) -> Result<String> {
        self.ensure_auto_continue_enabled()?;

        if self.todo.list().model_view_is_empty() {
            return Ok("No todos in the running list.\n".to_string());
        }

        let mut out = self.todo.list().render_for_model();
        out.push('\n');
        Ok(out)
    }

    pub fn todo_markdown(&self) -> Result<String> {
        self.ensure_auto_continue_enabled()?;

        if self.todo.list().is_empty() {
            return Ok("No todos in the running list.\n".to_string());
        }

        let mut out = self.todo.list().render_markdown();
        out.push('\n');
        Ok(out)
    }

    pub fn tools_info(&self) -> Result<String> {
        if !self.app.config.function_calling_support {
            bail!(
                "{}",
                self.render_hints(
                    "Function calling is disabled. Enable it by setting `function_calling_support: true` in your config or running `.set function_calling_support true`."
                )
            );
        }
        match self.next_request_tools()? {
            None => Ok("No tools enabled for the next request.\n".to_string()),
            Some(functions) => {
                let mut names: Vec<&str> = functions.iter().map(|f| f.name.as_str()).collect();
                names.sort_unstable();
                let mut out = format!(
                    "Tools enabled for the next request: {}\n\n",
                    functions.len()
                );

                for name in names {
                    out.push_str("  ");
                    out.push_str(name);
                    out.push('\n');
                }

                Ok(out)
            }
        }
    }

    /// The tools the next request declares, as `.info tools` lists them.
    pub(super) fn next_request_tools(&self) -> Result<Option<Vec<FunctionDeclaration>>> {
        let (role, _) = self.extract_role_impl(&self.app.config, false)?;
        Ok(self.select_functions(&role))
    }

    pub async fn mcp_server_info(&self, name: &str) -> Result<String> {
        let detail = self.mcp_server_detail(name).await?;
        let mut capabilities: Vec<String> = vec![];
        if detail.serves_tools {
            capabilities.push("tools".to_string());
        }
        if detail.resources != McpListing::NotDeclared {
            let count = detail.resources.count() + detail.resource_templates.count();
            let any_failed =
                [detail.resources, detail.resource_templates].contains(&McpListing::Failed);
            if count > 0 {
                capabilities.push(format!("resources ({count})"));
            } else if any_failed {
                capabilities.push("resources (declared, list failed)".to_string());
            }
        }
        match detail.prompts {
            McpListing::NotDeclared | McpListing::Listed(0) => {}
            McpListing::Listed(count) => capabilities.push(format!("prompts ({count})")),
            McpListing::Failed => capabilities.push("prompts (declared, list failed)".to_string()),
        }

        const INFO_LABEL_WIDTH: usize = 15;
        let mut out = String::new();
        out.push_str(&format!(
            "{:<INFO_LABEL_WIDTH$}{name} ({}, connected)\n",
            "server", detail.transport
        ));
        out.push_str(&format!(
            "{:<INFO_LABEL_WIDTH$}{}\n",
            "capabilities",
            capabilities.join(", ")
        ));

        let layers: Vec<(String, String)> = detail
            .filter_layers
            .iter()
            .map(|(source, patterns)| (format!("{source}:"), patterns.join(" | ")))
            .collect();
        if layers.is_empty() {
            out.push_str(&format!(
                "{:<INFO_LABEL_WIDTH$}(none, all tools allowed)\n",
                "filter layers"
            ));
        } else {
            let label_width = layers
                .iter()
                .map(|(label, _)| label.chars().count())
                .max()
                .unwrap_or_default()
                + 2;
            for (i, (label, patterns)) in layers.iter().enumerate() {
                if i == 0 {
                    out.push_str(&format!("{:<INFO_LABEL_WIDTH$}", "filter layers"));
                } else {
                    out.push_str(&" ".repeat(INFO_LABEL_WIDTH));
                }
                out.push_str(&format!("{label:<label_width$}{patterns}\n"));
            }
        }

        let allowed = detail
            .tools
            .iter()
            .filter(|tool| matches!(tool.access, McpToolAccess::Allowed(_)))
            .count();
        out.push_str(&format!(
            "\ntools ({allowed} allowed / {} total)\n",
            detail.tools.len()
        ));
        let name_width = detail
            .tools
            .iter()
            .map(|tool| tool.name.chars().count())
            .max()
            .unwrap_or_default();
        let allowed_marker = "✓".green().bold().to_string();
        let hidden_marker = "✗".red().bold().to_string();
        for tool in &detail.tools {
            let name = &tool.name;
            match &tool.access {
                McpToolAccess::Allowed(matches) if matches.is_empty() => {
                    out.push_str(&format!("  {allowed_marker} {name}\n"));
                }
                McpToolAccess::Allowed(matches) => {
                    let chain: Vec<String> = matches
                        .iter()
                        .map(|(pattern, layer)| format!("{pattern} ({layer})"))
                        .collect();
                    out.push_str(&format!(
                        "  {allowed_marker} {name:<name_width$}  {}\n",
                        chain.join(" ∧ ")
                    ));
                }
                McpToolAccess::Hidden(layer) => out.push_str(&format!(
                    "  {hidden_marker} {name:<name_width$}  hidden by {layer} layer\n"
                )),
            }
        }
        for (layer, pattern) in &detail.dead_patterns {
            out.push_str(&format!(
                "⚠ {layer} pattern '{pattern}' matches no allowed tools\n"
            ));
        }

        Ok(out)
    }
}

#[cfg(test)]
mod tests;
