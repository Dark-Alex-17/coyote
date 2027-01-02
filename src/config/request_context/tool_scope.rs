use super::{RequestContext, expand_enabled_mcp_server_ids, jobs_enabled, mesh_tools_available};
use crate::config::mcp_tool_policy::{McpToolPolicy, SkillMcpLayer, ToolFilter};
use crate::config::mesh_config::MeshBrief;
use crate::config::session::Session;
use crate::config::skill::Skill;
use crate::config::skill_policy::SkillPolicy;
use crate::config::skill_registry::{SkillBodyMode, grants_cover_tool, skill_instructions_block};
use crate::config::tool_scope::{McpRuntime, ToolScope};
use crate::config::{Agent, AppConfig, Role, RoleLike};
use crate::function::agents::{AGENT_FUNCTION_PREFIX, is_spawn_tool};
use crate::function::jobs::{JOB_FUNCTION_PREFIX, is_backgroundable_tool};
use crate::function::memory::MEMORY_FUNCTION_PREFIX;
use crate::function::mesh::MESH_FUNCTION_PREFIX;
use crate::function::rag_query::RAG_FUNCTION_PREFIX;
use crate::function::skill::SKILL_FUNCTION_PREFIX;
use crate::function::todo::{TODO_FUNCTION_PREFIX, TodoAccess, TodoFacts};
use crate::function::user_interaction::USER_FUNCTION_PREFIX;
use crate::function::{FunctionDeclaration, Functions, is_withheld_from_worker_run};
use crate::hooks::McpServerHooks;
use crate::mcp::{
    MCP_SEARCH_META_FUNCTION_NAME_PREFIX, McpAuthReason, McpAuthRequired, is_auth_required_error,
    is_mcp_meta_function, mcp_meta_function_names,
};
use crate::utils::{AbortSignal, abortable_run_with_spinner, worker_run_exec};
use anyhow::{Error, Result};
use log::warn;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::time::Duration;

/// How often `cancel_background_tasks_and_wait` re-checks the supervisor
/// for agents still running after the cancel.
const CANCEL_WAIT_POLL: Duration = Duration::from_millis(50);

