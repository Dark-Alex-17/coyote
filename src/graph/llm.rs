use super::map::open_warm_gate;
use super::state::StateManager;
use super::state_updates;
use super::structured;
use super::structured::ExtractorTransport;
use super::types::LlmNode;
use super::{
    is_context_overflow_error, is_transient_error, sleep_unless_aborted, transient_retry_delay,
    wall_clock,
};
use crate::client::native_format::with_native_format_fallback;
use crate::client::structured_output::{SchemaDialect, StructuredOutputSpec, sanitize_schema_name};
use crate::client::{Client, Model, ModelType, call_chat_completions_streaming_quiet};
use crate::config::prompts::DEFAULT_SKILL_INSTRUCTIONS;
use crate::config::{
    Input, RequestContext, Role, RoleLike, SkillBodyMode, SkillPolicy,
    should_inject_skill_instructions,
};
use crate::events::Origin;
use crate::function::ToolResult;
use crate::function::agents::{GuardrailAction, check_pending_tasks_guardrail};
use crate::function::jobs::reap_jobs;
use crate::function::mesh::MESH_FUNCTION_PREFIX;
use crate::function::skill::skill_function_declarations;
use crate::function::todo::TODO_FUNCTION_PREFIX;
use crate::function::user_interaction::stop_if_worker_question_denied;
use crate::utils::AbortSignal;
use anyhow::{Context, Error, Result, anyhow, bail};
use log::{debug, warn};
use serde_json::Value;
use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use tokio::time::timeout;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum LlmExecutionOutcome {
    Continue,
    FellBack(String),
}

pub struct LlmNodeExecutor;

impl LlmNodeExecutor {
    pub(super) async fn execute(
        node_id: &str,
        node: &LlmNode,
        state_manager: &mut StateManager,
        parent_ctx: &mut RequestContext,
        abort: &AbortSignal,
    ) -> Result<LlmExecutionOutcome> {
        let result = run(
            node_id,
            node,
            state_manager,
            parent_ctx,
            abort,
            &mut default_completion_runner(),
        )
        .await;
        finish(
            node,
            state_manager,
            parent_ctx,
            result,
            abort,
            &mut quiet_transport,
        )
        .await
    }
}

/// A successful chat loop's text across every turn, plus the returning
/// turn's own output and dialect when it ran under the native format.
#[derive(Debug)]
struct ChatLoopOutput {
    text: String,
    native_final: Option<(String, SchemaDialect)>,
}

/// Extraction, state_updates, and the outcome for an already-finished run.
/// Split from `execute` so tests can feed a raw run result without a model.
async fn finish(
    node: &LlmNode,
    state_manager: &mut StateManager,
    parent_ctx: &mut RequestContext,
    result: Result<ChatLoopOutput>,
    abort: &AbortSignal,
    transport: &mut ExtractorTransport<'_>,
) -> Result<LlmExecutionOutcome> {
    let (output, failure_reason) = match result {
        Ok(ChatLoopOutput {
            text: raw,
            native_final,
        }) => match &node.output_schema {
            Some(schema) => match native_final
                .and_then(|turn| parse_native_final_turn(turn, schema))
            {
                Some(value) => (value, None),
                None => match structured::extract(&raw, schema, parent_ctx, abort, transport).await
                {
                    Ok(value) => (value, None),
                    Err(e) => {
                        warn!("llm node structured extraction failed: {e:#}");
                        (
                            Value::String(format!("LLM node structured-extraction failed: {e:#}")),
                            Some(format!("structured-extraction failed: {e:#}")),
                        )
                    }
                },
            },
            None => (Value::String(raw), None),
        },
        Err(e) => {
            warn!("llm node failed: {e:#}");
            (
                Value::String(format!("LLM node failed: {e:#}")),
                Some(format!("LLM call failed: {e:#}")),
            )
        }
    };

    apply_state_updates_with_output(node, state_manager, &output);
    outcome_from(failure_reason.as_deref(), node.fallback.as_deref())
}

/// The final turn alone, when it ran under the native format, is the
/// schema-constrained answer; earlier turns' prose is not part of it.
fn parse_native_final_turn(
    (text, dialect): (String, SchemaDialect),
    schema: &Value,
) -> Option<Value> {
    let Some(mut value) = structured::try_parse_json(&text) else {
        debug!("native {dialect:?} final turn is not JSON; extracting from the accumulated output");
        return None;
    };
    dialect.strip_nulls(&mut value, schema);
    Some(value)
}

fn outcome_from(
    failure_reason: Option<&str>,
    fallback: Option<&str>,
) -> Result<LlmExecutionOutcome> {
    match (failure_reason, fallback) {
        (None, _) => Ok(LlmExecutionOutcome::Continue),
        (Some(_), Some(fb)) => Ok(LlmExecutionOutcome::FellBack(fb.to_string())),
        (Some(reason), None) => bail!(
            "LLM node failed and no fallback declared: {reason}. \
             Add a `fallback:` route on the node to route on failure, \
             or fix the underlying error."
        ),
    }
}

/// The runner is a parameter for the same reason `finish` is split out:
/// tests drive the node scope without a model.
async fn run(
    node_id: &str,
    node: &LlmNode,
    state_manager: &mut StateManager,
    parent_ctx: &mut RequestContext,
    abort: &AbortSignal,
    runner: &mut CompletionRunner<'_>,
) -> Result<ChatLoopOutput> {
    let mut instructions: Option<String> = match &node.instructions {
        Some(s) => Some(
            state_manager
                .interpolate(s)
                .context("Failed to interpolate llm node instructions")?,
        ),
        None => None,
    };
    let mut prompt = state_manager
        .interpolate(&node.prompt)
        .context("Failed to interpolate llm node prompt")?;
    let prompt_prefix = match &node.prompt_prefix {
        Some(s) => Some(
            state_manager
                .interpolate(s)
                .context("Failed to interpolate llm node prompt_prefix")?,
        ),
        None => None,
    };

    if let Some(schema) = &node.output_schema {
        let hint = format_schema_hint(schema);
        match instructions.as_mut() {
            Some(s) => {
                s.push_str("\n\n");
                s.push_str(&hint);
            }
            None => {
                prompt.push_str("\n\n");
                prompt.push_str(&hint);
            }
        }
    }

    let (regular_tools, mcp_servers) = categorize_tools(node.tools.as_deref());
    validate_tools_subset(&regular_tools, &mcp_servers, parent_ctx)?;

    let mut role = build_inline_role(
        node_id,
        node,
        instructions.as_deref(),
        &regular_tools,
        &mcp_servers,
        parent_ctx,
    )?;

    let saved_agent_skill_state = swap_in_node_skill_policy(node, parent_ctx);

    let policy = match SkillPolicy::effective(
        &parent_ctx.app.config,
        parent_ctx.role.as_ref(),
        parent_ctx.agent.as_ref(),
        parent_ctx.session.as_ref(),
    ) {
        Ok(p) => p,
        Err(e) => {
            restore_agent_skill_policy(parent_ctx, saved_agent_skill_state);
            return Err(e);
        }
    };

    if policy.skills_enabled {
        let mut tools = role.enabled_tools().map(|v| v.to_vec()).unwrap_or_default();
        for decl in skill_function_declarations() {
            if !tools.contains(&decl.name) {
                tools.push(decl.name);
            }
        }
        role.set_enabled_tools(Some(tools));
    }

    if should_inject_skill_instructions(&parent_ctx.app.config, &policy) {
        let app = &parent_ctx.app.config;
        let agent = parent_ctx.agent.as_ref();
        let inject = node
            .inject_skill_instructions
            .or_else(|| agent.map(|a| a.inject_skill_instructions()))
            .unwrap_or(app.inject_skill_instructions);

        if inject {
            let instructions = node
                .skill_instructions
                .as_deref()
                .map(str::to_string)
                .or_else(|| agent.and_then(|a| a.skill_instructions_value()))
                .or_else(|| app.skill_instructions.clone());
            let separator = if role.is_empty_prompt() { "" } else { "\n\n" };

            role.append_to_prompt(separator);
            role.append_to_prompt(
                instructions
                    .as_deref()
                    .unwrap_or(DEFAULT_SKILL_INSTRUCTIONS),
            );
        }
    }

    let composed_role = {
        let agent_gate = parent_ctx.agent_tool_gate(&parent_ctx.app.config);
        // The node's inputs are built from this role for the whole node, so
        // skills loaded before it starts land in its system prompt; a load
        // during the node reaches the model as the tool result.
        parent_ctx.skill_registry.effective_role(
            &role,
            &policy,
            agent_gate.as_ref(),
            SkillBodyMode::Append,
        )
    };

    let saved_role = parent_ctx.role.clone();
    parent_ctx.role = Some(composed_role);
    parent_ctx.native_format = Default::default();
    // Jobs are node-local: everything job__start registers while this node
    // runs is recorded here and reaped on every exit path below.
    let saved_job_scope = parent_ctx.node_job_scope.replace(Vec::new());
    // The node's tool filter layer lives in tracked context state so any
    // mid-node filter recompute (e.g. a skill load) re-applies it last.
    let saved_node_mcp_tools = std::mem::replace(
        &mut parent_ctx.active_node_mcp_tools,
        node.mcp_tools.clone().map(|map| (node_id.to_string(), map)),
    );
    parent_ctx.refresh_mcp_tool_filters();
    // Inside the node, user__/todo__ builtins require explicit opt-in via the
    // node's `tools:` list; mem::replace so nested execution restores cleanly.
    let saved_in_node = std::mem::replace(&mut parent_ctx.in_graph_llm_node, true);
    let node_prompt = NodePrompt {
        prefix: prompt_prefix.as_deref(),
        text: &prompt,
    };
    let result = bounded_run(node_id, node, node_prompt, parent_ctx, abort, runner).await;
    parent_ctx.in_graph_llm_node = saved_in_node;
    parent_ctx.role = saved_role;
    let node_jobs =
        std::mem::replace(&mut parent_ctx.node_job_scope, saved_job_scope).unwrap_or_default();
    let origin = Origin {
        node: Some(node_id.to_string()),
        ..Origin::from(&*parent_ctx)
    };
    reap_jobs(parent_ctx.supervisor.as_ref(), &node_jobs, &origin).await;
    parent_ctx.active_node_mcp_tools = saved_node_mcp_tools;
    parent_ctx.refresh_mcp_tool_filters();
    restore_agent_skill_policy(parent_ctx, saved_agent_skill_state);
    result
}

struct SavedAgentSkillPolicy {
    skills_enabled: Option<bool>,
    enabled_skills: Option<Vec<String>>,
}

fn swap_in_node_skill_policy(
    node: &LlmNode,
    ctx: &mut RequestContext,
) -> Option<SavedAgentSkillPolicy> {
    let agent = ctx.agent.as_mut()?;
    let saved = SavedAgentSkillPolicy {
        skills_enabled: agent.skills_enabled(),
        enabled_skills: agent.enabled_skills().map(|s| s.to_vec()),
    };

    if let Some(b) = node.skills_enabled {
        agent.set_skills_enabled(Some(b));
    }

    if let Some(names) = &node.enabled_skills {
        agent.set_enabled_skills(Some(names.clone()));
    }

    Some(saved)
}

fn restore_agent_skill_policy(ctx: &mut RequestContext, saved: Option<SavedAgentSkillPolicy>) {
    let Some(saved) = saved else { return };
    let Some(agent) = ctx.agent.as_mut() else {
        return;
    };

    agent.set_skills_enabled(saved.skills_enabled);
    agent.set_enabled_skills(saved.enabled_skills);
}

/// One boxed model call against the input and ctx. Boxed for the same
/// reason as `AttemptFuture` in agent.rs: llm nodes run inside
/// `tokio::spawn`ed map branches, where higher-ranked opaque futures trip
/// the `Send` auto-trait solver.
pub(crate) type CompletionFuture<'a> =
    Pin<Box<dyn Future<Output = Result<(String, Vec<ToolResult>)>> + Send + 'a>>;

/// The per-call runner the chat loop drives; production uses the quiet
/// streaming transport, tests substitute paced or aborting fakes. The runner
/// owns client construction and the before-hook so a failed `create_client`
/// never records a live `last_message`.
pub(crate) type CompletionRunner<'f> = dyn for<'a> FnMut(&'a Input, &'a mut RequestContext, AbortSignal) -> CompletionFuture<'a>
    + Send
    + 'f;

pub(crate) fn default_completion_runner()
-> impl for<'a> FnMut(&'a Input, &'a mut RequestContext, AbortSignal) -> CompletionFuture<'a> + Send
{
    completion_runner_with(quiet_transport)
}

/// The production runner over `transport`, which every call and its
/// format-less retry share; tests pass a fake transport to drive the format
/// fallback. The before-hook runs once per invocation and not again before
/// that format-less retry.
fn completion_runner_with<T>(
    transport: T,
) -> impl for<'a> FnMut(&'a Input, &'a mut RequestContext, AbortSignal) -> CompletionFuture<'a> + Send
where
    T: for<'b> Fn(
            &'b Input,
            &'b dyn Client,
            &'b mut RequestContext,
            AbortSignal,
        ) -> CompletionFuture<'b>
        + Send
        + Sync
        + 'static,
{
    let transport = Arc::new(transport);
    move |input, ctx, abort| {
        let transport = Arc::clone(&transport);
        Box::pin(async move {
            let client = input.create_client()?;
            ctx.before_chat_completion(input)?;
            with_native_format_fallback(input, client.as_ref(), ctx, |input, client, ctx| {
                transport(input, client, ctx, abort.clone())
            })
            .await
        })
    }
}

