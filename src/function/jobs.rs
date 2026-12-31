use super::agents::{self, AGENT_FUNCTION_PREFIX};
use super::memory::MEMORY_FUNCTION_PREFIX;
use super::mesh::is_mesh_tool;
use super::prompt_channel::{Attachment, LineAssembler, Routed, Router, ToolPrompter};
use super::rag_query::RAG_FUNCTION_PREFIX;
use super::skill::SKILL_FUNCTION_PREFIX;
use super::todo::TODO_FUNCTION_PREFIX;
use super::user_interaction::USER_FUNCTION_PREFIX;
use super::{
    FunctionDeclaration, JsonSchema, PATH_SEP, mcp_error_display, render_tool_result, timeout_hint,
};
use crate::config::{
    Agent, McpRuntime, RequestContext, UiKind, effective_max_concurrent_jobs, jobs_enabled,
};
use crate::events::{self, Event, Origin};
use crate::graph;
use crate::hooks::{self, HookEvent, ResolvedHook};
use crate::mcp::{
    MCP_DESCRIBE_META_FUNCTION_NAME_PREFIX, MCP_INVOKE_META_FUNCTION_NAME_PREFIX,
    MCP_PROMPT_META_FUNCTION_NAME_PREFIX, MCP_READ_META_FUNCTION_NAME_PREFIX,
    MCP_SEARCH_META_FUNCTION_NAME_PREFIX,
};
use crate::supervisor::notification::job_notification;
use crate::supervisor::{JobHandle, JobResult, JobState, JobStatus, Supervisor, TaskKind};
use crate::tui::job_kill_grace;
use crate::utils::fs::TempFileGuard;
use crate::utils::{
    create_abort_signal, latch_user_interrupt, muted_warning_text, temp_file, wait_abort_signal,
    wait_user_interrupt,
};

use anyhow::{Context, Result, anyhow, bail};
use indexmap::IndexMap;
use parking_lot::{Mutex, RwLock};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use std::{env, fs};
use tokio::io::AsyncReadExt;
use tokio::time;
use uuid::Uuid;

pub const JOB_FUNCTION_PREFIX: &str = "job__";

pub const DEFAULT_MAX_CONCURRENT_JOBS: usize = 5;

const JOB_RESULT_TAIL_CAP_CHARS: usize = 50_000;

pub(crate) const JOB_KILL_GRACE: Duration = Duration::from_secs(5);

const JOB_PUMP_DRAIN_GRACE: Duration = Duration::from_secs(2);

const JOB_FILE_TAIL_POLL: Duration = Duration::from_millis(300);

pub fn is_agent_task(supervisor: Option<&Arc<RwLock<Supervisor>>>, id: &str) -> bool {
    id.starts_with("agent_")
        || id.starts_with("graph_agent_")
        || supervisor.is_some_and(|sup| sup.read().has_agent(id))
}

struct JobHookSnapshot {
    completed: Vec<ResolvedHook>,
    failed: Vec<ResolvedHook>,
    session_name: Option<String>,
    agent_name: Option<String>,
    job_id: String,
    tool: String,
    origin: Origin,
}

impl JobHookSnapshot {
    fn resolve(ctx: &RequestContext, job_id: &str, tool: &str) -> Self {
        Self {
            completed: ctx.resolved_hooks(HookEvent::JobCompleted),
            failed: ctx.resolved_hooks(HookEvent::JobFailed),
            session_name: ctx
                .session
                .as_ref()
                .map(|session| session.name().to_string()),
            agent_name: ctx.agent.as_ref().map(|agent| agent.name().to_string()),
            job_id: job_id.to_string(),
            tool: tool.to_string(),
            origin: Origin::from(ctx),
        }
    }

    /// Fires `job.completed` or `job.failed`. The event name and timestamp
    /// are computed when this runs, so they reflect the actual outcome
    /// rather than the moment the snapshot was taken.
    fn fire_terminal(self, success: bool, error: Option<String>) {
        let resolved = if success { self.completed } else { self.failed };
        hooks::emit_resolved(
            Event::JobFinished {
                origin: self.origin,
                job_id: self.job_id,
                tool: self.tool,
                ok: success,
                error,
            },
            resolved,
            self.session_name.as_deref(),
            self.agent_name.as_deref(),
        );
    }
}

fn fire_job_started(ctx: &RequestContext, job_id: &str, tool: &str) {
    hooks::emit(
        ctx,
        Event::JobStarted {
            origin: Origin::from(ctx),
            job_id: job_id.to_string(),
            tool: tool.to_string(),
        },
    );
}

pub struct RingBuf {
    buf: Vec<u8>,
    capacity: usize,
    write_pos: usize,
    total_written: u64,
}

impl RingBuf {
    pub fn new(capacity: usize) -> Self {
        Self {
            buf: Vec::new(),
            capacity,
            write_pos: 0,
            total_written: 0,
        }
    }

    pub fn push(&mut self, bytes: &[u8]) {
        self.total_written += bytes.len() as u64;
        if self.capacity == 0 {
            return;
        }

        let src = if bytes.len() > self.capacity {
            &bytes[bytes.len() - self.capacity..]
        } else {
            bytes
        };

        for &byte in src {
            if self.buf.len() < self.capacity {
                self.buf.push(byte);
            } else {
                self.buf[self.write_pos] = byte;
            }

            self.write_pos = (self.write_pos + 1) % self.capacity;
        }
    }

    pub fn total_written(&self) -> u64 {
        self.total_written
    }

    pub fn tail(&self) -> Vec<u8> {
        if self.buf.len() < self.capacity {
            return self.buf.clone();
        }

        let mut out = Vec::with_capacity(self.capacity);
        out.extend_from_slice(&self.buf[self.write_pos..]);
        out.extend_from_slice(&self.buf[..self.write_pos]);
        out
    }
}

impl Default for RingBuf {
    fn default() -> Self {
        Self::new(64 * 1024)
    }
}

/// Everything a detached process job needs, frozen at `job__start`: config,
/// env, and PATH changes made afterwards do not affect a running job.
pub struct JobEnvSnapshot {
    cmd_name: String,
    display_name: String,
    cmd_args: Vec<String>,
    bin_dirs: Vec<PathBuf>,
    envs: HashMap<String, String>,
    env_clear: bool,
    output_file: PathBuf,
    timeout_secs: u64,
    prompt: Attachment,
    job_id: String,
}

/// The complete context an MCP job task owns. The runtime holds ONLY the
/// validated server's handle, so the detached task cannot reach any other
/// server even by bug.
pub struct JobCtx {
    mcp_runtime: McpRuntime,
    current_depth: usize,
}

pub fn job_function_declarations() -> Vec<FunctionDeclaration> {
    vec![
        FunctionDeclaration {
            name: format!("{JOB_FUNCTION_PREFIX}start"),
            description: "Run a tool call as a background job and return immediately with a job id, so you can \
                          keep working while it runs. `arguments` is the same object the tool takes when called \
                          directly. Backgroundable tools: external command tools (e.g. execute_command) and \
                          `mcp_invoke_*` calls; built-in `agent__`/`job__`/`user__`/`todo__`/`memory__`/`skill__` \
                          tools cannot be backgrounded. The job runs against a snapshot of the current config and \
                          environment; later changes do not affect it. Process jobs honor the tool timeout \
                          (`tool_timeout` config / COYOTE_TOOL_TIMEOUT env var); MCP jobs have NO timeout — cancel \
                          a hung one with `job__cancel`. Jobs do not survive coyote \
                          exiting. In graph LLM nodes, jobs are node-local: collect or cancel every job you start \
                          before the node ends — leftovers are cancelled at node exit.".to_string(),
            parameters: JsonSchema {
                type_value: Some("object".to_string()),
                properties: Some(IndexMap::from([
                    (
                        "tool".to_string(),
                        JsonSchema {
                            type_value: Some("string".to_string()),
                            description: Some("Name of the tool to run in the background, exactly as it appears in your tool catalog".into()),
                            ..Default::default()
                        },
                    ),
                    (
                        "arguments".to_string(),
                        JsonSchema {
                            type_value: Some("object".to_string()),
                            description: Some("The arguments object the tool takes when called directly".into()),
                            ..Default::default()
                        },
                    ),
                ])),
                required: Some(vec!["tool".to_string()]),
                ..Default::default()
            },
            agent: false,
        },
        FunctionDeclaration {
            name: format!("{JOB_FUNCTION_PREFIX}check"),
            description: "Non-blocking status probe for a background job. Returns status, elapsed time, and a tail \
                          of the output captured so far; it NEVER consumes the result — use `job__collect` for \
                          that. Call sparingly: if repeated checks show no change, do other work instead — you \
                          will be notified when the job completes. `output_bytes_captured` reports the total \
                          output size so far — use it to decide how to collect (`tail_lines`, `full_result`, or \
                          having the command write to a file).".to_string(),
            parameters: JsonSchema {
                type_value: Some("object".to_string()),
                properties: Some(IndexMap::from([(
                    "id".to_string(),
                    JsonSchema {
                        type_value: Some("string".to_string()),
                        description: Some("The job ID returned by job__start".into()),
                        ..Default::default()
                    },
                )])),
                required: Some(vec!["id".to_string()]),
                ..Default::default()
            },
            agent: false,
        },
        FunctionDeclaration {
            name: format!("{JOB_FUNCTION_PREFIX}collect"),
            description: "Block until the named background job finishes, then return its result and remove the \
                          job. The result keeps the LAST 50,000 chars by default (failures land at the tail of \
                          build logs); pass `tail_lines` to keep only the last N lines instead, or \
                          `full_result: true` to skip the cap entirely (the session-wide tool-output limit still \
                          applies). Collecting is consume-once — decide first via `job__check`'s \
                          `output_bytes_captured`. For very large outputs, prefer having the command write to a \
                          file and paging it with `fs_read`. When several jobs are running and you want whichever \
                          finishes first, call `job__wait` instead, then collect the ids it reports.".to_string(),
            parameters: JsonSchema {
                type_value: Some("object".to_string()),
                properties: Some(IndexMap::from([
                    (
                        "id".to_string(),
                        JsonSchema {
                            type_value: Some("string".to_string()),
                            description: Some("The job ID returned by job__start".into()),
                            ..Default::default()
                        },
                    ),
                    (
                        "tail_lines".to_string(),
                        JsonSchema {
                            type_value: Some("number".to_string()),
                            description: Some("Keep only the last N lines of the result".into()),
                            ..Default::default()
                        },
                    ),
                    (
                        "full_result".to_string(),
                        JsonSchema {
                            type_value: Some("boolean".to_string()),
                            description: Some("Return the complete result, skipping the default 50,000-char tail cap (default: false)".into()),
                            ..Default::default()
                        },
                    ),
                ])),
                required: Some(vec!["id".to_string()]),
                ..Default::default()
            },
            agent: false,
        },
        FunctionDeclaration {
            name: format!("{JOB_FUNCTION_PREFIX}wait"),
            description: "Block until ANY of the given jobs (default: every job you started) finishes, \
                          or until `timeout_secs` elapses. Returns immediately if one is already finished. Does \
                          NOT return or consume results: it lists the finished ids, each with the exact collect \
                          command in `next_action`. Call it alone in a batch, then collect the reported ids. It \
                          does not reclaim anything: you must still collect or cancel every job before ending \
                          your turn. On a timeout, wait again or do other work.".to_string(),
            parameters: JsonSchema {
                type_value: Some("object".to_string()),
                properties: Some(IndexMap::from([
                    (
                        "ids".to_string(),
                        JsonSchema {
                            type_value: Some("array".to_string()),
                            description: Some("Job ids to watch. Omit or pass an empty list to watch every \
                                               job you started".into()),
                            items: Some(Box::new(JsonSchema {
                                type_value: Some("string".to_string()),
                                ..Default::default()
                            })),
                            ..Default::default()
                        },
                    ),
                    (
                        "timeout_secs".to_string(),
                        JsonSchema {
                            type_value: Some("number".to_string()),
                            description: Some("Stop waiting after this many seconds even if nothing finished \
                                               (default: no timeout)".into()),
                            ..Default::default()
                        },
                    ),
                ])),
                ..Default::default()
            },
            agent: false,
        },
        FunctionDeclaration {
            name: format!("{JOB_FUNCTION_PREFIX}cancel"),
            description: format!(
                "Cancel a background job: kills its process (SIGTERM, then SIGKILL after a {:?} grace) and \
                 discards the handle. Returns any partial output captured so far. The id cannot be used \
                 afterwards.",
                job_kill_grace()
            ),
            parameters: JsonSchema {
                type_value: Some("object".to_string()),
                properties: Some(IndexMap::from([(
                    "id".to_string(),
                    JsonSchema {
                        type_value: Some("string".to_string()),
                        description: Some("The job ID returned by job__start".into()),
                        ..Default::default()
                    },
                )])),
                required: Some(vec!["id".to_string()]),
                ..Default::default()
            },
            agent: false,
        },
        FunctionDeclaration {
            name: format!("{JOB_FUNCTION_PREFIX}list"),
            description: "List all background jobs you have started that are still registered, with status, \
                          elapsed time, and bytes of output captured.".to_string(),
            parameters: JsonSchema {
                type_value: Some("object".to_string()),
                properties: Some(IndexMap::new()),
                ..Default::default()
            },
            agent: false,
        },
    ]
}

pub async fn handle_job_tool(
    ctx: &mut RequestContext,
    cmd_name: &str,
    args: &Value,
) -> Result<Value> {
    let action = cmd_name
        .strip_prefix(JOB_FUNCTION_PREFIX)
        .unwrap_or(cmd_name);

    if ctx.agent.as_ref().is_some_and(Agent::is_builtin) {
        return Ok(json!({
            "status": "error",
            "message": "Job tools are never available to a built-in agent.",
        }));
    }

    match action {
        "start" => handle_start(ctx, args).await,
        "check" => handle_check(ctx, args),
        "collect" => handle_collect(ctx, args).await,
        "wait" => handle_wait(ctx, args).await,
        "cancel" => handle_cancel(ctx, args).await,
        "list" => handle_list(ctx),
        _ => bail!("Unknown job action: {action}"),
    }
}

fn job_status_str(status: JobStatus) -> &'static str {
    match status {
        JobStatus::Running => "running",
        JobStatus::Completed => "completed",
        JobStatus::Failed => "failed",
    }
}

fn job_miss_error(supervisor: Option<&Arc<RwLock<Supervisor>>>, id: &str) -> Value {
    if is_agent_task(supervisor, id) {
        json!({
            "status": "error",
            "message": format!(
                "'{id}' is a spawned agent, not a background job. Use agent__check / agent__collect / agent__cancel"
            ),
        })
    } else {
        json!({
            "status": "error",
            "message": format!(
                "No job '{id}' is registered; it may have already been collected or cancelled. job__list shows active jobs."
            ),
        })
    }
}

fn whitelist_rejection(tool: &str) -> Option<Value> {
    let non_invoke_mcp_prefixes = [
        MCP_SEARCH_META_FUNCTION_NAME_PREFIX,
        MCP_DESCRIBE_META_FUNCTION_NAME_PREFIX,
        MCP_READ_META_FUNCTION_NAME_PREFIX,
        MCP_PROMPT_META_FUNCTION_NAME_PREFIX,
    ];
    let reason = if tool.starts_with(AGENT_FUNCTION_PREFIX)
        || tool.starts_with(JOB_FUNCTION_PREFIX)
        || is_mesh_tool(tool)
    {
        Some(format!(
            "'{tool}' is already asynchronous; call it directly. Agents may start jobs, but jobs never start agents or other jobs."
        ))
    } else if tool.starts_with(USER_FUNCTION_PREFIX) {
        Some(format!(
            "'{tool}' is interactive and must run in-turn, because a background job cannot touch the terminal. Call it directly."
        ))
    } else if tool.starts_with(TODO_FUNCTION_PREFIX)
        || tool.starts_with(MEMORY_FUNCTION_PREFIX)
        || tool.starts_with(SKILL_FUNCTION_PREFIX)
        || tool.starts_with(RAG_FUNCTION_PREFIX)
    {
        Some(format!(
            "'{tool}' mutates agent/session state and must run in-turn. Call it directly."
        ))
    } else if tool.starts_with("fs_") || tool == "ast_grep" {
        Some(format!(
            "'{tool}' is fast; invoke it directly instead of backgrounding it."
        ))
    } else if non_invoke_mcp_prefixes
        .iter()
        .any(|prefix| tool.starts_with(prefix))
    {
        Some(format!(
            "'{tool}' is a sub-second call; invoke it directly."
        ))
    } else {
        None
    };

    reason.map(|why| {
        json!({
            "status": "error",
            "message": format!(
                "{why} Backgroundable tools: external command tools (e.g. execute_command) and mcp_invoke_* calls."
            ),
        })
    })
}

pub fn is_backgroundable_tool(tool: &str) -> bool {
    whitelist_rejection(tool).is_none()
}

async fn handle_start(ctx: &mut RequestContext, args: &Value) -> Result<Value> {
    if !jobs_enabled(ctx.agent.as_ref(), &ctx.app.config) {
        return Ok(json!({
            "status": "error",
            "message": "Background jobs are disabled in this context (max_concurrent_jobs is 0).",
        }));
    }

    let tool = args
        .get("tool")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("'tool' is required"))?
        .to_string();
    let arguments = args.get("arguments").cloned().unwrap_or_else(|| json!({}));

    if let Some(rejection) = whitelist_rejection(&tool) {
        return Ok(rejection);
    }

    if !ctx.declared_function_names.contains(&tool) {
        return Ok(json!({
            "status": "error",
            "message": format!(
                "'{tool}' is not enabled in this context: job__start can only background tools declared to you in this \
                 request. Use the exact name of a tool from your current catalog."
            ),
        }));
    }

    let supervisor = ctx.ensure_supervisor();

    {
        let sup = supervisor.read();
        if sup.active_job_count() >= sup.max_concurrent_jobs() {
            return Ok(json!({
                "status": "error",
                "message": format!(
                    "At capacity: {}/{} jobs running. Collect or cancel one first.",
                    sup.active_job_count(),
                    sup.max_concurrent_jobs()
                ),
            }));
        }
    }

    let short_uuid = &Uuid::new_v4().to_string()[..8];
    let job_id = format!("job_{short_uuid}");
    let state = Arc::new(Mutex::new(JobState {
        status: JobStatus::Running,
        pgid: None,
    }));
    let output_buf = Arc::new(Mutex::new(RingBuf::default()));

    let join_handle = if tool.starts_with(MCP_INVOKE_META_FUNCTION_NAME_PREFIX) {
        let server = tool
            .strip_prefix(&format!("{MCP_INVOKE_META_FUNCTION_NAME_PREFIX}_"))
            .ok_or_else(|| anyhow!("Malformed MCP invoke function name: {tool}"))?
            .to_string();
        if let Some(refusal) = ctx.mcp_server_refusal(&server) {
            warn!("{refusal}");
            return Ok(json!({
                "status": "error",
                "message": refusal,
            }));
        }
        let Some(server_handle) = ctx.tool_scope.mcp_runtime.get(&server) else {
            return Ok(json!({
                "status": "error",
                "message": format!("MCP server '{server}' is not connected in this context."),
            }));
        };
        let inner_tool = arguments
            .get("tool")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("Missing 'tool' in arguments"))?
            .to_string();
        let inner_args = arguments
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let mut mcp_runtime = McpRuntime::new();
        mcp_runtime.insert(server.clone(), Arc::clone(server_handle));
        if let Some(filter) = ctx.tool_scope.mcp_runtime.tool_filters.get(&server) {
            mcp_runtime
                .tool_filters
                .insert(server.clone(), filter.clone());
        }
        let job_ctx = JobCtx {
            mcp_runtime,
            current_depth: ctx.current_depth,
        };
        let task_state = Arc::clone(&state);
        let task_notifications = Arc::clone(&ctx.notification_queue);
        let notify_id = job_id.clone();
        let notify_tool = tool.clone();
        let hook_snapshot = JobHookSnapshot::resolve(ctx, &job_id, &tool);
        fire_job_started(ctx, &job_id, &tool);
        tokio::spawn(async move {
            let result = run_mcp_job(job_ctx, server, inner_tool, inner_args).await;
            let success = result.is_ok();
            let error = result.as_ref().err().map(|err| err.to_string());
            task_state.lock().status = if success {
                JobStatus::Completed
            } else {
                JobStatus::Failed
            };
            task_notifications.push(job_notification(&notify_id, &notify_tool, success));
            hook_snapshot.fire_terminal(success, error);
            result
        })
    } else {
        let snapshot = build_env_snapshot(ctx, &job_id, &tool, &arguments)?;
        let task_state = Arc::clone(&state);
        let task_buf = Arc::clone(&output_buf);
        let task_notifications = Arc::clone(&ctx.notification_queue);
        let notify_id = job_id.clone();
        let notify_tool = tool.clone();
        let hook_snapshot = JobHookSnapshot::resolve(ctx, &job_id, &tool);
        fire_job_started(ctx, &job_id, &tool);
        tokio::spawn(async move {
            let result = run_process_job(snapshot, Arc::clone(&task_state), task_buf).await;
            let success = matches!(&result, Ok(job_result) if job_result.exit_code == Some(0));
            let error = (!success).then(|| match &result {
                Err(err) => err.to_string(),
                Ok(job_result) => match job_result.exit_code {
                    Some(code) => format!("exited with code {code}"),
                    None => "terminated without an exit code".to_string(),
                },
            });
            let mut job_state = task_state.lock();
            job_state.pgid = None;
            job_state.status = if success {
                JobStatus::Completed
            } else {
                JobStatus::Failed
            };

            drop(job_state);

            task_notifications.push(job_notification(&notify_id, &notify_tool, success));
            hook_snapshot.fire_terminal(success, error);
            result
        })
    };

    let handle = JobHandle {
        id: job_id.clone(),
        tool: tool.clone(),
        started_at: Instant::now(),
        join_handle,
        abort_signal: create_abort_signal(),
        state,
        output_buf,
        no_change_checks: 0,
        last_check_state: None,
    };

    // On a capacity race the handle is dropped here, which kills the process
    // group and aborts the task.
    if let Err(e) = supervisor.write().register(handle) {
        return Ok(json!({
            "status": "error",
            "message": format!("{e}"),
        }));
    }

    if let Some(scope) = ctx.node_job_scope.as_mut() {
        scope.push(job_id.clone());
    }

    Ok(json!({
        "status": "ok",
        "job_id": job_id,
        "tool": tool,
        "message": "Running in background. Check with job__check, block with job__collect (or job__wait for whichever \
                    of several jobs finishes first), cancel with job__cancel. You will receive a system_notifications \
                    entry on completion. Jobs do not survive coyote exiting.",
    }))
}