impl RequestContext {
    pub fn select_enabled_functions(&self, role: &Role) -> Vec<FunctionDeclaration> {
        let app = self.app.config.as_ref();
        let builtin_agent = self.agent.as_ref().is_some_and(Agent::is_builtin);
        let mut functions = vec![];
        if app.function_calling_support {
            // Compute the set of tool names enabled by the role filter, drawn
            // from BOTH the tool_scope pool and the agent's pool so that an
            // explicit `enabled_tools` list (e.g. from a graph LLM node) can
            // narrow the agent's own custom tools too.
            let role_filter: Option<HashSet<String>> = role.enabled_tools().map(|enabled_tools| {
                let mut declaration_names: HashSet<String> = self
                    .tool_scope
                    .functions
                    .declarations()
                    .iter()
                    .filter(|v| !is_mcp_meta_function(&v.name))
                    .map(|v| v.name.to_string())
                    .collect();

                if let Some(agent) = &self.agent {
                    declaration_names.extend(
                        agent
                            .functions()
                            .declarations()
                            .iter()
                            .filter(|v| !is_mcp_meta_function(&v.name))
                            .map(|v| v.name.to_string()),
                    );
                }

                let mut tool_names: HashSet<String> = Default::default();
                if enabled_tools.iter().any(|s| s.trim() == "all") {
                    tool_names.extend(declaration_names);
                } else {
                    for item in enabled_tools.iter() {
                        let item = item.trim();
                        if item.is_empty() {
                            continue;
                        }

                        if let Some(values) = app.mapping_tools.get(item) {
                            tool_names.extend(
                                values
                                    .split(',')
                                    .map(|v| v.to_string())
                                    .filter(|v| declaration_names.contains(v)),
                            )
                        } else if declaration_names.contains(item) {
                            tool_names.insert(item.to_string());
                        }
                    }
                }
                tool_names
            });

            // A built-in agent's catalog is its whole tool surface; the
            // top-level pool must never leak into it.
            if let Some(ref tool_names) = role_filter
                && !builtin_agent
            {
                functions = self
                    .tool_scope
                    .functions
                    .declarations()
                    .iter()
                    .filter_map(|v| {
                        if !(self.in_graph_llm_node && v.name.starts_with(MESH_FUNCTION_PREFIX))
                            && tool_names.contains(&v.name)
                        {
                            Some(v.clone())
                        } else {
                            None
                        }
                    })
                    .collect();
            }

            if self.agent.is_none() {
                let existing: HashSet<String> = functions.iter().map(|f| f.name.clone()).collect();
                let builtin_functions: Vec<FunctionDeclaration> = self
                    .tool_scope
                    .functions
                    .declarations()
                    .iter()
                    .filter(|v| {
                        ((!self.in_graph_llm_node && v.name.starts_with(USER_FUNCTION_PREFIX))
                            || (!matches!(role.skills_enabled(), Some(false))
                                && v.name.starts_with(SKILL_FUNCTION_PREFIX))
                            || v.name.starts_with(TODO_FUNCTION_PREFIX)
                            || v.name.starts_with(RAG_FUNCTION_PREFIX)
                            || v.name.starts_with(JOB_FUNCTION_PREFIX)
                            || (!self.in_graph_llm_node
                                && v.name.starts_with(MESH_FUNCTION_PREFIX)))
                            && !existing.contains(&v.name)
                    })
                    .cloned()
                    .collect();
                functions.extend(builtin_functions);
            }

            if let Some(agent) = &self.agent {
                let mut agent_functions: Vec<FunctionDeclaration> = agent
                    .functions()
                    .declarations()
                    .to_vec()
                    .into_iter()
                    .filter(|v| !is_mcp_meta_function(&v.name))
                    .collect();

                if let Some(ref tool_names) = role_filter {
                    agent_functions.retain(|v| {
                        !(self.in_graph_llm_node && v.name.starts_with(MESH_FUNCTION_PREFIX))
                            && (tool_names.contains(&v.name)
                                || (!matches!(agent.skills_enabled(), Some(false))
                                    && v.name.starts_with(SKILL_FUNCTION_PREFIX))
                                || (!self.in_graph_llm_node
                                    && v.name.starts_with(USER_FUNCTION_PREFIX))
                                || v.name.starts_with(TODO_FUNCTION_PREFIX)
                                || v.name.starts_with(AGENT_FUNCTION_PREFIX)
                                || v.name.starts_with(MEMORY_FUNCTION_PREFIX)
                                || v.name.starts_with(RAG_FUNCTION_PREFIX)
                                || v.name.starts_with(JOB_FUNCTION_PREFIX)
                                || (!self.in_graph_llm_node
                                    && v.name.starts_with(MESH_FUNCTION_PREFIX)))
                    });
                }

                let tool_names: HashSet<String> = agent_functions
                    .iter()
                    .filter_map(|v| {
                        if v.agent {
                            None
                        } else {
                            Some(v.name.to_string())
                        }
                    })
                    .collect();
                agent_functions.extend(
                    functions
                        .into_iter()
                        .filter(|v| !tool_names.contains(&v.name)),
                );
                functions = agent_functions;
            }

            if matches!(role.can_spawn_agents(), Some(false)) {
                functions.retain(|v| !is_spawn_tool(&v.name));
            }

            let todo_access = TodoAccess::of(self);
            functions.retain(|v| todo_access.offers(&v.name));

            if worker_run_exec() {
                functions.retain(|v| !is_withheld_from_worker_run(&v.name));
            }
        }

        functions
    }