/// One quiet streaming call per invocation, so the native-format fallback
/// can repeat it with a different input.
pub(crate) fn quiet_transport<'b>(
    input: &'b Input,
    client: &'b dyn Client,
    ctx: &'b mut RequestContext,
    abort: AbortSignal,
) -> CompletionFuture<'b> {
    Box::pin(call_chat_completions_streaming_quiet(
        input, client, ctx, abort,
    ))
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::CompletionFuture;
    use crate::client::Client;
    use crate::config::{Input, RequestContext};
    use crate::function::ToolResult;
    use crate::utils::AbortSignal;
    use anyhow::Result;
    use std::future::Future;

    /// Identity funnel that pins a closure to the runner's higher-ranked
    /// signature, so inline closures at call sites infer the right lifetimes.
    pub(crate) fn completion_runner<F>(f: F) -> F
    where
        F: for<'a> FnMut(&'a Input, &'a mut RequestContext, AbortSignal) -> CompletionFuture<'a>
            + Send,
    {
        f
    }

    pub(crate) fn boxed_completion<'a>(
        fut: impl Future<Output = Result<(String, Vec<ToolResult>)>> + Send + 'a,
    ) -> CompletionFuture<'a> {
        Box::pin(fut)
    }

    /// The transport-side twin of `completion_runner`.
    pub(crate) fn transport_call<F>(f: F) -> F
    where
        F: for<'b> FnMut(
                &'b Input,
                &'b dyn Client,
                &'b mut RequestContext,
                AbortSignal,
            ) -> CompletionFuture<'b>
            + Send,
    {
        f
    }
}

/// The node's interpolated user prompt and the optional prefix sent ahead
/// of it as a separately cached block.
#[derive(Clone, Copy)]
struct NodePrompt<'a> {
    prefix: Option<&'a str>,
    text: &'a str,
}

#[cfg(test)]
impl<'a> From<&'a str> for NodePrompt<'a> {
    fn from(text: &'a str) -> Self {
        Self { prefix: None, text }
    }
}

/// Applies the node's wall-clock bound around the whole retry loop.
async fn bounded_run(
    node_id: &str,
    node: &LlmNode,
    prompt: NodePrompt<'_>,
    ctx: &mut RequestContext,
    abort: &AbortSignal,
    runner: &mut CompletionRunner<'_>,
) -> Result<ChatLoopOutput> {
    match node.timeout.and_then(wall_clock) {
        Some(d) => match timeout(
            d,
            run_with_retries(node_id, node, prompt, ctx, abort, runner),
        )
        .await
        {
            Ok(r) => r,
            Err(_) => Err(anyhow!("llm node timed out after {}s", d.as_secs())),
        },
        None => run_with_retries(node_id, node, prompt, ctx, abort, runner).await,
    }
}

/// A failed model call is retried in place by `run_chat_turns`; a failure
/// the turn loop raises itself (an empty completion) restarts the
/// conversation here. Both spend from the same `max_attempts`.
async fn run_with_retries(
    node_id: &str,
    node: &LlmNode,
    prompt: NodePrompt<'_>,
    ctx: &mut RequestContext,
    abort: &AbortSignal,
    runner: &mut CompletionRunner<'_>,
) -> Result<ChatLoopOutput> {
    if node.max_attempts == 0 {
        bail!("llm node exhausted retries");
    }
    let mut attempt = 1;
    loop {
        let err =
            match run_chat_turns(node_id, node, prompt, ctx, abort, runner, &mut attempt).await {
                Ok(out) => return Ok(out),
                Err(e) => e,
            };
        if !backoff_for_retry(node_id, node, &err, &mut attempt, abort).await? {
            return Err(err);
        }
    }
}

/// Whether to retry after failed attempt `attempt`: the error is transient,
/// the node has an attempt left, and the provider's wait is not too long.
/// Counts the retry in `attempt`. An abort during the backoff is an error.
async fn backoff_for_retry(
    node_id: &str,
    node: &LlmNode,
    err: &Error,
    attempt: &mut u32,
    abort: &AbortSignal,
) -> Result<bool> {
    if !is_transient_error(err) || *attempt >= node.max_attempts {
        return Ok(false);
    }
    let Some(delay) = transient_retry_delay(err, *attempt) else {
        return Ok(false);
    };
    warn!(
        "llm node '{node_id}' attempt {attempt} failed (transient): {err:#}; retrying in {}ms",
        delay.as_millis()
    );
    if !sleep_unless_aborted(delay, abort).await {
        bail!("llm node aborted");
    }
    *attempt += 1;
    Ok(true)
}

/// Tool outputs a context overflow cuts down to, in chars.
const ELIDED_TOOL_OUTPUT_CHARS: usize = 2_000;
/// Context overflows an attempt answers by eliding tool outputs before it fails.
const MAX_OVERFLOW_ELISIONS: u32 = 2;

fn tool_output_chars(result: &ToolResult) -> usize {
    match &result.output {
        Value::String(s) => s.chars().count(),
        other => other.to_string().chars().count(),
    }
}

/// Truncates the input's tool outputs, largest first, until their total is
/// at most half of what it was. Calls and arguments stay as they were, so
/// the rounds still replay. False when nothing could shrink.
fn elide_largest_tool_outputs(input: &mut Input) -> bool {
    let Some(tool_calls) = input.tool_calls_mut() else {
        return false;
    };
    let results = &mut tool_calls.tool_results;
    let sizes: Vec<usize> = results.iter().map(tool_output_chars).collect();
    let total: usize = sizes.iter().sum();
    let mut largest_first: Vec<usize> = (0..results.len()).collect();
    largest_first.sort_by_key(|&i| std::cmp::Reverse(sizes[i]));
    let mut remaining = total;
    let mut elided = false;
    for i in largest_first {
        if remaining <= total / 2 {
            break;
        }
        let shorter = results[i]
            .clone()
            .truncate_to(ELIDED_TOOL_OUTPUT_CHARS, None);
        let shorter_chars = tool_output_chars(&shorter);
        // The truncation marker can outgrow an output just over the cap;
        // every output after this one is smaller still.
        if shorter_chars >= sizes[i] {
            break;
        }
        remaining = remaining - sizes[i] + shorter_chars;
        results[i] = shorter;
        elided = true;
    }
    elided
}

/// Whether `turn` (0-based) is the final turn the node's cap allows. A cap of 0 means no cap.
pub(crate) fn is_last_turn(turn: u32, max_iterations: u32) -> bool {
    max_iterations > 0 && turn == max_iterations - 1
}

async fn run_chat_turns(
    node_id: &str,
    node: &LlmNode,
    prompt: NodePrompt<'_>,
    ctx: &mut RequestContext,
    abort: &AbortSignal,
    runner: &mut CompletionRunner<'_>,
    attempt: &mut u32,
) -> Result<ChatLoopOutput> {
    let abort = abort.clone();
    let app_cfg = Arc::clone(&ctx.app.config);
    let mut input = node_input(ctx, node, prompt.prefix, prompt.text)?;
    let mut accumulated = String::new();
    let mut overflow_elisions: u32 = 0;

    let mut turn: u32 = 0;
    loop {
        if abort.aborted() {
            bail!("llm node aborted");
        }
        stop_if_worker_question_denied()?;
        let reply = runner(&input, ctx, abort.clone()).await;
        let (output, tool_results) = match reply {
            Ok(reply) => {
                open_warm_gate();
                reply
            }
            Err(e) => {
                if overflow_elisions < MAX_OVERFLOW_ELISIONS
                    && is_context_overflow_error(&e)
                    && elide_largest_tool_outputs(&mut input)
                {
                    overflow_elisions += 1;
                    warn!(
                        "llm node '{node_id}' overflowed the model's context on turn {turn}; \
                         retrying with its largest tool outputs elided: {e:#}"
                    );
                    continue;
                }
                if backoff_for_retry(node_id, node, &e, attempt, &abort).await? {
                    continue;
                }
                return Err(e);
            }
        };
        let turn_dialect = ctx.native_format.last_dialect;
        // Defence in depth: the transport bails on abort itself; this closes
        // the window between its check and ours.
        if abort.aborted() {
            bail!("llm node aborted");
        }
        ctx.after_chat_completion(app_cfg.as_ref(), &input, &output, &tool_results)?;

        if !output.is_empty() {
            if !accumulated.is_empty() {
                accumulated.push('\n');
            }
            accumulated.push_str(&output);
        }

        if tool_results.is_empty() {
            let native_final = turn_dialect.map(|d| (output, d));
            // Whitespace-only output across every turn is a provider blip, not a
            // conclusion, unless the guardrail still has a reminder to deliver.
            let said_nothing = accumulated.trim().is_empty();
            match check_pending_tasks_guardrail(ctx) {
                GuardrailAction::NoAction if said_nothing => {
                    warn!("llm node '{node_id}' returned an empty completion on turn {turn}");
                    bail!("empty completion: model returned no text and no tool calls");
                }
                GuardrailAction::ForceTerminate(ids) if said_nothing => {
                    warn!(
                        "Pending-agent guardrail force-cancelled {} agent(s) after max reminders: {:?}",
                        ids.len(),
                        ids
                    );
                    warn!("llm node '{node_id}' returned an empty completion on turn {turn}");
                    bail!("empty completion: model returned no text and no tool calls");
                }
                GuardrailAction::NoAction => {
                    return Ok(ChatLoopOutput {
                        text: accumulated,
                        native_final,
                    });
                }
                GuardrailAction::ForceTerminate(ids) => {
                    warn!(
                        "Pending-agent guardrail force-cancelled {} agent(s) after max reminders: {:?}",
                        ids.len(),
                        ids
                    );
                    return Ok(ChatLoopOutput {
                        text: accumulated,
                        native_final,
                    });
                }
                GuardrailAction::Inject(reminder) => {
                    if is_last_turn(turn, node.max_iterations) {
                        bail!(
                            "llm node hit max_iterations ({}) before LLM concluded",
                            node.max_iterations
                        );
                    }
                    input = node_input(ctx, node, prompt.prefix, &reminder)?;
                }
            }
        } else {
            if is_last_turn(turn, node.max_iterations) {
                bail!(
                    "llm node hit max_iterations ({}) before LLM concluded",
                    node.max_iterations
                );
            }
            input = input.merge_tool_results(output, tool_results);
            // A no-op today: the node's inline role detaches the input from
            // the parent session, so there is nothing to commit rounds into.
            let (next, _) = ctx.maybe_checkpoint_tool_loop(input)?;
            input = next;
        }
        turn = turn.saturating_add(1);
    }
}

fn node_input(
    ctx: &RequestContext,
    node: &LlmNode,
    prefix: Option<&str>,
    text: &str,
) -> Result<Input> {
    let role = ctx.role.clone();
    let mut input = Input::from_str(ctx, text, role)?
        .long_lived_with_ttl(node.prompt_cache_ttl.as_deref().map(str::to_string))
        .with_history_cache_ttl(node.prompt_cache_history_ttl.as_deref().map(str::to_string));
    // An empty cached text block is a non-retryable 400 at Anthropic.
    if let Some(prefix) = prefix.filter(|p| !p.trim().is_empty()) {
        input.set_cached_prefix(prefix);
    }
    Ok(input)
}

fn build_inline_role(
    node_id: &str,
    node: &LlmNode,
    instructions: Option<&str>,
    regular_tools: &[String],
    mcp_servers: &[String],
    parent_ctx: &RequestContext,
) -> Result<Role> {
    let mut role = Role::new("llm_node", instructions.unwrap_or(""));

    let model = match &node.model {
        Some(model_id) => {
            Model::retrieve_model(parent_ctx.app.config.as_ref(), model_id, ModelType::Chat)
                .with_context(|| format!("Unknown model '{model_id}' on llm node"))?
        }
        None => parent_ctx.current_model().clone(),
    };
    role.set_model(model);

    if let Some(t) = node.temperature {
        role.set_temperature(Some(t));
    }
    if let Some(p) = node.top_p {
        role.set_top_p(Some(p));
    }
    if let Some(v) = &node.reasoning_effort {
        role.set_reasoning_effort(Some(v.clone()));
    }
    if let Some(schema) = &node.output_schema {
        role.set_structured_output(Some(StructuredOutputSpec {
            name: sanitize_schema_name(node_id),
            schema: schema.clone(),
        }));
    }
    role.set_can_spawn_agents(node.can_spawn_agents);

    if node.tools.as_deref().unwrap_or_default().is_empty() {
        role.set_enabled_tools(Some(Vec::new()));
        role.set_enabled_mcp_servers(Some(Vec::new()));
    } else {
        if !regular_tools.is_empty() {
            role.set_enabled_tools(Some(regular_tools.to_vec()));
        } else {
            role.set_enabled_tools(Some(Vec::new()));
        }
        if !mcp_servers.is_empty() {
            role.set_enabled_mcp_servers(Some(mcp_servers.to_vec()));
        } else {
            role.set_enabled_mcp_servers(Some(Vec::new()));
        }
    }

    Ok(role)
}

fn categorize_tools(entries: Option<&[String]>) -> (Vec<String>, Vec<String>) {
    let mut regular = Vec::new();
    let mut mcp = Vec::new();
    let Some(entries) = entries else {
        return (regular, mcp);
    };

    for e in entries {
        if let Some(server) = e.strip_prefix("mcp:") {
            mcp.push(server.to_string());
        } else {
            regular.push(e.clone());
        }
    }

    (regular, mcp)
}

fn validate_tools_subset(
    regular: &[String],
    mcp_servers: &[String],
    parent_ctx: &RequestContext,
) -> Result<()> {
    let agent = parent_ctx
        .agent
        .as_ref()
        .ok_or_else(|| anyhow!("llm node requires an active agent"))?;

    if !regular.is_empty() {
        let known: HashSet<&str> = agent
            .functions()
            .declarations()
            .iter()
            .map(|d| d.name.as_str())
            .collect();
        for name in regular {
            if name.starts_with(TODO_FUNCTION_PREFIX) {
                bail!(
                    "llm node cannot enable '{name}': todo tools drive chat turn loops \
                     (auto_continue), which llm nodes don't have. Node continuation is \
                     owned by the node loop, max_iterations, and graph edges. For driven \
                     multi-step work, use an agent node whose agent sets auto_continue: true."
                );
            }
            if name.starts_with(MESH_FUNCTION_PREFIX) {
                bail!(
                    "llm node cannot enable '{name}': mesh tools are only available to the \
                     top-level session, never inside a graph llm node. Remove it from `tools`."
                );
            }
            if !known.contains(name.as_str()) {
                let mut avail: Vec<&str> = known.iter().copied().collect();
                avail.sort();
                bail!(
                    "llm node references unknown tool '{name}'. Agent '{}' provides: {}",
                    agent.name(),
                    avail.join(", ")
                );
            }
        }
    }

    if !mcp_servers.is_empty() {
        let known: HashSet<&str> = agent
            .mcp_server_names()
            .iter()
            .map(|s| s.as_str())
            .collect();
        for server in mcp_servers {
            if !known.contains(server.as_str()) {
                let mut avail: Vec<&str> = known.iter().copied().collect();
                avail.sort();
                bail!(
                    "llm node references unknown MCP server 'mcp:{server}'. \
                     Agent '{}' has MCP servers: [{}]",
                    agent.name(),
                    avail.join(", ")
                );
            }
        }
    }

    Ok(())
}

