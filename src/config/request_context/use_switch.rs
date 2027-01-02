use super::{
    Delegate, RequestContext, agent_mcp_servers_with, chat_agent_engage_failure,
    check_builtin_session_name, effective_max_concurrent_jobs, jobs_enabled, mesh_tools_available,
    seed_delegate_shared_variables,
};
use crate::config::child_sessions::{self, ChildSessionRoot};
use crate::config::rag_cache::RagKey;
use crate::config::session::Session;
use crate::config::todo_state::TodoState;
use crate::config::tool_scope::{McpRuntime, ToolScope};
use crate::config::{
    Agent, AgentVariables, AppConfig, Input, LastMessage, RoleLike, TEMP_SESSION_NAME, paths,
};
use crate::function::Functions;
use crate::graph;
use crate::hooks::{self, HookEvent};
use crate::prompt::PromptAction;
use crate::supervisor::Supervisor;
use crate::supervisor::notification::NotificationQueue;
use crate::utils::AbortSignal;
use anyhow::{Context, Result, bail};
use indoc::formatdoc;
use log::warn;
use parking_lot::RwLock;
use std::sync::Arc;

/// One supervisor serves every engaged agent, sized field by field to the
/// largest of them; `None` when no engaged agent can spawn and jobs are off.
fn supervisor_for<'a>(
    app: &AppConfig,
    agents: impl Iterator<Item = &'a Agent> + Clone,
) -> Option<Arc<RwLock<Supervisor>>> {
    let jobs_enabled = agents.clone().any(|a| jobs_enabled(Some(a), app));
    let should_init = agents.clone().any(|a| a.can_spawn_agents()) || jobs_enabled;
    let max_concurrent_agents = agents
        .clone()
        .map(|a| {
            if a.can_spawn_agents() {
                a.max_concurrent_agents()
            } else {
                0
            }
        })
        .max()
        .unwrap_or(0);
    let max_depth = agents
        .clone()
        .map(|a| a.max_agent_depth())
        .max()
        .unwrap_or(0);
    let max_jobs = agents
        .map(|a| effective_max_concurrent_jobs(Some(a), app))
        .max()
        .unwrap_or(0);
    should_init.then(|| {
        Arc::new(RwLock::new(
            Supervisor::new(max_concurrent_agents, max_depth).with_max_concurrent_jobs(max_jobs),
        ))
    })
}

/// What `use_session`'s own tool-pool rebuild ran with, once it has run.
struct SessionRebuild {
    mcp_servers: Option<Vec<String>>,
}

fn ensure_reasoning_effort_supported(agent: &Agent) -> Result<()> {
    if let Some(ref effort) = agent.reasoning_effort() {
        let levels = agent.model().reasoning_levels();
        if levels.is_empty() {
            bail!(
                "Agent has reasoning_effort '{}' configured but the model does not support reasoning effort",
                effort
            );
        }
        if !levels.iter().any(|l| l == effort) {
            bail!(
                "Agent's reasoning_effort '{}' is not valid for the model. Supported levels: {}",
                effort,
                levels.join(", ")
            );
        }
    }
    Ok(())
}

impl RequestContext {
    pub async fn use_role(
        &mut self,
        app: &AppConfig,
        name: &str,
        abort_signal: AbortSignal,
    ) -> Result<()> {
        let role = self.retrieve_role(app, name)?;
        let prefix = self.command_prefix();
        if let Some(session) = self.session.as_mut() {
            session.guard_empty(prefix)?;
        }

        let mcp_servers = if app.mcp_server_support {
            role.enabled_mcp_servers()
        } else {
            if role.enabled_mcp_servers().is_some() {
                eprintln!(
                    "{}",
                    formatdoc!(
                        "
                        This role uses MCP servers, but MCP support is disabled.
                        To enable it, exit the role and set 'mcp_server_support: true', then try again
                        "
                    )
                );
            }
            None
        };

        if let Some(ref effort) = role.reasoning_effort() {
            let levels = role.model().reasoning_levels();
            if levels.is_empty() {
                bail!(
                    "Role has reasoning_effort '{}' configured but the model does not support reasoning effort",
                    effort
                );
            }
            if !levels.iter().any(|l| l == effort) {
                bail!(
                    "Role's reasoning_effort '{}' is not valid for the model. Supported levels: {}",
                    effort,
                    levels.join(", ")
                );
            }
        }
        let prev_role = self.role.clone();
        let prev_session = self.session.clone();
        self.use_role_obj(role)?;
        if let Err(e) = self
            .rebuild_tool_scope(app, mcp_servers, abort_signal)
            .await
        {
            self.role = prev_role;
            self.session = prev_session;
            return Err(e);
        }
        Ok(())
    }