    pub fn select_enabled_mcp_servers(&self, role: &Role) -> Vec<FunctionDeclaration> {
        let app = self.app.config.as_ref();
        let mut mcp_functions = vec![];
        if self.agent.as_ref().is_some_and(Agent::is_builtin) {
            return mcp_functions;
        }
        if app.mcp_server_support {
            let role_filter: Option<HashSet<String>> =
                role.enabled_mcp_servers().map(|enabled_mcp_servers| {
                    let mut mcp_declaration_names: HashSet<String> = self
                        .tool_scope
                        .functions
                        .declarations()
                        .iter()
                        .filter(|v| is_mcp_meta_function(&v.name))
                        .map(|v| v.name.to_string())
                        .collect();
                    if let Some(agent) = &self.agent {
                        mcp_declaration_names.extend(
                            agent
                                .functions()
                                .declarations()
                                .iter()
                                .filter(|v| is_mcp_meta_function(&v.name))
                                .map(|v| v.name.to_string()),
                        );
                    }

                    let mut server_names: HashSet<String> = Default::default();
                    if enabled_mcp_servers.iter().any(|s| s.trim() == "all") {
                        server_names.extend(mcp_declaration_names);
                    } else {
                        for item in enabled_mcp_servers.iter() {
                            let item = item.trim();
                            if item.is_empty() {
                                continue;
                            }

                            let item_search_name =
                                format!("{}_{item}", MCP_SEARCH_META_FUNCTION_NAME_PREFIX);
                            if let Some(values) = app.mapping_mcp_servers.get(item) {
                                server_names.extend(
                                    values
                                        .split(',')
                                        .flat_map(mcp_meta_function_names)
                                        .filter(|v| mcp_declaration_names.contains(v)),
                                )
                            } else if mcp_declaration_names.contains(&item_search_name) {
                                server_names.extend(mcp_meta_function_names(item));
                            }
                        }
                    }
                    server_names
                });

            if let Some(ref server_names) = role_filter {
                mcp_functions = self
                    .tool_scope
                    .functions
                    .declarations()
                    .iter()
                    .filter_map(|v| {
                        if server_names.contains(&v.name) {
                            Some(v.clone())
                        } else {
                            None
                        }
                    })
                    .collect();
            }

            if let Some(agent) = &self.agent {
                let mut agent_functions: Vec<FunctionDeclaration> = agent
                    .functions()
                    .declarations()
                    .to_vec()
                    .into_iter()
                    .filter(|v| is_mcp_meta_function(&v.name))
                    .collect();

                if let Some(ref server_names) = role_filter {
                    agent_functions.retain(|v| server_names.contains(&v.name));
                }

                let tool_names: HashSet<String> = agent_functions
                    .iter()
                    .filter_map(|v| {
                        if v.agent {
                            None
                        } else {
                            Some(v.name.to_string())
                        }
                    })
                    .collect();
                agent_functions.extend(
                    mcp_functions
                        .into_iter()
                        .filter(|v| !tool_names.contains(&v.name)),
                );
                mcp_functions = agent_functions;
            }
        }

        mcp_functions
    }

    pub fn select_functions(&self, role: &Role) -> Option<Vec<FunctionDeclaration>> {
        let declared = self.role_with_skill_tools_declared(role);
        let role = declared.as_ref().unwrap_or(role);
        let mut functions = vec![];
        functions.extend(self.select_enabled_functions(role));
        functions.extend(self.select_enabled_mcp_servers(role));
        self.apply_job_tool_visibility(&mut functions);

        if functions.is_empty() {
            None
        } else {
            Some(functions)
        }
    }

    /// `role` with the tools of the allowed but unloaded skills declared up
    /// front, or `None` when the skill policy does not declare them.
    fn role_with_skill_tools_declared(&self, role: &Role) -> Option<Role> {
        let app = self.app.config.as_ref();
        if !app.function_calling_support || self.agent.as_ref().is_some_and(Agent::is_builtin) {
            return None;
        }
        let policy = SkillPolicy::effective(
            app,
            self.role.as_ref(),
            self.chat_agent(),
            self.session.as_ref(),
        )
        .ok()?;
        let gate = self.agent_tool_gate(app);
        self.skill_registry
            .declare_unloaded_skill_tools(role, &policy, gate.as_ref(), |name| {
                Skill::load(name).ok()
            })
    }

    /// The skill a call to `tool` has to wait for: the tool is declared only
    /// because an allowed skill that is not loaded grants it. A tool no
    /// indexed skill grants is answered without reading any skill file, and
    /// so is one an indexed skill grants, through the index's policy.
    pub(crate) fn skill_required_for_tool(&self, tool: &str) -> Option<String> {
        use super::super::skill_registry::GrantLookup;

        let app = self.app.config.as_ref();
        let gate = self.agent_tool_gate(app);
        let (skill, policy) = match self.skill_registry.grant_lookup(tool, &app.mapping_tools) {
            GrantLookup::NotGranted => return None,
            GrantLookup::Granted { skill, policy } => (skill, policy),
            GrantLookup::NoIndex => {
                let policy = SkillPolicy::effective(
                    app,
                    self.role.as_ref(),
                    self.chat_agent(),
                    self.session.as_ref(),
                )
                .ok()?;
                let (skill, _) = self
                    .skill_registry
                    .unloaded_skill_grants(&policy, gate.as_ref(), |name| Skill::load(name).ok())
                    .into_iter()
                    .find(|(_, granted)| grants_cover_tool(granted, tool, &app.mapping_tools))?;
                (skill, policy)
            }
        };
        // An llm node runs under the role it composed, not the base role.
        let base = match self.role.as_ref().filter(|_| self.in_graph_llm_node) {
            Some(role) => role.clone(),
            None => self.base_role(app),
        };
        let role =
            self.skill_registry
                .effective_role(&base, &policy, gate.as_ref(), SkillBodyMode::Omit);
        let offered = self
            .select_enabled_functions(&role)
            .iter()
            .any(|function| function.name == tool);
        (!offered).then_some(skill)
    }