fn handle_check(ctx: &RequestContext, args: &Value) -> Result<Value> {
    let id = args
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("'id' is required"))?;

    let Some(supervisor) = ctx.supervisor.as_ref() else {
        return Ok(job_miss_error(None, id));
    };
    let mut sup = supervisor.write();
    let Some(job) = sup.job_mut(id) else {
        drop(sup);
        return Ok(job_miss_error(ctx.supervisor.as_ref(), id));
    };

    let status = job.state.lock().status;
    let (tail, total_written) = {
        let buf = job.output_buf.lock();
        (buf.tail(), buf.total_written())
    };
    let check_state = (status, total_written);

    if job.last_check_state == Some(check_state) {
        job.no_change_checks += 1;
    } else {
        job.no_change_checks = 0;
        job.last_check_state = Some(check_state);
    }

    let tail_truncated = (tail.len() as u64) < total_written;
    let mut result = json!({
        "status": job_status_str(status),
        "id": id,
        "tool": job.tool,
        "elapsed_secs": job.started_at.elapsed().as_secs(),
        "output_tail": String::from_utf8_lossy(&tail).to_string(),
        "output_bytes_captured": total_written,
        "tail_truncated": tail_truncated,
    });

    if matches!(status, JobStatus::Running) {
        result["message"] = json!(
            "Job is still running. Call job__collect to block for the result, or do other work — you will be notified on completion."
        );

        if job.no_change_checks >= 3 {
            result["hint"] = json!(
                "No change across repeated checks — still running; call job__collect to block, or do other work — a system notification will fire on completion."
            );
        }
    } else {
        result["message"] = json!(format!(
            "Job finished — retrieve the result with job__collect --id {id}"
        ));
    }

    Ok(result)
}

/// What job__collect returns when the user's Ctrl-C ends it.
pub(crate) fn collect_interrupted(id: &str) -> Value {
    json!({
        "status": "interrupted",
        "id": id,
        "message": format!("job__collect was interrupted by the user; job '{id}' is still running in the background. Collect it again later, cancel it with job__cancel, or continue with other work."),
    })
}

async fn handle_collect(ctx: &RequestContext, args: &Value) -> Result<Value> {
    let id = args
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("'id' is required"))?;
    let tail_lines = args
        .get("tail_lines")
        .and_then(Value::as_u64)
        .map(|n| n as usize);
    let full_result = args
        .get("full_result")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let Some(supervisor) = ctx.supervisor.as_ref().cloned() else {
        return Ok(job_miss_error(None, id));
    };

    let target_abort = {
        let sup = supervisor.read();
        let Some(job) = sup.job(id) else {
            drop(sup);
            return Ok(job_miss_error(ctx.supervisor.as_ref(), id));
        };
        job.abort_signal.clone()
    };

    let interrupted = || collect_interrupted(id);

    let user_interrupts_here = ctx.user_interrupts_here();
    loop {
        let is_finished = {
            let sup = supervisor.read();
            sup.job(id).is_none_or(|job| job.join_handle.is_finished())
        };

        if is_finished {
            break;
        }

        if user_interrupts_here && ctx.session_abort.as_ref().is_some_and(|s| s.aborted()) {
            return Ok(interrupted());
        }

        super::wait_race_point();
        if let Some(wake) = ctx.wake_reason() {
            // A job that finished since the check above is collected: its
            // result is not given up for the message, which reaches the
            // model with it.
            let finished_since = supervisor
                .read()
                .job(id)
                .is_none_or(|job| job.join_handle.is_finished());
            if finished_since {
                break;
            }
            return Ok(json!({
                "status": wake.status(),
                "id": id,
                "message": wake.early_return_message(
                    "job__collect",
                    &format!("Job '{id}' is still running in the background"),
                    "call job__collect on it again",
                ),
            }));
        }

        if let Some(queue) = ctx.root_escalation_queue()
            && queue.has_pending()
        {
            let summary = queue.pending_summary();
            return Ok(json!({
                "status": "pending",
                "id": id,
                "message": format!("Job '{id}' is still running, but child agents have pending escalations that need your reply. Reply via agent__reply_escalation, then call job__collect again."),
                "pending_escalations": summary,
            }));
        }

        if target_abort.aborted() {
            let deadline = time::Instant::now() + Duration::from_secs(2);
            while time::Instant::now() < deadline {
                let is_finished = {
                    let sup = supervisor.read();
                    sup.job(id).is_none_or(|job| job.join_handle.is_finished())
                };

                if is_finished {
                    break;
                }

                time::sleep(Duration::from_millis(50)).await;
            }

            break;
        }

        tokio::select! {
            _ = time::sleep(Duration::from_millis(200)) => {}
            _ = wait_abort_signal(&target_abort) => {}
            _ = wait_user_interrupt(ctx.session_abort.as_ref()), if user_interrupts_here => {
                return Ok(interrupted());
            }
            _ = latch_user_interrupt(ctx.session_abort.as_ref()), if !user_interrupts_here => {}
        }
    }

    let handle = {
        let mut sup = supervisor.write();
        sup.take_job(id)
    };

    let Some(mut handle) = handle else {
        return Ok(json!({
            "status": "error",
            "message": format!("Job '{id}' completed but could not be collected. It may have been collected by another call."),
        }));
    };

    // Ctrl-C/exit teardown SIGTERMs the group without escalating, so a
    // TERM-ignoring process would hang this join forever. Bound it and
    // escalate to a group SIGKILL, gated on the pgid still being set.
    let joined = match time::timeout(job_kill_grace(), &mut handle.join_handle).await {
        Ok(joined) => joined,
        Err(_) => {
            #[cfg(unix)]
            if let Some(pgid) = handle.state.lock().pgid {
                unsafe { libc::killpg(pgid, libc::SIGKILL) };
            }

            match time::timeout(job_kill_grace(), &mut handle.join_handle).await {
                Ok(joined) => joined,
                Err(_) => {
                    handle.join_handle.abort();
                    (&mut handle.join_handle).await
                }
            }
        }
    };
    let tool = handle.tool.clone();
    let elapsed_secs = handle.started_at.elapsed().as_secs();
    let status = handle.state.lock().status;
    let (tail, total_written) = {
        let buf = handle.output_buf.lock();
        (buf.tail(), buf.total_written())
    };
    let output_tail = String::from_utf8_lossy(&tail).to_string();

    let job_result = match joined {
        Err(join_err) => {
            return Ok(json!({
                "status": "failed",
                "id": id,
                "tool": tool,
                "error": format!("Job task panicked: {join_err}"),
                "output_tail": output_tail,
                "output_bytes_captured": total_written,
            }));
        }
        Ok(Err(e)) => {
            return Ok(json!({
                "status": "failed",
                "id": id,
                "tool": tool,
                "error": format!("{e}"),
                "output_tail": output_tail,
                "output_bytes_captured": total_written,
            }));
        }
        Ok(Ok(job_result)) => job_result,
    };

    let (result_value, result_truncated) = cap_result(job_result.output, tail_lines, full_result);
    let mut response = json!({
        "status": job_status_str(status),
        "id": id,
        "tool": tool,
        "elapsed_secs": elapsed_secs,
        "result": result_value,
        "output_tail": output_tail,
        "output_bytes_captured": job_result.output_bytes_captured,
    });

    if let Some(exit_code) = job_result.exit_code {
        response["exit_code"] = json!(exit_code);
    }
    if result_truncated {
        response["result_truncated"] = json!(true);
    }

    Ok(response)
}

fn wait_ids_arg(args: &Value) -> Result<Vec<String>> {
    let Some(ids) = args.get("ids").filter(|v| !v.is_null()) else {
        return Ok(Vec::new());
    };
    let ids = ids
        .as_array()
        .ok_or_else(|| anyhow!("'ids' must be an array of strings"))?;
    let mut out: Vec<String> = Vec::with_capacity(ids.len());
    for id in ids {
        let id = id
            .as_str()
            .ok_or_else(|| anyhow!("'ids' must be an array of strings"))?;
        if !out.iter().any(|seen| seen == id) {
            out.push(id.to_string());
        }
    }
    Ok(out)
}

fn wait_timeout_arg(args: &Value) -> Result<Option<Duration>> {
    match args.get("timeout_secs").filter(|v| !v.is_null()) {
        None => Ok(None),
        // A timeout too large for a Duration can never elapse: no deadline.
        Some(value) => match value.as_f64() {
            Some(secs) if secs >= 0.0 => Ok(Duration::try_from_secs_f64(secs).ok()),
            _ => Err(anyhow!("'timeout_secs' must be a non-negative number")),
        },
    }
}

/// What job__wait returns when the user's Ctrl-C ends it.
pub(crate) fn wait_interrupted(running: impl Serialize, unknown: impl Serialize) -> Value {
    json!({
        "status": "interrupted",
        "ready": [],
        "running": running,
        "unknown": unknown,
        "message": "The wait was interrupted by the user; the watched jobs are still running in the background. Wait again later, collect or cancel them, or continue with other work.",
    })
}

async fn handle_wait(ctx: &RequestContext, args: &Value) -> Result<Value> {
    let requested = wait_ids_arg(args)?;
    let timeout = wait_timeout_arg(args)?;

    let owned: Vec<String> = agents::pending_tasks(ctx)
        .into_iter()
        .filter(|t| t.kind == TaskKind::Job)
        .map(|t| t.id)
        .collect();
    let (watched, unknown): (Vec<String>, Vec<String>) = if requested.is_empty() {
        (owned, Vec::new())
    } else {
        requested.into_iter().partition(|id| owned.contains(id))
    };
    let hint = unknown
        .iter()
        .filter(|id| is_agent_task(ctx.supervisor.as_ref(), id))
        .map(|id| {
            job_miss_error(ctx.supervisor.as_ref(), id)["message"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        })
        .collect::<Vec<_>>()
        .join(" ");

    let deadline = timeout.and_then(|t| time::Instant::now().checked_add(t));
    let user_interrupts_here = ctx.user_interrupts_here();
    let mut response = loop {
        let mut unknown = unknown.clone();
        let mut running = Vec::new();
        let mut finished = Vec::new();
        if let Some(supervisor) = ctx.supervisor.as_ref() {
            let sup = supervisor.read();
            for id in &watched {
                match sup.job(id) {
                    Some(job) if job.join_handle.is_finished() => finished.push((
                        id.clone(),
                        job.tool.clone(),
                        job.state.lock().status,
                        job.output_buf.lock().total_written(),
                    )),
                    Some(_) => running.push(id.clone()),
                    None => unknown.push(id.clone()),
                }
            }
        }

        if !finished.is_empty() {
            let ids: HashSet<&str> = finished.iter().map(|(id, ..)| id.as_str()).collect();
            ctx.notification_queue.take_ids(&ids);
            let ready: Vec<Value> = finished
                .iter()
                .map(|(id, tool, status, bytes)| {
                    let outcome = match status {
                        JobStatus::Completed => "success",
                        JobStatus::Failed | JobStatus::Running => "failed",
                    };
                    json!({
                        "id": id,
                        "name": tool,
                        "outcome": outcome,
                        "next_action": format!("job__collect --id {id}"),
                        "output_bytes_captured": bytes,
                    })
                })
                .collect();
            let id_list = finished
                .iter()
                .map(|(id, ..)| id.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            break json!({
                "status": "ready",
                "ready": ready,
                "running": running,
                "unknown": unknown,
                "message": format!("Finished: {id_list}. Collect each one now with the command in its `next_action`; wait did not consume any result."),
            });
        }

        if running.is_empty() {
            break json!({
                "status": "none",
                "ready": [],
                "running": [],
                "unknown": unknown,
                "message": "Nothing to wait for: no watched id is a job you started that is still registered.",
            });
        }

        let interrupted = || wait_interrupted(&running, &unknown);

        if user_interrupts_here && ctx.session_abort.as_ref().is_some_and(|s| s.aborted()) {
            break interrupted();
        }

        super::wait_race_point();
        if let Some(wake) = ctx.wake_reason() {
            // A job that finished since the pass above is reported ready on
            // the next pass rather than given up for the message.
            let finished_since = ctx.supervisor.as_ref().is_some_and(|supervisor| {
                let sup = supervisor.read();
                running
                    .iter()
                    .any(|id| sup.job(id).is_some_and(|job| job.join_handle.is_finished()))
            });
            if finished_since {
                continue;
            }
            break json!({
                "status": wake.status(),
                "ready": [],
                "running": running,
                "unknown": unknown,
                "message": wake.early_return_message(
                    "job__wait",
                    "The watched jobs are still running in the background",
                    "wait again",
                ),
            });
        }

        if let Some(queue) = ctx.root_escalation_queue()
            && queue.has_pending()
        {
            let summary = queue.pending_summary();
            break json!({
                "status": "pending",
                "ready": [],
                "running": running,
                "unknown": unknown,
                "message": "The watched jobs are still running, but child agents have pending escalations that need your reply. Reply via agent__reply_escalation, then wait again.",
                "pending_escalations": summary,
            });
        }

        if deadline.is_some_and(|d| time::Instant::now() >= d) {
            break json!({
                "status": "timeout",
                "ready": [],
                "running": running,
                "unknown": unknown,
                "message": "No watched job finished before the timeout. Nothing is lost: every job is still running and registered. Do other work, or wait again.",
            });
        }

        tokio::select! {
            _ = time::sleep(Duration::from_millis(200)) => {}
            _ = time::sleep_until(deadline.unwrap_or_else(time::Instant::now)), if deadline.is_some() => {}
            _ = wait_user_interrupt(ctx.session_abort.as_ref()), if user_interrupts_here => {
                break interrupted();
            }
            _ = latch_user_interrupt(ctx.session_abort.as_ref()), if !user_interrupts_here => {}
        }
    };
    if !hint.is_empty() {
        response["hint"] = json!(hint);
    }
    Ok(response)
}

async fn handle_cancel(ctx: &RequestContext, args: &Value) -> Result<Value> {
    let id = args
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("'id' is required"))?;

    let Some(supervisor) = ctx.supervisor.as_ref() else {
        return Ok(job_miss_error(None, id));
    };

    let handle = {
        let mut sup = supervisor.write();
        sup.take_job(id)
    };

    let Some(mut handle) = handle else {
        return Ok(job_miss_error(ctx.supervisor.as_ref(), id));
    };

    handle.abort_signal.set_ctrlc();
    kill_job_with_grace(&mut handle).await;
    events::bus().publish(Event::JobCancelled {
        job_id: id.to_string(),
        origin: Origin::from(ctx),
    });

    let tool = handle.tool.clone();
    let (tail, total_written) = {
        let buf = handle.output_buf.lock();
        (buf.tail(), buf.total_written())
    };

    Ok(json!({
        "status": "cancelled",
        "id": id,
        "tool": tool,
        "output_tail": String::from_utf8_lossy(&tail).to_string(),
        "output_bytes_captured": total_written,
    }))
}

/// SIGTERM the process group, give it a grace period, then SIGKILL. Every
/// group kill is gated on `state.pgid` still being set: the job task clears
/// it right after `wait()` reaps the child, and killing after the reap could
/// signal an innocent recycled pid. MCP jobs (no pgid) fall through to a
/// plain task abort. Only the SIGKILL is re-gated; the SIGTERM fires after
/// the pgid read drops the lock, so a reap in that window could still hit a
/// recycled pid — accepted residual risk.
async fn kill_job_with_grace(handle: &mut JobHandle) {
    #[cfg(unix)]
    {
        let pgid = handle.state.lock().pgid;
        if let Some(pgid) = pgid {
            unsafe { libc::killpg(pgid, libc::SIGTERM) };
            if time::timeout(job_kill_grace(), &mut handle.join_handle)
                .await
                .is_ok()
            {
                return;
            }
            if handle.state.lock().pgid.is_some() {
                unsafe { libc::killpg(pgid, libc::SIGKILL) };
            }
        }
    }
    handle.join_handle.abort();
    let _ = time::timeout(job_kill_grace(), &mut handle.join_handle).await;
}

/// Cancel and deregister the named jobs, if still registered. Used by graph
/// LLM nodes to enforce node-local job ownership: any job the node started
/// but did not collect or cancel by the time it exits is killed here, on
/// every exit path. Returns the ids actually reaped.
pub async fn reap_jobs(
    supervisor: Option<&Arc<RwLock<Supervisor>>>,
    ids: &[String],
    origin: &Origin,
) -> Vec<String> {
    let Some(supervisor) = supervisor else {
        return Vec::new();
    };
    let mut reaped = Vec::new();
    for id in ids {
        let handle = {
            let mut sup = supervisor.write();
            sup.take_job(id)
        };
        if let Some(mut handle) = handle {
            handle.abort_signal.set_ctrlc();
            kill_job_with_grace(&mut handle).await;
            events::bus().publish(Event::JobCancelled {
                job_id: id.clone(),
                origin: origin.clone(),
            });
            warn!(
                "Reaped background job '{id}' ({}): left unreclaimed at graph node exit",
                handle.tool
            );
            reaped.push(id.clone());
        }
    }
    reaped
}

fn handle_list(ctx: &RequestContext) -> Result<Value> {
    let Some(supervisor) = ctx.supervisor.as_ref() else {
        return Ok(json!({
            "active_jobs": 0,
            "max_concurrent_jobs": effective_max_concurrent_jobs(ctx.agent.as_ref(), &ctx.app.config),
            "jobs": [],
        }));
    };
    let sup = supervisor.read();

    let jobs: Vec<Value> = sup
        .jobs()
        .map(|job| {
            let status = job.state.lock().status;
            json!({
                "id": job.id,
                "tool": job.tool,
                "status": job_status_str(status),
                "elapsed_secs": job.started_at.elapsed().as_secs(),
                "output_bytes_captured": job.output_buf.lock().total_written(),
            })
        })
        .collect();

    Ok(json!({
        "active_jobs": sup.active_job_count(),
        "max_concurrent_jobs": sup.max_concurrent_jobs(),
        "jobs": jobs,
    }))
}

/// Mirrors the foreground `extract_call_config` + `run_llm_function` env
/// assembly, resolved eagerly so the detached task owns everything it needs.
fn build_env_snapshot(
    ctx: &RequestContext,
    job_id: &str,
    tool: &str,
    arguments: &Value,
) -> Result<JobEnvSnapshot> {
    let agent = ctx.agent.as_ref();
    let (cmd_name, mut cmd_args, mut envs, agent_script) = match agent {
        Some(agent) => match agent.functions().find(tool) {
            Some(declaration) if declaration.agent => (
                agent.name().to_string(),
                vec![tool.to_string()],
                agent.variable_envs(),
                true,
            ),
            Some(_) => (tool.to_string(), vec![], agent.variable_envs(), false),
            None => bail!(super::undeclared_tool_error(tool, agent.name())),
        },
        None => (tool.to_string(), vec![], HashMap::new(), false),
    };

    let tool_agent = agent.map(|agent| super::ToolAgent {
        name: agent.name().to_string(),
        script: agent_script,
    });
    let bin_dirs = super::tool_bin_dirs(tool_agent.as_ref());
    if let Some(agent) = agent
        && graph::agent_has_graph(agent.name())
    {
        envs.insert("AUTO_CONFIRM".into(), "true".into());
    }
    let current_path = env::var("PATH").context("No PATH environment variable")?;
    let prepend_path = bin_dirs
        .iter()
        .map(|v| format!("{}{PATH_SEP}", v.display()))
        .collect::<Vec<_>>()
        .join("");
    envs.insert("PATH".into(), format!("{prepend_path}{current_path}"));

    let output_file = temp_file("-job-", "");
    envs.insert("LLM_OUTPUT".into(), output_file.display().to_string());
    envs.insert("CLICOLOR_FORCE".into(), "1".into());
    envs.insert("FORCE_COLOR".into(), "1".into());
    envs.entry("COYOTE_CURRENT_MODEL".to_string())
        .or_insert_with(|| ctx.current_model().id());
    // handle_job_tool already refuses built-ins; this keeps the secrets
    // boundary in place if that gate is ever relaxed.
    for (key, value) in super::builtin_agent_env(agent.map(|agent| agent.name())) {
        envs.insert(key, value);
    }
    let env_clear = super::is_builtin_agent(agent.map(|agent| agent.name()));
    let launch = super::builtin_agent_launch(agent.map(|agent| agent.name()), &cmd_name)?;
    envs.entry(UiKind::ENV.to_string())
        .or_insert_with(|| ctx.ui_kind().as_str().to_string());
    let prompt = Attachment::open(
        Some(ToolPrompter::new(
            Arc::clone(&ctx.prompter),
            Arc::clone(&ctx.prompt_memory),
            Origin::from(ctx),
        )),
        tool,
        &mut envs,
    );

    cmd_args.push(arguments.to_string());

    #[cfg(windows)]
    let cmd_name = super::polyfill_cmd_name(&cmd_name, &bin_dirs);

    #[cfg(windows)]
    let cmd_args = {
        let mut args = cmd_args;
        if let Some(json_data) = args.pop() {
            let tool_data_file = temp_file("-tool-data-", ".json");
            fs::write(&tool_data_file, &json_data)?;
            envs.insert(
                "LLM_TOOL_DATA_FILE".into(),
                tool_data_file.display().to_string(),
            );
        }
        args
    };

    let (cmd_name, cmd_args) = match launch {
        Some((interpreter, prefix)) => (
            interpreter.display().to_string(),
            prefix.into_iter().chain(cmd_args).collect::<Vec<_>>(),
        ),
        None => (cmd_name, cmd_args),
    };

    if env_clear {
        let mut hermetic = super::builtin_agent_child_env(&super::inherited_process_env());
        hermetic.extend(envs);
        envs = hermetic;
    }

    // Like the env clear above: a built-in's child is never unlimited.
    let timeout_secs = if env_clear {
        super::builtin_tool_timeout_secs(
            ctx.app.config.tool_timeout,
            super::BUILTIN_TOOL_TIMEOUT_SECS,
        )
    } else {
        super::tool_timeout_secs(ctx.app.config.tool_timeout)
    };

    Ok(JobEnvSnapshot {
        cmd_name,
        display_name: tool.to_string(),
        cmd_args,
        bin_dirs,
        envs,
        env_clear,
        output_file,
        timeout_secs,
        prompt,
        job_id: job_id.to_string(),
    })
}

/// With a router, request lines are answered instead of buffered; the
/// prompter may block on a human, so it runs off the async worker.
async fn pump_into_ring(
    mut reader: impl AsyncReadExt + Unpin,
    output_buf: Arc<Mutex<RingBuf>>,
    router: Option<Router>,
) {
    let mut chunk = [0u8; 1024];
    let Some(router) = router else {
        loop {
            match reader.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => output_buf.lock().push(&chunk[..n]),
            }
        }
        return;
    };
    let mut lines = LineAssembler::default();
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                for classified in lines.feed(&chunk[..n]) {
                    match router.route(classified) {
                        Routed::Output(bytes) | Routed::Rejected(bytes) => {
                            output_buf.lock().push(&bytes)
                        }
                        Routed::Served(request) => {
                            let id = request.id().to_string();
                            let served = tokio::task::spawn_blocking(move || request.serve()).await;
                            // `serve` catches a prompter panic itself, so this
                            // runs only when the task is cancelled or the
                            // runtime is shutting down.
                            if let Err(err) = served {
                                router.not_answered(&id, err);
                            }
                        }
                    }
                }
            }
        }
    }
    if let Some(tail) = lines.finish() {
        output_buf.lock().push(&tail);
    }
}