    pub async fn use_session(
        &mut self,
        app: &AppConfig,
        session_name: Option<&str>,
        abort_signal: AbortSignal,
    ) -> Result<()> {
        self.use_session_recording_rebuild(app, session_name, abort_signal, &mut None)
            .await
    }

    /// `use_session`, also reporting through `rebuilt` the tool-pool rebuild
    /// the session ran before seating, so a caller whose own pool was built
    /// under an authority the session failed to seat can rebuild the same
    /// way. It stays `None` when the session was refused before that rebuild.
    async fn use_session_recording_rebuild(
        &mut self,
        app: &AppConfig,
        session_name: Option<&str>,
        abort_signal: AbortSignal,
        rebuilt: &mut Option<SessionRebuild>,
    ) -> Result<()> {
        // Between turns the graph agent owns the slot; the leave makes sure,
        // and comes first so the session is born and synced under it.
        self.leave_delegate_turn();
        if self.session.is_some() {
            bail!(
                "Already in a session, please run '{}' first to exit the current session.",
                self.render_hints(".exit session")
            );
        }
        self.refuse_builtin_named_session(session_name)?;
        let mut session;
        let mut created_new_session = false;
        match session_name {
            None | Some(TEMP_SESSION_NAME) => {
                let session_file = self.session_file(TEMP_SESSION_NAME);
                if session_file.exists() {
                    child_sessions::unlink_parent_yaml(&session_file).with_context(|| {
                        format!("Failed to cleanup previous '{TEMP_SESSION_NAME}' session")
                    })?;
                }
                session = Some(Session::new_from_ctx(self, app, TEMP_SESSION_NAME)?);
                created_new_session = true;
            }
            Some(name) => {
                let (session_path, scope) = self.resolve_session_file(name);
                if !session_path.exists() {
                    session = Some(Session::new_from_ctx(self, app, name)?);
                    created_new_session = true;
                } else {
                    session = Some(Session::load_from_ctx(
                        self,
                        app,
                        name,
                        &session_path,
                        scope,
                    )?);
                }
            }
        }
        let mut new_session = false;
        let mut mcp_notices = Vec::new();
        if let Some(session) = session.as_mut() {
            if let Some((additions, notices)) = self.seated_session_mcp_additions(app, session) {
                session.seat_mcp_server_additions(additions);
                mcp_notices = notices;
            }
            let mcp_servers = if app.mcp_server_support {
                match self.agent_accepting_mcp_additions() {
                    Some(agent) => agent_mcp_servers_with(agent, session.mcp_server_additions()),
                    None => session.enabled_mcp_servers(),
                }
            } else {
                if let Some(warning) = self.mcp_support_off_session_warning(session) {
                    eprintln!("{warning}");
                }
                None
            };

            if let Some(ref effort) = session.reasoning_effort() {
                let levels = session.model().reasoning_levels();
                if levels.is_empty() {
                    bail!(
                        "Session has reasoning_effort '{}' configured but the model does not support reasoning effort",
                        effort
                    );
                }
                if !levels.iter().any(|l| l == effort) {
                    bail!(
                        "Session's reasoning_effort '{}' is not valid for the model. Supported levels: {}",
                        effort,
                        levels.join(", ")
                    );
                }
            }

            self.restore_session_skills(app, session);
            session.seat_loaded_skills(self.restorable_skill_names());

            self.rebuild_tool_scope(app, mcp_servers.clone(), abort_signal.clone())
                .await?;
            *rebuilt = Some(SessionRebuild { mcp_servers });

            if session.is_empty() {
                new_session = true;
                if let Some(
                    last_message @ LastMessage {
                        input,
                        output,
                        continuous,
                    },
                ) = &self.last_message
                    && (*continuous && last_message.has_reply())
                    && self.agent.is_some() == input.with_agent()
                {
                    let ans = self
                        .prompt(self.prompt_request(
                            PromptAction::Confirm,
                            "Start a session that incorporates the last question and answer?",
                            Vec::new(),
                            Some(serde_json::json!(false)),
                        ))?
                        .into_confirmed()?;
                    if ans {
                        incorporate_last_exchange(session, input, output)?;
                    }
                }
            }
        }
        self.session = session;
        // The session holds the user's additions from here on; with MCP
        // support off they were not merged into it and stay in memory.
        if app.mcp_server_support {
            self.agent_mcp_additions.clear();
        }
        for notice in mcp_notices {
            eprintln!("{notice}");
        }
        // A process root resolved while sessionless would keep filing this
        // session's children under `_proc/`; the session resolves its own
        // uid root on the next spawn.
        if let Some(root) = self
            .child_session_root
            .take_if(|root| matches!(**root, ChildSessionRoot::Proc { .. }))
        {
            child_sessions::settle_parent_exit(&root, None, None);
        }
        self.graph_chat_fc_warned = false;
        // Adopt the session's todo state wholesale: a session without any todo
        // state resets ctx to defaults, so nothing leaks across a session switch.
        let saved = self
            .session
            .as_ref()
            .map(Session::saved_todo_state)
            .unwrap_or_default();
        self.edit_todos(|t| t.adopt(saved));
        self.notices = self
            .session
            .as_ref()
            .map(|session| session.notices().clone())
            .unwrap_or_default();
        self.refresh_mcp_tool_filters();
        self.init_agent_session_variables(new_session)?;
        if created_new_session {
            hooks::fire(
                HookEvent::SessionStarted,
                self,
                &hooks::role_extras(self),
                None,
            );
        } else {
            hooks::fire(
                HookEvent::SessionResumed,
                self,
                &hooks::role_extras(self),
                None,
            );
        }
        Ok(())
    }

