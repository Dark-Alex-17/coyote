use super::agent::{AgentExecutionOutcome, AgentNodeExecutor};
use super::join_barrier::ForwardReach;
use super::llm::{LlmExecutionOutcome, LlmNodeExecutor};
use super::logging::{
    GraphLogger, narrate_node_complete, narrate_node_failed, node_type_label, route_suffix,
};
use super::map::MapNodeExecutor;
use super::rag::RagNodeExecutor;
use super::script::ScriptExecutor;
use super::staging::BranchWrites;
use super::state::StateManager;
use super::types::{EndNode, Graph, Node, NodeType};
use super::user_interaction::{ApprovalNodeExecutor, HeadlessAnswerGuard, InputNodeExecutor};
use super::validator::{AgentValidationContext, GraphValidator};
use super::{
    GraphRunResult, SCRIPT_FALLBACK_ERROR_KEY, SCRIPT_FALLBACK_ERROR_MAX_BYTES, TraceOutcome,
    TraceStep, script_fallback_error, wall_clock,
};
use crate::config::{
    AgentVariable, AgentVariables, RenderMode, RequestContext, child_sessions_enabled,
};
use crate::events::{Event, Origin};
use crate::function::user_interaction::stop_if_worker_question_denied;
use crate::hooks::{self, HookEvent, ResolvedHook};
use crate::supervisor::mailbox::{Inbox, PeerAssignment, PeerRegistry, graph_agent_id};
use crate::utils::{AbortSignal, TaskCancelGuard, wait_abort_signal, wait_user_interrupt};
use anyhow::{Context, Result, anyhow, bail};
use futures_util::future::join_all;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

/// Test-only hook invoked inside a frontier branch task right after its
/// teammate identity is retired, with the super-step's registry and the
/// retired peer id. Runs before the task returns, so an observer sees the
/// registry as siblings still in flight see it.
#[cfg(test)]
type FrontierObserver = Arc<dyn Fn(&PeerRegistry, &str) + Send + Sync>;

pub struct GraphExecutor {
    graph: Graph,
    base_dir: PathBuf,
    #[cfg(test)]
    frontier_observer: Option<FrontierObserver>,
}

impl GraphExecutor {
    pub fn new(graph: Graph, base_dir: impl Into<PathBuf>) -> Self {
        Self {
            graph,
            base_dir: base_dir.into(),
            #[cfg(test)]
            frontier_observer: None,
        }
    }

    #[cfg(test)]
    fn with_frontier_observer(mut self, observer: FrontierObserver) -> Self {
        self.frontier_observer = Some(observer);
        self
    }

    #[cfg(test)]
    pub async fn execute(
        self,
        ctx: &mut RequestContext,
        abort_signal: AbortSignal,
    ) -> Result<String> {
        // Boxed so this wrapper adds no stack of its own: in debug builds each
        // async layer reserves room for the child future it constructs, and
        // run()'s is large enough that one extra layer per nested graph
        // overflows the default test-thread stack.
        Box::pin(self.execute_with_trace(ctx, abort_signal))
            .await
            .map(|r| r.output)
    }

    pub async fn execute_with_trace(
        self,
        ctx: &mut RequestContext,
        abort_signal: AbortSignal,
    ) -> Result<GraphRunResult> {
        // The root is resolved here, before any fork: a sessioned fork does
        // not persist the session and so would never mint the uid root, and
        // a sessionless fork would only re-derive the same process stamp, so
        // a fork that reaches a spawn later must find it already set.
        if child_sessions_enabled(None, &ctx.app.config) {
            ctx.ensure_child_session_root();
        }
        let is_nested = ctx.current_depth > 0;
        let mut logger = GraphLogger::with_visibility(
            &self.graph.name,
            self.graph.settings.log_state_snapshots,
            is_nested,
            Arc::clone(&ctx.ui),
            Origin::from(&*ctx),
        );
        let result = self.run(&mut logger, ctx, abort_signal).await;
        if let Err(e) = &result {
            logger.graph_error(e);
        }
        result
    }

    async fn run(
        self,
        logger: &mut GraphLogger,
        ctx: &mut RequestContext,
        abort_signal: AbortSignal,
    ) -> Result<GraphRunResult> {
        let GraphExecutor {
            graph,
            base_dir,
            #[cfg(test)]
            frontier_observer,
        } = self;

        if graph.settings.validate_before_run {
            let mut validator = GraphValidator::new(&base_dir);
            if let Some(agent) = &ctx.agent {
                validator = validator.with_agent_context(AgentValidationContext::from_agent(
                    agent,
                    Arc::clone(&ctx.app.config),
                ));
            }
            let result = validator.validate(&graph);
            for w in &result.warnings {
                logger.validation_warning(w.node_id.as_deref(), &w.message);
            }
            result.into_result()?;
        }

        let mut initial_state = graph.initial_state.clone();
        seed_variables(
            &mut initial_state,
            &graph.variables,
            ctx.agent.as_ref().map(|a| a.variables()),
        );
        let mut state = StateManager::new(initial_state);
        let agent_envs = ctx
            .agent
            .as_ref()
            .map(|a| a.variable_envs())
            .unwrap_or_default();
        let script_executor = ScriptExecutor::new(&base_dir).with_envs(agent_envs);
        let max_iterations = graph.settings.max_loop_iterations;
        let graph_timeout = graph.settings.timeout.and_then(wall_clock);
        let max_concurrency = graph.settings.max_concurrency;
        if max_concurrency > Semaphore::MAX_PERMITS {
            bail!(
                "Graph '{}': settings.max_concurrency {max_concurrency} exceeds the runtime limit of {}",
                graph.name,
                Semaphore::MAX_PERMITS
            );
        }
        let graph = Arc::new(graph);
        // One guard per execution; never pass it into a nested graph run,
        // which must start counting from zero.
        let headless_answers = HeadlessAnswerGuard::default();
        let start = Instant::now();

        // Maps a user interrupt (SIGINT, or the enclosing turn aborting) onto
        // this run's abort flag for as long as the run lives. Without a
        // session signal (ACP, bare executor) SIGINT handling is unchanged.
        let _bridge = match ctx.session_abort.clone() {
            Some(session) if session.aborted() => {
                abort_signal.set_ctrlc();
                None
            }
            Some(session) => {
                let graph_abort = abort_signal.clone();
                Some(TaskCancelGuard::spawn_one(async move {
                    wait_user_interrupt(Some(&session)).await;
                    graph_abort.set_ctrlc();
                }))
            }
            None => None,
        };

        let mut frontier: HashSet<String> = HashSet::from([graph.start.clone()]);
        let reach = ForwardReach::new(&graph);
        // Nodes some pending branch can still route to: they wait so they
        // run once, after every such branch has written its state.
        let mut held: HashSet<String> = HashSet::new();
        let mut trace: Vec<TraceStep> = Vec::new();
        logger.graph_start(&graph.start, graph.nodes.len());

        loop {
            if frontier.is_empty() {
                bail!(
                    "Graph '{}' frontier emptied without reaching an End node",
                    graph.name
                );
            }

            if abort_signal.aborted() {
                bail!(
                    "Graph '{}' aborted before super-step with frontier {:?}",
                    graph.name,
                    sorted_frontier(&frontier)
                );
            }
            stop_if_worker_question_denied()?;
            if let Some(t) = graph_timeout
                && start.elapsed() > t
            {
                bail!(
                    "Graph '{}' timed out after {}s before super-step with frontier {:?}",
                    graph.name,
                    t.as_secs(),
                    sorted_frontier(&frontier)
                );
            }

            // Loop-count and visit tracking on live state, BEFORE forking.
            // This counts every entry to a node toward max_loop_iterations
            // regardless of how many parallel branches converged on it.
            // A cap of 0 disables the check.
            for node_id in &frontier {
                state.state_mut().visit_node(node_id);
                let visits = state.state().loop_count(node_id);
                if max_iterations > 0 && visits > max_iterations {
                    bail!(
                        "Node '{}' visited {} times (max_loop_iterations={}). \
                         Possible infinite loop.",
                        node_id,
                        visits,
                        max_iterations
                    );
                }
            }

            let mut frontier_entries: HashMap<String, (usize, &'static str)> =
                HashMap::with_capacity(frontier.len());
            for node_id in &frontier {
                let node = graph.get_node(node_id).ok_or_else(|| {
                    anyhow!("Node '{}' not found in graph '{}'", node_id, graph.name)
                })?;
                let visits = state.state().loop_count(node_id);
                logger.node_entry(node, visits);
                frontier_entries.insert(node_id.clone(), (visits, node_type_label(node)));
            }
            let snapshot_label = if frontier.len() == 1 {
                frontier.iter().next().cloned().unwrap_or_default()
            } else {
                format!("super-step {{{}}}", sorted_frontier(&frontier).join(","))
            };
            logger.state_snapshot(&snapshot_label, &state);

            let snapshot = state.read_snapshot();
            let semaphore = Arc::new(Semaphore::new(max_concurrency));

            let frontier_size = frontier.len();
            let in_super_step = frontier_size > 1;
            let silent = logger.silent();

            if in_super_step {
                let mut branches = sorted_frontier(&frontier);
                branches.sort();
                logger.super_step_start(&branches);
            }

            // Pre-provision teammate identities for `teammates: true` agent
            // nodes running concurrently in this super-step, before any branch
            // starts, so an early finisher can message one still waiting on
            // the semaphore. A lone flagged node has no peers.
            let flagged = teammate_flagged_nodes(&graph, &frontier);
            let (peer_registry, mut peer_assignments) = provision_frontier_peers(flagged);

            let mut branch_tasks = Vec::with_capacity(frontier_size);
            for node_id in &frontier {
                let node = graph
                    .get_node(node_id)
                    .ok_or_else(|| {
                        anyhow!("Node '{}' not found in graph '{}'", node_id, graph.name)
                    })?
                    .clone();
                let node_hooks = NodeHookEmitter::resolve(ctx, node_id, node_type_label(&node));
                logger.node_start(&node, in_super_step, &node_hooks.origin);
                node_hooks.started();
                let branch_state = state.fork_for_branch_state();
                let mut branch_ctx = ctx.fork_for_branch();
                branch_ctx.graph_node = Some(node_id.clone());
                let ui = Arc::clone(&branch_ctx.ui);
                let mut peer_id: Option<String> = None;
                if let Some(assignment) = peer_assignments.remove(node_id) {
                    peer_id = Some(assignment.0.clone());
                    branch_ctx.peer_registry = peer_registry.clone();
                    branch_ctx.peer_assignment = Some(assignment);
                }
                let registry_for_task = peer_registry.clone();
                if in_super_step {
                    branch_ctx.render_mode = RenderMode::Silent;
                }
                let script_exec_clone = script_executor.clone();
                let graph_clone = Arc::clone(&graph);
                let current = node_id.clone();
                let sem_clone = semaphore.clone();
                let abort_clone = abort_signal.clone();
                let headless_answers_clone = headless_answers.clone();
                #[cfg(test)]
                let observer = frontier_observer.clone();

                // Retires the teammate identity however this task ends:
                // dropped explicitly right after step() on the normal path,
                // by unwinding on the abort return, task abort, or panic.
                // Built before the spawn so a task aborted before its first
                // poll still drops it with the future.
                let retire = registry_for_task
                    .zip(peer_id)
                    .map(|(registry, id)| PeerRetireGuard {
                        registry,
                        id,
                        #[cfg(test)]
                        observer,
                    });
                let task = tokio::spawn(async move {
                    let retire = retire;
                    let _permit = sem_clone
                        .acquire()
                        .await
                        .expect("semaphore should not be closed");
                    if abort_clone.aborted() {
                        narrate_node_failed(
                            ui.as_ref(),
                            silent,
                            &node,
                            Duration::default(),
                            "aborted",
                            in_super_step,
                            &node_hooks.origin,
                        );
                        node_hooks.failed(Duration::default(), "aborted");
                        return (
                            current.clone(),
                            branch_state,
                            Err(anyhow!("branch aborted")),
                            Duration::default(),
                        );
                    }
                    let node_start = Instant::now();
                    let mut state = branch_state;
                    let mut ctx = branch_ctx;
                    let step_ctx = StepContext {
                        graph: Arc::clone(&graph_clone),
                        script_executor: &script_exec_clone,
                        max_concurrency,
                        abort_signal: &abort_clone,
                        branch_mode: false,
                        headless_answers: headless_answers_clone,
                    };
                    let result = step(&node, &mut state, &mut ctx, &step_ctx, &current).await;
                    drop(retire);
                    let elapsed = node_start.elapsed();
                    match &result {
                        Ok(StepResult::Continue(targets)) => {
                            let route = if targets.is_empty() {
                                None
                            } else {
                                Some(targets.join(", "))
                            };
                            narrate_node_complete(
                                ui.as_ref(),
                                silent,
                                &node,
                                elapsed,
                                &route_suffix(route.as_deref(), false),
                                in_super_step,
                                &node_hooks.origin,
                            );
                            node_hooks.completed(elapsed, route.as_deref());
                        }
                        Ok(StepResult::FellBack(target)) => {
                            narrate_node_complete(
                                ui.as_ref(),
                                silent,
                                &node,
                                elapsed,
                                &route_suffix(Some(target), true),
                                in_super_step,
                                &node_hooks.origin,
                            );
                            node_hooks.completed(elapsed, Some(target));
                        }
                        Ok(StepResult::End(_)) => {
                            narrate_node_complete(
                                ui.as_ref(),
                                silent,
                                &node,
                                elapsed,
                                &route_suffix(Some("END"), false),
                                in_super_step,
                                &node_hooks.origin,
                            );
                            node_hooks.completed(elapsed, Some("END"));
                        }
                        Err(e) => {
                            narrate_node_failed(
                                ui.as_ref(),
                                silent,
                                &node,
                                elapsed,
                                &e.to_string(),
                                in_super_step,
                                &node_hooks.origin,
                            );
                            node_hooks.failed(elapsed, &e.to_string());
                        }
                    }
                    (current, state, result, elapsed)
                });
                branch_tasks.push(task);
            }

            // Owns the branch tasks until the join completes: a timeout or
            // abort bail drops it and cancels whatever is still in flight.
            let _cancel = TaskCancelGuard::new(&branch_tasks);
            let bounded_join = async {
                match graph_timeout {
                    Some(t) => {
                        let remaining = t.saturating_sub(start.elapsed());
                        tokio::time::timeout(remaining, join_all(branch_tasks))
                            .await
                            .map_err(|_| {
                                anyhow!(
                                    "Graph '{}' timed out after {}s during super-step with frontier {:?}",
                                    graph.name,
                                    t.as_secs(),
                                    sorted_frontier(&frontier)
                                )
                            })
                    }
                    None => Ok(join_all(branch_tasks).await),
                }
            };
            let joined = tokio::select! {
                joined = bounded_join => joined?,
                _ = wait_abort_signal(&abort_signal) => bail!(
                    "Graph '{}' aborted during super-step with frontier {:?}",
                    graph.name,
                    sorted_frontier(&frontier)
                ),
            };

            let mut branch_writes: Vec<BranchWrites> = Vec::new();
            let mut next_frontier: HashSet<String> = HashSet::new();
            let mut end_results: Vec<(String, StateManager, String)> = Vec::new();
            let step_base = trace.len();

            for join_result in joined {
                let (node_id, branch_state, step_result, elapsed) =
                    join_result.map_err(|e| anyhow!("Branch task panicked: {e}"))?;
                logger.record_timing(&node_id, elapsed);

                let step_outcome = step_result.with_context(|| format!("at node '{node_id}'"))?;
                let (visit, node_type) = frontier_entries.remove(&node_id).ok_or_else(|| {
                    anyhow!(
                        "Node '{}' completed outside the frontier of graph '{}'",
                        node_id,
                        graph.name
                    )
                })?;

                let (outcome, fell_back) = match &step_outcome {
                    StepResult::Continue(targets) => (
                        TraceOutcome::Routed {
                            to: targets.join(", "),
                        },
                        false,
                    ),
                    StepResult::FellBack(target) => {
                        (TraceOutcome::Routed { to: target.clone() }, true)
                    }
                    StepResult::End(_) => (TraceOutcome::End, false),
                };
                trace.push(TraceStep {
                    node_id: node_id.clone(),
                    node_type: node_type.to_string(),
                    visit,
                    outcome,
                    elapsed_ms: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
                    fell_back,
                });
                let targets = match step_outcome {
                    StepResult::Continue(targets) => targets,
                    StepResult::FellBack(target) => vec![target],
                    StepResult::End(output) => {
                        end_results.push((node_id.clone(), branch_state, output));
                        continue;
                    }
                };
                for target in &targets {
                    logger.routing(&node_id, target);
                }
                let diff = branch_state.diff_against(snapshot.as_ref());
                branch_writes.push(BranchWrites {
                    node_id: node_id.clone(),
                    invocation_index: 0,
                    writes: diff,
                });
                next_frontier.extend(targets);
            }
            // Sorted so a fan-out super-step traces the same way every run.
            trace[step_base..].sort_by(|a, b| a.node_id.cmp(&b.node_id));

            if end_results.len() > 1 {
                let mut ids: Vec<String> =
                    end_results.iter().map(|(id, _, _)| id.clone()).collect();
                ids.sort();
                bail!(
                    "super-step ended with multiple End targets ({}). \
                     Fan-out branches must converge at a join node before \
                     terminating. To fix: route all parallel branches to a \
                     single shared next-node, then terminate from there.",
                    ids.join(", ")
                );
            }

            // Sort by (node_id, invocation_index) so non-commutative reducers
            // like Concat/Merge produce deterministic output across runs.
            branch_writes.sort_by(|a, b| {
                a.node_id
                    .cmp(&b.node_id)
                    .then(a.invocation_index.cmp(&b.invocation_index))
            });
            state.apply_branch_writes(branch_writes, &graph.reducers)?;

            if let Some((node_id, end_state, output)) = end_results.into_iter().next() {
                let diff = end_state.diff_against(snapshot.as_ref());
                state.apply_branch_writes(
                    vec![BranchWrites {
                        node_id: node_id.clone(),
                        invocation_index: 0,
                        writes: diff,
                    }],
                    &graph.reducers,
                )?;
                let final_state = state.snapshot();
                logger.graph_complete(&node_id, start.elapsed());
                return Ok(GraphRunResult {
                    output,
                    final_state,
                    trace,
                });
            }

            next_frontier.extend(held.drain());
            let (runnable, waiting) = reach.hold_back(next_frontier);
            if !waiting.is_empty() {
                debug!(
                    "[graph:{}] holding {:?} until no pending branch can reach them",
                    graph.name,
                    sorted_frontier(&waiting)
                );
            }
            if in_super_step {
                logger.super_step_end(&sorted_frontier(&runnable));
            }
            frontier = runnable;
            held = waiting;
        }
    }
}

fn sorted_frontier(frontier: &HashSet<String>) -> Vec<String> {
    let mut v: Vec<String> = frontier.iter().cloned().collect();
    v.sort();
    v
}

fn seed_variables(
    initial_state: &mut HashMap<String, Value>,
    variables: &[AgentVariable],
    agent_vars: Option<&AgentVariables>,
) {
    for var in variables {
        let resolved = agent_vars
            .and_then(|vars| vars.get(&var.name))
            .cloned()
            .or_else(|| var.default.clone());
        if let Some(value) = resolved {
            initial_state
                .entry(var.name.clone())
                .or_insert(Value::String(value));
        }
    }
}

fn teammate_flagged_nodes(graph: &Graph, frontier: &HashSet<String>) -> Vec<(String, String)> {
    frontier
        .iter()
        .filter_map(
            |node_id| match graph.get_node(node_id).map(|n| &n.node_type) {
                Some(NodeType::Agent(n)) if n.teammates => Some((node_id.clone(), n.agent.clone())),
                _ => None,
            },
        )
        .collect()
}

fn provision_frontier_peers(
    flagged: Vec<(String, String)>,
) -> (Option<Arc<PeerRegistry>>, HashMap<String, PeerAssignment>) {
    if flagged.len() < 2 {
        return (None, HashMap::new());
    }

    let registry = Arc::new(PeerRegistry::new());
    let mut assignments = HashMap::new();
    for (node_id, agent_name) in flagged {
        let id = graph_agent_id(&agent_name);
        let inbox = Arc::new(Inbox::new());
        registry.insert(id.clone(), node_id.clone(), Arc::clone(&inbox));
        assignments.insert(node_id, (id, inbox));
    }
    (Some(registry), assignments)
}

struct NodeHookEmitter {
    started: Vec<ResolvedHook>,
    completed: Vec<ResolvedHook>,
    failed: Vec<ResolvedHook>,
    session_name: Option<String>,
    agent_name: Option<String>,
    node_id: String,
    node_type: &'static str,
    origin: Origin,
}

impl NodeHookEmitter {
    fn resolve(ctx: &RequestContext, node_id: &str, node_type: &'static str) -> Self {
        Self {
            started: ctx.resolved_hooks(HookEvent::GraphNodeStarted),
            completed: ctx.resolved_hooks(HookEvent::GraphNodeCompleted),
            failed: ctx.resolved_hooks(HookEvent::GraphNodeFailed),
            session_name: ctx
                .session
                .as_ref()
                .map(|session| session.name().to_string()),
            agent_name: ctx.agent.as_ref().map(|agent| agent.name().to_string()),
            node_id: node_id.to_string(),
            node_type,
            origin: Origin {
                node: Some(node_id.to_string()),
                ..Origin::from(ctx)
            },
        }
    }