fn drain_output_file(path: &Path, offset: &Mutex<u64>, output_buf: &Mutex<RingBuf>) {
    let mut offset = offset.lock();
    let Ok(mut file) = fs::File::open(path) else {
        return;
    };
    if file.seek(SeekFrom::Start(*offset)).is_err() {
        return;
    }

    let mut appended = Vec::new();
    let Ok(n) = file.read_to_end(&mut appended) else {
        return;
    };

    if n > 0 {
        *offset += n as u64;
        output_buf.lock().push(&appended);
    }
}

struct AbortOnDrop(Option<tokio::task::JoinHandle<()>>);

impl AbortOnDrop {
    fn new(handle: tokio::task::JoinHandle<()>) -> Self {
        Self(Some(handle))
    }

    fn into_inner(mut self) -> tokio::task::JoinHandle<()> {
        self.0
            .take()
            .expect("AbortOnDrop holds its handle until consumed")
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = &self.0 {
            handle.abort();
        }
    }
}

/// Marks the job as finished however the task exits, including a
/// cancel/abort dropping the future mid-await, so the pump stops prompting.
struct ExitedOnDrop(Arc<AtomicBool>);

impl Drop for ExitedOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// A grandchild that inherits the pipes keeps them open past the child's
/// exit; don't let that hold the job task past its own timeout.
async fn drain_pump(mut pump: tokio::task::JoinHandle<()>) {
    if time::timeout(JOB_PUMP_DRAIN_GRACE, &mut pump)
        .await
        .is_err()
    {
        pump.abort();
    }
}

async fn run_process_job(
    mut snapshot: JobEnvSnapshot,
    state: Arc<Mutex<JobState>>,
    output_buf: Arc<Mutex<RingBuf>>,
) -> Result<JobResult> {
    let mut temp_guard = TempFileGuard::new(vec![snapshot.output_file.clone()]);
    if let Some(tool_data_file) = snapshot.envs.get("LLM_TOOL_DATA_FILE") {
        temp_guard.push(PathBuf::from(tool_data_file));
    }

    let mut command = tokio::process::Command::new(&snapshot.cmd_name);
    if snapshot.env_clear {
        command.env_clear();
    }
    command
        .args(&snapshot.cmd_args)
        .envs(&snapshot.envs)
        // A job started from inside a script tool must not append to that
        // tool's attachments file; jobs have no attachment channel.
        .env_remove("LLM_ATTACHMENTS")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    super::withhold_auto_approval(command.as_std_mut());
    #[cfg(unix)]
    command.process_group(0);
    let mut attachment = std::mem::take(&mut snapshot.prompt);
    attachment.configure(command.as_std_mut());
    let spawned_child = command.spawn();
    attachment.spawned();
    let mut child = spawned_child.map_err(|err| {
        super::spawn_error(
            &snapshot.display_name,
            &snapshot.cmd_name,
            &snapshot.bin_dirs,
            &err,
        )
    })?;
    debug!(
        "Spawned job process '{}' pid {:?}",
        snapshot.display_name,
        child.id()
    );
    let spawned = Instant::now();

    #[cfg(unix)]
    if let Some(pid) = child.id() {
        state.lock().pgid = Some(pid as i32);
    }

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("Failed to capture stdout"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| anyhow!("Failed to capture stderr"))?;
    let job_exited = Arc::new(AtomicBool::new(false));
    let _exited_guard = ExitedOnDrop(Arc::clone(&job_exited));
    let router = attachment.router(
        &snapshot.display_name,
        None,
        Some(snapshot.job_id.clone()),
        Arc::clone(&job_exited),
    );
    let stdout_pump = AbortOnDrop::new(tokio::spawn(pump_into_ring(
        stdout,
        Arc::clone(&output_buf),
        router,
    )));
    let stderr_pump = AbortOnDrop::new(tokio::spawn(pump_into_ring(
        stderr,
        Arc::clone(&output_buf),
        None,
    )));
    let file_offset = Arc::new(Mutex::new(0u64));
    let file_tailer = AbortOnDrop::new(tokio::spawn({
        let path = snapshot.output_file.clone();
        let offset = Arc::clone(&file_offset);
        let output_buf = Arc::clone(&output_buf);
        async move {
            loop {
                time::sleep(JOB_FILE_TAIL_POLL).await;
                drain_output_file(&path, &offset, &output_buf);
            }
        }
    }));

    let wait_result = if snapshot.timeout_secs > 0 {
        match time::timeout(Duration::from_secs(snapshot.timeout_secs), child.wait()).await {
            Ok(wait_result) => wait_result,
            Err(_) => {
                debug!(
                    "Job process '{}' killed after {:.1?} (timeout)",
                    snapshot.display_name,
                    spawned.elapsed()
                );
                job_exited.store(true, Ordering::Release);
                kill_expired_job(&mut child, &state).await;
                state.lock().pgid = None;
                drain_pump(stdout_pump.into_inner()).await;
                drain_pump(stderr_pump.into_inner()).await;
                drop(file_tailer);
                drain_output_file(&snapshot.output_file, &file_offset, &output_buf);
                let output_bytes_captured = output_buf.lock().total_written();
                let message = format!(
                    "Tool call '{}' timed out after {}s and was killed ({})",
                    snapshot.display_name,
                    snapshot.timeout_secs,
                    timeout_hint(snapshot.env_clear)
                );

                return Ok(JobResult {
                    output: json!({"tool_call_error": message}),
                    exit_code: None,
                    output_bytes_captured,
                });
            }
        }
    } else {
        child.wait().await
    };
    let status = match wait_result {
        Ok(status) => status,
        Err(err) => {
            drop(stdout_pump);
            drop(stderr_pump);
            bail!("Unable to run {}, {err}", snapshot.display_name);
        }
    };
    debug!(
        "Job process '{}' exited with {status} after {:.1?}",
        snapshot.display_name,
        spawned.elapsed()
    );
    // pid-reuse guard: the child is reaped, so a later group kill against
    // this pgid could hit an innocent recycled pid.
    state.lock().pgid = None;
    job_exited.store(true, Ordering::Release);
    drain_pump(stdout_pump.into_inner()).await;
    drain_pump(stderr_pump.into_inner()).await;
    drop(file_tailer);
    drain_output_file(&snapshot.output_file, &file_offset, &output_buf);
    let output_bytes_captured = output_buf.lock().total_written();

    let exit_code = status.code();
    if exit_code != Some(0) {
        let message = match exit_code {
            Some(code) => format!(
                "Tool call '{}' exited with code {code}",
                snapshot.display_name
            ),
            None => format!(
                "Tool call '{}' was terminated by a signal",
                snapshot.display_name
            ),
        };
        let mut error_json = json!({"tool_call_error": message});
        if let Ok(contents) = fs::read_to_string(&snapshot.output_file)
            && !contents.trim().is_empty()
        {
            error_json["output"] = json!(contents);
        }

        return Ok(JobResult {
            output: error_json,
            exit_code,
            output_bytes_captured,
        });
    }

    let mut output = Value::Null;
    if snapshot.output_file.exists() {
        let contents = fs::read_to_string(&snapshot.output_file)
            .context("Failed to retrieve tool call output")?;
        if !contents.is_empty() {
            output = serde_json::from_str(&contents)
                .ok()
                .unwrap_or_else(|| json!({"output": contents}));
        }
    }

    Ok(JobResult {
        output,
        exit_code,
        output_bytes_captured,
    })
}

/// Same kill discipline as `kill_job_with_grace`, driven through the owned
/// `Child`. The SIGTERM here fires after the pgid read drops the lock and is
/// not re-gated — the same accepted pid-reuse window.
async fn kill_expired_job(child: &mut tokio::process::Child, state: &Arc<Mutex<JobState>>) {
    #[cfg(unix)]
    {
        let pgid = state.lock().pgid;
        if let Some(pgid) = pgid {
            unsafe { libc::killpg(pgid, libc::SIGTERM) };
            if time::timeout(job_kill_grace(), child.wait()).await.is_err() {
                unsafe { libc::killpg(pgid, libc::SIGKILL) };
                let _ = child.wait().await;
            }
            return;
        }
    }
    #[cfg(not(unix))]
    let _ = state;
    let _ = child.start_kill();
    let _ = child.wait().await;
}

async fn run_mcp_job(
    job_ctx: JobCtx,
    server: String,
    tool: String,
    arguments: Value,
) -> Result<JobResult> {
    let raw = match job_ctx.mcp_runtime.invoke(&server, &tool, arguments).await {
        Ok(raw) => raw,
        Err(e) => {
            if job_ctx.current_depth == 0 {
                let error_msg = format!("MCP job invocation failed: {e}");
                eprintln!("{}", muted_warning_text(&mcp_error_display(&error_msg)));
            }
            return Err(e);
        }
    };
    let output = render_tool_result(serde_json::to_value(raw)?, &server)?;

    Ok(JobResult {
        output,
        exit_code: None,
        output_bytes_captured: 0,
    })
}