fn apply_state_updates_with_output(
    node: &LlmNode,
    state_manager: &mut StateManager,
    output: &Value,
) {
    state_updates::apply(
        state_manager,
        output,
        node.output_schema.as_ref(),
        node.state_updates.as_ref(),
    );
}

fn format_schema_hint(schema: &Value) -> String {
    let schema_json = serde_json::to_string_pretty(schema).unwrap_or_else(|_| schema.to_string());
    format!(
        "Respond with a JSON object that matches this schema. Output ONLY the JSON \
         object with no surrounding prose or markdown fences.\n\nSchema:\n{schema_json}"
    )
}

#[cfg(test)]
mod tests {
    use super::super::state_updates::OUTPUT_KEY;
    use super::super::types::*;
    use super::test_support::{boxed_completion, completion_runner, transport_call};
    use super::*;
    use crate::config::{Agent, AgentConfig, AppState, WorkingMode};
    use crate::function::agents::is_spawn_tool;
    use crate::utils::create_abort_signal;
    use serde_json::json;
    use std::collections::HashMap;
    use std::time::Duration;

    fn manager_with(pairs: &[(&str, Value)]) -> StateManager {
        let mut map = HashMap::new();
        for (k, v) in pairs {
            map.insert((*k).into(), v.clone());
        }
        StateManager::new(map)
    }

    fn node_with(updates: Option<HashMap<String, String>>) -> LlmNode {
        LlmNode {
            instructions: Some("sys".into()),
            prompt: "user".into(),
            tools: None,
            mcp_tools: None,
            model: None,
            temperature: None,
            top_p: None,
            reasoning_effort: None,
            fallback: None,
            max_attempts: 1,
            max_iterations: 10,
            state_updates: updates,
            output_schema: None,
            timeout: None,
            prompt_cache_ttl: None,
            prompt_cache_history_ttl: None,
            skills_enabled: None,
            enabled_skills: None,
            inject_skill_instructions: None,
            skill_instructions: None,
            can_spawn_agents: None,
            prompt_prefix: None,
            unknown_keys: Default::default(),
        }
    }

    #[test]
    fn state_updates_expose_output_during_evaluation() {
        let mut u = HashMap::new();
        u.insert("response".into(), "{{output}}".into());
        let node = node_with(Some(u));
        let mut state = manager_with(&[]);

        apply_state_updates_with_output(&node, &mut state, &json!("the answer"));

        assert_eq!(state.state().get("response"), Some(&json!("the answer")));
    }

    #[test]
    fn state_updates_can_mix_existing_keys_with_output() {
        let mut u = HashMap::new();
        u.insert("summary".into(), "{{topic}}: {{output}}".into());
        let node = node_with(Some(u));
        let mut state = manager_with(&[("topic", json!("LOINC"))]);

        apply_state_updates_with_output(&node, &mut state, &json!("abc"));

        assert_eq!(state.state().get("summary"), Some(&json!("LOINC: abc")));
    }

    #[test]
    fn output_key_is_cleared_after_state_updates() {
        let mut u = HashMap::new();
        u.insert("k".into(), "{{output}}".into());
        let node = node_with(Some(u));
        let mut state = manager_with(&[]);

        apply_state_updates_with_output(&node, &mut state, &json!("anything"));

        assert!(state.state().get(OUTPUT_KEY).is_none());
    }

    #[test]
    fn pre_existing_output_value_is_restored() {
        let mut u = HashMap::new();
        u.insert("greeting".into(), "{{output}}".into());
        let node = node_with(Some(u));
        let mut state = manager_with(&[("output", json!("preserved"))]);

        apply_state_updates_with_output(&node, &mut state, &json!("new"));

        assert_eq!(state.state().get("greeting"), Some(&json!("new")));
        assert_eq!(state.state().get(OUTPUT_KEY), Some(&json!("preserved")));
    }

    #[test]
    fn no_state_updates_is_a_noop() {
        let node = node_with(None);
        let mut state = manager_with(&[("k", json!("v"))]);

        apply_state_updates_with_output(&node, &mut state, &json!("x"));

        assert_eq!(state.state().get("k"), Some(&json!("v")));
        assert!(state.state().get(OUTPUT_KEY).is_none());
    }

    #[test]
    fn outcome_from_success_is_continue() {
        assert_eq!(
            outcome_from(None, Some("fb")).unwrap(),
            LlmExecutionOutcome::Continue
        );
        assert_eq!(
            outcome_from(None, None).unwrap(),
            LlmExecutionOutcome::Continue
        );
    }

    #[test]
    fn outcome_from_failure_with_fallback_is_fell_back() {
        assert_eq!(
            outcome_from(Some("HTTP 404"), Some("fb")).unwrap(),
            LlmExecutionOutcome::FellBack("fb".to_string())
        );
    }