    fn dispatch(&self, event: Event, resolved: &[ResolvedHook]) {
        hooks::emit_resolved(
            event,
            resolved.to_vec(),
            self.session_name.as_deref(),
            self.agent_name.as_deref(),
        );
    }

    fn started(&self) {
        self.dispatch(
            Event::NodeStarted {
                origin: self.origin.clone(),
                node_id: self.node_id.clone(),
                node_type: self.node_type.to_string(),
            },
            &self.started,
        );
    }

    fn completed(&self, elapsed: Duration, route: Option<&str>) {
        self.dispatch(
            self.finished(elapsed, route.map(str::to_string), None),
            &self.completed,
        );
    }

    fn failed(&self, elapsed: Duration, error: &str) {
        self.dispatch(
            self.finished(elapsed, None, Some(error.to_string())),
            &self.failed,
        );
    }

    fn finished(&self, elapsed: Duration, route: Option<String>, error: Option<String>) -> Event {
        Event::NodeFinished {
            origin: self.origin.clone(),
            node_id: self.node_id.clone(),
            node_type: self.node_type.to_string(),
            duration_ms: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
            route,
            error,
        }
    }
}

/// Retires a teammate identity when dropped, so a branch or item task that
/// is aborted, panics, or returns early still leaves its peers seeing it as
/// finished. `mark_finished` is idempotent; an explicit earlier call is fine.
pub(super) struct PeerRetireGuard {
    pub(super) registry: Arc<PeerRegistry>,
    pub(super) id: String,
    #[cfg(test)]
    pub(super) observer: Option<FrontierObserver>,
}

impl Drop for PeerRetireGuard {
    fn drop(&mut self) {
        self.registry.mark_finished(&self.id);
        #[cfg(test)]
        if let Some(observe) = &self.observer {
            observe(&self.registry, &self.id);
        }
    }
}

pub(super) struct StepContext<'a> {
    pub graph: Arc<Graph>,
    pub script_executor: &'a ScriptExecutor,
    pub max_concurrency: usize,
    pub abort_signal: &'a AbortSignal,
    pub branch_mode: bool,
    pub headless_answers: HeadlessAnswerGuard,
}

impl StepContext<'_> {
    pub fn graph_name(&self) -> &str {
        &self.graph.name
    }
}

pub(super) enum StepResult {
    // The set of next-node ids the executor should add to the next super-step's
    // frontier. A `Vec` of length 1 for sequential routing (default) and the
    // full target list for fan-out (`next: [a, b, ...]`). Dynamic single-route
    // decisions (script `_next`, approval routes) always emit a single-element
    // vec.
    Continue(Vec<String>),
    // The node failed and its `fallback:` edge was taken. Routed exactly like
    // a single-target `Continue`; kept apart so the trace can say the target
    // was reached by fallback rather than by a clean route.
    FellBack(String),
    End(String),
}

pub(super) async fn step(
    node: &Node,
    state: &mut StateManager,
    ctx: &mut RequestContext,
    step_ctx: &StepContext<'_>,
    current: &str,
) -> Result<StepResult> {
    match &node.node_type {
        NodeType::Agent(agent_node) => {
            let outcome =
                AgentNodeExecutor::execute(current, agent_node, state, ctx, !step_ctx.branch_mode)
                    .await?;
            match outcome {
                AgentExecutionOutcome::Continue(_) => Ok(StepResult::Continue(
                    static_next_targets(node, current, "agent", step_ctx.branch_mode)?,
                )),
                AgentExecutionOutcome::FellBack(target) => Ok(StepResult::FellBack(target)),
            }
        }
        NodeType::Script(script_node) => {
            let dynamic = match step_ctx.script_executor.execute(script_node, state).await {
                Ok(n) => n,
                Err(e) => {
                    if let Some(fallback) = &script_node.fallback {
                        warn!(
                            "[graph:{}] script '{}' failed, routing to fallback '{}': {}",
                            step_ctx.graph_name(),
                            current,
                            fallback,
                            e
                        );
                        // A script node has no `state_updates` to lift its failure
                        // through, so the fallback target would otherwise see
                        // pristine state and cannot tell a crash from a clean pass.
                        state.state_mut().set(
                            SCRIPT_FALLBACK_ERROR_KEY.to_string(),
                            Value::String(truncate_script_error(script_fallback_error(
                                current,
                                &format!("{e:#}"),
                            ))),
                        );
                        return Ok(StepResult::FellBack(fallback.clone()));
                    }
                    return Err(e);
                }
            };
            let targets = match dynamic {
                Some(n) => vec![n],
                None => static_next_targets(node, current, "script", step_ctx.branch_mode)?,
            };
            Ok(StepResult::Continue(targets))
        }
        NodeType::Approval(approval_node) => {
            let next = ApprovalNodeExecutor::execute(
                current,
                approval_node,
                state,
                ctx,
                &step_ctx.headless_answers,
            )
            .await?;
            Ok(StepResult::Continue(vec![next]))
        }
        NodeType::Input(input_node) => {
            let next_id = first_next_target(node);
            let next = InputNodeExecutor::execute(
                current,
                input_node,
                next_id,
                state,
                ctx,
                &step_ctx.headless_answers,
            )
            .await?;
            Ok(StepResult::Continue(vec![next]))
        }
        NodeType::Llm(llm_node) => {
            let outcome =
                LlmNodeExecutor::execute(current, llm_node, state, ctx, step_ctx.abort_signal)
                    .await?;
            match outcome {
                LlmExecutionOutcome::Continue => Ok(StepResult::Continue(static_next_targets(
                    node,
                    current,
                    "llm",
                    step_ctx.branch_mode,
                )?)),
                LlmExecutionOutcome::FellBack(target) => Ok(StepResult::FellBack(target)),
            }
        }
        NodeType::Rag(rag_node) => {
            RagNodeExecutor::execute(rag_node, current, state, ctx).await?;
            let targets = static_next_targets(node, current, "rag", step_ctx.branch_mode)?;
            Ok(StepResult::Continue(targets))
        }
        NodeType::End(end_node) => Ok(StepResult::End(resolve_end_output(end_node, state))),
        NodeType::Map(map_node) => {
            let targets = static_next_targets(node, current, "map", step_ctx.branch_mode)?;
            MapNodeExecutor::execute(map_node, state, ctx, step_ctx, current).await?;
            Ok(StepResult::Continue(targets))
        }
    }
}

fn truncate_script_error(message: String) -> String {
    if message.len() <= SCRIPT_FALLBACK_ERROR_MAX_BYTES {
        return message;
    }
    let head_end = message.floor_char_boundary(SCRIPT_FALLBACK_ERROR_MAX_BYTES / 4);
    let tail_start =
        message.ceil_char_boundary(message.len() - (SCRIPT_FALLBACK_ERROR_MAX_BYTES - head_end));
    let dropped = tail_start - head_end;
    format!(
        "{}… [{dropped} bytes truncated] …{}",
        &message[..head_end],
        &message[tail_start..]
    )
}

/// Inside a map branch a node without `next` simply ends the item's chain; on
/// the main flow it is a routing error.
fn static_next_targets(
    node: &Node,
    current: &str,
    kind: &str,
    branch_mode: bool,
) -> Result<Vec<String>> {
    if node.next.is_none() && branch_mode {
        return Ok(Vec::new());
    }
    node.next
        .as_ref()
        .map(|t| t.as_slice().to_vec())
        .ok_or_else(|| anyhow!("{kind} node '{current}' has no `next` and is not an end node"))
}

fn first_next_target(node: &Node) -> Option<&str> {
    node.next
        .as_ref()
        .and_then(|t| t.as_slice().first().map(|s| s.as_str()))
}

fn resolve_end_output(end_node: &EndNode, state: &mut StateManager) -> String {
    apply_simple_state_updates(end_node.state_updates.as_ref(), state);
    state.interpolate_lenient(&end_node.output)
}

fn apply_simple_state_updates(updates: Option<&HashMap<String, String>>, state: &mut StateManager) {
    let Some(updates) = updates else {
        return;
    };
    for (key, template) in updates {
        let value = state.interpolate_lenient(template);
        state.state_mut().set(key.clone(), Value::String(value));
    }
}

#[cfg(test)]
mod tests {
    use super::super::types::{AgentNode, GraphSettings, NextTargets};
    use super::*;
    use indexmap::IndexMap;
    use serde_json::json;

    fn state_with(pairs: &[(&str, Value)]) -> StateManager {
        let mut map = HashMap::new();
        for (k, v) in pairs {
            map.insert((*k).into(), v.clone());
        }
        StateManager::new(map)
    }

    fn end_node(output: &str, updates: Option<HashMap<String, String>>) -> EndNode {
        EndNode {
            output: output.into(),
            state_updates: updates,
        }
    }

    #[test]
    fn resolve_end_output_interpolates_template_against_state() {
        let mut state = state_with(&[("name", json!("alice"))]);

        let node = end_node("done: {{name}}", None);

        assert_eq!(resolve_end_output(&node, &mut state), "done: alice");
    }

    #[test]
    fn resolve_end_output_applies_state_updates_before_interpolation() {
        let mut updates = HashMap::new();
        updates.insert("summary".into(), "completed for {{user}}".into());
        let node = end_node("RESULT: {{summary}}", Some(updates));

        let mut state = state_with(&[("user", json!("bob"))]);

        assert_eq!(
            resolve_end_output(&node, &mut state),
            "RESULT: completed for bob"
        );
        assert_eq!(
            state.state().get("summary"),
            Some(&json!("completed for bob"))
        );
    }

    #[test]
    fn resolve_end_output_with_empty_template_returns_empty_string() {
        let mut state = state_with(&[]);

        let node = end_node("", None);

        assert_eq!(resolve_end_output(&node, &mut state), "");
    }

    #[test]
    fn resolve_end_output_lenient_on_missing_keys() {
        let mut state = state_with(&[]);

        let node = end_node("hello {{unknown}}!", None);

        assert_eq!(resolve_end_output(&node, &mut state), "hello !");
    }

    #[test]
    fn apply_simple_state_updates_does_nothing_when_none() {
        let mut state = state_with(&[("k", json!("v"))]);

        apply_simple_state_updates(None, &mut state);

        assert_eq!(state.state().get("k"), Some(&json!("v")));
    }

    #[test]
    fn apply_simple_state_updates_overwrites_existing_values() {
        let mut updates = HashMap::new();
        updates.insert("k".into(), "new-{{k}}".into());
        let mut state = state_with(&[("k", json!("old"))]);

        apply_simple_state_updates(Some(&updates), &mut state);

        assert_eq!(state.state().get("k"), Some(&json!("new-old")));
    }

    fn variable(name: &str, default: Option<&str>) -> AgentVariable {
        AgentVariable {
            name: name.into(),
            default: default.map(Into::into),
            ..Default::default()
        }
    }

    #[test]
    fn seed_variables_fills_declared_default_when_key_absent() {
        let mut state = HashMap::new();

        seed_variables(&mut state, &[variable("foo", Some("bar"))], None);

        assert_eq!(state.get("foo"), Some(&json!("bar")));
    }

    #[test]
    fn seed_variables_agent_value_wins_over_declared_default() {
        let mut state = HashMap::new();
        let agent_vars: AgentVariables =
            IndexMap::from([("foo".to_string(), "override".to_string())]);

        seed_variables(
            &mut state,
            &[variable("foo", Some("bar"))],
            Some(&agent_vars),
        );

        assert_eq!(state.get("foo"), Some(&json!("override")));
    }

    #[test]
    fn seed_variables_never_overwrites_existing_key() {
        let mut state = HashMap::from([("foo".to_string(), json!("explicit"))]);
        let agent_vars: AgentVariables =
            IndexMap::from([("foo".to_string(), "override".to_string())]);

        seed_variables(
            &mut state,
            &[variable("foo", Some("bar"))],
            Some(&agent_vars),
        );

        assert_eq!(state.get("foo"), Some(&json!("explicit")));
    }

    #[test]
    fn seed_variables_skips_variable_with_no_value_anywhere() {
        let mut state = HashMap::new();

        seed_variables(&mut state, &[variable("foo", None)], None);

        assert!(!state.contains_key("foo"));
    }

    // The dispatcher seeds a child's `inputs:` before the executor seeds
    // variables, so a structured input outranks both a spawn-time override
    // and the declared default — the contract the review-gauntlet →
    // adversary `verification_commands` passthrough relies on.
    fn seeded_after_dispatch(
        inputs: Option<HashMap<String, Value>>,
        agent_vars: Option<&AgentVariables>,
    ) -> HashMap<String, Value> {
        seeded_after_dispatch_with_carried(HashMap::new(), IndexMap::new(), inputs, agent_vars)
    }

    /// `yaml` stands in for the graph's own `initial_state`; `carried` for
    /// the session's last-run values.
    fn seeded_after_dispatch_with_carried(
        yaml: HashMap<String, Value>,
        carried: IndexMap<String, Value>,
        inputs: Option<HashMap<String, Value>>,
        agent_vars: Option<&AgentVariables>,
    ) -> HashMap<String, Value> {
        let mut state = yaml;
        crate::graph::dispatch::seed_initial_state(&mut state, "prompt", inputs, "", &carried);
        seed_variables(&mut state, &[variable("foo", Some("default"))], agent_vars);
        state
    }

    #[test]
    fn dispatch_inputs_win_over_variable_override_and_default() {
        let agent_vars: AgentVariables =
            IndexMap::from([("foo".to_string(), "override".to_string())]);
        let inputs = HashMap::from([("foo".to_string(), json!("from-inputs"))]);

        let state = seeded_after_dispatch(Some(inputs), Some(&agent_vars));

        assert_eq!(state.get("foo"), Some(&json!("from-inputs")));
    }

    #[test]
    fn dispatch_without_inputs_lets_variable_override_beat_default() {
        let agent_vars: AgentVariables =
            IndexMap::from([("foo".to_string(), "override".to_string())]);

        let state = seeded_after_dispatch(None, Some(&agent_vars));

        assert_eq!(state.get("foo"), Some(&json!("override")));
    }

    #[test]
    fn dispatch_without_inputs_or_override_lands_declared_default() {
        let state = seeded_after_dispatch(None, None);

        assert_eq!(state.get("foo"), Some(&json!("default")));
    }

    #[test]
    fn dispatch_lone_array_input_survives_variable_seeding_as_array() {
        let agent_vars: AgentVariables =
            IndexMap::from([("foo".to_string(), "override".to_string())]);
        let inputs = HashMap::from([("foo".to_string(), json!(["echo a", "echo b"]))]);

        let state = seeded_after_dispatch(Some(inputs), Some(&agent_vars));

        assert_eq!(state.get("foo"), Some(&json!(["echo a", "echo b"])));
    }

    #[test]
    fn dispatch_inputs_win_over_carried_values() {
        let yaml = HashMap::from([("said".to_string(), json!("a"))]);
        let carried = IndexMap::from([("said".to_string(), json!("b"))]);
        let inputs = HashMap::from([("said".to_string(), json!("c"))]);

        let state = seeded_after_dispatch_with_carried(yaml, carried, Some(inputs), None);

        assert_eq!(state.get("said"), Some(&json!("c")));
    }

    #[test]
    fn dispatch_carried_values_win_over_yaml_defaults() {
        let yaml = HashMap::from([("said".to_string(), json!("a"))]);
        let carried = IndexMap::from([("said".to_string(), json!("b"))]);

        let state = seeded_after_dispatch_with_carried(yaml, carried, None, None);

        assert_eq!(state.get("said"), Some(&json!("b")));
    }

    /// The full ladder in one map: the YAML seed for the declared variable
    /// `foo` beats both its agent override and its default; `said` is
    /// overlaid by the carried value and then by the input; a key only the
    /// YAML declares survives.
    #[test]
    fn dispatch_seeding_ladder_is_variables_yaml_carried_inputs() {
        let yaml = HashMap::from([
            ("foo".to_string(), json!("from yaml")),
            ("said".to_string(), json!("a")),
            ("mode".to_string(), json!("fast")),
        ]);
        let carried = IndexMap::from([("said".to_string(), json!("b"))]);
        let inputs = HashMap::from([("said".to_string(), json!("c"))]);
        let agent_vars: AgentVariables =
            IndexMap::from([("foo".to_string(), "override".to_string())]);

        let state =
            seeded_after_dispatch_with_carried(yaml, carried, Some(inputs), Some(&agent_vars));

        assert_eq!(state.get("foo"), Some(&json!("from yaml")));
        assert_eq!(state.get("said"), Some(&json!("c")));
        assert_eq!(state.get("mode"), Some(&json!("fast")));
        assert_eq!(state.get("initial_prompt"), Some(&json!("prompt")));
    }

    fn agent_node(id: &str, teammates: bool) -> Node {
        Node {
            id: id.into(),
            description: String::new(),
            node_type: NodeType::Agent(AgentNode {
                agent: format!("{id}-agent"),
                prompt: "p".into(),
                state_updates: None,
                output_schema: None,
                timeout: None,
                max_attempts: 1,
                fallback: None,
                inputs: None,
                teammates,
            }),
            next: None,
        }
    }

    fn terminal_node(id: &str) -> Node {
        Node {
            id: id.into(),
            description: String::new(),
            node_type: NodeType::End(EndNode {
                output: String::new(),
                state_updates: None,
            }),
            next: None,
        }
    }

    fn graph_of(nodes: Vec<Node>) -> Graph {
        let start = nodes[0].id.clone();
        let mut map: IndexMap<String, Node> = IndexMap::new();
        for node in nodes {
            map.insert(node.id.clone(), node);
        }

        Graph {
            name: "t".into(),
            description: String::new(),
            version: "1.0".into(),
            model: None,
            temperature: None,
            top_p: None,
            reasoning_effort: None,
            max_concurrent_jobs: None,
            can_spawn_agents: None,
            max_concurrent_agents: None,
            max_agent_depth: None,
            global_tools: Vec::new(),
            hooks: Default::default(),
            global_hooks: Vec::new(),
            mcp_servers: Vec::new(),
            mcp_tools: None,
            skills_enabled: None,
            enabled_skills: None,
            inject_skill_instructions: None,
            skill_instructions: None,
            conversation_starters: Vec::new(),
            variables: Vec::new(),
            settings: GraphSettings::default(),
            initial_state: HashMap::new(),
            session: None,
            carry: Vec::new(),
            reducers: HashMap::new(),
            start,
            nodes: map,
        }
    }

    #[test]
    fn teammate_flagged_nodes_selects_only_flagged_agent_nodes() {
        let graph = graph_of(vec![
            agent_node("a", true),
            agent_node("b", true),
            agent_node("c", false),
            terminal_node("done"),
        ]);
        let frontier: HashSet<String> = ["a", "b", "c", "done"]
            .iter()
            .map(|s| s.to_string())
            .collect();

        let mut flagged = teammate_flagged_nodes(&graph, &frontier);
        flagged.sort();

        assert_eq!(
            flagged,
            vec![
                ("a".to_string(), "a-agent".to_string()),
                ("b".to_string(), "b-agent".to_string()),
            ]
        );
    }

    #[test]
    fn provision_frontier_peers_two_flagged_share_one_registry() {
        let flagged = vec![
            ("a".to_string(), "worker".to_string()),
            ("b".to_string(), "worker".to_string()),
        ];

        let (registry, assignments) = provision_frontier_peers(flagged);

        let registry = registry.expect("two flagged nodes should get a registry");
        assert_eq!(assignments.len(), 2);
        let roster = registry.roster();
        assert_eq!(roster.len(), 2);

        let (id_a, inbox_a) = &assignments["a"];
        let (id_b, _) = &assignments["b"];
        assert_ne!(id_a, id_b);
        let resolved = registry.get(id_a).expect("assigned id should resolve");
        assert!(Arc::ptr_eq(&resolved, inbox_a));
        assert!(roster.iter().any(|(id, label)| id == id_a && label == "a"));
        assert!(roster.iter().any(|(id, label)| id == id_b && label == "b"));
    }

    #[test]
    fn provision_frontier_peers_single_flagged_gets_no_registry() {
        let (registry, assignments) =
            provision_frontier_peers(vec![("a".to_string(), "worker".to_string())]);

        assert!(registry.is_none());
        assert!(assignments.is_empty());
    }