    pub async fn use_agent(
        &mut self,
        app: &AppConfig,
        agent_name: &str,
        session_name: Option<&str>,
        abort_signal: AbortSignal,
    ) -> Result<()> {
        if !app.function_calling_support {
            bail!("Please enable function calling support before using the agent.");
        }
        if self.agent.is_some() {
            bail!(
                "Already in an agent, please run '{}' first to exit the current agent.",
                self.render_hints(".exit agent")
            );
        }
        debug_assert!(self.delegate.is_none());

        let current_model = self.current_model().clone();
        let agent = Agent::init(
            app,
            &self.app,
            &current_model,
            self.info_flag,
            agent_name,
            abort_signal.clone(),
            Arc::clone(&self.prompter),
        )
        .await?;
        ensure_reasoning_effort_supported(&agent)?;

        // A reserved agent is known by its canonical name from here on, so
        // every lookup and message below reads `agent.name()`.
        let agent_name = agent.name();
        let mut validator_warned_about_memory = false;
        if agent.graph_session().is_some() || agent.graph_carries() {
            let graph = graph::GraphParser::new(paths::agent_data_dir(agent_name))
                .load_from_file(paths::agent_graph_file(agent_name))
                .with_context(|| format!("Failed to load graph.yaml for agent '{agent_name}'"))?;
            // Every production caller passes `self.app.config` as `app`, so
            // the pass judges the same config the turn will run under.
            let result = graph::validator::validate_session_block_for_agent(
                &graph,
                &agent,
                Arc::clone(&self.app.config),
            );
            for w in &result.warnings {
                eprintln!("Warning: {}", w.message);
                warn!("Warning: {}", w.message);
            }
            validator_warned_about_memory = result.warnings.iter().any(|w| {
                w.message
                    .starts_with(graph::validator::CHAT_MEMORY_UNAVAILABLE_PREFIX)
            });
            result.into_result()?;
        }

        let is_graph_agent = graph::agent_has_graph(agent_name);
        let supports_sessions = is_graph_agent && graph::graph_supports_sessions(agent_name);
        if is_graph_agent && session_name.is_some() && !supports_sessions {
            bail!("{}", graph::no_session_block_text(agent_name));
        }
        check_builtin_session_name(&agent, session_name)?;

        if self.session.is_some() {
            bail!(
                "Already in a session, please run '{}' first to exit the current session.",
                self.render_hints(".exit session")
            );
        }

        // A graph agent without a `session:` block never engages a session,
        // not even an inherited app-level `agent_session` default.
        // Isolated macros suppress an inherited default too: their forked
        // context has no session to return to. A non-isolated macro's `.agent`
        // step engages it exactly as if the user had typed the command.
        let session_name = session_name.map(|v| v.to_string()).or_else(|| {
            if (self.macro_flag && !self.macro_non_isolated)
                || (is_graph_agent && !supports_sessions)
                || agent.is_builtin()
            {
                None
            } else {
                agent.agent_session().map(|v| v.to_string())
            }
        });

        // Refused here, before the delegate is built, so a graph agent that
        // cannot engage never prompts for the delegate's variables or
        // acquires its MCP servers.
        let mcp_servers = if app.mcp_server_support {
            (!agent.mcp_server_names().is_empty()).then(|| agent.mcp_server_names().to_vec())
        } else {
            if !agent.mcp_server_names().is_empty() {
                bail!(
                    "This agent uses MCP servers, but MCP support is disabled.\nTo enable it, set 'mcp_server_support: true', then try again."
                );
            }
            None
        };

        // The delegate is built before anything of the graph agent is written
        // into `self`, so a failure here leaves the context as it was found.
        // Parked in `delegate` before the graph agent's own rebuild, it is
        // what `chat_agent()` answers with there: the graph agent's pool gains
        // the memory tools exactly when the delegate has memory on.
        //
        // With a session to seat, the delegate's variables wait for
        // `use_session` the way the graph agent's do, so a resumed session
        // seats its recorded values instead of prompting here.
        let pre_engage = self.tool_scope.clone();
        let pre_engage_rag = self.rag.clone();
        // Captured before `self.self_agent_id` is reset below and carried on
        // the delegate, so seating in `use_session` prompts exactly when
        // engaging would. The graph agent's own seeding reads the flag after
        // the reset; both are true in production, where only a top-level
        // context reaches `use_agent` (spawned children call `Agent::init`).
        let interactive = self.self_agent_id.is_none();
        // Taken before any rebuild so leftover additions cannot reach the
        // incoming agent's scope through a loaded skill, and restored if
        // engaging fails. `exit_agent` normally clears them already.
        let previous_mcp_additions = std::mem::take(&mut self.agent_mcp_additions);
        if let Some(block) = agent.graph_session()
            && let Some(delegate_name) = block.chat.agent.as_deref()
            && let Err(e) = self
                .init_delegate(
                    app,
                    delegate_name,
                    &pre_engage,
                    session_name.is_none().then_some(&block.chat.variables),
                    interactive,
                    abort_signal.clone(),
                )
                .await
                .with_context(|| chat_agent_engage_failure(delegate_name, agent_name))
        {
            self.delegate = None;
            self.tool_scope = pre_engage;
            self.agent_mcp_additions = previous_mcp_additions;
            return Err(e);
        }

        if let Err(e) = self
            .rebuild_tool_scope(app, mcp_servers.clone(), abort_signal.clone())
            .await
        {
            self.delegate = None;
            self.tool_scope = pre_engage;
            self.agent_mcp_additions = previous_mcp_additions;
            return Err(e);
        }

        if !agent.model().supports_function_calling() {
            eprintln!(
                "Warning: The model '{}' does not support function calling. Agent tools (including todo, spawning, and user interaction) will not be available.",
                agent.model().id()
            );
        }

        // One supervisor serves both the graph agent and its delegate, sized
        // to the larger of the two.
        let delegate_agent = self.delegate.as_ref().map(|d| &d.agent);
        let supervisor = supervisor_for(app, std::iter::once(&agent).chain(delegate_agent));

        self.rag = agent.rag();
        // Keep `rag_key` in lockstep with `rag`. Agent RAGs are cached under
        // `RagKey::Agent(<agent name>)` (see `Agent::init`), so mirror that key exactly;
        // leaving the previous key in place would let `.rebuild rag` invalidate an
        // unrelated RAG's cache entry, and leaving it `None` would invalidate nothing.
        self.rag_key = self
            .rag
            .is_some()
            .then(|| RagKey::Agent(agent.name().to_string()));
        self.agent = Some(agent);
        self.last_graph_branch = None;
        self.graph_chat_fc_warned = false;
        self.refresh_mcp_tool_filters();
        if let Some(old) = self.supervisor.as_ref() {
            old.read().cancel_recursive();
        }
        self.supervisor = supervisor;
        self.inbox = None;
        self.parent_inbox = None;
        self.escalation_queue = None;
        self.notification_queue = Arc::new(NotificationQueue::new());
        self.self_agent_id = None;
        self.parent_supervisor = None;
        self.current_depth = 0;
        self.edit_todos(TodoState::reset);

        let mut session_rebuild = None;
        let seated = if let Some(session_name) = session_name.as_deref() {
            self.use_session_recording_rebuild(
                app,
                Some(session_name),
                abort_signal.clone(),
                &mut session_rebuild,
            )
            .await
        } else {
            self.init_agent_shared_variables()
        };
        if let Err(e) = seated {
            // The graph agent stays engaged on a seating failure, as a
            // non-delegating engage would (the session, if it got as far as
            // attaching, stays attached too); only the delegate is dropped,
            // so the context never carries a delegate whose variables were
            // never seated. Everything built under the delegate's authority
            // is then rebuilt without it, so the result is what a
            // non-delegating engage of this graph leaves behind when refused
            // the same way: the supervisor sized to the graph agent alone,
            // and the tool pool as the LAST rebuild saw it. That is the
            // session's own rebuild when the session got that far (graph
            // agent in the slot, the session's servers, no session attached
            // yet), otherwise the engage-time one (agent slot empty, the
            // caller's RAG). Should that rebuild fail in turn, the pool built
            // under the delegate stays in place and the seating error is
            // returned as the message over the rebuild error as its cause.
            if self.delegate.take().is_none() {
                return Err(e);
            }
            // Nothing can have registered with the supervisor sized for both
            // agents yet; cancelling is for symmetry with the engage above.
            if let Some(old) = self.supervisor.as_ref() {
                old.read().cancel_recursive();
            }
            self.supervisor = supervisor_for(app, self.agent.iter());
            let rebuilt = match session_rebuild {
                Some(SessionRebuild { mcp_servers }) => {
                    let session = self.session.take();
                    let rebuilt = self
                        .rebuild_tool_scope(app, mcp_servers, abort_signal)
                        .await;
                    self.session = session;
                    rebuilt
                }
                None => {
                    let agent = self.agent.take();
                    let rag = std::mem::replace(&mut self.rag, pre_engage_rag);
                    let rebuilt = self
                        .rebuild_tool_scope(app, mcp_servers, abort_signal)
                        .await;
                    self.agent = agent;
                    self.rag = rag;
                    rebuilt
                }
            };
            self.refresh_mcp_tool_filters();
            return Err(match rebuilt {
                Ok(()) => e,
                Err(rebuild_error) => rebuild_error.context(format!(
                    "{e:#}\nThe graph agent's tools could not be rebuilt without the chat agent"
                )),
            });
        }
        if validator_warned_about_memory {
            self.graph_chat_fc_warned = true;
        }

        Ok(())
    }