    /// Records the loaded skills on the session, so a resume restores them,
    /// and drops the queued instructions of any skill no longer loaded.
    pub(crate) fn sync_session_loaded_skills(&mut self) {
        let names = self.restorable_skill_names();
        if let Some(session) = self.session.as_mut() {
            session.set_loaded_skills(names);
            session.retain_skill_instructions(|name| self.skill_registry.is_loaded(name));
        }
    }

    /// An `auto_unload` skill lasts one turn and is never restored.
    pub(super) fn restorable_skill_names(&self) -> Vec<String> {
        self.skill_registry
            .loaded_skills()
            .filter(|skill| !skill.auto_unload())
            .map(|skill| skill.name().to_string())
            .collect()
    }

    /// Loads the skills a resumed session recorded, so the tool-pool rebuild
    /// that follows offers what they grant. A recorded skill's instructions
    /// are already in the history, the compressed system message or the
    /// saved queue. A session never writes skill instructions into its
    /// prompt, so those of a skill loaded before the session was entered
    /// are queued for the next user turn.
    pub(super) fn restore_session_skills(&mut self, app: &AppConfig, session: &mut Session) {
        if !session.loaded_skills().is_empty() {
            match SkillPolicy::effective(app, self.role.as_ref(), self.chat_agent(), Some(session))
            {
                Ok(policy) => {
                    for name in session.loaded_skills() {
                        if self.skill_registry.is_loaded(name) || !policy.allows(name) {
                            continue;
                        }
                        if let Err(e) =
                            Skill::load(name).and_then(|skill| self.skill_registry.insert(skill))
                        {
                            warn!("Failed to restore skill '{name}' for the session: {e}");
                        }
                    }
                }
                Err(e) => warn!("Failed to restore the session's skills: {e}"),
            }
        }
        session.retain_skill_instructions(|name| self.skill_registry.is_loaded(name));
        for skill in self.skill_registry.loaded_skills() {
            let recorded = session
                .loaded_skills()
                .iter()
                .any(|name| name == skill.name());
            if !skill.body().is_empty() && !recorded {
                session.seat_skill_instructions(skill.name(), skill_instructions_block(skill));
            }
        }
    }

    /// Node-local job-ownership visibility rule: the `job__*` family is only
    /// declared where it can do something. `job__start` requires at least one
    /// backgroundable tool among this request's declarations; the lifecycle
    /// verbs (`check`/`collect`/`wait`/`cancel`/`list`) additionally survive while
    /// the context still owns registered jobs, so a job started before a
    /// filter change stays reachable.
    fn apply_job_tool_visibility(&self, functions: &mut Vec<FunctionDeclaration>) {
        let has_backgroundable = functions.iter().any(|f| is_backgroundable_tool(&f.name));
        if has_backgroundable {
            return;
        }
        let owns_jobs = self.owns_active_jobs();
        let start_name = format!("{JOB_FUNCTION_PREFIX}start");
        functions.retain(|f| {
            !f.name.starts_with(JOB_FUNCTION_PREFIX) || (owns_jobs && f.name != start_name)
        });
    }

    /// Whether this context has registered jobs it is responsible for:
    /// inside a graph LLM node, only the jobs that node started; everywhere
    /// else, any job in the context's supervisor.
    pub fn owns_active_jobs(&self) -> bool {
        let Some(supervisor) = self.supervisor.as_ref() else {
            return false;
        };
        let sup = supervisor.read();
        match self.node_job_scope.as_ref() {
            Some(ids) => ids.iter().any(|id| sup.job(id).is_some()),
            None => sup.jobs().next().is_some(),
        }
    }