    #[test]
    fn provision_frontier_peers_empty_frontier_gets_no_registry() {
        let (registry, assignments) = provision_frontier_peers(Vec::new());

        assert!(registry.is_none());
        assert!(assignments.is_empty());
    }

    #[test]
    fn static_next_targets_branch_mode_treats_missing_next_as_terminal() {
        let node = agent_node("n", false);

        let targets = static_next_targets(&node, "n", "agent", true).unwrap();

        assert!(targets.is_empty());
    }

    #[test]
    fn static_next_targets_main_flow_still_errors_without_next() {
        let node = agent_node("n", false);

        let msg = static_next_targets(&node, "n", "agent", false)
            .unwrap_err()
            .to_string();

        assert!(
            msg.contains("agent node 'n' has no `next` and is not an end node"),
            "{msg}"
        );
    }

    #[test]
    fn static_next_targets_returns_declared_targets_in_both_modes() {
        let mut node = agent_node("n", false);
        node.next = Some(NextTargets::Many(vec!["a".into(), "b".into()]));

        for branch_mode in [false, true] {
            let targets = static_next_targets(&node, "n", "agent", branch_mode).unwrap();
            assert_eq!(targets, vec!["a".to_string(), "b".to_string()]);
        }
    }
}

#[cfg(test)]
mod integration_tests {
    use super::*;
    use crate::config::paths;
    use crate::config::{Agent, AgentConfig, AppConfig, AppState, WorkingMode};
    #[cfg(unix)]
    use crate::function::jobs::RingBuf;
    use crate::hooks::HookDef;
    #[cfg(unix)]
    use crate::supervisor::{JobHandle, JobResult, JobState, JobStatus, Supervisor, notification};
    use crate::utils::{create_abort_signal, temp_file};
    use parking_lot::Mutex;
    use serial_test::serial;
    use std::fs;
    #[cfg(unix)]
    use std::mem;

    fn cmd_available(name: &str) -> bool {
        which::which(name).is_ok()
    }

    fn hooks_config(entries: &[(&str, &str)]) -> hooks::HooksMap {
        let mut map = hooks::HooksMap::new();
        for (event, name) in entries {
            map.entry((*event).to_string()).or_default().push(HookDef {
                name: (*name).to_string(),
                command: "true".to_string(),
            });
        }
        map
    }

    fn ctx_with_global_hooks(hooks: hooks::HooksMap) -> RequestContext {
        let mut app = AppState::test_default();
        app.config = Arc::new(AppConfig {
            hooks,
            ..Default::default()
        });
        RequestContext::new(Arc::new(app), WorkingMode::Cmd)
    }

    fn hook_captures_named(name: &str) -> Vec<hooks::test_sink::Capture> {
        hooks::test_sink::snapshot()
            .into_iter()
            .filter(|capture| capture.hook_name == name)
            .collect()
    }

    struct TestWorkspace {
        dir: PathBuf,
    }

    impl TestWorkspace {
        fn new() -> Self {
            let dir = temp_file("-graph-integration-", "");
            fs::create_dir_all(&dir).unwrap();
            Self { dir }
        }

        fn write_script(&self, name: &str, contents: &str) {
            fs::write(self.dir.join(name), contents).unwrap();
        }
    }

    impl Drop for TestWorkspace {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn make_ctx() -> RequestContext {
        RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd)
    }

    #[tokio::test]
    async fn static_fan_out_merges_branch_writes_via_append_reducer() {
        if !cmd_available("bash") {
            eprintln!("skipping: bash not available");
            return;
        }
        let ws = TestWorkspace::new();
        ws.write_script("dispatcher.sh", "#!/bin/bash\necho '{}'\n");
        ws.write_script(
            "worker_a.sh",
            "#!/bin/bash\necho '{\"results\": \"alpha\"}'\n",
        );
        ws.write_script(
            "worker_b.sh",
            "#!/bin/bash\necho '{\"results\": \"beta\"}'\n",
        );

        let yaml = r#"
name: static_fan_out_test
start: dispatcher
reducers:
  results: append
nodes:
  dispatcher:
    type: script
    script: dispatcher.sh
    state_updates: {}
    next: [worker_a, worker_b]
  worker_a:
    type: script
    script: worker_a.sh
    state_updates: {}
    next: join
  worker_b:
    type: script
    script: worker_b.sh
    state_updates: {}
    next: join
  join:
    type: end
    output: "{{results}}"
"#;
        let graph: Graph = serde_yaml::from_str(yaml).unwrap();
        let mut ctx = make_ctx();
        let abort = create_abort_signal();
        let result = GraphExecutor::new(graph, &ws.dir)
            .execute(&mut ctx, abort)
            .await
            .unwrap_or_else(|e| panic!("executor failed: {e:#}"));

        let parsed: Value = serde_json::from_str(&result)
            .unwrap_or_else(|_| panic!("expected JSON array, got: {result}"));
        let arr = parsed.as_array().expect("results should be an array");
        assert_eq!(arr.len(), 2, "expected 2 elements, got: {result}");
        let strs: Vec<&str> = arr.iter().filter_map(|v| v.as_str()).collect();
        assert!(strs.contains(&"alpha"), "missing 'alpha' in {strs:?}");
        assert!(strs.contains(&"beta"), "missing 'beta' in {strs:?}");
    }

    #[tokio::test]
    async fn execute_with_trace_orders_fan_out_steps_by_node_id() {
        if !cmd_available("bash") {
            eprintln!("skipping: bash not available");
            return;
        }
        let ws = TestWorkspace::new();
        ws.write_script("dispatcher.sh", "#!/bin/bash\necho '{}'\n");
        ws.write_script(
            "worker_a.sh",
            "#!/bin/bash\necho '{\"results\": \"alpha\"}'\n",
        );
        ws.write_script(
            "worker_b.sh",
            "#!/bin/bash\necho '{\"results\": \"beta\"}'\n",
        );

        let yaml = r#"
name: fan_out_trace_test
start: dispatcher
reducers:
  results: append
nodes:
  dispatcher:
    type: script
    script: dispatcher.sh
    state_updates: {}
    next: [worker_a, worker_b]
  worker_a:
    type: script
    script: worker_a.sh
    state_updates: {}
    next: join
  worker_b:
    type: script
    script: worker_b.sh
    state_updates: {}
    next: join
  join:
    type: end
    output: "{{results}}"
"#;
        let graph: Graph = serde_yaml::from_str(yaml).unwrap();
        let mut ctx = make_ctx();
        let abort = create_abort_signal();
        let result = GraphExecutor::new(graph, &ws.dir)
            .execute_with_trace(&mut ctx, abort)
            .await
            .unwrap_or_else(|e| panic!("executor failed: {e:#}"));

        assert_eq!(result.trace.len(), 4);
        let steps: Vec<(&str, usize, &TraceOutcome)> = result
            .trace
            .iter()
            .map(|s| (s.node_id.as_str(), s.visit, &s.outcome))
            .collect();
        let to = |id: &str| TraceOutcome::Routed { to: id.to_string() };
        assert_eq!(
            steps,
            vec![
                ("dispatcher", 1, &to("worker_a, worker_b")),
                ("worker_a", 1, &to("join")),
                ("worker_b", 1, &to("join")),
                ("join", 1, &TraceOutcome::End),
            ]
        );
    }

    /// Two parallel agent branches whose `state_updates` only read `{{output}}`
    /// leave the key as they found it (absent), so the join sees no write to
    /// `output` from either side and needs no reducer for it.
    #[tokio::test]
    #[serial]
    async fn parallel_state_updates_branches_do_not_contend_on_output() {
        if !cmd_available("bash") || !cmd_available("python3") {
            eprintln!("skipping: bash or python3 not available");
            return;
        }
        let _guard = TestConfigDirGuard::new("graph-executor-tests");
        materialize_probe_agent(0.0);
        let ws = TestWorkspace::new();
        ws.write_script("dispatcher.sh", "#!/bin/bash\necho '{}'\n");

        let yaml = format!(
            r#"
name: t
settings:
  validate_before_run: false
start: dispatcher
nodes:
  dispatcher:
    type: script
    script: dispatcher.sh
    state_updates: {{}}
    next: [a, b]
  a:
    type: agent
    agent: {PROBE_AGENT}
    prompt: "p"
    state_updates:
      note_a: "{{{{output}}}}"
    next: join
  b:
    type: agent
    agent: {PROBE_AGENT}
    prompt: "p"
    state_updates:
      note_b: "{{{{output}}}}"
    next: join
  join:
    type: end
    output: "{{{{note_a}}}}|{{{{note_b}}}}"
"#
        );
        let graph: Graph = serde_yaml::from_str(&yaml).unwrap();
        let mut ctx = make_ctx();
        let abort = create_abort_signal();
        let result = GraphExecutor::new(graph, &ws.dir)
            .execute(&mut ctx, abort)
            .await
            .unwrap_or_else(|e| panic!("executor failed: {e:#}"));

        assert_eq!(result, "held|held");
    }

    /// An agent node that fails but declares a fallback must surface the
    /// failure to observers as `agent.failed`, fired at the point of
    /// failure, even though the fallback then converts it into a normal
    /// node completion that routes to the fallback target — so the same
    /// node also yields `graph.node.completed`, never `graph.node.failed`.
    #[tokio::test]
    async fn agent_node_failure_with_fallback_fires_agent_failed_and_node_completed() {
        let _sink = hooks::test_sink::install();
        let mut ctx = ctx_with_global_hooks(hooks_config(&[
            ("agent.failed", "t037_fb_agent_failed"),
            ("graph.node.completed", "t037_fb_node_completed"),
            ("graph.node.failed", "t037_fb_node_failed"),
        ]));
        // Forces the agent node to fail before it ever loads the (absent)
        // agent from disk, keeping the test hermetic.
        ctx.current_depth = crate::config::default_max_agent_depth();

        let yaml = r#"
name: t
settings:
  validate_before_run: false
start: worker
nodes:
  worker:
    type: agent
    agent: missing_agent
    prompt: p
    fallback: recover
    next: done
  recover:
    type: end
    output: recovered
  done:
    type: end
    output: done
"#;
        let graph: Graph = serde_yaml::from_str(yaml).unwrap();
        let abort = create_abort_signal();
        let result = GraphExecutor::new(graph, ".")
            .execute(&mut ctx, abort)
            .await
            .unwrap_or_else(|e| panic!("executor failed: {e:#}"));
        assert_eq!(result, "recovered");

        let agent_failed = hook_captures_named("t037_fb_agent_failed");
        assert_eq!(agent_failed.len(), 1, "{agent_failed:?}");
        assert_eq!(agent_failed[0].envs["COYOTE_EVENT"], "agent.failed");
        assert_eq!(agent_failed[0].envs["COYOTE_AGENT_ID"], "worker");
        assert_eq!(agent_failed[0].envs["COYOTE_AGENT_NAME"], "missing_agent");
        assert!(
            agent_failed[0].envs["COYOTE_AGENT_ERROR"].contains("Max agent depth exceeded"),
            "{:?}",
            agent_failed[0].envs
        );

        let node_completed = hook_captures_named("t037_fb_node_completed");
        let worker_completed: Vec<_> = node_completed
            .iter()
            .filter(|capture| capture.envs["COYOTE_NODE_ID"] == "worker")
            .collect();
        assert_eq!(worker_completed.len(), 1, "{node_completed:?}");
        assert_eq!(worker_completed[0].envs["COYOTE_NODE_TYPE"], "agent");
        assert_eq!(worker_completed[0].envs["COYOTE_NODE_ROUTE"], "recover");

        let node_failed = hook_captures_named("t037_fb_node_failed");
        assert!(
            node_failed
                .iter()
                .all(|capture| capture.envs["COYOTE_NODE_ID"] != "worker"),
            "a node that continues via fallback must not fire graph.node.failed: {node_failed:?}"
        );
    }

    #[tokio::test]
    async fn script_node_failure_with_fallback_records_error_in_state() {
        if !cmd_available("bash") {
            eprintln!("skipping: bash not available");
            return;
        }
        let ws = TestWorkspace::new();
        ws.write_script(
            "gate.sh",
            "#!/bin/bash\necho 'jq: Argument list too long' >&2\nexit 126\n",
        );

        let yaml = format!(
            r#"
name: t
start: gate
initial_state:
  {SCRIPT_FALLBACK_ERROR_KEY}: ''
nodes:
  gate:
    type: script
    script: gate.sh
    fallback: recover
    next: done
  recover:
    type: end
    output: "recovered: {{{{{SCRIPT_FALLBACK_ERROR_KEY}}}}}"
  done:
    type: end
    output: done
"#
        );
        let graph: Graph = serde_yaml::from_str(&yaml).unwrap();
        let mut ctx = make_ctx();
        let abort = create_abort_signal();
        let result = GraphExecutor::new(graph, &ws.dir)
            .execute(&mut ctx, abort)
            .await
            .unwrap_or_else(|e| panic!("executor failed: {e:#}"));

        assert!(
            result.starts_with("recovered: script 'gate' failed: "),
            "{result}"
        );
        assert!(result.contains("exit code"), "{result}");
        assert!(result.contains("jq: Argument list too long"), "{result}");
    }

    /// A script crash absorbed by `fallback:` reports itself as `FellBack`,
    /// not as a clean `Continue` to the same target, so the engine trace can
    /// label the route. A clean `_next` to that very node stays `Continue`.
    #[tokio::test]
    async fn script_fallback_route_is_reported_as_fell_back() {
        if !cmd_available("bash") {
            eprintln!("skipping: bash not available");
            return;
        }
        let ws = TestWorkspace::new();
        ws.write_script("crash.sh", "#!/bin/bash\nexit 3\n");
        ws.write_script("clean.sh", "#!/bin/bash\necho '{\"_next\": \"recover\"}'\n");

        let yaml = r#"
name: t
start: crash
nodes:
  crash:
    type: script
    script: crash.sh
    fallback: recover
    next: done
  clean:
    type: script
    script: clean.sh
    next: done
  recover:
    type: end
    output: recovered
  done:
    type: end
    output: done
"#;
        let graph: Arc<Graph> = Arc::new(serde_yaml::from_str(yaml).unwrap());
        let script = ScriptExecutor::new(&ws.dir);
        let abort = create_abort_signal();
        let step_ctx = StepContext {
            graph: Arc::clone(&graph),
            script_executor: &script,
            max_concurrency: 1,
            abort_signal: &abort,
            branch_mode: false,
            headless_answers: HeadlessAnswerGuard::default(),
        };
        let mut ctx = make_ctx();

        let mut state = StateManager::new(HashMap::new());
        let crashed = step(
            graph.get_node("crash").unwrap(),
            &mut state,
            &mut ctx,
            &step_ctx,
            "crash",
        )
        .await
        .unwrap_or_else(|e| panic!("step failed: {e:#}"));
        assert!(matches!(crashed, StepResult::FellBack(ref t) if t == "recover"));

        let mut state = StateManager::new(HashMap::new());
        let routed = step(
            graph.get_node("clean").unwrap(),
            &mut state,
            &mut ctx,
            &step_ctx,
            "clean",
        )
        .await
        .unwrap_or_else(|e| panic!("step failed: {e:#}"));
        assert!(matches!(routed, StepResult::Continue(ref t) if t == &["recover".to_string()]));
    }

    /// Taking a script node's `fallback:` edge is still a completed node to
    /// every observer: the run lands on the fallback target with the
    /// recorded error, `graph.node.completed` fires once for the crashed
    /// node with `COYOTE_NODE_ROUTE` naming the fallback target (the same
    /// payload a clean route produces), and `graph.node.failed` stays
    /// silent for it. The fallback target's own completion is routed as a
    /// clean `END`.
    #[tokio::test]
    async fn script_crash_taken_by_fallback_completes_the_node_with_the_fallback_route() {
        if !cmd_available("bash") {
            eprintln!("skipping: bash not available");
            return;
        }
        let _sink = hooks::test_sink::install();
        let mut ctx = ctx_with_global_hooks(hooks_config(&[
            ("graph.node.completed", "probe_fb_node_completed"),
            ("graph.node.failed", "probe_fb_node_failed"),
        ]));
        let ws = TestWorkspace::new();
        ws.write_script("gate.sh", "#!/bin/bash\necho 'gate exploded' >&2\nexit 7\n");
        ws.write_script("after.sh", "#!/bin/bash\necho '{}'\n");

        let yaml = format!(
            r#"
name: t
start: gate
initial_state:
  {SCRIPT_FALLBACK_ERROR_KEY}: ''
nodes:
  gate:
    type: script
    script: gate.sh
    fallback: recover
    next: done
  recover:
    type: script
    script: after.sh
    next: recovered
  recovered:
    type: end
    output: "recovered: {{{{{SCRIPT_FALLBACK_ERROR_KEY}}}}}"
  done:
    type: end
    output: done
"#
        );
        let graph: Graph = serde_yaml::from_str(&yaml).unwrap();
        let abort = create_abort_signal();
        let result = GraphExecutor::new(graph, &ws.dir)
            .execute(&mut ctx, abort)
            .await
            .unwrap_or_else(|e| panic!("executor failed: {e:#}"));
        assert!(
            result.starts_with("recovered: script 'gate' failed: "),
            "{result}"
        );
        assert!(result.contains("gate exploded"), "{result}");

        let completed = hook_captures_named("probe_fb_node_completed");
        let route_of = |node_id: &str| -> String {
            let hits: Vec<_> = completed
                .iter()
                .filter(|c| c.envs["COYOTE_NODE_ID"] == node_id)
                .collect();
            assert_eq!(
                hits.len(),
                1,
                "one graph.node.completed for '{node_id}': {completed:?}"
            );
            assert_eq!(hits[0].envs["COYOTE_NODE_TYPE"], "script");
            hits[0].envs["COYOTE_NODE_ROUTE"].clone()
        };
        assert_eq!(route_of("gate"), "recover");
        assert_eq!(route_of("recover"), "recovered");

        let failed = hook_captures_named("probe_fb_node_failed");
        assert!(
            failed.iter().all(|c| c.envs["COYOTE_NODE_ID"] != "gate"),
            "a crash absorbed by fallback must not fire graph.node.failed: {failed:?}"
        );
    }

    /// Two parallel script nodes that both crash each write
    /// `SCRIPT_FALLBACK_ERROR_KEY` in the same super-step. Graphs normally
    /// don't declare a reducer for an engine-written key, so the merge must
    /// join the writes itself instead of bailing on the collision (an
    /// explicit reducer still wins).
    #[tokio::test]
    async fn parallel_script_fallbacks_join_recorded_errors() {
        if !cmd_available("bash") {
            eprintln!("skipping: bash not available");
            return;
        }
        let ws = TestWorkspace::new();
        ws.write_script("dispatcher.sh", "#!/bin/bash\necho '{}'\n");
        ws.write_script("a.sh", "#!/bin/bash\necho 'a broke' >&2\nexit 1\n");
        ws.write_script("b.sh", "#!/bin/bash\necho 'b broke' >&2\nexit 1\n");

        let yaml = format!(
            r#"
name: t
start: dispatcher
initial_state:
  {SCRIPT_FALLBACK_ERROR_KEY}: ''
nodes:
  dispatcher:
    type: script
    script: dispatcher.sh
    state_updates: {{}}
    next: [a, b]
  a:
    type: script
    script: a.sh
    state_updates: {{}}
    fallback: recover
    next: join
  b:
    type: script
    script: b.sh
    state_updates: {{}}
    fallback: recover
    next: join
  join:
    type: end
    output: joined
  recover:
    type: end
    output: "recovered: {{{{{SCRIPT_FALLBACK_ERROR_KEY}}}}}"
"#
        );
        let graph: Graph = serde_yaml::from_str(&yaml).unwrap();
        let mut ctx = make_ctx();
        let abort = create_abort_signal();
        let result = GraphExecutor::new(graph, &ws.dir)
            .execute(&mut ctx, abort)
            .await
            .unwrap_or_else(|e| panic!("executor failed: {e:#}"));

        assert!(result.starts_with("recovered: "), "{result}");
        assert!(result.contains("script 'a' failed"), "{result}");
        assert!(result.contains("a broke"), "{result}");
        assert!(result.contains("script 'b' failed"), "{result}");
        assert!(result.contains("b broke"), "{result}");
    }

    async fn run_with_trace(ws: &TestWorkspace, yaml: &str) -> GraphRunResult {
        let graph: Graph = serde_yaml::from_str(yaml).unwrap();
        let mut ctx = make_ctx();
        GraphExecutor::new(graph, &ws.dir)
            .execute_with_trace(&mut ctx, create_abort_signal())
            .await
            .unwrap_or_else(|e| panic!("executor failed: {e:#}"))
    }

    fn runs_of(result: &GraphRunResult, id: &str) -> usize {
        result.trace.iter().filter(|s| s.node_id == id).count()
    }

    fn output_json(result: &GraphRunResult) -> Value {
        serde_json::from_str(&result.output)
            .unwrap_or_else(|_| panic!("expected JSON output, got: {}", result.output))
    }