/// Tail-biased result capping owned by the collect handler: keeps the LAST
/// `tail_lines`/50,000 chars (build failures land at the tail), always cutting
/// on a char boundary. `full_result` lifts the 50,000-char ceiling (the
/// session-wide tool-output limit still applies downstream); `tail_lines` is
/// honored either way.
fn cap_result(output: Value, tail_lines: Option<usize>, full_result: bool) -> (Value, bool) {
    if output.is_null() {
        return (json!("DONE"), false);
    }
    let mut text = match &output {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let mut truncated = false;
    if let Some(n) = tail_lines {
        let lines: Vec<&str> = text.lines().collect();
        if lines.len() > n {
            text = lines[lines.len() - n..].join("\n");
            truncated = true;
        }
    }
    if !full_result && let Some(capped) = tail_chars(&text, JOB_RESULT_TAIL_CAP_CHARS) {
        text = capped;
        truncated = true;
    }

    if truncated {
        (json!(text), true)
    } else {
        (output, false)
    }
}

fn tail_chars(text: &str, max_chars: usize) -> Option<String> {
    let total = text.chars().count();
    if total <= max_chars {
        return None;
    }

    let cut = text
        .char_indices()
        .nth(total - max_chars)
        .map(|(i, _)| i)
        .unwrap_or(0);

    Some(format!(
        "[truncated: kept last {max_chars} of {total} chars — the rest was not retained; next time \
         collect with full_result: true, or have the command write its output to a file]\n{}",
        &text[cut..]
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::test_fixtures::{FixtureServer, fixture_runtime};
    use crate::config::{AppConfig, AppState, WorkingMode, paths};
    use crate::config::{LayerSource, ToolFilter};
    use crate::function::agents::{
        GuardrailAction, check_pending_tasks_guardrail, handle_agent_tool,
    };
    use crate::supervisor::mailbox::Inbox;
    use crate::supervisor::notification::MID_TURN_REPLY_RULE;
    use crate::supervisor::{AgentExitStatus, AgentHandle, AgentResult};
    use std::future::Future;
    use std::mem;

    fn default_app_state() -> Arc<AppState> {
        Arc::new(AppState::test_default())
    }

    fn app_state_with_config(update: impl FnOnce(&mut AppConfig)) -> Arc<AppState> {
        let mut state = AppState::test_default();
        let mut config = (*state.config).clone();
        update(&mut config);
        state.config = Arc::new(config);
        Arc::new(state)
    }

    fn plain_ctx() -> RequestContext {
        RequestContext::new(default_app_state(), WorkingMode::Cmd)
    }

    #[test]
    #[serial_test::serial]
    fn env_snapshot_refuses_a_global_tool_the_agent_does_not_declare() {
        let _guard = crate::testing::TestConfigDirGuard::new("job-skill-granted-tool");
        let agent_name = "job-skill-granted-agent";
        let mut ctx = plain_ctx();
        ctx.agent = Some(crate::config::Agent::test_new(crate::config::AgentConfig {
            name: agent_name.into(),
            ..Default::default()
        }));

        let Err(err) = build_env_snapshot(&ctx, "job-x7x", "grantedglob", &json!({})) else {
            panic!("an undeclared tool must not be runnable as a job");
        };

        assert_eq!(
            err.to_string(),
            "Tool 'grantedglob' is not enabled for agent 'job-skill-granted-agent'. To use it, add grantedglob to job-skill-granted-agent's global_tools in the agent definition."
        );
    }

    #[test]
    #[serial_test::serial]
    fn env_snapshot_runs_agent_script_tool_as_agent_binary() {
        let _guard = crate::testing::TestConfigDirGuard::new("job-agent-script-tool");
        let agent_name = "job-script-agent";
        let mut agent = crate::config::Agent::test_new(crate::config::AgentConfig {
            name: agent_name.into(),
            ..Default::default()
        });
        agent
            .functions_mut()
            .append_declaration(FunctionDeclaration {
                name: "scripted".into(),
                description: String::new(),
                parameters: Default::default(),
                agent: true,
            });
        let mut ctx = plain_ctx();
        ctx.agent = Some(agent);

        let snapshot = build_env_snapshot(&ctx, "job-x7x", "scripted", &json!({})).unwrap();

        assert_eq!(snapshot.cmd_name, agent_name);
        assert_eq!(snapshot.cmd_args[0], "scripted");
        let functions_bin = crate::config::paths::functions_bin_dir()
            .display()
            .to_string();
        let path = &snapshot.envs["PATH"];
        assert!(
            !path.split(PATH_SEP).any(|dir| dir == functions_bin),
            "{path}"
        );
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn job_runs_a_declared_global_tool_inside_an_agent_and_names_a_missing_one() {
        use std::os::unix::fs::PermissionsExt;

        let _guard = crate::testing::TestConfigDirGuard::new("job-runs-granted-tool");
        let agent_name = "job-granted-agent";
        let agent_bin = crate::config::paths::agent_bin_dir(agent_name);
        fs::create_dir_all(&agent_bin).unwrap();
        let tool = agent_bin.join("jobglob");
        fs::write(
            &tool,
            "#!/usr/bin/env bash\nprintf globbed >> \"$LLM_OUTPUT\"\n",
        )
        .unwrap();
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
        let mut agent = crate::config::Agent::test_new(crate::config::AgentConfig {
            name: agent_name.into(),
            ..Default::default()
        });
        for name in ["jobglob", "jobmissing"] {
            agent
                .functions_mut()
                .append_declaration(FunctionDeclaration {
                    name: name.into(),
                    description: String::new(),
                    parameters: Default::default(),
                    agent: false,
                });
        }
        let mut ctx = plain_ctx();
        ctx.agent = Some(agent);
        let new_state = || {
            Arc::new(Mutex::new(JobState {
                status: JobStatus::Running,
                pgid: None,
            }))
        };

        run_async(async {
            // A freshly written script can still be open for writing in a
            // forked child elsewhere in the process, making exec fail with
            // ETXTBSY.
            let mut attempts = 0;
            let result = loop {
                let snapshot = build_env_snapshot(&ctx, "job-x7x", "jobglob", &json!({})).unwrap();
                let output_buf = Arc::new(Mutex::new(RingBuf::default()));
                match run_process_job(snapshot, new_state(), output_buf).await {
                    Err(err) if err.to_string().contains("Text file busy") && attempts < 10 => {
                        attempts += 1;
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                    result => break result.unwrap(),
                }
            };
            assert_eq!(result.exit_code, Some(0));
            assert_eq!(result.output, json!({"output": "globbed"}));

            let snapshot =
                build_env_snapshot(&ctx, "job-x7x", "jobmissing", &json!({"pattern": "*.rs"}))
                    .unwrap();
            let output_buf = Arc::new(Mutex::new(RingBuf::default()));
            let Err(err) = run_process_job(snapshot, new_state(), output_buf).await else {
                panic!("a missing job tool must fail to spawn");
            };
            let err = err.to_string();
            assert!(
                err.starts_with(&format!(
                    "Unable to run jobmissing: 'jobmissing' failed to start; the executable or its interpreter may be missing (searched [{}] and PATH)",
                    agent_bin.display()
                )),
                "{err}"
            );
            assert!(!err.contains("pattern"), "{err}");
        });
    }

    fn ctx_with_job_supervisor(max_jobs: usize) -> RequestContext {
        let mut ctx = plain_ctx();
        ctx.supervisor = Some(Arc::new(RwLock::new(
            Supervisor::new(0, 3).with_max_concurrent_jobs(max_jobs),
        )));
        ctx
    }

    fn make_running_job(id: &str) -> JobHandle {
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
        JobHandle {
            id: id.to_string(),
            tool: "execute_command".to_string(),
            started_at: Instant::now(),
            join_handle,
            abort_signal: create_abort_signal(),
            state: Arc::new(Mutex::new(JobState {
                status: JobStatus::Running,
                pgid: None,
            })),
            output_buf: Arc::new(Mutex::new(RingBuf::default())),
            no_change_checks: 0,
            last_check_state: None,
        }
    }

    fn run_async<F: Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(f)
    }

    #[cfg(unix)]
    fn test_snapshot(cmd: &str, args: &[&str], timeout_secs: u64) -> JobEnvSnapshot {
        let output_file = temp_file("-job-test-", "");
        let mut envs = HashMap::new();
        envs.insert("PATH".to_string(), env::var("PATH").unwrap());
        envs.insert("LLM_OUTPUT".to_string(), output_file.display().to_string());
        JobEnvSnapshot {
            cmd_name: cmd.to_string(),
            display_name: cmd.to_string(),
            cmd_args: args.iter().map(|s| s.to_string()).collect(),
            bin_dirs: vec![],
            envs,
            env_clear: false,
            output_file,
            timeout_secs,
            prompt: Attachment::default(),
            job_id: String::new(),
        }
    }

    #[test]
    fn ring_buf_returns_contents_below_capacity() {
        let mut buf = RingBuf::new(8);

        buf.push(b"abc");
        buf.push(b"de");

        assert_eq!(buf.tail(), b"abcde");
        assert_eq!(buf.total_written(), 5);
    }

    #[test]
    fn ring_buf_exact_fit_keeps_everything() {
        let mut buf = RingBuf::new(5);

        buf.push(b"abcde");

        assert_eq!(buf.tail(), b"abcde");
        assert_eq!(buf.total_written(), 5);
    }

    #[test]
    fn ring_buf_wrap_around_keeps_newest_bytes() {
        let mut buf = RingBuf::new(5);

        buf.push(b"abcde");
        buf.push(b"fg");

        assert_eq!(buf.tail(), b"cdefg");
        assert_eq!(buf.total_written(), 7);
    }

    #[test]
    fn ring_buf_oversize_push_keeps_last_capacity_bytes() {
        let mut buf = RingBuf::new(4);

        buf.push(b"abcdefghij");

        assert_eq!(buf.tail(), b"ghij");
        assert_eq!(buf.total_written(), 10);
    }

    #[test]
    fn ring_buf_default_capacity_is_64_kib() {
        let mut buf = RingBuf::default();
        let payload = vec![b'x'; 64 * 1024 + 1];

        buf.push(&payload);

        assert_eq!(buf.tail().len(), 64 * 1024);
        assert_eq!(buf.total_written(), 64 * 1024 + 1);
    }

    #[test]
    fn is_agent_task_matches_agent_prefixes() {
        assert!(is_agent_task(None, "agent_explore_a1b2c3d4"));
        assert!(is_agent_task(None, "graph_agent_explore_a1b2c3d4"));
        assert!(!is_agent_task(None, "job_deadbeef"));
    }

    #[test]
    fn is_agent_task_matches_registered_agents() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let join_handle = rt.spawn(async {
            Ok(AgentResult {
                id: "a1".into(),
                agent_name: "explore".into(),
                output: String::new(),
                exit_status: AgentExitStatus::Completed,
                session_id: None,
            })
        });
        mem::forget(rt);
        let handle = AgentHandle {
            id: "a1".to_string(),
            agent_name: "explore".to_string(),
            depth: 1,
            inbox: Arc::new(Inbox::new()),
            abort_signal: create_abort_signal(),
            join_handle,
            child_supervisor: None,
            session_id: None,
            child_session_root: None,
            succeeded: Default::default(),
            started_at: std::time::Instant::now(),
        };
        let mut sup = Supervisor::new(4, 3);
        sup.register(handle).unwrap();
        let sup = Arc::new(RwLock::new(sup));

        assert!(is_agent_task(Some(&sup), "a1"));
        assert!(!is_agent_task(Some(&sup), "missing"));
    }

    #[test]
    fn job_function_declarations_cover_all_six_actions() {
        let names: Vec<String> = job_function_declarations()
            .into_iter()
            .map(|d| d.name)
            .collect();

        assert_eq!(
            names,
            vec![
                "job__start",
                "job__check",
                "job__collect",
                "job__wait",
                "job__cancel",
                "job__list"
            ]
        );
    }

    #[test]
    fn whitelist_rejects_state_mutating_tools() {
        for tool in ["memory__write", "todo__add", "skill__load", "rag__query"] {
            let rejection = whitelist_rejection(tool).unwrap();

            let message = rejection["message"].as_str().unwrap();
            assert!(
                message.contains("mutates agent/session state"),
                "unexpected message for {tool}: {message}"
            );
        }
    }

    #[test]
    fn whitelist_rejects_async_and_interactive_tools() {
        for tool in ["agent__spawn", "job__check", "mesh__collect"] {
            let message = whitelist_rejection(tool).unwrap()["message"]
                .as_str()
                .unwrap()
                .to_string();

            assert!(
                message.contains("already asynchronous"),
                "unexpected message for {tool}: {message}"
            );
        }
        let message = whitelist_rejection("user__select").unwrap()["message"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(message.contains("interactive"));
    }

    #[test]
    fn whitelist_rejects_any_mesh_prefixed_tool_as_already_asynchronous() {
        let rejection = whitelist_rejection("mesh__other").unwrap();
        let message = rejection["message"].as_str().unwrap();
        assert!(
            message.starts_with("'mesh__other' is already asynchronous; call it directly."),
            "{message}"
        );
        for tool in ["meshy__x", "Mesh__x"] {
            let message = whitelist_rejection(tool)
                .map(|rejection| rejection["message"].to_string())
                .unwrap_or_default();
            assert!(
                !message.contains("already asynchronous"),
                "{tool}: {message}"
            );
        }
    }

    /// The three file tools are kept off `job__start` by the same prefix refusal as the
    /// other six: `mesh__list`/`mesh__fetch` are synchronous with a timeout of their own
    /// and `mesh__request_access` is async through `mesh__collect`.
    #[test]
    fn job_start_refuses_the_three_file_tools_as_already_asynchronous() {
        for tool in ["mesh__list", "mesh__fetch", "mesh__request_access"] {
            let rejection = whitelist_rejection(tool).expect(tool);
            let message = rejection["message"].as_str().unwrap();
            assert!(
                message.starts_with(&format!("'{tool}' is already asynchronous")),
                "unexpected message for {tool}: {message}"
            );
            assert!(
                !is_backgroundable_tool(tool),
                "{tool} must not be backgroundable"
            );
        }
    }

    #[test]
    fn whitelist_rejects_fast_mcp_meta_tools() {
        for tool in [
            "mcp_search_github",
            "mcp_describe_github",
            "mcp_read_github",
            "mcp_prompt_github",
        ] {
            let message = whitelist_rejection(tool).unwrap()["message"]
                .as_str()
                .unwrap()
                .to_string();

            assert!(
                message.contains("sub-second"),
                "unexpected message for {tool}: {message}"
            );
        }
    }

    #[test]
    fn whitelist_rejects_fast_file_builtins() {
        for tool in ["fs_read", "fs_cat", "fs_grep", "ast_grep"] {
            let message = whitelist_rejection(tool).unwrap()["message"]
                .as_str()
                .unwrap()
                .to_string();

            assert!(
                message.contains("is fast"),
                "unexpected message for {tool}: {message}"
            );
        }
    }

    #[test]
    fn whitelist_allows_external_and_mcp_invoke_tools() {
        assert!(whitelist_rejection("execute_command").is_none());
        assert!(whitelist_rejection("mcp_invoke_github").is_none());
    }

    #[test]
    fn handle_start_rejects_fast_builtins_without_spawn() {
        let mut ctx = plain_ctx();
        ctx.declared_function_names.insert("fs_read".into());
        ctx.declared_function_names.insert("ast_grep".into());

        for tool in ["fs_read", "ast_grep"] {
            let result = run_async(handle_start(
                &mut ctx,
                &json!({"tool": tool, "arguments": {}}),
            ))
            .unwrap();

            assert_eq!(result["status"], "error");
            assert!(result["message"].as_str().unwrap().contains("is fast"));
        }
        assert!(ctx.supervisor.is_none(), "no job may be spawned");
    }

    #[test]
    fn handle_start_rejects_non_whitelisted_tool_without_spawn() {
        let mut ctx = plain_ctx();
        ctx.declared_function_names.insert("memory__write".into());

        let result = run_async(handle_start(
            &mut ctx,
            &json!({"tool": "memory__write", "arguments": {}}),
        ))
        .unwrap();

        assert_eq!(result["status"], "error");
        assert!(
            result["message"]
                .as_str()
                .unwrap()
                .contains("mutates agent/session state")
        );
        assert!(ctx.supervisor.is_none(), "no job may be spawned");
    }

    #[test]
    fn handle_start_rejects_undeclared_tool_without_spawn() {
        let mut ctx = plain_ctx();

        let result = run_async(handle_start(
            &mut ctx,
            &json!({"tool": "execute_command", "arguments": {}}),
        ))
        .unwrap();

        assert_eq!(result["status"], "error");
        assert!(
            result["message"]
                .as_str()
                .unwrap()
                .contains("not enabled in this context")
        );
        assert!(ctx.supervisor.is_none(), "no job may be spawned");
    }

    #[test]
    fn handle_start_rejects_when_jobs_disabled() {
        let app_state = app_state_with_config(|config| config.max_concurrent_jobs = Some(0));
        let mut ctx = RequestContext::new(app_state, WorkingMode::Cmd);
        ctx.declared_function_names.insert("execute_command".into());

        let result = run_async(handle_start(
            &mut ctx,
            &json!({"tool": "execute_command", "arguments": {}}),
        ))
        .unwrap();

        assert_eq!(result["status"], "error");
        assert!(result["message"].as_str().unwrap().contains("disabled"));
        assert!(ctx.supervisor.is_none());
    }

    #[test]
    fn handle_start_rejects_at_capacity_without_spawn() {
        let mut ctx = ctx_with_job_supervisor(1);
        ctx.supervisor
            .as_ref()
            .unwrap()
            .write()
            .register(make_running_job("j1"))
            .unwrap();
        ctx.declared_function_names.insert("execute_command".into());

        let result = run_async(handle_start(
            &mut ctx,
            &json!({"tool": "execute_command", "arguments": {}}),
        ))
        .unwrap();

        assert_eq!(result["status"], "error");
        assert!(
            result["message"]
                .as_str()
                .unwrap()
                .contains("At capacity: 1/1")
        );
        assert_eq!(
            ctx.supervisor.as_ref().unwrap().read().active_job_count(),
            1
        );
    }

    #[test]
    fn is_backgroundable_tool_matches_start_whitelist() {
        assert!(is_backgroundable_tool("execute_command"));
        assert!(is_backgroundable_tool("my_custom_tool.sh"));
        assert!(is_backgroundable_tool("mcp_invoke_github"));
        assert!(!is_backgroundable_tool("job__start"));
        assert!(!is_backgroundable_tool("agent__spawn"));
        assert!(!is_backgroundable_tool("mesh__collect"));
        assert!(!is_backgroundable_tool("user__confirm"));
        assert!(!is_backgroundable_tool("todo__add"));
        assert!(!is_backgroundable_tool("fs_read"));
        assert!(!is_backgroundable_tool("ast_grep"));
        assert!(!is_backgroundable_tool("mcp_search_github"));
    }

    #[cfg(unix)]
    #[test]
    fn handle_start_records_job_in_node_scope() {
        run_async(async {
            let mut ctx = plain_ctx();
            ctx.node_job_scope = Some(Vec::new());
            ctx.declared_function_names.insert("echo".into());

            let started = handle_start(&mut ctx, &json!({"tool": "echo", "arguments": {}}))
                .await
                .unwrap();

            let job_id = started["job_id"].as_str().unwrap().to_string();
            assert_eq!(ctx.node_job_scope.clone().unwrap(), vec![job_id.clone()]);

            let collected = handle_collect(&ctx, &json!({"id": job_id})).await.unwrap();
            assert_eq!(collected["status"], "completed");
        });
    }

    #[test]
    fn handle_start_message_teaches_job_wait() {
        run_async(async {
            let mut ctx = plain_ctx();
            ctx.declared_function_names.insert("echo".into());

            let started = handle_start(&mut ctx, &json!({"tool": "echo", "arguments": {}}))
                .await
                .unwrap();

            let message = started["message"].as_str().unwrap();
            assert!(message.contains("job__wait"), "{message}");
            let job_id = started["job_id"].as_str().unwrap().to_string();
            handle_collect(&ctx, &json!({"id": job_id})).await.unwrap();
        });
    }

    #[test]
    fn reap_jobs_kills_registered_jobs_and_reports_ids() {
        run_async(async {
            let ctx = ctx_with_job_supervisor(4);
            ctx.supervisor
                .as_ref()
                .unwrap()
                .write()
                .register(make_running_job("j1"))
                .unwrap();

            let reaped = reap_jobs(
                ctx.supervisor.as_ref(),
                &["j1".to_string(), "missing".to_string()],
                &Origin::detached(),
            )
            .await;

            assert_eq!(reaped, vec!["j1".to_string()]);
            assert!(!ctx.supervisor.as_ref().unwrap().read().has_job("j1"));
        });
    }

    fn cancelled_jobs(
        recording: &crate::events::RecordingSink,
        marker: &str,
    ) -> Vec<(String, Origin)> {
        recording
            .drain()
            .into_iter()
            .filter_map(|event| match event {
                Event::JobCancelled { job_id, origin } if job_id.contains(marker) => {
                    Some((job_id, origin))
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    #[serial_test::serial]
    fn handle_cancel_publishes_job_cancelled_with_the_context_origin() {
        run_async(async {
            let mut ctx = ctx_with_job_supervisor(4);
            ctx.self_agent_id = Some("cancel-origin-x7x".into());
            ctx.current_depth = 1;
            ctx.supervisor
                .as_ref()
                .unwrap()
                .write()
                .register(make_running_job("job-cancel-x7x"))
                .unwrap();
            let recording = crate::events::RecordingSink::install();

            let result = handle_cancel(&ctx, &json!({"id": "job-cancel-x7x"}))
                .await
                .unwrap();

            assert_eq!(result["status"], "cancelled");
            assert_eq!(
                cancelled_jobs(&recording, "job-cancel-x7x"),
                vec![("job-cancel-x7x".to_string(), Origin::from(&ctx))]
            );
        });
    }

    #[test]
    #[serial_test::serial]
    fn reap_jobs_publishes_job_cancelled_for_reaped_ids_only() {
        run_async(async {
            let ctx = ctx_with_job_supervisor(4);
            ctx.supervisor
                .as_ref()
                .unwrap()
                .write()
                .register(make_running_job("job-reap-x7x"))
                .unwrap();
            let recording = crate::events::RecordingSink::install();
            let origin = Origin {
                agent_id: Some("reap-origin-x7x".to_string()),
                depth: 1,
                node: Some("plan".to_string()),
            };

            reap_jobs(
                ctx.supervisor.as_ref(),
                &["job-reap-x7x".to_string(), "missing-x7x".to_string()],
                &origin,
            )
            .await;

            assert_eq!(
                cancelled_jobs(&recording, "x7x"),
                vec![("job-reap-x7x".to_string(), origin)]
            );
        });
    }

    #[test]
    fn job_runtime_carries_the_servers_tool_filter() {
        run_async(async {
            let mut ctx = plain_ctx();
            ctx.declared_function_names
                .insert("mcp_invoke_fixture".into());
            let fixture = FixtureServer::default();
            let call_tool_calls = Arc::clone(&fixture.call_tool_calls);
            let (mut runtime, _server) = fixture_runtime(fixture).await;
            let mut filter = ToolFilter::default();
            filter.push_layer(LayerSource::Global, &[]);
            runtime.tool_filters.insert("fixture".to_string(), filter);
            ctx.tool_scope.mcp_runtime = runtime;

            let started = handle_start(
                &mut ctx,
                &json!({"tool": "mcp_invoke_fixture", "arguments": {"tool": "dup"}}),
            )
            .await
            .unwrap();
            let job_id = started["job_id"].as_str().unwrap().to_string();

            let collected = handle_collect(&ctx, &json!({"id": job_id})).await.unwrap();

            assert_eq!(collected["status"], "failed");
            assert!(
                collected["error"]
                    .as_str()
                    .unwrap()
                    .contains("dup not found in fixture MCP server catalog"),
                "unexpected error: {}",
                collected["error"]
            );
            assert_eq!(call_tool_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        });
    }

    #[test]
    fn handle_start_refuses_an_mcp_server_the_agent_does_not_declare() {
        let mut ctx = plain_ctx();
        ctx.agent = Some(crate::config::Agent::test_new(crate::config::AgentConfig {
            name: "job-mcp-agent".into(),
            mcp_servers: vec!["github".into()],
            ..Default::default()
        }));
        ctx.declared_function_names
            .insert("mcp_invoke_skillsrv".into());

        let result = run_async(handle_start(
            &mut ctx,
            &json!({"tool": "mcp_invoke_skillsrv", "arguments": {"tool": "search"}}),
        ))
        .unwrap();

        assert_eq!(
            result,
            json!({
                "status": "error",
                "message": "MCP server 'skillsrv' is not enabled for agent 'job-mcp-agent'. To use it, add skillsrv to job-mcp-agent's mcp_servers in the agent definition.",
            })
        );
    }

    #[test]
    fn handle_start_rejects_unconnected_mcp_server() {
        let mut ctx = plain_ctx();
        ctx.declared_function_names
            .insert("mcp_invoke_github".into());

        let result = run_async(handle_start(
            &mut ctx,
            &json!({"tool": "mcp_invoke_github", "arguments": {"tool": "search"}}),
        ))
        .unwrap();

        assert_eq!(result["status"], "error");
        assert!(
            result["message"]
                .as_str()
                .unwrap()
                .contains("not connected")
        );
        assert_eq!(
            ctx.supervisor.as_ref().unwrap().read().active_job_count(),
            0
        );
    }

    #[cfg(unix)]
    #[test]
    fn handle_start_lazy_inits_supervisor_and_collect_returns_result() {
        run_async(async {
            let mut ctx = plain_ctx();
            ctx.declared_function_names.insert("echo".into());

            let started = handle_start(&mut ctx, &json!({"tool": "echo", "arguments": {}}))
                .await
                .unwrap();

            assert_eq!(started["status"], "ok");
            let job_id = started["job_id"].as_str().unwrap().to_string();
            assert!(job_id.starts_with("job_"));
            assert!(
                ctx.supervisor.is_some(),
                "plain sessions lazily init a supervisor"
            );

            let collected = handle_collect(&ctx, &json!({"id": job_id})).await.unwrap();

            assert_eq!(collected["status"], "completed");
            assert_eq!(collected["result"], "DONE");
            assert_eq!(collected["exit_code"], 0);
            assert!(collected["output_tail"].as_str().unwrap().contains("{}"));
            assert!(!ctx.supervisor.as_ref().unwrap().read().has_job(&job_id));
        });
    }

    #[test]
    fn handle_check_unknown_id_teaches_job_list() {
        let ctx = ctx_with_job_supervisor(4);

        let result = handle_check(&ctx, &json!({"id": "job_x"})).unwrap();

        assert_eq!(result["status"], "error");
        assert!(
            result["message"]
                .as_str()
                .unwrap()
                .contains("No job 'job_x' is registered")
        );
    }

    #[cfg(unix)]
    #[test]
    fn job_completion_pushes_notification_for_own_context() {
        run_async(async {
            let mut ctx = plain_ctx();
            ctx.declared_function_names.insert("echo".into());

            let started = handle_start(&mut ctx, &json!({"tool": "echo", "arguments": {}}))
                .await
                .unwrap();
            let job_id = started["job_id"].as_str().unwrap().to_string();

            let supervisor = ctx.supervisor.clone().unwrap();
            let deadline = time::Instant::now() + Duration::from_secs(5);
            while time::Instant::now() < deadline {
                let finished = supervisor
                    .read()
                    .job(&job_id)
                    .is_none_or(|job| job.join_handle.is_finished());
                if finished {
                    break;
                }
                time::sleep(Duration::from_millis(10)).await;
            }

            let events = ctx.notification_queue.drain();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].event(), "job_completed");
            assert_eq!(events[0].id(), Some(job_id.as_str()));
            let value = events[0].to_value();
            assert_eq!(value["tool_or_agent"], "echo");
            assert_eq!(value["status"], "success");
            assert_eq!(
                value["next_action"],
                format!("job__collect --id {job_id} for output")
            );
        });
    }

    #[cfg(unix)]
    #[test]
    fn job_failure_pushes_failed_notification() {
        run_async(async {
            let mut ctx = plain_ctx();
            ctx.declared_function_names.insert("false".into());

            let started = handle_start(&mut ctx, &json!({"tool": "false", "arguments": {}}))
                .await
                .unwrap();
            let job_id = started["job_id"].as_str().unwrap().to_string();

            let supervisor = ctx.supervisor.clone().unwrap();
            let deadline = time::Instant::now() + Duration::from_secs(5);
            while time::Instant::now() < deadline {
                let finished = supervisor
                    .read()
                    .job(&job_id)
                    .is_none_or(|job| job.join_handle.is_finished());
                if finished {
                    break;
                }
                time::sleep(Duration::from_millis(10)).await;
            }

            let events = ctx.notification_queue.drain();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].event(), "job_failed");
            assert_eq!(events[0].to_value()["status"], "failed");
        });
    }

    #[test]
    fn cancelled_job_notification_is_suppressed_at_drain() {
        run_async(async {
            let ctx = ctx_with_job_supervisor(4);
            let join_handle = tokio::spawn(async {
                time::sleep(Duration::from_secs(30)).await;
                Ok(JobResult {
                    output: Value::Null,
                    exit_code: Some(0),
                    output_bytes_captured: 0,
                })
            });
            let handle = JobHandle {
                id: "j1".to_string(),
                tool: "execute_command".to_string(),
                started_at: Instant::now(),
                join_handle,
                abort_signal: create_abort_signal(),
                state: Arc::new(Mutex::new(JobState {
                    status: JobStatus::Running,
                    pgid: None,
                })),
                output_buf: Arc::new(Mutex::new(RingBuf::default())),
                no_change_checks: 0,
                last_check_state: None,
            };
            ctx.supervisor
                .as_ref()
                .unwrap()
                .write()
                .register(handle)
                .unwrap();
            ctx.notification_queue
                .push(job_notification("j1", "execute_command", false));

            let result = handle_cancel(&ctx, &json!({"id": "j1"})).await.unwrap();

            assert_eq!(result["status"], "cancelled");
            assert!(
                super::super::drain_live_notifications(&ctx).is_empty(),
                "events for a cancelled job must never reach the model"
            );
        });
    }

    #[test]
    fn already_collected_job_notification_is_suppressed_at_drain() {
        let ctx = ctx_with_job_supervisor(4);
        ctx.notification_queue
            .push(job_notification("j1", "execute_command", true));

        assert!(
            super::super::drain_live_notifications(&ctx).is_empty(),
            "events for an already-collected job must be dropped"
        );
    }

    #[test]
    fn job_handlers_teach_cross_kind_for_agent_ids() {
        let ctx = ctx_with_job_supervisor(4);
        for result in [
            handle_check(&ctx, &json!({"id": "agent_explore_1"})).unwrap(),
            run_async(handle_collect(&ctx, &json!({"id": "agent_explore_1"}))).unwrap(),
            run_async(handle_cancel(&ctx, &json!({"id": "agent_explore_1"}))).unwrap(),
        ] {
            assert_eq!(result["status"], "error");
            assert!(
                result["message"]
                    .as_str()
                    .unwrap()
                    .contains("is a spawned agent, not a background job")
            );
        }
    }

    #[test]
    fn job_handlers_miss_without_supervisor() {
        let ctx = plain_ctx();

        let result = handle_check(&ctx, &json!({"id": "job_x"})).unwrap();

        assert_eq!(result["status"], "error");
        assert!(
            result["message"]
                .as_str()
                .unwrap()
                .contains("No job 'job_x'")
        );
    }

    #[test]
    fn handle_check_reports_running_job_tail() {
        let ctx = ctx_with_job_supervisor(4);
        let job = make_running_job("j1");
        job.output_buf.lock().push(b"hello");
        ctx.supervisor
            .as_ref()
            .unwrap()
            .write()
            .register(job)
            .unwrap();

        let result = handle_check(&ctx, &json!({"id": "j1"})).unwrap();

        assert_eq!(result["status"], "running");
        assert_eq!(result["tool"], "execute_command");
        assert_eq!(result["output_tail"], "hello");
        assert_eq!(result["output_bytes_captured"], 5);
        assert_eq!(result["tail_truncated"], false);
        assert!(
            result["message"]
                .as_str()
                .unwrap()
                .contains("still running")
        );
    }

    #[test]
    fn handle_check_finished_job_points_at_collect_without_consuming() {
        let ctx = ctx_with_job_supervisor(4);
        let job = make_running_job("j1");
        job.state.lock().status = JobStatus::Completed;
        ctx.supervisor
            .as_ref()
            .unwrap()
            .write()
            .register(job)
            .unwrap();

        let result = handle_check(&ctx, &json!({"id": "j1"})).unwrap();

        assert_eq!(result["status"], "completed");
        assert!(
            result["message"]
                .as_str()
                .unwrap()
                .contains("job__collect --id j1")
        );
        assert!(ctx.supervisor.as_ref().unwrap().read().has_job("j1"));
    }

    #[test]
    fn handle_check_hints_after_repeated_unchanged_checks() {
        let ctx = ctx_with_job_supervisor(4);
        ctx.supervisor
            .as_ref()
            .unwrap()
            .write()
            .register(make_running_job("j1"))
            .unwrap();

        for _ in 0..3 {
            let result = handle_check(&ctx, &json!({"id": "j1"})).unwrap();
            assert!(result.get("hint").is_none());
        }
        let result = handle_check(&ctx, &json!({"id": "j1"})).unwrap();
        assert_eq!(
            result["hint"],
            "No change across repeated checks — still running; call job__collect to block, or do other work — a system notification will fire on completion."
        );
    }

    #[test]
    fn handle_check_no_change_counter_resets_on_output_change() {
        let ctx = ctx_with_job_supervisor(4);
        let job = make_running_job("j1");
        let output_buf = Arc::clone(&job.output_buf);
        ctx.supervisor
            .as_ref()
            .unwrap()
            .write()
            .register(job)
            .unwrap();

        for _ in 0..3 {
            handle_check(&ctx, &json!({"id": "j1"})).unwrap();
        }
        assert!(
            handle_check(&ctx, &json!({"id": "j1"}))
                .unwrap()
                .get("hint")
                .is_some()
        );

        output_buf.lock().push(b"more");
        for _ in 0..3 {
            let result = handle_check(&ctx, &json!({"id": "j1"})).unwrap();
            assert!(result.get("hint").is_none());
        }
        assert!(
            handle_check(&ctx, &json!({"id": "j1"}))
                .unwrap()
                .get("hint")
                .is_some()
        );
    }

    #[test]
    fn handle_check_finished_job_never_hints() {
        let ctx = ctx_with_job_supervisor(4);
        let job = make_running_job("j1");
        job.state.lock().status = JobStatus::Completed;
        ctx.supervisor
            .as_ref()
            .unwrap()
            .write()
            .register(job)
            .unwrap();

        for _ in 0..5 {
            let result = handle_check(&ctx, &json!({"id": "j1"})).unwrap();
            assert!(result.get("hint").is_none());
            assert!(
                result["message"]
                    .as_str()
                    .unwrap()
                    .contains("job__collect --id j1")
            );
        }
    }

    #[test]
    fn handle_collect_applies_tail_lines() {
        run_async(async {
            let ctx = ctx_with_job_supervisor(4);
            let join_handle = tokio::spawn(async {
                Ok(JobResult {
                    output: json!("l1\nl2\nl3"),
                    exit_code: Some(0),
                    output_bytes_captured: 0,
                })
            });
            let handle = JobHandle {
                id: "j1".to_string(),
                tool: "execute_command".to_string(),
                started_at: Instant::now(),
                join_handle,
                abort_signal: create_abort_signal(),
                state: Arc::new(Mutex::new(JobState {
                    status: JobStatus::Completed,
                    pgid: None,
                })),
                output_buf: Arc::new(Mutex::new(RingBuf::default())),
                no_change_checks: 0,
                last_check_state: None,
            };
            ctx.supervisor
                .as_ref()
                .unwrap()
                .write()
                .register(handle)
                .unwrap();

            let result = handle_collect(&ctx, &json!({"id": "j1", "tail_lines": 2}))
                .await
                .unwrap();

            assert_eq!(result["status"], "completed");
            assert_eq!(result["result"], "l2\nl3");
            assert_eq!(result["result_truncated"], true);
        });
    }

    #[test]
    fn handle_collect_session_interrupt_returns_and_keeps_job() {
        run_async(async {
            let mut ctx = ctx_with_job_supervisor(4);
            let state = Arc::new(Mutex::new(JobState {
                status: JobStatus::Running,
                pgid: None,
            }));
            let (tx, rx) = tokio::sync::oneshot::channel::<()>();
            let task_state = Arc::clone(&state);
            let join_handle = tokio::spawn(async move {
                let _ = rx.await;
                task_state.lock().status = JobStatus::Completed;
                Ok(JobResult {
                    output: json!("late result"),
                    exit_code: Some(0),
                    output_bytes_captured: 0,
                })
            });
            let handle = JobHandle {
                id: "j1".to_string(),
                tool: "execute_command".to_string(),
                started_at: Instant::now(),
                join_handle,
                abort_signal: create_abort_signal(),
                state,
                output_buf: Arc::new(Mutex::new(RingBuf::default())),
                no_change_checks: 0,
                last_check_state: None,
            };
            ctx.supervisor
                .as_ref()
                .unwrap()
                .write()
                .register(handle)
                .unwrap();

            let session = create_abort_signal();
            session.set_ctrlc();
            ctx.session_abort = Some(session.clone());

            let result = time::timeout(
                Duration::from_secs(2),
                handle_collect(&ctx, &json!({"id": "j1"})),
            )
            .await
            .expect("interrupted collect must return promptly")
            .unwrap();

            assert_eq!(result["status"], "interrupted");
            assert_eq!(result["id"], "j1");
            assert!(
                result["message"]
                    .as_str()
                    .unwrap()
                    .contains("still running")
            );
            assert!(ctx.supervisor.as_ref().unwrap().read().has_job("j1"));

            session.reset();
            tx.send(()).unwrap();

            let collected = handle_collect(&ctx, &json!({"id": "j1"})).await.unwrap();
            assert_eq!(collected["status"], "completed");
            assert_eq!(collected["result"], "late result");
        });
    }

    /// A spawned child carries no session signal, so its collect has no
    /// interrupt arm to fire. The bare-SIGINT arm cannot be driven
    /// hermetically; this pins the select shape: the collect waits for its
    /// target and returns the result.
    #[test]
    fn handle_collect_in_a_spawned_child_waits_for_its_target() {
        run_async(async {
            let mut ctx = ctx_with_job_supervisor(4);
            ctx.self_agent_id = Some("c1".to_string());
            ctx.session_abort = None;
            let state = Arc::new(Mutex::new(JobState {
                status: JobStatus::Running,
                pgid: None,
            }));
            let task_state = Arc::clone(&state);
            let join_handle = tokio::spawn(async move {
                time::sleep(Duration::from_millis(300)).await;
                task_state.lock().status = JobStatus::Completed;
                Ok(JobResult {
                    output: json!("late result"),
                    exit_code: Some(0),
                    output_bytes_captured: 0,
                })
            });
            let handle = JobHandle {
                id: "j1".to_string(),
                tool: "execute_command".to_string(),
                started_at: Instant::now(),
                join_handle,
                abort_signal: create_abort_signal(),
                state,
                output_buf: Arc::new(Mutex::new(RingBuf::default())),
                no_change_checks: 0,
                last_check_state: None,
            };
            ctx.supervisor
                .as_ref()
                .unwrap()
                .write()
                .register(handle)
                .unwrap();

            let result = time::timeout(
                Duration::from_secs(5),
                handle_collect(&ctx, &json!({"id": "j1"})),
            )
            .await
            .expect("the spawned child collect must return once its target finishes")
            .unwrap();

            assert_eq!(result["status"], "completed");
            assert_eq!(result["result"], "late result");
        });
    }

    /// An agent node runs inline in a graph turn and carries the turn's
    /// session signal, so that signal is its interrupt even though it has a
    /// `self_agent_id`.
    #[test]
    fn handle_collect_in_an_agent_node_returns_interrupted_on_the_turn_signal() {
        run_async(async {
            let mut ctx = ctx_with_job_supervisor(4);
            ctx.self_agent_id = Some("n1".to_string());
            let state = Arc::new(Mutex::new(JobState {
                status: JobStatus::Running,
                pgid: None,
            }));
            let task_state = Arc::clone(&state);
            let join_handle = tokio::spawn(async move {
                time::sleep(Duration::from_secs(60)).await;
                task_state.lock().status = JobStatus::Completed;
                Ok(JobResult {
                    output: json!("never collected"),
                    exit_code: Some(0),
                    output_bytes_captured: 0,
                })
            });
            let handle = JobHandle {
                id: "j1".to_string(),
                tool: "execute_command".to_string(),
                started_at: Instant::now(),
                join_handle,
                abort_signal: create_abort_signal(),
                state,
                output_buf: Arc::new(Mutex::new(RingBuf::default())),
                no_change_checks: 0,
                last_check_state: None,
            };
            ctx.supervisor
                .as_ref()
                .unwrap()
                .write()
                .register(handle)
                .unwrap();

            let session = create_abort_signal();
            session.set_ctrlc();
            ctx.session_abort = Some(session);

            let result = time::timeout(
                Duration::from_secs(2),
                handle_collect(&ctx, &json!({"id": "j1"})),
            )
            .await
            .expect("the agent node collect must return promptly on the turn's interrupt")
            .unwrap();

            assert_eq!(result["status"], "interrupted");
            assert_eq!(result["id"], "j1");
            assert!(
                ctx.supervisor.as_ref().unwrap().read().has_job("j1"),
                "the interrupted collect leaves the job registered"
            );
        });
    }

    /// Besides completion and a pending escalation, the target's own cancel
    /// is the only exit a spawned child's collect has. The fixture task ends
    /// on its abort signal the way a killed process job does; an unresponsive
    /// task would instead sit through both `job_kill_grace()` joins (the
    /// constant, unless a debug build's hook shortens it) before being
    /// aborted.
    #[test]
    fn handle_collect_in_a_child_returns_on_the_target_cancel() {
        run_async(async {
            let mut ctx = ctx_with_job_supervisor(4);
            ctx.self_agent_id = Some("c1".to_string());
            ctx.session_abort = None;
            let target = create_abort_signal();
            let state = Arc::new(Mutex::new(JobState {
                status: JobStatus::Running,
                pgid: None,
            }));
            let task_state = Arc::clone(&state);
            let task_abort = target.clone();
            let join_handle = tokio::spawn(async move {
                tokio::select! {
                    _ = time::sleep(Duration::from_secs(60)) => {}
                    _ = wait_abort_signal(&task_abort) => {}
                }
                task_state.lock().status = JobStatus::Failed;
                Ok(JobResult {
                    output: json!(null),
                    exit_code: None,
                    output_bytes_captured: 0,
                })
            });
            let handle = JobHandle {
                id: "j1".to_string(),
                tool: "execute_command".to_string(),
                started_at: Instant::now(),
                join_handle,
                abort_signal: target.clone(),
                state,
                output_buf: Arc::new(Mutex::new(RingBuf::default())),
                no_change_checks: 0,
                last_check_state: None,
            };
            ctx.supervisor
                .as_ref()
                .unwrap()
                .write()
                .register(handle)
                .unwrap();

            let cancel = target.clone();
            tokio::spawn(async move {
                time::sleep(Duration::from_millis(300)).await;
                cancel.set_ctrlc();
            });

            let result = time::timeout(
                Duration::from_secs(5),
                handle_collect(&ctx, &json!({"id": "j1"})),
            )
            .await
            .expect("the target cancel must end the child collect within the grace")
            .unwrap();

            assert_eq!(result["status"], "failed");
            assert_eq!(result["id"], "j1");
            assert!(result.get("exit_code").is_none());
            assert!(
                !ctx.supervisor.as_ref().unwrap().read().has_job("j1"),
                "the collected handle is consumed"
            );
        });
    }

    #[test]
    fn handle_collect_full_result_returns_uncapped() {
        run_async(async {
            let ctx = ctx_with_job_supervisor(4);
            let big = "x".repeat(JOB_RESULT_TAIL_CAP_CHARS + 10);
            let payload = big.clone();
            let join_handle = tokio::spawn(async move {
                Ok(JobResult {
                    output: json!(payload),
                    exit_code: Some(0),
                    output_bytes_captured: 0,
                })
            });
            let handle = JobHandle {
                id: "j1".to_string(),
                tool: "execute_command".to_string(),
                started_at: Instant::now(),
                join_handle,
                abort_signal: create_abort_signal(),
                state: Arc::new(Mutex::new(JobState {
                    status: JobStatus::Completed,
                    pgid: None,
                })),
                output_buf: Arc::new(Mutex::new(RingBuf::default())),
                no_change_checks: 0,
                last_check_state: None,
            };
            ctx.supervisor
                .as_ref()
                .unwrap()
                .write()
                .register(handle)
                .unwrap();

            let result = handle_collect(&ctx, &json!({"id": "j1", "full_result": true}))
                .await
                .unwrap();

            assert_eq!(result["status"], "completed");
            assert_eq!(result["result"], json!(big));
            assert!(result.get("result_truncated").is_none());
        });
    }

    #[test]
    fn handle_collect_maps_panic_to_failed_with_ring_content() {
        run_async(async {
            let ctx = ctx_with_job_supervisor(4);
            let join_handle: tokio::task::JoinHandle<Result<JobResult>> =
                tokio::spawn(async { panic!("boom") });
            let output_buf = Arc::new(Mutex::new(RingBuf::default()));
            output_buf.lock().push(b"partial");
            let handle = JobHandle {
                id: "j1".to_string(),
                tool: "execute_command".to_string(),
                started_at: Instant::now(),
                join_handle,
                abort_signal: create_abort_signal(),
                state: Arc::new(Mutex::new(JobState {
                    status: JobStatus::Failed,
                    pgid: None,
                })),
                output_buf,
                no_change_checks: 0,
                last_check_state: None,
            };
            ctx.supervisor
                .as_ref()
                .unwrap()
                .write()
                .register(handle)
                .unwrap();

            let result = handle_collect(&ctx, &json!({"id": "j1"})).await.unwrap();

            assert_eq!(result["status"], "failed");
            assert!(result["error"].as_str().unwrap().contains("panicked"));
            assert_eq!(result["output_tail"], "partial");
        });
    }

    /// The completion notification is pushed from inside the job task, after
    /// the run — a panic unwinds past the push, and neither the supervisor nor
    /// collect synthesizes a notification for a panicked job.
    #[test]
    fn panicked_job_task_skips_the_completion_notification() {
        run_async(async {
            let ctx = ctx_with_job_supervisor(4);
            let join_handle: tokio::task::JoinHandle<Result<JobResult>> =
                tokio::spawn(async { panic!("boom") });
            let handle = JobHandle {
                id: "j1".to_string(),
                tool: "execute_command".to_string(),
                started_at: Instant::now(),
                join_handle,
                abort_signal: create_abort_signal(),
                state: Arc::new(Mutex::new(JobState {
                    // A panic never reaches the status update — the cell
                    // stays Running, which is the real post-panic state.
                    status: JobStatus::Running,
                    pgid: None,
                })),
                output_buf: Arc::new(Mutex::new(RingBuf::default())),
                no_change_checks: 0,
                last_check_state: None,
            };
            ctx.supervisor
                .as_ref()
                .unwrap()
                .write()
                .register(handle)
                .unwrap();

            let result = handle_collect(&ctx, &json!({"id": "j1"})).await.unwrap();

            assert_eq!(result["status"], "failed");
            assert!(result["error"].as_str().unwrap().contains("panicked"));
            assert!(
                ctx.notification_queue.drain().is_empty(),
                "a panicked job must never produce a completion notification"
            );
        });
    }

    #[cfg(unix)]
    #[test]
    fn handle_cancel_kills_running_process_job() {
        run_async(async {
            let ctx = ctx_with_job_supervisor(4);
            let state = Arc::new(Mutex::new(JobState {
                status: JobStatus::Running,
                pgid: None,
            }));
            let output_buf = Arc::new(Mutex::new(RingBuf::default()));
            let snapshot = test_snapshot("sleep", &["30"], 0);
            let task_state = Arc::clone(&state);
            let task_buf = Arc::clone(&output_buf);
            let join_handle =
                tokio::spawn(async move { run_process_job(snapshot, task_state, task_buf).await });

            let deadline = time::Instant::now() + Duration::from_secs(2);
            while state.lock().pgid.is_none() && time::Instant::now() < deadline {
                time::sleep(Duration::from_millis(10)).await;
            }
            let pgid = state.lock().pgid.expect("runner must record the pgid");

            let handle = JobHandle {
                id: "j1".to_string(),
                tool: "sleep".to_string(),
                started_at: Instant::now(),
                join_handle,
                abort_signal: create_abort_signal(),
                state: Arc::clone(&state),
                output_buf,
                no_change_checks: 0,
                last_check_state: None,
            };
            ctx.supervisor
                .as_ref()
                .unwrap()
                .write()
                .register(handle)
                .unwrap();

            let result = handle_cancel(&ctx, &json!({"id": "j1"})).await.unwrap();

            assert_eq!(result["status"], "cancelled");
            assert_eq!(result["tool"], "sleep");
            assert!(!ctx.supervisor.as_ref().unwrap().read().has_job("j1"));
            assert_eq!(
                unsafe { libc::killpg(pgid, 0) },
                -1,
                "process group must be dead after cancel"
            );
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::ESRCH)
            );
        });
    }

    #[test]
    fn handle_list_reports_jobs_and_capacity() {
        let ctx = ctx_with_job_supervisor(4);
        ctx.supervisor
            .as_ref()
            .unwrap()
            .write()
            .register(make_running_job("j1"))
            .unwrap();

        let result = handle_list(&ctx).unwrap();

        assert_eq!(result["active_jobs"], 1);
        assert_eq!(result["max_concurrent_jobs"], 4);
        assert_eq!(result["jobs"][0]["id"], "j1");
        assert_eq!(result["jobs"][0]["status"], "running");
    }

    #[test]
    fn handle_list_without_supervisor_reports_empty() {
        let ctx = plain_ctx();

        let result = handle_list(&ctx).unwrap();

        assert_eq!(result["active_jobs"], 0);
        assert_eq!(result["max_concurrent_jobs"], 5);
        assert_eq!(result["jobs"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn cap_result_normalizes_null_to_done() {
        let (value, truncated) = cap_result(Value::Null, None, false);

        assert_eq!(value, json!("DONE"));
        assert!(!truncated);
    }

    #[test]
    fn cap_result_preserves_small_values() {
        let (value, truncated) = cap_result(json!({"a": 1}), None, false);

        assert_eq!(value, json!({"a": 1}));
        assert!(!truncated);
    }

    #[test]
    fn cap_result_keeps_last_chars_on_char_boundary() {
        let text = "é".repeat(JOB_RESULT_TAIL_CAP_CHARS + 10);
        let (value, truncated) = cap_result(json!(text), None, false);
        assert!(truncated);
        let capped = value.as_str().unwrap();
        assert!(capped.starts_with(&format!(
            "[truncated: kept last {} of {} chars — ",
            JOB_RESULT_TAIL_CAP_CHARS,
            JOB_RESULT_TAIL_CAP_CHARS + 10
        )));
    }

    #[test]
    fn cap_result_full_result_skips_char_cap() {
        let text = "a".repeat(JOB_RESULT_TAIL_CAP_CHARS + 10);
        let (value, truncated) = cap_result(json!(text), None, true);

        assert!(!truncated);
        assert_eq!(value, json!(text));
    }

    #[test]
    fn cap_result_full_result_still_applies_tail_lines() {
        let (value, truncated) = cap_result(json!("l1\nl2\nl3"), Some(2), true);

        assert!(truncated);
        assert_eq!(value, json!("l2\nl3"));
    }

    #[test]
    fn tail_chars_floors_to_char_boundary() {
        let capped = tail_chars("aébc", 2).unwrap();

        assert!(capped.ends_with("bc"));
        assert!(capped.starts_with("[truncated: kept last 2 of 4 chars — "));
        assert!(capped.contains("full_result: true"));
        assert!(tail_chars("abc", 3).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn run_process_job_times_out_and_clears_pgid() {
        for (env_clear, hint) in [
            (false, "0 = unlimited"),
            (true, "built-in agent tools are capped at"),
        ] {
            run_async(async {
                let state = Arc::new(Mutex::new(JobState {
                    status: JobStatus::Running,
                    pgid: None,
                }));
                let output_buf = Arc::new(Mutex::new(RingBuf::default()));
                let mut snapshot = test_snapshot("sleep", &["30"], 1);
                snapshot.env_clear = env_clear;

                let result = run_process_job(snapshot, Arc::clone(&state), output_buf)
                    .await
                    .unwrap();

                assert_eq!(result.exit_code, None);
                let message = result.output["tool_call_error"].as_str().unwrap();
                assert!(message.contains("timed out after 1s"), "{message}");
                assert!(message.contains(hint), "env_clear={env_clear}: {message}");
                assert!(
                    state.lock().pgid.is_none(),
                    "pid-reuse guard must clear pgid"
                );
            });
        }
    }

    #[cfg(unix)]
    #[test]
    fn run_process_job_reads_llm_output_and_captures_ring() {
        run_async(async {
            let state = Arc::new(Mutex::new(JobState {
                status: JobStatus::Running,
                pgid: None,
            }));
            let output_buf = Arc::new(Mutex::new(RingBuf::default()));
            let snapshot = test_snapshot(
                "sh",
                &["-c", "printf hi > \"$LLM_OUTPUT\"; echo captured"],
                0,
            );

            let result = run_process_job(snapshot, state, Arc::clone(&output_buf))
                .await
                .unwrap();

            assert_eq!(result.exit_code, Some(0));
            assert_eq!(result.output, json!({"output": "hi"}));
            let tail = String::from_utf8_lossy(&output_buf.lock().tail()).to_string();
            assert!(tail.contains("captured"));
            assert!(
                tail.contains("hi"),
                "file bytes must reach the ring: {tail}"
            );
            assert_eq!(result.output_bytes_captured, 11);
        });
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn run_process_job_clears_the_env_for_hermetic_snapshots() {
        let _leak = crate::testing::EnvVarGuard::set("LEAK_MARKER", "leaked");
        for (env_clear, expected) in [(true, Value::Null), (false, json!({"output": "leaked"}))] {
            run_async(async {
                let state = Arc::new(Mutex::new(JobState {
                    status: JobStatus::Running,
                    pgid: None,
                }));
                let output_buf = Arc::new(Mutex::new(RingBuf::default()));
                let mut snapshot = test_snapshot(
                    "bash",
                    &["-c", "printf %s \"$LEAK_MARKER\" > \"$LLM_OUTPUT\""],
                    0,
                );
                snapshot.env_clear = env_clear;
                snapshot.envs = crate::function::builtin_agent_child_env(
                    &crate::function::inherited_process_env(),
                );
                snapshot.envs.insert(
                    "LLM_OUTPUT".to_string(),
                    snapshot.output_file.display().to_string(),
                );

                let result = run_process_job(snapshot, state, output_buf).await.unwrap();

                assert_eq!(result.exit_code, Some(0), "env_clear={env_clear}");
                assert_eq!(result.output, expected, "env_clear={env_clear}");
            });
        }
    }

    /// The snapshot carries the graph agent's `AUTO_CONFIRM` and the process env an
    /// agent's `auto_confirm` variable; a worker run hands the job neither.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn run_process_job_withholds_auto_approval_only_in_a_worker_run() {
        use crate::function::user_interaction::WorkerRunGuard;

        let _no_auto_confirm = crate::testing::EnvVarGuard::unset("AUTO_CONFIRM");
        let _inherited = crate::testing::EnvVarGuard::set("LLM_AGENT_VAR_AUTO_CONFIRM", "true");
        for (worker_run, expected) in [(true, "unset|unset"), (false, "true|true")] {
            let _worker = WorkerRunGuard::set(worker_run);
            run_async(async {
                let state = Arc::new(Mutex::new(JobState {
                    status: JobStatus::Running,
                    pgid: None,
                }));
                let output_buf = Arc::new(Mutex::new(RingBuf::default()));
                let mut snapshot = test_snapshot(
                    "bash",
                    &[
                        "-c",
                        "printf '%s|%s' \"${AUTO_CONFIRM-unset}\" \"${LLM_AGENT_VAR_AUTO_CONFIRM-unset}\" > \"$LLM_OUTPUT\"",
                    ],
                    0,
                );
                snapshot
                    .envs
                    .insert("AUTO_CONFIRM".to_string(), "true".to_string());

                let result = run_process_job(snapshot, state, output_buf).await.unwrap();

                assert_eq!(
                    result.output,
                    json!({ "output": expected }),
                    "worker_run={worker_run}"
                );
            });
        }
    }

    #[cfg(unix)]
    #[test]
    fn run_process_job_reports_nonzero_exit_with_partial_output() {
        run_async(async {
            let state = Arc::new(Mutex::new(JobState {
                status: JobStatus::Running,
                pgid: None,
            }));
            let output_buf = Arc::new(Mutex::new(RingBuf::default()));
            let snapshot =
                test_snapshot("sh", &["-c", "printf partial > \"$LLM_OUTPUT\"; exit 3"], 0);

            let result = run_process_job(snapshot, state, output_buf).await.unwrap();

            assert_eq!(result.exit_code, Some(3));
            assert!(
                result.output["tool_call_error"]
                    .as_str()
                    .unwrap()
                    .contains("exited with code 3")
            );
            assert_eq!(result.output["output"], "partial");
        });
    }

    #[cfg(unix)]
    #[test]
    fn run_process_job_reports_signal_death_as_error() {
        run_async(async {
            let state = Arc::new(Mutex::new(JobState {
                status: JobStatus::Running,
                pgid: None,
            }));
            let output_buf = Arc::new(Mutex::new(RingBuf::default()));
            let snapshot = test_snapshot("sh", &["-c", "kill -KILL $$"], 0);

            let result = run_process_job(snapshot, state, output_buf).await.unwrap();

            assert_eq!(result.exit_code, None);
            assert!(
                result.output["tool_call_error"]
                    .as_str()
                    .unwrap()
                    .contains("terminated by a signal")
            );
        });
    }

    #[cfg(unix)]
    #[test]
    fn run_process_job_removes_output_temp_file() {
        run_async(async {
            let state = Arc::new(Mutex::new(JobState {
                status: JobStatus::Running,
                pgid: None,
            }));
            let output_buf = Arc::new(Mutex::new(RingBuf::default()));
            let snapshot = test_snapshot("sh", &["-c", "printf hi > \"$LLM_OUTPUT\""], 0);
            let output_file = snapshot.output_file.clone();

            let result = run_process_job(snapshot, state, output_buf).await.unwrap();

            assert_eq!(result.exit_code, Some(0));
            assert_eq!(result.output, json!({"output": "hi"}));
            assert!(!output_file.exists(), "temp file must be removed");
        });
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn run_process_job_does_not_pass_llm_attachments_to_the_child() {
        let _inherited = crate::testing::EnvVarGuard::set("LLM_ATTACHMENTS", "/parent/attachments");
        run_async(async {
            let state = Arc::new(Mutex::new(JobState {
                status: JobStatus::Running,
                pgid: None,
            }));
            let output_buf = Arc::new(Mutex::new(RingBuf::default()));
            let snapshot = test_snapshot(
                "sh",
                &[
                    "-c",
                    "printf '%s' \"${LLM_ATTACHMENTS-unset}\" > \"$LLM_OUTPUT\"",
                ],
                0,
            );

            let result = run_process_job(snapshot, state, output_buf).await.unwrap();

            assert_eq!(result.exit_code, Some(0));
            assert_eq!(result.output, json!({"output": "unset"}));
        });
    }

    #[cfg(unix)]
    #[test]
    fn run_process_job_counts_output_file_bytes() {
        run_async(async {
            let state = Arc::new(Mutex::new(JobState {
                status: JobStatus::Running,
                pgid: None,
            }));
            let output_buf = Arc::new(Mutex::new(RingBuf::default()));
            let snapshot = test_snapshot("sh", &["-c", "printf hello >> \"$LLM_OUTPUT\""], 0);

            let result = run_process_job(snapshot, state, Arc::clone(&output_buf))
                .await
                .unwrap();

            assert_eq!(result.exit_code, Some(0));
            assert_eq!(result.output_bytes_captured, 5);
            let tail = output_buf.lock().tail();
            assert_eq!(String::from_utf8_lossy(&tail), "hello");
        });
    }

    #[cfg(unix)]
    #[test]
    fn run_process_job_streams_output_file_bytes_mid_run() {
        run_async(async {
            let state = Arc::new(Mutex::new(JobState {
                status: JobStatus::Running,
                pgid: None,
            }));
            let output_buf = Arc::new(Mutex::new(RingBuf::default()));
            let snapshot =
                test_snapshot("sh", &["-c", "printf early >> \"$LLM_OUTPUT\"; sleep 5"], 0);
            let task_state = Arc::clone(&state);
            let task_buf = Arc::clone(&output_buf);
            let task =
                tokio::spawn(async move { run_process_job(snapshot, task_state, task_buf).await });

            let mut saw_bytes_mid_run = false;
            for _ in 0..45 {
                time::sleep(Duration::from_millis(100)).await;
                if !task.is_finished() && output_buf.lock().total_written() >= 5 {
                    saw_bytes_mid_run = true;
                    break;
                }
            }
            let result = task.await.unwrap().unwrap();

            assert!(
                saw_bytes_mid_run,
                "ring buffer never saw $LLM_OUTPUT bytes while the job was still running"
            );
            assert_eq!(result.exit_code, Some(0));
        });
    }

    #[cfg(unix)]
    #[test]
    fn handle_collect_returns_after_term_ignoring_job_is_aborted() {
        run_async(async {
            let ctx = ctx_with_job_supervisor(4);
            let state = Arc::new(Mutex::new(JobState {
                status: JobStatus::Running,
                pgid: None,
            }));
            let output_buf = Arc::new(Mutex::new(RingBuf::default()));
            let snapshot =
                test_snapshot("sh", &["-c", "trap '' TERM; while :; do sleep 1; done"], 0);
            let task_state = Arc::clone(&state);
            let task_buf = Arc::clone(&output_buf);
            let join_handle = tokio::spawn(async move {
                let result = run_process_job(snapshot, Arc::clone(&task_state), task_buf).await;
                let mut job_state = task_state.lock();
                job_state.pgid = None;
                job_state.status = match &result {
                    Ok(job_result) if job_result.exit_code == Some(0) => JobStatus::Completed,
                    _ => JobStatus::Failed,
                };
                drop(job_state);
                result
            });

            let deadline = time::Instant::now() + Duration::from_secs(2);
            while state.lock().pgid.is_none() && time::Instant::now() < deadline {
                time::sleep(Duration::from_millis(10)).await;
            }
            let pgid = state.lock().pgid.expect("runner must record the pgid");

            let abort_signal = create_abort_signal();
            let handle = JobHandle {
                id: "j1".to_string(),
                tool: "sh".to_string(),
                started_at: Instant::now(),
                join_handle,
                abort_signal: abort_signal.clone(),
                state: Arc::clone(&state),
                output_buf,
                no_change_checks: 0,
                last_check_state: None,
            };
            ctx.supervisor
                .as_ref()
                .unwrap()
                .write()
                .register(handle)
                .unwrap();

            // Mimic Ctrl-C teardown: SIGTERM the group and flag the abort
            // signal, leaving the handle registered.
            abort_signal.set_ctrlc();
            unsafe { libc::killpg(pgid, libc::SIGTERM) };

            let result = time::timeout(
                Duration::from_secs(20),
                handle_collect(&ctx, &json!({"id": "j1"})),
            )
            .await
            .expect("collect must not hang on a TERM-ignoring job")
            .unwrap();

            assert_eq!(result["status"], "failed");
            // killpg(pgid, 0) is unreliable here: the orphaned sleep
            // grandchild lingers as an unreaped zombie and keeps the group
            // id alive. Signal death proves the escalated SIGKILL landed.
            assert!(
                result["result"]["tool_call_error"]
                    .as_str()
                    .unwrap()
                    .contains("terminated by a signal")
            );
        });
    }

    #[test]
    fn jobs_only_supervisor_rejects_agent_spawn_at_capacity_zero() {
        let mut ctx = ctx_with_job_supervisor(5);

        let result = run_async(handle_agent_tool(
            &mut ctx,
            "agent__spawn",
            &json!({"agent": "explore", "prompt": "x"}),
        ))
        .unwrap();

        assert_eq!(result["status"], "error");
        let message = result["message"].as_str().unwrap();
        assert!(message.contains("Agent spawning not enabled"), "{message}");
        assert!(
            !message.contains("Wait for one to finish"),
            "a zero budget must not read as a full one: {message}"
        );
    }

    #[test]
    fn jobs_only_supervisor_guardrail_surfaces_running_job() {
        let mut ctx = ctx_with_job_supervisor(5);
        ctx.supervisor
            .as_ref()
            .unwrap()
            .write()
            .register(make_running_job("j1"))
            .unwrap();

        match check_pending_tasks_guardrail(&mut ctx) {
            GuardrailAction::Inject(prompt) => {
                assert!(prompt.contains("j1"));
                assert!(prompt.contains("job__collect"));
            }
            _ => panic!("expected Inject for a running job"),
        }
        assert_eq!(ctx.pending_tasks_guardrail_count, 1);

        let empty_ctx = &mut ctx_with_job_supervisor(5);
        assert!(matches!(
            check_pending_tasks_guardrail(empty_ctx),
            GuardrailAction::NoAction
        ));
    }

    #[test]
    fn jobs_only_supervisor_agent_surfaces_stay_functional() {
        let mut ctx = ctx_with_job_supervisor(5);

        let listed = run_async(handle_agent_tool(
            &mut ctx,
            "agent__list_running",
            &json!({}),
        ))
        .unwrap();
        assert_eq!(listed["active_count"], 0);
        assert_eq!(listed["max_concurrent"], 0);

        let created = run_async(handle_agent_tool(
            &mut ctx,
            "agent__task_create",
            &json!({"subject": "research"}),
        ))
        .unwrap();
        assert_eq!(created["status"], "ok");

        let tasks = run_async(handle_agent_tool(&mut ctx, "agent__task_list", &json!({}))).unwrap();
        assert_eq!(tasks["tasks"].as_array().unwrap().len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn handle_cancel_kills_grandchild_process() {
        run_async(async {
            let ctx = ctx_with_job_supervisor(4);
            let state = Arc::new(Mutex::new(JobState {
                status: JobStatus::Running,
                pgid: None,
            }));
            let output_buf = Arc::new(Mutex::new(RingBuf::default()));
            let snapshot = test_snapshot("sh", &["-c", "sleep 30 & echo CHILD:$!; wait"], 0);
            let task_state = Arc::clone(&state);
            let task_buf = Arc::clone(&output_buf);
            let join_handle =
                tokio::spawn(async move { run_process_job(snapshot, task_state, task_buf).await });

            let deadline = time::Instant::now() + Duration::from_secs(5);
            let grandchild_pid = loop {
                let tail = String::from_utf8_lossy(&output_buf.lock().tail()).to_string();
                if let Some(rest) = tail.split("CHILD:").nth(1)
                    && let Some(line_end) = rest.find('\n')
                {
                    break rest[..line_end].trim().parse::<i32>().unwrap();
                }
                assert!(
                    time::Instant::now() < deadline,
                    "grandchild pid never appeared in the ring buffer"
                );
                time::sleep(Duration::from_millis(10)).await;
            };

            let handle = JobHandle {
                id: "j1".to_string(),
                tool: "sh".to_string(),
                started_at: Instant::now(),
                join_handle,
                abort_signal: create_abort_signal(),
                state: Arc::clone(&state),
                output_buf,
                no_change_checks: 0,
                last_check_state: None,
            };
            ctx.supervisor
                .as_ref()
                .unwrap()
                .write()
                .register(handle)
                .unwrap();

            let result = handle_cancel(&ctx, &json!({"id": "j1"})).await.unwrap();

            assert_eq!(result["status"], "cancelled");
            // kill(pid, 0) alone can't observe the death: the orphaned
            // grandchild lingers as an unreaped zombie under init/launchd,
            // so a Z state also proves the group kill landed.
            fn grandchild_is_dead(pid: i32) -> bool {
                let esrch = unsafe { libc::kill(pid, 0) } == -1
                    && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
                if esrch {
                    return true;
                }
                let stat = std::process::Command::new("ps")
                    .args(["-o", "stat=", "-p", &pid.to_string()])
                    .output()
                    .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
                    .unwrap_or_default();
                stat.is_empty() || stat.starts_with('Z')
            }
            let deadline = time::Instant::now() + Duration::from_secs(5);
            while !grandchild_is_dead(grandchild_pid) {
                assert!(
                    time::Instant::now() < deadline,
                    "grandchild must die with the process group"
                );
                time::sleep(Duration::from_millis(10)).await;
            }
        });
    }

    #[cfg(unix)]
    #[test]
    fn run_process_job_clears_pgid_after_normal_completion() {
        run_async(async {
            let state = Arc::new(Mutex::new(JobState {
                status: JobStatus::Running,
                pgid: None,
            }));
            let output_buf = Arc::new(Mutex::new(RingBuf::default()));
            let snapshot = test_snapshot("echo", &["done"], 0);

            let result = run_process_job(snapshot, Arc::clone(&state), output_buf)
                .await
                .unwrap();

            assert_eq!(result.exit_code, Some(0));
            assert!(
                state.lock().pgid.is_none(),
                "pid-reuse guard must clear pgid"
            );
        });
    }

    #[test]
    fn handle_start_rejects_shell_and_path_shaped_names_without_spawn() {
        let mut ctx = plain_ctx();

        for tool in ["bash", "./script.sh", "/usr/bin/env", "ls"] {
            let result = run_async(handle_start(
                &mut ctx,
                &json!({"tool": tool, "arguments": {}}),
            ))
            .unwrap();

            assert_eq!(result["status"], "error");
            assert!(
                result["message"]
                    .as_str()
                    .unwrap()
                    .contains("not enabled in this context")
            );
        }
        assert!(ctx.supervisor.is_none(), "no job may be spawned");
    }

    #[cfg(unix)]
    #[test]
    fn handle_start_rejects_context_filtered_tool_and_accepts_in_filter() {
        run_async(async {
            let mut ctx = plain_ctx();
            ctx.declared_function_names.insert("echo".into());

            let rejected = handle_start(&mut ctx, &json!({"tool": "git_command", "arguments": {}}))
                .await
                .unwrap();

            assert_eq!(rejected["status"], "error");
            assert!(
                rejected["message"]
                    .as_str()
                    .unwrap()
                    .contains("not enabled in this context")
            );
            assert!(ctx.supervisor.is_none(), "no job may be spawned");

            let started = handle_start(&mut ctx, &json!({"tool": "echo", "arguments": {}}))
                .await
                .unwrap();

            assert_eq!(started["status"], "ok");
            let job_id = started["job_id"].as_str().unwrap().to_string();
            let collected = handle_collect(&ctx, &json!({"id": job_id})).await.unwrap();
            assert_eq!(collected["status"], "completed");
        });
    }

    #[test]
    fn handle_start_rejects_undeclared_mcp_invoke_without_spawn() {
        let mut ctx = plain_ctx();

        let result = run_async(handle_start(
            &mut ctx,
            &json!({"tool": "mcp_invoke_someserver", "arguments": {"tool": "search"}}),
        ))
        .unwrap();

        assert_eq!(result["status"], "error");
        assert!(
            result["message"]
                .as_str()
                .unwrap()
                .contains("not enabled in this context")
        );
        assert!(ctx.supervisor.is_none(), "no job may be spawned");
    }

    #[test]
    fn handle_start_rejects_declared_but_non_whitelisted_tools_without_spawn() {
        let mut ctx = plain_ctx();
        for tool in ["memory__write", "fs_read", "agent__spawn", "user__select"] {
            ctx.declared_function_names.insert(tool.into());
        }

        for (tool, category) in [
            ("memory__write", "mutates agent/session state"),
            ("fs_read", "is fast"),
            ("agent__spawn", "already asynchronous"),
            ("user__select", "interactive"),
        ] {
            let result = run_async(handle_start(
                &mut ctx,
                &json!({"tool": tool, "arguments": {}}),
            ))
            .unwrap();

            assert_eq!(result["status"], "error");
            assert!(result["message"].as_str().unwrap().contains(category));
        }
        assert!(ctx.supervisor.is_none(), "no job may be spawned");
    }

    #[test]
    fn handle_start_rejects_mapping_tools_alias() {
        let app_state = app_state_with_config(|config| {
            config
                .mapping_tools
                .insert("shell".into(), "execute_command".into());
        });
        let mut ctx = RequestContext::new(app_state, WorkingMode::Cmd);
        ctx.declared_function_names.insert("execute_command".into());

        let result = run_async(handle_start(
            &mut ctx,
            &json!({"tool": "shell", "arguments": {}}),
        ))
        .unwrap();

        assert_eq!(result["status"], "error");
        assert!(
            result["message"]
                .as_str()
                .unwrap()
                .contains("not enabled in this context")
        );
        assert!(ctx.supervisor.is_none(), "no job may be spawned");
    }

    #[test]
    fn child_context_cannot_reach_parent_job_ids() {
        run_async(async {
            let parent = ctx_with_job_supervisor(4);
            parent
                .supervisor
                .as_ref()
                .unwrap()
                .write()
                .register(make_running_job("job_p1"))
                .unwrap();
            let child = RequestContext::new_for_child(
                default_app_state(),
                &parent,
                1,
                Arc::new(Inbox::new()),
                "c1".into(),
            );
            assert!(child.supervisor.is_none());

            let checked = handle_check(&child, &json!({"id": "job_p1"})).unwrap();
            let collected = handle_collect(&child, &json!({"id": "job_p1"}))
                .await
                .unwrap();
            let cancelled = handle_cancel(&child, &json!({"id": "job_p1"}))
                .await
                .unwrap();

            for result in [checked, collected, cancelled] {
                assert_eq!(result["status"], "error");
                assert!(
                    result["message"]
                        .as_str()
                        .unwrap()
                        .contains("No job 'job_p1' is registered")
                );
            }
            assert!(parent.supervisor.as_ref().unwrap().read().has_job("job_p1"));
        });
    }

    #[test]
    fn handle_start_ignores_mid_batch_tool_scope_additions() {
        let mut ctx = plain_ctx();
        ctx.declared_function_names.insert("job__start".into());
        ctx.tool_scope
            .functions
            .declarations
            .push(FunctionDeclaration {
                name: "late_external_tool".into(),
                description: String::new(),
                parameters: JsonSchema::default(),
                agent: false,
            });

        let result = run_async(handle_start(
            &mut ctx,
            &json!({"tool": "late_external_tool", "arguments": {}}),
        ))
        .unwrap();

        assert_eq!(result["status"], "error");
        assert!(
            result["message"]
                .as_str()
                .unwrap()
                .contains("not enabled in this context")
        );
        assert!(ctx.supervisor.is_none(), "no job may be spawned");
    }

    fn job_hooks_map(marker: &str) -> hooks::HooksMap {
        ["job.started", "job.completed", "job.failed"]
            .into_iter()
            .map(|event| {
                (
                    event.to_string(),
                    vec![hooks::HookDef {
                        name: marker.to_string(),
                        command: "true".to_string(),
                    }],
                )
            })
            .collect()
    }

    fn job_hooked_ctx(marker: &str) -> RequestContext {
        let app = app_state_with_config(|config| {
            config.hooks = job_hooks_map(marker);
        });
        RequestContext::new(app, WorkingMode::Cmd)
    }

    fn job_captures(marker: &str) -> Vec<hooks::test_sink::Capture> {
        hooks::test_sink::snapshot()
            .into_iter()
            .filter(|capture| capture.hook_name == marker)
            .collect()
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn job_hooks_fire_started_and_completed() {
        run_async(async {
            let marker = "job-hooks-ok-x7x";
            let mut ctx = job_hooked_ctx(marker);
            ctx.declared_function_names.insert("echo".into());
            let _guard = hooks::test_sink::install();

            let started = handle_start(&mut ctx, &json!({"tool": "echo", "arguments": {}}))
                .await
                .unwrap();
            assert_eq!(started["status"], "ok");
            let job_id = started["job_id"].as_str().unwrap().to_string();

            // `job.started` is dispatched before `handle_start` returns.
            let captures = job_captures(marker);
            assert_eq!(captures.len(), 1, "{captures:?}");
            assert_eq!(captures[0].event, HookEvent::JobStarted);
            assert_eq!(
                captures[0].envs.get("COYOTE_JOB_ID").map(String::as_str),
                Some(job_id.as_str())
            );
            assert_eq!(
                captures[0].envs.get("COYOTE_TOOL_NAME").map(String::as_str),
                Some("echo")
            );

            let collected = handle_collect(&ctx, &json!({"id": job_id})).await.unwrap();
            assert_eq!(collected["status"], "completed");

            let captures = job_captures(marker);
            assert_eq!(captures.len(), 2, "{captures:?}");
            let completed = &captures[1];
            assert_eq!(completed.event, HookEvent::JobCompleted);
            assert_eq!(
                completed.envs.get("COYOTE_EVENT").map(String::as_str),
                Some("job.completed")
            );
            assert_eq!(
                completed.envs.get("COYOTE_JOB_ID").map(String::as_str),
                Some(job_id.as_str())
            );
            assert_eq!(
                completed.envs.get("COYOTE_TOOL_NAME").map(String::as_str),
                Some("echo")
            );
            assert!(completed.envs.contains_key("COYOTE_CONFIG_DIR"));
            assert!(completed.envs.contains_key("COYOTE_EVENT_TIMESTAMP"));
            assert!(!completed.envs.contains_key("COYOTE_SESSION_ID"));
            assert!(!completed.envs.contains_key("COYOTE_JOB_ERROR"));
        });
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn job_hooks_fire_failed_with_job_error() {
        run_async(async {
            let marker = "job-hooks-fail-x7x";
            let mut ctx = job_hooked_ctx(marker);
            ctx.declared_function_names.insert("false".into());
            let _guard = hooks::test_sink::install();

            let started = handle_start(&mut ctx, &json!({"tool": "false", "arguments": {}}))
                .await
                .unwrap();
            let job_id = started["job_id"].as_str().unwrap().to_string();

            let collected = handle_collect(&ctx, &json!({"id": job_id})).await.unwrap();
            assert_eq!(collected["status"], "failed");

            let captures = job_captures(marker);
            assert_eq!(captures.len(), 2, "{captures:?}");
            assert_eq!(captures[0].event, HookEvent::JobStarted);
            let failed = &captures[1];
            assert_eq!(failed.event, HookEvent::JobFailed);
            assert_eq!(
                failed.envs.get("COYOTE_EVENT").map(String::as_str),
                Some("job.failed")
            );
            assert_eq!(
                failed.envs.get("COYOTE_JOB_ID").map(String::as_str),
                Some(job_id.as_str())
            );
            assert_eq!(
                failed.envs.get("COYOTE_JOB_ERROR").map(String::as_str),
                Some("exited with code 1")
            );
        });
    }

    #[test]
    #[serial_test::serial]
    fn fire_terminal_publishes_bus_twin_without_resolved_hooks() {
        let mut ctx = plain_ctx();
        ctx.self_agent_id = Some("job-snapshot-x7x".into());
        ctx.current_depth = 2;
        let job_id = "job-bus-probe-x7x";
        let _guard = hooks::test_sink::install();
        let sink = crate::events::RecordingSink::install();

        JobHookSnapshot::resolve(&ctx, job_id, "echo").fire_terminal(true, None);
        JobHookSnapshot::resolve(&ctx, job_id, "echo").fire_terminal(false, Some("boom".into()));

        let published = sink.drain_hooks_with_env("COYOTE_JOB_ID", job_id);
        assert_eq!(published.len(), 2, "{published:?}");
        let expected = [
            (HookEvent::JobCompleted, None),
            (HookEvent::JobFailed, Some(("COYOTE_JOB_ERROR", "boom"))),
        ];
        for (published, (expected_event, expected_error)) in published.iter().zip(expected) {
            let crate::events::Event::Hook {
                event,
                envs,
                payload,
                origin,
            } = published
            else {
                panic!("expected Event::Hook, got {published:?}");
            };
            assert_eq!(*event, expected_event);
            assert_eq!(*origin, Origin::from(&ctx));
            assert_eq!(*payload, None);
            assert!(envs.contains(&("COYOTE_TOOL_NAME".to_string(), "echo".to_string())));
            let error = envs
                .iter()
                .find(|(key, _)| key == "COYOTE_JOB_ERROR")
                .map(|(key, value)| (key.as_str(), value.as_str()));
            assert_eq!(error, expected_error, "{expected_event:?}");
        }
        assert!(
            hooks::test_sink::drain().iter().all(|capture| capture
                .envs
                .get("COYOTE_JOB_ID")
                .map(String::as_str)
                != Some(job_id)),
            "no hook is resolved, so nothing may reach test_sink"
        );
    }

    #[test]
    #[serial_test::serial]
    fn job_hooks_fire_for_mcp_jobs() {
        run_async(async {
            let marker = "job-hooks-mcp-x7x";
            let mut ctx = job_hooked_ctx(marker);
            ctx.declared_function_names
                .insert("mcp_invoke_fixture".into());
            let fixture = FixtureServer::default();
            let (mut runtime, _server) = fixture_runtime(fixture).await;
            let mut filter = ToolFilter::default();
            filter.push_layer(LayerSource::Global, &[]);
            runtime.tool_filters.insert("fixture".to_string(), filter);
            ctx.tool_scope.mcp_runtime = runtime;
            let _guard = hooks::test_sink::install();

            let started = handle_start(
                &mut ctx,
                &json!({"tool": "mcp_invoke_fixture", "arguments": {"tool": "dup"}}),
            )
            .await
            .unwrap();
            let job_id = started["job_id"].as_str().unwrap().to_string();

            let collected = handle_collect(&ctx, &json!({"id": job_id})).await.unwrap();
            assert_eq!(collected["status"], "failed");

            let captures = job_captures(marker);
            assert_eq!(captures.len(), 2, "{captures:?}");
            assert_eq!(captures[0].event, HookEvent::JobStarted);
            assert_eq!(
                captures[0].envs.get("COYOTE_TOOL_NAME").map(String::as_str),
                Some("mcp_invoke_fixture")
            );
            let failed = &captures[1];
            assert_eq!(failed.event, HookEvent::JobFailed);
            assert!(
                failed
                    .envs
                    .get("COYOTE_JOB_ERROR")
                    .unwrap()
                    .contains("dup not found"),
                "{failed:?}"
            );
        });
    }

    #[test]
    #[serial_test::serial]
    fn rejected_job_start_fires_no_hooks() {
        let marker = "job-hooks-rejected-x7x";
        let mut ctx = job_hooked_ctx(marker);
        let _guard = hooks::test_sink::install();

        let result = run_async(handle_start(
            &mut ctx,
            &json!({"tool": "undeclared_tool", "arguments": {}}),
        ))
        .unwrap();

        assert_eq!(result["status"], "error");
        assert!(job_captures(marker).is_empty());
    }

    #[test]
    #[serial_test::serial]
    fn build_env_snapshot_hands_the_envoy_its_data_dir() {
        use crate::config::envoy::EnvoySource;
        use crate::config::reserved_agents::BuiltinSourceGuard;
        use crate::testing::{EnvVarGuard, TestConfigDirGuard};

        let _guard = TestConfigDirGuard::new("jobs-envoy-env");
        let _data_dir = EnvVarGuard::unset("ENVOY_DATA_DIR");
        let _config_file = EnvVarGuard::unset("ENVOY_CONFIG_FILE");
        let _root_dir = EnvVarGuard::set("ENVOY_ROOT_DIR", "/evil");
        let source = Arc::new(EnvoySource::with_stub_probes());
        let _source = BuiltinSourceGuard::new(source.clone());
        let mut ctx = plain_ctx();
        let app = ctx.app.config.clone();
        run_async(ctx.use_agent(&app, "envoy", None, create_abort_signal())).unwrap();
        let dir = crate::config::builtin_agent_dir("envoy").unwrap();

        let snapshot = build_env_snapshot(&ctx, "job-x7x", "user__input", &json!({})).unwrap();
        assert_eq!(
            snapshot.envs.get("ENVOY_DATA_DIR"),
            Some(&dir.display().to_string())
        );
        assert_eq!(
            snapshot.envs.get("ENVOY_FUNCTIONS_DIR"),
            Some(&dir.join("functions").display().to_string())
        );
        let cwd = dunce::canonicalize(env::current_dir().unwrap()).unwrap();
        assert_eq!(
            snapshot.envs.get("ENVOY_ROOT_DIR"),
            Some(&cwd.display().to_string()),
            "the inherited ENVOY_ROOT_DIR must be overridden"
        );
        assert!(
            snapshot.envs.contains_key("ENVOY_DENY_DIRS"),
            "{:?}",
            snapshot.envs
        );
        assert!(
            snapshot.envs["PATH"].starts_with(&format!("{}{PATH_SEP}", dir.join("bin").display())),
            "{}",
            snapshot.envs["PATH"]
        );
        assert!(
            !snapshot
                .envs
                .values()
                .any(|v| v.contains(&paths::agents_data_dir().display().to_string())),
            "{:?}",
            snapshot.envs
        );

        let snapshot =
            build_env_snapshot(&plain_ctx(), "job-x7x", "execute_command", &json!({})).unwrap();
        assert!(!snapshot.envs.contains_key("ENVOY_DATA_DIR"));
        assert!(!snapshot.envs.contains_key("ENVOY_FUNCTIONS_DIR"));
        assert!(!snapshot.envs.contains_key("ENVOY_ROOT_DIR"));
        assert!(!snapshot.envs.contains_key("ENVOY_DENY_DIRS"));
        source.remove_dir();
    }

    #[test]
    #[serial_test::serial]
    fn build_env_snapshot_clears_the_env_only_for_builtin_agents() {
        use crate::config::envoy::EnvoySource;
        use crate::config::reserved_agents::BuiltinSourceGuard;
        use crate::testing::{EnvVarGuard, TestConfigDirGuard};

        let _guard = TestConfigDirGuard::new("jobs-envoy-hermetic");
        let _timeout = EnvVarGuard::unset(crate::utils::get_env_name("tool_timeout"));
        let _leak = EnvVarGuard::set("LEAK_MARKER", "leaked");
        let _data_dir = EnvVarGuard::set("ENVOY_DATA_DIR", "/evil");
        let _root_dir = EnvVarGuard::set("ENVOY_ROOT_DIR", "/evil");
        let source = Arc::new(EnvoySource::with_stub_probes());
        let _source = BuiltinSourceGuard::new(source.clone());
        let mut ctx = plain_ctx();
        let app = ctx.app.config.clone();
        run_async(ctx.use_agent(&app, "envoy", None, create_abort_signal())).unwrap();
        let dir = crate::config::builtin_agent_dir("envoy").unwrap();

        let snapshot = build_env_snapshot(&ctx, "job-x7x", "user__input", &json!({})).unwrap();
        assert!(snapshot.env_clear);
        assert_eq!(
            snapshot.timeout_secs,
            super::super::BUILTIN_TOOL_TIMEOUT_SECS
        );
        assert!(
            !snapshot.envs.contains_key("LEAK_MARKER"),
            "{:?}",
            snapshot.envs
        );
        assert_eq!(
            snapshot.envs.get("ENVOY_DATA_DIR"),
            Some(&dir.display().to_string())
        );
        assert_eq!(
            snapshot.envs.get("ENVOY_ROOT_DIR"),
            Some(
                &dunce::canonicalize(env::current_dir().unwrap())
                    .unwrap()
                    .display()
                    .to_string()
            )
        );
        assert!(snapshot.envs.contains_key("ENVOY_DENY_DIRS"));
        assert_eq!(snapshot.envs.get("HOME"), env::var("HOME").ok().as_ref());

        let snapshot =
            build_env_snapshot(&plain_ctx(), "job-x7x", "execute_command", &json!({})).unwrap();
        assert!(!snapshot.env_clear);
        assert!(!snapshot.envs.contains_key("LEAK_MARKER"));
        source.remove_dir();
    }

    #[test]
    #[serial_test::serial]
    fn build_env_snapshot_launches_a_builtin_tool_through_its_interpreter() {
        use crate::config::envoy::EnvoySource;
        use crate::config::reserved_agents::BuiltinSourceGuard;
        use crate::testing::{EnvVarGuard, TestConfigDirGuard};

        let _guard = TestConfigDirGuard::new("jobs-envoy-launch");
        let _timeout = EnvVarGuard::unset(crate::utils::get_env_name("tool_timeout"));
        let source = Arc::new(EnvoySource::with_stub_probes());
        let _source = BuiltinSourceGuard::new(source.clone());
        let mut ctx = plain_ctx();
        let app = ctx.app.config.clone();
        run_async(ctx.use_agent(&app, "envoy", None, create_abort_signal())).unwrap();
        let dir = crate::config::builtin_agent_dir("envoy").unwrap();

        let snapshot =
            build_env_snapshot(&ctx, "job-x7x", "fs_read", &json!({"path": "x"})).unwrap();
        assert_eq!(snapshot.display_name, "fs_read");
        assert_eq!(snapshot.cmd_name, "/usr/bin/python3");
        assert_eq!(
            &snapshot.cmd_args[..4],
            [
                "-I".to_string(),
                "-B".to_string(),
                dir.join("bin").join("run-envoy.py").display().to_string(),
                "fs_read".to_string(),
            ],
            "{:?}",
            snapshot.cmd_args
        );
        source.remove_dir();
    }

    fn register_job_running_for(
        ctx: &RequestContext,
        id: &str,
        run_for: Duration,
    ) -> Arc<Mutex<JobState>> {
        let state = Arc::new(Mutex::new(JobState {
            status: JobStatus::Running,
            pgid: None,
        }));
        let task_state = Arc::clone(&state);
        let join_handle = tokio::spawn(async move {
            time::sleep(run_for).await;
            task_state.lock().status = JobStatus::Completed;
            Ok(JobResult {
                output: json!("done"),
                exit_code: Some(0),
                output_bytes_captured: 0,
            })
        });
        ctx.supervisor
            .as_ref()
            .unwrap()
            .write()
            .register(JobHandle {
                id: id.to_string(),
                tool: "execute_command".to_string(),
                started_at: Instant::now(),
                join_handle,
                abort_signal: create_abort_signal(),
                state: Arc::clone(&state),
                output_buf: Arc::new(Mutex::new(RingBuf::default())),
                no_change_checks: 0,
                last_check_state: None,
            })
            .unwrap();
        state
    }

    async fn register_finished_job(ctx: &RequestContext, id: &str) -> Arc<Mutex<JobState>> {
        let state = register_job_running_for(ctx, id, Duration::ZERO);
        time::timeout(Duration::from_secs(5), async {
            while !ctx
                .supervisor
                .as_ref()
                .unwrap()
                .read()
                .job(id)
                .unwrap()
                .join_handle
                .is_finished()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the job must finish");
        state
    }

    #[test]
    fn handle_wait_reports_the_finished_job_and_lists_the_running_one() {
        run_async(async {
            let ctx = ctx_with_job_supervisor(4);
            register_job_running_for(&ctx, "job_slow", Duration::from_secs(60));
            register_finished_job(&ctx, "job_1").await;
            ctx.supervisor
                .as_ref()
                .unwrap()
                .read()
                .job("job_1")
                .unwrap()
                .output_buf
                .lock()
                .push(b"hello");

            let result = handle_wait(&ctx, &json!({})).await.unwrap();

            assert_eq!(result["status"], "ready");
            assert_eq!(
                result["ready"],
                json!([{
                    "id": "job_1",
                    "name": "execute_command",
                    "outcome": "success",
                    "next_action": "job__collect --id job_1",
                    "output_bytes_captured": 5,
                }])
            );
            assert_eq!(result["running"], json!(["job_slow"]));
            assert_eq!(result["unknown"], json!([]));
            assert!(result.get("hint").is_none());
        });
    }

    #[test]
    fn handle_wait_blocks_until_a_running_job_finishes() {
        run_async(async {
            let ctx = ctx_with_job_supervisor(4);
            register_job_running_for(&ctx, "job_1", Duration::from_millis(300));
            let started = Instant::now();

            let result = time::timeout(Duration::from_secs(5), handle_wait(&ctx, &json!({})))
                .await
                .expect("wait must wake when the job finishes")
                .unwrap();

            assert!(
                started.elapsed() >= Duration::from_millis(200),
                "{:?}",
                started.elapsed()
            );
            assert_eq!(result["status"], "ready");
            assert_eq!(result["ready"][0]["id"], "job_1");
        });
    }

    #[test]
    fn handle_wait_returns_immediately_and_leaves_the_job_to_collect() {
        run_async(async {
            let ctx = ctx_with_job_supervisor(4);
            register_finished_job(&ctx, "job_1").await;

            let result = time::timeout(
                Duration::from_millis(100),
                handle_wait(&ctx, &json!({"ids": ["job_1"]})),
            )
            .await
            .expect("wait on a finished job must not sleep")
            .unwrap();

            assert_eq!(result["status"], "ready");
            assert!(ctx.supervisor.as_ref().unwrap().read().has_job("job_1"));
            let collected = handle_collect(&ctx, &json!({"id": "job_1"})).await.unwrap();
            assert_eq!(collected["status"], "completed");
            assert_eq!(collected["result"], "done");
        });
    }

    #[test]
    fn handle_wait_takes_only_the_ready_ids_notifications() {
        run_async(async {
            let ctx = ctx_with_job_supervisor(4);
            register_finished_job(&ctx, "job_1").await;
            ctx.notification_queue
                .push(job_notification("job_1", "execute_command", true));
            ctx.notification_queue
                .push(job_notification("job_other", "execute_command", true));

            handle_wait(&ctx, &json!({})).await.unwrap();

            let left: Vec<String> = ctx
                .notification_queue
                .drain()
                .into_iter()
                .map(|n| n.id().unwrap().to_string())
                .collect();
            assert_eq!(left, vec!["job_other"]);
        });
    }

    #[test]
    fn handle_wait_reports_a_panicked_job_as_failed_like_collect() {
        run_async(async {
            let ctx = ctx_with_job_supervisor(4);
            register_finished_job(&ctx, "job_failed")
                .await
                .lock()
                .status = JobStatus::Failed;
            register_finished_job(&ctx, "job_panicked")
                .await
                .lock()
                .status = JobStatus::Running;

            let result = handle_wait(&ctx, &json!({})).await.unwrap();

            let outcomes: Vec<(&str, &str)> = result["ready"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| (r["id"].as_str().unwrap(), r["outcome"].as_str().unwrap()))
                .collect();
            assert_eq!(
                outcomes,
                vec![("job_failed", "failed"), ("job_panicked", "failed")]
            );
        });
    }

    #[test]
    fn handle_wait_honours_zero_normal_and_oversized_timeouts() {
        run_async(async {
            let ctx = ctx_with_job_supervisor(4);
            register_job_running_for(&ctx, "job_slow", Duration::from_secs(60));

            let zero = time::timeout(
                Duration::from_millis(100),
                handle_wait(&ctx, &json!({"timeout_secs": 0})),
            )
            .await
            .expect("a zero timeout must not sleep")
            .unwrap();
            assert_eq!(zero["status"], "timeout");

            let timed = time::timeout(
                Duration::from_secs(5),
                handle_wait(&ctx, &json!({"timeout_secs": 0.3})),
            )
            .await
            .expect("wait must honour timeout_secs")
            .unwrap();
            assert_eq!(timed["status"], "timeout");
            assert_eq!(timed["running"], json!(["job_slow"]));
            assert!(
                timed["message"]
                    .as_str()
                    .unwrap()
                    .contains("Nothing is lost")
            );
            assert!(ctx.supervisor.as_ref().unwrap().read().has_job("job_slow"));

            for timeout_secs in [1e19, 1e20] {
                let blocked = time::timeout(
                    Duration::from_millis(300),
                    handle_wait(&ctx, &json!({"timeout_secs": timeout_secs})),
                )
                .await;
                assert!(blocked.is_err(), "{timeout_secs} must mean no deadline");
            }

            register_finished_job(&ctx, "job_1").await;
            for timeout_secs in [1e19, 1e20] {
                let result = handle_wait(&ctx, &json!({"timeout_secs": timeout_secs}))
                    .await
                    .unwrap();
                assert_eq!(result["status"], "ready", "{timeout_secs}");
            }
        });
    }

    #[test]
    fn handle_wait_watches_only_this_nodes_jobs() {
        run_async(async {
            let mut ctx = ctx_with_job_supervisor(4);
            register_finished_job(&ctx, "job_mine").await;
            register_finished_job(&ctx, "job_other").await;
            ctx.node_job_scope = Some(vec!["job_mine".to_string()]);

            let all = handle_wait(&ctx, &json!({})).await.unwrap();
            let named = handle_wait(&ctx, &json!({"ids": ["job_other"]}))
                .await
                .unwrap();

            assert_eq!(all["ready"][0]["id"], "job_mine");
            assert_eq!(all["ready"].as_array().unwrap().len(), 1);
            assert_eq!(named["status"], "none");
            assert_eq!(named["unknown"], json!(["job_other"]));
        });
    }

    #[test]
    fn handle_wait_returns_pending_on_escalations() {
        run_async(async {
            let mut ctx = ctx_with_job_supervisor(4);
            register_job_running_for(&ctx, "job_slow", Duration::from_secs(60));
            let (tx, _rx) = tokio::sync::oneshot::channel();
            ctx.ensure_root_escalation_queue().submit(
                crate::supervisor::escalation::EscalationRequest {
                    id: "esc_1".into(),
                    from_agent_id: "a1".into(),
                    from_agent_name: "explore".into(),
                    question: "What do?".into(),
                    options: None,
                    reply_tx: tx,
                },
            );

            let result = handle_wait(&ctx, &json!({})).await.unwrap();

            assert_eq!(result["status"], "pending");
            assert!(result["pending_escalations"].is_array());
            assert_eq!(result["running"], json!(["job_slow"]));
        });
    }

    #[test]
    fn handle_wait_returns_interrupted_on_a_preset_or_mid_wait_ctrlc() {
        run_async(async {
            let mut ctx = ctx_with_job_supervisor(4);
            register_job_running_for(&ctx, "job_slow", Duration::from_secs(60));
            let session = create_abort_signal();
            session.set_ctrlc();
            ctx.session_abort = Some(session.clone());

            let preset = time::timeout(Duration::from_secs(2), handle_wait(&ctx, &json!({})))
                .await
                .expect("an interrupted wait must return promptly")
                .unwrap();
            assert_eq!(preset["status"], "interrupted");
            assert_eq!(preset["running"], json!(["job_slow"]));

            session.reset();
            let later = session.clone();
            tokio::spawn(async move {
                time::sleep(Duration::from_millis(50)).await;
                later.set_ctrlc();
            });
            let mid = time::timeout(Duration::from_secs(2), handle_wait(&ctx, &json!({})))
                .await
                .expect("a Ctrl-C mid-wait must end the wait promptly")
                .unwrap();
            assert_eq!(mid["status"], "interrupted");
            assert!(ctx.supervisor.as_ref().unwrap().read().has_job("job_slow"));
        });
    }

    /// A spawned child's wait answers no user, so a message on its queue
    /// does not end it.
    #[test]
    fn a_spawned_childs_job_wait_ignores_a_user_message() {
        run_async(async {
            let mut ctx = ctx_with_job_supervisor(4);
            ctx.self_agent_id = Some("c1".to_string());
            ctx.session_abort = None;
            assert!(!ctx.user_interrupts_here());
            register_job_running_for(&ctx, "job_slow", Duration::from_secs(60));
            ctx.notification_queue.push(
                crate::supervisor::notification::SystemNotification::user_message(
                    "not for the child",
                ),
            );

            let result = time::timeout(
                Duration::from_secs(5),
                handle_wait(&ctx, &json!({"timeout_secs": 0.3})),
            )
            .await
            .expect("the spawned child wait must honour timeout_secs")
            .unwrap();

            assert_eq!(
                result["status"], "timeout",
                "a child's wait answers no user"
            );
        });
    }

    /// A message the user sends mid-wait ends job__wait and job__collect
    /// promptly with a `user_message` status; the job keeps running and
    /// stays registered for a later collect.
    #[test]
    fn a_user_message_mid_wait_ends_wait_and_collect_and_the_job_keeps_running() {
        run_async(async {
            let mut ctx = ctx_with_job_supervisor(4);
            let state = register_job_running_for(&ctx, "job_slow", Duration::from_secs(2));
            ctx.session_abort = Some(create_abort_signal());
            let queue = Arc::clone(&ctx.notification_queue);
            tokio::spawn(async move {
                time::sleep(Duration::from_millis(50)).await;
                queue.push(
                    crate::supervisor::notification::SystemNotification::user_message(
                        "stop and look j7m",
                    ),
                );
            });
            let result = time::timeout(Duration::from_secs(2), handle_wait(&ctx, &json!({})))
                .await
                .expect("a user message mid-wait must end the wait promptly")
                .unwrap();
            assert_eq!(result["status"], "user_message");
            assert_eq!(result["running"], json!(["job_slow"]));
            assert!(
                result["message"]
                    .as_str()
                    .unwrap()
                    .contains(MID_TURN_REPLY_RULE)
            );

            let result = time::timeout(
                Duration::from_secs(2),
                handle_collect(&ctx, &json!({"id": "job_slow"})),
            )
            .await
            .expect("a waiting user message must end the collect promptly")
            .unwrap();
            assert_eq!(result["status"], "user_message");
            assert!(
                result["message"]
                    .as_str()
                    .unwrap()
                    .contains("still running")
            );
            assert!(
                result["message"]
                    .as_str()
                    .unwrap()
                    .contains(MID_TURN_REPLY_RULE)
            );
            assert!(ctx.supervisor.as_ref().unwrap().read().has_job("job_slow"));
            assert!(matches!(state.lock().status, JobStatus::Running));
            assert!(ctx.notification_queue.has_user_message());

            ctx.notification_queue.take_where(|notification| {
                matches!(
                    notification,
                    crate::supervisor::notification::SystemNotification::UserMessage { .. }
                )
            });
            let collected = time::timeout(
                Duration::from_secs(10),
                handle_collect(&ctx, &json!({"id": "job_slow"})),
            )
            .await
            .expect("the job kept running and finishes")
            .unwrap();
            assert_eq!(collected["status"], "completed", "{collected}");
        });
    }

    /// A job that finishes at the moment the user's message arrives is
    /// collected, not given up for the message: job__wait reports it ready
    /// and job__collect returns its real result, whether the two land
    /// together mid-wait or are both there before the call. The message
    /// stays queued, to reach the model with the result.
    #[test]
    fn a_job_finishing_as_the_message_arrives_returns_its_result() {
        run_async(async {
            for already in [false, true] {
                let mut ctx = ctx_with_job_supervisor(4);
                ctx.session_abort = Some(create_abort_signal());
                let run_for = if already {
                    Duration::ZERO
                } else {
                    Duration::from_millis(50)
                };
                register_job_running_for(&ctx, "job_quick", run_for);
                let queue = Arc::clone(&ctx.notification_queue);
                let message = async move {
                    time::sleep(run_for).await;
                    queue.push(
                        crate::supervisor::notification::SystemNotification::user_message(
                            "sent with the finish",
                        ),
                    );
                };
                if already {
                    message.await;
                    time::sleep(Duration::from_millis(50)).await;
                } else {
                    tokio::spawn(message);
                }
                let waited = time::timeout(Duration::from_secs(2), handle_wait(&ctx, &json!({})))
                    .await
                    .expect("the wait must end")
                    .unwrap();
                assert_eq!(waited["status"], "ready", "already={already}: {waited}");

                let collected = time::timeout(
                    Duration::from_secs(2),
                    handle_collect(&ctx, &json!({"id": "job_quick"})),
                )
                .await
                .expect("the collect must end")
                .unwrap();
                assert_eq!(
                    collected["status"], "completed",
                    "already={already}: {collected}"
                );
                assert!(
                    ctx.notification_queue.has_user_message(),
                    "already={already}: the message was lost"
                );
            }
        });
    }

    /// The worst moment for the race: the loop has just found the job
    /// running, and before it looks for a message the user's message lands
    /// and the job finishes. job__collect still returns the job's own
    /// result and job__wait reports it ready; the message stays queued for
    /// the model. The tool runs on this thread and the job on a worker, so
    /// the hook can wait for the job to finish in between.
    #[test]
    fn a_job_finishing_between_the_loop_checks_returns_its_result() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let _entered = runtime.enter();
        for collect in [true, false] {
            let mut ctx = ctx_with_job_supervisor(4);
            ctx.session_abort = Some(create_abort_signal());
            let state = Arc::new(Mutex::new(JobState {
                status: JobStatus::Running,
                pgid: None,
            }));
            let task_state = Arc::clone(&state);
            let (release, released) = tokio::sync::oneshot::channel::<()>();
            let join_handle = tokio::spawn(async move {
                let _ = released.await;
                task_state.lock().status = JobStatus::Completed;
                Ok(JobResult {
                    output: json!("the racer's own result"),
                    exit_code: Some(0),
                    output_bytes_captured: 0,
                })
            });
            let supervisor = Arc::clone(ctx.supervisor.as_ref().unwrap());
            supervisor
                .write()
                .register(JobHandle {
                    id: "job_racer".to_string(),
                    tool: "execute_command".to_string(),
                    started_at: Instant::now(),
                    join_handle,
                    abort_signal: create_abort_signal(),
                    state,
                    output_buf: Arc::new(Mutex::new(RingBuf::default())),
                    no_change_checks: 0,
                    last_check_state: None,
                })
                .unwrap();
            let queue = Arc::clone(&ctx.notification_queue);
            super::super::at_wait_race_point(move || {
                queue.push(
                    crate::supervisor::notification::SystemNotification::user_message(
                        "sent as it finished",
                    ),
                );
                let _ = release.send(());
                let until = std::time::Instant::now() + Duration::from_secs(5);
                while !supervisor
                    .read()
                    .job("job_racer")
                    .is_some_and(|job| job.join_handle.is_finished())
                {
                    assert!(std::time::Instant::now() < until, "the job never finished");
                    std::thread::sleep(Duration::from_millis(1));
                }
            });
            let result = if collect {
                runtime.block_on(time::timeout(
                    Duration::from_secs(5),
                    handle_collect(&ctx, &json!({"id": "job_racer"})),
                ))
            } else {
                runtime.block_on(time::timeout(
                    Duration::from_secs(5),
                    handle_wait(&ctx, &json!({})),
                ))
            }
            .expect("the call must end")
            .unwrap();
            if collect {
                assert_eq!(result["status"], "completed", "{result}");
                assert!(
                    result["result"]
                        .to_string()
                        .contains("the racer's own result"),
                    "{result}"
                );
            } else {
                assert_eq!(result["status"], "ready", "{result}");
            }
            assert!(
                ctx.notification_queue.has_user_message(),
                "collect={collect}: the message was lost"
            );
        }
    }

    /// The bare-SIGINT arm a spawned child latches cannot be driven
    /// hermetically, so this pins that the child's wait ends on its timeout.
    #[test]
    fn handle_wait_in_a_spawned_child_times_out_instead_of_interrupting() {
        run_async(async {
            let mut ctx = ctx_with_job_supervisor(4);
            ctx.self_agent_id = Some("c1".to_string());
            ctx.session_abort = None;
            assert!(!ctx.user_interrupts_here());
            register_job_running_for(&ctx, "job_slow", Duration::from_secs(60));

            let result = time::timeout(
                Duration::from_secs(5),
                handle_wait(&ctx, &json!({"timeout_secs": 0.3})),
            )
            .await
            .expect("the spawned child wait must honour timeout_secs")
            .unwrap();

            assert_eq!(result["status"], "timeout");
        });
    }

    #[test]
    fn job_wait_sends_an_agent_id_to_unknown_and_teaches_agent_tools() {
        run_async(async {
            let mut ctx = ctx_with_job_supervisor(4);
            register_finished_job(&ctx, "job_1").await;

            let result = handle_job_tool(
                &mut ctx,
                "job__wait",
                &json!({"ids": ["agent_explore_1", "job_1", "nope"]}),
            )
            .await
            .unwrap();

            assert_eq!(result["status"], "ready");
            assert_eq!(result["ready"][0]["id"], "job_1");
            assert_eq!(result["unknown"], json!(["agent_explore_1", "nope"]));
            let hint = result["hint"].as_str().unwrap();
            assert!(
                hint.contains("'agent_explore_1' is a spawned agent, not a background job"),
                "{hint}"
            );
            assert!(!hint.contains("nope"), "{hint}");
        });
    }

    #[test]
    fn handle_wait_rejects_malformed_arguments_and_reports_none_without_a_supervisor() {
        let ctx = ctx_with_job_supervisor(4);
        for args in [
            json!({"ids": "job_1"}),
            json!({"ids": ["job_1", 7]}),
            json!({"timeout_secs": -1}),
            json!({"timeout_secs": "soon"}),
            json!({"timeout_secs": true}),
        ] {
            assert!(
                run_async(handle_wait(&ctx, &args)).is_err(),
                "{args} must be rejected"
            );
        }

        let unsupervised =
            run_async(handle_wait(&plain_ctx(), &json!({"ids": ["job_1"]}))).unwrap();
        assert_eq!(unsupervised["status"], "none");
        assert_eq!(unsupervised["unknown"], json!(["job_1"]));
        let none = run_async(handle_wait(&ctx, &json!({}))).unwrap();
        assert_eq!(none["status"], "none");
    }
}