    /// Builds the config agent a graph agent's session block delegates its
    /// chat turns to and parks it in `delegate`. It is parked with an empty
    /// tool scope before its own scope is rebuilt, so the rebuild sees it
    /// through `chat_agent()` and honours its `memory` preference; the scope
    /// is rebuilt while `agent` is still empty, exactly as `.agent <name>`
    /// would build it, then lifted into the parked delegate with
    /// `tool_scope` put back to `pre_engage`. On error `delegate` is cleared
    /// and `tool_scope` is the caller's to restore.
    /// `seed_variables` is the block's `chat.variables` to seed the shared
    /// variables from now; `None` leaves them for
    /// `init_delegate_session_variables`, which prompts only when the
    /// session has nothing recorded. `interactive` is whether that seeding
    /// may prompt the user.
    async fn init_delegate(
        &mut self,
        app: &AppConfig,
        name: &str,
        pre_engage: &ToolScope,
        seed_variables: Option<&AgentVariables>,
        interactive: bool,
        abort_signal: AbortSignal,
    ) -> Result<()> {
        // Neither `agent` nor `session` is seated yet, so this is the model
        // the caller built the graph agent on.
        let mut agent = Agent::init(
            app,
            &self.app,
            self.current_model(),
            self.info_flag,
            name,
            abort_signal.clone(),
            Arc::clone(&self.prompter),
        )
        .await?;
        ensure_reasoning_effort_supported(&agent)?;

        if let Some(chat_variables) = seed_variables {
            seed_delegate_shared_variables(
                &mut agent,
                Some(chat_variables),
                self.info_flag,
                interactive,
                self.prompter.as_ref(),
            )?;
            if !self.info_flag {
                agent.update_shared_dynamic_instructions(false, self.app.config.tool_timeout)?;
            }
        }

        let mcp_servers = if app.mcp_server_support {
            (!agent.mcp_server_names().is_empty()).then(|| agent.mcp_server_names().to_vec())
        } else {
            if !agent.mcp_server_names().is_empty() {
                bail!(
                    "Chat agent '{name}' uses MCP servers, but MCP support is disabled.\nTo enable it, set 'mcp_server_support: true', then try again."
                );
            }
            None
        };

        if !agent.model().supports_function_calling() {
            let warning = format!(
                "Warning: The model '{}' of chat agent '{}' does not support function calling. Agent tools (including todo, spawning, and user interaction) will not be available.",
                agent.model().id(),
                name
            );
            eprintln!("{warning}");
            warn!("{warning}");
        }

        let rag = agent.rag();
        let rag_key = rag
            .is_some()
            .then(|| RagKey::Agent(agent.name().to_string()));
        self.delegate = Some(Delegate {
            name: name.to_string(),
            agent,
            functions: Functions::default(),
            mcp_runtime: McpRuntime::default(),
            rag,
            rag_key,
            parked: None,
            interactive,
        });
        if let Err(e) = self
            .rebuild_tool_scope(app, mcp_servers, abort_signal)
            .await
        {
            self.delegate = None;
            return Err(e);
        }
        let scope = std::mem::replace(&mut self.tool_scope, pre_engage.clone());
        let delegate = self.delegate.as_mut().expect("parked above");
        delegate.functions = scope.functions;
        delegate.mcp_runtime = scope.mcp_runtime;
        Ok(())
    }