    fn trace_position(result: &GraphRunResult, id: &str) -> usize {
        result
            .trace
            .iter()
            .position(|s| s.node_id == id)
            .unwrap_or_else(|| panic!("'{id}' never ran: {:?}", result.trace))
    }

    const FALLBACK_JOIN_GRAPH: &str = r#"
name: fallback_join_test
start: fork
nodes:
  fork:
    type: script
    script: fork.sh
    next: [a, b]
  a:
    type: script
    script: a.sh
    state_updates: {}
    next: join
  b:
    type: script
    script: b.sh
    state_updates: {}
    fallback: b_fault
    next: join
  b_fault:
    type: script
    script: b_fault.sh
    next: join
  join:
    type: script
    script: join.py
    next: after
  after:
    type: script
    script: after.py
    next: done
  done:
    type: end
    output: "{{findings}}"
"#;

    fn fallback_join_workspace(b_script: &str) -> TestWorkspace {
        let ws = TestWorkspace::new();
        ws.write_script("fork.sh", "#!/bin/bash\necho '{}'\n");
        ws.write_script("a.sh", "#!/bin/bash\necho '{\"a_out\": \"from-a\"}'\n");
        ws.write_script("b.sh", b_script);
        ws.write_script(
            "b_fault.sh",
            "#!/bin/bash\necho '{\"b_out\": \"from-b-fault\"}'\n",
        );
        ws.write_script(
            "join.py",
            r#"#!/usr/bin/env python3
import os, json
state = json.loads(os.environ.get("GRAPH_STATE", "{}"))
print(json.dumps({"findings": [state["a_out"], state["b_out"]]}))
"#,
        );
        ws.write_script(
            "after.py",
            r#"#!/usr/bin/env python3
import os, json
state = json.loads(os.environ.get("GRAPH_STATE", "{}"))
print(json.dumps({"findings": state["findings"] + ["after"]}))
"#,
        );
        ws
    }

    #[tokio::test]
    async fn join_waits_for_a_branch_that_took_its_fallback() {
        if !cmd_available("python3") {
            eprintln!("skipping: python3 not available");
            return;
        }
        let ws = fallback_join_workspace("#!/bin/bash\nexit 1\n");
        let result = run_with_trace(&ws, FALLBACK_JOIN_GRAPH).await;

        assert_eq!(
            output_json(&result),
            serde_json::json!(["from-a", "from-b-fault", "after"])
        );
        assert_eq!(runs_of(&result, "join"), 1, "{:?}", result.trace);
        assert_eq!(runs_of(&result, "after"), 1, "{:?}", result.trace);
        assert!(trace_position(&result, "b_fault") < trace_position(&result, "join"));
    }

    #[tokio::test]
    async fn join_runs_once_when_no_branch_falls_back() {
        if !cmd_available("python3") {
            eprintln!("skipping: python3 not available");
            return;
        }
        let ws = fallback_join_workspace("#!/bin/bash\necho '{\"b_out\": \"from-b\"}'\n");
        let result = run_with_trace(&ws, FALLBACK_JOIN_GRAPH).await;

        assert_eq!(
            output_json(&result),
            serde_json::json!(["from-a", "from-b", "after"])
        );
        assert_eq!(runs_of(&result, "join"), 1, "{:?}", result.trace);
        assert_eq!(runs_of(&result, "b_fault"), 0, "{:?}", result.trace);
    }

    #[tokio::test]
    async fn join_of_three_uneven_branches_runs_once_after_the_longest() {
        if !cmd_available("bash") {
            eprintln!("skipping: bash not available");
            return;
        }
        let ws = TestWorkspace::new();
        ws.write_script("noop.sh", "#!/bin/bash\necho '{}'\n");
        let yaml = r#"
name: three_branch_join_test
start: fork
nodes:
  fork:
    type: script
    script: noop.sh
    next: [a, b1, c1]
  a:
    type: script
    script: noop.sh
    state_updates: {}
    next: join
  b1:
    type: script
    script: noop.sh
    state_updates: {}
    next: b2
  b2:
    type: script
    script: noop.sh
    next: join
  c1:
    type: script
    script: noop.sh
    state_updates: {}
    next: c2
  c2:
    type: script
    script: noop.sh
    next: c3
  c3:
    type: script
    script: noop.sh
    next: join
  join:
    type: script
    script: noop.sh
    next: done
  done:
    type: end
    output: ok
"#;
        let result = run_with_trace(&ws, yaml).await;

        let order: Vec<&str> = result.trace.iter().map(|s| s.node_id.as_str()).collect();
        assert_eq!(
            order,
            vec!["fork", "a", "b1", "c1", "b2", "c2", "c3", "join", "done"]
        );
        let join = &result.trace[trace_position(&result, "join")];
        assert_eq!(join.visit, 1);
    }

    /// `b2` declares `join` as its static target but routes elsewhere at run
    /// time. `a` reaches `join` while `b2` is still pending, so `join` is
    /// held for a step and released once `b2` has gone.
    const ROUTE_AWAY_GRAPH: &str = r#"
name: route_away_test
start: fork
nodes:
  fork:
    type: script
    script: noop.sh
    next: [a, b1]
  a:
    type: script
    script: noop.sh
    state_updates: {}
    next: join
  b1:
    type: script
    script: noop.sh
    state_updates: {}
    next: b2
  b2:
    type: script
    script: route.sh
    next: join
  side:
    type: script
    script: noop.sh
    next: done
  stop:
    type: end
    output: stopped
  join:
    type: script
    script: noop.sh
    next: done
  done:
    type: end
    output: joined
"#;

    fn route_away_workspace(route_to: &str) -> TestWorkspace {
        let ws = TestWorkspace::new();
        ws.write_script("noop.sh", "#!/bin/bash\necho '{}'\n");
        ws.write_script(
            "route.sh",
            &format!("#!/bin/bash\necho '{{\"_next\": \"{route_to}\"}}'\n"),
        );
        ws
    }

    #[tokio::test]
    async fn branch_routing_away_from_the_join_releases_it() {
        if !cmd_available("bash") {
            eprintln!("skipping: bash not available");
            return;
        }
        let ws = route_away_workspace("side");
        let result = run_with_trace(&ws, ROUTE_AWAY_GRAPH).await;

        assert_eq!(result.output, "joined");
        let order: Vec<&str> = result.trace.iter().map(|s| s.node_id.as_str()).collect();
        assert_eq!(order, vec!["fork", "a", "b1", "b2", "join", "side", "done"]);
    }

    #[tokio::test]
    async fn branch_ending_after_the_join_is_held_ends_the_run() {
        if !cmd_available("bash") {
            eprintln!("skipping: bash not available");
            return;
        }
        let ws = route_away_workspace("stop");
        let result = run_with_trace(&ws, ROUTE_AWAY_GRAPH).await;

        assert_eq!(result.output, "stopped");
        let order: Vec<&str> = result.trace.iter().map(|s| s.node_id.as_str()).collect();
        assert_eq!(order, vec!["fork", "a", "b1", "b2", "join", "stop"]);
    }

    #[tokio::test]
    async fn join_that_loops_back_to_a_branch_waits_for_that_branch_first() {
        if !cmd_available("python3") {
            eprintln!("skipping: python3 not available");
            return;
        }
        let ws = TestWorkspace::new();
        ws.write_script("fork.sh", "#!/bin/bash\necho '{}'\n");
        ws.write_script("x.sh", "#!/bin/bash\necho '{\"x_out\": \"from-x\"}'\n");
        ws.write_script("y.sh", "#!/bin/bash\necho '{\"y_out\": \"from-y\"}'\n");
        ws.write_script(
            "join.py",
            r#"#!/usr/bin/env python3
import os, json
state = json.loads(os.environ.get("GRAPH_STATE", "{}"))
if state["looped"]:
    print("{}")
else:
    print(json.dumps({
        "first_join": [state.get("x_out"), state.get("y_out")],
        "looped": True,
        "_next": "y",
    }))
"#,
        );
        let yaml = r#"
name: loop_back_join_test
start: fork
initial_state:
  looped: false
nodes:
  fork:
    type: script
    script: fork.sh
    next: [x, y]
  x:
    type: script
    script: x.sh
    state_updates: {}
    next: join
  y:
    type: script
    script: y.sh
    state_updates: {}
    next: join
  join:
    type: script
    script: join.py
    next: done
  done:
    type: end
    output: "{{first_join}}"
"#;
        let result = run_with_trace(&ws, yaml).await;

        let order: Vec<&str> = result.trace.iter().map(|s| s.node_id.as_str()).collect();
        assert_eq!(order, vec!["fork", "x", "y", "join", "y", "join", "done"]);
        assert_eq!(
            output_json(&result),
            serde_json::json!(["from-x", "from-y"])
        );
    }

    #[tokio::test]
    async fn branch_looping_on_itself_holds_the_join_only_until_it_leaves() {
        if !cmd_available("python3") {
            eprintln!("skipping: python3 not available");
            return;
        }
        let ws = TestWorkspace::new();
        ws.write_script("noop.sh", "#!/bin/bash\necho '{}'\n");
        ws.write_script(
            "spin.py",
            r#"#!/usr/bin/env python3
import os, json
state = json.loads(os.environ.get("GRAPH_STATE", "{}"))
count = state["spins"] + 1
out = {"spins": count}
if count < 3:
    out["_next"] = "b"
print(json.dumps(out))
"#,
        );
        let yaml = r#"
name: self_loop_join_test
start: fork
initial_state:
  spins: 0
nodes:
  fork:
    type: script
    script: noop.sh
    next: [a, b]
  a:
    type: script
    script: noop.sh
    state_updates: {}
    next: join
  b:
    type: script
    script: spin.py
    state_updates: {}
    next: join
  join:
    type: script
    script: noop.sh
    next: done
  done:
    type: end
    output: "{{spins}}"
"#;
        let result = run_with_trace(&ws, yaml).await;

        assert_eq!(result.output, "3");
        assert_eq!(runs_of(&result, "b"), 3, "{:?}", result.trace);
        assert_eq!(runs_of(&result, "join"), 1, "{:?}", result.trace);
    }

    #[tokio::test]
    async fn map_branch_beside_a_two_hop_branch_joins_once() {
        if !cmd_available("bash") {
            eprintln!("skipping: bash not available");
            return;
        }
        let ws = TestWorkspace::new();
        ws.write_script("noop.sh", "#!/bin/bash\necho '{}'\n");
        ws.write_script("worker.sh", "#!/bin/bash\necho '{\"output\": \"w\"}'\n");
        let yaml = r#"
name: map_join_test
start: fork
initial_state:
  items: [1, 2]
nodes:
  fork:
    type: script
    script: noop.sh
    next: [m, b1]
  m:
    type: map
    over: "{{items}}"
    as: item
    branch: worker
    collect_into: results
    next: join
  worker:
    type: script
    script: worker.sh
    state_updates: {}
  b1:
    type: script
    script: noop.sh
    state_updates: {}
    next: b2
  b2:
    type: script
    script: noop.sh
    next: join
  join:
    type: script
    script: noop.sh
    next: done
  done:
    type: end
    output: "{{results}}"
"#;
        let result = run_with_trace(&ws, yaml).await;

        assert_eq!(output_json(&result), serde_json::json!(["w", "w"]));
        assert_eq!(runs_of(&result, "join"), 1, "{:?}", result.trace);
        assert!(trace_position(&result, "b2") < trace_position(&result, "join"));
    }

    /// The failure chain carries the script's whole stderr, which for a
    /// verification gate can be a full test transcript. The recorded error
    /// must stay bounded so it does not blow up state or the prompts that
    /// interpolate it, and must keep the tail, where the fatal line lands.
    #[tokio::test]
    async fn script_node_failure_with_fallback_truncates_recorded_error() {
        if !cmd_available("bash") {
            eprintln!("skipping: bash not available");
            return;
        }
        let ws = TestWorkspace::new();
        // 400 × 65 bytes ≈ 26 KiB of stderr, well past the 8 KiB cap.
        ws.write_script(
            "gate.sh",
            "#!/bin/bash\necho 'first line of stderr' >&2\nfor _ in $(seq 1 400); do printf '%064d\\n' 0 >&2; done\necho 'last line of stderr' >&2\nexit 1\n",
        );

        let yaml = format!(
            r#"
name: t
start: gate
initial_state:
  {SCRIPT_FALLBACK_ERROR_KEY}: ''
nodes:
  gate:
    type: script
    script: gate.sh
    fallback: recover
    next: done
  recover:
    type: end
    output: "{{{{{SCRIPT_FALLBACK_ERROR_KEY}}}}}"
  done:
    type: end
    output: done
"#
        );
        let graph: Graph = serde_yaml::from_str(&yaml).unwrap();
        let mut ctx = make_ctx();
        let abort = create_abort_signal();
        let result = GraphExecutor::new(graph, &ws.dir)
            .execute(&mut ctx, abort)
            .await
            .unwrap_or_else(|e| panic!("executor failed: {e:#}"));

        assert!(result.starts_with("script 'gate' failed: "), "{result}");
        assert!(result.contains("first line of stderr"), "{result}");
        assert!(result.ends_with("last line of stderr"), "{result}");
        let marker_start = result.find("… [").unwrap_or_else(|| panic!("{result}"));
        let marker_end = result[marker_start..]
            .find(" bytes truncated] …")
            .map(|i| marker_start + i + " bytes truncated] …".len())
            .unwrap_or_else(|| panic!("{result}"));
        let marker_len = marker_end - marker_start;
        assert!(
            result.len() <= SCRIPT_FALLBACK_ERROR_MAX_BYTES + marker_len,
            "recorded error is {} bytes",
            result.len()
        );
    }

    /// The key is written only when the failing
    /// script node HAS a `fallback`. Without one the failure must still
    /// propagate as a hard error — recording must never turn a crash into a
    /// silent continue.
    #[tokio::test]
    async fn script_node_failure_without_fallback_still_fails_the_run() {
        if !cmd_available("bash") {
            eprintln!("skipping: bash not available");
            return;
        }
        let ws = TestWorkspace::new();
        ws.write_script("gate.sh", "#!/bin/bash\necho 'boom' >&2\nexit 126\n");

        let yaml = format!(
            r#"
name: t
start: gate
initial_state:
  {SCRIPT_FALLBACK_ERROR_KEY}: ''
nodes:
  gate:
    type: script
    script: gate.sh
    next: done
  done:
    type: end
    output: "done: {{{{{SCRIPT_FALLBACK_ERROR_KEY}}}}}"
"#
        );
        let graph: Graph = serde_yaml::from_str(&yaml).unwrap();
        let mut ctx = make_ctx();
        let abort = create_abort_signal();
        let err = GraphExecutor::new(graph, &ws.dir)
            .execute(&mut ctx, abort)
            .await
            .expect_err("a script failure without a fallback must fail the run");
        let chain = format!("{err:#}");
        assert!(chain.contains("boom"), "{chain}");
    }

    /// The 8 KiB cap must land on a char boundary.
    /// stderr made of 3-byte characters guarantees most candidate cut points
    /// fall inside a character; both cuts (end of head, start of tail) must
    /// land on whole characters and the recorded value must stay within one
    /// character of the cap on each side of the marker.
    #[tokio::test]
    async fn script_fallback_error_truncation_respects_multibyte_boundaries() {
        if !cmd_available("bash") {
            eprintln!("skipping: bash not available");
            return;
        }
        let ws = TestWorkspace::new();
        // 4000 × "€€€€\n" (13 bytes) ≈ 52 KB of 3-byte chars on stderr.
        ws.write_script(
            "gate.sh",
            "#!/bin/bash\necho 'head marker' >&2\nfor _ in $(seq 1 4000); do printf '€€€€\\n' >&2; done\nexit 1\n",
        );

        let yaml = format!(
            r#"
name: t
start: gate
initial_state:
  {SCRIPT_FALLBACK_ERROR_KEY}: ''
nodes:
  gate:
    type: script
    script: gate.sh
    fallback: recover
    next: done
  recover:
    type: end
    output: "{{{{{SCRIPT_FALLBACK_ERROR_KEY}}}}}"
  done:
    type: end
    output: done
"#
        );
        let graph: Graph = serde_yaml::from_str(&yaml).unwrap();
        let mut ctx = make_ctx();
        let abort = create_abort_signal();
        let result = GraphExecutor::new(graph, &ws.dir)
            .execute(&mut ctx, abort)
            .await
            .unwrap_or_else(|e| panic!("executor failed: {e:#}"));

        assert!(result.starts_with("script 'gate' failed: "), "{result}");
        assert!(result.contains("head marker"), "{result}");
        let marker_start = result.find("… [").unwrap_or_else(|| panic!("{result}"));
        let marker_end = result[marker_start..]
            .find(" bytes truncated] …")
            .map(|i| marker_start + i + " bytes truncated] …".len())
            .unwrap_or_else(|| panic!("{result}"));
        let head = &result[..marker_start];
        let tail = &result[marker_end..];
        let body_len = head.len() + tail.len();
        assert!(
            body_len <= SCRIPT_FALLBACK_ERROR_MAX_BYTES
                && body_len > SCRIPT_FALLBACK_ERROR_MAX_BYTES - 6,
            "cuts must be within one char of the cap, got {body_len} bytes"
        );
        assert!(
            head.chars().last().is_some_and(|c| c == '€' || c == '\n'),
            "head cut landed inside a character: {:?}",
            &head[head.len().saturating_sub(8)..]
        );
        assert!(
            tail.chars().next().is_some_and(|c| c == '€' || c == '\n'),
            "tail cut landed inside a character: {:?}",
            &tail[..tail.len().min(8)]
        );
    }

    /// "Capped at 8 KiB" is a closed bound: a message of
    /// exactly `SCRIPT_FALLBACK_ERROR_MAX_BYTES` is stored verbatim, one byte
    /// more keeps the head ¼ and tail ¾ verbatim around a marker naming the
    /// single dropped byte.
    #[test]
    fn truncate_script_error_is_a_closed_bound_at_the_cap() {
        let exact: String = (0..SCRIPT_FALLBACK_ERROR_MAX_BYTES)
            .map(|i| char::from(b'a' + (i % 26) as u8))
            .collect();
        assert_eq!(exact.len(), SCRIPT_FALLBACK_ERROR_MAX_BYTES);
        assert_eq!(truncate_script_error(exact.clone()), exact);

        let over = format!("{exact}!");
        let truncated = truncate_script_error(over.clone());
        let head_len = SCRIPT_FALLBACK_ERROR_MAX_BYTES / 4;
        let tail_len = SCRIPT_FALLBACK_ERROR_MAX_BYTES - head_len;
        assert!(
            truncated.starts_with(&over[..head_len]),
            "head ¼ ({head_len} bytes) not preserved"
        );
        assert!(
            truncated.ends_with(&over[over.len() - tail_len..]),
            "tail ¾ ({tail_len} bytes) not preserved"
        );
        let marker = &truncated[head_len..truncated.len() - tail_len];
        assert_eq!(marker, "… [1 bytes truncated] …", "{marker:?}");
        assert_eq!(
            truncated.len() - marker.len(),
            SCRIPT_FALLBACK_ERROR_MAX_BYTES,
            "body around the marker must be exactly the cap"
        );
    }