    #[test]
    fn outcome_from_failure_without_fallback_propagates_error() {
        let err = outcome_from(Some("HTTP 404"), None).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("no fallback declared"), "got: {msg}");
        assert!(msg.contains("HTTP 404"), "got: {msg}");
    }

    fn node_with_schema(updates: Option<HashMap<String, String>>, schema: Value) -> LlmNode {
        let mut n = node_with(updates);
        n.output_schema = Some(schema);
        n
    }

    #[test]
    fn output_schema_auto_merges_top_level_keys() {
        let node = node_with_schema(
            None,
            json!({"type": "object", "properties": {"goal": {}, "summary": {}}}),
        );
        let mut state = manager_with(&[]);
        let output = json!({"goal": "do X", "summary": "details"});

        apply_state_updates_with_output(&node, &mut state, &output);

        assert_eq!(state.state().get("goal"), Some(&json!("do X")));
        assert_eq!(state.state().get("summary"), Some(&json!("details")));
    }

    #[test]
    fn output_schema_preserves_nested_value_types() {
        let node = node_with_schema(
            None,
            json!({"type": "object", "properties": {"tags": {}, "config": {}, "count": {}}}),
        );
        let mut state = manager_with(&[]);
        let output = json!({
            "tags": ["a", "b"],
            "config": { "key": "value" },
            "count": 42
        });

        apply_state_updates_with_output(&node, &mut state, &output);

        assert_eq!(state.state().get("tags"), Some(&json!(["a", "b"])));
        assert_eq!(state.state().get("config"), Some(&json!({"key": "value"})));
        assert_eq!(state.state().get("count"), Some(&json!(42)));
    }

    #[test]
    fn output_schema_explicit_state_updates_override_auto_merge() {
        let mut u = HashMap::new();
        u.insert("goal".into(), "renamed-{{output.goal}}".into());
        let node = node_with_schema(
            Some(u),
            json!({"type": "object", "properties": {"goal": {}}}),
        );
        let mut state = manager_with(&[]);
        let output = json!({"goal": "do X"});

        apply_state_updates_with_output(&node, &mut state, &output);

        assert_eq!(state.state().get("goal"), Some(&json!("renamed-do X")));
    }

    #[test]
    fn output_schema_skips_auto_merge_for_non_object() {
        let node = node_with_schema(None, json!({"type": "array"}));
        let mut state = manager_with(&[]);
        let output = json!([1, 2, 3]);

        apply_state_updates_with_output(&node, &mut state, &output);

        assert!(state.state().get("0").is_none());
        assert!(state.state().get(OUTPUT_KEY).is_none());
    }

    #[test]
    fn no_schema_does_not_auto_merge() {
        let node = node_with(None);
        let mut state = manager_with(&[]);
        let output = json!({"goal": "do X"});

        apply_state_updates_with_output(&node, &mut state, &output);

        assert!(state.state().get("goal").is_none());
    }

    #[test]
    fn format_schema_hint_includes_schema_and_instruction() {
        let schema = json!({"type": "object", "properties": {"goal": {"type": "string"}}});

        let hint = format_schema_hint(&schema);

        assert!(hint.contains("Schema:"));
        assert!(hint.contains("\"goal\""));
        assert!(hint.contains("JSON"));
        assert!(hint.contains("ONLY"));
    }

    #[test]
    fn categorize_tools_splits_mcp_and_regular() {
        let entries = vec![
            "read_query".to_string(),
            "mcp:pubmed-search".to_string(),
            "web_search_coyote".to_string(),
            "mcp:github".to_string(),
        ];

        let (regular, mcp) = categorize_tools(Some(&entries));

        assert_eq!(regular, vec!["read_query", "web_search_coyote"]);
        assert_eq!(mcp, vec!["pubmed-search", "github"]);
    }

    #[test]
    fn categorize_tools_with_none_returns_empty() {
        let (regular, mcp) = categorize_tools(None);

        assert!(regular.is_empty());
        assert!(mcp.is_empty());
    }

    #[test]
    fn categorize_tools_with_empty_returns_empty() {
        let (regular, mcp) = categorize_tools(Some(&[]));

        assert!(regular.is_empty());
        assert!(mcp.is_empty());
    }

    #[test]
    fn validate_tools_subset_rejects_todo_tools() {
        let mut ctx = plain_ctx();
        let mut agent = Agent::test_new(AgentConfig {
            auto_continue: true,
            ..AgentConfig::default()
        });
        agent.functions_mut().append_todo_functions();
        ctx.agent = Some(agent);

        let err = validate_tools_subset(&["todo__init".to_string()], &[], &ctx).unwrap_err();

        assert!(
            err.to_string().contains("todo tools drive chat turn loops"),
            "expected the todo teaching error, got: {err}"
        );
    }

    #[test]
    fn validate_tools_subset_rejects_mesh_tools() {
        let mut ctx = plain_ctx();
        ctx.agent = Some(Agent::test_new(AgentConfig::default()));

        let err = validate_tools_subset(&["mesh__collect".to_string()], &[], &ctx).unwrap_err();

        assert!(
            err.to_string()
                .contains("mesh tools are only available to the top-level session"),
            "expected the mesh teaching error, got: {err}"
        );
    }

    #[test]
    fn zero_timeout_resolves_to_no_bound() {
        assert!(Some(0u64).and_then(wall_clock).is_none());
        assert_eq!(
            Some(5u64).and_then(wall_clock),
            Some(Duration::from_secs(5))
        );
    }

    #[test]
    fn is_last_turn_bounded() {
        assert!(is_last_turn(0, 1));
        assert!(!is_last_turn(0, 10));
        assert!(is_last_turn(9, 10));
        assert!(!is_last_turn(10, 10));
    }

    #[test]
    fn is_last_turn_zero_cap_never_fires() {
        assert!(!is_last_turn(0, 0));
        assert!(!is_last_turn(9, 0));
        assert!(!is_last_turn(u32::MAX, 0));
    }

    #[test]
    fn is_last_turn_at_u32_max_does_not_overflow() {
        assert!(is_last_turn(u32::MAX - 1, u32::MAX));
        assert!(!is_last_turn(u32::MAX, u32::MAX));
    }

    fn plain_ctx() -> RequestContext {
        RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd)
    }

    fn text_only(text: &str) -> ChatLoopOutput {
        ChatLoopOutput {
            text: text.to_string(),
            native_final: None,
        }
    }

    fn paced_reply(secs: u64) -> CompletionFuture<'static> {
        boxed_completion(async move {
            tokio::time::sleep(Duration::from_secs(secs)).await;
            Ok(("done".to_string(), vec![]))
        })
    }

    /// A 600s generation finishes under a 900s node timeout: the node's
    /// own deadline is what bounds a reply. The runner is a fake, so this
    /// does not exercise reqwest's `read_timeout`; the real-socket tests in
    /// graph/mod.rs pin that it fires on a stall
    /// (`sse_read_timeout_stall_is_transient`) and not on a slow but
    /// continuous stream (`sse_slow_but_continuous_stream_outlives_read_timeout`).
    #[tokio::test(start_paused = true)]
    async fn node_timeout_above_generation_time_lets_the_reply_complete() {
        let mut node = node_with(None);
        node.timeout = Some(900);
        let mut ctx = plain_ctx();
        let abort = create_abort_signal();

        let out = bounded_run(
            "node",
            &node,
            "user".into(),
            &mut ctx,
            &abort,
            &mut completion_runner(|_input, _ctx, _abort| paced_reply(600)),
        )
        .await
        .unwrap();

        assert_eq!(out.text, "done");
    }

    #[tokio::test(start_paused = true)]
    async fn node_timeout_below_generation_time_fails_transiently() {
        let mut node = node_with(None);
        node.timeout = Some(300);
        let mut ctx = plain_ctx();
        let abort = create_abort_signal();

        let err = bounded_run(
            "node",
            &node,
            "user".into(),
            &mut ctx,
            &abort,
            &mut completion_runner(|_input, _ctx, _abort| paced_reply(600)),
        )
        .await
        .expect_err("a 600s reply must not survive a 300s node timeout");

        assert_eq!(err.to_string(), "llm node timed out after 300s");
        assert!(is_transient_error(&err));
    }

    /// A typed stall (an `Elapsed` under the provider context, as the
    /// transport surfaces it) is retried; the second attempt's reply wins.
    #[tokio::test(start_paused = true)]
    async fn run_with_retries_retries_a_typed_stall_once() {
        let mut node = node_with(None);
        node.max_attempts = 2;
        let mut ctx = plain_ctx();
        let abort = create_abort_signal();
        let mut attempts = 0u32;

        let out = run_with_retries(
            "node",
            &node,
            "user".into(),
            &mut ctx,
            &abort,
            &mut completion_runner(|_input, _ctx, _abort| {
                attempts += 1;
                if attempts == 1 {
                    boxed_completion(async {
                        let elapsed = tokio::time::timeout(
                            Duration::from_secs(1),
                            std::future::pending::<()>(),
                        )
                        .await
                        .expect_err("pending future must time out");
                        Err(Error::new(elapsed).context("Failed to call chat-completions api"))
                    })
                } else {
                    boxed_completion(async { Ok(("recovered".to_string(), vec![])) })
                }
            }),
        )
        .await
        .unwrap();

        assert_eq!(out.text, "recovered");
        assert_eq!(attempts, 2);
    }

    fn rate_limited() -> Error {
        Error::new(crate::client::ApiStatusError {
            status: 429,
            message: "slow down".to_string(),
            retry_after: None,
        })
        .context("Failed to call chat-completions api")
    }

    fn one_tool_round() -> Vec<ToolResult> {
        let call = crate::function::ToolCall::new("t".into(), json!({}), Some("id-0".into()));
        vec![ToolResult::new(call, json!("ok"))]
    }

    /// A transient failure on a later turn resends that turn alone: the
    /// opening turn, whose tool round already ran, is not sent again.
    #[tokio::test(start_paused = true)]
    async fn run_with_retries_resends_only_the_failed_turn() {
        let mut node = node_with(None);
        node.max_attempts = 2;
        let mut ctx = plain_ctx();
        let abort = create_abort_signal();
        let mut calls = 0u32;
        let mut opening_calls = 0u32;

        let out = run_with_retries(
            "node",
            &node,
            "user".into(),
            &mut ctx,
            &abort,
            &mut completion_runner(|input, _ctx, _abort| {
                calls += 1;
                if input.tool_calls().is_none() {
                    opening_calls += 1;
                }
                match calls {
                    1 => boxed_completion(async { Ok((String::new(), one_tool_round())) }),
                    2 => boxed_completion(async { Err(rate_limited()) }),
                    _ => boxed_completion(async { Ok(("done".to_string(), vec![])) }),
                }
            }),
        )
        .await
        .unwrap();

        assert_eq!(out.text, "done");
        assert_eq!(calls, 3);
        assert_eq!(opening_calls, 1, "the tool round is not replayed");
    }

    /// A question a worker run denied during a tool round (a child agent the node
    /// spawned asked it) stops the node before its next model call, and the stop is
    /// not retried.
    #[tokio::test(start_paused = true)]
    #[serial_test::serial]
    async fn a_worker_run_denial_stops_the_node_after_its_tool_round() {
        let _worker = crate::function::user_interaction::WorkerRunGuard::set(true);
        let mut node = node_with(None);
        node.max_attempts = 3;
        let mut ctx = plain_ctx();
        let abort = create_abort_signal();
        let mut calls = 0u32;

        let err = run_with_retries(
            "node",
            &node,
            "user".into(),
            &mut ctx,
            &abort,
            &mut completion_runner(|_input, _ctx, _abort| {
                calls += 1;
                crate::function::user_interaction::record_worker_denied_question("node asks n8k");
                boxed_completion(async { Ok((String::new(), one_tool_round())) })
            }),
        )
        .await
        .unwrap_err();

        assert_eq!(calls, 1);
        assert!(
            err.to_string().starts_with("The worker run stopped"),
            "{err:#}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn run_with_retries_waits_out_the_retry_after_before_the_resend() {
        let mut node = node_with(None);
        node.max_attempts = 2;
        let mut ctx = plain_ctx();
        let abort = create_abort_signal();
        let started = tokio::time::Instant::now();
        let mut call_times = vec![];

        run_with_retries(
            "node",
            &node,
            "user".into(),
            &mut ctx,
            &abort,
            &mut completion_runner(|_input, _ctx, _abort| {
                call_times.push(started.elapsed());
                match call_times.len() {
                    1 => boxed_completion(async { Ok((String::new(), one_tool_round())) }),
                    2 => boxed_completion(async {
                        Err(crate::client::with_retry_after(
                            rate_limited(),
                            Some(Duration::from_secs(5)),
                        ))
                    }),
                    _ => boxed_completion(async { Ok(("done".to_string(), vec![])) }),
                }
            }),
        )
        .await
        .unwrap();

        assert_eq!(
            call_times,
            vec![Duration::ZERO, Duration::ZERO, Duration::from_secs(5)]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn run_with_retries_reports_an_abort_during_the_backoff() {
        let mut node = node_with(None);
        node.max_attempts = 2;
        let mut ctx = plain_ctx();
        let abort = create_abort_signal();

        let err = run_with_retries(
            "node",
            &node,
            "user".into(),
            &mut ctx,
            &abort,
            &mut completion_runner(|_input, _ctx, abort| {
                abort.set_ctrlc();
                boxed_completion(async { Err(rate_limited()) })
            }),
        )
        .await
        .expect_err("an abort stops the retry");

        assert_eq!(err.to_string(), "llm node aborted");
    }

    /// The in-place resend and the restart after an empty completion spend
    /// from one budget: two attempts in all, not two of each.
    #[tokio::test(start_paused = true)]
    async fn run_with_retries_shares_one_attempt_budget_between_resend_and_restart() {
        let mut node = node_with(None);
        node.max_attempts = 2;
        let mut ctx = plain_ctx();
        let abort = create_abort_signal();
        let mut calls = 0u32;

        let err = run_with_retries(
            "node",
            &node,
            "user".into(),
            &mut ctx,
            &abort,
            &mut completion_runner(|_input, _ctx, _abort| {
                calls += 1;
                match calls {
                    1 => boxed_completion(async { Err(rate_limited()) }),
                    2 => boxed_completion(async { Ok((String::new(), vec![])) }),
                    _ => boxed_completion(async { Ok(("a third attempt".to_string(), vec![])) }),
                }
            }),
        )
        .await
        .expect_err("the resend spent the second attempt");

        assert!(format!("{err:#}").contains("empty completion"), "{err:#}");
        assert_eq!(calls, 2);
    }

    /// A turn with no text and no tool calls is a provider blip, not a
    /// conclusion: it is retried like any other transient failure.
    #[tokio::test(start_paused = true)]
    async fn run_with_retries_retries_an_empty_completion_once() {
        let mut node = node_with(None);
        node.max_attempts = 2;
        let mut ctx = plain_ctx();
        let abort = create_abort_signal();
        let mut attempts = 0u32;

        let out = run_with_retries(
            "node",
            &node,
            "user".into(),
            &mut ctx,
            &abort,
            &mut completion_runner(|_input, _ctx, _abort| {
                attempts += 1;
                if attempts == 1 {
                    boxed_completion(async { Ok((String::new(), vec![])) })
                } else {
                    boxed_completion(async { Ok(("recovered".to_string(), vec![])) })
                }
            }),
        )
        .await
        .unwrap();

        assert_eq!(out.text, "recovered");
        assert_eq!(attempts, 2);
    }

    /// Whitespace-only text is nothing said, the same rule final_format.sh
    /// applies to the findings.
    #[tokio::test(start_paused = true)]
    async fn run_with_retries_retries_a_whitespace_only_completion_once() {
        let mut node = node_with(None);
        node.max_attempts = 2;
        let mut ctx = plain_ctx();
        let abort = create_abort_signal();
        let mut attempts = 0u32;

        let out = run_with_retries(
            "node",
            &node,
            "user".into(),
            &mut ctx,
            &abort,
            &mut completion_runner(|_input, _ctx, _abort| {
                attempts += 1;
                if attempts == 1 {
                    boxed_completion(async { Ok(("\n  \n".to_string(), vec![])) })
                } else {
                    boxed_completion(async { Ok(("recovered".to_string(), vec![])) })
                }
            }),
        )
        .await
        .unwrap();

        assert_eq!(out.text, "recovered");
        assert_eq!(attempts, 2);
    }

    /// An empty turn while a node-started job is still pending is not a
    /// blip to bail on: the guardrail's reminder is delivered first.
    #[tokio::test]
    async fn run_chat_turns_delivers_the_pending_task_reminder_before_declaring_an_empty_completion()
     {
        use crate::function::jobs::RingBuf;
        use crate::supervisor::{JobHandle, JobResult, JobState, JobStatus, Supervisor};
        use parking_lot::{Mutex, RwLock};

        let node = node_with(None);
        let mut ctx = plain_ctx();
        ctx.supervisor = Some(Arc::new(RwLock::new(
            Supervisor::new(4, 3).with_max_concurrent_jobs(4),
        )));
        let join_handle = tokio::spawn(async {
            tokio::time::sleep(Duration::from_secs(60)).await;
            Ok(JobResult {
                output: json!(null),
                exit_code: Some(0),
                output_bytes_captured: 0,
            })
        });
        ctx.supervisor
            .as_ref()
            .unwrap()
            .write()
            .register(JobHandle {
                id: "job_1".into(),
                tool: "execute_command".into(),
                started_at: std::time::Instant::now(),
                join_handle,
                abort_signal: create_abort_signal(),
                state: Arc::new(Mutex::new(JobState {
                    status: JobStatus::Running,
                    pgid: None,
                })),
                output_buf: Arc::new(Mutex::new(RingBuf::default())),
                no_change_checks: 0,
                last_check_state: None,
            })
            .unwrap();
        let abort = create_abort_signal();
        let mut turns = 0u32;
        let mut reminder = String::new();

        let out = run_chat_turns(
            "node",
            &node,
            "user".into(),
            &mut ctx,
            &abort,
            &mut completion_runner(|input, ctx, _abort| {
                turns += 1;
                if turns == 1 {
                    return boxed_completion(async { Ok((String::new(), vec![])) });
                }
                reminder = input.text();
                let _ = ctx.supervisor.as_ref().unwrap().write().take_job("job_1");
                boxed_completion(async { Ok(("collected".to_string(), vec![])) })
            }),
            &mut 1,
        )
        .await
        .unwrap();

        assert_eq!(out.text, "collected");
        assert_eq!(turns, 2);
        assert!(
            reminder.contains("job_1 (job): call `job__collect`"),
            "{reminder}"
        );
    }

    /// Registers a never-finishing background job so the pending-task
    /// guardrail has something to nag about; returns the job's abort signal,
    /// which `cancel_recursive` flags when the guardrail force-terminates.
    fn register_sleeping_job(ctx: &mut RequestContext, id: &str) -> AbortSignal {
        use crate::function::jobs::RingBuf;
        use crate::supervisor::{JobHandle, JobResult, JobState, JobStatus, Supervisor};
        use parking_lot::{Mutex, RwLock};

        if ctx.supervisor.is_none() {
            ctx.supervisor = Some(Arc::new(RwLock::new(
                Supervisor::new(4, 3).with_max_concurrent_jobs(4),
            )));
        }
        let join_handle = tokio::spawn(async {
            tokio::time::sleep(Duration::from_secs(60)).await;
            Ok(JobResult {
                output: json!(null),
                exit_code: Some(0),
                output_bytes_captured: 0,
            })
        });
        let job_abort = create_abort_signal();
        ctx.supervisor
            .as_ref()
            .unwrap()
            .write()
            .register(JobHandle {
                id: id.into(),
                tool: "execute_command".into(),
                started_at: std::time::Instant::now(),
                join_handle,
                abort_signal: job_abort.clone(),
                state: Arc::new(Mutex::new(JobState {
                    status: JobStatus::Running,
                    pgid: None,
                })),
                output_buf: Arc::new(Mutex::new(RingBuf::default())),
                no_change_checks: 0,
                last_check_state: None,
            })
            .unwrap();
        job_abort
    }

    /// A model that stays silent through every guardrail reminder: each
    /// reminder is delivered (the guardrail wins over the blip decision on
    /// every turn it still has one), and only once the guardrail gives up
    /// (`ForceTerminate`) with nothing said does the turn become an empty
    /// completion. Pins the amended ordering end to end.
    #[tokio::test]
    async fn usage_probe_silent_model_through_every_reminder_ends_as_an_empty_completion() {
        use crate::function::agents::PENDING_TASKS_GUARDRAIL_MAX;

        let node = node_with(None);
        let mut ctx = plain_ctx();
        let job_abort = register_sleeping_job(&mut ctx, "job_1");
        let abort = create_abort_signal();
        let mut turns = 0u32;
        let mut prompts: Vec<String> = Vec::new();

        let err = run_chat_turns(
            "silent",
            &node,
            "user".into(),
            &mut ctx,
            &abort,
            &mut completion_runner(|input, _ctx, _abort| {
                turns += 1;
                prompts.push(input.text());
                boxed_completion(async { Ok((String::new(), vec![])) })
            }),
            &mut 1,
        )
        .await
        .expect_err("silence through every reminder is not a conclusion");

        let chain = format!("{err:#}");
        assert!(
            chain.contains("empty completion: model returned no text and no tool calls"),
            "{chain}"
        );
        // One opening turn, then exactly MAX reminders, then the bail.
        assert_eq!(turns, PENDING_TASKS_GUARDRAIL_MAX + 1);
        assert_eq!(prompts[0], "user");
        for reminder in &prompts[1..] {
            assert!(
                reminder.contains("[SYSTEM GUARDRAIL]") && reminder.contains("job_1 (job)"),
                "{reminder}"
            );
        }
        assert!(
            job_abort.aborted(),
            "force-terminate must have cancelled the pending job"
        );
    }

    /// `ForceTerminate` with nothing said is an empty completion (the arm
    /// shares the bail with `NoAction`); it must not become `Ok("")`.
    #[tokio::test]
    async fn usage_probe_force_terminate_with_nothing_said_is_an_empty_completion() {
        use crate::function::agents::PENDING_TASKS_GUARDRAIL_MAX;

        let node = node_with(None);
        let mut ctx = plain_ctx();
        let _job_abort = register_sleeping_job(&mut ctx, "job_1");
        ctx.pending_tasks_guardrail_count = PENDING_TASKS_GUARDRAIL_MAX;
        let abort = create_abort_signal();
        let mut turns = 0u32;

        let err = run_chat_turns(
            "silent",
            &node,
            "user".into(),
            &mut ctx,
            &abort,
            &mut completion_runner(|_input, _ctx, _abort| {
                turns += 1;
                boxed_completion(async { Ok(("  \n".to_string(), vec![])) })
            }),
            &mut 1,
        )
        .await
        .expect_err("whitespace under a force-terminate is still nothing said");

        assert!(
            format!("{err:#}")
                .contains("empty completion: model returned no text and no tool calls"),
            "{err:#}"
        );
        assert_eq!(
            turns, 1,
            "no reminder is left to deliver, so no second turn"
        );
    }

    /// The `said_nothing` guard must not swallow the pre-existing
    /// `ForceTerminate` outcome: a model that DID answer while leaving a
    /// job behind still gets its text returned after the guardrail gives up.
    #[tokio::test]
    async fn usage_probe_force_terminate_after_text_still_returns_the_text() {
        use crate::function::agents::PENDING_TASKS_GUARDRAIL_MAX;

        let node = node_with(None);
        let mut ctx = plain_ctx();
        let job_abort = register_sleeping_job(&mut ctx, "job_1");
        ctx.pending_tasks_guardrail_count = PENDING_TASKS_GUARDRAIL_MAX;
        let abort = create_abort_signal();
        let mut turns = 0u32;

        let out = run_chat_turns(
            "talker",
            &node,
            "user".into(),
            &mut ctx,
            &abort,
            &mut completion_runner(|_input, _ctx, _abort| {
                turns += 1;
                boxed_completion(async { Ok(("the answer".to_string(), vec![])) })
            }),
            &mut 1,
        )
        .await
        .unwrap();

        assert_eq!(out.text, "the answer");
        assert_eq!(turns, 1);
        assert!(
            job_abort.aborted(),
            "force-terminate still cancels the pending job"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn run_with_retries_fails_when_every_attempt_is_empty() {
        let mut node = node_with(None);
        node.max_attempts = 2;
        let mut ctx = plain_ctx();
        let abort = create_abort_signal();
        let mut attempts = 0u32;

        let err = run_with_retries(
            "node",
            &node,
            "user".into(),
            &mut ctx,
            &abort,
            &mut completion_runner(|_input, _ctx, _abort| {
                attempts += 1;
                boxed_completion(async { Ok((String::new(), vec![])) })
            }),
        )
        .await
        .expect_err("an empty completion on every attempt is not a success");

        let chain = format!("{err:#}");
        assert!(
            chain.contains("empty completion: model returned no text and no tool calls"),
            "{chain}"
        );
        assert_eq!(attempts, 2);
        assert!(is_transient_error(&err));
    }

    /// An empty final turn after a tool round that carried text is the
    /// model concluding, not a blip: the accumulated text is the reply.
    #[tokio::test]
    async fn run_chat_turns_accepts_an_empty_final_turn_after_a_non_empty_turn() {
        use crate::function::ToolCall;

        let node = node_with(None);
        let mut ctx = plain_ctx();
        let abort = create_abort_signal();
        let mut attempts = 0u32;

        let out = run_chat_turns(
            "node",
            &node,
            "user".into(),
            &mut ctx,
            &abort,
            &mut completion_runner(|_input, _ctx, _abort| {
                attempts += 1;
                if attempts == 1 {
                    boxed_completion(async {
                        let call = ToolCall::new("t".into(), json!({}), Some("id-0".into()));
                        Ok((
                            "partial".to_string(),
                            vec![ToolResult::new(call, json!("ok"))],
                        ))
                    })
                } else {
                    boxed_completion(async { Ok((String::new(), vec![])) })
                }
            }),
            &mut 1,
        )
        .await
        .unwrap();

        assert_eq!(out.text, "partial");
        assert_eq!(attempts, 2);
    }

    #[tokio::test]
    async fn run_chat_turns_sends_the_prompt_prefix_as_its_own_leading_part_on_every_turn() {
        let node = node_with(None);
        let mut ctx = plain_ctx();
        let abort = create_abort_signal();
        let mut sent: Vec<(Value, bool)> = Vec::new();
        let prompt = NodePrompt {
            prefix: Some("shared facts"),
            text: "user",
        };

        run_chat_turns(
            "node",
            &node,
            prompt,
            &mut ctx,
            &abort,
            &mut completion_runner(|input, _ctx, _abort| {
                let data = input
                    .prepare_completion_data(input.role().model(), false)
                    .unwrap();
                sent.push((
                    serde_json::to_value(input.message_content()).unwrap(),
                    data.cache_leading_user_block,
                ));
                if sent.len() == 1 {
                    boxed_completion(async { Ok((String::new(), one_tool_round())) })
                } else {
                    boxed_completion(async { Ok(("done".to_string(), vec![])) })
                }
            }),
            &mut 1,
        )
        .await
        .unwrap();

        let expected = json!([
            {"type": "text", "text": "shared facts"},
            {"type": "text", "text": "user"},
        ]);
        assert_eq!(sent, vec![(expected.clone(), true), (expected, true)]);
    }

    #[tokio::test]
    async fn run_chat_turns_drops_a_blank_prompt_prefix() {
        let node = node_with(None);
        let mut ctx = plain_ctx();
        let abort = create_abort_signal();
        let mut sent: Vec<(Value, bool)> = Vec::new();
        let prompt = NodePrompt {
            prefix: Some(" \n "),
            text: "user",
        };

        run_chat_turns(
            "node",
            &node,
            prompt,
            &mut ctx,
            &abort,
            &mut completion_runner(|input, _ctx, _abort| {
                let data = input
                    .prepare_completion_data(input.role().model(), false)
                    .unwrap();
                sent.push((
                    serde_json::to_value(input.message_content()).unwrap(),
                    data.cache_leading_user_block,
                ));
                boxed_completion(async { Ok(("done".to_string(), vec![])) })
            }),
            &mut 1,
        )
        .await
        .unwrap();

        assert_eq!(sent, vec![(json!("user"), false)]);
    }

    #[tokio::test]
    async fn run_chat_turns_elides_the_largest_tool_output_after_a_context_overflow() {
        use crate::function::ToolCall;

        let node = node_with(None);
        let mut ctx = plain_ctx();
        let abort = create_abort_signal();
        let mut calls = 0u32;
        let mut resent: Option<Vec<ToolResult>> = None;

        let out = run_chat_turns(
            "node",
            &node,
            "user".into(),
            &mut ctx,
            &abort,
            &mut completion_runner(|input, _ctx, _abort| {
                calls += 1;
                match calls {
                    1 => boxed_completion(async {
                        let big = ToolCall::new(
                            "fs_cat".into(),
                            json!({"path": "big.txt"}),
                            Some("id-0".into()),
                        );
                        let small = ToolCall::new(
                            "fs_cat".into(),
                            json!({"path": "small.txt"}),
                            Some("id-1".into()),
                        );
                        Ok((
                            String::new(),
                            vec![
                                ToolResult::new(big, json!("x".repeat(10_000))),
                                ToolResult::new(small, json!("ok")),
                            ],
                        ))
                    }),
                    2 => boxed_completion(async {
                        Err(crate::client::catch_error(
                            &json!({"message": "prompt is too long: 250000 tokens > 200000 maximum"}),
                            400,
                        )
                        .unwrap_err())
                    }),
                    _ => {
                        resent = input.tool_calls().clone().map(|t| t.tool_results);
                        boxed_completion(async { Ok(("done".to_string(), vec![])) })
                    }
                }
            }),
            &mut 1,
        )
        .await
        .unwrap();

        assert_eq!(out.text, "done");
        assert_eq!(calls, 3, "the overflow resend spends no attempt");
        let resent = resent.expect("the resend carries the tool round");
        let big = resent[0].output.as_str().unwrap();
        assert!(big.contains("[truncated:"), "{big}");
        assert!(big.chars().count() < 3_000, "{}", big.chars().count());
        assert_eq!(resent[0].call.arguments, json!({"path": "big.txt"}));
        assert_eq!(resent[1].output, json!("ok"));
        assert_eq!(resent[1].call.arguments, json!({"path": "small.txt"}));
    }

    /// The gate opens on the first successful model reply rather than at
    /// the end of the node, so a warm-start map's other items start while
    /// this one is still in its tool rounds.
    #[tokio::test(start_paused = true)]
    async fn run_chat_turns_opens_the_warm_start_gate_after_the_first_reply() {
        use super::super::map::{wait_for_warm_gate, warm_gate, with_warm_gate};

        let (gate, waiters) = warm_gate();
        let started = tokio::time::Instant::now();
        let waiter = tokio::spawn(async move {
            wait_for_warm_gate(waiters).await;
            started.elapsed()
        });
        let node = node_with(None);
        let mut ctx = plain_ctx();
        let abort = create_abort_signal();
        let mut calls = 0u32;

        with_warm_gate(
            Some(gate),
            run_chat_turns(
                "node",
                &node,
                "user".into(),
                &mut ctx,
                &abort,
                &mut completion_runner(|_input, _ctx, _abort| {
                    calls += 1;
                    let first = calls == 1;
                    boxed_completion(async move {
                        if first {
                            tokio::time::sleep(Duration::from_secs(5)).await;
                            Ok((String::new(), one_tool_round()))
                        } else {
                            tokio::time::sleep(Duration::from_secs(10)).await;
                            Ok(("done".to_string(), vec![]))
                        }
                    })
                }),
                &mut 1,
            ),
        )
        .await
        .unwrap();

        assert_eq!(waiter.await.unwrap(), Duration::from_secs(5));
    }

    /// A first call that fails transiently leaves the gate shut, so the
    /// held items wait for the retry that succeeds instead of all starting
    /// into the same rate limit.
    #[tokio::test(start_paused = true)]
    async fn run_chat_turns_keeps_the_warm_start_gate_shut_through_a_failed_first_call() {
        use super::super::map::{warm_gate, with_warm_gate};

        let (gate, waiters) = warm_gate();
        let mut node = node_with(None);
        node.max_attempts = 2;
        let mut ctx = plain_ctx();
        let abort = create_abort_signal();
        let mut open_at_call = Vec::new();

        with_warm_gate(
            Some(gate),
            run_chat_turns(
                "node",
                &node,
                "user".into(),
                &mut ctx,
                &abort,
                &mut completion_runner(|_input, _ctx, _abort| {
                    open_at_call.push(*waiters.borrow());
                    if open_at_call.len() == 1 {
                        boxed_completion(async { Err(rate_limited()) })
                    } else {
                        boxed_completion(async { Ok(("done".to_string(), vec![])) })
                    }
                }),
                &mut 1,
            ),
        )
        .await
        .unwrap();

        assert_eq!(open_at_call, [false, false]);
        assert!(*waiters.borrow(), "the successful retry opens the gate");
    }

    /// The TTL and history flag every request of a node's conversation asks
    /// for: its opening input, its tool-result follow-ups and its guardrail
    /// reminders.
    async fn prompt_cache_ttls_of_every_turn(node: &LlmNode) -> Vec<(Option<String>, bool)> {
        use crate::function::ToolCall;

        let mut ctx = plain_ctx();
        ctx.in_graph_llm_node = true;
        let _job_abort = register_sleeping_job(&mut ctx, "job_1");
        let abort = create_abort_signal();
        let mut ttls: Vec<(Option<String>, bool)> = Vec::new();

        run_chat_turns(
            "node",
            node,
            "user".into(),
            &mut ctx,
            &abort,
            &mut completion_runner(|input, _ctx, _abort| {
                let data = input
                    .prepare_completion_data(input.role().model(), false)
                    .unwrap();
                ttls.push((data.prompt_cache_ttl, data.history_uses_default_ttl));
                if ttls.len() == 1 {
                    boxed_completion(async {
                        let call = ToolCall::new("t".into(), json!({}), Some("id-0".into()));
                        Ok((String::new(), vec![ToolResult::new(call, json!("ok"))]))
                    })
                } else {
                    boxed_completion(async { Ok(("done".to_string(), vec![])) })
                }
            }),
            &mut 1,
        )
        .await
        .unwrap();

        assert!(
            ttls.len() >= 3,
            "expected a tool round and a reminder: {ttls:?}"
        );
        ttls
    }

    #[tokio::test]
    async fn run_chat_turns_requests_the_default_prompt_cache_ttl_on_every_turn() {
        let ttls = prompt_cache_ttls_of_every_turn(&node_with(None)).await;
        assert!(ttls.iter().all(|ttl| *ttl == (None, false)), "{ttls:?}");
    }

    #[tokio::test]
    async fn run_chat_turns_requests_the_node_prompt_cache_ttl_on_every_turn() {
        let mut node = node_with(None);
        node.prompt_cache_ttl = Some("1h".into());
        let ttls = prompt_cache_ttls_of_every_turn(&node).await;
        assert!(
            ttls.iter()
                .all(|ttl| *ttl == (Some("1h".to_string()), false)),
            "{ttls:?}"
        );
    }

    #[tokio::test]
    async fn run_chat_turns_keeps_history_breakpoints_at_the_default_ttl_on_every_turn() {
        let mut node = node_with(None);
        node.prompt_cache_ttl = Some("1h".into());
        node.prompt_cache_history_ttl = Some("5m".into());
        let ttls = prompt_cache_ttls_of_every_turn(&node).await;
        assert!(
            ttls.iter()
                .all(|ttl| *ttl == (Some("1h".to_string()), true)),
            "{ttls:?}"
        );
    }

    /// Both warns the fix adds name the node, so an operator reading the
    /// log of a multi-node graph can tell which node (e.g. the librarian's
    /// `synthesize`) hit the blip: one per empty turn, one per retried
    /// attempt, and the exhausted attempt carries no retry warn.
    #[tokio::test(start_paused = true)]
    async fn usage_probe_empty_completion_warns_name_the_node_id() {
        use crate::testing::{install_log_collector, warn_snapshot};

        install_log_collector();
        let node_id = "synthesize_probe_a5";
        let mut node = node_with(None);
        node.max_attempts = 3;
        let mut ctx = plain_ctx();
        let abort = create_abort_signal();
        let mut attempts = 0u32;

        let err = run_with_retries(
            node_id,
            &node,
            "user".into(),
            &mut ctx,
            &abort,
            &mut completion_runner(|_input, _ctx, _abort| {
                attempts += 1;
                boxed_completion(async { Ok((String::new(), vec![])) })
            }),
        )
        .await
        .expect_err("empty on every attempt");
        assert_eq!(attempts, 3);
        assert!(
            format!("{err:#}")
                .contains("empty completion: model returned no text and no tool calls"),
            "{err:#}"
        );

        let warns: Vec<String> = warn_snapshot()
            .into_iter()
            .filter(|m| m.contains(node_id))
            .collect();
        let empty_turn: Vec<&String> = warns
            .iter()
            .filter(|m| m.contains("returned an empty completion"))
            .collect();
        assert_eq!(
            empty_turn.len(),
            3,
            "one empty-turn warn per attempt: {warns:?}"
        );
        for w in &empty_turn {
            assert!(w.starts_with(&format!("llm node '{node_id}' ")), "{w}");
        }
        let retry: Vec<&String> = warns.iter().filter(|m| m.contains("retrying")).collect();
        assert_eq!(
            retry.len(),
            2,
            "one retry warn per retried attempt, none for the last: {warns:?}"
        );
        for (i, w) in retry.iter().enumerate() {
            let attempt = i + 1;
            assert!(
                w.contains(&format!(
                    "llm node '{node_id}' attempt {attempt} failed (transient): empty completion"
                )),
                "{w}"
            );
        }
    }

    /// `max_attempts: 1` (the default a graph gets without the orchestrator's
    /// `max_attempts: 2`) surfaces the empty completion as the node error
    /// with no retry at all; the retry warn is never emitted.
    #[tokio::test]
    async fn usage_probe_empty_completion_with_a_single_attempt_fails_without_retrying() {
        use crate::testing::{install_log_collector, warn_snapshot};

        install_log_collector();
        let node_id = "single_attempt_probe";
        let node = node_with(None);
        assert_eq!(node.max_attempts, 1, "fixture must use the graph default");
        let mut ctx = plain_ctx();
        let abort = create_abort_signal();
        let mut attempts = 0u32;

        let err = run_with_retries(
            node_id,
            &node,
            "user".into(),
            &mut ctx,
            &abort,
            &mut completion_runner(|_input, _ctx, _abort| {
                attempts += 1;
                boxed_completion(async { Ok((String::new(), vec![])) })
            }),
        )
        .await
        .expect_err("a single empty attempt is still a failure");
        assert_eq!(attempts, 1);
        assert!(is_transient_error(&err));
        assert!(
            !warn_snapshot()
                .iter()
                .any(|m| m.contains(node_id) && m.contains("retrying")),
            "no retry warn when there is no attempt left"
        );
    }

    /// Spec-literal boundary: the bail condition is text-empty AND no tool
    /// round AND nothing accumulated. A first turn that ran tools with no
    /// text leaves `accumulated` empty, so a following empty turn is also
    /// classed as an empty completion (and retried), even though the attempt
    /// did issue tool calls.
    #[tokio::test(start_paused = true)]
    async fn usage_probe_tool_round_without_text_then_empty_turn_is_an_empty_completion() {
        use crate::function::ToolCall;

        let mut node = node_with(None);
        node.max_attempts = 2;
        let mut ctx = plain_ctx();
        let abort = create_abort_signal();
        let mut attempts = 0u32;
        let mut turns = 0u32;

        let out = run_with_retries(
            "node",
            &node,
            "user".into(),
            &mut ctx,
            &abort,
            &mut completion_runner(|_input, _ctx, _abort| {
                turns += 1;
                match turns {
                    1 => boxed_completion(async {
                        let call = ToolCall::new("t".into(), json!({}), Some("id-0".into()));
                        Ok((String::new(), vec![ToolResult::new(call, json!("ok"))]))
                    }),
                    2 => boxed_completion(async { Ok((String::new(), vec![])) }),
                    _ => {
                        attempts += 1;
                        boxed_completion(async { Ok(("second attempt".to_string(), vec![])) })
                    }
                }
            }),
        )
        .await
        .unwrap();

        assert_eq!(out.text, "second attempt");
        assert_eq!(
            turns, 3,
            "tool turn + empty turn (attempt 1), then attempt 2"
        );
        assert_eq!(attempts, 1);
    }

    /// The production runner builds the client before running the
    /// before-hook, so a request that never leaves records no live
    /// `last_message`.
    #[tokio::test]
    async fn default_completion_runner_leaves_no_last_message_when_create_client_fails() {
        let mut ctx = plain_ctx();
        let input = Input::from_str(&ctx, "hi", None).unwrap();
        let mut runner = default_completion_runner();

        let err = runner(&input, &mut ctx, create_abort_signal())
            .await
            .expect_err("the test AppState has no model to build a client for");

        assert!(
            format!("{err:#}").contains("Invalid model"),
            "expected create_client to fail, got: {err:#}"
        );
        assert!(ctx.last_message.is_none());
    }

    /// A call that observes the abort but still returns text must not be
    /// treated as a completed turn; the loop discards it and fails.
    #[tokio::test]
    async fn run_chat_turns_discards_output_from_a_call_aborted_midway() {
        let node = node_with(None);
        let mut ctx = plain_ctx();
        let abort = create_abort_signal();

        let err = run_chat_turns(
            "node",
            &node,
            "user".into(),
            &mut ctx,
            &abort,
            &mut completion_runner(|_input, _ctx, abort| {
                boxed_completion(async move {
                    abort.set_ctrlc();
                    Ok(("partial".to_string(), vec![]))
                })
            }),
            &mut 1,
        )
        .await
        .expect_err("partial output from an aborted call is not a success");

        assert_eq!(err.to_string(), "llm node aborted");
    }

    /// The turn-top abort check runs before any client is created, so an
    /// already-aborted graph never issues a model call and the node fails
    /// with the abort reason rather than a connection error.
    #[tokio::test]
    async fn run_chat_turns_bails_before_first_call_when_aborted() {
        let node = node_with(None);
        let mut state = manager_with(&[]);
        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        ctx.agent = Some(Agent::test_new(AgentConfig::default()));
        let abort = create_abort_signal();
        abort.set_ctrlc();

        let err = LlmNodeExecutor::execute("think", &node, &mut state, &mut ctx, &abort)
            .await
            .expect_err("a pre-set abort must fail the node");

        let chain = format!("{err:#}");
        assert!(
            chain.contains(
                "LLM node failed and no fallback declared: LLM call failed: llm node aborted"
            ),
            "{chain}"
        );
        assert_eq!(
            state.state().get(OUTPUT_KEY),
            None,
            "no output is recorded for an aborted node without state_updates"
        );
    }

    /// The fault text written through state_updates must carry the full
    /// anyhow chain, not just the outermost context, so downstream fault
    /// scripts can surface the root cause.
    #[tokio::test]
    async fn failure_text_in_state_updates_carries_full_error_chain() {
        let mut u = HashMap::new();
        u.insert("captured".into(), "{{output}}".into());
        let mut node = node_with(Some(u));
        node.prompt = "{{nope}}".into();
        node.fallback = Some("fb".into());
        let mut state = manager_with(&[]);
        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        ctx.agent = Some(Agent::test_new(AgentConfig::default()));
        let abort = create_abort_signal();

        let inner = state
            .interpolate(&node.prompt)
            .context("Failed to interpolate llm node prompt")
            .expect_err("missing reference must fail interpolation");
        assert_ne!(
            format!("{inner:#}"),
            format!("{inner}"),
            "the chosen error must have more than one level of context"
        );

        let outcome = LlmNodeExecutor::execute("think", &node, &mut state, &mut ctx, &abort)
            .await
            .expect("a declared fallback turns the failure into a route");

        assert_eq!(outcome, LlmExecutionOutcome::FellBack("fb".into()));
        let captured = state
            .state()
            .get("captured")
            .and_then(Value::as_str)
            .expect("captured failure text is a string")
            .to_string();
        assert!(captured.starts_with("LLM node failed: "), "{captured}");
        assert!(
            captured.contains(
                "Failed to interpolate llm node prompt: Template interpolation failed: 'nope' not found in state"
            ),
            "{captured}"
        );
    }

    /// Without a fallback the node bails, and that bail must wrap the same
    /// full chain the state_updates text carries.
    #[tokio::test]
    async fn bail_without_fallback_carries_full_error_chain() {
        let mut u = HashMap::new();
        u.insert("captured".into(), "{{output}}".into());
        let mut node = node_with(Some(u));
        node.prompt = "{{nope}}".into();
        node.fallback = None;
        let mut state = manager_with(&[]);
        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        ctx.agent = Some(Agent::test_new(AgentConfig::default()));
        let abort = create_abort_signal();

        let err = LlmNodeExecutor::execute("think", &node, &mut state, &mut ctx, &abort)
            .await
            .expect_err("no fallback means the failure bails");

        let chain = format!("{err:#}");
        assert!(
            chain.contains(
                "LLM node failed and no fallback declared: LLM call failed: Failed to interpolate llm node prompt: Template interpolation failed: 'nope' not found in state"
            ),
            "{chain}"
        );
        let captured = state
            .state()
            .get("captured")
            .and_then(Value::as_str)
            .expect("state_updates still run before the bail")
            .to_string();
        assert!(captured.starts_with("LLM node failed: "), "{captured}");
    }

    /// A run that succeeds but yields unparseable output must fault through
    /// the structured-extraction branch with the extractor's full chain, so
    /// fallback scripts can tell "model spoke prose" from "model call failed".
    #[tokio::test]
    async fn structured_extraction_failure_text_carries_full_error_chain() {
        let mut u = HashMap::new();
        u.insert("captured".into(), "{{output}}".into());
        let mut node = node_with_schema(Some(u), json!({"type": "object"}));
        node.fallback = Some("fb".into());
        let mut state = manager_with(&[]);
        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        ctx.agent = Some(Agent::test_new(AgentConfig::default()));

        let outcome = finish(
            &node,
            &mut state,
            &mut ctx,
            Ok(text_only("not json")),
            &create_abort_signal(),
            &mut quiet_transport,
        )
        .await
        .expect("a declared fallback turns the failure into a route");

        assert_eq!(outcome, LlmExecutionOutcome::FellBack("fb".into()));
        let captured = state
            .state()
            .get("captured")
            .and_then(Value::as_str)
            .expect("captured failure text is a string")
            .to_string();
        assert!(
            captured.starts_with("LLM node structured-extraction failed: "),
            "{captured}"
        );
        assert!(
            captured.contains("Structured-output extractor LLM call failed: "),
            "{captured}"
        );
        assert!(captured.contains("Invalid model"), "{captured}");
    }

    /// The extractor runs on the graph abort: an already-aborted graph
    /// never issues the extraction request, and the failure text still
    /// carries the structured-extraction prefix the fallback scripts anchor on.
    #[tokio::test]
    async fn structured_extraction_observes_the_graph_abort() {
        let mut u = HashMap::new();
        u.insert("captured".into(), "{{output}}".into());
        let mut node = node_with_schema(Some(u), json!({"type": "object"}));
        node.fallback = Some("fb".into());
        let mut state = manager_with(&[]);
        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        ctx.agent = Some(Agent::test_new(AgentConfig::default()));
        let abort = create_abort_signal();
        abort.set_ctrlc();

        let outcome = finish(
            &node,
            &mut state,
            &mut ctx,
            Ok(text_only("not json")),
            &abort,
            &mut quiet_transport,
        )
        .await
        .expect("a declared fallback turns the failure into a route");

        assert_eq!(outcome, LlmExecutionOutcome::FellBack("fb".into()));
        let captured = state
            .state()
            .get("captured")
            .and_then(Value::as_str)
            .expect("captured failure text is a string")
            .to_string();
        assert!(
            captured.starts_with("LLM node structured-extraction failed: "),
            "{captured}"
        );
        assert!(captured.contains("Aborted."), "{captured}");
        assert!(!captured.contains("Invalid model"), "{captured}");
    }

    /// Without a fallback the extraction fault bails, wrapping the same
    /// extractor chain the state_updates text carries.
    #[tokio::test]
    async fn structured_extraction_failure_without_fallback_bails_with_full_chain() {
        let mut u = HashMap::new();
        u.insert("captured".into(), "{{output}}".into());
        let mut node = node_with_schema(Some(u), json!({"type": "object"}));
        node.fallback = None;
        let mut state = manager_with(&[]);
        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        ctx.agent = Some(Agent::test_new(AgentConfig::default()));

        let err = finish(
            &node,
            &mut state,
            &mut ctx,
            Ok(text_only("not json")),
            &create_abort_signal(),
            &mut quiet_transport,
        )
        .await
        .expect_err("no fallback means the failure bails");

        let chain = format!("{err:#}");
        assert!(
            chain.contains(
                "LLM node failed and no fallback declared: structured-extraction failed: Structured-output extractor LLM call failed"
            ),
            "{chain}"
        );
        let captured = state
            .state()
            .get("captured")
            .and_then(Value::as_str)
            .expect("state_updates still run before the bail")
            .to_string();
        assert!(
            captured.starts_with("LLM node structured-extraction failed: "),
            "{captured}"
        );
    }

    #[tokio::test]
    async fn node_scope_flag_is_set_during_the_run_and_restored_on_ok() {
        let node = node_with(None);
        let mut state = manager_with(&[]);
        let mut ctx = plain_ctx();
        ctx.agent = Some(Agent::test_new(AgentConfig::default()));
        let abort = create_abort_signal();

        let out = run(
            "n",
            &node,
            &mut state,
            &mut ctx,
            &abort,
            &mut completion_runner(|_input, ctx, _abort| {
                assert!(
                    ctx.in_graph_llm_node,
                    "flag must be set while the node runs"
                );
                boxed_completion(async { Ok(("done".to_string(), vec![])) })
            }),
        )
        .await
        .unwrap();

        assert_eq!(out.text, "done");
        assert!(!ctx.in_graph_llm_node, "flag must not outlive the node");
    }

    #[tokio::test]
    async fn node_scope_flag_restores_prior_value_when_the_run_fails() {
        let node = node_with(None);
        let mut state = manager_with(&[]);
        let mut ctx = plain_ctx();
        ctx.agent = Some(Agent::test_new(AgentConfig::default()));
        ctx.in_graph_llm_node = true;
        let abort = create_abort_signal();

        run(
            "n",
            &node,
            &mut state,
            &mut ctx,
            &abort,
            &mut completion_runner(|_input, _ctx, _abort| {
                boxed_completion(async { Err(anyhow!("boom")) })
            }),
        )
        .await
        .expect_err("the runner failure must surface");

        assert!(
            ctx.in_graph_llm_node,
            "a nested run must restore the outer scope's flag"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn skill_loaded_before_the_node_is_in_its_system_prompt_and_one_loaded_during_it_is_a_tool_result()
     {
        let _guard = crate::testing::TestConfigDirGuard::new("llm-node-skills");
        for (name, body) in [
            ("before-node", "BEFORE-NODE-BODY"),
            ("during-node", "DURING-NODE-BODY"),
        ] {
            let skill_file = crate::config::paths::skill_file(name);
            std::fs::create_dir_all(skill_file.parent().unwrap()).unwrap();
            std::fs::write(&skill_file, format!("---\ndescription: D\n---\n{body}\n")).unwrap();
        }
        let node = node_with(None);
        let mut state = manager_with(&[]);
        let mut ctx = plain_ctx();
        ctx.agent = Some(Agent::test_new(AgentConfig::default()));
        ctx.session = Some(crate::config::Session::default());
        ctx.skill_registry
            .insert(crate::config::Skill::load("before-node").unwrap())
            .unwrap();
        let abort = create_abort_signal();
        let mut node_prompt = String::new();

        let out = run(
            "n",
            &node,
            &mut state,
            &mut ctx,
            &abort,
            &mut completion_runner(|input, ctx, _abort| {
                node_prompt = input.role().prompt().to_string();
                boxed_completion(async move {
                    let loaded = crate::function::skill::handle_skill_tool(
                        ctx,
                        "skill__load",
                        &json!({"name": "during-node"}),
                    )
                    .await?;
                    Ok((loaded.to_string(), vec![]))
                })
            }),
        )
        .await
        .unwrap();

        assert!(node_prompt.contains("BEFORE-NODE-BODY"), "{node_prompt}");
        assert!(!node_prompt.contains("DURING-NODE-BODY"), "{node_prompt}");
        assert!(out.text.contains("DURING-NODE-BODY"), "{}", out.text);
    }

    async fn declared_tools_for(node: &LlmNode, ctx: &mut RequestContext) -> HashSet<String> {
        let mut state = manager_with(&[]);
        let abort = create_abort_signal();
        let mut declared = HashSet::new();
        run(
            "n",
            node,
            &mut state,
            ctx,
            &abort,
            &mut completion_runner(|input, _ctx, _abort| {
                declared = input.declared_function_names();
                boxed_completion(async { Ok(("done".to_string(), vec![])) })
            }),
        )
        .await
        .unwrap();
        declared
    }

    #[tokio::test]
    async fn can_spawn_agents_false_hides_spawn_tools_from_the_model_per_node() {
        let mut agent = Agent::test_new(AgentConfig {
            can_spawn_agents: true,
            ..AgentConfig::default()
        });
        agent.functions_mut().append_supervisor_functions();
        agent.functions_mut().append_teammate_functions();
        let mut ctx = plain_ctx();
        ctx.agent = Some(agent);
        let unflagged = node_with(None);
        let mut flagged = node_with(None);
        flagged.can_spawn_agents = Some(false);

        for _ in 0..2 {
            let names = declared_tools_for(&flagged, &mut ctx).await;
            assert!(
                !names.iter().any(|n| is_spawn_tool(n))
                    && names.contains("agent__reply_escalation")
                    && names.contains("agent__send_message"),
                "flagged node sees no spawn tools but keeps escalation and teammate tools, got: {names:?}"
            );

            let names = declared_tools_for(&unflagged, &mut ctx).await;
            assert!(
                names.contains("agent__spawn") && names.contains("agent__send_message"),
                "unflagged node keeps the agent's agent__ tools, got: {names:?}"
            );
        }
    }

    #[tokio::test]
    async fn node_can_spawn_agents_true_cannot_grant_what_the_agent_lacks() {
        let mut agent = Agent::test_new(AgentConfig {
            can_spawn_agents: false,
            ..AgentConfig::default()
        });
        agent.functions_mut().append_teammate_functions();
        let mut ctx = plain_ctx();
        ctx.agent = Some(agent);
        let mut node = node_with(None);
        node.can_spawn_agents = Some(true);

        let names = declared_tools_for(&node, &mut ctx).await;
        assert!(
            !names.iter().any(|n| is_spawn_tool(n)) && names.contains("agent__send_message"),
            "got: {names:?}"
        );
    }

    /// The llm node's inline role detaches its input from the parent
    /// session, so the tool-loop checkpoint never commits node rounds —
    /// including the checkpoint's own User/Assistant pair — into that
    /// session. A role-resolution change that re-attached node inputs
    /// would silently start doing so; this pins the current contract.
    #[tokio::test]
    async fn giant_tool_round_in_llm_node_leaves_parent_session_untouched() {
        use crate::client::ModelData;
        use crate::config::Session;
        use crate::function::ToolCall;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let node = node_with(None);
        let mut ctx = plain_ctx();
        ctx.role = Some(Role::new("llm_node", ""));
        let mut session = Session::default();
        let mut data = ModelData::new("tiny-window");
        data.max_input_tokens = Some(8_000);
        session.set_model(Model::from_config("openai", &[data]).remove(0));
        ctx.session = Some(session);
        let before = ctx.session.as_ref().unwrap().messages().len();
        let abort = create_abort_signal();

        let calls = Arc::new(AtomicUsize::new(0));
        let giant_round = || -> Vec<ToolResult> {
            (0..5)
                .map(|i| {
                    let call = ToolCall::new("t".into(), json!({}), Some(format!("id-{i}")));
                    ToolResult::new(call, json!("x".repeat(2_000)))
                })
                .collect()
        };
        let out = bounded_run(
            "node",
            &node,
            "user".into(),
            &mut ctx,
            &abort,
            &mut completion_runner(move |_input, _ctx, _abort| {
                let first = calls.fetch_add(1, Ordering::SeqCst) == 0;
                boxed_completion(async move {
                    if first {
                        Ok((String::new(), giant_round()))
                    } else {
                        Ok(("done".to_string(), vec![]))
                    }
                })
            }),
        )
        .await
        .unwrap();

        assert_eq!(out.text, "done");
        assert_eq!(ctx.session.as_ref().unwrap().messages().len(), before);

        // Positive control: the same round on an attached input is
        // checkpoint-worthy, so the node path is the only reason nothing
        // was committed.
        ctx.role = None;
        let attached = Input::from_str(&ctx, "user", None)
            .unwrap()
            .merge_tool_results(String::new(), giant_round());
        assert!(attached.with_session());
        let (_, checkpoint) = ctx.maybe_checkpoint_tool_loop(attached).unwrap();
        assert!(checkpoint.is_some());
    }

    fn structured_model() -> Model {
        let mut data = crate::client::ModelData::new("structured");
        data.supports_function_calling = true;
        data.supports_structured_output = true;
        Model::from_config("openai", &[data]).remove(0)
    }

    fn openai_ctx() -> RequestContext {
        let mut app = AppState::test_default();
        app.config = Arc::new(crate::config::AppConfig {
            clients: vec![crate::client::ClientConfig::OpenAIConfig(Default::default())],
            ..crate::config::AppConfig::default()
        });
        RequestContext::new(Arc::new(app), WorkingMode::Cmd)
    }

    fn inline_role_for(node_id: &str, node: &LlmNode, ctx: &RequestContext) -> Role {
        let (regular, mcp) = categorize_tools(node.tools.as_deref());
        build_inline_role(node_id, node, None, &regular, &mcp, ctx).unwrap()
    }

    #[test]
    fn build_inline_role_attaches_a_spec_named_after_the_node_for_every_schema_node() {
        let ctx = plain_ctx();
        let schema = json!({"type": "object", "properties": {"goal": {"type": "string"}}});
        let mut no_tools = node_with_schema(None, schema.clone());
        no_tools.tools = Some(vec![]);
        let mut with_tools = node_with_schema(None, schema.clone());
        with_tools.tools = Some(vec!["fs_cat".into(), "mcp:github".into()]);
        let mut with_skills = node_with_schema(None, schema.clone());
        with_skills.skills_enabled = Some(true);

        for node in [no_tools, with_tools, with_skills] {
            let role = inline_role_for("plan step.1", &node, &ctx);
            let mut plain = node.clone();
            plain.output_schema = None;
            let baseline = inline_role_for("plan step.1", &plain, &ctx);

            assert_eq!(
                role.structured_output(),
                Some(&StructuredOutputSpec {
                    name: "plan_step_1".to_string(),
                    schema: schema.clone(),
                })
            );
            assert!(baseline.structured_output().is_none());
            assert_eq!(role.enabled_tools(), baseline.enabled_tools());
            assert_eq!(role.enabled_mcp_servers(), baseline.enabled_mcp_servers());
        }
    }

    #[test]
    fn build_inline_role_carries_can_spawn_agents() {
        let ctx = plain_ctx();
        for flag in [None, Some(false), Some(true)] {
            let mut node = node_with(None);
            node.can_spawn_agents = flag;

            assert_eq!(inline_role_for("n", &node, &ctx).can_spawn_agents(), flag);
        }
    }

    /// An embedded `__INPUT__` role would fold its template into the first
    /// text part, which is the cached prefix; the node's instructions go to
    /// the system message instead and leave the prefix byte-identical.
    #[test]
    fn inline_role_sends_instructions_as_system_and_keeps_the_prefix_part_intact() {
        use crate::client::MessageRole;

        let ctx = plain_ctx();
        let node = node_with(None);
        let (regular, mcp) = categorize_tools(node.tools.as_deref());
        let role =
            build_inline_role("n", &node, Some("You review."), &regular, &mcp, &ctx).unwrap();
        assert!(!role.is_embedded_prompt());
        let mut input = Input::from_str(&ctx, "item text", Some(role.clone())).unwrap();
        input.set_cached_prefix("shared facts");

        let messages = role.build_messages(&input);

        assert_eq!(messages[0].role, MessageRole::System);
        let user = messages.last().unwrap();
        assert_eq!(user.role, MessageRole::User);
        assert_eq!(
            serde_json::to_value(&user.content).unwrap(),
            json!([
                {"type": "text", "text": "shared facts"},
                {"type": "text", "text": "item text"},
            ])
        );
    }

    #[test]
    fn node_without_output_schema_sends_the_same_request_as_a_bare_tool_free_role() {
        let ctx = plain_ctx();
        let node = node_with(None);
        let model = structured_model();

        let role = inline_role_for("plain", &node, &ctx);
        let input = Input::from_str(&ctx, "user", Some(role)).unwrap();
        let data = input.prepare_completion_data(&model, false).unwrap();
        let baseline = input
            .without_structured_output()
            .prepare_completion_data(&model, false)
            .unwrap();
        let mut bare_role = Role::new("llm_node", "");
        bare_role.set_model(ctx.current_model().clone());
        bare_role.set_enabled_tools(Some(vec![]));
        bare_role.set_enabled_mcp_servers(Some(vec![]));
        let bare = Input::from_str(&ctx, "user", Some(bare_role))
            .unwrap()
            .prepare_completion_data(&model, false)
            .unwrap();

        assert!(input.role().structured_output().is_none());
        assert!(data.structured_output.is_none());
        assert_eq!(format!("{data:?}"), format!("{baseline:?}"));
        assert_eq!(format!("{data:?}"), format!("{bare:?}"));
    }

    /// Runs a schema node and returns, for each call, the system and user
    /// message texts the request carried and the spec on its role.
    async fn hint_and_spec_per_call(
        node: &LlmNode,
    ) -> Vec<(Vec<String>, Vec<String>, Option<StructuredOutputSpec>)> {
        let mut state = manager_with(&[]);
        let mut ctx = plain_ctx();
        ctx.agent = Some(Agent::test_new(AgentConfig::default()));
        let abort = create_abort_signal();
        let mut calls = Vec::new();

        run(
            "decide",
            node,
            &mut state,
            &mut ctx,
            &abort,
            &mut completion_runner(|input, _ctx, _abort| {
                let messages = input.build_messages().unwrap();
                let texts = |system: bool| {
                    messages
                        .iter()
                        .filter(|m| m.role.is_system() == system)
                        .map(|m| m.content.to_text())
                        .collect::<Vec<_>>()
                };
                calls.push((
                    texts(true),
                    texts(false),
                    input.role().structured_output().cloned(),
                ));
                boxed_completion(async { Ok((r#"{"done": true}"#.to_string(), vec![])) })
            }),
        )
        .await
        .unwrap();
        calls
    }

    #[tokio::test]
    async fn schema_hint_goes_into_instructions_alongside_native_format() {
        let schema = json!({"type": "object", "properties": {"done": {"type": "boolean"}}});
        let node = node_with_schema(None, schema.clone());
        let hint = format_schema_hint(&schema);

        let calls = hint_and_spec_per_call(&node).await;

        let [(system, user, spec)] = calls.as_slice() else {
            panic!("expected one call, got {calls:?}");
        };
        assert!(system.iter().any(|s| s.contains(&hint)), "{system:?}");
        assert!(!user.iter().any(|s| s.contains(&hint)), "{user:?}");
        assert_eq!(
            spec.as_ref(),
            Some(&StructuredOutputSpec {
                name: "decide".to_string(),
                schema,
            })
        );
    }

    #[tokio::test]
    async fn schema_hint_goes_into_user_prompt_alongside_native_format() {
        let schema = json!({"type": "object", "properties": {"done": {"type": "boolean"}}});
        let mut node = node_with_schema(None, schema.clone());
        node.instructions = None;
        let hint = format_schema_hint(&schema);

        let calls = hint_and_spec_per_call(&node).await;

        let [(system, user, spec)] = calls.as_slice() else {
            panic!("expected one call, got {calls:?}");
        };
        assert!(!system.iter().any(|s| s.contains(&hint)), "{system:?}");
        assert!(user.iter().any(|s| s.contains(&hint)), "{user:?}");
        assert_eq!(
            spec.as_ref(),
            Some(&StructuredOutputSpec {
                name: "decide".to_string(),
                schema,
            })
        );
    }

    /// A `tools: []` node under an agent still declares the agent's
    /// teammate functions; the native format must leave them alone.
    #[tokio::test]
    #[serial_test::serial]
    async fn schema_node_under_a_teammate_agent_keeps_its_functions() {
        use crate::testing::TestConfigDirGuard;

        let _guard = TestConfigDirGuard::new("llm-structured");
        let name = format!(
            "llm_structured_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let agent_dir = crate::config::paths::agent_data_dir(&name);
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::write(
            agent_dir.join("graph.yaml"),
            format!(
                "name: {name}\nstart: done\nnodes:\n  done:\n    type: end\n    output: done\n"
            ),
        )
        .unwrap();
        let mut ctx = plain_ctx();
        let app = ctx.app.config.clone();
        ctx.use_agent(&app, &name, None, create_abort_signal())
            .await
            .unwrap();
        let mut node = node_with_schema(None, json!({"type": "object"}));
        node.tools = Some(vec![]);
        let model = structured_model();

        let role = inline_role_for("decide", &node, &ctx);
        let input = Input::from_str(&ctx, "user", Some(role)).unwrap();
        let data = input.prepare_completion_data(&model, false).unwrap();
        let baseline = input
            .without_structured_output()
            .prepare_completion_data(&model, false)
            .unwrap();

        assert_eq!(
            data.structured_output.map(|spec| spec.name),
            Some("decide".to_string())
        );
        let functions = data.functions.unwrap_or_default();
        assert!(
            functions.iter().any(|f| f.name.starts_with("agent__")),
            "{:?}",
            functions.iter().map(|f| &f.name).collect::<Vec<_>>()
        );
        assert_eq!(
            format!("{functions:?}"),
            format!("{:?}", baseline.functions.unwrap_or_default())
        );
    }

    /// Under an engaged graph agent an llm node answers with its own
    /// `model:` when it has one, else with the graph's top-level `model:`,
    /// never the config default.
    #[tokio::test]
    #[serial_test::serial]
    async fn llm_node_resolves_its_own_model_then_the_graphs_model() {
        use crate::testing::TestConfigDirGuard;

        let _guard = TestConfigDirGuard::new("llm-model");
        let name = format!(
            "llm_model_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let agent_dir = crate::config::paths::agent_data_dir(&name);
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::write(
            agent_dir.join("graph.yaml"),
            format!(
                "name: {name}\nmodel: test-seeded:graph-top\nstart: done\nnodes:\n  done:\n    type: end\n    output: done\n"
            ),
        )
        .unwrap();
        let mut ctx = plain_ctx();
        assert_ne!(ctx.model.id(), "test-seeded:graph-top");
        let app = ctx.app.config.clone();
        ctx.use_agent(&app, &name, None, create_abort_signal())
            .await
            .unwrap();
        assert_eq!(ctx.current_model().id(), "test-seeded:graph-top");

        let inherited = inline_role_for("plan", &node_with(None), &ctx);
        assert_eq!(inherited.model().id(), "test-seeded:graph-top");

        let mut own = node_with(None);
        own.model = Some("test-seeded:node-own".to_string());
        let role = inline_role_for("plan", &own, &ctx);
        assert_eq!(role.model().id(), "test-seeded:node-own");
    }

    /// Every request of a schema node, tool rounds included, carries the
    /// node's spec, and the client gate and the request gate read the same
    /// model.
    #[tokio::test]
    async fn schema_node_sends_its_spec_on_every_call_of_a_session_backed_run() {
        use crate::config::Session;
        use crate::function::ToolCall;

        let node = node_with_schema(None, json!({"type": "object"}));
        let mut state = manager_with(&[]);
        let mut ctx = openai_ctx();
        ctx.agent = Some(Agent::test_new(AgentConfig::default()));
        let mut session = Session::default();
        session.set_model(structured_model());
        ctx.session = Some(session);
        ctx.native_format.rejected = true;
        let abort = create_abort_signal();
        let mut calls = Vec::new();

        let out = run(
            "summarise",
            &node,
            &mut state,
            &mut ctx,
            &abort,
            &mut completion_runner(|input, ctx, _abort| {
                let client = input.create_client().unwrap();
                let data = input
                    .prepare_completion_data(client.model(), false)
                    .unwrap();
                calls.push((
                    data.structured_output.map(|spec| spec.name),
                    client.model().id() == input.role().model().id(),
                    input.native_structured_output(client.as_ref()),
                    ctx.native_format.rejected,
                ));
                let first = calls.len() == 1;
                boxed_completion(async move {
                    if first {
                        let call = ToolCall::new("t".into(), json!({}), Some("id-0".into()));
                        Ok((String::new(), vec![ToolResult::new(call, json!("ok"))]))
                    } else {
                        Ok((r#"{"done": true}"#.to_string(), vec![]))
                    }
                })
            }),
        )
        .await
        .unwrap();

        assert_eq!(out.text, r#"{"done": true}"#);
        let expected = (
            Some("summarise".to_string()),
            true,
            Some(crate::client::structured_output::SchemaDialect::OpenAiStrict),
            false,
        );
        assert_eq!(calls, vec![expected.clone(), expected]);
    }

    fn done_schema() -> Value {
        json!({
            "type": "object",
            "properties": {"done": {"type": "boolean"}, "note": {"type": "string"}},
            "required": ["done"]
        })
    }

    /// An OpenAI ctx whose current model supports the native format, so an
    /// extractor call gets past `create_client` to the transport.
    fn extractor_ctx() -> RequestContext {
        let mut ctx = openai_ctx();
        let mut role = Role::new("parent", "");
        role.set_model(structured_model());
        ctx.role = Some(role);
        ctx
    }

    /// Runs a schema node whose first turn says some prose and calls a tool
    /// and whose second turn answers with JSON, marking that turn native when
    /// `final_dialect` is set; returns the outcome, the final state, the
    /// number of node model calls and the number of extractor calls.
    async fn run_two_turn_schema_node(
        final_dialect: Option<SchemaDialect>,
    ) -> (Result<LlmExecutionOutcome>, StateManager, u32, u32) {
        use crate::function::ToolCall;

        let node = node_with_schema(None, done_schema());
        let mut state = manager_with(&[]);
        let mut ctx = extractor_ctx();
        let mut agent = Agent::test_new(AgentConfig::default());
        agent.set_model(structured_model());
        ctx.agent = Some(agent);
        let abort = create_abort_signal();
        let mut calls = 0u32;
        let mut extractor_calls = 0u32;

        let result = run(
            "decide",
            &node,
            &mut state,
            &mut ctx,
            &abort,
            &mut completion_runner(|_input, ctx, _abort| {
                calls += 1;
                if calls == 1 {
                    ctx.native_format.last_dialect = None;
                    boxed_completion(async {
                        let call = ToolCall::new("t".into(), json!({}), Some("id-0".into()));
                        Ok((
                            "let me check".to_string(),
                            vec![ToolResult::new(call, json!("ok"))],
                        ))
                    })
                } else {
                    ctx.native_format.last_dialect = final_dialect;
                    boxed_completion(async {
                        Ok((r#"{"done": true, "note": null}"#.to_string(), vec![]))
                    })
                }
            }),
        )
        .await;
        let mut transport = transport_call(|_input, _client, _ctx, _abort| {
            extractor_calls += 1;
            boxed_completion(async { Ok((r#"{"done": false}"#.to_string(), vec![])) })
        });
        let outcome = finish(&node, &mut state, &mut ctx, result, &abort, &mut transport).await;
        (outcome, state, calls, extractor_calls)
    }

    #[tokio::test]
    async fn native_final_turn_is_parsed_without_the_extractor() {
        let (outcome, state, calls, extractor_calls) =
            run_two_turn_schema_node(Some(SchemaDialect::OpenAiStrict)).await;

        assert_eq!(outcome.unwrap(), LlmExecutionOutcome::Continue);
        assert_eq!(calls, 2);
        assert_eq!(extractor_calls, 0);
        assert_eq!(state.state().get("done"), Some(&json!(true)));
        assert_eq!(state.state().get("note"), None);
    }

    #[tokio::test]
    async fn native_anthropic_final_turn_is_parsed_and_keeps_its_nulls() {
        let (outcome, state, calls, extractor_calls) =
            run_two_turn_schema_node(Some(SchemaDialect::Anthropic)).await;

        assert_eq!(outcome.unwrap(), LlmExecutionOutcome::Continue);
        assert_eq!(calls, 2);
        assert_eq!(extractor_calls, 0);
        assert_eq!(state.state().get("done"), Some(&json!(true)));
        assert_eq!(state.state().get("note"), Some(&Value::Null));
    }

    #[tokio::test]
    async fn final_turn_without_the_format_extracts_from_the_accumulated_text() {
        let (outcome, state, calls, extractor_calls) = run_two_turn_schema_node(None).await;

        assert_eq!(outcome.unwrap(), LlmExecutionOutcome::Continue);
        assert_eq!(calls, 2);
        assert_eq!(extractor_calls, 1);
        assert_eq!(state.state().get("done"), Some(&json!(false)));
    }

    /// An unparseable native final turn falls back to the accumulated text,
    /// which was not written under the format, so its nulls stay.
    #[tokio::test]
    async fn unparseable_native_final_turn_falls_back_to_the_accumulated_text() {
        let node = node_with_schema(None, done_schema());
        let mut state = manager_with(&[]);
        let mut ctx = extractor_ctx();
        let abort = create_abort_signal();
        let mut extractor_calls = 0u32;
        let mut transport = transport_call(|_input, _client, _ctx, _abort| {
            extractor_calls += 1;
            boxed_completion(async { Ok((r#"{"done": false}"#.to_string(), vec![])) })
        });

        let outcome = finish(
            &node,
            &mut state,
            &mut ctx,
            Ok(ChatLoopOutput {
                text: r#"{"done": true, "note": null}"#.to_string(),
                native_final: Some(("not json".to_string(), SchemaDialect::OpenAiStrict)),
            }),
            &abort,
            &mut transport,
        )
        .await;

        assert_eq!(outcome.unwrap(), LlmExecutionOutcome::Continue);
        assert_eq!(extractor_calls, 0);
        assert_eq!(state.state().get("done"), Some(&json!(true)));
        assert_eq!(state.state().get("note"), Some(&Value::Null));
    }

    /// The native final turn is ignored when the node has no schema.
    #[tokio::test]
    async fn finish_without_a_schema_outputs_the_accumulated_text() {
        let mut u = HashMap::new();
        u.insert("captured".into(), "{{output}}".into());
        let node = node_with(Some(u));
        let mut state = manager_with(&[]);
        let mut ctx = plain_ctx();

        let outcome = finish(
            &node,
            &mut state,
            &mut ctx,
            Ok(ChatLoopOutput {
                text: "prose".to_string(),
                native_final: Some(("{}".to_string(), SchemaDialect::OpenAiStrict)),
            }),
            &create_abort_signal(),
            &mut quiet_transport,
        )
        .await;

        assert_eq!(outcome.unwrap(), LlmExecutionOutcome::Continue);
        assert_eq!(state.state().get("captured"), Some(&json!("prose")));
    }

    #[tokio::test]
    async fn completion_runner_retries_without_the_format_after_a_400() {
        let mut ctx = openai_ctx();
        let mut role = Role::new("r", "");
        role.set_model(structured_model());
        role.set_structured_output(Some(StructuredOutputSpec {
            name: "answer".to_string(),
            schema: json!({"type": "object"}),
        }));
        let input = Input::from_str(&ctx, "hi", Some(role)).unwrap();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = Arc::clone(&seen);
        let mut runner = completion_runner_with(move |input: &Input, _client, _ctx, _abort| {
            let has_spec = input.role().structured_output().is_some();
            recorded.lock().unwrap().push(has_spec);
            boxed_completion(async move {
                if has_spec {
                    Err(Error::new(crate::client::ApiStatusError {
                        status: 400,
                        message: "rejected".to_string(),
                        retry_after: None,
                    }))
                } else {
                    Ok(("ok".to_string(), vec![]))
                }
            })
        });

        let (output, _) = runner(&input, &mut ctx, create_abort_signal())
            .await
            .unwrap();

        assert_eq!(output, "ok");
        assert_eq!(*seen.lock().unwrap(), vec![true, false]);
        assert!(ctx.native_format.rejected);
    }

    /// The before-hook records `last_message`, so taking it in each transport
    /// call shows which calls the hook ran before.
    #[tokio::test]
    async fn completion_runner_runs_the_before_hook_once_across_the_format_retry() {
        let mut ctx = openai_ctx();
        let mut role = Role::new("r", "");
        role.set_model(structured_model());
        role.set_structured_output(Some(StructuredOutputSpec {
            name: "answer".to_string(),
            schema: json!({"type": "object"}),
        }));
        let input = Input::from_str(&ctx, "hi", Some(role)).unwrap();
        let hook_ran = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = Arc::clone(&hook_ran);
        let mut runner = completion_runner_with(move |input: &Input, _client, ctx, _abort| {
            recorded
                .lock()
                .unwrap()
                .push(ctx.last_message.take().is_some());
            let has_spec = input.role().structured_output().is_some();
            boxed_completion(async move {
                if has_spec {
                    Err(Error::new(crate::client::ApiStatusError {
                        status: 400,
                        message: "rejected".to_string(),
                        retry_after: None,
                    }))
                } else {
                    Ok(("ok".to_string(), vec![]))
                }
            })
        });

        let (output, _) = runner(&input, &mut ctx, create_abort_signal())
            .await
            .unwrap();

        assert_eq!(output, "ok");
        assert_eq!(*hook_ran.lock().unwrap(), vec![true, false]);
        assert!(ctx.native_format.rejected);
    }

    #[tokio::test]
    async fn completion_runner_skips_the_before_hook_and_transport_when_create_client_fails() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let mut ctx = plain_ctx();
        let input = Input::from_str(&ctx, "hi", None).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&calls);
        let mut runner = completion_runner_with(move |_input: &Input, _client, _ctx, _abort| {
            counted.fetch_add(1, Ordering::SeqCst);
            boxed_completion(async { Ok(("unreachable".to_string(), vec![])) })
        });

        let err = runner(&input, &mut ctx, create_abort_signal())
            .await
            .expect_err("the test AppState has no model to build a client for");

        assert!(
            format!("{err:#}").contains("Invalid model"),
            "expected create_client to fail, got: {err:#}"
        );
        assert!(ctx.last_message.is_none());
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }
}