    pub fn exit_agent(&mut self, app: &AppConfig) -> Result<()> {
        self.leave_delegate_turn();
        // A failed save keeps the graph agent engaged with the pool and
        // supervisor built under the delegate, so the delegate stays with
        // them; `exit_session` has taken the session, so the next turn runs
        // the graph plain and never enters it, and a retried exit drops it.
        self.exit_session()?;
        self.delegate = None;
        let mut functions = Functions::init(app.visible_tools.as_deref())?;
        if self.working_mode.is_repl() {
            functions.append_user_interaction_functions();
        }
        if jobs_enabled(None, app) {
            functions.append_job_functions();
        }
        if mesh_tools_available(app, &self.app.mesh) {
            functions.append_mesh_functions();
        }
        let tool_tracker = self.tool_scope.tool_tracker.clone();
        self.tool_scope = ToolScope {
            functions,
            mcp_runtime: McpRuntime::default(),
            tool_tracker,
        };

        // Interactive switch-away closes the top-level agent bracket while
        // the agent is still attached, so agent-scoped hooks resolve.
        // No abort signal on purpose: switching away is a deliberate exit,
        // never an interruption, even though cancel_recursive tears the
        // agent's children down just below.
        self.top_level_agent_finished(None, None);
        if self.agent.take().is_some() {
            self.agent_mcp_additions.clear();
            if let Some(supervisor) = self.supervisor.clone() {
                supervisor.read().cancel_recursive();
            }
            self.supervisor = None;
            self.parent_supervisor = None;
            self.self_agent_id = None;
            self.inbox = None;
            self.parent_inbox = None;
            self.escalation_queue = None;
            self.notification_queue = Arc::new(NotificationQueue::new());
            self.current_depth = 0;
            self.pending_tasks_guardrail_count = 0;
            self.edit_todos(TodoState::reset);
            self.last_graph_branch = None;
            self.graph_chat_fc_warned = false;
            // The values the agent was started with stay seated for its
            // children; leaving the agent ends that inheritance.
            self.agent_variables = None;
            self.rag.take();
            // Cleared alongside `rag` so the pair never disagrees: an agent RAG is
            // cached under `RagKey::Agent(<agent name>)`, and leaving that key behind
            // would outlive the RAG it names. Latent rather than live today only
            // because `rebuild_rag`/`edit_rag_docs` bail on `rag.is_none()` first.
            self.rag_key = None;
            self.discontinuous_last_message();
        }
        Ok(())
    }
}

/// Seeds a fresh session with the exchange `last_message` holds, stored the
/// way `save_message` stores it: the request-only patch and preamble are
/// dropped so the session keeps the text as typed. A `.continue` or
/// `.regenerate` shape is dropped too: it would make `add_message` edit the
/// previous assistant message, and a fresh session has none to edit. For a
/// `.continue`, the partial reply it was extending is folded back in front of
/// the stored output: `Role::build_messages` sends that partial to the model
/// as a prefilled assistant message, so the completion holds only the tail
/// while the reply the user saw was the two joined.
pub(super) fn incorporate_last_exchange(
    session: &mut Session,
    input: &Input,
    output: &str,
) -> Result<()> {
    let mut input = input.clone();
    input.clear_patch();
    let output = match input.continue_output() {
        Some(partial) => format!("{partial}{output}"),
        None => output.to_string(),
    };
    input.clear_continuation();
    session.add_message(&input, &output)
}

#[cfg(test)]
mod tests;