    fn shipped_script(rel: &str) -> String {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
        fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("cannot read shipped script {}: {e}", path.display()))
    }

    /// End to end: the SHIPPED coder
    /// `fix_loop_gate.sh` reached over a `verify_build` fallback edge must
    /// read the engine-recorded error, re-run `verify_build` once, and on the
    /// second crash end the run as `end_failure` with the "crashed again"
    /// prefix — instead of burning fix attempts on a green suite.
    #[tokio::test]
    async fn shipped_coder_gate_retries_verification_once_after_crash_then_ends_failure() {
        if !cmd_available("bash") || !cmd_available("jq") {
            eprintln!("skipping: bash/jq not available");
            return;
        }
        let ws = TestWorkspace::new();
        ws.write_script(
            "verify_build.sh",
            "#!/bin/bash\necho run >> \"$(dirname \"$0\")/runs\"\necho 'jq: Argument list too long' >&2\nexit 126\n",
        );
        ws.write_script(
            "fix_loop_gate.sh",
            &shipped_script("assets/agents/coder/scripts/fix_loop_gate.sh"),
        );
        ws.write_script(
            "gate_lib.sh",
            &shipped_script("assets/agents/coder/scripts/gate_lib.sh"),
        );

        let yaml = r#"
name: t
start: verify_build
initial_state:
  build_ok: true
  tests_ok: true
  fix_attempts: 0
  max_fix_attempts: 3
  gate_retries: 0
  gate_error: ''
  last_script_error: ''
  fix_instructions: ''
nodes:
  verify_build:
    type: script
    script: verify_build.sh
    fallback: fix_loop_gate
    next: self_review
  fix_loop_gate:
    type: script
    script: fix_loop_gate.sh
    next: implement
  implement:
    type: end
    output: "implement|{{fix_attempts}}|{{fix_instructions}}"
  self_review:
    type: end
    output: self_review
  end_failure:
    type: end
    output: "end_failure|{{gate_retries}}|{{gate_error}}|{{last_script_error}}|{{fix_attempts}}"
"#;
        let graph: Graph = serde_yaml::from_str(yaml).unwrap();
        let mut ctx = make_ctx();
        let abort = create_abort_signal();
        let result = GraphExecutor::new(graph, &ws.dir)
            .execute(&mut ctx, abort)
            .await
            .unwrap_or_else(|e| panic!("executor failed: {e:#}"));

        let runs = fs::read_to_string(ws.dir.join("runs")).unwrap_or_default();
        assert_eq!(
            runs.lines().count(),
            2,
            "verify_build must run exactly twice: {result}"
        );
        let mut parts = result.split('|');
        assert_eq!(parts.next(), Some("end_failure"), "{result}");
        assert_eq!(parts.next(), Some("1"), "gate_retries: {result}");
        let gate_error = parts.next().unwrap_or_default();
        assert!(
            gate_error.starts_with(
                "verification gate crashed again after one retry: script 'verify_build' failed: "
            ),
            "{result}"
        );
        assert!(gate_error.contains("Argument list too long"), "{result}");
        assert_eq!(
            parts.next(),
            Some(""),
            "last_script_error must be reset: {result}"
        );
        assert_eq!(
            parts.next(),
            Some("0"),
            "no fix attempt may be spent on a crash: {result}"
        );
    }

    /// End to end: the SHIPPED step-runner gate does
    /// the same dance with `verify_format_lint` as its retry target.
    #[tokio::test]
    async fn shipped_step_runner_gate_retries_format_lint_once_after_crash() {
        if !cmd_available("bash") || !cmd_available("jq") {
            eprintln!("skipping: bash/jq not available");
            return;
        }
        let ws = TestWorkspace::new();
        ws.write_script(
            "verify_format_lint.sh",
            "#!/bin/bash\necho run >> \"$(dirname \"$0\")/runs\"\necho 'lint gate exploded' >&2\nexit 126\n",
        );
        ws.write_script(
            "fix_loop_gate.sh",
            &shipped_script("assets/agents/step-runner/scripts/fix_loop_gate.sh"),
        );

        let yaml = r#"
name: t
start: verify_format_lint
initial_state:
  lint_ok: true
  build_ok: true
  tests_ok: true
  fix_attempts: 0
  max_fix_attempts: 2
  gate_retries: 0
  gate_error: ''
  last_script_error: ''
  fix_instructions: ''
nodes:
  verify_format_lint:
    type: script
    script: verify_format_lint.sh
    fallback: fix_loop_gate
    next: verify_build
  verify_build:
    type: end
    output: verify_build
  fix_loop_gate:
    type: script
    script: fix_loop_gate.sh
    next: implement
  implement:
    type: end
    output: "implement|{{fix_attempts}}|{{fix_instructions}}"
  end_failure:
    type: end
    output: "end_failure|{{gate_retries}}|{{gate_error}}|{{last_script_error}}|{{fix_attempts}}"
"#;
        let graph: Graph = serde_yaml::from_str(yaml).unwrap();
        let mut ctx = make_ctx();
        let abort = create_abort_signal();
        let result = GraphExecutor::new(graph, &ws.dir)
            .execute(&mut ctx, abort)
            .await
            .unwrap_or_else(|e| panic!("executor failed: {e:#}"));

        let runs = fs::read_to_string(ws.dir.join("runs")).unwrap_or_default();
        assert_eq!(
            runs.lines().count(),
            2,
            "verify_format_lint must run exactly twice: {result}"
        );
        let mut parts = result.split('|');
        assert_eq!(parts.next(), Some("end_failure"), "{result}");
        assert_eq!(parts.next(), Some("1"), "gate_retries: {result}");
        let gate_error = parts.next().unwrap_or_default();
        assert!(
            gate_error.starts_with(
                "verification gate crashed again after one retry: script 'verify_format_lint' failed: "
            ),
            "{result}"
        );
        assert!(gate_error.contains("lint gate exploded"), "{result}");
        assert_eq!(
            parts.next(),
            Some(""),
            "last_script_error must be reset: {result}"
        );
        assert_eq!(
            parts.next(),
            Some("0"),
            "no fix attempt may be spent on a crash: {result}"
        );
    }

    /// self_review fallback end to end: when the review node
    /// dies, the engine routes to the SHIPPED `self_review_fault.sh`, which
    /// lifts the implementer's `Design: ASK -- <question>` lines out of
    /// `design_trail` (label stripped, de-duplicated), marks `review_notes`,
    /// and routes by `_next` to `end_success`, whose `Design: {{design_notes}}`
    /// line then reads exactly `Design: ASK -- <question>` with one label. A
    /// prompt naming a missing key makes the llm node fail before any model
    /// call, so the fallback edge is taken deterministically.
    #[tokio::test]
    async fn usage_probe_shipped_coder_self_review_fault_relays_the_trail_ask_through_end_success()
    {
        if !cmd_available("bash") || !cmd_available("jq") {
            eprintln!("skipping: bash/jq not available");
            return;
        }
        let ws = TestWorkspace::new();
        ws.write_script(
            "self_review_fault.sh",
            &shipped_script("assets/agents/coder/scripts/self_review_fault.sh"),
        );
        let question = "fold the two parsers into one trait?";
        let trail = format!(
            "\nAdded the strategies.\nDesign: ASK -- {question}\nFixed the test.\n  Design: ASK -- {question}  \nDesign: Strategy, src/pay/strategy.rs"
        );
        let yaml = format!(
            r#"
name: t
start: self_review
initial_state:
  design_notes: ''
  design_trail: {trail}
  review_notes: ''
  last_node_output: 'Renamed per the review.'
nodes:
  self_review:
    type: llm
    prompt: "{{{{nope}}}}"
    state_updates:
      last_node_output: '{{{{output}}}}'
    fallback: self_review_fault
    next: route_review_result
  self_review_fault:
    type: script
    script: self_review_fault.sh
    fallback: end_failure
  route_review_result:
    type: end
    output: route_review_result
  end_success:
    type: end
    output: |
      CODER_COMPLETE
      Tests: passed
      Design: {{{{design_notes}}}}
      ---
      {{{{review_notes}}}}
      ---
      {{{{design_trail}}}}
      ---
      {{{{last_node_output}}}}
  end_failure:
    type: end
    output: CODER_FAILED
"#,
            trail = serde_json::to_string(&trail).unwrap(),
        );
        let graph: Graph = serde_yaml::from_str(&yaml).unwrap();
        let mut ctx = make_ctx();
        let abort = create_abort_signal();
        let result = GraphExecutor::new(graph, &ws.dir)
            .execute(&mut ctx, abort)
            .await
            .unwrap_or_else(|e| panic!("executor failed: {e:#}"));

        assert!(
            result.starts_with("CODER_COMPLETE\n"),
            "the dead review still ends on end_success: {result}"
        );
        let mut sections = result.split("\n---\n");
        let head = sections.next().unwrap();
        assert_eq!(
            head.lines()
                .filter(|l| *l == format!("Design: ASK -- {question}"))
                .count(),
            1,
            "the ASK renders once, label supplied by the template alone: {result}"
        );
        assert!(
            !result.contains("Design: Design:"),
            "no doubled label: {result}"
        );
        assert!(
            !head.contains("Design: Strategy"),
            "only ASK lines are lifted from the trail, a plain heading is not: {result}"
        );
        let review_notes = sections.next().unwrap();
        assert_eq!(
            review_notes, "self-review did not run; ",
            "the fault marks the review as not run: {result}"
        );
        assert_eq!(
            sections.next().unwrap(),
            trail,
            "the trail is read, never rewritten: {result}"
        );
        let last = sections.next().unwrap();
        assert!(
            last.starts_with("LLM node failed: "),
            "the engine's failure text stays in last_node_output for the orchestrator: {result}"
        );

        // No ASK anywhere in the trail: the disclosure renders as the bare
        // `Design: ` line the orchestrators drop.
        let plain = "\nAdded the strategies.\nDesign: Strategy, src/pay/strategy.rs";
        let yaml = yaml.replace(
            &serde_json::to_string(&trail).unwrap(),
            &serde_json::to_string(plain).unwrap(),
        );
        let graph: Graph = serde_yaml::from_str(&yaml).unwrap();
        let mut ctx = make_ctx();
        let abort = create_abort_signal();
        let result = GraphExecutor::new(graph, &ws.dir)
            .execute(&mut ctx, abort)
            .await
            .unwrap_or_else(|e| panic!("executor failed: {e:#}"));
        assert!(
            result.lines().any(|l| l == "Design: "),
            "an ASK-free trail renders the empty disclosure: {result}"
        );
        assert!(!result.contains("null"), "never the literal word: {result}");
    }

    /// The SHIPPED coder graph's planning fault, end to end: when
    /// `analyze_request` dies, its shipped fallback target hands an empty
    /// plan naming the fault to the approval gate instead of ending the run
    /// as CODER_FAILED. The kept nodes come from assets/agents/coder/graph.yaml
    /// itself, so reverting the fallback edge there fails this test.
    #[tokio::test]
    #[serial]
    async fn usage_probe_shipped_coder_analyze_request_fault_continues_to_the_approval_gate() {
        if !cmd_available("bash") || !cmd_available("jq") {
            eprintln!("skipping: bash/jq not available");
            return;
        }
        let _autoapprove = crate::testing::EnvVarGuard::unset("CODER_AUTOAPPROVE");
        let mut graph: serde_yaml::Value =
            serde_yaml::from_str(&shipped_script("assets/agents/coder/graph.yaml")).unwrap();
        let shipped_nodes = graph["nodes"].as_mapping().unwrap().clone();

        let mut analyze = shipped_nodes["analyze_request"].clone();
        let analyze_map = analyze.as_mapping_mut().unwrap();
        analyze_map.insert("prompt".into(), "{{nope}}".into());
        analyze_map.remove("tools");
        let fallback = analyze["fallback"].as_str().unwrap().to_string();

        let mut nodes = serde_yaml::Mapping::new();
        nodes.insert("analyze_request".into(), analyze);
        nodes.insert(
            fallback.as_str().into(),
            shipped_nodes[fallback.as_str()].clone(),
        );
        nodes.insert("end_failure".into(), shipped_nodes["end_failure"].clone());
        for name in ["gate_approval", "baseline_tests", "route_complexity"] {
            let output = format!(
                "{} {{{{plan_summary}}}} | {{{{risks}}}} | {{{{complexity_score}}}}",
                name.to_uppercase()
            );
            let mut end = serde_yaml::Mapping::new();
            end.insert("type".into(), "end".into());
            end.insert("output".into(), output.into());
            nodes.insert(name.into(), end.into());
        }
        graph["nodes"] = nodes.into();
        graph["start"] = "analyze_request".into();
        graph["initial_state"]["initial_prompt"] =
            "Make a retried refund idempotent on its reason key in the Python ledger".into();

        let ws = TestWorkspace::new();
        // A fallback straight to an end node has no script; the run then has
        // to fail the gate assertion below rather than panic during setup.
        if let Some(script) = graph["nodes"][fallback.as_str()]["script"].as_str() {
            if let Some(parent) = std::path::Path::new(script).parent() {
                fs::create_dir_all(ws.dir.join(parent)).unwrap();
            }
            ws.write_script(
                script,
                &shipped_script(&format!("assets/agents/coder/{script}")),
            );
        }

        let graph: Graph = serde_yaml::from_value(graph).unwrap();
        let mut ctx = make_ctx();
        let abort = create_abort_signal();
        let result = GraphExecutor::new(graph, &ws.dir)
            .execute(&mut ctx, abort)
            .await
            .unwrap_or_else(|e| panic!("executor failed: {e:#}"));

        let rest = result.strip_prefix("GATE_APPROVAL ").unwrap_or_else(|| {
            panic!("a dead analyze_request must reach the approval gate: {result}")
        });
        let parts: Vec<&str> = rest.split(" | ").collect();
        assert_eq!(parts.len(), 3, "{result}");
        let (plan_summary, risks, complexity) = (parts[0], parts[1], parts[2]);
        assert!(
            plan_summary.contains("Planning ended without a plan"),
            "{result}"
        );
        assert!(
            plan_summary.contains("LLM node failed"),
            "the plan quotes the engine's error: {result}"
        );
        assert_eq!(complexity.trim(), "7", "{result}");
        assert!(
            risks.contains("analyze_request ended without concluding: LLM node failed"),
            "the risks name the fault: {result}"
        );
    }

    /// Two branches running in the same super-step each carry their own
    /// node metadata, captured task-locally before the branch was spawned;
    /// the distinct routes prove one branch's metadata never leaks into a
    /// sibling's events.
    #[tokio::test]
    #[serial]
    async fn parallel_super_step_branches_fire_per_node_metadata() {
        if !cmd_available("bash") {
            eprintln!("skipping: bash not available");
            return;
        }
        let _sink = hooks::test_sink::install();
        let ws = TestWorkspace::new();
        for script in [
            "dispatcher.sh",
            "worker_a.sh",
            "worker_b.sh",
            "sink_a.sh",
            "sink_b.sh",
        ] {
            ws.write_script(script, "#!/bin/bash\necho '{}'\n");
        }
        let mut ctx = ctx_with_global_hooks(hooks_config(&[
            ("graph.node.started", "t037_par_started"),
            ("graph.node.completed", "t037_par_completed"),
        ]));

        let yaml = r#"
name: t
start: dispatcher
nodes:
  dispatcher:
    type: script
    script: dispatcher.sh
    state_updates: {}
    next: [worker_a, worker_b]
  worker_a:
    type: script
    script: worker_a.sh
    state_updates: {}
    next: sink_a
  worker_b:
    type: script
    script: worker_b.sh
    state_updates: {}
    next: sink_b
  sink_a:
    type: script
    script: sink_a.sh
    state_updates: {}
    next: join
  sink_b:
    type: script
    script: sink_b.sh
    state_updates: {}
    next: join
  join:
    type: end
    output: done
"#;
        let graph: Graph = serde_yaml::from_str(yaml).unwrap();
        let abort = create_abort_signal();
        let result = GraphExecutor::new(graph, &ws.dir)
            .execute(&mut ctx, abort)
            .await
            .unwrap_or_else(|e| panic!("executor failed: {e:#}"));
        assert_eq!(result, "done");

        let started = hook_captures_named("t037_par_started");
        for node_id in [
            "dispatcher",
            "worker_a",
            "worker_b",
            "sink_a",
            "sink_b",
            "join",
        ] {
            assert_eq!(
                started
                    .iter()
                    .filter(|capture| capture.envs["COYOTE_NODE_ID"] == node_id)
                    .count(),
                1,
                "exactly one graph.node.started for '{node_id}': {started:?}"
            );
        }

        let completed = hook_captures_named("t037_par_completed");
        let completed_route = |node_id: &str| -> String {
            let matches: Vec<_> = completed
                .iter()
                .filter(|capture| capture.envs["COYOTE_NODE_ID"] == node_id)
                .collect();
            assert_eq!(
                matches.len(),
                1,
                "exactly one graph.node.completed for '{node_id}': {completed:?}"
            );
            let expected_type = if node_id == "join" { "end" } else { "script" };
            assert_eq!(matches[0].envs["COYOTE_NODE_TYPE"], expected_type);
            let duration = &matches[0].envs["COYOTE_NODE_DURATION_MS"];
            let _: u128 = duration
                .parse()
                .unwrap_or_else(|_| panic!("non-numeric duration for '{node_id}': {duration}"));
            matches[0].envs["COYOTE_NODE_ROUTE"].clone()
        };
        assert_eq!(completed_route("dispatcher"), "worker_a, worker_b");
        assert_eq!(completed_route("worker_a"), "sink_a");
        assert_eq!(completed_route("worker_b"), "sink_b");
        assert_eq!(completed_route("sink_a"), "join");
        assert_eq!(completed_route("sink_b"), "join");
        assert_eq!(completed_route("join"), "END");
    }

    /// A graph agent's hooks come from graph.yaml's top level: they resolve
    /// through the agent scope end-to-end, while a global hook on the same
    /// event stays gated off because the agent whitelisted nothing.
    #[tokio::test]
    async fn graph_agent_hooks_resolve_from_graph_yaml_top_level() {
        let _sink = hooks::test_sink::install();
        let mut ctx =
            ctx_with_global_hooks(hooks_config(&[("graph.node.completed", "t037_gy_global")]));

        let yaml = r#"
name: hooked_graph
settings:
  validate_before_run: false
start: done
hooks:
  graph.node.started:
    - name: t037_gy_started
      command: "true"
  graph.node.completed:
    - name: t037_gy_completed
      command: "true"
nodes:
  done:
    type: end
    output: ok
"#;
        let graph: Graph = serde_yaml::from_str(yaml).unwrap();
        ctx.agent = Some(Agent::test_new(AgentConfig::from_graph(
            "hooked_graph",
            &graph,
        )));

        let abort = create_abort_signal();
        let result = GraphExecutor::new(graph, ".")
            .execute(&mut ctx, abort)
            .await
            .unwrap_or_else(|e| panic!("executor failed: {e:#}"));
        assert_eq!(result, "ok");

        let started = hook_captures_named("t037_gy_started");
        assert_eq!(started.len(), 1, "{started:?}");
        assert_eq!(started[0].envs["COYOTE_EVENT"], "graph.node.started");
        assert_eq!(started[0].envs["COYOTE_NODE_ID"], "done");
        assert_eq!(started[0].envs["COYOTE_NODE_TYPE"], "end");
        assert_eq!(started[0].envs["COYOTE_AGENT_NAME"], "hooked_graph");

        let completed = hook_captures_named("t037_gy_completed");
        assert_eq!(completed.len(), 1, "{completed:?}");
        assert_eq!(completed[0].envs["COYOTE_NODE_ID"], "done");
        assert_eq!(completed[0].envs["COYOTE_NODE_ROUTE"], "END");
        assert_eq!(completed[0].envs["COYOTE_AGENT_NAME"], "hooked_graph");

        assert!(
            hook_captures_named("t037_gy_global").is_empty(),
            "an agent context must not run global hooks it did not whitelist"
        );
    }

    /// A node that genuinely fails — no fallback to absorb the error — fires
    /// `graph.node.failed` with the full payload observers rely on: the node's
    /// id and type, a numeric duration, and the error text, even though the
    /// failure then propagates out of the executor.
    #[tokio::test]
    async fn genuine_node_failure_fires_graph_node_failed_with_payload() {
        let _sink = hooks::test_sink::install();
        let mut ctx = ctx_with_global_hooks(hooks_config(&[(
            "graph.node.failed",
            "t037_gf_node_failed",
        )]));
        // Forces the agent node to fail before it ever loads the (absent)
        // agent from disk, keeping the test hermetic.
        ctx.current_depth = crate::config::default_max_agent_depth();

        let yaml = r#"
name: t
settings:
  validate_before_run: false
start: worker
nodes:
  worker:
    type: agent
    agent: missing_agent
    prompt: p
    next: done
  done:
    type: end
    output: done
"#;
        let graph: Graph = serde_yaml::from_str(yaml).unwrap();
        let abort = create_abort_signal();
        let result = GraphExecutor::new(graph, ".")
            .execute(&mut ctx, abort)
            .await;
        let error = result.expect_err("a node failure without a fallback must propagate");

        let failed = hook_captures_named("t037_gf_node_failed");
        assert_eq!(failed.len(), 1, "{failed:?}");
        let envs = &failed[0].envs;
        assert_eq!(envs["COYOTE_EVENT"], "graph.node.failed");
        assert_eq!(envs["COYOTE_NODE_ID"], "worker");
        assert_eq!(envs["COYOTE_NODE_TYPE"], "agent");
        let duration = &envs["COYOTE_NODE_DURATION_MS"];
        let _: u128 = duration
            .parse()
            .unwrap_or_else(|_| panic!("non-numeric duration: {duration}"));
        assert!(!envs["COYOTE_NODE_ERROR"].is_empty(), "{envs:?}");
        assert!(
            format!("{error:#}").contains("Max agent depth exceeded"),
            "unexpected executor error: {error:#}"
        );
    }

    /// A malformed hook definition reaching the executor seam through
    /// graph.yaml's top level — an entry whose command is blank — degrades
    /// safely: the node still runs, the malformed hook is skipped with a
    /// debug log, and a well-formed sibling on the same event still fires.
    #[tokio::test]
    async fn malformed_graph_yaml_hook_is_skipped_without_breaking_the_node() {
        crate::testing::install_log_collector();
        let _sink = hooks::test_sink::install();
        let mut ctx = make_ctx();

        let yaml = r#"
name: hooked_graph
settings:
  validate_before_run: false
start: done
hooks:
  graph.node.completed:
    - name: t037_mal_empty
      command: "   "
    - name: t037_mal_valid
      command: "true"
nodes:
  done:
    type: end
    output: ok
"#;
        let graph: Graph = serde_yaml::from_str(yaml).unwrap();
        ctx.agent = Some(Agent::test_new(AgentConfig::from_graph(
            "hooked_graph",
            &graph,
        )));

        let abort = create_abort_signal();
        let result = GraphExecutor::new(graph, ".")
            .execute(&mut ctx, abort)
            .await
            .unwrap_or_else(|e| panic!("executor failed: {e:#}"));
        assert_eq!(result, "ok");

        assert!(
            hook_captures_named("t037_mal_empty").is_empty(),
            "a blank-command hook must be skipped, not dispatched"
        );
        let valid = hook_captures_named("t037_mal_valid");
        assert_eq!(valid.len(), 1, "{valid:?}");
        assert_eq!(valid[0].envs["COYOTE_NODE_ID"], "done");

        let debugs = crate::testing::debug_snapshot();
        assert!(
            debugs
                .iter()
                .any(|message| message.contains("t037_mal_empty")
                    && message.contains("empty command")),
            "expected a debug log for the skipped hook: {debugs:?}"
        );
    }

    #[test]
    #[serial]
    fn completed_publishes_bus_twin_without_resolved_hooks() {
        let mut ctx = ctx_with_global_hooks(Default::default());
        ctx.self_agent_id = Some("graph-agent-x7x".to_string());
        ctx.current_depth = 1;
        let node_id = "node-bus-probe-x7x";
        let _sink = hooks::test_sink::install();
        let bus = crate::events::RecordingSink::install();

        NodeHookEmitter::resolve(&ctx, node_id, "llm")
            .completed(Duration::from_millis(5), Some("next"));

        let published = bus.drain_hooks_with_env("COYOTE_NODE_ID", node_id);
        assert_eq!(published.len(), 1, "{published:?}");
        let crate::events::Event::Hook {
            event,
            envs,
            payload,
            origin,
        } = &published[0]
        else {
            panic!("expected Event::Hook, got {:?}", published[0]);
        };
        assert_eq!(*event, HookEvent::GraphNodeCompleted);
        assert_eq!(
            *origin,
            Origin {
                agent_id: Some("graph-agent-x7x".to_string()),
                depth: 1,
                node: Some(node_id.to_string()),
            }
        );
        assert_eq!(*payload, None);
        assert!(envs.contains(&("COYOTE_NODE_TYPE".to_string(), "llm".to_string())));
        assert!(envs.contains(&("COYOTE_NODE_ROUTE".to_string(), "next".to_string())));
        assert!(envs.contains(&("COYOTE_NODE_DURATION_MS".to_string(), "5".to_string())));
        assert!(
            hooks::test_sink::drain().iter().all(|capture| {
                capture.envs.get("COYOTE_NODE_ID").map(String::as_str) != Some(node_id)
            }),
            "no hook is resolved, so nothing may reach test_sink"
        );
    }

    #[test]
    #[serial]
    fn failed_publishes_with_the_graph_agents_origin() {
        let mut ctx = ctx_with_global_hooks(Default::default());
        ctx.self_agent_id = Some("graph-agent-f3f".to_string());
        ctx.current_depth = 2;
        let node_id = "node-failed-probe-f3f";
        let bus = crate::events::RecordingSink::install();

        NodeHookEmitter::resolve(&ctx, node_id, "script").failed(Duration::from_millis(7), "boom");

        let published = bus.drain_hooks_with_env("COYOTE_NODE_ID", node_id);
        let [
            crate::events::Event::Hook {
                event,
                envs,
                origin,
                ..
            },
        ] = published.as_slice()
        else {
            panic!("expected one Event::Hook, got {published:?}");
        };
        assert_eq!(*event, HookEvent::GraphNodeFailed);
        assert!(envs.contains(&("COYOTE_NODE_ERROR".to_string(), "boom".to_string())));
        assert_eq!(
            *origin,
            Origin {
                agent_id: Some("graph-agent-f3f".to_string()),
                depth: 2,
                node: Some(node_id.to_string()),
            }
        );
    }

    /// Two nodes of one super-step share the graph agent's id; every
    /// hook fired inside a node, and the node's own start, names that
    /// node. The agent nodes name an agent that does not exist, so each
    /// fires `agent.failed` from inside its node and falls back.
    #[tokio::test]
    #[serial]
    async fn hooks_inside_super_step_nodes_name_their_node() {
        if !cmd_available("bash") {
            eprintln!("skipping: bash not available");
            return;
        }
        let ws = TestWorkspace::new();
        ws.write_script("dispatcher.sh", "#!/bin/bash\necho '{}'\n");
        let yaml = r#"
name: super_step_origin_test
settings:
  validate_before_run: false
start: dispatcher
nodes:
  dispatcher:
    type: script
    script: dispatcher.sh
    state_updates: {}
    next: [left_o9n, right_o9n]
  left_o9n:
    type: agent
    agent: missing-agent-o9n
    prompt: "go"
    fallback: done
    next: done
  right_o9n:
    type: agent
    agent: missing-agent-o9n
    prompt: "go"
    fallback: done
    next: done
  done:
    type: end
    output: "ok"
"#;
        let graph: Graph = serde_yaml::from_str(yaml).unwrap();
        let mut ctx = make_ctx();
        ctx.self_agent_id = Some("graph-agent-o9n".to_string());
        ctx.current_depth = 1;
        let bus = crate::events::RecordingSink::install();
        GraphExecutor::new(graph, &ws.dir)
            .execute(&mut ctx, create_abort_signal())
            .await
            .unwrap_or_else(|e| panic!("executor failed: {e:#}"));

        let origin = |node: &str| Origin {
            agent_id: Some("graph-agent-o9n".to_string()),
            depth: 1,
            node: Some(node.to_string()),
        };
        let events = bus.drain();
        let hooks_of = |wanted: HookEvent| -> Vec<(String, Origin)> {
            let mut found: Vec<(String, Origin)> = events
                .iter()
                .filter_map(|event| match event {
                    crate::events::Event::Hook {
                        event,
                        envs,
                        origin,
                        ..
                    } if *event == wanted
                        && origin.agent_id.as_deref() == Some("graph-agent-o9n") =>
                    {
                        let node_env = envs
                            .iter()
                            .find(|(key, _)| key == "COYOTE_NODE_ID" || key == "COYOTE_AGENT_ID")
                            .map(|(_, value)| value.clone())
                            .unwrap_or_default();
                        Some((node_env, origin.clone()))
                    }
                    _ => None,
                })
                .collect();
            found.retain(|(id, _)| id.ends_with("_o9n"));
            found.sort_by(|a, b| a.0.cmp(&b.0));
            found
        };
        let expected = vec![
            ("left_o9n".to_string(), origin("left_o9n")),
            ("right_o9n".to_string(), origin("right_o9n")),
        ];
        assert_eq!(hooks_of(HookEvent::GraphNodeStarted), expected);
        assert_eq!(hooks_of(HookEvent::AgentFailed), expected);
    }

    #[tokio::test]
    #[serial]
    async fn node_start_notice_names_its_node_in_the_origin() {
        if !cmd_available("bash") {
            eprintln!("skipping: bash not available");
            return;
        }
        let ws = TestWorkspace::new();
        ws.write_script("step.sh", "#!/bin/bash\necho '{}'\n");
        let yaml = r#"
name: node_start_origin_test
settings:
  validate_before_run: false
start: step_s4n
nodes:
  step_s4n:
    type: script
    script: step.sh
    state_updates: {}
    next: done
  done:
    type: end
    output: "ok"
"#;
        let graph: Graph = serde_yaml::from_str(yaml).unwrap();
        let mut ctx = make_ctx();
        ctx.self_agent_id = Some("graph-agent-s4n".to_string());
        let bus = crate::events::RecordingSink::install();
        GraphExecutor::new(graph, &ws.dir)
            .execute(&mut ctx, create_abort_signal())
            .await
            .unwrap_or_else(|e| panic!("executor failed: {e:#}"));

        let starts: Vec<Origin> = bus
            .drain()
            .into_iter()
            .filter_map(|event| match event {
                crate::events::Event::Notice {
                    kind: crate::events::NoticeKind::GraphNode,
                    text,
                    origin,
                } if text.contains("(script) start")
                    && origin.agent_id.as_deref() == Some("graph-agent-s4n") =>
                {
                    Some(origin)
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            starts,
            vec![Origin {
                agent_id: Some("graph-agent-s4n".to_string()),
                depth: 0,
                node: Some("step_s4n".to_string()),
            }]
        );
    }

    /// Declared variables are seeded into state at run start, so the agent
    /// node's strict prompt interpolation of `{{foo}}` succeeds instead of
    /// bailing with "not found in state". `ctx.agent` is None here, so each
    /// variable resolves to its declared default — except `kept`, whose
    /// explicit `initial_state` entry wins over seeding.
    #[tokio::test]
    #[serial]
    async fn declared_variables_are_seeded_into_state() {
        if !cmd_available("python3") {
            eprintln!("skipping: python3 not available");
            return;
        }
        let _guard = TestConfigDirGuard::new("graph-executor-tests");
        materialize_probe_agent(0.0);
        let ws = TestWorkspace::new();

        let yaml = format!(
            r#"
name: variable_seeding_test
settings:
  validate_before_run: false
start: worker
variables:
  - name: foo
    description: seeded from its default
    default: bar
  - name: kept
    description: shadowed by initial_state
    default: from-default
initial_state:
  kept: explicit
nodes:
  worker:
    type: agent
    agent: {PROBE_AGENT}
    prompt: "value is {{{{foo}}}}"
    state_updates:
      note: "{{{{foo}}}}-{{{{kept}}}}"
    next: done
  done:
    type: end
    output: "{{{{note}}}}"
"#
        );
        let graph: Graph = serde_yaml::from_str(&yaml).unwrap();
        let mut ctx = make_ctx();
        let abort = create_abort_signal();
        let result = GraphExecutor::new(graph, &ws.dir)
            .execute(&mut ctx, abort)
            .await
            .unwrap_or_else(|e| panic!("executor failed: {e:#}"));

        assert_eq!(result, "bar-explicit");
    }

    #[tokio::test]
    async fn map_over_list_collects_outputs_in_input_order() {
        if !cmd_available("python3") {
            eprintln!("skipping: python3 not available");
            return;
        }
        let ws = TestWorkspace::new();
        ws.write_script(
            "doubler.py",
            r#"#!/usr/bin/env python3
import os, json
state = json.loads(os.environ.get("GRAPH_STATE", "{}"))
val = state["item"]
print(json.dumps({"output": val * 2}))
"#,
        );

        let yaml = r#"
name: map_input_order_test
start: fan_out
initial_state:
  items: [1, 2, 3, 4, 5]
nodes:
  fan_out:
    type: map
    over: "{{items}}"
    as: item
    branch: doubler
    collect_into: doubled
    next: done
  doubler:
    type: script
    script: doubler.py
    state_updates: {}
    timeout: 60
  done:
    type: end
    output: "{{doubled}}"
"#;
        let graph: Graph = serde_yaml::from_str(yaml).unwrap();
        let mut ctx = make_ctx();
        let abort = create_abort_signal();
        let result = GraphExecutor::new(graph, &ws.dir)
            .execute(&mut ctx, abort)
            .await
            .unwrap_or_else(|e| panic!("executor failed: {e:#}"));

        let parsed: Value = serde_json::from_str(&result)
            .unwrap_or_else(|_| panic!("expected JSON array, got: {result}"));
        let arr = parsed.as_array().expect("doubled should be an array");
        let nums: Vec<i64> = arr
            .iter()
            .map(|v| v.as_i64().expect("each item should be int"))
            .collect();

        assert_eq!(
            nums,
            vec![2, 4, 6, 8, 10],
            "map outputs should be in input order, not finish order"
        );
    }

    /// A script `_next` back-edge into a node with a static fan-out must
    /// re-fire every fan-out target on the next pass, and a map that
    /// re-runs over zero items must overwrite its `collect_into` with `[]`
    /// rather than leave the previous pass's results in place.
    #[tokio::test]
    async fn script_next_back_edge_refires_static_fan_out_and_empty_map_rerun_clears_collect_into()
    {
        if !cmd_available("python3") {
            eprintln!("skipping: python3 not available");
            return;
        }
        let ws = TestWorkspace::new();
        ws.write_script(
            "build.py",
            r#"#!/usr/bin/env python3
import os, json
state = json.loads(os.environ.get("GRAPH_STATE", "{}"))
if state["pass"] == 0:
    print(json.dumps({"a_items": [1], "b_items": [1]}))
else:
    print(json.dumps({"a_items": [], "b_items": [2]}))
"#,
        );
        ws.write_script(
            "worker.py",
            r#"#!/usr/bin/env python3
import os, json
state = json.loads(os.environ.get("GRAPH_STATE", "{}"))
print(json.dumps({"output": f"report-{state['item']}"}))
"#,
        );
        ws.write_script(
            "gate.py",
            r#"#!/usr/bin/env python3
import os, json
state = json.loads(os.environ.get("GRAPH_STATE", "{}"))
if state["pass"] == 0:
    print(json.dumps({"pass": 1, "_next": "build"}))
else:
    print(json.dumps({}))
"#,
        );

        let yaml = r#"
name: fan_out_rerun_test
start: build
initial_state:
  pass: 0
  a_items: []
  b_items: []
  a_results: []
  b_results: []
nodes:
  build:
    type: script
    script: build.py
    next: [map_a, map_b]
  map_a:
    type: map
    over: "{{a_items}}"
    as: item
    branch: worker
    collect_into: a_results
    next: gate
  map_b:
    type: map
    over: "{{b_items}}"
    as: item
    branch: worker
    collect_into: b_results
    next: gate
  worker:
    type: script
    script: worker.py
    state_updates: {}
    timeout: 60
  gate:
    type: script
    script: gate.py
    next: done
  done:
    type: end
    output: "{{a_results}}|{{b_results}}"
"#;
        let graph: Graph = serde_yaml::from_str(yaml).unwrap();
        let mut ctx = make_ctx();
        let abort = create_abort_signal();
        let result = GraphExecutor::new(graph, &ws.dir)
            .execute(&mut ctx, abort)
            .await
            .unwrap_or_else(|e| panic!("executor failed: {e:#}"));

        let (a, b) = result
            .split_once('|')
            .unwrap_or_else(|| panic!("expected `a|b`, got: {result}"));
        let a: Value =
            serde_json::from_str(a).unwrap_or_else(|_| panic!("a_results not JSON: {result}"));
        let b: Value =
            serde_json::from_str(b).unwrap_or_else(|_| panic!("b_results not JSON: {result}"));
        assert_eq!(
            b,
            serde_json::json!(["report-2"]),
            "the back-edge into build must re-fire both fan-out targets: {result}"
        );
        assert_eq!(
            a,
            serde_json::json!([]),
            "map_a must re-fire on the back-edge pass and clear its collect_into over zero items: {result}"
        );
    }

    #[tokio::test]
    async fn parallel_branch_error_aborts_super_step() {
        if !cmd_available("bash") {
            eprintln!("skipping: bash not available");
            return;
        }
        let ws = TestWorkspace::new();
        ws.write_script("dispatcher.sh", "#!/bin/bash\necho '{}'\n");
        ws.write_script(
            "worker_ok.sh",
            "#!/bin/bash\necho '{\"results\": \"ok\"}'\n",
        );
        ws.write_script(
            "worker_fail.sh",
            "#!/bin/bash\necho 'simulated failure' >&2\nexit 1\n",
        );

        let yaml = r#"
name: branch_error_test
start: dispatcher
reducers:
  results: append
nodes:
  dispatcher:
    type: script
    script: dispatcher.sh
    state_updates: {}
    next: [worker_ok, worker_fail]
  worker_ok:
    type: script
    script: worker_ok.sh
    state_updates: {}
    next: join
  worker_fail:
    type: script
    script: worker_fail.sh
    state_updates: {}
    next: join
  join:
    type: end
    output: "{{results}}"
"#;
        let graph: Graph = serde_yaml::from_str(yaml).unwrap();
        let mut ctx = make_ctx();
        let abort = create_abort_signal();
        let result = GraphExecutor::new(graph, &ws.dir)
            .execute(&mut ctx, abort)
            .await;

        assert!(result.is_err(), "expected branch error to propagate");
        let err = format!("{:#}", result.unwrap_err());
        assert!(
            err.contains("worker_fail"),
            "error should mention failing node: {err}"
        );
    }

    /// Two flagged agent nodes share one super-step under a single permit, so
    /// the first branch retires its identity while its sibling has not even
    /// started. The observer runs inside the branch task, before that task
    /// returns, so the snapshot it takes is what a still-running sibling
    /// would see if it messaged the finished node.
    #[tokio::test]
    async fn frontier_branch_is_finished_before_super_step_join() {
        if !cmd_available("bash") {
            eprintln!("skipping: bash not available");
            return;
        }
        let ws = TestWorkspace::new();
        ws.write_script("dispatcher.sh", "#!/bin/bash\necho '{}'\n");

        let yaml = r#"
name: frontier_finish_test
start: dispatcher
settings:
  max_concurrency: 1
  validate_before_run: false
nodes:
  dispatcher:
    type: script
    script: dispatcher.sh
    state_updates: {}
    next: [worker_a, worker_b]
  worker_a:
    type: agent
    agent: no-such-agent
    prompt: "p"
    teammates: true
    next: join
  worker_b:
    type: agent
    agent: no-such-agent
    prompt: "p"
    teammates: true
    next: join
  join:
    type: end
    output: "done"
"#;
        let graph: Graph = serde_yaml::from_str(yaml).unwrap();
        let mut ctx = make_ctx();
        let abort = create_abort_signal();

        // Each observation: (retired peer id, every roster (label, is_finished)).
        type RosterSnapshot = Vec<(String, bool)>;
        let observations: Arc<Mutex<Vec<(String, RosterSnapshot)>>> = Arc::default();
        let sink = Arc::clone(&observations);
        let observer: FrontierObserver = Arc::new(move |registry, id| {
            let snapshot = registry
                .roster()
                .into_iter()
                .map(|(peer_id, label)| (label, registry.is_finished(&peer_id)))
                .collect();
            sink.lock().push((id.to_string(), snapshot));
        });

        let result = GraphExecutor::new(graph, &ws.dir)
            .with_frontier_observer(observer)
            .execute(&mut ctx, abort)
            .await;

        assert!(result.is_err(), "both agent branches fail at Agent::init");
        let observations = observations.lock();
        assert_eq!(
            observations.len(),
            2,
            "one observation per flagged branch: {observations:?}"
        );

        let (_, first) = &observations[0];
        let finished_first: Vec<&str> = first
            .iter()
            .filter(|(_, finished)| *finished)
            .map(|(label, _)| label.as_str())
            .collect();
        assert_eq!(
            finished_first.len(),
            1,
            "the first branch to complete is retired while its sibling is still \
             unfinished, so this read happened before the super-step join: {first:?}"
        );
        assert!(
            first.iter().all(|(label, _)| label.starts_with("worker_")),
            "{first:?}"
        );

        let (_, second) = &observations[1];
        assert!(
            second.iter().all(|(_, finished)| *finished),
            "both identities are retired once the last branch completes: {second:?}"
        );
        assert_ne!(
            observations[0].0, observations[1].0,
            "each branch retires its own identity exactly once"
        );
    }

    #[tokio::test]
    async fn multi_end_in_super_step_is_rejected() {
        if !cmd_available("bash") {
            eprintln!("skipping: bash not available");
            return;
        }
        let ws = TestWorkspace::new();
        ws.write_script("dispatcher.sh", "#!/bin/bash\necho '{}'\n");

        let yaml = r#"
name: multi_end_test
start: dispatcher
nodes:
  dispatcher:
    type: script
    script: dispatcher.sh
    state_updates: {}
    next: [end_a, end_b]
  end_a:
    type: end
    output: "from a"
  end_b:
    type: end
    output: "from b"
"#;
        let graph: Graph = serde_yaml::from_str(yaml).unwrap();
        let mut ctx = make_ctx();
        let abort = create_abort_signal();
        let result = GraphExecutor::new(graph, &ws.dir)
            .execute(&mut ctx, abort)
            .await;

        assert!(result.is_err(), "expected multi-End to be rejected");
        let err = format!("{:#}", result.unwrap_err());
        assert!(
            err.contains("multiple End targets"),
            "error should explain multi-End cause: {err}"
        );
        assert!(
            err.contains("end_a") && err.contains("end_b"),
            "error should list both End nodes: {err}"
        );
    }

    #[tokio::test]
    async fn graph_timeout_interrupts_in_flight_super_step() {
        if !cmd_available("bash") {
            eprintln!("skipping: bash not available");
            return;
        }
        let ws = TestWorkspace::new();
        ws.write_script("sleeper.sh", "#!/bin/bash\nsleep 10\necho '{}'\n");

        let yaml = r#"
name: inflight_timeout_test
start: sleeper
settings:
  timeout: 1
nodes:
  sleeper:
    type: script
    script: sleeper.sh
    state_updates: {}
    next: done
  done:
    type: end
    output: "done"
"#;
        let graph: Graph = serde_yaml::from_str(yaml).unwrap();
        let mut ctx = make_ctx();
        let abort = create_abort_signal();
        let result = GraphExecutor::new(graph, &ws.dir)
            .execute(&mut ctx, abort)
            .await;

        assert!(result.is_err(), "expected in-flight timeout to error");
        let err = format!("{:#}", result.unwrap_err());
        assert!(
            err.contains("timed out after 1s during super-step"),
            "error should report during-super-step timeout: {err}"
        );
        assert!(err.contains("sleeper"), "error should name frontier: {err}");
    }

    #[tokio::test]
    async fn settings_max_concurrency_above_semaphore_limit_errors_instead_of_panicking() {
        let ws = TestWorkspace::new();
        let yaml = r#"
name: oversized_cap_test
start: done
settings:
  validate_before_run: false
nodes:
  done:
    type: end
    output: "done"
"#;
        let mut graph: Graph = serde_yaml::from_str(yaml).unwrap();
        graph.settings.max_concurrency = Semaphore::MAX_PERMITS + 1;
        let mut ctx = make_ctx();
        let err = GraphExecutor::new(graph, &ws.dir)
            .execute(&mut ctx, create_abort_signal())
            .await
            .expect_err("an oversized cap is an error, not a panic");
        let msg = format!("{err:#}");
        assert!(msg.contains("exceeds the runtime limit of"), "{msg}");
    }

    #[tokio::test]
    async fn graph_timeout_zero_is_unbounded() {
        if !cmd_available("bash") {
            eprintln!("skipping: bash not available");
            return;
        }
        let ws = TestWorkspace::new();
        ws.write_script("sleeper.sh", "#!/bin/bash\nsleep 1.5\necho '{}'\n");

        let yaml = r#"
name: zero_timeout_test
start: sleeper
settings:
  timeout: 0
nodes:
  sleeper:
    type: script
    script: sleeper.sh
    state_updates: {}
    next: done
  done:
    type: end
    output: "done"
"#;
        let graph: Graph = serde_yaml::from_str(yaml).unwrap();
        let mut ctx = make_ctx();
        let abort = create_abort_signal();
        let result = GraphExecutor::new(graph, &ws.dir)
            .execute(&mut ctx, abort)
            .await;

        result.unwrap_or_else(|e| panic!("timeout: 0 should not bound the run: {e:#}"));
    }

    /// Bash script that bumps `n` in state and re-enters `looper` while
    /// `n < stop`; once `n == stop` it omits `_next` so the static
    /// `next: done` edge is taken.
    fn looper_script(stop: usize) -> String {
        format!(
            "#!/bin/bash\n\
             t=${{GRAPH_STATE#*'\"n\":'}}\n\
             n=${{t%%[!0-9]*}}\n\
             n=$((n + 1))\n\
             if (( n < {stop} )); then\n\
               printf '{{\"n\": %d, \"_next\": \"looper\"}}' \"$n\"\n\
             else\n\
               printf '{{\"n\": %d}}' \"$n\"\n\
             fi\n"
        )
    }

    fn loop_cap_graph(max_loop_iterations: usize) -> Graph {
        let yaml = format!(
            r#"
name: loop_cap_test
start: looper
initial_state:
  n: 0
settings:
  max_loop_iterations: {max_loop_iterations}
nodes:
  looper:
    type: script
    script: looper.sh
    next: done
  done:
    type: end
    output: "{{{{n}}}}"
"#
        );
        serde_yaml::from_str(&yaml).unwrap()
    }

    #[tokio::test]
    async fn max_loop_iterations_zero_is_unbounded() {
        if !cmd_available("bash") {
            eprintln!("skipping: bash not available");
            return;
        }
        // Loop past the default cap so a fallback-to-default implementation
        // would be caught, not just a lifted small cap.
        let stop = crate::graph::DEFAULT_MAX_LOOP_ITERATIONS + 1;
        let ws = TestWorkspace::new();
        ws.write_script("looper.sh", &looper_script(stop));

        let graph = loop_cap_graph(0);
        let mut ctx = make_ctx();
        let abort = create_abort_signal();
        let result = GraphExecutor::new(graph, &ws.dir)
            .execute(&mut ctx, abort)
            .await
            .unwrap_or_else(|e| panic!("max_loop_iterations: 0 should not cap visits: {e:#}"));

        assert_eq!(result, stop.to_string());
    }

    #[tokio::test]
    #[serial]
    async fn headless_repeat_counts_do_not_carry_over_between_graph_runs() {
        let _mode = crate::function::user_interaction::HeadlessModeGuard::set(true, false);
        let yaml = r#"
name: headless_repeat
start: gate
settings:
  validate_before_run: false
initial_state:
  trail: ""
nodes:
  gate:
    type: approval
    question: "Retry?"
    options: [retry, stop]
    routes:
      retry: gate
      stop: done
    on_other: done
    state_updates:
      trail: "{{trail}}{{choice}},"
  done:
    type: end
    output: "{{trail}}"
"#;
        let ws = TestWorkspace::new();

        for run in 0..2 {
            let graph: Graph = serde_yaml::from_str(yaml).unwrap();
            let result = GraphExecutor::new(graph, &ws.dir)
                .execute(&mut make_ctx(), create_abort_signal())
                .await
                .unwrap_or_else(|e| panic!("run {run} failed: {e:#}"));

            assert_eq!(result, "retry,retry,stop,", "run {run}");
        }
    }

    #[tokio::test]
    #[serial]
    async fn headless_backstop_fails_a_graph_whose_node_keeps_asking_new_questions() {
        let _mode = crate::function::user_interaction::HeadlessModeGuard::set(true, false);
        let yaml = r#"
name: headless_backstop
start: gate
settings:
  validate_before_run: false
initial_state:
  trail: ""
nodes:
  gate:
    type: approval
    question: "Retry {{trail}}?"
    options: [retry, stop]
    routes:
      retry: gate
      stop: done
    on_other: done
    state_updates:
      trail: "{{trail}}x"
  done:
    type: end
    output: "{{trail}}"
"#;
        let graph: Graph = serde_yaml::from_str(yaml).unwrap();

        let err = GraphExecutor::new(graph, &TestWorkspace::new().dir)
            .execute(&mut make_ctx(), create_abort_signal())
            .await
            .unwrap_err();

        assert!(
            format!("{err:#}").contains("headless: node gate auto-answered 25 times"),
            "{err:#}"
        );
    }

    #[tokio::test]
    #[serial]
    async fn worker_run_denial_stops_the_frontier_before_the_next_node_runs() {
        let _worker = crate::function::user_interaction::WorkerRunGuard::set(true);
        crate::function::user_interaction::record_worker_denied_question("graph asks q4z");
        let ws = TestWorkspace::new();
        let ran = ws.dir.join("ran");
        ws.write_script(
            "first.sh",
            &format!("#!/bin/bash\ntouch '{}'\necho '{{}}'\n", ran.display()),
        );
        let yaml = r#"
name: worker_run_denial
start: first
nodes:
  first:
    type: script
    script: first.sh
    next: done
  done:
    type: end
    output: "finished"
"#;
        let graph: Graph = serde_yaml::from_str(yaml).unwrap();

        let err = GraphExecutor::new(graph, &ws.dir)
            .execute(&mut make_ctx(), create_abort_signal())
            .await
            .unwrap_err();

        assert!(
            format!("{err:#}").contains("The worker run stopped"),
            "{err:#}"
        );
        assert!(!ran.exists());
    }

    #[tokio::test]
    #[serial]
    async fn a_recorded_denial_outside_a_worker_run_does_not_stop_the_graph() {
        let _worker = crate::function::user_interaction::WorkerRunGuard::set(false);
        crate::function::user_interaction::record_worker_denied_question("graph asks h2p");
        let ws = TestWorkspace::new();
        let ran = ws.dir.join("ran");
        ws.write_script(
            "first.sh",
            &format!("#!/bin/bash\ntouch '{}'\necho '{{}}'\n", ran.display()),
        );
        let yaml = r#"
name: denial_outside_worker_run
start: first
nodes:
  first:
    type: script
    script: first.sh
    next: done
  done:
    type: end
    output: "finished"
"#;
        let graph: Graph = serde_yaml::from_str(yaml).unwrap();

        let out = GraphExecutor::new(graph, &ws.dir)
            .execute(&mut make_ctx(), create_abort_signal())
            .await
            .unwrap();

        assert_eq!(out, "finished");
        assert!(ran.exists());
    }

    #[tokio::test]
    async fn execute_with_trace_records_one_step_per_node_and_the_final_state() {
        if !cmd_available("bash") {
            eprintln!("skipping: bash not available");
            return;
        }
        let ws = TestWorkspace::new();
        ws.write_script("a.sh", "#!/bin/bash\necho '{\"wrote\": \"yes\"}'\n");
        ws.write_script("b.sh", "#!/bin/bash\necho '{}'\n");

        let yaml = r#"
name: trace_linear_test
start: a
nodes:
  a:
    type: script
    script: a.sh
    next: b
  b:
    type: script
    script: b.sh
    next: c
  c:
    type: end
    output: "done"
"#;
        let graph: Graph = serde_yaml::from_str(yaml).unwrap();
        let mut ctx = make_ctx();
        let abort = create_abort_signal();
        let result = GraphExecutor::new(graph, &ws.dir)
            .execute_with_trace(&mut ctx, abort)
            .await
            .unwrap_or_else(|e| panic!("executor failed: {e:#}"));

        assert_eq!(result.output, "done");
        assert_eq!(result.final_state["wrote"], serde_json::json!("yes"));
        assert_eq!(result.trace.len(), 3);
        let summary: Vec<(&str, &str, usize, &TraceOutcome, bool)> = result
            .trace
            .iter()
            .map(|s| {
                (
                    s.node_id.as_str(),
                    s.node_type.as_str(),
                    s.visit,
                    &s.outcome,
                    s.fell_back,
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                (
                    "a",
                    "script",
                    1,
                    &TraceOutcome::Routed {
                        to: "b".to_string()
                    },
                    false
                ),
                (
                    "b",
                    "script",
                    1,
                    &TraceOutcome::Routed {
                        to: "c".to_string()
                    },
                    false
                ),
                ("c", "end", 1, &TraceOutcome::End, false),
            ]
        );
    }

    #[tokio::test]
    async fn execute_with_trace_numbers_repeat_visits_of_a_node() {
        if !cmd_available("bash") {
            eprintln!("skipping: bash not available");
            return;
        }
        let ws = TestWorkspace::new();
        ws.write_script("looper.sh", &looper_script(2));

        let graph = loop_cap_graph(0);
        let mut ctx = make_ctx();
        let abort = create_abort_signal();
        let result = GraphExecutor::new(graph, &ws.dir)
            .execute_with_trace(&mut ctx, abort)
            .await
            .unwrap_or_else(|e| panic!("executor failed: {e:#}"));

        assert_eq!(result.output, "2");
        let visits: Vec<(&str, usize, &TraceOutcome, bool)> = result
            .trace
            .iter()
            .map(|s| (s.node_id.as_str(), s.visit, &s.outcome, s.fell_back))
            .collect();
        let to = |id: &str| TraceOutcome::Routed { to: id.to_string() };
        assert_eq!(
            visits,
            vec![
                ("looper", 1, &to("looper"), false),
                ("looper", 2, &to("done"), false),
                ("done", 1, &TraceOutcome::End, false),
            ]
        );
    }

    /// A crash absorbed by `fallback:` still routes, so the trace records the
    /// fallback target (not the declared `next`) and marks the step as
    /// `fell_back`; the fallback node's own step is a plain end.
    #[tokio::test]
    async fn execute_with_trace_routes_a_fallback_absorbed_crash_to_its_target() {
        if !cmd_available("bash") {
            eprintln!("skipping: bash not available");
            return;
        }
        let ws = TestWorkspace::new();
        ws.write_script("crash.sh", "#!/bin/bash\nexit 3\n");

        let yaml = r#"
name: trace_fallback_test
start: crash
nodes:
  crash:
    type: script
    script: crash.sh
    fallback: recover
    next: done
  recover:
    type: end
    output: recovered
  done:
    type: end
    output: done
"#;
        let graph: Graph = serde_yaml::from_str(yaml).unwrap();
        let mut ctx = make_ctx();
        let abort = create_abort_signal();
        let result = GraphExecutor::new(graph, &ws.dir)
            .execute_with_trace(&mut ctx, abort)
            .await
            .unwrap_or_else(|e| panic!("executor failed: {e:#}"));

        assert_eq!(result.output, "recovered");
        let visits: Vec<(&str, usize, &TraceOutcome, bool)> = result
            .trace
            .iter()
            .map(|s| (s.node_id.as_str(), s.visit, &s.outcome, s.fell_back))
            .collect();
        let to = |id: &str| TraceOutcome::Routed { to: id.to_string() };
        assert_eq!(
            visits,
            vec![
                ("crash", 1, &to("recover"), true),
                ("recover", 1, &TraceOutcome::End, false)
            ]
        );
    }

    /// End to end: the fallback hop a run records survives the store
    /// (capture -> YAML -> load) and renders with the console's
    /// `-> <target> (fallback)` tail exactly once, while the same graph on a
    /// clean route renders no fallback mark anywhere.
    #[tokio::test]
    async fn usage_probe_a_fallback_hop_renders_with_the_console_tail_after_a_store_round_trip() {
        if !cmd_available("bash") {
            eprintln!("skipping: bash not available");
            return;
        }
        let ws = TestWorkspace::new();
        ws.write_script("crash.sh", "#!/bin/bash\nexit 3\n");
        ws.write_script("ok.sh", "#!/bin/bash\necho '{}'\n");

        let graph_yaml = |script: &str| {
            format!(
                "name: trace_fallback_render_test\nstart: first\nnodes:\n  first:\n    type: script\n    script: {script}\n    fallback: recover\n    next: done\n  recover:\n    type: end\n    output: recovered\n  done:\n    type: end\n    output: done\n"
            )
        };

        let run_and_render = |script: &str| {
            let graph: Graph = serde_yaml::from_str(&graph_yaml(script)).unwrap();
            let ws_dir = ws.dir.clone();
            async move {
                let mut ctx = make_ctx();
                let abort = create_abort_signal();
                let result = GraphExecutor::new(graph, &ws_dir)
                    .execute_with_trace(&mut ctx, abort)
                    .await
                    .unwrap_or_else(|e| panic!("executor failed: {e:#}"));
                let captured = crate::graph::LastRun::capture(&result, "go", &[], &[]);
                let stored = serde_yaml::to_string(&captured).unwrap();
                let loaded: crate::graph::LastRun = serde_yaml::from_str(&stored).unwrap();
                assert_eq!(loaded, captured, "the run record round-trips:\n{stored}");
                (stored, loaded.render())
            }
        };

        let (stored, rendered) = run_and_render("crash.sh").await;
        assert!(
            stored.contains("fell_back: true"),
            "the stored trace carries the fallback bit:\n{stored}"
        );
        assert!(
            rendered.contains("\n1. first (script) -> recover (fallback) ["),
            "the absorbed hop renders with the console tail:\n{rendered}"
        );
        assert!(
            rendered.contains("\n1. recover (end) -> END ["),
            "the fallback node's own step is a plain end:\n{rendered}"
        );
        assert_eq!(rendered.matches("(fallback)").count(), 1, "{rendered}");

        let (stored, rendered) = run_and_render("ok.sh").await;
        assert!(
            !stored.contains("fell_back: true"),
            "a clean route stores no fallback bit:\n{stored}"
        );
        assert!(
            rendered.contains("\n1. first (script) -> done ["),
            "the clean route renders a plain tail:\n{rendered}"
        );
        assert!(!rendered.contains("(fallback)"), "{rendered}");
    }

    /// The fallback trace rule is node-type-blind: an llm node that fails
    /// (no client under the bare test ctx) and an agent node that fails (max
    /// depth already reached) each record `Routed` to their fallback target
    /// with their own node type and `fell_back` set, never the declared
    /// `next`; the same llm failure with no `fallback:` returns the error and
    /// no trace at all.
    #[tokio::test]
    async fn usage_probe_execute_with_trace_routes_llm_and_agent_fallbacks_by_type() {
        let ws = TestWorkspace::new();
        let trace_of =
            |result: &GraphRunResult| -> Vec<(String, String, usize, TraceOutcome, bool)> {
                result
                    .trace
                    .iter()
                    .map(|s| {
                        (
                            s.node_id.clone(),
                            s.node_type.clone(),
                            s.visit,
                            s.outcome.clone(),
                            s.fell_back,
                        )
                    })
                    .collect()
            };
        let to = |id: &str| TraceOutcome::Routed { to: id.to_string() };

        let llm_yaml = r#"
name: trace_llm_fallback
settings:
  validate_before_run: false
start: check
nodes:
  check:
    type: llm
    prompt: hi
    fallback: recover
    next: done
  recover:
    type: end
    output: recovered
  done:
    type: end
    output: done
"#;
        let graph: Graph = serde_yaml::from_str(llm_yaml).unwrap();
        let mut ctx = make_ctx();
        let result = GraphExecutor::new(graph, &ws.dir)
            .execute_with_trace(&mut ctx, create_abort_signal())
            .await
            .unwrap_or_else(|e| panic!("llm fallback run failed: {e:#}"));
        assert_eq!(result.output, "recovered");
        assert_eq!(
            trace_of(&result),
            vec![
                ("check".into(), "llm".into(), 1, to("recover"), true),
                ("recover".into(), "end".into(), 1, TraceOutcome::End, false),
            ]
        );

        let agent_yaml = r#"
name: trace_agent_fallback
settings:
  validate_before_run: false
start: worker
nodes:
  worker:
    type: agent
    agent: missing_agent
    prompt: p
    fallback: recover
    next: done
  recover:
    type: end
    output: recovered
  done:
    type: end
    output: done
"#;
        let graph: Graph = serde_yaml::from_str(agent_yaml).unwrap();
        let mut ctx = make_ctx();
        // Fails the agent node before it loads the (absent) agent from disk.
        ctx.current_depth = crate::config::default_max_agent_depth();
        let result = GraphExecutor::new(graph, &ws.dir)
            .execute_with_trace(&mut ctx, create_abort_signal())
            .await
            .unwrap_or_else(|e| panic!("agent fallback run failed: {e:#}"));
        assert_eq!(result.output, "recovered");
        assert_eq!(
            trace_of(&result),
            vec![
                ("worker".into(), "agent".into(), 1, to("recover"), true),
                ("recover".into(), "end".into(), 1, TraceOutcome::End, false),
            ]
        );

        let unabsorbed = llm_yaml.replace("    fallback: recover\n", "");
        let graph: Graph = serde_yaml::from_str(&unabsorbed).unwrap();
        let mut ctx = make_ctx();
        let err = GraphExecutor::new(graph, &ws.dir)
            .execute_with_trace(&mut ctx, create_abort_signal())
            .await
            .expect_err("an unabsorbed llm failure must fail the run, not be traced");
        assert!(format!("{err:#}").contains("at node 'check'"), "{err:#}");
    }

    #[tokio::test]
    async fn max_loop_iterations_nonzero_still_bounds() {
        if !cmd_available("bash") {
            eprintln!("skipping: bash not available");
            return;
        }
        let ws = TestWorkspace::new();
        // Always re-enter `looper`: only the cap can end this run.
        ws.write_script("looper.sh", "#!/bin/bash\necho '{\"_next\": \"looper\"}'\n");

        let graph = loop_cap_graph(2);
        let mut ctx = make_ctx();
        let abort = create_abort_signal();
        let result = GraphExecutor::new(graph, &ws.dir)
            .execute(&mut ctx, abort)
            .await;

        assert!(result.is_err(), "expected the visit cap to abort the run");
        let err = format!("{:#}", result.unwrap_err());
        assert!(
            err.contains(
                "Node 'looper' visited 3 times (max_loop_iterations=2). Possible infinite loop."
            ),
            "error should report the visit cap: {err}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn background_job_survives_graph_node_execution() {
        if !cmd_available("bash") {
            eprintln!("skipping: bash not available");
            return;
        }
        let ws = TestWorkspace::new();
        ws.write_script("noop.sh", "#!/bin/bash\necho '{}'\n");

        let yaml = r#"
name: background_job_survival_test
start: noop
nodes:
  noop:
    type: script
    script: noop.sh
    state_updates: {}
    next: done
  done:
    type: end
    output: "done"
"#;
        let graph: Graph = serde_yaml::from_str(yaml).unwrap();

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let join_handle = rt.spawn(async {
            Ok(JobResult {
                output: Value::Null,
                exit_code: Some(0),
                output_bytes_captured: 0,
            })
        });
        mem::forget(rt);
        let handle = JobHandle {
            id: "job_bg".to_string(),
            tool: "execute_command".to_string(),
            started_at: Instant::now(),
            join_handle,
            abort_signal: create_abort_signal(),
            state: Arc::new(parking_lot::Mutex::new(JobState {
                status: JobStatus::Completed,
                pgid: None,
            })),
            output_buf: Arc::new(parking_lot::Mutex::new(RingBuf::default())),
            no_change_checks: 0,
            last_check_state: None,
        };
        let mut sup = Supervisor::new(0, 3).with_max_concurrent_jobs(4);
        sup.register(handle).unwrap();

        let mut ctx = make_ctx();
        ctx.supervisor = Some(Arc::new(parking_lot::RwLock::new(sup)));
        ctx.notification_queue.push(notification::job_notification(
            "job_bg",
            "execute_command",
            true,
        ));

        let abort = create_abort_signal();
        let result = GraphExecutor::new(graph, &ws.dir)
            .execute(&mut ctx, abort)
            .await
            .unwrap_or_else(|e| panic!("executor failed: {e:#}"));
        assert_eq!(result, "done");

        assert!(
            ctx.supervisor.as_ref().unwrap().read().has_job("job_bg"),
            "graph execution must not touch registered job handles"
        );
        let events = ctx.notification_queue.drain();
        assert_eq!(events.len(), 1, "queued notification must survive the run");
        assert_eq!(events[0].id(), Some("job_bg"));
        assert_eq!(events[0].event(), "job_completed");
    }

    use crate::testing::TestConfigDirGuard;

    const PROBE_AGENT: &str = "timeout-probe";

    /// Materializes a graph agent under the guarded config dir that
    /// `Agent::init` can load offline; its single script node sleeps for
    /// `hold_secs` and then writes `output`, so an agent node can be held
    /// in flight without any LLM.
    fn materialize_probe_agent(hold_secs: f64) {
        let graph_path = paths::agent_graph_file(PROBE_AGENT);
        let agent_dir = graph_path.parent().unwrap();
        fs::create_dir_all(agent_dir).unwrap();
        fs::write(
            agent_dir.join("hold.py"),
            format!(
                "#!/usr/bin/env python3\nimport json, time\ntime.sleep({hold_secs})\n\
                 print(json.dumps({{\"output\": \"held\"}}))\n"
            ),
        )
        .unwrap();
        fs::write(
            &graph_path,
            format!(
                r#"
name: {PROBE_AGENT}
start: hold
nodes:
  hold:
    type: script
    script: hold.py
    timeout: 30
    next: done
  done:
    type: end
    output: "{{{{output}}}}"
"#
            ),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn task_cancel_guard_aborts_owned_tasks() {
        let tasks: Vec<tokio::task::JoinHandle<()>> = (0..3)
            .map(|_| tokio::spawn(std::future::pending::<()>()))
            .collect();

        drop(TaskCancelGuard::new(&tasks));

        for task in tasks {
            let err = task
                .await
                .expect_err("an owned task is aborted when the guard drops");
            assert!(err.is_cancelled(), "{err}");
        }
    }

    #[tokio::test]
    async fn peer_retire_guard_fires_on_task_abort() {
        let (registry, assignments) = provision_frontier_peers(vec![
            ("a".to_string(), "worker".to_string()),
            ("b".to_string(), "worker".to_string()),
        ]);
        let registry = registry.expect("two flagged nodes should get a registry");
        let id_a = assignments["a"].0.clone();
        let id_b = assignments["b"].0.clone();
        let guard = PeerRetireGuard {
            registry: Arc::clone(&registry),
            id: id_a.clone(),
            observer: None,
        };
        let task = tokio::spawn(async move {
            let _guard = guard;
            std::future::pending::<()>().await;
        });

        task.abort();
        let err = task.await.expect_err("the task was aborted");

        assert!(err.is_cancelled(), "{err}");
        assert!(
            registry.is_finished(&id_a),
            "the aborted task's identity is retired by the guard"
        );
        assert!(!registry.is_finished(&id_b), "the sibling is untouched");
    }

    /// A task aborted before its first poll never runs its body, so a guard
    /// built inside the future would never exist. Built outside and moved in,
    /// it drops with the unpolled future and still retires the identity.
    #[tokio::test]
    async fn peer_retire_guard_fires_when_task_is_aborted_before_first_poll() {
        let (registry, assignments) = provision_frontier_peers(vec![
            ("a".to_string(), "worker".to_string()),
            ("b".to_string(), "worker".to_string()),
        ]);
        let registry = registry.expect("two flagged nodes should get a registry");
        let id_a = assignments["a"].0.clone();
        let id_b = assignments["b"].0.clone();

        let outside = PeerRetireGuard {
            registry: Arc::clone(&registry),
            id: id_a.clone(),
            observer: None,
        };
        let inside_registry = Arc::clone(&registry);
        let inside_id = id_b.clone();
        let task = tokio::spawn(async move {
            let _outside = outside;
            let _inside = PeerRetireGuard {
                registry: inside_registry,
                id: inside_id,
                observer: None,
            };
            std::future::pending::<()>().await;
        });
        // No await between spawn and abort: on the current-thread test
        // runtime the task has not been polled yet.
        task.abort();
        let err = task.await.expect_err("the task was aborted");

        assert!(err.is_cancelled(), "{err}");
        assert!(registry.is_finished(&id_a), "the moved-in guard retires");
        assert!(
            !registry.is_finished(&id_b),
            "a guard built inside never existed"
        );
    }

    /// A session already aborted when the run starts trips the synchronous
    /// pre-check: no bridge task, no super-step, the start script never runs.
    #[tokio::test]
    async fn graph_run_aborts_when_session_is_preset() {
        if !cmd_available("bash") {
            eprintln!("skipping: bash not available");
            return;
        }
        let ws = TestWorkspace::new();
        let sentinel = ws.dir.join("ran");
        ws.write_script(
            "mark.sh",
            &format!("#!/bin/bash\ntouch '{}'\necho '{{}}'\n", sentinel.display()),
        );

        let yaml = r#"
name: preset_session_abort_test
start: mark
nodes:
  mark:
    type: script
    script: mark.sh
    state_updates: {}
    next: done
  done:
    type: end
    output: "done"
"#;
        let graph: Graph = serde_yaml::from_str(yaml).unwrap();
        let mut ctx = make_ctx();
        let session = create_abort_signal();
        session.set_ctrlc();
        ctx.session_abort = Some(session);
        let graph_abort = create_abort_signal();

        let result = GraphExecutor::new(graph, &ws.dir)
            .execute(&mut ctx, graph_abort.clone())
            .await;

        let err = format!(
            "{:#}",
            result.expect_err("a pre-set session aborts the run")
        );
        assert!(err.contains("aborted before super-step"), "{err}");
        assert!(
            graph_abort.aborted(),
            "the session flag is mapped onto the graph's own abort"
        );
        assert!(!sentinel.exists(), "the start script must never run");
    }

    /// The graph abort and the session abort are different signals and only
    /// the session one is set, mid-run: the bridge is what must fire, and the
    /// cancelled branch task must kill its script before the `&&` runs.
    #[tokio::test]
    async fn session_abort_mid_run_aborts_graph() {
        if !cmd_available("bash") {
            eprintln!("skipping: bash not available");
            return;
        }
        let ws = TestWorkspace::new();
        let sentinel = ws.dir.join("finished");
        ws.write_script(
            "hold.sh",
            &format!(
                "#!/bin/bash\nsleep 1.5 && touch '{}'\necho '{{}}'\n",
                sentinel.display()
            ),
        );

        let yaml = r#"
name: mid_run_session_abort_test
start: hold
nodes:
  hold:
    type: script
    script: hold.sh
    state_updates: {}
    next: done
  done:
    type: end
    output: "done"
"#;
        let graph: Graph = serde_yaml::from_str(yaml).unwrap();
        let mut ctx = make_ctx();
        let session = create_abort_signal();
        ctx.session_abort = Some(Arc::clone(&session));
        let graph_abort = create_abort_signal();
        assert!(!Arc::ptr_eq(&session, &graph_abort));

        let trigger = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            session.set_ctrlc();
        });
        let result = GraphExecutor::new(graph, &ws.dir)
            .execute(&mut ctx, graph_abort.clone())
            .await;
        trigger.await.unwrap();

        let err = format!("{:#}", result.expect_err("a session abort ends the run"));
        assert!(err.contains("aborted"), "{err}");
        assert!(graph_abort.aborted(), "the bridge set the graph's abort");

        tokio::time::sleep(Duration::from_millis(2500)).await;
        assert!(
            !sentinel.exists(),
            "the cancelled branch's script was killed before its `&&` ran"
        );
    }

    /// Two flagged agent nodes under one permit: the graph abort lands while
    /// the first is holding its probe agent open and the second is still
    /// waiting on the semaphore. Both tasks are cancelled by the abort, and
    /// each guard retires its identity as the task unwinds.
    #[tokio::test]
    #[serial]
    async fn aborted_frontier_agents_are_retired() {
        if !cmd_available("bash") || !cmd_available("python3") {
            eprintln!("skipping: bash or python3 not available");
            return;
        }
        let _guard = TestConfigDirGuard::new("graph-executor-tests");
        materialize_probe_agent(5.0);
        let ws = TestWorkspace::new();
        // The abort must land after the worker tasks exist (their retirement
        // guards are created at spawn), i.e. after the dispatcher super-step
        // has run. A fixed delay races bash start-up on slow runners, so the
        // dispatcher leaves a marker and the trigger waits for it.
        let dispatched = ws.dir.join("dispatched");
        ws.write_script(
            "dispatcher.sh",
            &format!(
                "#!/bin/bash\necho '{{}}'\ntouch '{}'\n",
                dispatched.display()
            ),
        );

        let yaml = format!(
            r#"
name: aborted_frontier_test
start: dispatcher
settings:
  max_concurrency: 1
  validate_before_run: false
nodes:
  dispatcher:
    type: script
    script: dispatcher.sh
    state_updates: {{}}
    next: [worker_a, worker_b]
  worker_a:
    type: agent
    agent: {PROBE_AGENT}
    prompt: "p"
    teammates: true
    next: join
  worker_b:
    type: agent
    agent: {PROBE_AGENT}
    prompt: "p"
    teammates: true
    next: join
  join:
    type: end
    output: "done"
"#
        );
        let graph: Graph = serde_yaml::from_str(&yaml).unwrap();
        let mut ctx = make_ctx();
        let abort = create_abort_signal();

        // Each observation: (retired peer id, every roster (peer id, label, is_finished)).
        type RosterSnapshot = Vec<(String, String, bool)>;
        let observations: Arc<Mutex<Vec<(String, RosterSnapshot)>>> = Arc::default();
        let sink = Arc::clone(&observations);
        let observer: FrontierObserver = Arc::new(move |registry, id| {
            let snapshot = registry
                .roster()
                .into_iter()
                .map(|(peer_id, label)| {
                    let finished = registry.is_finished(&peer_id);
                    (peer_id, label, finished)
                })
                .collect();
            sink.lock().push((id.to_string(), snapshot));
        });

        let trigger = {
            let abort = abort.clone();
            let dispatched = dispatched.clone();
            tokio::spawn(async move {
                while !dispatched.exists() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
                abort.set_ctrlc();
                Instant::now()
            })
        };
        let result = GraphExecutor::new(graph, &ws.dir)
            .with_frontier_observer(observer)
            .execute(&mut ctx, abort)
            .await;
        let run_ended = Instant::now();
        let abort_at = trigger.await.unwrap();

        let err = format!("{:#}", result.expect_err("the abort ends the run"));
        assert!(err.contains("aborted"), "{err}");
        // Measured from when the abort lands, not from execute() start:
        // dispatcher bash spawn latency on a loaded runner (notably Windows
        // CI) can eat several seconds before the marker even exists, and
        // that time is not this test's to budget. Joining the in-flight
        // hold instead of unwinding would still show >= ~4.5s here.
        let unwind = run_ended.saturating_duration_since(abort_at);
        assert!(
            unwind < Duration::from_secs(3),
            "the run must not wait for the 5s probe hold after the abort lands: {unwind:?}"
        );

        // Aborted tasks unwind on the runtime's next pass, not inside execute().
        tokio::time::sleep(Duration::from_millis(300)).await;
        let observations = observations.lock();
        assert_eq!(
            observations.len(),
            2,
            "each cancelled branch retires its identity exactly once: {observations:?}"
        );
        for (retired, snapshot) in observations.iter() {
            assert!(
                snapshot
                    .iter()
                    .any(|(peer_id, _, finished)| peer_id == retired && *finished),
                "the retired id reads as finished in its own observation: {observations:?}"
            );
            assert!(
                snapshot
                    .iter()
                    .all(|(_, label, _)| label.starts_with("worker_")),
                "{snapshot:?}"
            );
        }
        assert_ne!(observations[0].0, observations[1].0);
        let (_, last) = &observations[1];
        assert!(
            last.iter().all(|(_, _, finished)| *finished),
            "both identities are retired once the last task unwinds: {last:?}"
        );
    }

    /// The librarian tail as shipped: the three nodes are lifted verbatim
    /// from assets/agents/librarian/graph.yaml and the real
    /// scripts/final_format.sh is copied into the fixture, so the executor
    /// runs the exact script + end templates a consumer gets. `findings`
    /// is seeded as the synthesize node would have left it.
    async fn run_shipped_librarian_tail(findings: &str) -> String {
        const SHIPPED_GRAPH: &str = include_str!("../../assets/agents/librarian/graph.yaml");
        const SHIPPED_SCRIPT: &str =
            include_str!("../../assets/agents/librarian/scripts/final_format.sh");

        let ws = TestWorkspace::new();
        fs::create_dir_all(ws.dir.join("scripts")).unwrap();
        ws.write_script("scripts/final_format.sh", SHIPPED_SCRIPT);

        let shipped: Graph = serde_yaml::from_str(SHIPPED_GRAPH).unwrap();
        let yaml = format!(
            r#"
name: librarian_tail_probe
start: final_format
initial_state:
  initial_prompt: "probe topic"
  search_output: "doc-search-text"
  oss_output: "oss-search-text"
  findings: {findings}
nodes:
  placeholder:
    type: end
    output: ""
"#,
            findings = serde_json::to_string(findings).unwrap()
        );
        let mut graph: Graph = serde_yaml::from_str(&yaml).unwrap();
        graph.nodes.clear();
        for id in ["final_format", "end_success", "end_failure"] {
            let node = shipped
                .nodes
                .get(id)
                .unwrap_or_else(|| panic!("shipped librarian graph must have a {id} node"))
                .clone();
            graph.nodes.insert(id.to_string(), node);
        }

        let mut ctx = make_ctx();
        let abort = create_abort_signal();
        GraphExecutor::new(graph, &ws.dir)
            .execute(&mut ctx, abort)
            .await
            .unwrap_or_else(|e| panic!("executor failed: {e:#}"))
    }

    /// Acceptance: a run whose synthesize left `findings` empty must end at
    /// `end_failure` (LIBRARIAN_FAILED with both search outputs), never
    /// `LIBRARIAN_COMPLETE` with an empty body. Whitespace-only counts as
    /// empty, including a newline/tab mix.
    #[tokio::test]
    async fn usage_probe_shipped_librarian_tail_routes_empty_findings_to_end_failure() {
        if !cmd_available("bash") || !cmd_available("jq") {
            eprintln!("skipping: bash/jq not available");
            return;
        }
        for findings in ["", "   ", "\n\t \n"] {
            let out = run_shipped_librarian_tail(findings).await;
            assert!(
                out.trim_start().starts_with("LIBRARIAN_FAILED"),
                "findings {findings:?} must end at end_failure, got: {out:?}"
            );
            assert!(
                !out.contains("LIBRARIAN_COMPLETE"),
                "findings {findings:?} must never surface the success sentinel: {out:?}"
            );
            assert!(
                out.contains("Topic: probe topic")
                    && out.contains("Doc search output:\ndoc-search-text")
                    && out.contains("OSS search output:\noss-search-text")
                    && out.contains("Findings (partial):"),
                "end_failure must render both search outputs for the caller: {out:?}"
            );
        }
    }

    /// The happy path is unchanged by the fix: preamble is trimmed to the
    /// first `## Findings` heading and the report ships under
    /// `LIBRARIAN_COMPLETE`. Findings without that heading ship verbatim.
    #[tokio::test]
    async fn usage_probe_shipped_librarian_tail_routes_non_empty_findings_to_end_success() {
        if !cmd_available("bash") || !cmd_available("jq") {
            eprintln!("skipping: bash/jq not available");
            return;
        }
        let out =
            run_shipped_librarian_tail("Sure, here is what I found.\n\n## Findings\n- fact [1]")
                .await;
        assert!(
            out.trim_start().starts_with("LIBRARIAN_COMPLETE"),
            "{out:?}"
        );
        assert!(
            out.contains("## Findings\n- fact [1]") && !out.contains("Sure, here is"),
            "preamble before the heading must be trimmed: {out:?}"
        );
        assert!(!out.contains("LIBRARIAN_FAILED"), "{out:?}");

        let out = run_shipped_librarian_tail("no heading, still a real answer").await;
        assert!(
            out.trim_start().starts_with("LIBRARIAN_COMPLETE")
                && out.contains("no heading, still a real answer"),
            "{out:?}"
        );
    }

    /// Above MAX_STATE_SIZE_BYTES the engine hands the script its state via
    /// GRAPH_STATE_FILE rather than GRAPH_STATE; the shipped script reads
    /// that form first, so a long report must still route to success with
    /// the preamble trimmed, and a long all-whitespace blob to failure.
    #[tokio::test]
    async fn usage_probe_shipped_librarian_tail_routes_correctly_when_state_spills_to_a_file() {
        if !cmd_available("bash") || !cmd_available("jq") {
            eprintln!("skipping: bash/jq not available");
            return;
        }
        use crate::graph::MAX_STATE_SIZE_BYTES;
        let body = "- cited fact [1]\n".repeat(MAX_STATE_SIZE_BYTES / 16 + 1);
        assert!(body.len() > MAX_STATE_SIZE_BYTES);
        let out = run_shipped_librarian_tail(&format!("preamble\n## Findings\n{body}")).await;
        assert!(
            out.trim_start().starts_with("LIBRARIAN_COMPLETE")
                && out.contains(&body)
                && !out.contains("preamble\n"),
            "{}",
            &out[..out.len().min(300)]
        );

        let blank = " \n".repeat(MAX_STATE_SIZE_BYTES / 2 + 1);
        let out = run_shipped_librarian_tail(&blank).await;
        assert!(
            out.trim_start().starts_with("LIBRARIAN_FAILED"),
            "{}",
            &out[..out.len().min(300)]
        );
    }

    /// When synthesize exhausts its retries the engine writes
    /// `LLM node failed: <reason>` into `{{output}}` -> `findings` and the
    /// node's `fallback: end_failure` skips final_format entirely; the
    /// shipped end_failure template shows that reason under
    /// `Findings (partial):` with no extra key.
    #[tokio::test]
    async fn usage_probe_shipped_librarian_end_failure_renders_the_synthesize_failure_reason() {
        const SHIPPED_GRAPH: &str = include_str!("../../assets/agents/librarian/graph.yaml");
        let shipped: Graph = serde_yaml::from_str(SHIPPED_GRAPH).unwrap();
        let synthesize = &shipped.nodes["synthesize"];
        let NodeType::Llm(llm) = &synthesize.node_type else {
            panic!("synthesize must be an llm node");
        };
        assert_eq!(llm.fallback.as_deref(), Some("end_failure"));
        assert_eq!(llm.max_attempts, 2);

        let reason = "LLM node failed: empty completion: model returned no text and no tool calls";
        let yaml = format!(
            r#"
name: librarian_fallback_probe
start: end_failure
initial_state:
  initial_prompt: "probe topic"
  search_output: "doc-search-text"
  oss_output: "oss-search-text"
  findings: {findings}
nodes:
  placeholder:
    type: end
    output: ""
"#,
            findings = serde_json::to_string(reason).unwrap()
        );
        let mut graph: Graph = serde_yaml::from_str(&yaml).unwrap();
        graph.nodes.clear();
        graph.nodes.insert(
            "end_failure".to_string(),
            shipped.nodes["end_failure"].clone(),
        );
        let mut ctx = make_ctx();
        let out = GraphExecutor::new(graph, std::env::temp_dir())
            .execute(&mut ctx, create_abort_signal())
            .await
            .unwrap_or_else(|e| panic!("executor failed: {e:#}"));
        assert!(out.trim_start().starts_with("LIBRARIAN_FAILED"), "{out:?}");
        assert!(
            out.contains(&format!("Findings (partial):\n{reason}")),
            "{out:?}"
        );
    }
}