    pub fn cancel_background_tasks(&self) {
        if let Some(supervisor) = self.supervisor.as_ref() {
            supervisor.read().cancel_recursive();
        }
    }

    /// Cancels the background tasks and then waits, up to `timeout`, for the
    /// supervisor's agents to finish, so a child's exit path (its sidecar
    /// status, its result hooks) has run before the caller tears down. The
    /// budget is a ceiling: a child that ignores the cancel is left running
    /// and still registered, as is every finished one, so a later collect
    /// or reclaim can still find them.
    pub async fn cancel_background_tasks_and_wait(&self, timeout: Duration) {
        self.cancel_background_tasks();
        let Some(supervisor) = self.supervisor.as_ref() else {
            return;
        };
        let ids: Vec<String> = {
            let sup = supervisor.read();
            sup.list_agents()
                .into_iter()
                .map(|(id, _)| id.to_string())
                .collect()
        };
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            // An id that vanished from the supervisor was reclaimed by
            // someone else, which is as finished as it gets.
            let unfinished: Vec<&str> = {
                let sup = supervisor.read();
                ids.iter()
                    .filter(|id| sup.is_finished(id) == Some(false))
                    .map(String::as_str)
                    .collect()
            };
            if unfinished.is_empty() {
                return;
            }
            if tokio::time::Instant::now() >= deadline {
                warn!(
                    "{} background agent(s) still running after {timeout:?}: {}",
                    unfinished.len(),
                    unfinished.join(", ")
                );
                return;
            }
            tokio::time::sleep(CANCEL_WAIT_POLL).await;
        }
    }

    pub(super) async fn rebuild_tool_scope(
        &mut self,
        app: &AppConfig,
        enabled_mcp_servers: Option<Vec<String>>,
        abort_signal: AbortSignal,
    ) -> Result<()> {
        let warnings = self
            .rebuild_tool_scope_collecting_warnings(app, enabled_mcp_servers, abort_signal)
            .await?;
        for line in warnings {
            eprintln!("{line}");
        }
        Ok(())
    }

    /// Does the work of `rebuild_tool_scope`, returning the blocked-server
    /// warning lines instead of printing them.
    pub(super) async fn rebuild_tool_scope_collecting_warnings(
        &mut self,
        app: &AppConfig,
        enabled_mcp_servers: Option<Vec<String>>,
        abort_signal: AbortSignal,
    ) -> Result<Vec<String>> {
        let policy = SkillPolicy::effective(
            app,
            self.role.as_ref(),
            self.agent.as_ref(),
            self.session.as_ref(),
        )?;

        let enabled_mcp_servers = if policy.skills_enabled && app.mcp_server_support {
            let skill_mcps = self.skill_mcp_servers();
            let has_all = enabled_mcp_servers
                .as_ref()
                .map(|v| v.iter().any(|s| s.trim() == "all"))
                .unwrap_or(false);
            if has_all || skill_mcps.is_empty() {
                enabled_mcp_servers
            } else {
                let mut merged: BTreeSet<String> = skill_mcps;
                if let Some(servers) = &enabled_mcp_servers {
                    for token in servers {
                        let t = token.trim();
                        if !t.is_empty() {
                            merged.insert(t.to_string());
                        }
                    }
                }
                Some(merged.into_iter().collect())
            }
        } else {
            enabled_mcp_servers
        };

        let mut mcp_runtime = McpRuntime::new();
        let mut warnings = Vec::new();

        if app.mcp_server_support
            && let Some(mcp_config) = &self.app.mcp_config
        {
            let server_ids: Vec<String> = match &enabled_mcp_servers {
                Some(servers) => expand_enabled_mcp_server_ids(app, mcp_config, servers),
                None => vec![],
            };

            if !server_ids.is_empty() {
                let app_ref = &self.app;
                let mcp_hooks = McpServerHooks::resolve(self);
                let acquire_all = async {
                    let mut handles = Vec::new();
                    let mut auth_required = Vec::new();
                    for id in &server_ids {
                        if let Some(spec) = mcp_config.mcp_servers.get(id) {
                            match app_ref
                                .mcp_factory
                                .acquire(id, spec, app_ref.mcp_log_path.as_deref(), &mcp_hooks)
                                .await
                            {
                                Ok(handle) => handles.push((id.clone(), handle)),
                                Err(e) if is_auth_required_error(&e) => {
                                    let reason = e
                                        .downcast_ref::<McpAuthRequired>()
                                        .map(|a| a.reason)
                                        .unwrap_or(McpAuthReason::NotAuthenticated);
                                    auth_required.push((id.clone(), reason));
                                }
                                Err(e) => return Err(e),
                            }
                        }
                    }
                    Ok::<_, Error>((handles, auth_required))
                };
                let (handles, auth_required) = abortable_run_with_spinner(
                    acquire_all,
                    "Loading MCP servers",
                    abort_signal.clone(),
                    self.interrupt_policy(),
                )
                .await?;
                for (id, handle) in handles {
                    mcp_runtime.insert(id, handle);
                }
                for (id, reason) in auth_required {
                    eprintln!(
                        "Warning: {}",
                        self.render_hints(&McpAuthRequired::new(&id, reason).to_string())
                    );
                }
            }

            if let Some(servers) = &enabled_mcp_servers {
                warnings = self.blocked_server_warning_lines(app, mcp_config, servers);
            }
        }

        let mut functions = Functions::init(app.visible_tools.as_deref())?;
        if self.working_mode.is_repl() {
            functions.append_user_interaction_functions();
        }
        if self.agent.is_none()
            && TodoAccess::from_facts(TodoFacts {
                function_calling: app.function_calling_support,
                ..TodoFacts::of(self)
            })
            .tools
            .is_ok()
        {
            functions.append_todo_functions();
        }
        if !mcp_runtime.is_empty() {
            functions.append_mcp_meta_functions(mcp_runtime.server_features());
        }
        if app.function_calling_support && policy.skills_enabled {
            functions.append_skill_functions();
        }
        if self.should_register_memory_tools() {
            functions.append_memory_functions();
        }
        // `select_enabled_functions` is the authoritative barrier for
        // built-ins; this gate covers the later scope refreshes.
        if self.rag.is_some()
            && app.function_calling_support
            && !self
                .agent
                .as_ref()
                .is_some_and(|a| a.is_graph() || a.is_builtin())
        {
            functions.append_rag_query_functions();
        }
        if self.agent.is_none() && jobs_enabled(None, app) {
            functions.append_job_functions();
        }
        if self.agent.is_none() && mesh_tools_available(app, &self.app.mesh) {
            functions.append_mesh_functions();
        }

        let tool_tracker = self.tool_scope.tool_tracker.clone();
        self.tool_scope = ToolScope {
            functions,
            mcp_runtime,
            tool_tracker,
        };
        self.refresh_mcp_tool_filters();
        Ok(warnings)
    }

    /// In-place full recompute of `tool_scope.mcp_runtime.tool_filters` from
    /// the current declarative state: mcp.json `allowedTools`, app config,
    /// active role, agent, session, one layer per loaded skill, and the
    /// active graph-node layer (always applied last). Never incremental, so
    /// detach and unload paths need no layer-removal logic.
    pub fn refresh_mcp_tool_filters(&mut self) {
        self.tool_scope.mcp_runtime.tool_filters = self.compute_mcp_tool_filters();
    }

    /// Reconciles the catalogs with `mesh_tools_available` after the runtime slot changed
    /// underneath them. The catalog only consults the predicate when it is built, so
    /// `.mesh on` / `.mesh off` call this instead of rebuilding. The tools are added to
    /// the active catalog only, but removed from both: `use_agent` builds the top-level
    /// one before the agent is set, so it may still carry them while the agent is active.
    /// The chat agent a graph agent delegates to is reconciled from whichever slot holds
    /// it, so the delegated chat turn follows the mesh state like any other session.
    pub fn refresh_mesh_tools(&mut self, app: &AppConfig) {
        let available = mesh_tools_available(app, &self.app.mesh);
        let reconcile = |functions: &mut Functions, builtin: bool| {
            let want = available && !builtin;
            if want && !functions.has_mesh_functions() {
                functions.append_mesh_functions();
            } else if !want {
                functions.remove_mesh_functions();
            }
            want
        };
        let builtin = !self.catalog_takes_mesh_tools();
        let want = match self.agent.as_mut() {
            Some(agent) => reconcile(agent.functions_mut(), builtin),
            None => reconcile(&mut self.tool_scope.functions, builtin),
        };
        if !want {
            self.tool_scope.functions.remove_mesh_functions();
        }
        if let Some(delegate) = self.delegate.as_mut() {
            let builtin = delegate.agent.is_builtin();
            reconcile(delegate.agent.functions_mut(), builtin);
        }
    }

    /// Whether the active catalog declares the mesh tools while a node is up: every
    /// catalog but a built-in agent's.
    pub(crate) fn catalog_takes_mesh_tools(&self) -> bool {
        !self.agent.as_ref().is_some_and(Agent::is_builtin)
    }

    /// Session-scoped: the in-memory config only, never `config.yaml`.
    pub(crate) fn set_mesh_enabled_for_session(&mut self, enabled: bool) {
        self.update_app_config(|app| app.mesh.enabled = enabled);
    }

    /// Session-scoped: the in-memory config only, never `config.yaml`.
    pub(crate) fn set_mesh_brief_for_session(&mut self, brief: MeshBrief) {
        self.update_app_config(|app| app.mesh.brief = brief);
    }

    /// The share root and its two share files, the configured inbox protected and work
    /// root closed whether or not a node is running; `None` before a snapshot names the
    /// root. Both are resolved from config only when no node is running to protect its own.
    pub(crate) fn share_locations(&self) -> Option<(PathBuf, crate::mesh::shares::ShareLocations)> {
        self.app.mesh.share_locations(
            || self.app.config.mesh.fetch.inbox_dir(),
            |cache_dir| self.app.config.mesh.worker.work_root_in(cache_dir),
        )
    }

    fn compute_mcp_tool_filters(&self) -> HashMap<String, ToolFilter> {
        let Some(mcp_config) = self.app.mcp_config.as_ref() else {
            return HashMap::new();
        };
        let app = &self.app.config;
        let session_map = self.session.as_ref().and_then(|s| s.mcp_tools());
        let agent_map = self.agent.as_ref().and_then(|a| a.mcp_tools());
        let agent = self
            .agent
            .as_ref()
            .zip(agent_map.as_ref())
            .map(|(a, map)| (a.name(), map));
        let role_map = self.role.as_ref().and_then(|r| r.mcp_tools());
        let role = self
            .role
            .as_ref()
            .zip(role_map.as_ref())
            .map(|(r, map)| (r.name(), map));
        let skills: Vec<SkillMcpLayer> = self
            .skill_registry
            .loaded_skills()
            .filter_map(|skill| {
                let mcp_tools = skill.mcp_tools()?.clone();
                Some(SkillMcpLayer {
                    name: skill.name().to_string(),
                    enabled_servers: expand_enabled_mcp_server_ids(
                        app,
                        mcp_config,
                        skill.enabled_mcp_servers().unwrap_or_default(),
                    ),
                    mcp_tools,
                })
            })
            .collect();
        let node = self
            .active_node_mcp_tools
            .as_ref()
            .map(|(id, map)| (id.as_str(), map));

        McpToolPolicy::effective(
            mcp_config,
            session_map.as_ref(),
            agent,
            role,
            app.mcp_tools.as_ref(),
            &skills,
            node,
            &app.mapping_mcp_servers,
        )
    }

    pub async fn refresh_tool_scope(&mut self, abort_signal: AbortSignal) -> Result<()> {
        let app = (*self.app.config).clone();
        let agent_mcps = |agent: &Agent| {
            let names = agent.mcp_server_names();
            (!names.is_empty()).then(|| names.to_vec())
        };
        let delegate_swapped_in = self.delegate.as_ref().is_some_and(|d| d.parked.is_some());
        let base_mcps = if app.mcp_server_support {
            // A swapped-in delegate keeps its own servers; the session lists
            // the graph agent's.
            if delegate_swapped_in && let Some(agent) = &self.agent {
                agent_mcps(agent)
            } else if self.agent_accepting_mcp_additions().is_some() {
                self.agent_effective_mcp_servers()
            } else if let Some(session) = &self.session {
                session.enabled_mcp_servers()
            } else if let Some(agent) = &self.agent {
                agent_mcps(agent)
            } else if let Some(role) = &self.role {
                role.enabled_mcp_servers()
            } else {
                app.enabled_mcp_servers.clone()
            }
        } else {
            None
        };

        self.rebuild_tool_scope(&app, base_mcps, abort_signal).await
    }
}

#[cfg(test)]
mod tests;
