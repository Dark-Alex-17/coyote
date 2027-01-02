pub(crate) mod agents;
pub(crate) mod artifacts;
pub(crate) mod envoy_refuse;
pub(crate) mod jobs;
pub(crate) mod memory;
pub(crate) mod mesh;
pub(crate) mod prompt_channel;
pub(crate) mod rag_query;
pub(crate) mod skill;
pub(crate) mod todo;
pub(crate) mod user_interaction;

use crate::{
    client::ThinkingBlock,
    config::{
        Agent, RequestContext, UiKind, flatten_prompt_messages, resolve_prompt_args,
        sanitize_display_text, withholds_user_tools,
    },
    graph,
    utils::*,
};

use crate::config::DEFAULT_MAX_TOOL_RESULT_CHARS;
use crate::config::ensure_parent_exists;
use crate::config::mesh_snapshot::mesh_progress_point;
use crate::config::paths;
use crate::config::vision_unsupported_message;
use crate::events::{self, Event, NoticeKind, Origin, OutputStream};
use crate::hooks;
use crate::mcp::{
    MCP_DESCRIBE_META_FUNCTION_NAME_PREFIX, MCP_INVOKE_META_FUNCTION_NAME_PREFIX,
    MCP_META_FUNCTION_PREFIXES, MCP_PROMPT_META_FUNCTION_NAME_PREFIX,
    MCP_READ_META_FUNCTION_NAME_PREFIX, MCP_SEARCH_META_FUNCTION_NAME_PREFIX, McpServerFeatures,
    McpServersConfig, is_mcp_meta_function, render,
};
use crate::mesh::steering::answer;
use crate::parsers::{bash, python, typescript};
use crate::prompt::{PromptMemory, Prompter};
use crate::supervisor::notification::{
    Channel, STEER_INSTRUCTION, SystemNotification, TASK_NOTIFICATION_INSTRUCTION,
    UNANSWERED_USER_TURN_HEADER, USER_MESSAGE_EVENT,
    USER_MESSAGE_IMAGES_MAY_BE_DROPPED_INSTRUCTION, USER_MESSAGE_INSTRUCTION,
    USER_MESSAGE_WITH_IMAGES_INSTRUCTION, USER_TURN_HEADER, USER_TURN_RECORD_HEADER,
    unanswered_user_turn_header_plural, user_turn_header_plural, user_turn_record_header_plural,
};
use crate::turn::UiSink;
use crate::utils::fs::TempFileGuard;
use crate::utils::spill::spill;
use agents::AGENT_FUNCTION_PREFIX;
use anyhow::{Context, Result, anyhow, bail};
use artifacts::ARTIFACT_FUNCTION_PREFIX;
use envoy_refuse::ENVOY_REFUSE_FUNCTION;
use futures_util::future;
use indexmap::IndexMap;
use indoc::formatdoc;
use jobs::JOB_FUNCTION_PREFIX;
use memory::MEMORY_FUNCTION_PREFIX;
use mesh::{MeshTool, envoy_note, is_mesh_tool};
use rag_query::RAG_FUNCTION_PREFIX;
use rust_embed::Embed;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use skill::SKILL_FUNCTION_PREFIX;
use std::borrow::Cow;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::Read;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::{collections::VecDeque, thread};
use std::{
    collections::{HashMap, HashSet},
    env, fs, io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant, SystemTime},
};
use strum_macros::AsRefStr;
use todo::TODO_FUNCTION_PREFIX;
use user_interaction::USER_FUNCTION_PREFIX;

#[derive(Embed)]
#[folder = "assets/functions/"]
#[exclude = "**/__pycache__/*"]
struct FunctionAssets;

#[cfg(windows)]
const PATH_SEP: &str = ";";
#[cfg(not(windows))]
const PATH_SEP: &str = ":";

/// How long a finished tool's output pumps may wait for pipe EOF. A
/// descendant the tool left behind can hold the pipe open indefinitely, so
/// the pump is detached once this passes.
const TOOL_PUMP_DRAIN_GRACE: Duration = Duration::from_secs(2);

#[derive(AsRefStr)]
enum BinaryType<'a> {
    Tool(Option<&'a str>),
    Agent,
    BuiltinAgent,
}

impl BinaryType<'_> {
    fn script_kind(&self) -> &'static str {
        match self {
            BinaryType::Tool(_) => "tool",
            BinaryType::Agent | BinaryType::BuiltinAgent => "agent",
        }
    }
}

/// Env the tool shims of a built-in agent need; empty for anything but a
/// registered reserved agent. `<NAME>_FUNCTIONS_DIR` points inside the envoy
/// dir; nothing creates it. `<NAME>_ROOT_DIR` is the canonical process cwd,
/// emitted empty when that cannot be resolved so an inherited value is still
/// overridden and `tools.py` refuses every path. `<NAME>_DENY_DIRS` lists
/// Coyote's own dirs and files, joined with the platform path-list separator:
/// each is relocatable through its own env var, so it may sit inside the cwd
/// outside every denied dir, and an entry that cannot be canonicalized is
/// passed as configured, so `tools.py` still sees it.
pub(crate) fn builtin_agent_env(agent_name: Option<&str>) -> Vec<(String, String)> {
    let Some(canonical) = agent_name.and_then(crate::config::reserved_agent) else {
        return Vec::new();
    };
    let Some(dir) = crate::config::builtin_agent_dir(canonical) else {
        return Vec::new();
    };
    let name = normalize_env_name(canonical);
    let root = env::current_dir()
        .and_then(dunce::canonicalize)
        .map(|path| path.display().to_string())
        .unwrap_or_default();
    let log_path = paths::log_config().ok().and_then(|(_, path)| path);
    let mut deny_paths = vec![paths::config_dir(), paths::cache_dir()];
    deny_paths.extend(paths::workspace_config_dir_paths());
    deny_paths.extend([
        paths::config_file(),
        paths::env_file(),
        paths::functions_dir(),
        paths::rags_dir(),
        paths::macros_dir(),
        paths::roles_dir(),
        paths::hooks_dir(),
        paths::skills_dir(),
        crate::config::default_sessions_dir(),
        crate::config::default_messages_file(),
    ]);
    if let Some(log) = log_path {
        deny_paths.extend(paths::log_archive_files(&log));
        deny_paths.push(log);
    }
    let deny_dirs = deny_paths
        .iter()
        .map(|path| dunce::canonicalize(path).unwrap_or_else(|_| path.clone()))
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join(PATH_SEP);
    vec![
        (format!("{name}_DATA_DIR"), dir.display().to_string()),
        (
            format!("{name}_FUNCTIONS_DIR"),
            dir.join("functions").display().to_string(),
        ),
        (format!("{name}_ROOT_DIR"), root),
        (format!("{name}_DENY_DIRS"), deny_dirs),
    ]
}

/// Built-in agents run their tools with a cleared env; everything else
/// inherits the parent's. Both spawn sites decide through this one check.
///
/// `None` means "no agent" and is NON-hermetic: the child sees the full
/// parent env. The name comes from `ctx.agent` at the eval sites, so any
/// runner that drives a built-in (the mesh envoy runner included) MUST set
/// `ctx.agent` to that built-in before evaluating tool calls, or the
/// secrets boundary never engages.
pub(crate) fn is_builtin_agent(agent_name: Option<&str>) -> bool {
    agent_name.and_then(crate::config::reserved_agent).is_some()
}

/// The tool families a worker run never declares: the `append_*` calls that add them
/// do nothing there, and this catches a declaration that came in another way.
pub(crate) fn is_withheld_from_worker_run(name: &str) -> bool {
    name.starts_with(MEMORY_FUNCTION_PREFIX)
        || name.starts_with(RAG_FUNCTION_PREFIX)
        || name.starts_with(ARTIFACT_FUNCTION_PREFIX)
        || is_mesh_tool(name)
}

/// The envoy's process-environment boundary. Peer-controlled text reaches
/// the envoy, so its tools must not see the operator's secrets: only the
/// keys a tool shim needs to run at all survive from the parent env.
/// Everything else is dropped, including every `.env`-loaded key,
/// `*_API_KEY`, the config dir override, other agents' `*_DATA_DIR`,
/// `GRAPH_STATE*` and the MCP/OAuth vars.
pub(crate) fn builtin_agent_child_env(
    inherited: &HashMap<String, String>,
) -> HashMap<String, String> {
    inherited
        .iter()
        .filter(|(key, _)| builtin_agent_child_env_allows(key))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

pub(crate) fn inherited_process_env() -> HashMap<String, String> {
    filter_unicode_env(env::vars_os())
}

/// Keeps the entries whose key and value are both valid unicode. A key or
/// value that is not can never match the allow-list, so it is skipped
/// instead of letting `env::vars()` panic on it.
fn filter_unicode_env(
    entries: impl Iterator<Item = (OsString, OsString)>,
) -> HashMap<String, String> {
    entries
        .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
        .collect()
}

const BUILTIN_AGENT_CHILD_ENV_KEYS: &[&str] = &[
    "PATH",
    "HOME",
    "TMPDIR",
    "TMP",
    "TEMP",
    "LANG",
    "TZ",
    "TERM",
    "LLM_OUTPUT",
    "LLM_TOOL_DATA_FILE",
    "LLM_DUMP_RESULTS",
    "COYOTE_CURRENT_MODEL",
    "ENVOY_DATA_DIR",
    "ENVOY_FUNCTIONS_DIR",
    "ENVOY_ROOT_DIR",
    "ENVOY_DENY_DIRS",
];

/// Windows env names are case-insensitive, so the allow-list matches that way.
#[cfg(windows)]
fn builtin_agent_child_env_allows(key: &str) -> bool {
    const WINDOWS_KEYS: &[&str] = &[
        "SystemRoot",
        "SYSTEMROOT",
        "windir",
        "COMSPEC",
        "PATHEXT",
        "USERPROFILE",
        "APPDATA",
        "LOCALAPPDATA",
        "OS",
    ];
    key.get(..3)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("LC_"))
        || BUILTIN_AGENT_CHILD_ENV_KEYS
            .iter()
            .chain(WINDOWS_KEYS)
            .any(|allowed| allowed.eq_ignore_ascii_case(key))
}

#[cfg(not(windows))]
fn builtin_agent_child_env_allows(key: &str) -> bool {
    key.starts_with("LC_") || BUILTIN_AGENT_CHILD_ENV_KEYS.contains(&key)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, AsRefStr)]
pub enum Language {
    Bash,
    Python,
    TypeScript,
    Unsupported,
}

impl From<&String> for Language {
    fn from(s: &String) -> Self {
        Language::from_extension(s)
    }
}

impl Language {
    pub fn from_extension(ext: &str) -> Self {
        match ext.to_lowercase().as_str() {
            "sh" => Language::Bash,
            "py" => Language::Python,
            "ts" => Language::TypeScript,
            _ => Language::Unsupported,
        }
    }
}

#[cfg_attr(not(windows), expect(dead_code))]
impl Language {
    fn to_cmd(self) -> &'static str {
        match self {
            Language::Bash => "bash",
            Language::Python => "python",
            Language::TypeScript => "npx tsx",
            Language::Unsupported => "sh",
        }
    }

    fn to_extension(self) -> &'static str {
        match self {
            Language::Bash => "sh",
            Language::Python => "py",
            Language::TypeScript => "ts",
            _ => "sh",
        }
    }
}

impl Language {
    pub fn direct_invoker(self) -> Option<(&'static str, &'static [&'static str])> {
        match self {
            Language::Bash => Some(("bash", &[])),
            Language::Python => Some(("python3", &[])),
            Language::TypeScript => Some(("npx", &["tsx"])),
            Language::Unsupported => None,
        }
    }
}

fn extract_shebang_runtime(path: &Path) -> Option<String> {
    let file = File::open(path).ok()?;
    let reader = io::BufReader::new(file);
    let first_line = io::BufRead::lines(reader).next()?.ok()?;
    let shebang = first_line.strip_prefix("#!")?;
    let cmd = shebang.trim();
    if cmd.is_empty() {
        return None;
    }
    if let Some(after_env) = cmd.strip_prefix("/usr/bin/env ") {
        let runtime = after_env.trim();
        if runtime.is_empty() {
            return None;
        }
        Some(runtime.to_string())
    } else {
        Some(cmd.to_string())
    }
}

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// How many staging names `write_file_atomic` tries. A name can already
/// exist when an earlier process with the same pid was killed mid-write.
const STAGING_ATTEMPTS: usize = 8;

fn staging_path(path: &Path, file_name: &str, counter: u64) -> PathBuf {
    path.with_file_name(format!(".{file_name}.tmp.{}.{counter}", std::process::id()))
}

/// Writes `content` through a sibling temp file renamed over `path`. The renamed file
/// keeps the temp file's permissions, on Windows its security descriptor, which is why the
/// mesh identity key does not come through here: `mesh::identity::write_owner_only_file`
/// gives a secret its final permissions in the one call that creates the file, and refuses
/// to overwrite. `mode` is applied on unix only; on Windows the file inherits its parent
/// directory's DACL.
pub(crate) fn write_file_atomic(path: &Path, content: &str, mode: Option<u32>) -> Result<()> {
    write_file_atomic_with(path, content, mode, &TMP_COUNTER)
}

/// [`write_file_atomic`] taking its staging names from `counter`.
fn write_file_atomic_with(
    path: &Path,
    content: &str,
    mode: Option<u32>,
    counter: &AtomicU64,
) -> Result<()> {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    if fs::read_to_string(path).is_ok_and(|existing| existing == content) {
        #[cfg(unix)]
        if let Some(mode) = mode {
            fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
        }

        return Ok(());
    }

    let file_name = path
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(|| anyhow!("Unable to extract file name from path: {}", path.display()))?;
    let mut attempt = 1;
    let (tmp, file) = loop {
        let tmp = staging_path(path, file_name, counter.fetch_add(1, Ordering::Relaxed));
        match create_staging_file(&tmp, mode) {
            Ok(file) => break (tmp, file),
            Err(err)
                if err.kind() == io::ErrorKind::AlreadyExists && attempt < STAGING_ATTEMPTS =>
            {
                attempt += 1;
            }
            Err(err) => return Err(err.into()),
        }
    };
    let write_synced = |mut file: File| -> io::Result<()> {
        use std::io::Write;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        // The umask can strip bits from the creation mode, so set it exactly.
        #[cfg(unix)]
        if let Some(mode) = mode {
            fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))?;
        }
        Ok(())
    };
    if let Err(err) = write_synced(file) {
        let _ = fs::remove_file(&tmp);
        return Err(err.into());
    }

    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err.into());
    }

    Ok(())
}

/// Creates `tmp`, which must not exist yet, with `mode` applied at creation
/// on unix so the content never sits in a file readable at the umask default.
fn create_staging_file(tmp: &Path, mode: Option<u32>) -> io::Result<File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if let Some(mode) = mode {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(mode);
    }
    #[cfg(not(unix))]
    let _ = mode;
    options.open(tmp)
}

fn tool_source_stems() -> Result<HashSet<String>> {
    let mut stems = HashSet::new();
    let tools_dir = paths::global_tools_dir();
    if !tools_dir.exists() {
        return Ok(stems);
    }

    for entry in fs::read_dir(&tools_dir)? {
        let path = entry?.path();
        if path.is_file()
            && let Some(stem) = path.file_stem().and_then(OsStr::to_str)
        {
            stems.insert(stem.to_string());
        }
    }

    Ok(stems)
}

fn all_tool_source_files() -> Result<Vec<String>> {
    let tools_dir = paths::global_tools_dir();
    if !tools_dir.exists() {
        return Ok(Vec::new());
    }

    let mut file_names = Vec::new();
    for entry in fs::read_dir(&tools_dir)? {
        let path = entry?.path();
        if path.is_file()
            && let Some(name) = path.file_name().and_then(OsStr::to_str)
        {
            file_names.push(name.to_string());
        }
    }

    Ok(dedupe_tool_files_by_stem(file_names))
}

fn dedupe_tool_files_by_stem(file_names: Vec<String>) -> Vec<String> {
    fn extension_rank(name: &str) -> Option<usize> {
        let ext = Path::new(name).extension().and_then(OsStr::to_str)?;
        match Language::from_extension(ext) {
            Language::Bash => Some(0),
            Language::Python => Some(1),
            Language::TypeScript => Some(2),
            Language::Unsupported => None,
        }
    }

    let mut best: HashMap<String, (usize, String)> = HashMap::new();
    for name in file_names {
        let Some(rank) = extension_rank(&name) else {
            continue;
        };
        let Some(stem) = Path::new(&name).file_stem().and_then(OsStr::to_str) else {
            continue;
        };
        match best.get(stem) {
            Some((best_rank, _)) if *best_rank <= rank => {}
            _ => {
                best.insert(stem.to_string(), (rank, name));
            }
        }
    }

    let mut files: Vec<String> = best.into_values().map(|(_, name)| name).collect();
    files.sort();
    files
}

fn bin_entry_stem(file_name: &str) -> &str {
    let name = file_name.strip_prefix("run-").unwrap_or(file_name);
    Path::new(name)
        .file_stem()
        .and_then(OsStr::to_str)
        .unwrap_or(name)
}

fn prune_stale_bin_entries(
    bin_dir: &Path,
    valid_stems: &HashSet<String>,
    extra_valid_stem: Option<&str>,
) -> Result<()> {
    if !bin_dir.exists() {
        fs::create_dir_all(bin_dir)?;
        return Ok(());
    }

    for entry in fs::read_dir(bin_dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            debug!(
                "Removing unexpected directory in bin dir: {}",
                path.display()
            );
            fs::remove_dir_all(&path)?;
            continue;
        }

        let file_name = entry.file_name();
        let Some(file_name) = file_name.to_str() else {
            continue;
        };
        let stem = bin_entry_stem(file_name);

        if valid_stems.contains(stem) || extra_valid_stem == Some(stem) {
            continue;
        }

        debug!("Removing stale bin entry: {}", path.display());
        fs::remove_file(&path)?;
    }

    Ok(())
}

/// The point in a wait or collect loop after it has found the work still
/// running and before it looks for a message from the user. A no-op
/// outside tests.
#[cfg(not(test))]
pub(crate) fn wait_race_point() {}

#[cfg(test)]
pub(crate) fn wait_race_point() {
    if let Some(hook) = WAIT_RACE_POINT.with(|slot| slot.take()) {
        hook();
    }
}

/// Runs `hook` once, the next time a wait or collect loop on this thread
/// reaches `wait_race_point`.
#[cfg(test)]
pub(crate) fn at_wait_race_point(hook: impl FnOnce() + 'static) {
    WAIT_RACE_POINT.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}

#[cfg(test)]
thread_local! {
    static WAIT_RACE_POINT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Whether a tool's results reach the model whole under
/// `max_tool_result_chars`: a cut skill load would hand the model half of
/// the instructions it asked for.
pub(crate) fn exempt_from_result_cap(name: &str) -> bool {
    name == format!("{SKILL_FUNCTION_PREFIX}load")
}

pub async fn eval_tool_calls(
    ctx: &mut RequestContext,
    mut calls: Vec<ToolCall>,
) -> Result<Vec<ToolResult>> {
    let mut output = vec![];
    if calls.is_empty() {
        return Ok(output);
    }
    calls = ToolCall::dedup(calls);
    if calls.is_empty() {
        bail!("The request was aborted because an infinite loop of function calls was detected.")
    }
    let mut to_execute: Vec<(usize, ToolCall)> = Vec::with_capacity(calls.len());
    let mut indexed_results: Vec<(usize, ToolResult)> = vec![];
    for (idx, call) in calls.into_iter().enumerate() {
        if !loop_guard_exempt(ctx, &call.name)
            && let Some(msg) = ctx.tool_scope.tool_tracker.check_loop(&call.clone())
        {
            let dup_msg = format!("{{\"tool_call_loop_alert\":{}}}", msg.trim());
            let plain = format!("{}: ⚠️ Tool-call loop detected! ⚠️", call.name);
            emit_tool_warning(
                ctx.ui.as_ref(),
                ctx.current_depth,
                &sanitize_display_text(&plain),
                &plain,
            );
            indexed_results.push((idx, ToolResult::new(call, json!(dup_msg))));
        } else {
            to_execute.push((idx, call));
        }
    }

    let builtin = ctx.agent.as_ref().is_some_and(Agent::is_builtin);
    let (mcp_calls, sequential_calls): (Vec<_>, Vec<_>) = to_execute
        .into_iter()
        .partition(|(_, call)| is_mcp_meta_function(&call.name) && !builtin);

    if !mcp_calls.is_empty() {
        let ctx_ref: &RequestContext = ctx;
        let futs: Vec<_> = mcp_calls
            .into_iter()
            .map(|(idx, call)| async move {
                let result = call.eval_mcp_output(ctx_ref).await;
                (idx, call, result)
            })
            .collect();
        for (idx, call, result) in future::join_all(futs).await {
            let result = match result {
                Ok(out) => ToolResult::new(call, normalize_tool_result(out.value))
                    .with_attachments(out.attachments),
                Err(e) => ToolResult::new(call, json!({"tool_call_error": format!("{e}")})),
            };
            indexed_results.push((idx, result));
        }
    }

    for (idx, call) in sequential_calls {
        let result = match call.eval_output(ctx).await {
            Ok(out) => ToolResult::new(call, normalize_tool_result(out.value))
                .with_attachments(out.attachments),
            Err(e) => ToolResult::new(
                call,
                json!({
                    "tool_call_error": format!(
                        "{e}. This tool is not available or the call failed; use only tools listed in your catalog."
                    )
                }),
            ),
        };
        indexed_results.push((idx, result));
    }

    indexed_results.sort_unstable_by_key(|(idx, _)| *idx);
    output = indexed_results.into_iter().map(|(_, r)| r).collect();

    output = cap_tool_results(ctx, output);

    // User messages always land on the batch's last result; the Gemini
    // serializer, which merges a block's rounds, gives the reply instruction
    // only to the newest result that carries messages.
    if let Some(last) = output.last_mut() {
        let escalations = if ctx.current_depth == 0 {
            ctx.root_escalation_queue()
                .filter(|queue| queue.has_pending())
                .map(|queue| queue.pending_summary())
                .unwrap_or_default()
        } else {
            vec![]
        };
        let mut notifications = Vec::new();
        mesh::mesh_notification_pass(ctx, &mut notifications);
        notifications.extend(steer_notifications(ctx));
        let live = drain_live_notifications(ctx);
        let room = MAX_ATTACHMENTS_PER_TOOL_RESULT.saturating_sub(last.attachments.len());
        let (others, user_images) = load_user_images(ctx, &live, room).await;
        notifications.extend(others);
        let accepts_user_after_tool = ctx.current_model().accepts_user_after_tool();
        merge_system_channel(last, escalations, notifications, accepts_user_after_tool);
        last.user_images
            .extend(user_images.iter().map(|image| image.source.clone()));
        last.attachments.extend(user_images);
        last.user_message_images
            .extend(live.into_iter().filter_map(|event| match event {
                SystemNotification::UserMessage { images, .. } => Some(images),
                SystemNotification::Task { .. } => None,
            }));
    }

    mesh_progress_point(ctx);
    Ok(output)
}

fn cap_tool_results(ctx: &RequestContext, results: Vec<ToolResult>) -> Vec<ToolResult> {
    let readers = spill_readers(ctx);
    let spill_dir = (!readers.is_empty()).then(|| paths::cache_dir().join("tool-output"));
    results
        .into_iter()
        .map(
            |r| match (result_cap(ctx, &r.call.name), spill_dir.as_deref()) {
                (Some(cap), Some(dir)) => r.truncate_with_spill(cap, dir, &readers),
                (Some(cap), None) => r.truncate_to(cap, None),
                (None, _) => r,
            },
        )
        .collect()
}

/// The char cap for `tool_name`'s result, or `None` when it is uncapped. The
/// most specific setting wins: a per-tool entry beats a blanket cap, and the
/// agent's beats the global one at each level. A cap of 0 means no cap.
fn result_cap(ctx: &RequestContext, tool_name: &str) -> Option<usize> {
    if exempt_from_result_cap(tool_name) {
        return None;
    }
    let agent = ctx.agent.as_ref();
    let config = &ctx.app.config;
    let cap = agent
        .and_then(|a| a.max_tool_result_chars_by_tool())
        .and_then(|caps| caps.get(tool_name).copied())
        .or_else(|| config.max_tool_result_chars_by_tool.get(tool_name).copied())
        .or_else(|| agent.and_then(|a| a.max_tool_result_chars()))
        .or(config.max_tool_result_chars)
        .unwrap_or(DEFAULT_MAX_TOOL_RESULT_CHARS);
    (cap > 0).then_some(cap)
}

const FILE_READ_TOOLS: [&str; 3] = ["fs_read", "fs_cat", "fs_grep"];

/// The declared tools the model in this context can open a file under the
/// cache dir with. Built-in agents run tools confined to their own root that
/// deny the cache dir, so pointing them at a spill file would only cost a
/// failed call.
fn spill_readers(ctx: &RequestContext) -> Vec<&'static str> {
    if ctx.agent.as_ref().is_some_and(|agent| agent.is_builtin()) {
        return vec![];
    }
    FILE_READ_TOOLS
        .into_iter()
        .filter(|tool| ctx.declared_function_names.contains(*tool))
        .collect()
}

/// Tools that succeed silently (e.g. `mkdir -p` via execute_command) evaluate to
/// `Null`. Substitute a concrete `"DONE"` marker so every call produces a
/// `ToolResult`: agentic loops (graph llm nodes, spawned agents, the REPL) treat
/// an empty `tool_results` as "the LLM concluded", so dropping silent results
/// would prematurely terminate a turn that called only silent tools.
fn normalize_tool_result(result: Value) -> Value {
    if result.is_null() {
        json!("DONE")
    } else {
        result
    }
}

/// [`drain_live_notifications`] as the JSON the model is shown.
#[cfg(test)]
pub(crate) fn drain_live_notification_values(ctx: &RequestContext) -> Vec<Value> {
    drain_live_notifications(ctx)
        .iter()
        .map(SystemNotification::to_value)
        .collect()
}

const STEER_EVENT: &str = "steer";

/// The steers this context's model has not been handed yet, as notification entries;
/// each is attached for the turn driver to carry onto the request that sends them.
fn steer_notifications(ctx: &RequestContext) -> Vec<Value> {
    ctx.hand_over_steers(SystemTime::now())
        .iter()
        .map(|handoff| steer_notification(handoff.as_notification()))
        .collect()
}

fn steer_notification(text: String) -> Value {
    json!({"event": STEER_EVENT, "text": text})
}

/// Merges a steer entry carrying `text` into `last`, as a tool round hands one over.
#[cfg(test)]
pub(crate) fn hand_over_steer_on(last: &mut ToolResult, text: &str) {
    merge_system_channel(
        last,
        vec![],
        vec![steer_notification(text.to_string())],
        true,
    );
}

type ToolGate = fn(&RequestContext) -> bool;

/// The tools declared per request rather than listed in a catalogue, each beside the
/// gate its declaration uses, so a call is admitted exactly while the declaration holds.
const PER_REQUEST_TOOLS: [(fn() -> String, ToolGate); 2] = [
    (answer::name, |ctx| ctx.steer_answer_open(SystemTime::now())),
    (envoy_note::name, RequestContext::envoy_note_open),
];

fn per_request_tool_open(ctx: &RequestContext, name: &str) -> bool {
    PER_REQUEST_TOOLS
        .iter()
        .any(|(tool, open)| tool() == name && open(ctx))
}

/// Drains this context's own notification queue: mesh events first and
/// unconditionally, then, in queue order, the supervisor task events whose
/// handle is still registered (an already collected or cancelled one is
/// dropped, so the model is never pointed at a dead id) and the user
/// messages, which name no task and always pass through. `Channel`
/// explains why the two kinds of task event are vouched for differently.
/// Each user message is announced on the bus as sent before the caller
/// puts it in front of the model.
///
/// The announcement carries every image pasted into the line, before any
/// is loaded or left out: the full-screen UI finds the held line it sent
/// by its text and images together.
pub(crate) fn drain_live_notifications(ctx: &RequestContext) -> Vec<SystemNotification> {
    let events = ctx.notification_queue.drain();
    if events.is_empty() {
        return vec![];
    }

    let (mesh, others): (Vec<_>, Vec<_>) =
        events.into_iter().partition(SystemNotification::is_mesh);
    let sup = ctx.supervisor.as_ref().map(|supervisor| supervisor.read());
    let task_is_live = |id: &str| {
        sup.as_ref()
            .is_some_and(|sup| sup.has_job(id) || sup.has_agent(id))
    };
    let mut live = mesh;
    live.extend(
        others
            .into_iter()
            .filter(|event| event.id().is_none_or(task_is_live)),
    );
    drop(sup);
    for event in &live {
        if let SystemNotification::UserMessage { text, images } = event {
            events::bus().publish(Event::QueuedInputSent {
                text: text.clone(),
                images: images.clone(),
            });
        }
    }
    live
}

/// Renders the notifications for the model and reads the images the user's
/// mid-turn lines name, in order. The images become attachments of the
/// tool result that hands the lines over rather than a user message of
/// their own: a user message cannot sit between a round's tool calls and
/// their results, and every provider already renders a tool result's
/// attachments as images (inside the tool result for Anthropic, Bedrock
/// and OpenAI Responses, in a user message or turn right after the round's
/// tool results for OpenAI Chat and Gemini). An image that cannot be read
/// is left out with a warning, and its line says so to the model; so is
/// every image past `room` (what the result's own attachments leave of
/// the per-result cap) and every image on a model without vision. The
/// line's `images` counts only the ones attached. The model is told which
/// image was left out by its `[Image #N]`; the path appears only in the
/// local warning.
async fn load_user_images(
    ctx: &RequestContext,
    notifications: &[SystemNotification],
    room: usize,
) -> (Vec<Value>, Vec<ImageAttachment>) {
    let model = ctx.current_model();
    let vision = model.supports_vision();
    let mut values = Vec::with_capacity(notifications.len());
    let mut attachments = Vec::new();
    for notification in notifications {
        let mut value = notification.to_value();
        let mut failed = Vec::new();
        let mut attached = 0;
        for (number, path) in notification.numbered_images() {
            let prepared = if !vision {
                Err(anyhow!(vision_unsupported_message(model)))
            } else if attachments.len() >= room {
                Err(anyhow!(
                    "at most {MAX_ATTACHMENTS_PER_TOOL_RESULT} images per tool result"
                ))
            } else {
                prepare_image_file_blocking(path.into()).await
            };
            match prepared {
                Ok(image) => {
                    attachments.push(ImageAttachment::from_prepared(path, &image));
                    attached += 1;
                }
                Err(err) => {
                    let plain = format!("Could not attach '{path}' to your message: {err:#}");
                    emit_tool_warning(
                        ctx.ui.as_ref(),
                        ctx.current_depth,
                        &sanitize_display_text(&plain),
                        &plain,
                    );
                    failed.push(format!(
                        "[Image #{number}]: {}",
                        reason_without_path(&err, path)
                    ));
                }
            }
        }
        if !failed.is_empty() {
            value["images_not_attached"] = json!(failed);
            if attached == 0 {
                if let Some(map) = value.as_object_mut() {
                    map.remove("images");
                }
            } else {
                value["images"] = json!(attached);
            }
        }
        values.push(value);
    }
    (values, attachments)
}

/// `err` with `path` named only as "the image", for the model: the reasons
/// `prepare_image_file` gives quote the path they failed on.
fn reason_without_path(err: &anyhow::Error, path: &str) -> String {
    let reason = format!("{err:#}");
    if path.is_empty() {
        return reason;
    }
    reason
        .replace(&format!("'{path}'"), "the image")
        .replace(path, "the image")
}

/// Single-pass merge of both system channels onto the last tool result of a
/// batch: pending escalations (children are blocked; listed first) and
/// system notifications (background-task completions, steers and user messages
/// typed mid-turn), whose instruction is derived from the kinds of entries present.
/// A single pass is mandatory: two independent mergers would each apply the
/// non-object wrap and nest the output twice. With both channels empty this
/// is a no-op, and with only escalations it produces exactly the
/// pre-notification output shape.
/// With `accepts_user_after_tool` false, whether the user's images are sent
/// depends on which serializer the client config selects, which is not known
/// here, so the instruction neither promises nor denies them.
fn merge_system_channel(
    last: &mut ToolResult,
    escalations: Vec<Value>,
    notifications: Vec<Value>,
    accepts_user_after_tool: bool,
) {
    if escalations.is_empty() && notifications.is_empty() {
        return;
    }

    let escalation_instruction = "Child agents are BLOCKED waiting for your reply. \
        Call agent__reply_escalation for each pending escalation to unblock them.";
    let notification_instruction =
        notification_instruction(&notifications, accepts_user_after_tool);

    let map = output_object(&mut last.output);

    if !escalations.is_empty() {
        map.insert("pending_escalations".into(), json!(escalations));
        map.insert(
            "escalation_instruction".into(),
            json!(escalation_instruction),
        );
    }

    last.user_messages.extend(
        notifications
            .iter()
            .filter(|n| n.get("event").and_then(Value::as_str) == Some(USER_MESSAGE_EVENT))
            .filter_map(|n| n.get("text").and_then(Value::as_str).map(str::to_string)),
    );
    if !notifications.is_empty() {
        map.insert("system_notifications".into(), json!(notifications));
        map.insert(
            "notification_instruction".into(),
            json!(notification_instruction),
        );
    }
}

fn notification_instruction(notifications: &[Value], accepts_user_after_tool: bool) -> String {
    let task_instruction = TASK_NOTIFICATION_INSTRUCTION;
    let has_event = |event: &str| {
        notifications
            .iter()
            .any(|n| n.get("event").and_then(Value::as_str) == Some(event))
    };
    let has_tasks = notifications.iter().any(|n| {
        !matches!(
            n.get("event").and_then(Value::as_str),
            Some(USER_MESSAGE_EVENT | STEER_EVENT)
        )
    });
    let has_steer = has_event(STEER_EVENT);
    let has_user_message = has_event(USER_MESSAGE_EVENT);
    let has_user_images = notifications.iter().any(|n| {
        n.get("event").and_then(Value::as_str) == Some(USER_MESSAGE_EVENT)
            && n.get("images").is_some()
    });
    let user_message_instruction = match (has_user_images, accepts_user_after_tool) {
        (false, _) => USER_MESSAGE_INSTRUCTION,
        (true, true) => USER_MESSAGE_WITH_IMAGES_INSTRUCTION,
        (true, false) => USER_MESSAGE_IMAGES_MAY_BE_DROPPED_INSTRUCTION,
    };
    let mut task_instruction = task_instruction.to_string();
    if notifications
        .iter()
        .any(|note| note["channel"] == Channel::Mesh.as_str())
    {
        task_instruction.push_str(
            " Mesh entries: mesh__collect --id <id> for a peer's reply to your question, \
             mesh__check_inbox for new peer messages, asks or bulletins. An entry with \
             `count` stands for that many identical notifications (same event, id, reporting \
             tool and next_action).",
        );
    }
    let present: Vec<&str> = [
        (has_tasks, task_instruction.as_str()),
        (has_steer, STEER_INSTRUCTION),
        (has_user_message, user_message_instruction),
    ]
    .into_iter()
    .filter_map(|(present, instruction)| present.then_some(instruction))
    .collect();
    if present.is_empty() {
        task_instruction
    } else {
        present.join(" ")
    }
}

/// Takes the steer entries back out of `last`'s notifications, for a result stored
/// after the request that would have sent it failed: its steers are offered again,
/// so the stored copy must not hand them over a second time. A result with no steer
/// entry is left untouched.
pub(crate) fn withdraw_steer_notifications(last: &mut ToolResult, accepts_user_after_tool: bool) {
    let Some(map) = last.output.as_object_mut() else {
        return;
    };
    let Some(Value::Array(notifications)) = map.get_mut("system_notifications") else {
        return;
    };
    let before = notifications.len();
    notifications.retain(|n| n.get("event").and_then(Value::as_str) != Some(STEER_EVENT));
    if notifications.len() == before {
        return;
    }
    if notifications.is_empty() {
        map.remove("system_notifications");
        map.remove("notification_instruction");
    } else {
        let instruction = notification_instruction(notifications, accepts_user_after_tool);
        map.insert("notification_instruction".into(), json!(instruction));
    }
}

/// `value` as an object, first moving a non-object under an `output` key.
fn output_object(value: &mut Value) -> &mut serde_json::Map<String, Value> {
    if !value.is_object() {
        let mut map = serde_json::Map::new();
        map.insert("output".into(), value.take());
        *value = Value::Object(map);
    }
    match value {
        Value::Object(map) => map,
        _ => unreachable!(),
    }
}

/// `messages` under `one`'s header, or numbered under `several(count)`'s.
fn messages_under(
    messages: &[String],
    one: &'static str,
    several: impl FnOnce(usize) -> String,
) -> Option<String> {
    match messages {
        [] => None,
        [message] => Some(format!("{one}\n{message}")),
        messages => {
            let body = messages
                .iter()
                .enumerate()
                .map(|(i, message)| format!("Message {}:\n{message}", i + 1))
                .collect::<Vec<_>>()
                .join("\n\n");
            Some(format!("{}\n{body}", several(messages.len())))
        }
    }
}

/// Escalation-only entry point retained so the characterization tests that
/// pinned the pre-merger output shape keep proving, unmodified, that
/// `merge_system_channel` with no notifications is byte-identical to the
/// injection behavior they were written against.
#[cfg(test)]
fn inject_escalation_notification(last: &mut ToolResult, summary: Vec<Value>) {
    merge_system_channel(last, summary, vec![], true);
}

/// Turns a collect or wait that returned early for a mid-turn message into
/// the result a Ctrl-C gives, for when that message is taken back: the
/// early return's own text tells the model to answer a message that is no
/// longer there. Any other output is left as it is. Of the early return,
/// only the keys `merge_system_channel` added beside the tool's own are kept.
pub(crate) fn undo_user_message_return(tool: &str, output: &mut Value) {
    if output["status"] != "user_message" {
        return;
    }
    let id = output["id"].as_str().unwrap_or_default();
    let interrupted = match tool {
        "agent__collect" => agents::collect_interrupted(id, &output["session_id"]),
        "agent__wait" => agents::wait_interrupted(&output["running"], &output["unknown"]),
        "job__collect" => jobs::collect_interrupted(id),
        "job__wait" => jobs::wait_interrupted(&output["running"], &output["unknown"]),
        _ => return,
    };
    let (Value::Object(map), Value::Object(mut interrupted)) = (output, interrupted) else {
        return;
    };
    for key in [
        "pending_escalations",
        "escalation_instruction",
        "system_notifications",
        "notification_instruction",
    ] {
        if let Some(value) = map.remove(key) {
            interrupted.insert(key.into(), value);
        }
    }
    *map = interrupted;
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ToolResult {
    pub call: ToolCall,
    pub output: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub thinking: Vec<ThinkingBlock>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<ImageAttachment>,
    /// What the user sent mid-turn that this result handed the model, kept
    /// apart from `output` so a tool cannot pass its own text off as the
    /// user's to `.undo`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub user_messages: Vec<String>,
    /// Where the images sent with `user_messages` came from. They are the
    /// last this many `attachments`, and `.undo` takes them back with the
    /// messages.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub user_images: Vec<String>,
    /// The images pasted into each of `user_messages`, one list per
    /// message, whose `[Image #N]` names its Nth: what `.undo` gives back
    /// to the composer.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub user_message_images: Vec<Vec<String>>,
    /// The model's visible reply to this result's `user_messages`, from a
    /// response that was not allowed to call tools. `expand_forced_replies`
    /// sends it after this round, followed by a transient resume prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forced_reply: Option<String>,
    /// Messages delivered in an earlier round that the model has not answered
    /// in visible text; `user_turn_text` repeats them under a reminder header.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unanswered_user_messages: Vec<String>,
}

impl ToolResult {
    pub fn new(call: ToolCall, output: Value) -> Self {
        Self {
            call,
            output,
            text: None,
            thinking: vec![],
            attachments: vec![],
            user_messages: vec![],
            user_images: vec![],
            user_message_images: vec![],
            forced_reply: None,
            unanswered_user_messages: vec![],
        }
    }

    pub fn with_attachments(mut self, attachments: Vec<ImageAttachment>) -> Self {
        self.attachments = attachments;
        self
    }

    /// Each attachment with the text that introduces it to a provider that
    /// sends images apart from the tool output. The tool's own images name
    /// `call`, the provider's way of pointing at this call; the trailing
    /// `user_images` name the `[Image #N]` of the mid-turn line that sent
    /// them, so the model does not take the user's image for tool output.
    pub fn labeled_attachments<'a>(
        &'a self,
        call: &'a str,
    ) -> impl Iterator<Item = (String, &'a ImageAttachment)> + 'a {
        self.user_labeled_attachments()
            .map(move |(label, attachment)| {
                let label = label.unwrap_or_else(|| {
                    format!("Image output from tool call {call}: {}", attachment.source)
                });
                (label, attachment)
            })
    }

    /// Each attachment with, for the trailing `user_images` only, the text
    /// naming the `[Image #N]` of the mid-turn line that sent it. The tool's
    /// own images get `None`, for a provider that sends them inside the
    /// tool result unlabeled.
    pub fn user_labeled_attachments(
        &self,
    ) -> impl Iterator<Item = (Option<String>, &ImageAttachment)> + '_ {
        let tool_images = self
            .attachments
            .len()
            .saturating_sub(self.user_images.len());
        let (tool, user) = self.attachments.split_at(tool_images);
        let tool = tool.iter().map(|attachment| (None, attachment));
        let user = user
            .iter()
            .zip(self.user_image_numbers())
            .map(|(attachment, number)| {
                let label = format!("Image #{number} from the user's message sent mid-turn");
                (Some(label), attachment)
            });
        tool.chain(user)
    }

    /// The user's mid-turn messages as a user turn to send after this
    /// round's tool results, so the model answers them as the user's words
    /// rather than reading them as tool output, followed by any earlier
    /// messages still unanswered.
    pub fn user_turn_text(&self) -> Option<String> {
        let sent = messages_under(
            &self.user_messages,
            USER_TURN_HEADER,
            user_turn_header_plural,
        );
        let unanswered = messages_under(
            &self.unanswered_user_messages,
            UNANSWERED_USER_TURN_HEADER,
            unanswered_user_turn_header_plural,
        );
        match (sent, unanswered) {
            (Some(sent), Some(unanswered)) => Some(format!("{sent}\n\n{unanswered}")),
            (sent, unanswered) => sent.or(unanswered),
        }
    }

    /// `user_turn_text` without the reply instruction, for an earlier
    /// round's messages carried in a later round's user turn.
    pub fn user_turn_record(&self) -> Option<String> {
        messages_under(
            &self.user_messages,
            USER_TURN_RECORD_HEADER,
            user_turn_record_header_plural,
        )
    }

    /// Asks the model again for a reply to `messages`, delivered earlier this
    /// turn and not yet answered in visible text. A model that takes no user
    /// content after tool results gets them in the output instead.
    pub(crate) fn remind_unanswered(&mut self, messages: &[String], accepts_user_after_tool: bool) {
        self.unanswered_user_messages.extend_from_slice(messages);
        if !accepts_user_after_tool {
            let map = output_object(&mut self.output);
            map.insert(
                "unanswered_user_messages".into(),
                json!(self.unanswered_user_messages),
            );
            map.insert(
                "unanswered_instruction".into(),
                json!(UNANSWERED_USER_TURN_HEADER),
            );
        }
    }

    /// Keeps the attachments `admit` accepts, asked once per attachment in
    /// order, and drops the user's dropped images from `user_images` too so
    /// they stay the trailing attachments. Returns how many of the tool's
    /// and how many of the user's images were dropped.
    pub fn retain_attachments(&mut self, mut admit: impl FnMut() -> bool) -> (usize, usize) {
        let keep: Vec<bool> = self.attachments.iter().map(|_| admit()).collect();
        let tool_images = keep.len().saturating_sub(self.user_images.len());
        let (tool_keep, user_keep) = keep.split_at(tool_images);
        let dropped = |keep: &[bool]| keep.iter().filter(|kept| !**kept).count();
        let (tool_dropped, user_dropped) = (dropped(tool_keep), dropped(user_keep));
        let mut kept = keep.iter();
        self.attachments.retain(|_| kept.next() == Some(&true));
        let mut kept = user_keep.iter();
        self.user_images.retain(|_| kept.next() == Some(&true));
        (tool_dropped, user_dropped)
    }

    /// The `[Image #N]` each of `user_images` was sent as, found by walking
    /// the lines' placeholders in the order their images were loaded,
    /// past any image that was left out.
    fn user_image_numbers(&self) -> Vec<usize> {
        let mut named = self
            .user_messages
            .iter()
            .zip(&self.user_message_images)
            .flat_map(|(text, images)| {
                crate::repl::recorded_placeholder_indices(text, images.len())
                    .map(move |(_, index)| (images[index].as_str(), index + 1))
            });
        self.user_images
            .iter()
            .enumerate()
            .map(|(position, source)| {
                named
                    .by_ref()
                    .find(|(path, _)| path == source)
                    .map_or(position + 1, |(_, number)| number)
            })
            .collect()
    }

    /// Cuts an output longer than `cap` chars down to its first and last
    /// `cap / 2` chars around an omission line. String output is measured
    /// as the raw string, anything else as compact JSON. With a `spill_dir`
    /// the full text is written there and the marker names the file, to be
    /// read with fs_read or fs_grep.
    pub fn truncate_to(self, cap: usize, spill_dir: Option<&Path>) -> Self {
        self.truncated(cap, spill_dir.map(|dir| (dir, &["fs_read", "fs_grep"][..])))
    }

    /// [`Self::truncate_to`], naming `readers` as the tools to read the spill
    /// file with. Without readers nothing is spilled.
    pub fn truncate_with_spill(self, cap: usize, spill_dir: &Path, readers: &[&str]) -> Self {
        self.truncated(cap, (!readers.is_empty()).then_some((spill_dir, readers)))
    }

    fn truncated(mut self, cap: usize, spill: Option<(&Path, &[&str])>) -> Self {
        let text = match &self.output {
            Value::String(s) => Cow::Borrowed(s.as_str()),
            other => Cow::Owned(other.to_string()),
        };
        let total = text.chars().count();
        if total <= cap {
            return self;
        }

        let head_chars = cap / 2;
        let tail_chars = cap - head_chars;
        let byte_at = |char_index: usize| {
            text.char_indices()
                .nth(char_index)
                .map_or(text.len(), |(byte, _)| byte)
        };
        let head = &text[..byte_at(head_chars)];
        let tail = &text[byte_at(total - tail_chars)..];
        let omitted = total - head_chars - tail_chars;
        let full_output = spill
            .and_then(|(dir, readers)| Some((spill_full_output(dir, &text)?, readers)))
            .map(|(path, readers)| {
                format!(
                    " Full output: {} (read it with {})",
                    path.display(),
                    spill_reader_hint(readers)
                )
            })
            .unwrap_or_default();
        let truncated = format!(
            "[truncated: tool output was {total} chars; showing the first {head_chars} and last {tail_chars}.{full_output}]\n\
             {head}\n[... {omitted} chars omitted ...]\n{tail}"
        );
        self.output = json!(truncated);
        self
    }
}

fn spill_full_output(dir: &Path, text: &str) -> Option<PathBuf> {
    match spill(dir, None, "txt", text.as_bytes()) {
        Ok(spilled) => Some(spilled.path),
        Err(err) => {
            warn!(
                "Failed to spill truncated tool output to {}: {err}",
                dir.display()
            );
            None
        }
    }
}

/// `readers` as a phrase: "fs_read offset/limit, fs_cat or fs_grep".
fn spill_reader_hint(readers: &[&str]) -> String {
    let named: Vec<String> = readers
        .iter()
        .map(|tool| match *tool {
            "fs_read" => "fs_read offset/limit".to_string(),
            other => other.to_string(),
        })
        .collect();
    match named.split_last() {
        Some((last, [])) => last.clone(),
        Some((last, rest)) => format!("{} or {last}", rest.join(", ")),
        None => String::new(),
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct ImageAttachment {
    /// Display label for the image: an absolute path or `mcp:<server>`.
    pub source: String,
    pub mime_type: String,
    /// Base64 payload without the `data:` URL prefix.
    pub data: String,
}

impl ImageAttachment {
    pub fn from_prepared(source: impl Into<String>, image: &PreparedImage) -> Self {
        Self {
            source: source.into(),
            mime_type: image.mime_type.clone(),
            data: image.base64_data.clone(),
        }
    }

    pub fn to_data_url(&self) -> String {
        format!("data:{};base64,{}", self.mime_type, self.data)
    }
}

#[derive(Debug, Clone)]
pub struct ToolOutput {
    pub value: Value,
    pub attachments: Vec<ImageAttachment>,
}

impl From<Value> for ToolOutput {
    fn from(value: Value) -> Self {
        Self {
            value,
            attachments: vec![],
        }
    }
}

fn gated_meta_function_prefixes(features: &McpServerFeatures) -> Vec<&'static str> {
    MCP_META_FUNCTION_PREFIXES
        .into_iter()
        .filter(|&prefix| match prefix {
            MCP_INVOKE_META_FUNCTION_NAME_PREFIX => features.tools,
            MCP_READ_META_FUNCTION_NAME_PREFIX => features.resources,
            MCP_PROMPT_META_FUNCTION_NAME_PREFIX => features.prompts,
            _ => true,
        })
        .collect()
}

#[derive(Debug, Clone, Default)]
pub struct Functions {
    declarations: Vec<FunctionDeclaration>,
}

impl Functions {
    pub fn install_builtin_global_tools(force: bool) -> Result<()> {
        info!(
            "Installing global built-in functions in {}",
            paths::functions_dir().display()
        );

        for file in FunctionAssets::iter() {
            debug!("Processing function file: {}", file.as_ref());
            if file.as_ref().starts_with("scripts/") {
                debug!("Skipping script file: {}", file.as_ref());
                continue;
            }

            let embedded_file = FunctionAssets::get(&file).ok_or_else(|| {
                anyhow!("Failed to load embedded function file: {}", file.as_ref())
            })?;
            let content = unsafe { std::str::from_utf8_unchecked(&embedded_file.data) };
            let file_path = if file.as_ref() == "mcp.json" {
                paths::mcp_config_file()
            } else {
                paths::functions_dir().join(file.as_ref())
            };
            let is_script = file_path
                .extension()
                .and_then(OsStr::to_str)
                .is_some_and(|ext| Language::from_extension(ext) != Language::Unsupported);

            let force_this = force && file.as_ref() != "mcp.json";
            if file_path.exists() && !force_this {
                debug!(
                    "Function file already exists, skipping: {}",
                    file_path.display()
                );
                continue;
            }

            ensure_parent_exists(&file_path)?;
            info!("Creating function file: {}", file_path.display());
            write_file_atomic(&file_path, content, is_script.then_some(0o755))?;
        }

        Ok(())
    }

    pub fn install_mcp_config() -> Result<()> {
        let file_path = paths::mcp_config_file();
        let embedded = FunctionAssets::get("mcp.json")
            .ok_or_else(|| anyhow!("Failed to load embedded mcp.json"))?;
        let bundled_content = unsafe { std::str::from_utf8_unchecked(&embedded.data) };
        let bundled: McpServersConfig =
            serde_json::from_str(bundled_content).context("failed to parse embedded mcp.json")?;

        ensure_parent_exists(&file_path)?;

        let mut merged = if file_path.exists() {
            let existing =
                fs::read_to_string(&file_path).context("failed to read existing mcp.json")?;
            serde_json::from_str::<McpServersConfig>(&existing)
                .context("failed to parse existing mcp.json")?
        } else {
            McpServersConfig {
                mcp_servers: IndexMap::new(),
                ..Default::default()
            }
        };

        let mut added = Vec::new();
        for (name, server) in bundled.mcp_servers {
            if !merged.mcp_servers.contains_key(&name) {
                merged.mcp_servers.insert(name.clone(), server);
                added.push(name);
            }
        }

        info!("Merging bundled MCP config into: {}", file_path.display());

        let serialized =
            serde_json::to_string_pretty(&merged).context("failed to serialize merged mcp.json")?;
        write_file_atomic(&file_path, &serialized, None)
            .context("failed to write merged mcp.json")?;

        if !added.is_empty() {
            OutputSink::diagnostic()
                .println(format_args!("  + new MCP servers: {}", added.join(", ")));
        }

        Ok(())
    }

    pub fn init(visible_tools: Option<&[String]>) -> Result<Self> {
        Self::remove_stale_global_function_binaries()?;

        let (visible_tools, lenient) = match visible_tools {
            Some(tools) => (tools.to_vec(), false),
            None => (all_tool_source_files()?, true),
        };

        let declarations = Self {
            declarations: Self::build_global_tool_declarations(&visible_tools, lenient)?,
        };

        info!(
            "Building global function binaries in {}",
            paths::functions_bin_dir().display()
        );
        Self::build_global_function_binaries(&visible_tools, None, lenient)?;

        Ok(declarations)
    }

    pub fn init_agent(name: &str, global_tools: &[String]) -> Result<Self> {
        Self::remove_stale_agent_bin_entries(name)?;

        let builtin = crate::config::reserved_agent(name).is_some();
        if builtin && !global_tools.is_empty() {
            warn!("Ignoring global tools declared for built-in agent {name}: {global_tools:?}");
        }
        let global_tools: &[String] = if builtin { &[] } else { global_tools };
        let global_tools_declarations = if !global_tools.is_empty() {
            info!("Loading global tools for agent: {name}: {global_tools:?}");
            let tools_declarations = Self::build_global_tool_declarations(global_tools, false)?;

            info!(
                "Building global function binaries required by agent: {name} in {}",
                paths::functions_bin_dir().display()
            );
            Self::build_global_function_binaries(global_tools, Some(name), false)?;
            tools_declarations
        } else {
            debug!("No global tools found for agent: {}", name);
            Vec::new()
        };
        let agent_script_declarations = match paths::agent_functions_file(name) {
            Ok(path) if path.exists() => {
                info!(
                    "Loading functions script for agent: {name} from {}",
                    path.display()
                );
                let script_declarations = Self::generate_declarations(&path)?;
                debug!("agent_declarations: {:#?}", script_declarations);

                info!(
                    "Building function binary for agent: {name} in {}",
                    paths::agent_bin_dir(name).display()
                );
                Self::build_agent_tool_binaries(name)?;
                script_declarations
            }
            _ => {
                debug!("No functions script found for agent: {}", name);
                Vec::new()
            }
        };
        let declarations = [global_tools_declarations, agent_script_declarations].concat();

        Ok(Self { declarations })
    }

    pub fn find(&self, name: &str) -> Option<&FunctionDeclaration> {
        self.declarations.iter().find(|v| v.name == name)
    }

    pub fn contains(&self, name: &str) -> bool {
        self.declarations.iter().any(|v| v.name == name)
    }

    pub fn declarations(&self) -> &[FunctionDeclaration] {
        &self.declarations
    }

    pub fn is_empty(&self) -> bool {
        self.declarations.is_empty()
    }

    pub fn append_todo_functions(&mut self) {
        self.declarations.extend(todo::todo_function_declarations());
    }

    pub fn remove_todo_functions(&mut self) {
        self.declarations
            .retain(|f| !f.name.starts_with(TODO_FUNCTION_PREFIX));
    }

    pub fn append_memory_functions(&mut self) {
        if worker_run_exec() {
            return;
        }
        self.declarations
            .extend(memory::memory_function_declarations());
    }

    pub fn remove_memory_functions(&mut self) {
        self.declarations
            .retain(|f| !f.name.starts_with(MEMORY_FUNCTION_PREFIX));
    }

    pub fn append_artifact_functions(&mut self) {
        if worker_run_exec() {
            return;
        }
        self.declarations
            .extend(artifacts::artifact_function_declarations());
    }

    pub fn append_skill_functions(&mut self) {
        self.declarations
            .extend(skill::skill_function_declarations());
    }

    pub fn append_supervisor_functions(&mut self) {
        self.declarations
            .extend(agents::agent_function_declarations());
        self.declarations
            .extend(agents::escalation_function_declarations());
    }

    pub fn append_job_functions(&mut self) {
        self.declarations.extend(jobs::job_function_declarations());
    }

    pub fn append_mesh_functions(&mut self) {
        if worker_run_exec() {
            return;
        }
        self.declarations.extend(mesh::mesh_function_declarations());
    }

    pub fn remove_mesh_functions(&mut self) {
        self.declarations.retain(|f| !is_mesh_tool(&f.name));
    }

    pub fn has_mesh_functions(&self) -> bool {
        self.declarations.iter().any(|f| is_mesh_tool(&f.name))
    }

    #[cfg(test)]
    pub fn append_declaration(&mut self, declaration: FunctionDeclaration) {
        self.declarations.push(declaration);
    }

    pub fn append_teammate_functions(&mut self) {
        self.declarations
            .extend(agents::teammate_function_declarations());
    }

    pub fn append_user_interaction_functions(&mut self) {
        self.declarations
            .extend(user_interaction::user_interaction_function_declarations());
    }

    pub fn append_envoy_refuse_function(&mut self) {
        self.declarations
            .push(envoy_refuse::envoy_refuse_function_declaration());
    }

    pub fn append_rag_query_functions(&mut self) {
        if worker_run_exec() {
            return;
        }
        self.declarations
            .extend(rag_query::rag_query_function_declarations());
    }

    pub fn remove_rag_query_functions(&mut self) {
        self.declarations
            .retain(|f| !f.name.starts_with(RAG_FUNCTION_PREFIX));
    }

    pub fn append_mcp_meta_functions(&mut self, mcp_servers: Vec<McpServerFeatures>) {
        let mut invoke_function_properties = IndexMap::new();
        invoke_function_properties.insert(
            "tool".to_string(),
            JsonSchema {
                type_value: Some("string".to_string()),
                ..Default::default()
            },
        );
        invoke_function_properties.insert(
            "arguments".to_string(),
            JsonSchema {
                type_value: Some("object".to_string()),
                ..Default::default()
            },
        );

        let mut search_function_properties = IndexMap::new();
        search_function_properties.insert(
            "query".to_string(),
            JsonSchema {
                type_value: Some("string".to_string()),
                description: Some("Generalized explanation of what you want to do".into()),
                ..Default::default()
            },
        );
        search_function_properties.insert(
            "top_k".to_string(),
            JsonSchema {
                type_value: Some("integer".to_string()),
                description: Some("How many results to return, between 1 and 20".into()),
                default: Some(Value::from(8usize)),
                ..Default::default()
            },
        );

        let mut describe_function_properties = IndexMap::new();
        describe_function_properties.insert(
            "tool".to_string(),
            JsonSchema {
                type_value: Some("string".to_string()),
                description: Some("The name of the tool; e.g., search_issues".into()),
                ..Default::default()
            },
        );
        describe_function_properties.insert(
            "kind".to_string(),
            JsonSchema {
                type_value: Some("string".to_string()),
                description: Some(
                    "Catalog item kind: tool (default), resource, resource_template, or prompt"
                        .into(),
                ),
                default: Some(Value::from("tool")),
                ..Default::default()
            },
        );

        let mut read_function_properties = IndexMap::new();
        read_function_properties.insert(
            "uri".to_string(),
            JsonSchema {
                type_value: Some("string".to_string()),
                description: Some(
                    "Resource URI, or a resource template with {var} placeholders".into(),
                ),
                ..Default::default()
            },
        );
        read_function_properties.insert(
            "arguments".to_string(),
            JsonSchema {
                type_value: Some("object".to_string()),
                description: Some("Template variable values (RFC 6570 Level 1 only)".into()),
                ..Default::default()
            },
        );
        read_function_properties.insert(
            "pattern".to_string(),
            JsonSchema {
                type_value: Some("string".to_string()),
                description: Some(
                    "Optional regex; returns only matching lines (with context) from text content"
                        .into(),
                ),
                ..Default::default()
            },
        );
        read_function_properties.insert(
            "offset".to_string(),
            JsonSchema {
                type_value: Some("integer".to_string()),
                description: Some(
                    "Byte offset for paging text. When pattern is set, offsets (and \
                     next_offset/total_bytes in the result) refer to the filtered stream, not \
                     the raw resource"
                        .into(),
                ),
                default: Some(Value::from(0usize)),
                ..Default::default()
            },
        );
        read_function_properties.insert(
            "max_bytes".to_string(),
            JsonSchema {
                type_value: Some("integer".to_string()),
                description: Some(format!(
                    "Max text bytes to return (clamped to {})",
                    render::TEXT_MAX_BYTES_CLAMP
                )),
                default: Some(Value::from(render::DEFAULT_TEXT_MAX_BYTES)),
                ..Default::default()
            },
        );

        let mut prompt_function_properties = IndexMap::new();
        prompt_function_properties.insert(
            "prompt".to_string(),
            JsonSchema {
                type_value: Some("string".to_string()),
                ..Default::default()
            },
        );
        prompt_function_properties.insert(
            "arguments".to_string(),
            JsonSchema {
                type_value: Some("object".to_string()),
                description: Some("String values only; prompt arguments have no schemas".into()),
                ..Default::default()
            },
        );

        for features in mcp_servers {
            let server = &features.name;
            let search_function_name = format!("{}_{server}", MCP_SEARCH_META_FUNCTION_NAME_PREFIX);
            let describe_function_name =
                format!("{}_{server}", MCP_DESCRIBE_META_FUNCTION_NAME_PREFIX);
            let invoke_function_name = format!("{}_{server}", MCP_INVOKE_META_FUNCTION_NAME_PREFIX);
            let read_function_name = format!("{}_{server}", MCP_READ_META_FUNCTION_NAME_PREFIX);
            let prompt_function_name = format!("{}_{server}", MCP_PROMPT_META_FUNCTION_NAME_PREFIX);
            for prefix in gated_meta_function_prefixes(&features) {
                match prefix {
                    MCP_INVOKE_META_FUNCTION_NAME_PREFIX => {
                        self.declarations.push(FunctionDeclaration {
                            name: invoke_function_name.clone(),
                            description: formatdoc!(
                                r#"
                                Invoke the specified tool on the {server} MCP server. Always call {describe_function_name} first to
                                find the correct invocation schema for the given tool.
                                "#
                            ),
                            parameters: JsonSchema {
                                type_value: Some("object".to_string()),
                                properties: Some(invoke_function_properties.clone()),
                                required: Some(vec!["tool".to_string()]),
                                ..Default::default()
                            },
                            agent: false,
                        });
                    }
                    MCP_SEARCH_META_FUNCTION_NAME_PREFIX => {
                        self.declarations.push(FunctionDeclaration {
                            name: search_function_name.clone(),
                            description: formatdoc!(
                                r#"
                                Find candidate tools by keywords for the {server} MCP server. Returns small suggestions; fetch
                                schemas with {describe_function_name}.
                                "#
                            ),
                            parameters: JsonSchema {
                                type_value: Some("object".to_string()),
                                properties: Some(search_function_properties.clone()),
                                required: Some(vec!["query".to_string()]),
                                ..Default::default()
                            },
                            agent: false,
                        });
                    }
                    MCP_DESCRIBE_META_FUNCTION_NAME_PREFIX => {
                        self.declarations.push(FunctionDeclaration {
                            name: describe_function_name.clone(),
                            description: "Get the full schema or metadata for exactly one MCP \
                                          catalog item: a tool, resource, resource template, or \
                                          prompt."
                                .to_string(),
                            parameters: JsonSchema {
                                type_value: Some("object".to_string()),
                                properties: Some(describe_function_properties.clone()),
                                required: Some(vec!["tool".to_string()]),
                                ..Default::default()
                            },
                            agent: false,
                        });
                    }
                    MCP_READ_META_FUNCTION_NAME_PREFIX => {
                        self.declarations.push(FunctionDeclaration {
                            name: read_function_name.clone(),
                            description: formatdoc!(
                                r#"
                                Read a resource, or expand a resource template, from the {server} MCP server. Call
                                {describe_function_name} with kind "resource" or "resource_template" to find URIs and
                                template variables. Text content is paged via offset/max_bytes and can be filtered
                                with pattern; binary content is spilled to disk and its metadata returned.
                                "#
                            ),
                            parameters: JsonSchema {
                                type_value: Some("object".to_string()),
                                properties: Some(read_function_properties.clone()),
                                required: Some(vec!["uri".to_string()]),
                                ..Default::default()
                            },
                            agent: false,
                        });
                    }
                    MCP_PROMPT_META_FUNCTION_NAME_PREFIX => {
                        self.declarations.push(FunctionDeclaration {
                            name: prompt_function_name.clone(),
                            description: formatdoc!(
                                r#"
                                Fetch a prompt from the {server} MCP server, rendered with the given arguments. Call
                                {describe_function_name} with kind "prompt" to discover prompt names and their
                                arguments. The result is the prompt text, labeled per message; fold it into your
                                reasoning.
                                "#
                            ),
                            parameters: JsonSchema {
                                type_value: Some("object".to_string()),
                                properties: Some(prompt_function_properties.clone()),
                                required: Some(vec!["prompt".to_string()]),
                                ..Default::default()
                            },
                            agent: false,
                        });
                    }
                    _ => debug_assert!(false, "unhandled MCP meta-function prefix: {prefix}"),
                }
            }
        }
    }

    fn build_global_tool_declarations(
        enabled_tools: &[String],
        lenient: bool,
    ) -> Result<Vec<FunctionDeclaration>> {
        let global_tools_directory = paths::global_tools_dir();
        let mut function_declarations = Vec::new();

        for tool in enabled_tools {
            match Self::generate_declarations(&global_tools_directory.join(tool)) {
                Ok(declaration) => function_declarations.extend(declaration),
                Err(err) if lenient => warn!("Skipping tool {tool}: {err}"),
                Err(err) => return Err(err),
            }
        }

        Ok(function_declarations)
    }

    fn generate_declarations(tools_file_path: &Path) -> Result<Vec<FunctionDeclaration>> {
        info!(
            "Loading tool definitions from {}",
            tools_file_path.display()
        );
        let file_name = tools_file_path
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or_else(|| {
                anyhow::format_err!("Unable to extract file name from path: {tools_file_path:?}")
            })?;

        match File::open(tools_file_path) {
            Ok(tool_file) => {
                let language = Language::from(
                    &tools_file_path
                        .extension()
                        .and_then(OsStr::to_str)
                        .map(|s| s.to_lowercase())
                        .ok_or_else(|| {
                            anyhow!("Unable to extract language from tool file: {file_name}")
                        })?,
                );

                match language {
                    Language::Bash => {
                        bash::generate_bash_declarations(tool_file, tools_file_path, file_name)
                    }
                    Language::Python => python::generate_python_declarations(
                        tool_file,
                        file_name,
                        tools_file_path.parent(),
                    ),
                    Language::TypeScript => typescript::generate_typescript_declarations(
                        tool_file,
                        file_name,
                        tools_file_path.parent(),
                    ),
                    Language::Unsupported => {
                        bail!("Unsupported tool file extension: {}", language.as_ref())
                    }
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                bail!(
                    "Tool definition file not found: {}",
                    tools_file_path.display()
                );
            }
            Err(err) => bail!("Unable to open tool definition file. {}", err),
        }
    }

    fn build_global_function_binaries(
        enabled_tools: &[String],
        agent_name: Option<&str>,
        lenient: bool,
    ) -> Result<()> {
        for tool in enabled_tools {
            match Self::build_global_function_binary(tool, agent_name) {
                Ok(()) => {}
                Err(err) if lenient => warn!("Skipping binary for tool {tool}: {err}"),
                Err(err) => return Err(err),
            }
        }

        Ok(())
    }

    fn build_global_function_binary(tool: &str, agent_name: Option<&str>) -> Result<()> {
        let language = Language::from(
            &Path::new(tool)
                .extension()
                .and_then(OsStr::to_str)
                .map(|s| s.to_lowercase())
                .ok_or_else(|| {
                    anyhow::format_err!("Unable to extract file extension from path: {tool:?}")
                })?,
        );
        let binary_name = Path::new(tool)
            .file_stem()
            .and_then(OsStr::to_str)
            .ok_or_else(|| {
                anyhow::format_err!("Unable to extract file name from path: {tool:?}")
            })?;

        if language == Language::Unsupported {
            bail!("Unsupported tool file extension: {}", language.as_ref());
        }

        let tool_path = paths::global_tools_dir().join(tool);
        let custom_runtime = extract_shebang_runtime(&tool_path);
        Self::build_binaries(
            binary_name,
            language,
            BinaryType::Tool(agent_name),
            custom_runtime.as_deref(),
        )
    }

    fn remove_stale_agent_bin_entries(name: &str) -> Result<()> {
        let agent_bin_directory = paths::agent_bin_dir(name);

        debug!(
            "Pruning stale entries in agent bin directory: {}",
            agent_bin_directory.display()
        );

        prune_stale_bin_entries(&agent_bin_directory, &tool_source_stems()?, Some(name))
    }

    fn remove_stale_global_function_binaries() -> Result<()> {
        let bin_dir = paths::functions_bin_dir();

        info!("Pruning stale function binaries in {}", bin_dir.display());

        prune_stale_bin_entries(&bin_dir, &tool_source_stems()?, None)
    }

    fn build_agent_tool_binaries(name: &str) -> Result<()> {
        let tools_file = paths::agent_functions_file(name)?;
        let language = Language::from(
            &tools_file
                .extension()
                .and_then(OsStr::to_str)
                .map(|s| s.to_lowercase())
                .ok_or_else(|| {
                    anyhow::format_err!("Unable to extract file extension from path: {name:?}")
                })?,
        );

        if language == Language::Unsupported {
            bail!("Unsupported tool file extension: {}", language.as_ref());
        }

        // A built-in never takes its interpreter from the tools file or the
        // cwd; only the one its source probed.
        let (binary_type, custom_runtime) = match crate::config::reserved_agent(name) {
            Some(canonical) => {
                if language != Language::Python {
                    bail!(
                        "Built-in agent '{canonical}' ships {} tools; only Python is supported",
                        language.as_ref()
                    );
                }
                let runtime =
                    crate::config::builtin_agent_tool_runtime(canonical).ok_or_else(|| {
                        anyhow!("Built-in agent '{canonical}' has no probed tool runtime")
                    })?;
                (
                    BinaryType::BuiltinAgent,
                    Some(runtime.display().to_string()),
                )
            }
            None => (BinaryType::Agent, extract_shebang_runtime(&tools_file)),
        };
        Self::build_binaries(name, language, binary_type, custom_runtime.as_deref())
    }

    const CWD_VENV_BEGIN: &str = "# cwd-venv-begin\n";
    const CWD_VENV_END: &str = "# cwd-venv-end\n";

    /// A built-in's shim must never re-exec into the user's project venv, so
    /// its render drops the marked block and refuses a template without one;
    /// every other render keeps the block and loses only the marker lines.
    fn strip_cwd_venv_block(content: &str, drop_block: bool) -> Result<String> {
        let markers = match (
            content.find(Self::CWD_VENV_BEGIN),
            content.find(Self::CWD_VENV_END),
        ) {
            (Some(begin), Some(end)) if begin < end => Some((begin, end)),
            _ => None,
        };
        match (markers, drop_block) {
            (Some((begin, end)), true) => Ok(format!(
                "{}{}",
                &content[..begin],
                &content[end + Self::CWD_VENV_END.len()..]
            )),
            (None, true) => bail!(
                "The shim template lacks the cwd-venv markers a built-in agent's render requires"
            ),
            (Some(_), false) => Ok(content.replacen(Self::CWD_VENV_BEGIN, "", 1).replacen(
                Self::CWD_VENV_END,
                "",
                1,
            )),
            (None, false) => Ok(content.to_string()),
        }
    }

    fn render_shim_template(
        content_template: &str,
        binary_name: &str,
        binary_type: &BinaryType,
    ) -> Result<String> {
        let functions_dir_env = get_env_name("functions_dir");
        let content_template = Self::strip_cwd_venv_block(
            content_template,
            matches!(binary_type, BinaryType::BuiltinAgent),
        )?;
        let rendered = match binary_type {
            BinaryType::Tool(None) => content_template
                .replace("{function_name}", binary_name)
                .replace("{root_dir_env}", &functions_dir_env)
                .replace("{root_dir_rel}", "..")
                .replace("{functions_dir_rel}", ".."),
            BinaryType::Tool(Some(agent_name)) => content_template
                .replace("{function_name}", binary_name)
                .replace(
                    "{root_dir_env}",
                    &format!("{}_DATA_DIR", normalize_env_name(agent_name)),
                )
                .replace("{root_dir_rel}", "..")
                .replace("{functions_dir_rel}", "../../../functions"),
            BinaryType::Agent => content_template
                .replace("{agent_name}", binary_name)
                .replace("{root_dir_env}", &get_env_name("config_dir"))
                .replace("{root_dir_rel}", "../../..")
                .replace("{functions_dir_rel}", "../../../functions"),
            BinaryType::BuiltinAgent => {
                let data_dir_env = format!("{}_DATA_DIR", normalize_env_name(binary_name));
                content_template
                    .replace("{agent_name}", binary_name)
                    .replace("{root_dir_env}", &data_dir_env)
                    .replace("{root_dir_rel}", "..")
                    .replace(
                        "{functions_dir_env}",
                        &format!("{}_FUNCTIONS_DIR", normalize_env_name(binary_name)),
                    )
                    .replace("{functions_dir_rel}", "../functions")
            }
        }
        .replace("{functions_dir_env}", &functions_dir_env);
        Ok(rendered)
    }

    #[cfg(windows)]
    fn build_binaries(
        binary_name: &str,
        language: Language,
        binary_type: BinaryType,
        custom_runtime: Option<&str>,
    ) -> Result<()> {
        use native::runtime;
        let (binary_file, binary_script_file) = match binary_type {
            BinaryType::Tool(None) => (
                paths::functions_bin_dir().join(format!("{binary_name}.cmd")),
                paths::functions_bin_dir()
                    .join(format!("run-{binary_name}.{}", language.to_extension())),
            ),
            BinaryType::Tool(Some(agent_name)) => (
                paths::agent_bin_dir(agent_name).join(format!("{binary_name}.cmd")),
                paths::agent_bin_dir(agent_name)
                    .join(format!("run-{binary_name}.{}", language.to_extension())),
            ),
            BinaryType::Agent | BinaryType::BuiltinAgent => (
                paths::agent_bin_dir(binary_name).join(format!("{binary_name}.cmd")),
                paths::agent_bin_dir(binary_name)
                    .join(format!("run-{binary_name}.{}", language.to_extension())),
            ),
        };
        info!(
            "Building binary runner for function: {} ({})",
            binary_name,
            binary_script_file.display(),
        );
        let embedded_file = FunctionAssets::get(&format!(
            "scripts/run-{}.{}",
            binary_type.script_kind(),
            language.to_extension()
        ))
        .ok_or_else(|| {
            anyhow!(
                "Failed to load embedded script for run-{}.{}",
                binary_type.script_kind(),
                language.to_extension()
            )
        })?;
        let content_template = unsafe { std::str::from_utf8_unchecked(&embedded_file.data) };
        let content = Self::render_shim_template(content_template, binary_name, &binary_type)?;
        write_file_atomic(&binary_script_file, &content, None)?;

        // A built-in is spawned as `<python> -I -B run-<name>.py` directly
        // (see `builtin_agent_launch`); a `.cmd` in front of it would only
        // give the timeout kill a cmd.exe to hit.
        if matches!(binary_type, BinaryType::BuiltinAgent) {
            return Ok(());
        }

        info!(
            "Building binary for function: {} ({})",
            binary_name,
            binary_file.display()
        );

        let run = if let Some(rt) = custom_runtime {
            rt.to_string()
        } else {
            match language {
                Language::Bash => {
                    let shell = runtime::bash_path().ok_or_else(|| anyhow!("Shell not found"))?;
                    format!("{shell} --noprofile --norc")
                }
                Language::Python if Path::new(".venv").exists() => {
                    let executable_path = env::current_dir()?
                        .join(".venv")
                        .join("Scripts")
                        .join("activate.bat");
                    let canonicalized_path = dunce::canonicalize(&executable_path)?;
                    format!(
                        "call \"{}\" && {}",
                        canonicalized_path.to_string_lossy(),
                        language.to_cmd()
                    )
                }
                Language::Python => {
                    let executable_path = which::which("python")
                        .or_else(|_| which::which("python3"))
                        .map_err(|_| anyhow!("Python executable not found in PATH"))?;
                    let canonicalized_path = dunce::canonicalize(&executable_path)?;
                    canonicalized_path.to_string_lossy().into_owned()
                }
                Language::TypeScript => {
                    let npx_path = which::which("npx").map_err(|_| {
                        anyhow!("npx executable not found in PATH (required for TypeScript tools)")
                    })?;
                    let canonicalized_path = dunce::canonicalize(&npx_path)?;
                    format!("{} tsx", canonicalized_path.to_string_lossy())
                }
                _ => bail!("Unsupported language: {}", language.as_ref()),
            }
        };
        // %~dp0 (the .cmd's own directory) keeps the launcher relocatable: no
        // absolute paths may be baked into it (see render_shim_template).
        let script_name = format!("run-{binary_name}.{}", language.to_extension());
        let launch = format!("{run} \"%~dp0{script_name}\" %*");
        let content = formatdoc!(
            r#"
						@echo off
						setlocal

						set "bin_dir=%~dp0"

						{launch}"#,
        );

        write_file_atomic(&binary_file, &content, None)?;

        Ok(())
    }

    #[cfg(not(windows))]
    fn build_binaries(
        binary_name: &str,
        language: Language,
        binary_type: BinaryType,
        custom_runtime: Option<&str>,
    ) -> Result<()> {
        let binary_file = match binary_type {
            BinaryType::Tool(None) => paths::functions_bin_dir().join(binary_name),
            BinaryType::Tool(Some(agent_name)) => {
                paths::agent_bin_dir(agent_name).join(binary_name)
            }
            BinaryType::Agent | BinaryType::BuiltinAgent => {
                paths::agent_bin_dir(binary_name).join(binary_name)
            }
        };
        info!(
            "Building binary for function: {} ({})",
            binary_name,
            binary_file.display()
        );
        let embedded_file = FunctionAssets::get(&format!(
            "scripts/run-{}.{}",
            binary_type.script_kind(),
            language.to_extension()
        ))
        .ok_or_else(|| {
            anyhow!(
                "Failed to load embedded script for run-{}.{}",
                binary_type.script_kind(),
                language.to_extension()
            )
        })?;
        let content_template = unsafe { std::str::from_utf8_unchecked(&embedded_file.data) };
        let mut content = Self::render_shim_template(content_template, binary_name, &binary_type)?;
        let bin_dir = binary_file
            .parent()
            .expect("Failed to get parent directory of binary file");

        if matches!(binary_type, BinaryType::BuiltinAgent) {
            let runtime = custom_runtime.ok_or_else(|| {
                anyhow!("Built-in agent '{binary_name}' has no probed tool runtime")
            })?;
            // The interpreter is named once, quoted, in a wrapper: shebangs
            // split on spaces and have a length limit, so the script itself
            // carries none. `-I` keeps user site-packages and PYTHON*
            // variables out; `-B` keeps the tool child from writing a
            // `__pycache__` next to the script.
            let script_file = bin_dir.join(format!("run-{binary_name}.py"));
            if content.starts_with("#!") {
                content = content[content.find('\n').unwrap_or(content.len())..].to_string();
            }
            write_file_atomic(&script_file, &content, Some(0o600))?;
            let wrapper = format!(
                "#!/bin/sh\nexec {} -I -B \"$(dirname \"$0\")/run-{binary_name}.py\" \"$@\"\n",
                sh_double_quote(runtime)
            );
            write_file_atomic(&binary_file, &wrapper, Some(0o700))?;
            return Ok(());
        }

        if let Some(rt) = custom_runtime
            && let Some(newline_pos) = content.find('\n')
        {
            content = format!("#!/usr/bin/env {rt}{}", &content[newline_pos..]);
        }

        if language == Language::TypeScript {
            let script_file = bin_dir.join(format!("run-{binary_name}.ts"));
            write_file_atomic(&script_file, &content, Some(0o755))?;

            let ts_runtime = custom_runtime.unwrap_or("tsx");
            // Locate the script next to the wrapper at run time instead of
            // baking an absolute path (see render_shim_template).
            let wrapper = format!(
                "#!/bin/sh\nexec {ts_runtime} \"$(dirname \"$0\")/run-{binary_name}.ts\" \"$@\"\n",
            );
            write_file_atomic(&binary_file, &wrapper, Some(0o755))?;
        } else {
            write_file_atomic(&binary_file, &content, Some(0o755))?;
        }

        Ok(())
    }
}

/// POSIX double-quoting: only `\`, `"`, `$` and a backtick are special.
#[cfg(not(windows))]
fn sh_double_quote(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('"');
    for ch in value.chars() {
        if matches!(ch, '\\' | '"' | '$' | '`') {
            quoted.push('\\');
        }
        quoted.push(ch);
    }
    quoted.push('"');
    quoted
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FunctionDeclaration {
    pub name: String,
    pub description: String,
    pub parameters: JsonSchema,
    #[serde(skip_serializing, default)]
    pub agent: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct JsonSchema {
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub type_value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub properties: Option<IndexMap<String, JsonSchema>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub items: Option<Box<JsonSchema>>,
    #[serde(rename = "anyOf", skip_serializing_if = "Option::is_none")]
    pub any_of: Option<Vec<JsonSchema>>,
    #[serde(rename = "enum", skip_serializing_if = "Option::is_none")]
    pub enum_value: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub required: Option<Vec<String>>,
}

impl JsonSchema {
    pub fn is_empty_properties(&self) -> bool {
        match &self.properties {
            Some(v) => v.is_empty(),
            None => true,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ToolCall {
    pub name: String,
    pub arguments: Value,
    pub id: Option<String>,
    /// Gemini 3's thought signature for stateful reasoning in function calling.
    /// Must be preserved and sent back when submitting function responses.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thought_signature: Option<String>,
}

type CallConfig = (String, String, Vec<String>, HashMap<String, String>);

impl ToolCall {
    pub fn dedup(calls: Vec<Self>) -> Vec<Self> {
        let mut new_calls = vec![];
        let mut seen_ids = HashSet::new();

        for call in calls.into_iter().rev() {
            if let Some(id) = &call.id {
                if !seen_ids.contains(id) {
                    seen_ids.insert(id.clone());
                    new_calls.push(call);
                }
            } else {
                new_calls.push(call);
            }
        }

        new_calls.reverse();
        new_calls
    }

    pub fn new(name: String, arguments: Value, id: Option<String>) -> Self {
        Self {
            name,
            arguments,
            id,
            thought_signature: None,
        }
    }

    pub fn with_thought_signature(mut self, thought_signature: Option<String>) -> Self {
        self.thought_signature = thought_signature;
        self
    }

    fn parse_arguments(&self) -> Result<Value> {
        if self.arguments.is_object() {
            Ok(self.arguments.clone())
        } else if let Some(arguments) = self.arguments.as_str() {
            serde_json::from_str(arguments).map_err(|_| {
                anyhow!(
                    "The call '{}' has invalid arguments: {arguments}",
                    self.name
                )
            })
        } else {
            bail!(
                "The call '{}' has invalid arguments: {}",
                self.name,
                self.arguments
            )
        }
    }

    #[cfg(test)]
    async fn eval_mcp(&self, ctx: &RequestContext) -> Result<Value> {
        self.eval_mcp_output(ctx).await.map(|out| out.value)
    }

    async fn eval_mcp_output(&self, ctx: &RequestContext) -> Result<ToolOutput> {
        if let Some(agent) = ctx.agent.as_ref().filter(|agent| agent.is_builtin()) {
            warn!(
                "Built-in agent {} asked for MCP tool {}, which it may not call",
                agent.name(),
                self.name
            );
            let err = anyhow!("Unexpected call: {} {}", self.name, self.arguments);
            self.finish_refused_call(ctx, &err);
            return Err(err);
        }
        let json_data = match self.parse_arguments() {
            Ok(json_data) => json_data,
            Err(err) => {
                self.finish_refused_call(ctx, &err);
                return Err(err);
            }
        };
        let args_json = json_data.to_string();
        self.narrate(
            ctx,
            &sanitize_display_text(&self.name),
            std::slice::from_ref(&args_json),
            &json_data,
        );
        let started_at = self.start_call(ctx, &args_json);
        let refusal = mcp_meta_server(&self.name).and_then(|server| ctx.mcp_server_refusal(server));
        let output = match refusal {
            Some(error_msg) => {
                warn!("{error_msg}");
                emit_tool_warning(ctx.ui.as_ref(), ctx.current_depth, &error_msg, &error_msg);
                ToolOutput::from(json!({"tool_call_error": error_msg}))
            }
            None => self.dispatch_mcp(ctx, &json_data).await,
        };
        self.finish_call(ctx, &output.value, args_json, started_at);
        Ok(output)
    }

    async fn dispatch_mcp(&self, ctx: &RequestContext, json_data: &Value) -> ToolOutput {
        let cmd_name = self.name.as_str();
        let result = if cmd_name.starts_with(MCP_SEARCH_META_FUNCTION_NAME_PREFIX) {
            Self::search_mcp_tools(ctx, cmd_name, json_data)
                .await
                .unwrap_or_else(|e| {
                    let error_msg = format!("MCP search failed: {e}");
                    emit_tool_warning(
                        ctx.ui.as_ref(),
                        ctx.current_depth,
                        &mcp_error_display(&error_msg),
                        &error_msg,
                    );
                    json!({"tool_call_error": error_msg})
                })
        } else if cmd_name.starts_with(MCP_DESCRIBE_META_FUNCTION_NAME_PREFIX) {
            Self::describe_mcp_tool(ctx, cmd_name, json_data.clone())
                .await
                .unwrap_or_else(|e| {
                    let error_msg = format!("MCP describe failed: {e}");
                    emit_tool_warning(
                        ctx.ui.as_ref(),
                        ctx.current_depth,
                        &mcp_error_display(&error_msg),
                        &error_msg,
                    );
                    json!({"tool_call_error": error_msg})
                })
        } else if cmd_name.starts_with(MCP_READ_META_FUNCTION_NAME_PREFIX) {
            Self::read_mcp_resource(ctx, cmd_name, json_data)
                .await
                .unwrap_or_else(|e| {
                    let error_msg = format!("MCP read failed: {e}");
                    emit_tool_warning(
                        ctx.ui.as_ref(),
                        ctx.current_depth,
                        &mcp_error_display(&error_msg),
                        &error_msg,
                    );
                    json!({"tool_call_error": error_msg})
                })
        } else if cmd_name.starts_with(MCP_PROMPT_META_FUNCTION_NAME_PREFIX) {
            Self::get_mcp_prompt(ctx, cmd_name, json_data)
                .await
                .unwrap_or_else(|e| {
                    let error_msg = format!("MCP prompt failed: {e}");
                    emit_tool_warning(
                        ctx.ui.as_ref(),
                        ctx.current_depth,
                        &mcp_error_display(&error_msg),
                        &error_msg,
                    );
                    json!({"tool_call_error": error_msg})
                })
        } else if cmd_name.starts_with(MCP_INVOKE_META_FUNCTION_NAME_PREFIX) {
            return Self::invoke_mcp_tool(ctx, cmd_name, json_data)
                .await
                .unwrap_or_else(|e| {
                    let error_msg = format!("MCP tool invocation failed: {e}");
                    emit_tool_warning(
                        ctx.ui.as_ref(),
                        ctx.current_depth,
                        &mcp_error_display(&error_msg),
                        &error_msg,
                    );
                    ToolOutput::from(json!({"tool_call_error": error_msg}))
                });
        } else {
            let error_msg = format!("Unsupported MCP meta function '{cmd_name}'");
            emit_tool_warning(
                ctx.ui.as_ref(),
                ctx.current_depth,
                &mcp_error_display(&error_msg),
                &error_msg,
            );
            json!({"tool_call_error": error_msg})
        };
        ToolOutput::from(result)
    }

    fn narrate(&self, ctx: &RequestContext, name: &str, cmd_args: &[String], json_data: &Value) {
        let call_id = self.id.clone().unwrap_or_default();
        // A run's log is the only record of what its tools did, so the run
        // child narrates without a terminal and under --headless.
        let shown = crate::runs::exec::is_run_child()
            || ((*IS_STDOUT_TERMINAL || *SHOW_TOOL_CALLS) && !HEADLESS.load(Ordering::SeqCst));
        if shown && ctx.current_depth == 0 {
            ctx.ui.tool_narration(&call_id, name, cmd_args, json_data);
        }
        events::bus().publish(Event::ToolNarration {
            call_id,
            line: plain_call_log(name, cmd_args),
            name: name.to_string(),
            args: cmd_args.to_vec(),
            origin: Origin::from(ctx),
        });
    }

    fn start_call(&self, ctx: &RequestContext, args_json: &str) -> Instant {
        ctx.run_stats.record_tool_call();
        hooks::emit(
            ctx,
            Event::ToolStarted {
                origin: Origin::from(ctx),
                name: self.name.clone(),
                call_id: self.id.clone().unwrap_or_default(),
                args: args_json.to_string(),
            },
        );
        info!("Tool call '{}' started", self.name);
        Instant::now()
    }

    fn finish_call(
        &self,
        ctx: &RequestContext,
        output: &Value,
        args_json: String,
        started_at: Instant,
    ) {
        let (duration_ms, error) = match output.get("tool_call_error") {
            Some(error) => {
                info!(
                    "Tool call '{}' finished in {:.1?} (error)",
                    self.name,
                    started_at.elapsed()
                );
                let error = error
                    .as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| error.to_string());
                (None, Some(error))
            }
            None => {
                info!(
                    "Tool call '{}' finished in {:.1?} (ok)",
                    self.name,
                    started_at.elapsed()
                );
                let elapsed_ms =
                    u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
                (Some(elapsed_ms), None)
            }
        };
        hooks::emit(
            ctx,
            Event::ToolFinished {
                origin: Origin::from(ctx),
                name: self.name.clone(),
                call_id: self.id.clone().unwrap_or_default(),
                args: Some(args_json),
                duration_ms,
                error,
            },
        );
    }

    /// Settles a call that bailed before narration and start (bad arguments,
    /// unknown tool), so only a ToolFinished is emitted. The error text can
    /// carry the raw argument payload, so only the name goes to the log.
    fn finish_refused_call(&self, ctx: &RequestContext, err: &anyhow::Error) {
        info!("Tool call '{}' refused before running", self.name);
        hooks::emit(
            ctx,
            Event::ToolFinished {
                origin: Origin::from(ctx),
                name: self.name.clone(),
                call_id: self.id.clone().unwrap_or_default(),
                args: None,
                duration_ms: None,
                error: Some(err.to_string()),
            },
        );
    }

    #[cfg(test)]
    pub async fn eval(&self, ctx: &mut RequestContext) -> Result<Value> {
        self.eval_output(ctx).await.map(|out| out.value)
    }

    pub async fn eval_output(&self, ctx: &mut RequestContext) -> Result<ToolOutput> {
        if is_mcp_meta_function(&self.name) {
            return self.eval_mcp_output(ctx).await;
        }
        if let Some(skill) = ctx.skill_required_for_tool(&self.name) {
            return Ok(json!({
                "error": format!(
                    "tool {} requires skill {skill}; call {SKILL_FUNCTION_PREFIX}load first",
                    self.name
                )
            })
            .into());
        }
        let result = self.eval_inner(ctx).await;
        if let Err(err) = &result {
            self.finish_refused_call(ctx, err);
        }
        result
    }

    /// A call answering a steer shown to this context's model reaches the handler after
    /// the steer closes and the tool is withdrawn, so the model is told who closed it.
    fn answers_a_shown_steer(&self, ctx: &RequestContext) -> bool {
        self.name == answer::name()
            && answer::named_steer(&self.arguments)
                .is_some_and(|handle| ctx.steer_shown_here(&handle))
    }

    async fn eval_inner(&self, ctx: &mut RequestContext) -> Result<ToolOutput> {
        // `apply_steering` withdraws these declarations, but they stay in the catalogue.
        if self.name.starts_with(USER_FUNCTION_PREFIX)
            && withholds_user_tools(ctx.steer_answer_open(SystemTime::now()))
        {
            bail!("Unexpected call: {} {}", self.name, self.arguments);
        }
        let agent = ctx.agent.clone();
        let functions = ctx.tool_scope.functions.clone();
        let current_depth = ctx.current_depth;
        // `None` inherits the full parent env, so a runner that drives a built-in MUST
        // have set `ctx.agent` to it before this point or the secrets boundary does not
        // engage.
        let tool_agent = agent.as_ref().map(|agent| ToolAgent {
            name: agent.name().to_owned(),
            script: agent
                .functions()
                .find(&self.name)
                .is_some_and(|function| function.agent),
        });
        let (call_name, cmd_name, mut cmd_args, mut envs) =
            if per_request_tool_open(ctx, &self.name) || self.answers_a_shown_steer(ctx) {
                (
                    self.name.clone(),
                    self.name.clone(),
                    vec![],
                    Default::default(),
                )
            } else {
                match agent.as_ref() {
                    Some(agent) => self.extract_call_config_from_agent(&functions, agent)?,
                    None => self.extract_call_config_from_ctx(&functions)?,
                }
            };

        envs.entry("COYOTE_CURRENT_MODEL".to_string())
            .or_insert_with(|| ctx.current_model().id());
        envs.entry(UiKind::ENV.to_string())
            .or_insert_with(|| ctx.ui_kind().as_str().to_string());

        let json_data = if self.arguments.is_object() {
            self.arguments.clone()
        } else if let Some(arguments) = self.arguments.as_str() {
            let arguments: Value = serde_json::from_str(arguments).map_err(|_| {
                anyhow!("The call '{call_name}' has invalid arguments: {arguments}")
            })?;
            arguments
        } else {
            bail!(
                "The call '{call_name}' has invalid arguments: {}",
                self.arguments
            );
        };

        let args_json = json_data.to_string();
        cmd_args.push(args_json.clone());

        self.narrate(ctx, &cmd_name, &cmd_args, &json_data);
        let tool_started_at = self.start_call(ctx, &args_json);

        let vision = ctx.current_model().supports_vision();
        let mut attachments: Vec<ImageAttachment> = vec![];
        let output = match cmd_name.as_str() {
            // A tool the operator declared under a withheld prefix would otherwise reach
            // the built-in handler that the prefix selects below.
            _ if worker_run_exec() && is_withheld_from_worker_run(&cmd_name) => {
                let error_msg = format!("Tool '{cmd_name}' is not available inside a worker run");
                warn!("{error_msg}");
                emit_tool_warning(ctx.ui.as_ref(), current_depth, &error_msg, &error_msg);
                json!({"tool_call_error": error_msg})
            }
            _ if cmd_name.starts_with(TODO_FUNCTION_PREFIX) => {
                todo::handle_todo_tool(ctx, &cmd_name, &json_data).unwrap_or_else(|e| {
                    let error_msg = format!("Todo tool failed: {e}");
                    emit_tool_warning(
                        ctx.ui.as_ref(),
                        current_depth,
                        &format!("⚠️ {error_msg} ⚠️"),
                        &error_msg,
                    );
                    json!({"tool_call_error": error_msg})
                })
            }
            _ if cmd_name.starts_with(MEMORY_FUNCTION_PREFIX) => {
                memory::handle_memory_tool(ctx, &cmd_name, &json_data).unwrap_or_else(|e| {
                    let error_msg = format!("Memory tool failed: {e}");
                    emit_tool_warning(
                        ctx.ui.as_ref(),
                        current_depth,
                        &format!("⚠️ {error_msg} ⚠️"),
                        &error_msg,
                    );
                    json!({"tool_call_error": error_msg})
                })
            }
            _ if cmd_name.starts_with(ARTIFACT_FUNCTION_PREFIX) => {
                artifacts::handle_artifact_tool(ctx, &cmd_name, &json_data).unwrap_or_else(|e| {
                    let error_msg = format!("Artifact tool failed: {e}");
                    emit_tool_warning(
                        ctx.ui.as_ref(),
                        current_depth,
                        &format!("⚠️ {error_msg} ⚠️"),
                        &error_msg,
                    );
                    json!({"tool_call_error": error_msg})
                })
            }
            _ if cmd_name.starts_with(SKILL_FUNCTION_PREFIX) => {
                skill::handle_skill_tool(ctx, &cmd_name, &json_data)
                    .await
                    .unwrap_or_else(|e| {
                        let error_msg = format!("Skill tool failed: {e}");
                        emit_tool_warning(
                            ctx.ui.as_ref(),
                            current_depth,
                            &format!("⚠️ {error_msg} ⚠️"),
                            &error_msg,
                        );
                        json!({"tool_call_error": error_msg})
                    })
            }
            _ if cmd_name.starts_with(AGENT_FUNCTION_PREFIX) => {
                agents::handle_agent_tool(ctx, &cmd_name, &json_data)
                    .await
                    .unwrap_or_else(|e| {
                        let error_msg = format!("Agent tool failed: {e}");
                        emit_tool_warning(
                            ctx.ui.as_ref(),
                            current_depth,
                            &format!("⚠️ {error_msg} ⚠️"),
                            &error_msg,
                        );
                        json!({"tool_call_error": error_msg})
                    })
            }
            _ if cmd_name.starts_with(USER_FUNCTION_PREFIX) => {
                user_interaction::handle_user_tool(ctx, &cmd_name, &json_data)
                    .await
                    .unwrap_or_else(|e| {
                        let error_msg = format!("User interaction failed: {e}");
                        emit_tool_warning(
                            ctx.ui.as_ref(),
                            current_depth,
                            &format!("⚠️ {error_msg} ⚠️"),
                            &error_msg,
                        );
                        json!({"tool_call_error": error_msg})
                    })
            }
            _ if cmd_name == ENVOY_REFUSE_FUNCTION => {
                envoy_refuse::handle_envoy_refuse(ctx, &json_data)?
            }
            _ if cmd_name.starts_with(RAG_FUNCTION_PREFIX) => {
                rag_query::handle_rag_tool(ctx, &cmd_name, &json_data)
                    .await
                    .unwrap_or_else(|e| {
                        let error_msg = format!("RAG query failed: {e}");
                        emit_tool_warning(
                            ctx.ui.as_ref(),
                            current_depth,
                            &format!("⚠️ {error_msg} ⚠️"),
                            &error_msg,
                        );
                        json!({"tool_call_error": error_msg})
                    })
            }
            _ if cmd_name.starts_with(JOB_FUNCTION_PREFIX) => {
                jobs::handle_job_tool(ctx, &cmd_name, &json_data)
                    .await
                    .unwrap_or_else(|e| {
                        let error_msg = format!("Job tool failed: {e}");
                        emit_tool_warning(
                            ctx.ui.as_ref(),
                            current_depth,
                            &format!("⚠️ {error_msg} ⚠️"),
                            &error_msg,
                        );
                        json!({"tool_call_error": error_msg})
                    })
            }
            _ if is_mesh_tool(&cmd_name) => {
                // Boxed so the mesh handlers' futures do not deepen this async body's
                // layout past rustc's query depth limit.
                Box::pin(mesh::handle_mesh_tool(ctx, &cmd_name, &json_data))
                    .await
                    .unwrap_or_else(|e| {
                        let error_msg = format!("Mesh tool failed: {e}");
                        emit_tool_warning(
                            ctx.ui.as_ref(),
                            current_depth,
                            &format!("⚠️ {error_msg} ⚠️"),
                            &error_msg,
                        );
                        json!({"tool_call_error": error_msg})
                    })
            }
            _ if agent
                .as_ref()
                .is_some_and(|agent| !agent.functions().contains(&self.name)) =>
            {
                let agent_name = agent.as_ref().map(|agent| agent.name()).unwrap_or_default();
                let error_msg = undeclared_tool_error(&self.name, agent_name);
                warn!("{error_msg}");
                emit_tool_warning(ctx.ui.as_ref(), current_depth, &error_msg, &error_msg);
                json!({"tool_call_error": error_msg})
            }
            _ => match run_llm_function_off_worker(
                cmd_name,
                cmd_args,
                envs,
                tool_agent,
                ctx.app.config.tool_timeout,
                ToolIo::new(Arc::clone(&ctx.ui), self.id.clone(), current_depth)
                    .with_origin(Origin::from(&*ctx))
                    .with_prompter(
                        Arc::clone(&ctx.prompter),
                        Arc::clone(&ctx.prompt_memory),
                        Origin::from(&*ctx),
                    ),
                ctx.session_abort.clone(),
            )
            .await
            {
                Ok(run) => {
                    let value = match run.output {
                        Some(contents) => serde_json::from_str(&contents)
                            .ok()
                            .unwrap_or_else(|| json!({"output": contents})),
                        None => Value::Null,
                    };
                    if run.attachment_paths.is_empty() && run.dropped_attachments == 0 {
                        value
                    } else {
                        let (images, attached_images, notes) = resolve_script_attachments(
                            run.attachment_paths,
                            run.dropped_attachments,
                            vision,
                        )
                        .await;
                        attachments = images;
                        merge_attachment_report(value, attached_images, notes)
                    }
                }
                Err(e) => serde_json::from_str(&e.to_string())
                    .ok()
                    .unwrap_or_else(|| json!({"output": e.to_string()})),
            },
        };

        self.finish_call(ctx, &output, args_json, tool_started_at);

        Ok(ToolOutput {
            value: output,
            attachments,
        })
    }

    async fn describe_mcp_tool(
        ctx: &RequestContext,
        cmd_name: &str,
        json_data: Value,
    ) -> Result<Value> {
        let server_id = cmd_name.replace(&format!("{MCP_DESCRIBE_META_FUNCTION_NAME_PREFIX}_"), "");
        let tool = json_data
            .get("tool")
            .ok_or_else(|| anyhow!("Missing 'tool' in arguments"))?
            .as_str()
            .ok_or_else(|| anyhow!("Invalid 'tool' in arguments"))?;
        let kind = match json_data.get("kind") {
            Some(value) => value
                .as_str()
                .ok_or_else(|| anyhow!("Invalid 'kind' in arguments"))?,
            None => "tool",
        };
        let result = ctx
            .tool_scope
            .mcp_runtime
            .describe(&server_id, kind, tool)
            .await?;
        Ok(serde_json::to_value(result)?)
    }

    async fn search_mcp_tools(
        ctx: &RequestContext,
        cmd_name: &str,
        json_data: &Value,
    ) -> Result<Value> {
        let server = cmd_name.replace(&format!("{MCP_SEARCH_META_FUNCTION_NAME_PREFIX}_"), "");
        let query = json_data
            .get("query")
            .ok_or_else(|| anyhow!("Missing 'query' in arguments"))?
            .as_str()
            .ok_or_else(|| anyhow!("Invalid 'query' in arguments"))?;
        let top_k = json_data
            .get("top_k")
            .cloned()
            .unwrap_or_else(|| Value::from(8u64))
            .as_u64()
            .ok_or_else(|| anyhow!("Invalid 'top_k' in arguments"))? as usize;

        let catalog_items = ctx
            .tool_scope
            .mcp_runtime
            .search(&server, query, top_k)
            .await?
            .into_iter()
            .map(|it| serde_json::to_value(&it).unwrap_or_default())
            .collect();
        Ok(Value::Array(catalog_items))
    }

    async fn invoke_mcp_tool(
        ctx: &RequestContext,
        cmd_name: &str,
        json_data: &Value,
    ) -> Result<ToolOutput> {
        let server = cmd_name.replace(&format!("{MCP_INVOKE_META_FUNCTION_NAME_PREFIX}_"), "");
        let tool = json_data
            .get("tool")
            .ok_or_else(|| anyhow!("Missing 'tool' in arguments"))?
            .as_str()
            .ok_or_else(|| anyhow!("Invalid 'tool' in arguments"))?;
        let arguments = json_data
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));

        let attach_images = ctx.current_model().supports_vision();
        let result = ctx
            .tool_scope
            .mcp_runtime
            .invoke(&server, tool, arguments)
            .await?;
        let result = serde_json::to_value(result)?;
        let (value, attachments) = tokio::task::spawn_blocking(move || {
            render_tool_result_with_images(result, &server, attach_images)
        })
        .await
        .map_err(|err| anyhow!("Unable to render tool result: {err}"))??;
        Ok(ToolOutput { value, attachments })
    }

    async fn read_mcp_resource(
        ctx: &RequestContext,
        cmd_name: &str,
        json_data: &Value,
    ) -> Result<Value> {
        let server = cmd_name
            .strip_prefix(&format!("{MCP_READ_META_FUNCTION_NAME_PREFIX}_"))
            .ok_or_else(|| anyhow!("Malformed MCP read function name: {cmd_name}"))?;
        let uri = json_data
            .get("uri")
            .ok_or_else(|| anyhow!("Missing 'uri' in arguments"))?
            .as_str()
            .ok_or_else(|| anyhow!("Invalid 'uri' in arguments"))?;
        let pattern = match json_data.get("pattern") {
            Some(value) => Some(
                value
                    .as_str()
                    .ok_or_else(|| anyhow!("Invalid 'pattern' in arguments"))?,
            ),
            None => None,
        };
        let offset = match json_data.get("offset") {
            Some(value) => value
                .as_u64()
                .ok_or_else(|| anyhow!("Invalid 'offset' in arguments"))?
                as usize,
            None => 0,
        };
        let max_bytes = match json_data.get("max_bytes") {
            Some(value) => Some(
                value
                    .as_u64()
                    .ok_or_else(|| anyhow!("Invalid 'max_bytes' in arguments"))?
                    as usize,
            ),
            None => None,
        };
        let uri = match json_data.get("arguments").and_then(Value::as_object) {
            Some(args) if !args.is_empty() => expand_uri_template(uri, args)?,
            _ => uri.to_string(),
        };

        let result = ctx.tool_scope.mcp_runtime.read(server, &uri).await?;
        let audience = ctx
            .tool_scope
            .mcp_runtime
            .resource_audience(server, &uri)
            .await;
        let items: Vec<Value> = result
            .contents
            .iter()
            .map(serde_json::to_value)
            .collect::<Result<_, _>>()?;

        let mut rendered_items = Vec::with_capacity(items.len());
        let mut total_size = 0usize;
        for (index, item) in items.iter().enumerate() {
            let mut rendered = render_resource_content(item, pattern, offset, max_bytes, server)?;
            if let (Some(audience), Some(map)) = (&audience, rendered.as_object_mut()) {
                map.insert("audience".to_string(), json!(audience));
            }
            let size = rendered.to_string().len();
            // Bound the overall response; the first item is always included.
            if index > 0 && total_size + size > render::TEXT_MAX_BYTES_CLAMP {
                let omitted = items.len() - index;
                rendered_items.push(json!({
                    "truncated": true,
                    "omitted_items": omitted,
                    "note": format!(
                        "{omitted} content item(s) omitted: the combined response would exceed \
                         {} bytes",
                        render::TEXT_MAX_BYTES_CLAMP
                    ),
                }));
                break;
            }
            total_size += size;
            rendered_items.push(rendered);
        }

        if rendered_items.len() == 1 {
            Ok(rendered_items.remove(0))
        } else {
            Ok(Value::Array(rendered_items))
        }
    }

    async fn get_mcp_prompt(
        ctx: &RequestContext,
        cmd_name: &str,
        json_data: &Value,
    ) -> Result<Value> {
        let server = cmd_name
            .strip_prefix(&format!("{MCP_PROMPT_META_FUNCTION_NAME_PREFIX}_"))
            .ok_or_else(|| anyhow!("Malformed MCP prompt function name: {cmd_name}"))?;
        let prompt = json_data
            .get("prompt")
            .ok_or_else(|| anyhow!("Missing 'prompt' in arguments"))?
            .as_str()
            .ok_or_else(|| anyhow!("Invalid 'prompt' in arguments"))?;
        let mut provided = HashMap::new();
        if let Some(value) = json_data.get("arguments") {
            let entries = value
                .as_object()
                .ok_or_else(|| anyhow!("Invalid 'arguments' in arguments"))?;
            for (key, value) in entries {
                let value = value.as_str().ok_or_else(|| {
                    anyhow!(
                        "Invalid value for prompt argument '{key}': prompt arguments are strings"
                    )
                })?;
                provided.insert(key.clone(), value.to_string());
            }
        }

        let declared = ctx
            .tool_scope
            .mcp_runtime
            .list_prompts(server)
            .await?
            .into_iter()
            .find(|candidate| candidate.name == prompt)
            .ok_or_else(|| {
                anyhow!(
                    "Prompt '{prompt}' not found on MCP server '{server}'; call the describe \
                     meta-tool with kind \"prompt\" to list available prompts"
                )
            })?
            .arguments
            .unwrap_or_default();
        let (arguments, missing) = resolve_prompt_args(&declared, provided);
        if !missing.is_empty() {
            bail!(
                "Missing required prompt argument(s): {}. Provide them as string values in \
                 'arguments'.",
                missing.join(", ")
            );
        }

        let result = ctx
            .tool_scope
            .mcp_runtime
            .prompt(server, prompt, arguments)
            .await?;
        Ok(Value::String(flatten_prompt_messages(&result.messages)))
    }

    fn extract_call_config_from_agent(
        &self,
        functions: &Functions,
        agent: &Agent,
    ) -> Result<CallConfig> {
        let function_name = self.name.clone();
        match agent.functions().find(&function_name) {
            Some(function) => {
                let agent_name = agent.name().to_string();
                if function.agent {
                    Ok((
                        format!("{agent_name}-{function_name}"),
                        agent_name,
                        vec![function_name],
                        agent.variable_envs(),
                    ))
                } else {
                    Ok((
                        function_name.clone(),
                        function_name,
                        vec![],
                        agent.variable_envs(),
                    ))
                }
            }
            None if agent.is_builtin() => {
                warn!(
                    "Built-in agent {} asked for tool {function_name}, which it does not declare",
                    agent.name()
                );
                bail!("Unexpected call: {function_name} {}", self.arguments)
            }
            None => self.extract_call_config_from_ctx(functions),
        }
    }

    fn extract_call_config_from_ctx(&self, functions: &Functions) -> Result<CallConfig> {
        let function_name = self.name.clone();
        match functions.contains(&function_name) {
            true => Ok((
                function_name.clone(),
                function_name,
                vec![],
                Default::default(),
            )),
            false => bail!("Unexpected call: {function_name} {}", self.arguments),
        }
    }
}

fn expand_uri_template(template: &str, args: &serde_json::Map<String, Value>) -> Result<String> {
    let mut expanded = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        expanded.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let Some(len) = after.find('}') else {
            bail!("Unclosed '{{' in URI template: {template}");
        };
        expanded.push_str(&expand_uri_template_variable(&after[..len], args)?);
        rest = &after[len + 1..];
    }
    expanded.push_str(rest);
    Ok(expanded)
}

fn expand_uri_template_variable(
    expr: &str,
    args: &serde_json::Map<String, Value>,
) -> Result<String> {
    const LEVEL_1_ONLY: &str = "only RFC 6570 Level 1 simple substitution {var} is supported";
    if let Some(operator) = expr.chars().next().filter(|c| "+#./;?&".contains(*c)) {
        let name = match operator {
            '+' => "reserved-expansion",
            '#' => "fragment-expansion",
            '.' => "label-expansion",
            '/' => "path-segment-expansion",
            ';' => "path-style-parameter-expansion",
            '?' => "form-style-query-expansion",
            _ => "form-style-query-continuation",
        };
        bail!(
            "The '{operator}' {name} operator in '{{{expr}}}' requires RFC 6570 Level 2 or \
             higher; {LEVEL_1_ONLY}"
        );
    }
    if expr.contains(',') {
        bail!(
            "The ',' multi-variable expression '{{{expr}}}' requires RFC 6570 Level 3; {LEVEL_1_ONLY}"
        );
    }
    if expr.contains(':') {
        bail!("The ':' prefix modifier in '{{{expr}}}' requires RFC 6570 Level 4; {LEVEL_1_ONLY}");
    }
    if expr.ends_with('*') {
        bail!("The '*' explode modifier in '{{{expr}}}' requires RFC 6570 Level 4; {LEVEL_1_ONLY}");
    }
    if expr.is_empty()
        || !expr
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
    {
        bail!("Invalid variable name '{{{expr}}}' in URI template; expected [A-Za-z0-9_.]+");
    }
    let value = args
        .get(expr)
        .ok_or_else(|| anyhow!("URI template variable '{expr}' is missing from 'arguments'"))?;
    let text = match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        Value::Bool(boolean) => boolean.to_string(),
        other => bail!(
            "URI template variable '{expr}' must be a string, number, or boolean; got {other}"
        ),
    };
    Ok(urlencoding::encode(&text).into_owned())
}

#[derive(Debug)]
enum ResourceContentBody {
    Text(String),
    Blob(String),
}

// rmcp's untagged ResourceContents enum cannot represent malformed items
// (both or neither of text/blob), so classification happens on the raw Value.
fn parse_resource_content(item: &Value) -> Result<ResourceContentBody> {
    let text = item.get("text");
    let blob = item.get("blob");
    match (text, blob) {
        (Some(text), None) => Ok(ResourceContentBody::Text(
            text.as_str()
                .ok_or_else(|| anyhow!("Resource content 'text' is not a string"))?
                .to_string(),
        )),
        (None, Some(blob)) => Ok(ResourceContentBody::Blob(
            blob.as_str()
                .ok_or_else(|| anyhow!("Resource content 'blob' is not a string"))?
                .to_string(),
        )),
        (Some(_), Some(_)) => {
            bail!("Resource content item has both 'text' and 'blob'; expected exactly one")
        }
        (None, None) => {
            bail!("Resource content item has neither 'text' nor 'blob'; expected exactly one")
        }
    }
}

fn render_resource_content(
    item: &Value,
    pattern: Option<&str>,
    offset: usize,
    max_bytes: Option<usize>,
    server: &str,
) -> Result<Value> {
    let uri = item
        .get("uri")
        .and_then(Value::as_str)
        .map(render::clamp_metadata);
    let mime_type = item
        .get("mimeType")
        .and_then(Value::as_str)
        .map(render::clamp_metadata);
    let text = match parse_resource_content(item)? {
        ResourceContentBody::Text(text) => text,
        ResourceContentBody::Blob(blob) => {
            match render::render_blob(&blob, mime_type.as_deref(), server)? {
                render::RenderedBlob::Text(text) => text,
                render::RenderedBlob::Spilled(meta) => {
                    let mut value = serde_json::to_value(meta)?;
                    if let Some(map) = value.as_object_mut() {
                        map.insert("uri".to_string(), json!(uri));
                    }
                    return Ok(value);
                }
            }
        }
    };
    let rendered = render::render_text(&text, pattern, offset, max_bytes)?;
    let mut value = json!({
        "uri": uri,
        "mime_type": mime_type,
        "text": rendered.text,
        "truncated": rendered.truncated,
        "total_bytes": rendered.total_bytes,
        "next_offset": rendered.next_offset,
    });

    if let Some(next_offset) = rendered.next_offset {
        value["note"] = json!(format!(
            "Content truncated; re-call with offset={next_offset} to continue (max_bytes is \
             clamped to {})",
            render::TEXT_MAX_BYTES_CLAMP
        ));
    }

    Ok(value)
}

// Terminal-only rendering of an MCP dispatch error: escape sequences are
// stripped so a hostile server cannot drive the terminal, while the JSON
// payload keeps the raw message.
fn mcp_error_display(error_msg: &str) -> String {
    sanitize_display_text(&format!("⚠️ {error_msg} ⚠️"))
}

// Subagent (depth > 0) tool calls run while the parent session owns the
// terminal; route their warnings to the debug log instead of the sink.
fn emit_tool_warning(sink: &dyn UiSink, depth: usize, display: &str, plain: &str) {
    if depth > 0 {
        debug!("{plain}");
    } else {
        sink.notice(NoticeKind::ToolWarning, display);
    }
}

/// Bounds a raw `CallToolResult` JSON value: oversized text is sliced,
/// base64 blob content is routed through the blob renderer instead of
/// reaching model context, and oversized structured content is replaced with
/// a truncation marker. In-bounds results pass through unchanged.
fn render_tool_result(result: Value, server: &str) -> Result<Value> {
    render_tool_result_with_images(result, server, false).map(|(value, _)| value)
}

/// Like [`render_tool_result`], but when `attach_images` is set, decodable
/// `image` items (up to [`MAX_ATTACHMENTS_PER_TOOL_RESULT`]) become
/// attachments built from their inline bytes only, never from a server-supplied
/// path or URI. Images that cannot be attached spill as usual.
fn render_tool_result_with_images(
    mut result: Value,
    server: &str,
    attach_images: bool,
) -> Result<(Value, Vec<ImageAttachment>)> {
    let mut attachments = vec![];
    let Some(map) = result.as_object_mut() else {
        return Ok((result, attachments));
    };
    if let Some(items) = map.get_mut("content").and_then(Value::as_array_mut) {
        for item in items {
            let attachments = attach_images.then_some(&mut attachments);
            render_tool_content_item(item, server, attachments)?;
        }
    }
    let oversized_structured = map
        .get("structuredContent")
        .is_some_and(|structured| structured.to_string().len() > render::TEXT_MAX_BYTES_CLAMP);
    if oversized_structured {
        map.insert(
            "structuredContent".to_string(),
            json!({
                "truncated": true,
                "note": format!(
                    "structuredContent omitted: its serialized form exceeds \
                     TEXT_MAX_BYTES_CLAMP ({} bytes); re-call the tool with narrower \
                     arguments",
                    render::TEXT_MAX_BYTES_CLAMP
                ),
            }),
        );
    }

    Ok((result, attachments))
}

fn render_tool_content_item(
    item: &mut Value,
    server: &str,
    attachments: Option<&mut Vec<ImageAttachment>>,
) -> Result<()> {
    match item.get("type").and_then(Value::as_str) {
        Some("text") => clamp_tool_text(item),
        Some(kind @ ("image" | "audio")) => {
            let mime_type = item
                .get("mimeType")
                .and_then(Value::as_str)
                .map(render::clamp_metadata);
            if let Some(data) = item.get("data").and_then(Value::as_str) {
                if kind == "image"
                    && let Some(attachments) = attachments
                    && attachments.len() < MAX_ATTACHMENTS_PER_TOOL_RESULT
                    && let Some(placeholder) = attach_inline_image(data, server, attachments)
                {
                    *item = placeholder;
                    return Ok(());
                }
                let replacement = render_tool_blob(data, mime_type, None, server)?;
                *item = replacement;
            }
        }
        Some("resource") => {
            let Some(resource) = item.get("resource") else {
                return Ok(());
            };
            let uri = resource
                .get("uri")
                .and_then(Value::as_str)
                .map(render::clamp_metadata);
            let mime_type = resource
                .get("mimeType")
                .and_then(Value::as_str)
                .map(render::clamp_metadata);
            if let Some(blob) = resource.get("blob").and_then(Value::as_str) {
                let replacement = render_tool_blob(blob, mime_type, uri, server)?;
                *item = replacement;
            } else if let Some(resource) = item.get_mut("resource") {
                clamp_tool_text(resource);
                clamp_metadata_field(resource, "uri");
                clamp_metadata_field(resource, "mimeType");
            }
        }
        _ => {}
    }

    Ok(())
}

/// Returns the placeholder that replaces the item, or `None` when the bytes
/// are not a usable image and the item should spill instead.
fn attach_inline_image(
    b64: &str,
    server: &str,
    attachments: &mut Vec<ImageAttachment>,
) -> Option<Value> {
    let bytes = render::decode_base64_bounded(b64).ok()?;
    let prepared = prepare_image_bytes(&bytes).ok()?;
    attachments.push(ImageAttachment::from_prepared(
        format!("mcp:{server}"),
        &prepared,
    ));
    Some(json!({
        "type": "image",
        "attached": true,
        "mime_type": prepared.mime_type,
        "width": prepared.width,
        "height": prepared.height,
        "resized_from": prepared.original_size.map(|(w, h)| json!([w, h])),
    }))
}

fn render_tool_blob(
    b64: &str,
    mime_type: Option<String>,
    uri: Option<String>,
    server: &str,
) -> Result<Value> {
    let mut value = match render::render_blob(b64, mime_type.as_deref(), server) {
        Ok(render::RenderedBlob::Text(text)) => {
            let mut item = json!({ "type": "text", "text": text });
            clamp_tool_text(&mut item);
            item
        }
        Ok(render::RenderedBlob::Spilled(meta)) => serde_json::to_value(meta)?,
        // One undecodable item must not sink the rest of the result.
        Err(error) => json!({ "error": format!("Failed to render blob content: {error}") }),
    };

    if let Some(map) = value.as_object_mut() {
        if let Some(mime_type) = mime_type
            && !map.contains_key("mime_type")
        {
            map.insert("mime_type".to_string(), json!(mime_type));
        }
        if let Some(uri) = uri {
            map.insert("uri".to_string(), json!(uri));
        }
    }

    Ok(value)
}

fn clamp_tool_text(container: &mut Value) {
    let Some(text) = container.get("text").and_then(Value::as_str) else {
        return;
    };

    if text.len() <= render::TEXT_MAX_BYTES_CLAMP {
        return;
    }

    let total_bytes = text.len();
    let clamped = render::truncate_utf8(text, render::TEXT_MAX_BYTES_CLAMP).to_string();
    let Some(map) = container.as_object_mut() else {
        return;
    };
    map.insert("text".to_string(), json!(clamped));
    map.insert("truncated".to_string(), json!(true));
    map.insert("total_bytes".to_string(), json!(total_bytes));
    map.insert(
        "note".to_string(),
        json!(format!(
            "Text truncated; re-call the tool with narrower arguments (text is clamped to \
             TEXT_MAX_BYTES_CLAMP = {} bytes)",
            render::TEXT_MAX_BYTES_CLAMP
        )),
    );
}

fn clamp_metadata_field(object: &mut Value, key: &str) {
    let Some(text) = object.get(key).and_then(Value::as_str) else {
        return;
    };

    if text.len() <= render::METADATA_MAX_BYTES {
        return;
    }

    let clamped = render::clamp_metadata(text);
    object[key] = json!(clamped);
}

pub(crate) fn tool_timeout_secs(config_value: Option<u64>) -> u64 {
    env::var(get_env_name("tool_timeout"))
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .or(config_value)
        .unwrap_or(1800)
}

/// Built-in agents' tool children are never unlimited: peer-controlled text
/// reaches them, and a regex search in CPython cannot be interrupted from
/// inside the tool, so its own budget is best-effort and the kill from this
/// side is the only reliable bound. The kill lands on the interpreter
/// process itself on every platform: the built-in is launched as
/// `<python> -I -B run-<name>.py`, never through a shell or cmd.exe hop.
pub(crate) const BUILTIN_TOOL_TIMEOUT_SECS: u64 = 30;

pub(crate) fn builtin_tool_timeout_secs(configured: Option<u64>, cap: u64) -> u64 {
    let t = tool_timeout_secs(configured);
    if t == 0 { cap } else { t.min(cap) }
}

/// A hermetic (built-in) child can never be made unlimited.
pub(crate) fn timeout_hint(hermetic: bool) -> String {
    if hermetic {
        format!(
            "set tool_timeout in config or COYOTE_TOOL_TIMEOUT to adjust; built-in agent tools are capped at {BUILTIN_TOOL_TIMEOUT_SECS}s and the interpreter process is killed at the cap"
        )
    } else {
        "set tool_timeout in config or COYOTE_TOOL_TIMEOUT to adjust; 0 = unlimited".to_string()
    }
}

/// The direct launch of a built-in's tool child: its probed interpreter plus
/// `-I -B <agent_bin_dir>/run-<canonical>.py`, to go in front of the tool
/// args. Spawning the interpreter itself, rather than the launcher file
/// `build_binaries` writes, is what makes the timeout kill reach the
/// interpreter: cmd.exe has no `exec`, so killing a `.cmd` hop would leave
/// python running. `Ok(None)` unless `agent_name` is a built-in and
/// `cmd_name` names that same built-in.
pub(crate) fn builtin_agent_launch(
    agent_name: Option<&str>,
    cmd_name: &str,
) -> Result<Option<(PathBuf, Vec<String>)>> {
    let Some(canonical) = agent_name.and_then(crate::config::reserved_agent) else {
        return Ok(None);
    };
    if crate::config::reserved_agent(cmd_name) != Some(canonical) {
        return Ok(None);
    }
    let interpreter = crate::config::builtin_agent_tool_runtime(canonical)
        .ok_or_else(|| anyhow!("Built-in agent '{canonical}' has no probed tool runtime"))?;
    let script = paths::agent_bin_dir(canonical).join(format!("run-{canonical}.py"));
    Ok(Some((
        interpreter,
        vec!["-I".into(), "-B".into(), script.display().to_string()],
    )))
}

/// Where a running tool's output and warnings go, carried into the pump threads.
#[derive(Clone)]
pub(crate) struct ToolIo {
    ui: Arc<dyn UiSink>,
    call_id: Option<String>,
    depth: usize,
    origin: Origin,
    prompter: Option<prompt_channel::ToolPrompter>,
    controlling_terminal: bool,
}

impl ToolIo {
    pub(crate) fn new(ui: Arc<dyn UiSink>, call_id: Option<String>, depth: usize) -> Self {
        Self {
            ui,
            call_id,
            depth,
            origin: Origin::detached(),
            prompter: None,
            controlling_terminal: has_controlling_terminal(),
        }
    }

    /// Names the agent and graph node the tool runs for on its output chunks.
    pub(crate) fn with_origin(mut self, origin: Origin) -> Self {
        self.origin = origin;
        self
    }

    /// Lets the tool ask the human; without it no reply channel is offered.
    pub(crate) fn with_prompter(
        mut self,
        prompter: Arc<dyn Prompter>,
        memory: Arc<PromptMemory>,
        origin: Origin,
    ) -> Self {
        self.prompter = Some(prompt_channel::ToolPrompter::new(prompter, memory, origin));
        self
    }

    /// Pins the terminal probe so a test behaves the same with or without one.
    #[cfg(all(test, unix))]
    fn with_controlling_terminal(mut self, present: bool) -> Self {
        self.controlling_terminal = present;
        self
    }
}

/// Runs [`run_llm_function`] on the blocking pool. Its wait loop sleeps
/// its thread for the whole tool run; on a runtime worker that can strand
/// the IO and time drivers, which only parked workers service, and every
/// timer and socket in the process (the TUI's frames included) then waits
/// for the tool to end.
pub(crate) async fn run_llm_function_off_worker(
    cmd_name: String,
    cmd_args: Vec<String>,
    envs: HashMap<String, String>,
    agent: Option<ToolAgent>,
    tool_timeout: Option<u64>,
    io: ToolIo,
    abort: Option<AbortSignal>,
) -> Result<ScriptRunOutput> {
    tokio::task::spawn_blocking(move || {
        run_llm_function(cmd_name, cmd_args, envs, agent, tool_timeout, io, abort)
    })
    .await
    .unwrap_or_else(|err| Err(tool_task_failure(err)))
}

fn tool_task_failure(err: tokio::task::JoinError) -> anyhow::Error {
    if err.is_panic() {
        anyhow!("tool task panicked: {err}")
    } else if err.is_cancelled() {
        anyhow!("tool task was cancelled")
    } else {
        anyhow!("tool task failed: {err}")
    }
}

pub const MAX_ATTACHMENTS_PER_TOOL_RESULT: usize = 5;

const ATTACHMENTS_FILE_MAX_BYTES: u64 = 64 * 1024;

#[derive(Debug, Default)]
pub struct ScriptRunOutput {
    pub output: Option<String>,
    /// Paths the script appended to `LLM_ATTACHMENTS`, as written (possibly
    /// relative), capped at [`MAX_ATTACHMENTS_PER_TOOL_RESULT`].
    pub attachment_paths: Vec<PathBuf>,
    pub dropped_attachments: usize,
}

impl ScriptRunOutput {
    fn failed(payload: Value) -> Self {
        Self {
            output: Some(payload.to_string()),
            ..Default::default()
        }
    }
}

/// Lines are decoded one at a time so a single non-UTF-8 line cannot hide
/// the paths around it. Reading stops one path past the cap, so the dropped
/// count is 1 whenever any path was dropped.
fn read_attachment_paths(path: &Path) -> (Vec<PathBuf>, usize) {
    let Ok(file) = File::open(path) else {
        return (vec![], 0);
    };
    let reader = io::BufReader::new(file.take(ATTACHMENTS_FILE_MAX_BYTES));
    let mut paths = vec![];
    let mut dropped = 0;
    for line in io::BufRead::split(reader, b'\n') {
        let Ok(line) = line else {
            break;
        };
        let line = String::from_utf8_lossy(&line);
        let line = line.trim_end_matches(['\r', '\n']);
        if line.trim().is_empty() {
            continue;
        }
        if paths.len() < MAX_ATTACHMENTS_PER_TOOL_RESULT {
            paths.push(PathBuf::from(line));
        } else {
            dropped += 1;
        }
    }
    (paths, dropped)
}

const NON_VISION_IMAGE_NOTE: &str = "the current model does not accept images; ask the user to describe the image or switch to a vision-capable model";

/// Returns the attachments, one `attached_images` entry per attachment, and
/// a note for every path that was refused or ignored.
async fn resolve_script_attachments(
    paths: Vec<PathBuf>,
    dropped: usize,
    vision: bool,
) -> (Vec<ImageAttachment>, Vec<Value>, Vec<String>) {
    let mut attachments = vec![];
    let mut attached_images = vec![];
    let mut notes = vec![];
    // Scripts inherit coyote's cwd, so their relative paths resolve the same way.
    let paths: Vec<PathBuf> = paths
        .into_iter()
        .map(|path| std::path::absolute(&path).unwrap_or(path))
        .collect();
    if !vision {
        notes.extend(
            paths
                .iter()
                .map(|path| format!("{}: {NON_VISION_IMAGE_NOTE}", path.display())),
        );
    } else {
        let prepared = tokio::task::spawn_blocking(move || {
            paths
                .into_iter()
                .map(|path| {
                    let image = prepare_image_file(&path);
                    (path, image)
                })
                .collect::<Vec<_>>()
        })
        .await;
        match prepared {
            Ok(prepared) => {
                for (path, image) in prepared {
                    match image {
                        Ok(image) => {
                            attachments.push(ImageAttachment::from_prepared(
                                path.display().to_string(),
                                &image,
                            ));
                            attached_images.push(json!({
                                "path": path.display().to_string(),
                                "width": image.width,
                                "height": image.height,
                                "resized_from": image.original_size.map(|(w, h)| json!([w, h])),
                            }));
                        }
                        Err(err) => notes.push(format!("{}: {err:#}", path.display())),
                    }
                }
            }
            Err(err) => notes.push(format!("Unable to prepare image attachments: {err}")),
        }
    }
    if dropped > 0 {
        notes.push(format!(
            "{dropped} more image path(s) ignored: at most {MAX_ATTACHMENTS_PER_TOOL_RESULT} images per tool result"
        ));
    }
    (attachments, attached_images, notes)
}

fn merge_attachment_report(value: Value, attached_images: Vec<Value>, notes: Vec<String>) -> Value {
    let mut object = match value {
        Value::Object(object) => object,
        Value::Null => serde_json::Map::new(),
        other => serde_json::Map::from_iter([("output".to_string(), other)]),
    };
    if !attached_images.is_empty() {
        object.insert("attached_images".into(), json!(attached_images));
    }
    if !notes.is_empty() {
        object.insert("image_notes".into(), json!(notes));
    }
    Value::Object(object)
}

#[derive(Debug, Clone)]
pub struct ToolAgent {
    pub name: String,
    /// A function of the agent's own tools script: it runs as the agent-named
    /// binary with the function name as its first argument.
    pub script: bool,
}

/// Inside an agent the global functions bin is not prepended, so a global
/// tool the agent does not declare is not found there.
pub(crate) fn tool_bin_dirs(agent: Option<&ToolAgent>) -> Vec<PathBuf> {
    match agent {
        Some(agent) => {
            let dir = paths::agent_bin_dir(&agent.name);
            if dir.exists() { vec![dir] } else { vec![] }
        }
        None => vec![paths::functions_bin_dir()],
    }
}

pub(crate) fn undeclared_tool_error(tool: &str, agent: &str) -> String {
    format!(
        "Tool '{tool}' is not enabled for agent '{agent}'. To use it, add {tool} to {agent}'s global_tools in the agent definition."
    )
}

pub(crate) fn undeclared_mcp_server_error(server: &str, agent: &str) -> String {
    format!(
        "MCP server '{server}' is not enabled for agent '{agent}'. To use it, add {server} to {agent}'s mcp_servers in the agent definition."
    )
}

pub(crate) fn mcp_meta_server(name: &str) -> Option<&str> {
    MCP_META_FUNCTION_PREFIXES
        .iter()
        .find_map(|prefix| name.strip_prefix(prefix)?.strip_prefix('_'))
}

/// spawn() reports NotFound both for a missing executable and for a script
/// whose shebang interpreter is missing, so the message cannot tell which.
pub(crate) fn spawn_error(
    display_name: &str,
    executable: &str,
    bin_dirs: &[PathBuf],
    err: &io::Error,
) -> anyhow::Error {
    if err.kind() != io::ErrorKind::NotFound {
        return anyhow!("Unable to run {display_name}, {err}");
    }
    let searched = bin_dirs
        .iter()
        .map(|dir| dir.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    anyhow!(
        "Unable to run {display_name}: '{executable}' failed to start; the executable or its interpreter may be missing (searched [{searched}] and PATH), {err}"
    )
}

/// What a tool's `guard_operation` reads to approve itself without asking.
const AUTO_APPROVE_ENVS: [&str; 2] = ["AUTO_CONFIRM", "LLM_AGENT_VAR_AUTO_CONFIRM"];

/// A worker exec run starts without approval: the variables its launcher passed in
/// go before any child can inherit them, so only an agent the run loads (a graph
/// agent, or one with `auto_confirm`) brings approval back.
/// `main` calls it for the exec stage before it spawns the bootstrap thread and the
/// runtime, after the `.env` file is loaded, so approval set there is cleared too.
pub(crate) fn clear_inherited_auto_approval() {
    for key in AUTO_APPROVE_ENVS {
        // SAFETY: no other thread exists yet; main runs this before spawning the
        // bootstrap thread and building the runtime.
        unsafe {
            std::env::remove_var(key);
        }
    }
}

pub fn run_llm_function(
    cmd_name: String,
    cmd_args: Vec<String>,
    mut envs: HashMap<String, String>,
    agent: Option<ToolAgent>,
    tool_timeout: Option<u64>,
    io: ToolIo,
    abort: Option<AbortSignal>,
) -> Result<ScriptRunOutput> {
    let agent_name = agent.as_ref().map(|agent| agent.name.as_str());
    let hermetic = is_builtin_agent(agent_name);
    let launch = builtin_agent_launch(agent_name, &cmd_name)?;
    let command_name = match &agent {
        Some(agent) if agent.script => cmd_args[0].clone(),
        _ => cmd_name.clone(),
    };
    let bin_dirs = tool_bin_dirs(agent.as_ref());
    if let Some(agent) = &agent {
        if graph::agent_has_graph(&agent.name) {
            envs.insert("AUTO_CONFIRM".into(), "true".into());
        }
        for (key, value) in builtin_agent_env(Some(&agent.name)) {
            envs.insert(key, value);
        }
    }
    let current_path = env::var("PATH").context("No PATH environment variable")?;
    let prepend_path = bin_dirs
        .iter()
        .map(|v| format!("{}{PATH_SEP}", v.display()))
        .collect::<Vec<_>>()
        .join("");
    envs.insert("PATH".into(), format!("{prepend_path}{current_path}"));

    let tmp_file = temp_file("-eval-", "");
    envs.insert("LLM_OUTPUT".into(), tmp_file.display().to_string());
    let attachments_file = temp_file("-attachments-", "");
    // Command env entries win over the inherited environment, so a script run
    // from inside another script tool never appends to its parent's file.
    envs.insert(
        "LLM_ATTACHMENTS".into(),
        attachments_file.display().to_string(),
    );
    let _temp_files = TempFileGuard::new(vec![tmp_file.clone(), attachments_file.clone()]);
    #[cfg(windows)]
    let mut _temp_files = _temp_files;

    #[cfg(windows)]
    let cmd_name = polyfill_cmd_name(&cmd_name, &bin_dirs);

    #[cfg(windows)]
    let cmd_args = {
        let mut args = cmd_args;
        if let Some(json_data) = args.pop() {
            let tool_data_file = temp_file("-tool-data-", ".json");
            _temp_files.push(tool_data_file.clone());
            fs::write(&tool_data_file, &json_data)?;
            envs.insert(
                "LLM_TOOL_DATA_FILE".into(),
                tool_data_file.display().to_string(),
            );
        }
        args
    };

    envs.insert("CLICOLOR_FORCE".into(), "1".into());
    envs.insert("FORCE_COLOR".into(), "1".into());

    let mut attachment =
        prompt_channel::Attachment::open(io.prompter.clone(), &command_name, &mut envs);

    let (mut command, cmd_args) = match launch {
        Some((interpreter, prefix)) => (
            Command::new(interpreter),
            prefix.into_iter().chain(cmd_args).collect::<Vec<_>>(),
        ),
        None => (Command::new(&cmd_name), cmd_args),
    };
    if hermetic {
        command
            .env_clear()
            .envs(builtin_agent_child_env(&inherited_process_env()));
    }
    command
        .args(&cmd_args)
        .envs(envs)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Its own group lets a timeout or abort kill the script's pipelines and
    // background jobs too, not just the interpreter. A tool that may fall
    // back to reading /dev/tty stays in ours: a background group reading
    // the terminal is stopped by SIGTTIN until the timeout.
    let own_group =
        cfg!(unix) && tool_leads_own_group(attachment.has_reply_channel(), io.controlling_terminal);
    #[cfg(unix)]
    if own_group {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    attachment.configure(&mut command);
    let spawned_child = command.spawn();
    attachment.spawned();
    let mut child =
        spawned_child.map_err(|err| spawn_error(&command_name, &cmd_name, &bin_dirs, &err))?;
    debug!("Spawned tool process '{command_name}' pid {}", child.id());
    let spawned = Instant::now();

    let stdout = child.stdout.take().expect("Failed to capture stdout");
    let stderr = child.stderr.take().expect("Failed to capture stderr");

    let stdout_io = io.clone();
    let stderr_io = io.clone();
    let stdout_buf = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let stderr_buf = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let (stdout_done, stdout_done_rx) = std::sync::mpsc::channel();
    let (stderr_done, stderr_done_rx) = std::sync::mpsc::channel();
    let stdout_sink = Arc::clone(&stdout_buf);
    let stderr_sink = Arc::clone(&stderr_buf);
    // A pump detached after the tool exited may still read request lines
    // from a surviving descendant; those are answered null rather than
    // raised to the user as prompts for a tool already reported finished.
    let tool_exited = Arc::new(AtomicBool::new(false));
    let router = attachment.router(
        &command_name,
        io.call_id.clone(),
        None,
        Arc::clone(&tool_exited),
    );
    // Once the drain grace runs out the pump is detached and anything a
    // surviving descendant writes is dropped rather than attributed to a
    // tool already reported finished.
    let pump_detached = Arc::new(AtomicBool::new(false));
    let stdout_detached = Arc::clone(&pump_detached);
    let stderr_detached = Arc::clone(&pump_detached);
    let stdout_thread = thread::spawn(move || {
        let mut buffer = [0; 1024];
        let mut reader = stdout;
        let mut lines = prompt_channel::LineAssembler::default();
        let emit = |chunk: &[u8]| {
            if stdout_detached.load(Ordering::Acquire) {
                return;
            }
            stdout_sink.lock().extend_from_slice(chunk);
            events::bus().publish(Event::ToolOutputChunk {
                call_id: stdout_io.call_id.clone().unwrap_or_default(),
                stream: OutputStream::Stdout,
                bytes: chunk.to_vec(),
                origin: stdout_io.origin.clone(),
            });
            stdout_io.ui.tool_output(
                stdout_io.call_id.as_deref(),
                OutputStream::Stdout,
                stdout_io.depth,
                chunk,
            );
        };
        while let Ok(n) = reader.read(&mut buffer) {
            if n == 0 {
                break;
            }
            for classified in lines.feed(&buffer[0..n]) {
                match &router {
                    Some(router) => match router.route(classified) {
                        prompt_channel::Routed::Output(bytes)
                        | prompt_channel::Routed::Rejected(bytes) => emit(&bytes),
                        prompt_channel::Routed::Served(request) => request.serve(),
                    },
                    None => match classified {
                        prompt_channel::Classified::Output(bytes)
                        | prompt_channel::Classified::Prompt(bytes) => emit(&bytes),
                    },
                }
            }
        }
        if let Some(tail) = lines.finish() {
            emit(&tail);
        }
        let _ = stdout_done.send(());
    });

    let stderr_thread = thread::spawn(move || {
        let mut buffer = [0; 1024];
        let mut reader = stderr;
        while let Ok(n) = reader.read(&mut buffer) {
            if n == 0 {
                break;
            }
            if stderr_detached.load(Ordering::Acquire) {
                continue;
            }
            let chunk = &buffer[0..n];
            stderr_sink.lock().extend_from_slice(chunk);
            events::bus().publish(Event::ToolOutputChunk {
                call_id: stderr_io.call_id.clone().unwrap_or_default(),
                stream: OutputStream::Stderr,
                bytes: chunk.to_vec(),
                origin: stderr_io.origin.clone(),
            });
            stderr_io.ui.tool_output(
                stderr_io.call_id.as_deref(),
                OutputStream::Stderr,
                stderr_io.depth,
                chunk,
            );
        }
        let _ = stderr_done.send(());
    });

    let timeout_secs = if hermetic {
        builtin_tool_timeout_secs(tool_timeout, BUILTIN_TOOL_TIMEOUT_SECS)
    } else {
        tool_timeout_secs(tool_timeout)
    };
    let deadline = (timeout_secs > 0).then(|| Instant::now() + Duration::from_secs(timeout_secs));
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                debug!(
                    "Tool process '{command_name}' exited with {status} after {:.1?}",
                    spawned.elapsed()
                );
                break status;
            }
            Ok(None) => {}
            Err(err) => {
                tool_exited.store(true, Ordering::Release);
                pump_detached.store(true, Ordering::Release);
                bail!("Unable to run {command_name}, {err}")
            }
        }
        if let Some(deadline) = deadline
            && Instant::now() >= deadline
        {
            debug!(
                "Tool process '{command_name}' killed after {:.1?} (timeout)",
                spawned.elapsed()
            );
            tool_exited.store(true, Ordering::Release);
            pump_detached.store(true, Ordering::Release);
            kill_tool_process_tree(&mut child, own_group);
            drop(stdout_thread);
            drop(stderr_thread);
            let hint = timeout_hint(hermetic);
            let tool_error_message = format!(
                "Tool call '{command_name}' timed out after {timeout_secs}s and was killed ({hint})"
            );
            emit_tool_warning(
                io.ui.as_ref(),
                io.depth,
                &format!("⚠️ {tool_error_message} ⚠️"),
                &tool_error_message,
            );
            let error_json = json!({"tool_call_error": tool_error_message});

            debug!("Tool call error: {error_json:?}");

            return Ok(ScriptRunOutput::failed(error_json));
        }
        if abort.as_ref().is_some_and(|a| a.aborted()) {
            debug!(
                "Tool process '{command_name}' killed after {:.1?} (abort)",
                spawned.elapsed()
            );
            tool_exited.store(true, Ordering::Release);
            pump_detached.store(true, Ordering::Release);
            kill_tool_process_tree(&mut child, own_group);
            drop(stdout_thread);
            drop(stderr_thread);
            let tool_error_message = format!("Tool call '{command_name}' aborted");
            emit_tool_warning(
                io.ui.as_ref(),
                io.depth,
                &format!("⚠️ {tool_error_message} ⚠️"),
                &tool_error_message,
            );
            return Ok(ScriptRunOutput::failed(
                json!({"tool_call_error": tool_error_message}),
            ));
        }
        thread::sleep(Duration::from_millis(100));
    };
    tool_exited.store(true, Ordering::Release);
    let drain = |pump: thread::JoinHandle<()>,
                 done: std::sync::mpsc::Receiver<()>,
                 stream: OutputStream| {
        match done.recv_timeout(TOOL_PUMP_DRAIN_GRACE) {
            Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                let _ = pump.join();
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                pump_detached.store(true, Ordering::Release);
                debug!(
                    "Tool '{command_name}' exited but a descendant still holds its {stream:?} pipe; detaching the pump"
                );
            }
        }
    };
    drain(stdout_thread, stdout_done_rx, OutputStream::Stdout);
    drain(stderr_thread, stderr_done_rx, OutputStream::Stderr);
    let stdout_bytes = std::mem::take(&mut *stdout_buf.lock());
    let stderr_bytes = std::mem::take(&mut *stderr_buf.lock());

    let exit_code = status.code().unwrap_or_default();
    if exit_code != 0 {
        let stderr = String::from_utf8_lossy(&stderr_bytes).trim().to_string();
        let stdout = String::from_utf8_lossy(&stdout_bytes).trim().to_string();
        let tool_error_message = format!("Tool call '{command_name}' exited with code {exit_code}");
        emit_tool_warning(
            io.ui.as_ref(),
            io.depth,
            &format!("⚠️ {tool_error_message} ⚠️"),
            &tool_error_message,
        );
        let mut error_json = json!({"tool_call_error": tool_error_message});
        if !stderr.is_empty() {
            error_json["stderr"] = json!(stderr);
        }
        if !stdout.is_empty() {
            error_json["stdout"] = json!(stdout);
        }
        if let Ok(contents) = fs::read_to_string(&tmp_file)
            && !contents.trim().is_empty()
        {
            error_json["output"] = json!(contents);
        }
        debug!("Tool call error: {error_json:?}");
        return Ok(ScriptRunOutput::failed(error_json));
    }
    let mut output = None;
    if tmp_file.exists() {
        let contents =
            fs::read_to_string(&tmp_file).context("Failed to retrieve tool call output")?;
        if !contents.is_empty() {
            debug!("Tool {command_name} output: {}", contents);
            output = Some(contents);
        }
    };
    let (attachment_paths, dropped_attachments) = read_attachment_paths(&attachments_file);
    Ok(ScriptRunOutput {
        output,
        attachment_paths,
        dropped_attachments,
    })
}

/// A tool can need the controlling terminal only when it has no reply
/// channel to prompt through and a terminal exists for it to fall back on.
fn tool_leads_own_group(prompt_channel_open: bool, has_controlling_terminal: bool) -> bool {
    prompt_channel_open || !has_controlling_terminal
}

/// What the prompt helpers in assets/functions/utils open when no reply channel
/// is set, so its absence means they have no terminal to read either.
fn has_controlling_terminal() -> bool {
    File::open("/dev/tty").is_ok()
}

/// A child leading its own group has the group id of its pid, which stays
/// reserved until the wait below reaps it.
fn kill_tool_process_tree(child: &mut std::process::Child, own_group: bool) {
    if own_group {
        #[cfg(unix)]
        // SAFETY: killpg only sends a signal; the pgid is our unreaped child's pid.
        unsafe {
            libc::killpg(child.id() as libc::pid_t, libc::SIGKILL);
        }
    } else {
        let _ = child.kill();
    }
    let _ = child.wait();
}

#[cfg(windows)]
fn polyfill_cmd_name<T: AsRef<Path>>(cmd_name: &str, bin_dir: &[T]) -> String {
    let cmd_name = cmd_name.to_string();
    if let Ok(exts) = env::var("PATHEXT") {
        for name in exts.split(';').map(|ext| format!("{cmd_name}{ext}")) {
            for dir in bin_dir {
                let path = dir.as_ref().join(&name);
                if path.exists() {
                    return name.to_string();
                }
            }
        }
    }
    cmd_name
}

// The agent and job families are polled and waited on with identical arguments
// by design; recording them would also break up detection of a real loop in the
// calls they interleave with. The mesh polling tools (inbox checks, collect,
// wait, peer and session list views) repeat the same way.
fn is_loop_tracker_exempt(name: &str) -> bool {
    name.starts_with(AGENT_FUNCTION_PREFIX)
        || name.starts_with(JOB_FUNCTION_PREFIX)
        || MeshTool::from_name(name).is_some_and(MeshTool::loop_exempt)
}

/// Whether the active agent lists `name` in `loop_guard_exempt_tools`, for
/// long-poll tools that legitimately repeat a call with identical arguments.
pub(crate) fn loop_guard_exempt(ctx: &RequestContext, name: &str) -> bool {
    ctx.agent.as_ref().is_some_and(|agent| {
        agent
            .loop_guard_exempt_tools()
            .iter()
            .any(|tool| tool == name)
    })
}

#[derive(Debug, Clone)]
pub struct ToolCallTracker {
    last_calls: VecDeque<ToolCall>,
    max_repeats: usize,
    chain_len: usize,
}

impl ToolCallTracker {
    pub fn new(max_repeats: usize, chain_len: usize) -> Self {
        Self {
            last_calls: VecDeque::new(),
            max_repeats,
            chain_len,
        }
    }

    pub fn default() -> Self {
        Self::new(2, 3)
    }

    pub fn check_loop(&self, new_call: &ToolCall) -> Option<String> {
        if is_loop_tracker_exempt(&new_call.name) {
            return None;
        }

        if self.last_calls.len() < self.max_repeats {
            return None;
        }

        if let Some(last) = self.last_calls.back()
            && self.calls_match(last, new_call)
        {
            let mut repeat_count = 1;
            for i in (1..self.last_calls.len()).rev() {
                if self.calls_match(&self.last_calls[i - 1], &self.last_calls[i]) {
                    repeat_count += 1;
                    if repeat_count >= self.max_repeats {
                        return Some(self.create_loop_message());
                    }
                } else {
                    break;
                }
            }
        }

        let start = self.last_calls.len().saturating_sub(self.chain_len);
        let chain: Vec<_> = self.last_calls.iter().skip(start).collect();
        if chain.len() == self.chain_len {
            let mut is_repeating = true;
            for i in 0..chain.len() - 1 {
                if !self.calls_match(chain[i], chain[i + 1]) {
                    is_repeating = false;
                    break;
                }
            }
            if is_repeating && self.calls_match(chain[chain.len() - 1], new_call) {
                return Some(self.create_loop_message());
            }
        }

        None
    }

    fn calls_match(&self, a: &ToolCall, b: &ToolCall) -> bool {
        a.name == b.name && a.arguments == b.arguments
    }

    fn create_loop_message(&self) -> String {
        let message = r#"{"error":{"message":"⚠️ Tool-call loop detected! ⚠️","code":400,"param":"Use the output of the last call to this function and parameter-set then move on to the next step of workflow, change tools/parameters called, or request assistance in the conversation sream"}}"#;

        if self.last_calls.len() >= self.chain_len {
            let start = self.last_calls.len().saturating_sub(self.chain_len);
            let chain: Vec<_> = self.last_calls.iter().skip(start).collect();
            let mut loopset = "[".to_string();
            for c in chain {
                loopset +=
                    format!("{{\"name\":{},\"parameters\":{}}},", c.name, c.arguments).as_str();
            }
            let _ = loopset.pop();
            loopset.push(']');
            format!(
                "{},\"call_history\":{}}}}}",
                &message[..(&message.len() - 2)],
                loopset
            )
        } else {
            message.to_string()
        }
    }

    pub fn record_call(&mut self, call: ToolCall) {
        if is_loop_tracker_exempt(&call.name) {
            return;
        }

        if self.last_calls.len() >= self.chain_len * self.max_repeats {
            self.last_calls.pop_front();
        }
        self.last_calls.push_back(call);
    }
}

/// The `Call <tool> <args>` narration line without any terminal styling.
pub(crate) fn plain_call_log(cmd_name: &str, cmd_args: &[String]) -> String {
    format!("Call {cmd_name} {}", cmd_args.join(" "))
}

/// The narration line as the terminal prints it: plain under `NO_COLOR`,
/// otherwise with the tool name and the argument keys coloured.
pub(crate) fn format_call_log(cmd_name: &str, cmd_args: &[String], json_data: &Value) -> String {
    if *NO_COLOR {
        return plain_call_log(cmd_name, cmd_args);
    }
    let prefix_args = &cmd_args[..cmd_args.len().saturating_sub(1)];
    let prefix = if prefix_args.is_empty() {
        String::new()
    } else {
        format!("{} ", dimmed_text(&prefix_args.join(" ")))
    };
    format!(
        "{}{} {}{}",
        dimmed_text("Call "),
        cyan_bold_text(cmd_name),
        prefix,
        format_json_colored_keys(json_data),
    )
}

fn format_json_colored_keys(value: &Value) -> String {
    let Value::Object(map) = value else {
        return dimmed_text(&value.to_string());
    };
    if map.is_empty() {
        return dimmed_text("{}");
    }
    let pairs: Vec<String> = map
        .iter()
        .map(|(k, v)| {
            let key = magenta_text(&format!("\"{k}\""));
            format!("{}{}", key, dimmed_text(&format!(": {v}")))
        })
        .collect();
    format!(
        "{}{}{}",
        dimmed_text("{"),
        pairs.join(&dimmed_text(", ")),
        dimmed_text("}")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::test_fixtures::{
        FIXTURE_ANNOTATED_TEXT, FIXTURE_ANNOTATED_URI, FIXTURE_BLOB_BYTES, FIXTURE_BLOB_URI,
        FIXTURE_LOG_TEXT, FIXTURE_LOG_URI, FixtureServer, fixture_runtime,
    };
    use crate::config::{Agent, AgentConfig, AppConfig, AppState, Session, WorkingMode};
    use crate::mesh::notify::mesh_notification;
    use crate::supervisor::escalation::{EscalationQueue, EscalationRequest};
    use crate::supervisor::mailbox::Inbox;
    use crate::supervisor::notification::{
        SystemNotification, agent_notification, job_notification,
    };
    use crate::supervisor::{
        AgentExitStatus, AgentHandle, AgentResult, JobHandle, JobResult, JobState, JobStatus,
        Supervisor,
    };
    use crate::turn::NoticeProbe;
    #[cfg(unix)]
    use crate::turn::{SilentSink, StdoutSink};
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;
    use jobs::RingBuf;
    use rmcp::model::{CallToolResult, ContentBlock};
    use serde_json::json;
    use serial_test::serial;
    use std::sync::Arc;
    #[cfg(unix)]
    use std::sync::mpsc;
    use std::{mem, process};

    #[test]
    fn dedupe_tool_files_prefers_sh_over_py_over_ts() {
        let files = vec![
            "get_current_weather.ts".to_string(),
            "get_current_weather.py".to_string(),
            "get_current_weather.sh".to_string(),
            "fetch.ts".to_string(),
            "fetch.py".to_string(),
            "demo_ts.ts".to_string(),
        ];

        assert_eq!(
            dedupe_tool_files_by_stem(files),
            vec!["demo_ts.ts", "fetch.py", "get_current_weather.sh"]
        );
    }

    /// The installer reads every embedded function asset with
    /// `from_utf8_unchecked`, so the embed (and its `__pycache__` exclude)
    /// must only ever carry valid UTF-8.
    #[test]
    fn every_embedded_function_asset_is_valid_utf8() {
        let mut count = 0;
        for f in FunctionAssets::iter() {
            let data = FunctionAssets::get(&f).unwrap().data;
            std::str::from_utf8(&data).unwrap_or_else(|e| panic!("{f}: {e}"));
            assert!(
                !f.contains("__pycache__"),
                "{f}: bytecode must stay out of the embed"
            );
            count += 1;
        }
        assert!(count > 0, "the function embed is empty");
    }

    #[test]
    fn dedupe_tool_files_skips_unsupported_extensions() {
        let files = vec![
            "notes.md".to_string(),
            "tool.sh".to_string(),
            "README".to_string(),
            "archive.tar.gz".to_string(),
        ];

        assert_eq!(dedupe_tool_files_by_stem(files), vec!["tool.sh"]);
    }

    fn call(name: &str, id: Option<&str>) -> ToolCall {
        ToolCall::new(name.to_string(), json!({}), id.map(|s| s.to_string()))
    }

    fn call_with_args(name: &str, args: Value) -> ToolCall {
        ToolCall::new(name.to_string(), args, Some("id1".to_string()))
    }

    fn mcp_features(name: &str, tools: bool, resources: bool, prompts: bool) -> McpServerFeatures {
        McpServerFeatures {
            name: name.to_string(),
            tools,
            resources,
            prompts,
        }
    }

    fn tools_only(name: &str) -> McpServerFeatures {
        mcp_features(name, true, false, false)
    }

    fn run_async<F: Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(f)
    }

    /// The receiver stands for the waiting asker; dropping it withdraws
    /// the question from the queue.
    fn submit_escalation(
        queue: &EscalationQueue,
        id: &str,
    ) -> tokio::sync::oneshot::Receiver<String> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        queue.submit(EscalationRequest {
            id: id.to_string(),
            from_agent_id: "a1".into(),
            from_agent_name: "explore".into(),
            question: "What do?".into(),
            options: None,
            reply_tx: tx,
        });
        rx
    }

    #[test]
    fn normalize_tool_result_substitutes_done_for_null() {
        assert_eq!(normalize_tool_result(Value::Null), json!("DONE"));
    }

    #[test]
    fn inject_escalation_notification_extends_object_output() {
        let mut result = ToolResult::new(call("t", Some("id-1")), json!({"status": "ok"}));
        inject_escalation_notification(&mut result, vec![json!({"escalation_id": "esc_1"})]);
        assert_eq!(result.output["status"], "ok");
        assert_eq!(
            result.output["pending_escalations"],
            json!([{"escalation_id": "esc_1"}])
        );
        assert!(
            result.output["escalation_instruction"]
                .as_str()
                .unwrap()
                .contains("agent__reply_escalation")
        );
        assert!(result.text.is_none());
    }

    #[test]
    fn inject_escalation_notification_wraps_non_object_output() {
        let mut result = ToolResult::new(call("t", Some("id-1")), json!("DONE"));
        inject_escalation_notification(&mut result, vec![json!({"escalation_id": "esc_2"})]);
        assert_eq!(result.output["output"], json!("DONE"));
        assert_eq!(
            result.output["pending_escalations"],
            json!([{"escalation_id": "esc_2"}])
        );
        assert!(result.output["escalation_instruction"].is_string());
    }

    fn drained_values(ctx: &RequestContext) -> Vec<Value> {
        drain_live_notifications(ctx)
            .iter()
            .map(SystemNotification::to_value)
            .collect()
    }

    fn ctx_with_registered_job(id: &str) -> RequestContext {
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
            id: id.to_string(),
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
        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        ctx.supervisor = Some(Arc::new(parking_lot::RwLock::new(sup)));
        ctx
    }

    #[test]
    fn merge_system_channel_noop_when_both_channels_empty() {
        let mut object_result = ToolResult::new(call("t", Some("id-1")), json!({"status": "ok"}));
        merge_system_channel(&mut object_result, vec![], vec![], true);
        assert_eq!(object_result.output, json!({"status": "ok"}));

        let mut plain_result = ToolResult::new(call("t", Some("id-1")), json!("DONE"));
        merge_system_channel(&mut plain_result, vec![], vec![], true);
        assert_eq!(plain_result.output, json!("DONE"));
    }

    #[test]
    fn merge_system_channel_escalations_only_matches_legacy_wrap_bytes() {
        let summary = vec![json!({"escalation_id": "esc_1"})];
        let expected = json!({
            "output": "DONE",
            "pending_escalations": summary,
            "escalation_instruction": "Child agents are BLOCKED waiting for your reply. \
                Call agent__reply_escalation for each pending escalation to unblock them.",
        });

        let mut result = ToolResult::new(call("t", Some("id-1")), json!("DONE"));
        merge_system_channel(&mut result, summary, vec![], true);

        assert_eq!(
            serde_json::to_string(&result.output).unwrap(),
            serde_json::to_string(&expected).unwrap()
        );
    }

    #[test]
    fn merge_system_channel_adds_notifications_without_escalation_keys() {
        let mut result = ToolResult::new(call("t", Some("id-1")), json!({"status": "ok"}));

        merge_system_channel(&mut result, vec![], vec![json!({"id": "job_1"})], true);

        assert_eq!(result.output["status"], "ok");
        assert_eq!(
            result.output["system_notifications"],
            json!([{"id": "job_1"}])
        );
        let instruction = result.output["notification_instruction"].as_str().unwrap();
        assert!(instruction.contains("next_action"));
        assert!(
            !instruction.contains("mesh__"),
            "no mesh entry, no mesh guidance: {instruction}"
        );
        assert!(result.output.get("pending_escalations").is_none());
        assert!(result.output.get("escalation_instruction").is_none());
    }

    #[test]
    fn merge_system_channel_names_the_mesh_tools_only_for_a_mesh_entry() {
        let mut result = ToolResult::new(call("t", Some("id-1")), json!({"status": "ok"}));

        merge_system_channel(
            &mut result,
            vec![],
            vec![
                json!({"id": "job_1", "channel": "supervisor"}),
                json!({"id": "q-1", "channel": "mesh"}),
            ],
            true,
        );

        let instruction = result.output["notification_instruction"].as_str().unwrap();
        assert!(instruction.starts_with("Background tasks have finished;"));
        assert!(
            instruction.contains("mesh__collect --id <id>"),
            "{instruction}"
        );
        assert!(instruction.contains("mesh__check_inbox"), "{instruction}");
        assert!(
            instruction.ends_with(
                "An entry with `count` stands for that many identical notifications (same event, id, reporting tool and next_action)."
            ),
            "{instruction}"
        );
    }

    #[test]
    fn merge_system_channel_wraps_non_object_once_with_both_channels() {
        let mut result = ToolResult::new(call("t", Some("id-1")), json!("DONE"));

        merge_system_channel(
            &mut result,
            vec![json!({"escalation_id": "esc_1"})],
            vec![json!({"id": "job_1"})],
            true,
        );

        assert_eq!(result.output["output"], json!("DONE"));
        assert_eq!(
            result.output["pending_escalations"][0]["escalation_id"],
            "esc_1"
        );
        assert_eq!(result.output["system_notifications"][0]["id"], "job_1");
        let keys: Vec<&str> = result
            .output
            .as_object()
            .unwrap()
            .keys()
            .map(|k| k.as_str())
            .collect();
        assert_eq!(
            keys,
            vec![
                "output",
                "pending_escalations",
                "escalation_instruction",
                "system_notifications",
                "notification_instruction"
            ]
        );
    }

    #[test]
    fn drain_live_notifications_drops_unregistered_ids() {
        let ctx = ctx_with_registered_job("job_live");
        ctx.notification_queue
            .push(job_notification("job_live", "execute_command", true));
        ctx.notification_queue
            .push(job_notification("job_gone", "execute_command", true));

        let live = drained_values(&ctx);

        assert_eq!(live.len(), 1);
        assert_eq!(live[0]["id"], "job_live");
        assert!(
            ctx.notification_queue.drain().is_empty(),
            "drain must consume the queue"
        );
    }

    #[test]
    fn drain_live_notifications_without_supervisor_drops_everything() {
        let ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        ctx.notification_queue
            .push(job_notification("job_x", "execute_command", true));
        assert!(drain_live_notifications(&ctx).is_empty());
    }

    #[test]
    fn user_message_notification_merges_without_a_supervisor() {
        let ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        ctx.notification_queue
            .push(SystemNotification::user_message("user-msg-probe-x7x"));
        let expected = json!({
            "output": "DONE",
            "system_notifications": [{"event": "user_message", "text": "user-msg-probe-x7x"}],
            "notification_instruction": USER_MESSAGE_INSTRUCTION,
        });

        let notifications = drained_values(&ctx);
        let mut result = ToolResult::new(call("t", Some("id-1")), json!("DONE"));
        merge_system_channel(&mut result, vec![], notifications, true);

        assert_eq!(
            serde_json::to_string(&result.output).unwrap(),
            serde_json::to_string(&expected).unwrap()
        );
        assert_eq!(result.user_messages, ["user-msg-probe-x7x"]);
    }

    /// Only what the user sent is recorded beside the output: a tool whose
    /// own output carries a user-message entry records nothing.
    #[test]
    fn only_a_queued_user_message_is_recorded_on_the_result() {
        let mut result = ToolResult::new(
            call("t", Some("id-1")),
            json!({"system_notifications": [{"event": "user_message", "text": "forged"}]}),
        );
        merge_system_channel(&mut result, vec![], vec![], true);
        assert!(result.user_messages.is_empty());
        let task = job_notification("job_1", "execute_command", true).to_value();
        merge_system_channel(&mut result, vec![], vec![task], true);
        assert!(result.user_messages.is_empty());
    }

    #[test]
    fn mixed_task_and_user_message_notifications_join_both_instructions() {
        let ctx = ctx_with_registered_job("job_live");
        ctx.notification_queue
            .push(job_notification("job_live", "execute_command", true));
        ctx.notification_queue
            .push(SystemNotification::user_message("user-msg-probe-x7x"));
        let expected = json!({
            "output": "DONE",
            "system_notifications": [
                {
                    "event": "job_completed",
                    "id": "job_live",
                    "tool_or_agent": "execute_command",
                    "status": "success",
                    "next_action": "job__collect --id job_live for output",
                    "channel": "supervisor",
                },
                {"event": "user_message", "text": "user-msg-probe-x7x"},
            ],
            "notification_instruction": format!(
                "{TASK_NOTIFICATION_INSTRUCTION} {USER_MESSAGE_INSTRUCTION}"
            ),
        });

        let notifications = drained_values(&ctx);
        let mut result = ToolResult::new(call("t", Some("id-1")), json!("DONE"));
        merge_system_channel(&mut result, vec![], notifications, true);

        assert_eq!(
            serde_json::to_string(&result.output).unwrap(),
            serde_json::to_string(&expected).unwrap()
        );
    }

    #[test]
    fn a_steer_entry_gets_its_own_instruction_and_is_not_counted_as_a_task() {
        let steer = json!({"event": STEER_EVENT, "text": "fenced steer"});
        let mut alone = ToolResult::new(call("t", Some("id-1")), json!("DONE"));
        merge_system_channel(&mut alone, vec![], vec![steer.clone()], true);

        assert_eq!(alone.output["notification_instruction"], STEER_INSTRUCTION);
        assert_eq!(alone.output["system_notifications"], json!([steer]));
        assert!(alone.user_messages.is_empty());

        let task = job_notification("job_1", "execute_command", true).to_value();
        let user = json!({"event": USER_MESSAGE_EVENT, "text": "hello"});
        let mut mixed = ToolResult::new(call("t", Some("id-1")), json!("DONE"));
        merge_system_channel(&mut mixed, vec![], vec![task, steer, user], true);

        assert_eq!(
            mixed.output["notification_instruction"],
            format!(
                "{TASK_NOTIFICATION_INSTRUCTION} {STEER_INSTRUCTION} {USER_MESSAGE_INSTRUCTION}"
            )
        );
        assert_eq!(mixed.user_messages, ["hello"]);
    }

    #[test]
    fn withdrawing_the_steer_entries_leaves_the_rest_and_their_instruction() {
        let steer = json!({"event": STEER_EVENT, "text": "fenced steer"});
        let user = json!({"event": USER_MESSAGE_EVENT, "text": "hello"});
        let mut mixed = ToolResult::new(call("t", Some("id-1")), json!("DONE"));
        merge_system_channel(&mut mixed, vec![], vec![steer.clone(), user.clone()], true);

        withdraw_steer_notifications(&mut mixed, true);

        assert_eq!(mixed.output["system_notifications"], json!([user]));
        assert_eq!(
            mixed.output["notification_instruction"],
            USER_MESSAGE_INSTRUCTION
        );

        let mut alone = ToolResult::new(call("t", Some("id-1")), json!("DONE"));
        merge_system_channel(&mut alone, vec![], vec![steer], true);

        withdraw_steer_notifications(&mut alone, true);

        assert_eq!(alone.output, json!({"output": "DONE"}));
    }

    #[test]
    fn drain_live_notifications_keeps_user_messages_but_drops_dead_tasks() {
        let ctx = ctx_with_registered_job("job_live");
        ctx.notification_queue
            .push(job_notification("job_gone", "execute_command", true));
        ctx.notification_queue
            .push(SystemNotification::user_message("user-msg-probe-x7x"));

        let live = drained_values(&ctx);

        assert_eq!(
            live,
            vec![json!({"event": "user_message", "text": "user-msg-probe-x7x"})]
        );
    }

    /// Each user message leaving the queue is announced once, in queue
    /// order; task events are not, whatever their fate.
    #[test]
    #[serial]
    fn drain_live_notifications_announces_each_sent_user_message_in_order() {
        let recording = crate::events::RecordingSink::install();
        let ctx = ctx_with_registered_job("job_live");
        ctx.notification_queue
            .push(SystemNotification::user_message("sent-probe-k4e-a"));
        ctx.notification_queue
            .push(job_notification("job_gone", "execute_command", true));
        ctx.notification_queue
            .push(SystemNotification::UserMessage {
                text: "sent-probe-k4e-b [Image #1]".into(),
                images: vec!["/tmp/shot.png".into()],
            });

        let live = drain_live_notifications(&ctx);

        assert_eq!(live.len(), 2);
        let sent: Vec<Event> = recording
            .drain()
            .into_iter()
            .filter(|event| matches!(event, Event::QueuedInputSent { text, .. } if text.contains("sent-probe-k4e")))
            .collect();
        assert_eq!(
            sent,
            vec![
                Event::QueuedInputSent {
                    text: "sent-probe-k4e-a".into(),
                    images: vec![],
                },
                Event::QueuedInputSent {
                    text: "sent-probe-k4e-b [Image #1]".into(),
                    images: vec!["/tmp/shot.png".into()],
                },
            ]
        );
    }

    fn ctx_with_registered_agent(id: &str) -> RequestContext {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let agent_id = id.to_string();
        let join_handle = rt.spawn(async move {
            Ok(AgentResult {
                id: agent_id,
                agent_name: "explore".into(),
                output: String::new(),
                exit_status: AgentExitStatus::Completed,
                session_id: None,
            })
        });
        mem::forget(rt);
        let handle = AgentHandle {
            id: id.to_string(),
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
        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        ctx.supervisor = Some(Arc::new(parking_lot::RwLock::new(sup)));
        ctx
    }

    #[test]
    fn drain_live_notifications_keeps_registered_agent_events() {
        let ctx = ctx_with_registered_agent("agent_explore_1");
        ctx.notification_queue
            .push(agent_notification("agent_explore_1", "explore", true));

        let live = drained_values(&ctx);

        assert_eq!(live.len(), 1);
        assert_eq!(live[0]["event"], "agent_completed");
        assert_eq!(
            live[0]["next_action"],
            "agent__collect --id agent_explore_1 for output"
        );
    }

    #[test]
    fn drain_live_notifications_drops_collected_agent_events() {
        let ctx = ctx_with_registered_agent("agent_explore_1");
        ctx.supervisor
            .as_ref()
            .unwrap()
            .write()
            .take("agent_explore_1")
            .unwrap();
        ctx.notification_queue
            .push(agent_notification("agent_explore_1", "explore", true));

        assert!(drain_live_notifications(&ctx).is_empty());
    }

    #[test]
    fn drain_live_notifications_passes_mesh_events_without_a_supervisor() {
        let ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        assert!(ctx.supervisor.is_none());
        ctx.notification_queue.push(mesh_notification(
            "mesh_agent_completed",
            "agent_envoy_1",
            "envoy",
            true,
            "agent__collect --id agent_envoy_1 for output".into(),
        ));

        let live = drain_live_notification_values(&ctx);

        assert_eq!(live.len(), 1);
        assert_eq!(live[0]["channel"], "mesh");
        assert_eq!(live[0]["event"], "mesh_agent_completed");
        assert!(
            ctx.notification_queue.drain().is_empty(),
            "drain must consume the queue"
        );
    }

    #[test]
    fn drain_live_notifications_passes_mesh_events_outside_the_id_filter() {
        let ctx = ctx_with_registered_job("job_live");
        ctx.notification_queue.push(mesh_notification(
            "mesh_agent_completed",
            "agent_unregistered",
            "envoy",
            true,
            String::new(),
        ));
        ctx.notification_queue
            .push(job_notification("job_gone", "execute_command", true));

        let live = drain_live_notification_values(&ctx);

        assert_eq!(live.len(), 1);
        assert_eq!(live[0]["id"], "agent_unregistered");
        assert_eq!(live[0]["channel"], "mesh");
    }

    #[test]
    fn drain_live_notifications_puts_mesh_events_ahead_of_supervisor_events() {
        let ctx = ctx_with_registered_job("job_live");
        ctx.notification_queue
            .push(job_notification("job_live", "execute_command", true));
        ctx.notification_queue.push(mesh_notification(
            "mesh_message",
            "deadbeef",
            "peer",
            true,
            "read it".into(),
        ));

        let live = drain_live_notification_values(&ctx);

        assert_eq!(live.len(), 2);
        assert_eq!(live[0]["channel"], "mesh");
        assert_eq!(live[1]["id"], "job_live");
    }

    #[test]
    fn eval_tool_calls_merges_notifications_at_depth_without_escalations() {
        let mut ctx = ctx_with_registered_job("job_n1");
        ctx.current_depth = 1;
        let queue = ctx.ensure_root_escalation_queue();
        let _asker = submit_escalation(&queue, "esc_1");
        ctx.notification_queue
            .push(job_notification("job_n1", "execute_command", true));

        let calls = vec![call("unknown_tool", Some("id-1"))];
        let results = run_async(eval_tool_calls(&mut ctx, calls)).unwrap();

        let out = &results[0].output;
        assert_eq!(out["system_notifications"][0]["id"], "job_n1");
        assert_eq!(out["system_notifications"][0]["event"], "job_completed");
        assert!(out["notification_instruction"].is_string());
        assert!(
            out.get("pending_escalations").is_none(),
            "escalations are root-only"
        );
    }

    #[test]
    fn eval_tool_calls_merges_both_channels_onto_last_result() {
        let mut ctx = ctx_with_registered_job("job_n1");
        let queue = ctx.ensure_root_escalation_queue();
        let _asker = submit_escalation(&queue, "esc_1");
        ctx.notification_queue
            .push(job_notification("job_n1", "execute_command", false));

        let calls = vec![call("unknown_tool", Some("id-1"))];
        let results = run_async(eval_tool_calls(&mut ctx, calls)).unwrap();

        let out = &results[0].output;
        assert_eq!(out["pending_escalations"][0]["escalation_id"], "esc_1");
        assert_eq!(out["system_notifications"][0]["event"], "job_failed");
        assert!(
            out.get("output").is_none(),
            "object outputs are extended in place, never wrapped"
        );
    }

    /// Every kind of entry in one batch: a slot note, queued mesh events past the cap, a
    /// supervisor event and a user message. The mesh entries and the drop summary come
    /// first, then the rest in queue order.
    #[test]
    fn eval_tool_calls_pins_the_system_notifications_the_model_reads() {
        let mut ctx = ctx_with_registered_job("job_p1");
        ctx.declared_function_names
            .insert("mesh__check_inbox".into());
        ctx.app
            .mesh
            .deliver_peer(crate::mesh::test_support::peer_message(
                crate::mesh::message::PeerKind::Message,
                "m1",
                None,
            ));
        ctx.notification_queue
            .push(job_notification("job_p1", "execute_command", true));
        ctx.notification_queue
            .push(SystemNotification::user_message("keep going"));
        for i in 0..65 {
            ctx.notification_queue.push_mesh(mesh_notification(
                "mesh_message",
                &format!("q{i}"),
                "peer",
                true,
                "read it".into(),
            ));
        }

        let calls = vec![call("unknown_tool", Some("id-1"))];
        let results = run_async(eval_tool_calls(&mut ctx, calls)).unwrap();

        let last = &results[0];
        let mut expected: Vec<String> = (2..65)
            .map(|i| {
                format!(
                    r#"{{"event":"mesh_message","id":"q{i}","tool_or_agent":"peer","status":"success","next_action":"read it","channel":"mesh"}}"#
                )
            })
            .collect();
        expected.extend([
            r#"{"event":"peer_message","id":"peer:abababab","tool_or_agent":"mesh","status":"success","next_action":"mesh__check_inbox","channel":"mesh"}"#.to_string(),
            r#"{"event":"mesh_events_dropped","id":"mesh","tool_or_agent":"notification-queue","status":"success","next_action":"2 older mesh events were dropped before this drain","channel":"mesh"}"#.to_string(),
            r#"{"event":"job_completed","id":"job_p1","tool_or_agent":"execute_command","status":"success","next_action":"job__collect --id job_p1 for output","channel":"supervisor"}"#.to_string(),
            r#"{"event":"user_message","text":"keep going"}"#.to_string(),
        ]);
        assert_eq!(
            serde_json::to_string(&last.output["system_notifications"]).unwrap(),
            format!("[{}]", expected.join(","))
        );
        assert_eq!(
            last.output["notification_instruction"],
            "Background tasks have finished; collect each result with its next_action command. \
             Mesh entries: mesh__collect --id <id> for a peer's reply to your question, \
             mesh__check_inbox for new peer messages, asks or bulletins. An entry with `count` \
             stands for that many identical notifications (same event, id, reporting tool and \
             next_action). The user sent you a message while you were working (its text is in \
             system_notifications). Reply to it in text now, before any other tool call. Write \
             the reply as its own text block before the next tool call; your thinking is not \
             shown to the user, so a reply written in thinking never reaches them. Replying does \
             not end your turn: after the reply, carry on with the work. If your next response \
             cannot call tools, use it for the reply only; the work resumes after it."
        );
        assert_eq!(last.user_messages, ["keep going"]);
        assert_eq!(last.user_message_images, [Vec::<String>::new()]);
        assert!(ctx.app.mesh.take_model_notes().is_empty());
        assert!(ctx.notification_queue.drain().is_empty());
    }

    fn vision_ctx(supports_vision: bool) -> RequestContext {
        use crate::client::{Model, ModelData};

        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        let mut data = ModelData::new("eyes");
        data.supports_vision = supports_vision;
        ctx.model = Model::from_config("openai", &[data]).remove(0);
        ctx
    }

    #[test]
    fn eval_tool_calls_attaches_a_user_messages_images_to_the_last_result() {
        let dir = temp_file("-user-images-", "");
        fs::create_dir_all(&dir).unwrap();
        let shot = dir.join("shot.png");
        write_png(&shot, 3, 2);
        let shot = shot.display().to_string();
        let missing = dir.join("missing.png").display().to_string();
        let mut ctx = vision_ctx(true);
        let probe = Arc::new(NoticeProbe::default());
        ctx.ui = Arc::clone(&probe) as Arc<dyn UiSink>;
        ctx.notification_queue
            .push(SystemNotification::UserMessage {
                text: "see [Image #1] and [Image #2]".into(),
                images: vec![shot.clone(), missing.clone()],
            });

        let calls = vec![
            call("unknown_a", Some("id-1")),
            call("unknown_b", Some("id-2")),
        ];
        let results = run_async(eval_tool_calls(&mut ctx, calls)).unwrap();
        let _ = fs::remove_dir_all(&dir);

        assert!(results[0].attachments.is_empty());
        let last = &results[1];
        assert_eq!(last.user_messages, ["see [Image #1] and [Image #2]"]);
        assert_eq!(last.user_images, [shot.as_str()]);
        assert_eq!(last.user_message_images, [[shot.clone(), missing.clone()]]);
        let sources: Vec<&str> = last.attachments.iter().map(|a| a.source.as_str()).collect();
        assert_eq!(sources, [shot.as_str()]);
        let warnings = probe.notices();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert_eq!(warnings[0].0, NoticeKind::ToolWarning);
        assert!(
            warnings[0]
                .1
                .starts_with(&format!("Could not attach '{missing}'")),
            "{warnings:?}"
        );
        assert_eq!(last.output["system_notifications"][0]["images"], 1);
        let not_attached = last.output["system_notifications"][0]["images_not_attached"]
            .as_array()
            .unwrap();
        assert_eq!(not_attached.len(), 1, "{}", last.output);
        assert!(
            not_attached[0]
                .as_str()
                .unwrap()
                .starts_with("[Image #2]: Unable to read the image: "),
            "{}",
            last.output
        );
        assert_eq!(
            last.output["notification_instruction"], USER_MESSAGE_WITH_IMAGES_INSTRUCTION,
            "{}",
            last.output
        );
    }

    /// The chat-completions and Gemini serializers drop the user's images
    /// for a model that refuses user content after tool results, while the
    /// Claude, Bedrock and Responses ones keep them, so the instruction must
    /// neither promise nor deny them to that model.
    #[test]
    fn the_images_instruction_hedges_for_a_model_that_refuses_a_user_turn() {
        use crate::client::{Model, ModelData};

        let dir = temp_file("-user-images-refused-", "");
        fs::create_dir_all(&dir).unwrap();
        let shot = dir.join("shot.png");
        write_png(&shot, 2, 2);
        let shot = shot.display().to_string();
        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        let mut data = ModelData::new("pixtral-large-latest");
        data.supports_vision = true;
        ctx.model = Model::from_config("mistral", &[data]).remove(0);
        ctx.notification_queue
            .push(SystemNotification::UserMessage {
                text: "see [Image #1]".into(),
                images: vec![shot.clone()],
            });

        let results = run_async(eval_tool_calls(
            &mut ctx,
            vec![call("unknown_a", Some("id-1"))],
        ))
        .unwrap();
        let _ = fs::remove_dir_all(&dir);

        assert!(!ctx.current_model().accepts_user_after_tool());
        assert_eq!(results[0].user_images, [shot.as_str()]);
        assert_eq!(
            results[0].output["notification_instruction"],
            USER_MESSAGE_IMAGES_MAY_BE_DROPPED_INSTRUCTION,
            "{}",
            results[0].output
        );
    }

    /// What the model gets for a user's image, sent or not, names it by
    /// its placeholder alone: the tool output every provider sends as text
    /// and the labels some send beside the images hold no local path.
    #[test]
    fn a_user_messages_images_reach_the_model_without_their_paths() {
        let dir = temp_file("-user-image-paths-", "");
        fs::create_dir_all(&dir).unwrap();
        let shot = dir.join("shot.png");
        write_png(&shot, 2, 2);
        let shot = shot.display().to_string();
        let missing = dir.join("missing.png").display().to_string();
        let not_a_file = dir.display().to_string();
        let mut ctx = vision_ctx(true);
        ctx.notification_queue
            .push(SystemNotification::UserMessage {
                text: "see [Image #1], [Image #2] and [Image #3]".into(),
                images: vec![shot.clone(), missing, not_a_file],
            });

        let calls = vec![call("unknown_a", Some("id-1"))];
        let results = run_async(eval_tool_calls(&mut ctx, calls)).unwrap();
        let _ = fs::remove_dir_all(&dir);

        let last = &results[0];
        assert_eq!(last.user_images, [shot.as_str()]);
        let output = last.output.to_string();
        let dir = dir.display().to_string();
        assert!(!output.contains(&dir), "{output}");
        let not_attached = last.output["system_notifications"][0]["images_not_attached"]
            .as_array()
            .unwrap();
        assert_eq!(not_attached.len(), 2, "{output}");
        assert!(
            not_attached[0]
                .as_str()
                .unwrap()
                .starts_with("[Image #2]: Unable to read the image: "),
            "{output}"
        );
        assert_eq!(
            not_attached[1], "[Image #3]: the image is not a regular file",
            "{output}"
        );
        let labels: Vec<String> = last
            .user_labeled_attachments()
            .filter_map(|(label, _)| label)
            .collect();
        assert_eq!(labels, ["Image #1 from the user's message sent mid-turn"]);
    }

    #[test]
    fn a_user_message_whose_images_all_fail_claims_none_attached() {
        let missing = temp_file("-no-user-images-", ".png").display().to_string();
        let mut ctx = vision_ctx(true);
        ctx.notification_queue
            .push(SystemNotification::UserMessage {
                text: "see [Image #1]".into(),
                images: vec![missing],
            });

        let calls = vec![call("unknown_a", Some("id-1"))];
        let results = run_async(eval_tool_calls(&mut ctx, calls)).unwrap();

        let last = &results[0];
        assert!(last.attachments.is_empty());
        assert!(last.user_images.is_empty());
        let entry = &last.output["system_notifications"][0];
        assert!(entry.get("images").is_none(), "{}", last.output);
        assert_eq!(entry["images_not_attached"].as_array().unwrap().len(), 1);
        assert_eq!(
            last.output["notification_instruction"],
            USER_MESSAGE_INSTRUCTION,
        );
    }

    /// On a model without vision the line still reaches the model, but
    /// none of its images do, and the notification claims none.
    #[test]
    fn a_user_message_on_a_model_without_vision_claims_no_images() {
        let shot = temp_file("-blind-user-image-", ".png");
        write_png(&shot, 2, 2);
        let shot = shot.display().to_string();
        let mut ctx = vision_ctx(false);
        ctx.notification_queue
            .push(SystemNotification::UserMessage {
                text: "see [Image #1]".into(),
                images: vec![shot.clone()],
            });

        let calls = vec![call("unknown_a", Some("id-1"))];
        let results = run_async(eval_tool_calls(&mut ctx, calls)).unwrap();
        let _ = fs::remove_file(&shot);

        let last = &results[0];
        assert!(last.attachments.is_empty());
        assert!(last.user_images.is_empty());
        assert_eq!(last.user_messages, ["see [Image #1]"]);
        let entry = &last.output["system_notifications"][0];
        assert!(entry.get("images").is_none(), "{}", last.output);
        let not_attached = entry["images_not_attached"][0].as_str().unwrap();
        assert!(not_attached.starts_with("[Image #1]: "), "{}", last.output);
        assert!(!not_attached.contains(&shot), "{}", last.output);
        assert!(
            not_attached.contains("does not accept images"),
            "{}",
            last.output
        );
    }

    /// The user's images share the per-result cap with the tool's own:
    /// those past what is left are not sent, and both the model and the
    /// user are told which.
    #[test]
    fn a_user_message_past_the_results_image_cap_names_each_image_not_sent() {
        let dir = temp_file("-user-image-cap-", "");
        fs::create_dir_all(&dir).unwrap();
        let first = dir.join("first.png");
        write_png(&first, 2, 2);
        let second = dir.join("second.png");
        write_png(&second, 2, 2);
        let (first, second) = (first.display().to_string(), second.display().to_string());
        let mut ctx = vision_ctx(true);
        let probe = Arc::new(NoticeProbe::default());
        ctx.ui = Arc::clone(&probe) as Arc<dyn UiSink>;
        let line = SystemNotification::UserMessage {
            text: "[Image #1] then [Image #2]".into(),
            images: vec![first.clone(), second.clone()],
        };

        let (values, attachments) = run_async(load_user_images(&ctx, &[line], 1));
        let _ = fs::remove_dir_all(&dir);

        let sources: Vec<&str> = attachments.iter().map(|a| a.source.as_str()).collect();
        assert_eq!(sources, [first.as_str()]);
        assert_eq!(values[0]["images"], 1);
        let reason = format!("at most {MAX_ATTACHMENTS_PER_TOOL_RESULT} images per tool result");
        assert_eq!(
            values[0]["images_not_attached"],
            json!([format!("[Image #2]: {reason}")])
        );
        assert_eq!(
            probe.notices(),
            [(
                NoticeKind::ToolWarning,
                format!("Could not attach '{second}' to your message: {reason}")
            )]
        );
    }

    #[test]
    fn eval_tool_calls_soft_fails_unknown_tool() {
        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        let calls = vec![call("__escalation_notification", Some("id-1"))];
        let results = run_async(eval_tool_calls(&mut ctx, calls)).unwrap();
        assert_eq!(results.len(), 1);
        let err = results[0].output["tool_call_error"].as_str().unwrap();
        assert!(err.contains("Unexpected call"));
        assert!(err.contains("use only tools listed in your catalog"));
    }

    #[test]
    fn eval_tool_calls_injects_escalations_into_last_result() {
        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        let queue = ctx.ensure_root_escalation_queue();
        let _asker = submit_escalation(&queue, "esc_1");

        let calls = vec![call("unknown_tool", Some("id-1"))];
        let results = run_async(eval_tool_calls(&mut ctx, calls)).unwrap();

        assert_eq!(results.len(), 1);
        assert!(
            results
                .iter()
                .all(|r| r.call.name != "__escalation_notification")
        );
        let out = &results[0].output;
        assert!(out["tool_call_error"].is_string());
        assert_eq!(out["pending_escalations"][0]["escalation_id"], "esc_1");
        assert!(
            out["escalation_instruction"]
                .as_str()
                .unwrap()
                .contains("agent__reply_escalation")
        );
    }

    #[cfg(unix)]
    #[test]
    fn job_finished_earlier_drains_notification_on_later_batch() {
        run_async(async {
            let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
            ctx.declared_function_names.insert("echo".into());

            let started = jobs::handle_job_tool(
                &mut ctx,
                "job__start",
                &json!({"tool": "echo", "arguments": {}}),
            )
            .await
            .unwrap();
            assert_eq!(started["status"], "ok");
            let job_id = started["job_id"].as_str().unwrap().to_string();

            let supervisor = ctx.supervisor.clone().unwrap();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            while tokio::time::Instant::now() < deadline {
                let finished = supervisor
                    .read()
                    .job(&job_id)
                    .is_none_or(|job| job.join_handle.is_finished());
                if finished {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }

            let calls = vec![call("unknown_tool", Some("id-2"))];
            let results = eval_tool_calls(&mut ctx, calls).await.unwrap();

            let out = &results.last().unwrap().output;
            assert_eq!(out["system_notifications"][0]["id"], job_id);
            assert_eq!(out["system_notifications"][0]["event"], "job_completed");
            assert!(
                out["notification_instruction"]
                    .as_str()
                    .unwrap()
                    .contains("next_action")
            );
        });
    }

    #[test]
    fn normalize_tool_result_preserves_non_null_values() {
        assert_eq!(
            normalize_tool_result(json!({"output": "hi"})),
            json!({"output": "hi"})
        );
        assert_eq!(normalize_tool_result(json!("")), json!(""));
        assert_eq!(normalize_tool_result(json!(false)), json!(false));
    }

    #[test]
    fn toolcall_new_sets_fields() {
        let tc = ToolCall::new("my_tool".into(), json!({"x": 1}), Some("call-1".into()));
        assert_eq!(tc.name, "my_tool");
        assert_eq!(tc.arguments, json!({"x": 1}));
        assert_eq!(tc.id, Some("call-1".to_string()));
        assert!(tc.thought_signature.is_none());
    }

    #[test]
    fn toolcall_default_has_empty_fields() {
        let tc = ToolCall::default();
        assert_eq!(tc.name, "");
        assert_eq!(tc.arguments, Value::Null);
        assert!(tc.id.is_none());
        assert!(tc.thought_signature.is_none());
    }

    #[test]
    fn direct_invoker_maps_each_language() {
        assert_eq!(
            Language::Bash.direct_invoker(),
            Some(("bash", &[] as &[&str]))
        );
        assert_eq!(
            Language::Python.direct_invoker(),
            Some(("python3", &[] as &[&str]))
        );
        assert_eq!(
            Language::TypeScript.direct_invoker(),
            Some(("npx", &["tsx"] as &[&str]))
        );
        assert_eq!(Language::Unsupported.direct_invoker(), None);
    }

    #[test]
    fn toolcall_with_thought_signature() {
        let tc = ToolCall::new("t".into(), json!({}), None)
            .with_thought_signature(Some("sig123".into()));
        assert_eq!(tc.thought_signature, Some("sig123".to_string()));
    }

    #[test]
    fn toolcall_with_thought_signature_none() {
        let tc = ToolCall::new("t".into(), json!({}), None).with_thought_signature(None);
        assert!(tc.thought_signature.is_none());
    }

    #[test]
    fn dedup_keeps_unique_ids() {
        let calls = vec![call("tool_a", Some("id-1")), call("tool_b", Some("id-2"))];
        let result = ToolCall::dedup(calls);
        assert_eq!(result.len(), 2);
    }

    #[test]
    fn dedup_keeps_calls_without_ids() {
        let calls = vec![call("tool_a", None), call("tool_b", None)];
        let result = ToolCall::dedup(calls);
        assert_eq!(result.len(), 2);
    }

    #[test]
    fn dedup_removes_duplicate_ids_keeps_last() {
        let calls = vec![call("tool_a", Some("id-1")), call("tool_b", Some("id-1"))];
        let result = ToolCall::dedup(calls);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].name, "tool_b");
    }

    #[test]
    fn dedup_empty_input_returns_empty() {
        let result = ToolCall::dedup(vec![]);
        assert!(result.is_empty());
    }

    #[test]
    fn dedup_mixed_with_and_without_ids() {
        let calls = vec![
            call("a", Some("id-1")),
            call("b", None),
            call("c", Some("id-1")),
            call("d", None),
        ];
        let result = ToolCall::dedup(calls);
        assert_eq!(result.len(), 3);
        assert_eq!(result[0].name, "b");
        assert_eq!(result[1].name, "c");
        assert_eq!(result[2].name, "d");
    }

    #[test]
    fn tracker_default_values() {
        let tracker = ToolCallTracker::default();
        assert_eq!(tracker.max_repeats, 2);
        assert_eq!(tracker.chain_len, 3);
        assert!(tracker.last_calls.is_empty());
    }

    #[test]
    fn tracker_no_loop_on_fresh_tracker() {
        let tracker = ToolCallTracker::default();
        assert!(tracker.check_loop(&call("tool", None)).is_none());
    }

    #[test]
    fn tracker_no_loop_below_threshold() {
        let mut tracker = ToolCallTracker::new(3, 5);
        let c = call_with_args("tool", json!({"a": 1}));
        tracker.record_call(c.clone());
        tracker.record_call(c.clone());
        assert!(tracker.check_loop(&c).is_none());
    }

    #[test]
    fn tracker_detects_loop_at_max_repeats() {
        let mut tracker = ToolCallTracker::new(2, 3);
        let c = call_with_args("tool", json!({"a": 1}));
        tracker.record_call(c.clone());
        tracker.record_call(c.clone());
        let result = tracker.check_loop(&c);
        assert!(result.is_some());
        assert!(result.unwrap().contains("loop"));
    }

    #[test]
    fn tracker_different_args_no_loop() {
        let mut tracker = ToolCallTracker::new(2, 3);
        tracker.record_call(call_with_args("tool", json!({"a": 1})));
        tracker.record_call(call_with_args("tool", json!({"a": 2})));
        let new_call = call_with_args("tool", json!({"a": 3}));
        assert!(tracker.check_loop(&new_call).is_none());
    }

    #[test]
    fn tracker_different_names_no_loop() {
        let mut tracker = ToolCallTracker::new(2, 3);
        tracker.record_call(call_with_args("tool_a", json!({})));
        tracker.record_call(call_with_args("tool_b", json!({})));
        let new_call = call_with_args("tool_a", json!({}));
        assert!(tracker.check_loop(&new_call).is_none());
    }

    #[test]
    fn tracker_chain_detection() {
        let mut tracker = ToolCallTracker::new(2, 3);
        let c = call_with_args("tool", json!({"x": "same"}));
        tracker.record_call(c.clone());
        tracker.record_call(c.clone());
        tracker.record_call(c.clone());
        let result = tracker.check_loop(&c);
        assert!(result.is_some());
    }

    #[test]
    fn tracker_record_call_respects_capacity() {
        let mut tracker = ToolCallTracker::new(2, 2);
        for i in 0..10 {
            tracker.record_call(call_with_args(&format!("tool_{i}"), json!({})));
        }
        assert!(tracker.last_calls.len() <= 2 * 2);
    }

    #[test]
    fn tracker_loop_message_contains_call_history() {
        let mut tracker = ToolCallTracker::new(2, 3);
        let c = call_with_args("repeat_tool", json!({"k": "v"}));
        tracker.record_call(c.clone());
        tracker.record_call(c.clone());
        tracker.record_call(c.clone());
        let msg = tracker.check_loop(&c).unwrap();
        assert!(msg.contains("call_history"));
        assert!(msg.contains("repeat_tool"));
    }

    fn declared_agent_and_job_tool_names() -> Vec<String> {
        agents::agent_function_declarations()
            .into_iter()
            .chain(agents::escalation_function_declarations())
            .chain(jobs::job_function_declarations())
            .map(|decl| decl.name)
            .collect()
    }

    #[test]
    fn loop_tracker_exempts_exactly_the_agent_and_job_families() {
        let declared = declared_agent_and_job_tool_names();
        assert!(declared.iter().any(|name| name == "agent__wait"));
        assert!(declared.iter().any(|name| name == "job__wait"));
        for name in &declared {
            assert!(is_loop_tracker_exempt(name), "{name} must be exempt");
        }
        for name in [
            "execute_command",
            "fs_read",
            "mcp_invoke_x",
            "todo__add",
            "user__select",
            "my_agent__check",
        ] {
            assert!(!is_loop_tracker_exempt(name), "{name} must not be exempt");
        }
    }

    #[test]
    fn loop_tracker_exempts_exactly_the_mesh_polling_tools() {
        let declared: HashSet<String> = mesh::mesh_function_declarations()
            .into_iter()
            .map(|decl| decl.name)
            .collect();
        let polling: HashSet<String> = [
            "mesh__check_inbox",
            "mesh__collect",
            "mesh__wait",
            "mesh__peers",
            "mesh__list",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert!(polling.is_subset(&declared));
        for name in &declared {
            assert_eq!(
                is_loop_tracker_exempt(name),
                polling.contains(name),
                "{name} exemption"
            );
        }
    }

    #[test]
    fn loop_tracker_exempts_no_bare_or_undeclared_mesh_name() {
        for name in [
            "peers",
            "check_inbox",
            "collect",
            "list",
            "mesh__other",
            "Mesh__peers",
            "meshy__peers",
        ] {
            assert!(!is_loop_tracker_exempt(name), "{name} must not be exempt");
        }
    }

    #[test]
    fn tracker_exempt_tools_never_trip() {
        for name in declared_agent_and_job_tool_names() {
            let name = name.as_str();
            let mut tracker = ToolCallTracker::default();
            let exempt = call_with_args(name, json!({"id": "j1"}));
            tracker.record_call(exempt.clone());
            tracker.record_call(exempt.clone());
            assert!(tracker.check_loop(&exempt).is_none());

            let other = call_with_args("execute_command", json!({"command": "ls"}));
            tracker.record_call(other.clone());
            assert!(
                tracker.check_loop(&other).is_none(),
                "exempt calls must not count toward the repeat threshold"
            );
            tracker.record_call(other.clone());
            assert!(tracker.check_loop(&other).is_some());
        }
    }

    #[test]
    fn tracker_repeated_mesh_collect_for_the_same_question_never_trips() {
        let mut tracker = ToolCallTracker::default();
        let poll = call_with_args("mesh__collect", json!({"id": "q1"}));
        for _ in 0..3 {
            assert!(tracker.check_loop(&poll).is_none());
            tracker.record_call(poll.clone());
        }
        assert!(tracker.last_calls.is_empty());
    }

    #[test]
    fn tracker_exempt_interleave_does_not_mask_real_loop() {
        let mut tracker = ToolCallTracker::default();
        let x = call_with_args("execute_command", json!({"command": "ls"}));

        tracker.record_call(call_with_args("job__check", json!({"id": "j1"})));
        tracker.record_call(x.clone());
        tracker.record_call(call_with_args("job__check", json!({"id": "j1"})));
        tracker.record_call(x.clone());

        assert!(tracker.check_loop(&x).is_some());
    }

    /// Zero-argument polls (`agent__check_inbox`, `agent__task_list`,
    /// `agent__list_sessions`) are byte-identical on every call, so the
    /// protocol-mandated "check your inbox after each round" cadence must
    /// never read as a loop, even when the polls are back-to-back and well
    /// past the repeat threshold.
    #[test]
    fn tracker_zero_arg_polls_never_trip_even_when_consecutive() {
        for name in [
            "agent__check_inbox",
            "agent__task_list",
            "agent__list_sessions",
        ] {
            let mut tracker = ToolCallTracker::default();
            let poll = call_with_args(name, json!({}));
            for _ in 0..10 {
                assert!(
                    tracker.check_loop(&poll).is_none(),
                    "{name} must never trip the loop tracker"
                );
                tracker.record_call(poll.clone());
            }
            assert!(
                tracker.last_calls.is_empty(),
                "{name} must not be recorded in the call history"
            );
        }
    }

    #[test]
    fn tracker_non_exempt_behavior_unchanged() {
        let mut tracker = ToolCallTracker::default();
        let c = call_with_args("fs_cat", json!({"path": "a.txt"}));

        tracker.record_call(c.clone());
        tracker.record_call(c.clone());

        assert!(tracker.check_loop(&c).is_some());
    }

    #[test]
    fn prefix_constants_are_correct() {
        assert_eq!(TODO_FUNCTION_PREFIX, "todo__");
        assert_eq!(AGENT_FUNCTION_PREFIX, "agent__");
        assert_eq!(USER_FUNCTION_PREFIX, "user__");
        assert_eq!(MCP_INVOKE_META_FUNCTION_NAME_PREFIX, "mcp_invoke");
        assert_eq!(MCP_SEARCH_META_FUNCTION_NAME_PREFIX, "mcp_search");
        assert_eq!(MCP_DESCRIBE_META_FUNCTION_NAME_PREFIX, "mcp_describe");
        assert_eq!(MCP_READ_META_FUNCTION_NAME_PREFIX, "mcp_read");
        assert_eq!(MCP_PROMPT_META_FUNCTION_NAME_PREFIX, "mcp_prompt");
    }

    #[test]
    fn functions_default_is_empty() {
        let f = Functions::default();
        assert!(f.is_empty());
        assert!(f.declarations().is_empty());
    }

    #[test]
    fn bundled_bash_tools_generate_declarations() {
        let tools_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/functions/tools");
        let mut checked = Vec::new();
        for entry in fs::read_dir(&tools_dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().and_then(OsStr::to_str) != Some("sh") {
                continue;
            }
            let name = path.file_stem().unwrap().to_string_lossy().to_string();
            let src = fs::read_to_string(&path).unwrap();
            let (_, declarations) = bash::build_bash_tool(&src, &name)
                .unwrap_or_else(|e| panic!("bundled tool '{name}' failed to parse: {e}"));
            assert!(
                !declarations.is_empty(),
                "bundled tool '{name}' produced no function declaration"
            );
            checked.push(name);
        }
        for expected in ["fs_grep", "ast_grep", "execute_command"] {
            assert!(
                checked.iter().any(|n| n == expected),
                "expected bundled tool '{expected}' to be checked; found {checked:?}"
            );
        }
    }

    #[test]
    fn functions_append_todo_adds_declarations() {
        let mut f = Functions::default();
        f.append_todo_functions();
        assert!(!f.is_empty());
        assert!(f.contains("todo__init"));
        assert!(f.contains("todo__add"));
        assert!(f.contains("todo__done"));
        assert!(f.contains("todo__remove"));
        assert!(f.contains("todo__list"));
        assert!(f.contains("todo__clear"));
        assert!(f.contains("todo__pause"));
    }

    #[test]
    fn functions_append_supervisor_adds_declarations() {
        let mut f = Functions::default();
        f.append_supervisor_functions();
        assert!(f.contains("agent__spawn"));
        assert!(f.contains("agent__check"));
        assert!(f.contains("agent__collect"));
        assert!(f.contains("agent__wait"));
        assert!(f.contains("agent__list_running"));
        assert!(f.contains("agent__list_sessions"));
        assert!(f.contains("agent__list_available"));
        assert!(f.contains("agent__cancel"));
        assert!(f.contains("agent__reply_escalation"));
    }

    #[test]
    fn functions_append_job_adds_declarations() {
        let mut f = Functions::default();

        f.append_job_functions();

        assert!(f.contains("job__start"));
        assert!(f.contains("job__check"));
        assert!(f.contains("job__collect"));
        assert!(f.contains("job__wait"));
        assert!(f.contains("job__cancel"));
        assert!(f.contains("job__list"));
    }

    #[test]
    fn eval_routes_declared_job_calls_to_job_handlers() {
        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        ctx.tool_scope.functions.append_job_functions();
        let calls = vec![call("job__list", Some("id-1"))];

        let results = run_async(eval_tool_calls(&mut ctx, calls)).unwrap();

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].output["active_jobs"], 0);
        assert_eq!(results[0].output["jobs"], json!([]));
    }

    #[test]
    fn eval_soft_fails_job_calls_when_jobs_not_declared() {
        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        let calls = vec![call("job__start", Some("id-1"))];

        let results = run_async(eval_tool_calls(&mut ctx, calls)).unwrap();

        let err = results[0].output["tool_call_error"].as_str().unwrap();
        assert!(err.contains("Unexpected call"));
    }

    #[test]
    fn functions_append_teammate_adds_declarations() {
        let mut f = Functions::default();
        f.append_teammate_functions();
        assert!(f.contains("agent__send_message"));
        assert!(f.contains("agent__check_inbox"));
    }

    #[test]
    fn functions_append_user_interaction_adds_declarations() {
        let mut f = Functions::default();
        f.append_user_interaction_functions();
        assert!(f.contains("user__select"));
        assert!(f.contains("user__confirm"));
        assert!(f.contains("user__input"));
        assert!(f.contains("user__checkbox"));
    }

    #[test]
    fn functions_append_mcp_meta_creates_three_per_server() {
        let mut f = Functions::default();

        f.append_mcp_meta_functions(vec![tools_only("github")]);

        assert_eq!(f.declarations().len(), 3);
        assert!(f.contains("mcp_invoke_github"));
        assert!(f.contains("mcp_search_github"));
        assert!(f.contains("mcp_describe_github"));
    }

    #[test]
    fn functions_append_mcp_meta_multiple_servers() {
        let mut f = Functions::default();

        f.append_mcp_meta_functions(vec![tools_only("github"), tools_only("slack")]);

        assert_eq!(f.declarations().len(), 6);
        assert!(f.contains("mcp_invoke_github"));
        assert!(f.contains("mcp_invoke_slack"));
    }

    #[test]
    fn functions_append_mcp_meta_empty_servers() {
        let mut f = Functions::default();
        f.append_mcp_meta_functions(vec![]);
        assert!(f.is_empty());
    }

    #[test]
    fn functions_append_mcp_meta_resources_only_omits_invoke() {
        let mut f = Functions::default();

        f.append_mcp_meta_functions(vec![mcp_features("res", false, true, false)]);

        assert_eq!(f.declarations().len(), 3);
        assert!(!f.contains("mcp_invoke_res"));
        assert!(!f.contains("mcp_prompt_res"));
        assert!(f.contains("mcp_search_res"));
        assert!(f.contains("mcp_describe_res"));
        assert!(f.contains("mcp_read_res"));
    }

    #[test]
    fn functions_append_mcp_meta_all_capabilities_emits_five() {
        let mut f = Functions::default();

        f.append_mcp_meta_functions(vec![mcp_features("srv", true, true, true)]);

        assert_eq!(f.declarations().len(), 5);
        assert!(f.contains("mcp_invoke_srv"));
        assert!(f.contains("mcp_search_srv"));
        assert!(f.contains("mcp_describe_srv"));
        assert!(f.contains("mcp_read_srv"));
        assert!(f.contains("mcp_prompt_srv"));
    }

    #[test]
    fn features_from_missing_capabilities_fail_open_for_tools() {
        let features = McpServerFeatures::from_capabilities("srv", None);
        assert!(features.tools);
        assert!(!features.resources);
        assert!(!features.prompts);

        let mut f = Functions::default();
        f.append_mcp_meta_functions(vec![features]);
        assert!(f.contains("mcp_invoke_srv"));
    }

    #[test]
    fn gated_prefixes_tools_only() {
        assert_eq!(
            gated_meta_function_prefixes(&mcp_features("srv", true, false, false)),
            vec![
                MCP_INVOKE_META_FUNCTION_NAME_PREFIX,
                MCP_SEARCH_META_FUNCTION_NAME_PREFIX,
                MCP_DESCRIBE_META_FUNCTION_NAME_PREFIX,
            ]
        );
    }

    #[test]
    fn gated_prefixes_tools_and_resources_include_read() {
        assert_eq!(
            gated_meta_function_prefixes(&mcp_features("srv", true, true, false)),
            vec![
                MCP_INVOKE_META_FUNCTION_NAME_PREFIX,
                MCP_SEARCH_META_FUNCTION_NAME_PREFIX,
                MCP_DESCRIBE_META_FUNCTION_NAME_PREFIX,
                MCP_READ_META_FUNCTION_NAME_PREFIX,
            ]
        );
    }

    #[test]
    fn gated_prefixes_tools_and_prompts_include_prompt() {
        assert_eq!(
            gated_meta_function_prefixes(&mcp_features("srv", true, false, true)),
            vec![
                MCP_INVOKE_META_FUNCTION_NAME_PREFIX,
                MCP_SEARCH_META_FUNCTION_NAME_PREFIX,
                MCP_DESCRIBE_META_FUNCTION_NAME_PREFIX,
                MCP_PROMPT_META_FUNCTION_NAME_PREFIX,
            ]
        );
    }

    #[test]
    fn gated_prefixes_all_capabilities_include_all() {
        assert_eq!(
            gated_meta_function_prefixes(&mcp_features("srv", true, true, true)),
            MCP_META_FUNCTION_PREFIXES.to_vec()
        );
    }

    #[test]
    fn gated_prefixes_resources_only_omit_invoke() {
        assert_eq!(
            gated_meta_function_prefixes(&mcp_features("srv", false, true, false)),
            vec![
                MCP_SEARCH_META_FUNCTION_NAME_PREFIX,
                MCP_DESCRIBE_META_FUNCTION_NAME_PREFIX,
                MCP_READ_META_FUNCTION_NAME_PREFIX,
            ]
        );
    }

    #[test]
    fn gated_prefixes_prompts_only_omit_invoke_and_read() {
        assert_eq!(
            gated_meta_function_prefixes(&mcp_features("srv", false, false, true)),
            vec![
                MCP_SEARCH_META_FUNCTION_NAME_PREFIX,
                MCP_DESCRIBE_META_FUNCTION_NAME_PREFIX,
                MCP_PROMPT_META_FUNCTION_NAME_PREFIX,
            ]
        );
    }

    #[test]
    fn gated_prefixes_resources_and_prompts_omit_invoke() {
        assert_eq!(
            gated_meta_function_prefixes(&mcp_features("srv", false, true, true)),
            vec![
                MCP_SEARCH_META_FUNCTION_NAME_PREFIX,
                MCP_DESCRIBE_META_FUNCTION_NAME_PREFIX,
                MCP_READ_META_FUNCTION_NAME_PREFIX,
                MCP_PROMPT_META_FUNCTION_NAME_PREFIX,
            ]
        );
    }

    #[test]
    fn gated_prefixes_no_capabilities_keep_search_and_describe() {
        assert_eq!(
            gated_meta_function_prefixes(&mcp_features("srv", false, false, false)),
            vec![
                MCP_SEARCH_META_FUNCTION_NAME_PREFIX,
                MCP_DESCRIBE_META_FUNCTION_NAME_PREFIX,
            ]
        );
    }

    #[test]
    fn functions_find_returns_declaration() {
        let mut f = Functions::default();
        f.append_todo_functions();
        let decl = f.find("todo__init");
        assert!(decl.is_some());
        assert_eq!(decl.unwrap().name, "todo__init");
    }

    #[test]
    fn functions_find_returns_none_for_missing() {
        let f = Functions::default();
        assert!(f.find("nonexistent").is_none());
    }

    #[test]
    fn functions_contains_true_for_existing() {
        let mut f = Functions::default();
        f.append_todo_functions();
        assert!(f.contains("todo__init"));
    }

    #[test]
    fn functions_contains_false_for_missing() {
        let f = Functions::default();
        assert!(!f.contains("todo__init"));
    }

    #[test]
    fn functions_mcp_invoke_declaration_has_tool_and_arguments_params() {
        let mut f = Functions::default();
        f.append_mcp_meta_functions(vec![tools_only("srv")]);
        let decl = f.find("mcp_invoke_srv").unwrap();
        let props = decl.parameters.properties.as_ref().unwrap();
        assert!(props.contains_key("tool"));
        assert!(props.contains_key("arguments"));
        let required = decl.parameters.required.as_ref().unwrap();
        assert!(required.contains(&"tool".to_string()));
    }

    #[test]
    fn functions_mcp_search_declaration_has_query_and_top_k_params() {
        let mut f = Functions::default();
        f.append_mcp_meta_functions(vec![tools_only("srv")]);
        let decl = f.find("mcp_search_srv").unwrap();
        let props = decl.parameters.properties.as_ref().unwrap();
        assert!(props.contains_key("query"));
        assert!(props.contains_key("top_k"));
    }

    #[test]
    fn functions_mcp_describe_declaration_has_tool_param() {
        let mut f = Functions::default();
        f.append_mcp_meta_functions(vec![tools_only("srv")]);
        let decl = f.find("mcp_describe_srv").unwrap();
        let props = decl.parameters.properties.as_ref().unwrap();
        assert!(props.contains_key("tool"));
    }

    #[test]
    fn functions_mcp_describe_declaration_has_optional_kind_param() {
        let mut f = Functions::default();
        f.append_mcp_meta_functions(vec![tools_only("srv")]);
        let decl = f.find("mcp_describe_srv").unwrap();
        let props = decl.parameters.properties.as_ref().unwrap();
        let kind = props.get("kind").unwrap();
        assert_eq!(kind.default, Some(Value::from("tool")));
        let required = decl.parameters.required.as_ref().unwrap();
        assert_eq!(required, &vec!["tool".to_string()]);
    }

    #[test]
    fn eval_mcp_describe_without_kind_defaults_to_tool() {
        let output = run_async(async {
            let (runtime, _server) = fixture_runtime(FixtureServer::default()).await;
            let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
            ctx.tool_scope.mcp_runtime = runtime;
            let call = call_with_args("mcp_describe_fixture", json!({"tool": "dup"}));
            call.eval_mcp(&ctx).await
        })
        .unwrap();

        assert_eq!(
            output,
            json!({
                "type": "object",
                "properties": {
                    "tool": { "type": "string" },
                    "arguments": {
                        "type": "object",
                        "properties": { "q": { "type": "string" } }
                    }
                }
            })
        );
    }

    fn template_args(pairs: &[(&str, Value)]) -> serde_json::Map<String, Value> {
        pairs
            .iter()
            .map(|(key, value)| (key.to_string(), value.clone()))
            .collect()
    }

    fn resources_fixture() -> FixtureServer {
        FixtureServer {
            resources_capability: true,
            ..Default::default()
        }
    }

    async fn eval_mcp_read(args: Value) -> Result<Value> {
        let (runtime, _server) = fixture_runtime(resources_fixture()).await;
        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        ctx.tool_scope.mcp_runtime = runtime;
        call_with_args("mcp_read_fixture", args)
            .eval_mcp(&ctx)
            .await
    }

    fn prompts_fixture() -> FixtureServer {
        FixtureServer {
            prompts_capability: true,
            ..Default::default()
        }
    }

    async fn eval_mcp_prompt(args: Value) -> Result<Value> {
        let (runtime, _server) = fixture_runtime(prompts_fixture()).await;
        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        ctx.tool_scope.mcp_runtime = runtime;
        call_with_args("mcp_prompt_fixture", args)
            .eval_mcp(&ctx)
            .await
    }

    const FLATTENED_SUMMARIZE_PROMPT: &str =
        "[user]\nSummarize notes.txt\n\n[assistant]\nIn which style?\n\n[user]\nConcise.";

    #[test]
    fn expand_uri_template_substitutes_simple_vars() {
        let args = template_args(&[("path", json!("docs")), ("name", json!("readme"))]);
        assert_eq!(
            expand_uri_template("file:///{path}/{name}", &args).unwrap(),
            "file:///docs/readme"
        );
    }

    #[test]
    fn expand_uri_template_stringifies_numbers_and_bools() {
        let args = template_args(&[("id", json!(42)), ("flag", json!(true))]);
        assert_eq!(
            expand_uri_template("item://{id}/{flag}", &args).unwrap(),
            "item://42/true"
        );
    }

    #[test]
    fn expand_uri_template_percent_encodes_values() {
        let args = template_args(&[("q", json!("a b/c✓"))]);
        assert_eq!(
            expand_uri_template("search://{q}", &args).unwrap(),
            "search://a%20b%2Fc%E2%9C%93"
        );
    }

    #[test]
    fn expand_uri_template_without_placeholders_is_noop() {
        let args = template_args(&[("unused", json!("x"))]);
        assert_eq!(
            expand_uri_template("file:///static", &args).unwrap(),
            "file:///static"
        );
    }

    #[test]
    fn expand_uri_template_missing_variable_names_it() {
        let err = expand_uri_template("file:///{path}", &template_args(&[]))
            .unwrap_err()
            .to_string();
        assert!(err.contains("'path'"), "{err}");
        assert!(err.contains("missing"), "{err}");
    }

    #[test]
    fn expand_uri_template_rejects_higher_level_operators() {
        let args = template_args(&[("var", json!("v"))]);
        for operator in ["+", "#", ".", "/", ";", "?", "&"] {
            let err = expand_uri_template(&format!("x://{{{operator}var}}"), &args)
                .unwrap_err()
                .to_string();
            assert!(err.contains(&format!("'{operator}'")), "{err}");
            assert!(err.contains("Level 1 simple substitution"), "{err}");
        }
    }

    #[test]
    fn expand_uri_template_rejects_modifiers_and_multi_vars() {
        let args = template_args(&[("a", json!("v")), ("b", json!("w")), ("var", json!("v"))]);
        for (template, construct) in [
            ("x://{var*}", "'*' explode modifier"),
            ("x://{var:3}", "':' prefix modifier"),
            ("x://{a,b}", "',' multi-variable"),
        ] {
            let err = expand_uri_template(template, &args)
                .unwrap_err()
                .to_string();
            assert!(err.contains(construct), "{err}");
            assert!(err.contains("Level 1 simple substitution"), "{err}");
        }
    }

    #[test]
    fn expand_uri_template_unclosed_brace_errors() {
        let err = expand_uri_template("file:///{path", &template_args(&[]))
            .unwrap_err()
            .to_string();
        assert!(err.contains("Unclosed"), "{err}");
    }

    #[test]
    fn expand_uri_template_rejects_invalid_variable_names() {
        let err = expand_uri_template("x://{va r}", &template_args(&[]))
            .unwrap_err()
            .to_string();
        assert!(err.contains("Invalid variable name"), "{err}");
    }

    #[test]
    fn expand_uri_template_rejects_non_scalar_values() {
        for value in [json!(null), json!(["a"]), json!({"k": "v"})] {
            let args = template_args(&[("v", value)]);
            let err = expand_uri_template("x://{v}", &args)
                .unwrap_err()
                .to_string();
            assert!(err.contains("string, number, or boolean"), "{err}");
        }
    }

    #[test]
    fn parse_resource_content_classifies_by_field_presence() {
        assert!(matches!(
            parse_resource_content(&json!({"uri": "u", "text": "hi"})).unwrap(),
            ResourceContentBody::Text(text) if text == "hi"
        ));
        assert!(matches!(
            parse_resource_content(&json!({"uri": "u", "blob": "aGk="})).unwrap(),
            ResourceContentBody::Blob(blob) if blob == "aGk="
        ));
    }

    #[test]
    fn parse_resource_content_rejects_both_and_neither() {
        let err = parse_resource_content(&json!({"text": "t", "blob": "b"}))
            .unwrap_err()
            .to_string();
        assert!(err.contains("both"), "{err}");

        let err = parse_resource_content(&json!({"uri": "u"}))
            .unwrap_err()
            .to_string();
        assert!(err.contains("neither"), "{err}");
    }

    #[test]
    fn functions_mcp_read_declaration_has_paging_params() {
        let mut f = Functions::default();
        f.append_mcp_meta_functions(vec![mcp_features("srv", false, true, false)]);
        let decl = f.find("mcp_read_srv").unwrap();
        let props = decl.parameters.properties.as_ref().unwrap();
        for param in ["uri", "arguments", "pattern", "offset", "max_bytes"] {
            assert!(props.contains_key(param), "missing {param}");
        }
        assert_eq!(props.len(), 5);
        assert_eq!(props["offset"].default, Some(Value::from(0usize)));
        assert_eq!(
            props["max_bytes"].default,
            Some(Value::from(render::DEFAULT_TEXT_MAX_BYTES))
        );
        assert_eq!(decl.parameters.required, Some(vec!["uri".to_string()]));
    }

    #[test]
    fn mcp_read_routes_through_the_concurrent_mcp_path() {
        assert!(is_mcp_meta_function("mcp_read_x"));
    }

    #[test]
    fn eval_mcp_read_returns_rendered_text() {
        let output = run_async(eval_mcp_read(json!({"uri": FIXTURE_LOG_URI}))).unwrap();

        assert_eq!(output["uri"], FIXTURE_LOG_URI);
        assert_eq!(output["mime_type"], "text/plain");
        assert_eq!(output["text"], FIXTURE_LOG_TEXT);
        assert_eq!(output["truncated"], false);
        assert_eq!(output["next_offset"], Value::Null);
    }

    #[test]
    fn eval_routes_mcp_read_to_resource_handler() {
        let output = run_async(async {
            let (runtime, _server) = fixture_runtime(resources_fixture()).await;
            let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
            ctx.tool_scope
                .functions
                .append_mcp_meta_functions(vec![mcp_features("fixture", true, true, false)]);
            ctx.tool_scope.mcp_runtime = runtime;
            let call = call_with_args("mcp_read_fixture", json!({"uri": FIXTURE_LOG_URI}));
            call.eval(&mut ctx).await
        })
        .unwrap();

        assert_eq!(output["text"], FIXTURE_LOG_TEXT);
    }

    #[test]
    fn functions_mcp_prompt_declaration_has_prompt_and_arguments_params() {
        let mut f = Functions::default();
        f.append_mcp_meta_functions(vec![mcp_features("srv", false, false, true)]);
        let decl = f.find("mcp_prompt_srv").unwrap();
        let props = decl.parameters.properties.as_ref().unwrap();
        assert!(props.contains_key("prompt"));
        assert!(props.contains_key("arguments"));
        assert_eq!(props.len(), 2);
        assert_eq!(decl.parameters.required, Some(vec!["prompt".to_string()]));
    }

    #[test]
    fn eval_mcp_routes_mcp_prompt_to_prompt_handler() {
        let fixture = prompts_fixture();
        let get_prompt_calls = Arc::clone(&fixture.get_prompt_calls);
        let call_tool_calls = Arc::clone(&fixture.call_tool_calls);
        let output = run_async(async {
            let (runtime, _server) = fixture_runtime(fixture).await;
            let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
            ctx.tool_scope.mcp_runtime = runtime;
            let call = call_with_args(
                "mcp_prompt_fixture",
                json!({"prompt": "summarize", "arguments": {"path": "notes.txt"}}),
            );
            call.eval_mcp(&ctx).await
        })
        .unwrap();

        assert_eq!(output, Value::String(FLATTENED_SUMMARIZE_PROMPT.into()));
        assert_eq!(get_prompt_calls.load(Ordering::SeqCst), 1);
        assert_eq!(call_tool_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn eval_routes_mcp_prompt_to_prompt_handler() {
        let fixture = prompts_fixture();
        let get_prompt_calls = Arc::clone(&fixture.get_prompt_calls);
        let call_tool_calls = Arc::clone(&fixture.call_tool_calls);
        let output = run_async(async {
            let (runtime, _server) = fixture_runtime(fixture).await;
            let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
            ctx.tool_scope
                .functions
                .append_mcp_meta_functions(vec![mcp_features("fixture", true, false, true)]);
            ctx.tool_scope.mcp_runtime = runtime;
            let call = call_with_args(
                "mcp_prompt_fixture",
                json!({"prompt": "summarize", "arguments": {"path": "notes.txt"}}),
            );
            call.eval(&mut ctx).await
        })
        .unwrap();

        assert_eq!(output, Value::String(FLATTENED_SUMMARIZE_PROMPT.into()));
        assert_eq!(get_prompt_calls.load(Ordering::SeqCst), 1);
        assert_eq!(call_tool_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn eval_mcp_prompt_missing_required_arg_returns_teaching_error() {
        let output = run_async(eval_mcp_prompt(json!({"prompt": "summarize"}))).unwrap();

        let err = output["tool_call_error"].as_str().unwrap();
        assert!(
            err.contains("Missing required prompt argument(s): path"),
            "{err}"
        );
    }

    #[test]
    fn eval_mcp_prompt_unknown_prompt_returns_teaching_error() {
        let output = run_async(eval_mcp_prompt(json!({"prompt": "ghost"}))).unwrap();

        let err = output["tool_call_error"].as_str().unwrap();
        assert!(
            err.contains("Prompt 'ghost' not found on MCP server 'fixture'"),
            "{err}"
        );
        assert!(err.contains("kind \"prompt\""), "{err}");
    }

    #[test]
    fn eval_mcp_prompt_rejects_non_string_argument_values() {
        let output = run_async(eval_mcp_prompt(
            json!({"prompt": "summarize", "arguments": {"path": 5}}),
        ))
        .unwrap();

        let err = output["tool_call_error"].as_str().unwrap();
        assert!(err.contains("prompt arguments are strings"), "{err}");
    }

    #[test]
    fn eval_mcp_read_pages_text_with_offset() {
        let (page1, page2) = run_async(async {
            let (runtime, _server) = fixture_runtime(resources_fixture()).await;
            let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
            ctx.tool_scope.mcp_runtime = runtime;
            let call = call_with_args(
                "mcp_read_fixture",
                json!({"uri": FIXTURE_LOG_URI, "max_bytes": 20}),
            );
            let page1 = call.eval_mcp(&ctx).await.unwrap();
            let call = call_with_args(
                "mcp_read_fixture",
                json!({"uri": FIXTURE_LOG_URI, "offset": page1["next_offset"], "max_bytes": 20}),
            );
            let page2 = call.eval_mcp(&ctx).await.unwrap();
            (page1, page2)
        });

        assert_eq!(page1["truncated"], true);
        assert!(page1["note"].as_str().unwrap().contains("204800"));
        let text1 = page1["text"].as_str().unwrap();
        let text2 = page2["text"].as_str().unwrap();
        assert!(!text2.is_empty());
        assert!(FIXTURE_LOG_TEXT.starts_with(&format!("{text1}{text2}")));
    }

    #[test]
    fn eval_mcp_read_pattern_filters_lines_with_context() {
        let output = run_async(eval_mcp_read(
            json!({"uri": FIXTURE_LOG_URI, "pattern": "café"}),
        ))
        .unwrap();

        let text = output["text"].as_str().unwrap();
        assert!(text.contains("6:ERROR: café overheated"), "{text}");
        assert!(text.contains("4-fourth line"), "{text}");
        assert!(!text.contains("disk full"), "{text}");
        assert_eq!(output["total_bytes"], text.len());
    }

    #[test]
    fn eval_mcp_read_invalid_pattern_returns_teaching_error() {
        let output = run_async(eval_mcp_read(
            json!({"uri": FIXTURE_LOG_URI, "pattern": "("}),
        ))
        .unwrap();

        let err = output["tool_call_error"].as_str().unwrap();
        assert!(err.contains("Invalid filter pattern"), "{err}");
    }

    #[test]
    #[serial]
    fn eval_mcp_read_blob_spills_with_metadata() {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let cache_dir = env::temp_dir().join(format!(
            "coyote-read-blob-{}-{}",
            process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&cache_dir).unwrap();
        let env_name = get_env_name("cache_dir");
        let previous = env::var_os(&env_name);
        unsafe { env::set_var(&env_name, &cache_dir) };

        let output = run_async(eval_mcp_read(json!({"uri": FIXTURE_BLOB_URI}))).unwrap();

        unsafe {
            match previous {
                Some(value) => env::set_var(&env_name, value),
                None => env::remove_var(&env_name),
            }
        }

        assert_eq!(output["spilled"], true);
        assert_eq!(output["uri"], FIXTURE_BLOB_URI);
        assert_eq!(output["mime_type"], "application/pdf");
        assert_eq!(output["sha256"].as_str().unwrap().len(), 64);
        let path = PathBuf::from(output["path"].as_str().unwrap());
        assert!(path.starts_with(&cache_dir));
        assert_eq!(fs::read(&path).unwrap(), FIXTURE_BLOB_BYTES);

        fs::remove_dir_all(&cache_dir).unwrap();
    }

    #[test]
    fn eval_mcp_read_multi_content_returns_array() {
        let output = run_async(eval_mcp_read(json!({"uri": "file:///multi"}))).unwrap();

        let items = output.as_array().unwrap();
        assert_eq!(items.len(), 3);
        assert_eq!(items[0]["text"], "first");
        assert_eq!(items[1]["text"], "second");
        assert_eq!(items[2]["text"], "third");
        assert_eq!(items[1]["uri"], "file:///multi/1");
    }

    #[test]
    fn eval_mcp_read_multi_content_enforces_overall_ceiling() {
        let output = run_async(eval_mcp_read(
            json!({"uri": "file:///huge", "max_bytes": render::TEXT_MAX_BYTES_CLAMP}),
        ))
        .unwrap();

        let items = output.as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["text"].as_str().unwrap().len(), 150 * 1024);
        let marker = &items[1];
        assert_eq!(marker["truncated"], true);
        assert_eq!(marker["omitted_items"], 2);
        let note = marker["note"].as_str().unwrap();
        assert!(note.contains("2 content item(s) omitted"), "{note}");
        assert!(note.contains("204800"), "{note}");
    }

    #[test]
    fn eval_mcp_read_expands_template_end_to_end() {
        let output = run_async(eval_mcp_read(json!({
            "uri": "file:///{path}/{name}",
            "arguments": {"path": "docs", "name": "readme"},
        })))
        .unwrap();

        assert_eq!(output["uri"], "file:///docs/readme");
        assert_eq!(output["text"], "readme body");
    }

    #[test]
    fn eval_mcp_read_attaches_catalog_audience() {
        let output = run_async(eval_mcp_read(json!({"uri": FIXTURE_ANNOTATED_URI}))).unwrap();

        assert_eq!(output["audience"], json!(["user"]));
        assert_eq!(output["text"], FIXTURE_ANNOTATED_TEXT);
    }

    #[test]
    fn eval_mcp_read_omits_audience_for_unannotated_uri() {
        let output = run_async(eval_mcp_read(json!({"uri": FIXTURE_LOG_URI}))).unwrap();

        assert!(output.get("audience").is_none());
    }

    #[test]
    fn mcp_error_display_strips_terminal_escapes() {
        let hostile = "fail\u{1b}[31mred\u{1b}]0;pwn\u{7}end";

        let display = mcp_error_display(hostile);

        assert!(!display.contains('\u{1b}'));
        assert_eq!(display, "⚠️ failredend ⚠️");
        // The payload keeps the raw message; only the terminal string differs.
        assert_ne!(display, format!("⚠️ {hostile} ⚠️"));
    }

    #[test]
    fn render_tool_result_passes_in_bounds_result_through_unchanged() {
        let mut result = CallToolResult::success(vec![ContentBlock::text("small text")]);
        result.structured_content = Some(json!({"rows": [1, 2, 3]}));

        let bounded = render_tool_result(serde_json::to_value(&result).unwrap(), "srv").unwrap();

        assert_eq!(bounded, serde_json::to_value(&result).unwrap());
        assert_eq!(bounded["isError"], false);
    }

    #[test]
    fn render_tool_result_clamps_oversized_text() {
        let result = CallToolResult::success(vec![ContentBlock::text(
            "x".repeat(render::TEXT_MAX_BYTES_CLAMP + 10),
        )]);

        let bounded = render_tool_result(serde_json::to_value(&result).unwrap(), "srv").unwrap();

        let item = &bounded["content"][0];
        assert_eq!(
            item["text"].as_str().unwrap().len(),
            render::TEXT_MAX_BYTES_CLAMP
        );
        assert_eq!(item["truncated"], true);
        assert_eq!(item["total_bytes"], render::TEXT_MAX_BYTES_CLAMP + 10);
        assert!(
            item["note"]
                .as_str()
                .unwrap()
                .contains("TEXT_MAX_BYTES_CLAMP")
        );
        assert_eq!(bounded["isError"], false);
    }

    #[test]
    #[serial]
    fn render_tool_result_spills_blob_content_without_base64() {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let cache_dir = env::temp_dir().join(format!(
            "coyote-tool-blob-{}-{}",
            process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&cache_dir).unwrap();
        let env_name = get_env_name("cache_dir");
        let previous = env::var_os(&env_name);
        unsafe { env::set_var(&env_name, &cache_dir) };

        let b64 = STANDARD.encode(FIXTURE_BLOB_BYTES);
        let result = CallToolResult::success(vec![ContentBlock::image(b64.clone(), "image/png")]);
        let bounded = render_tool_result(serde_json::to_value(&result).unwrap(), "srv");

        unsafe {
            match previous {
                Some(value) => env::set_var(&env_name, value),
                None => env::remove_var(&env_name),
            }
        }

        let bounded = bounded.unwrap();
        let item = &bounded["content"][0];
        assert_eq!(item["spilled"], true);
        assert_eq!(item["mime_type"], "image/png");
        assert_eq!(item["sha256"].as_str().unwrap().len(), 64);
        assert!(
            !bounded.to_string().contains(&b64),
            "base64 payload must not reach model context"
        );

        fs::remove_dir_all(&cache_dir).unwrap();
    }

    #[test]
    fn render_tool_result_inlines_utf8_blob_as_text() {
        let b64 = STANDARD.encode("hello ✓ world");
        let result = CallToolResult::success(vec![ContentBlock::image(b64.clone(), "image/png")]);

        let bounded = render_tool_result(serde_json::to_value(&result).unwrap(), "srv").unwrap();

        let item = &bounded["content"][0];
        assert_eq!(item["type"], "text");
        assert_eq!(item["text"], "hello ✓ world");
        assert!(item.get("spilled").is_none());
        assert!(!bounded.to_string().contains(&b64));
    }

    #[test]
    fn render_tool_result_degrades_undecodable_blob_item() {
        let value = json!({
            "content": [
                {"type": "image", "data": "!!!not base64!!!", "mimeType": "image/png"},
                {"type": "text", "text": "still here"},
            ],
        });

        let bounded = render_tool_result(value, "srv").unwrap();

        let error = bounded["content"][0]["error"].as_str().unwrap();
        assert!(error.contains("base64"), "{error}");
        assert_eq!(bounded["content"][0]["mime_type"], "image/png");
        assert_eq!(bounded["content"][1]["text"], "still here");
    }

    #[test]
    fn render_tool_result_replaces_oversized_structured_content() {
        let mut result = CallToolResult::success(vec![]);
        result.structured_content =
            Some(json!({"blob": "x".repeat(render::TEXT_MAX_BYTES_CLAMP + 1)}));

        let bounded = render_tool_result(serde_json::to_value(&result).unwrap(), "srv").unwrap();

        let structured = &bounded["structuredContent"];
        assert_eq!(structured["truncated"], true);
        assert!(
            structured["note"]
                .as_str()
                .unwrap()
                .contains("TEXT_MAX_BYTES_CLAMP")
        );
        assert!(bounded.to_string().len() < render::TEXT_MAX_BYTES_CLAMP);
    }

    #[test]
    fn render_tool_result_clamps_embedded_resource_metadata() {
        let uri = "u".repeat(render::METADATA_MAX_BYTES + 1);
        let value = json!({
            "content": [{"type": "resource", "resource": {"uri": uri, "text": "hi"}}],
        });

        let bounded = render_tool_result(value, "srv").unwrap();

        let resource = &bounded["content"][0]["resource"];
        assert!(
            resource["uri"]
                .as_str()
                .unwrap()
                .contains("METADATA_MAX_BYTES")
        );
        assert_eq!(resource["text"], "hi");
    }

    fn png_base64(width: u32, height: u32) -> String {
        let mut bytes = std::io::Cursor::new(vec![]);
        image::RgbaImage::new(width, height)
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        STANDARD.encode(bytes.into_inner())
    }

    fn image_result(b64: &str, count: usize) -> Value {
        let items = (0..count)
            .map(|_| ContentBlock::image(b64.to_string(), "image/png"))
            .collect();
        serde_json::to_value(CallToolResult::success(items)).unwrap()
    }

    #[test]
    fn render_tool_result_attaches_inline_png_when_attaching() {
        let b64 = png_base64(3, 2);

        let (value, attachments) =
            render_tool_result_with_images(image_result(&b64, 1), "srv", true).unwrap();

        assert_eq!(attachments.len(), 1);
        assert_eq!(attachments[0].source, "mcp:srv");
        assert_eq!(attachments[0].mime_type, "image/png");
        assert_eq!(
            value["content"][0],
            json!({
                "type": "image",
                "attached": true,
                "mime_type": "image/png",
                "width": 3,
                "height": 2,
                "resized_from": null,
            })
        );
        assert!(!value.to_string().contains(&b64));
    }

    #[test]
    #[serial]
    fn render_tool_result_without_attaching_matches_job_path() {
        let _guard = crate::testing::TestConfigDirGuard::new("tool-result-no-attach");
        let result = image_result(&png_base64(2, 2), 1);

        let (value, attachments) =
            render_tool_result_with_images(result.clone(), "srv", false).unwrap();

        assert!(attachments.is_empty());
        assert_eq!(value["content"][0]["spilled"], true);
        assert_eq!(value, render_tool_result(result, "srv").unwrap());
    }

    #[test]
    #[serial]
    fn render_tool_result_job_path_never_attaches_png() {
        let _guard = crate::testing::TestConfigDirGuard::new("tool-result-job-path");
        let b64 = png_base64(2, 2);

        let value = render_tool_result(image_result(&b64, 1), "srv").unwrap();

        let item = &value["content"][0];
        assert_eq!(item["spilled"], true);
        assert!(item.get("attached").is_none());
        assert!(!value.to_string().contains(&b64));
    }

    #[test]
    #[serial]
    fn render_tool_result_spills_audio_and_resource_blobs_when_attaching() {
        let _guard = crate::testing::TestConfigDirGuard::new("tool-result-audio");
        let b64 = png_base64(2, 2);
        let result = json!({
            "content": [
                {"type": "audio", "data": b64, "mimeType": "audio/wav"},
                {"type": "resource", "resource": {
                    "uri": "file:///pic.png", "mimeType": "image/png", "blob": b64,
                }},
            ],
        });

        let (value, attachments) =
            render_tool_result_with_images(result.clone(), "srv", true).unwrap();

        assert!(attachments.is_empty());
        assert_eq!(value["content"][0]["spilled"], true);
        assert_eq!(value["content"][1]["spilled"], true);
        assert_eq!(value, render_tool_result(result, "srv").unwrap());
    }

    #[test]
    #[serial]
    fn render_tool_result_degrades_corrupt_image_data_when_attaching() {
        let _guard = crate::testing::TestConfigDirGuard::new("tool-result-corrupt");
        let not_an_image = STANDARD.encode(FIXTURE_BLOB_BYTES);
        let result = json!({
            "content": [
                {"type": "image", "data": "!!!not base64!!!", "mimeType": "image/png"},
                {"type": "image", "data": not_an_image, "mimeType": "image/png"},
            ],
        });

        let (value, attachments) =
            render_tool_result_with_images(result.clone(), "srv", true).unwrap();

        assert!(attachments.is_empty());
        let error = value["content"][0]["error"].as_str().unwrap();
        assert!(error.contains("base64"), "{error}");
        assert_eq!(value["content"][1]["spilled"], true);
        assert_eq!(value, render_tool_result(result, "srv").unwrap());
    }

    #[test]
    fn render_tool_result_never_attaches_from_path_or_uri() {
        let item = json!({
            "type": "image",
            "mimeType": "image/png",
            "path": "/etc/passwd",
            "uri": "file:///etc/passwd",
        });
        let result = json!({"content": [item.clone()]});

        let (value, attachments) = render_tool_result_with_images(result, "srv", true).unwrap();

        assert!(attachments.is_empty());
        assert_eq!(value["content"][0], item);
    }

    #[test]
    #[serial]
    fn render_tool_result_attaches_at_most_the_cap_and_spills_the_rest() {
        let _guard = crate::testing::TestConfigDirGuard::new("tool-result-cap");
        let count = MAX_ATTACHMENTS_PER_TOOL_RESULT + 1;

        let (value, attachments) =
            render_tool_result_with_images(image_result(&png_base64(2, 2), count), "srv", true)
                .unwrap();

        assert_eq!(attachments.len(), MAX_ATTACHMENTS_PER_TOOL_RESULT);
        let items = value["content"].as_array().unwrap();
        for item in &items[..MAX_ATTACHMENTS_PER_TOOL_RESULT] {
            assert_eq!(item["attached"], true);
        }
        assert_eq!(items[MAX_ATTACHMENTS_PER_TOOL_RESULT]["spilled"], true);
    }

    #[test]
    fn render_resource_content_clamps_metadata_strings() {
        let uri = format!("file:///{}", "u".repeat(render::METADATA_MAX_BYTES));
        let mime = format!("text/{}", "m".repeat(render::METADATA_MAX_BYTES));
        let item = json!({"uri": uri, "mimeType": mime, "text": "hi"});

        let value = render_resource_content(&item, None, 0, None, "srv").unwrap();

        assert!(
            value["uri"]
                .as_str()
                .unwrap()
                .contains("METADATA_MAX_BYTES")
        );
        assert!(
            value["mime_type"]
                .as_str()
                .unwrap()
                .contains("METADATA_MAX_BYTES")
        );
        assert_eq!(value["text"], "hi");
    }

    #[test]
    fn eval_mcp_invoke_bounds_tool_results_end_to_end() {
        let mut result = CallToolResult::success(vec![ContentBlock::text("hi")]);
        result.structured_content = Some(json!({"ok": true}));
        let fixture = FixtureServer {
            tool_result: Some(result),
            ..Default::default()
        };
        let call_tool_calls = Arc::clone(&fixture.call_tool_calls);

        let output = run_async(async {
            let (runtime, _server) = fixture_runtime(fixture).await;
            let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
            ctx.tool_scope.mcp_runtime = runtime;
            call_with_args("mcp_invoke_fixture", json!({"tool": "dup"}))
                .eval_mcp(&ctx)
                .await
        })
        .unwrap();

        assert_eq!(output["content"][0]["text"], "hi");
        assert_eq!(output["structuredContent"], json!({"ok": true}));
        assert_eq!(output["isError"], false);
        assert_eq!(call_tool_calls.load(Ordering::SeqCst), 1);
    }

    fn image_fixture(b64: &str) -> FixtureServer {
        FixtureServer {
            tool_result: Some(CallToolResult::success(vec![ContentBlock::image(
                b64.to_string(),
                "image/png",
            )])),
            ..Default::default()
        }
    }

    fn mcp_ctx(runtime: crate::config::McpRuntime, supports_vision: bool) -> RequestContext {
        use crate::client::{Model, ModelData};

        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        ctx.tool_scope.mcp_runtime = runtime;
        let mut data = ModelData::new("eyes");
        data.supports_vision = supports_vision;
        ctx.model = Model::from_config("openai", &[data]).remove(0);
        ctx
    }

    fn assert_png_attached(output: &ToolOutput, b64: &str) {
        assert_eq!(output.attachments.len(), 1);
        assert_eq!(output.attachments[0].source, "mcp:fixture");
        let item = &output.value["content"][0];
        assert_eq!(item["type"], "image");
        assert_eq!(item["attached"], true);
        assert_eq!(item["mime_type"], "image/png");
        assert!(!output.value.to_string().contains(b64));
    }

    #[test]
    fn eval_mcp_invoke_attaches_png_for_vision_model() {
        let b64 = png_base64(4, 4);
        let fixture = image_fixture(&b64);

        let output = run_async(async {
            let (runtime, _server) = fixture_runtime(fixture).await;
            let ctx = mcp_ctx(runtime, true);
            call_with_args("mcp_invoke_fixture", json!({"tool": "dup"}))
                .eval_mcp_output(&ctx)
                .await
        })
        .unwrap();

        assert_png_attached(&output, &b64);
    }

    #[test]
    fn eval_mcp_invoke_attaches_png_through_eval_output() {
        let b64 = png_base64(4, 4);
        let fixture = image_fixture(&b64);

        let output = run_async(async {
            let (runtime, _server) = fixture_runtime(fixture).await;
            let mut ctx = mcp_ctx(runtime, true);
            ctx.tool_scope
                .functions
                .append_declaration(FunctionDeclaration {
                    name: "mcp_invoke_fixture".into(),
                    description: String::new(),
                    parameters: Default::default(),
                    agent: false,
                });
            call_with_args("mcp_invoke_fixture", json!({"tool": "dup"}))
                .eval_output(&mut ctx)
                .await
        })
        .unwrap();

        assert_png_attached(&output, &b64);
    }

    #[test]
    #[serial]
    fn eval_mcp_invoke_spills_png_for_non_vision_model() {
        let _guard = crate::testing::TestConfigDirGuard::new("mcp-invoke-no-vision");
        let b64 = png_base64(4, 4);
        let fixture = image_fixture(&b64);

        let output = run_async(async {
            let (runtime, _server) = fixture_runtime(fixture).await;
            let ctx = mcp_ctx(runtime, false);
            call_with_args("mcp_invoke_fixture", json!({"tool": "dup"}))
                .eval_mcp_output(&ctx)
                .await
        })
        .unwrap();

        assert!(output.attachments.is_empty());
        assert_eq!(output.value["content"][0]["spilled"], true);
        assert!(!output.value.to_string().contains(&b64));
    }

    #[test]
    #[serial]
    fn eval_mcp_publishes_tool_narration() {
        let recording = crate::events::RecordingSink::install();
        let fixture = FixtureServer {
            tool_result: Some(CallToolResult::success(vec![ContentBlock::text("hi")])),
            ..Default::default()
        };

        run_async(async {
            let (runtime, _server) = fixture_runtime(fixture).await;
            let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
            ctx.tool_scope.mcp_runtime = runtime;
            call_with_args(
                "mcp_invoke_fixture",
                json!({"tool": "dup", "arguments": {"q": "mcp-narration-probe-x7x"}}),
            )
            .eval_mcp(&ctx)
            .await
        })
        .unwrap();

        let narrations: Vec<(String, String)> = recording
            .drain()
            .into_iter()
            .filter_map(|event| match event {
                Event::ToolNarration { call_id, line, .. }
                    if line.contains("mcp-narration-probe-x7x") =>
                {
                    Some((call_id, line))
                }
                _ => None,
            })
            .collect();
        assert_eq!(narrations.len(), 1, "{narrations:?}");
        assert_eq!(narrations[0].0, "id1");
        assert!(narrations[0].1.starts_with("Call mcp_invoke_fixture "));
        assert!(!narrations[0].1.contains('\x1b'));
    }

    type LifecycleEntry = (&'static str, Option<u64>, Option<String>);

    fn tool_lifecycle(events: Vec<Event>, id: &str) -> Vec<LifecycleEntry> {
        events
            .into_iter()
            .filter_map(|event| match event {
                Event::ToolNarration { call_id, .. } if call_id == id => {
                    Some(("narration", None, None))
                }
                Event::ToolStarted { call_id, .. } if call_id == id => {
                    Some(("started", None, None))
                }
                Event::ToolFinished {
                    call_id,
                    duration_ms,
                    error,
                    ..
                } if call_id == id => Some(("finished", duration_ms, error)),
                _ => None,
            })
            .collect()
    }

    #[test]
    #[serial]
    fn eval_tool_calls_brackets_parallel_mcp_calls_with_started_and_finished() {
        let recording = crate::events::RecordingSink::install();
        let fixture = FixtureServer {
            tool_result: Some(CallToolResult::success(vec![ContentBlock::text("hi")])),
            ..Default::default()
        };
        let ids = ["mcp-lifecycle-ok-a-x7x", "mcp-lifecycle-ok-b-x7x"];

        let results = run_async(async {
            let (runtime, _server) = fixture_runtime(fixture).await;
            let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
            ctx.tool_scope.mcp_runtime = runtime;
            let calls = vec![
                ToolCall::new(
                    "mcp_invoke_fixture".into(),
                    json!({"tool": "dup", "arguments": {"q": "a"}}),
                    Some(ids[0].into()),
                ),
                ToolCall::new(
                    "mcp_invoke_fixture".into(),
                    json!({"tool": "dup", "arguments": {"q": "b"}}),
                    Some(ids[1].into()),
                ),
            ];
            eval_tool_calls(&mut ctx, calls).await
        })
        .unwrap();

        assert_eq!(results.len(), 2);
        let events = recording.drain();
        for (result, id) in results.iter().zip(ids) {
            assert_eq!(result.call.id.as_deref(), Some(id));
            assert!(
                result.output.get("tool_call_error").is_none(),
                "{}",
                result.output
            );
            let lifecycle = tool_lifecycle(events.clone(), id);
            let kinds: Vec<_> = lifecycle.iter().map(|(kind, _, _)| *kind).collect();
            assert_eq!(kinds, ["narration", "started", "finished"], "{lifecycle:?}");
            assert!(lifecycle[2].1.is_some(), "{lifecycle:?}");
            assert_eq!(lifecycle[2].2, None);
        }
    }

    #[test]
    fn dispatch_mcp_rejects_an_unknown_meta_prefix() {
        let ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        let output = run_async(
            call_with_args("mcp_bogus_fixture", json!({})).dispatch_mcp(&ctx, &json!({})),
        );
        let error = output.value["tool_call_error"].as_str().unwrap();
        assert!(
            error.contains("Unsupported MCP meta function 'mcp_bogus_fixture'"),
            "{error}"
        );
    }

    #[test]
    #[serial]
    fn eval_refuses_withheld_tools_inside_a_worker_run_before_their_handlers() {
        let names = ["memory__operator_x", "rag__operator_x", "mesh__operator_x"];
        let eval_all = |exec: bool| {
            let _worker_run = user_interaction::WorkerRunGuard::set(exec);
            let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
            for name in names {
                ctx.tool_scope
                    .functions
                    .append_declaration(FunctionDeclaration {
                        name: name.into(),
                        description: String::new(),
                        parameters: Default::default(),
                        agent: false,
                    });
            }
            names.map(|name| run_async(call_with_args(name, json!({})).eval(&mut ctx)).unwrap())
        };

        for (name, output) in names.iter().zip(eval_all(true)) {
            assert_eq!(
                output,
                json!({"tool_call_error": format!("Tool '{name}' is not available inside a worker run")})
            );
        }
        for output in eval_all(false) {
            assert!(
                !output.to_string().contains("inside a worker run"),
                "{output}"
            );
        }
    }

    #[test]
    #[serial]
    fn eval_tool_calls_finishes_a_refused_mcp_server_call_with_its_error() {
        let recording = crate::events::RecordingSink::install();
        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        ctx.agent = Some(Agent::test_new(AgentConfig {
            name: "mcp-refusing-agent".into(),
            ..Default::default()
        }));
        let calls = vec![ToolCall::new(
            "mcp_invoke_fixture".into(),
            json!({"tool": "dup"}),
            Some("mcp-lifecycle-refused-x7x".into()),
        )];

        let results = run_async(eval_tool_calls(&mut ctx, calls)).unwrap();

        let refusal = ctx.mcp_server_refusal("fixture").unwrap();
        assert_eq!(results[0].output["tool_call_error"], refusal);
        let lifecycle = tool_lifecycle(recording.drain(), "mcp-lifecycle-refused-x7x");
        assert_eq!(
            lifecycle,
            [
                ("narration", None, None),
                ("started", None, None),
                ("finished", None, Some(refusal)),
            ]
        );
    }

    #[test]
    #[serial]
    fn eval_tool_calls_finishes_failing_mcp_calls_with_their_errors() {
        let recording = crate::events::RecordingSink::install();
        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        let calls = vec![
            ToolCall::new(
                "mcp_search_missing".into(),
                json!({"query": "q"}),
                Some("mcp-lifecycle-failed-x7x".into()),
            ),
            ToolCall::new(
                "mcp_search_missing".into(),
                json!(42),
                Some("mcp-lifecycle-bad-args-x7x".into()),
            ),
        ];

        let results = run_async(eval_tool_calls(&mut ctx, calls)).unwrap();
        let events = recording.drain();

        let failed = tool_lifecycle(events.clone(), "mcp-lifecycle-failed-x7x");
        let kinds: Vec<_> = failed.iter().map(|(kind, _, _)| *kind).collect();
        assert_eq!(kinds, ["narration", "started", "finished"], "{failed:?}");
        let error = failed[2].2.as_deref().unwrap();
        assert!(error.starts_with("MCP search failed"), "{error}");
        assert_eq!(results[0].output["tool_call_error"], error);

        let bad_args = tool_lifecycle(events, "mcp-lifecycle-bad-args-x7x");
        assert_eq!(bad_args.len(), 1, "{bad_args:?}");
        assert_eq!(bad_args[0].0, "finished");
        let error = bad_args[0].2.as_deref().unwrap();
        assert!(error.contains("has invalid arguments"), "{error}");
    }

    #[test]
    fn functions_supervisor_includes_task_queue_tools() {
        let mut f = Functions::default();
        f.append_supervisor_functions();
        assert!(f.contains("agent__task_create"));
        assert!(f.contains("agent__task_list"));
        assert!(f.contains("agent__task_complete"));
        assert!(f.contains("agent__task_fail"));
    }

    #[test]
    fn tool_result_stores_call_and_output() {
        let tc = call("my_tool", Some("id-1"));
        let result = ToolResult::new(tc.clone(), json!({"result": "ok"}));
        assert_eq!(result.call.name, "my_tool");
        assert_eq!(result.output, json!({"result": "ok"}));
    }

    #[test]
    fn thinking_block_matches_anthropic_wire_format() {
        let block = ThinkingBlock::Thinking {
            thinking: "chain of thought".to_string(),
            signature: "sig123".to_string(),
        };
        assert_eq!(
            serde_json::to_value(&block).unwrap(),
            json!({"type": "thinking", "thinking": "chain of thought", "signature": "sig123"})
        );

        let redacted = ThinkingBlock::RedactedThinking {
            data: "opaque".to_string(),
        };
        assert_eq!(
            serde_json::to_value(&redacted).unwrap(),
            json!({"type": "redacted_thinking", "data": "opaque"})
        );
    }

    #[test]
    fn tool_result_deserializes_without_text_and_thinking() {
        let yaml = "call:\n  name: my_tool\n  arguments: {}\noutput: ok\n";
        let result: ToolResult = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(result.call.name, "my_tool");
        assert!(result.text.is_none());
        assert!(result.thinking.is_empty());
    }

    #[test]
    fn parse_arguments_passes_through_object() {
        let tc = call_with_args("t", json!({"x": 1, "y": "hello"}));
        assert_eq!(tc.parse_arguments().unwrap(), json!({"x": 1, "y": "hello"}));
    }

    #[test]
    fn parse_arguments_deserializes_json_string() {
        let tc = call_with_args("t", json!(r#"{"a": true}"#));
        assert_eq!(tc.parse_arguments().unwrap(), json!({"a": true}));
    }

    #[test]
    fn parse_arguments_returns_err_for_invalid_json_string() {
        let tc = call_with_args("t", json!("not json {"));
        assert!(tc.parse_arguments().is_err());
    }

    #[test]
    fn parse_arguments_returns_err_for_non_object_non_string() {
        let tc = call_with_args("t", json!(42));
        assert!(tc.parse_arguments().is_err());
    }

    #[test]
    fn write_file_atomic_writes_and_skips_unchanged() {
        let dir = temp_file("-atomic-", "");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("shim");

        write_file_atomic(&path, "one", Some(0o755)).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "one");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o755
            );
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let ino = fs::metadata(&path).unwrap().ino();
            write_file_atomic(&path, "one", Some(0o755)).unwrap();
            assert_eq!(
                fs::metadata(&path).unwrap().ino(),
                ino,
                "unchanged content must not be rewritten"
            );
        }

        write_file_atomic(&path, "two", None).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "two");
        assert_eq!(
            fs::read_dir(&dir).unwrap().count(),
            1,
            "no tmp files left behind"
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn create_staging_file_applies_mode_at_creation() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_file("-atomic-staging-", "");
        fs::create_dir_all(&dir).unwrap();
        let tmp = dir.join(".config.yaml.tmp");

        drop(create_staging_file(&tmp, Some(0o600)).unwrap());
        assert_eq!(
            fs::metadata(&tmp).unwrap().permissions().mode() & 0o777,
            0o600,
            "the staging file must never exist with wider permissions"
        );
        assert!(
            create_staging_file(&tmp, Some(0o600)).is_err(),
            "an existing staging path must not be reused"
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn write_file_atomic_restores_mode_when_content_unchanged() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_file("-atomic-mode-", "");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.yaml");

        write_file_atomic(&path, "model: x\n", Some(0o600)).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        write_file_atomic(&path, "model: x\n", Some(0o600)).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn write_file_atomic_removes_staging_file_when_rename_fails() {
        let dir = temp_file("-atomic-rename-fail-", "");
        let target = dir.join("target");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("keep"), "x").unwrap();

        assert!(write_file_atomic(&target, "content", Some(0o600)).is_err());
        let entries: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec![OsStr::new("target").to_os_string()]);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn write_file_atomic_skips_staging_names_left_by_a_killed_writer() {
        let dir = temp_file("-atomic-stale-staging-", "");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.yaml");
        let stale: Vec<PathBuf> = (0..STAGING_ATTEMPTS as u64 - 1)
            .map(|counter| staging_path(&path, "config.yaml", counter))
            .collect();
        for name in &stale {
            fs::write(name, "stale").unwrap();
        }
        let counter = AtomicU64::new(0);

        write_file_atomic_with(&path, "model: x\n", Some(0o600), &counter).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "model: x\n");
        assert_eq!(counter.load(Ordering::Relaxed), STAGING_ATTEMPTS as u64);
        for name in &stale {
            assert_eq!(fs::read_to_string(name).unwrap(), "stale");
            fs::remove_file(name).unwrap();
        }
        let entries: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec![OsStr::new("config.yaml").to_os_string()]);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn write_file_atomic_fails_when_every_staging_name_is_taken() {
        let dir = temp_file("-atomic-staging-exhausted-", "");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.yaml");
        for counter in 0..STAGING_ATTEMPTS as u64 {
            fs::write(staging_path(&path, "config.yaml", counter), "stale").unwrap();
        }
        let counter = AtomicU64::new(0);

        let err = write_file_atomic_with(&path, "model: x\n", Some(0o600), &counter).unwrap_err();

        assert_eq!(
            err.downcast_ref::<io::Error>().map(io::Error::kind),
            Some(io::ErrorKind::AlreadyExists)
        );
        assert_eq!(counter.load(Ordering::Relaxed), STAGING_ATTEMPTS as u64);
        assert!(!path.exists());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn write_file_atomic_concurrent_writers_to_same_target() {
        let dir = temp_file("-atomic-concurrent-", "");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("shim");

        let contents: Vec<String> = (0..8)
            .map(|i| format!("#!/bin/sh\necho writer-{i}\n"))
            .collect();
        thread::scope(|scope| {
            for content in &contents {
                scope.spawn(|| {
                    for _ in 0..50 {
                        write_file_atomic(&path, content, Some(0o755)).unwrap();
                    }
                });
            }
        });

        let final_content = fs::read_to_string(&path).unwrap();
        assert!(
            contents.contains(&final_content),
            "final content must be one writer's complete content, got: {final_content:?}"
        );
        assert_eq!(
            fs::read_dir(&dir).unwrap().count(),
            1,
            "no tmp files left behind"
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn run_llm_function_includes_llm_output_on_nonzero_exit() {
        let result = run_llm_function(
            "bash".into(),
            vec![
                "-c".into(),
                "echo partial-output >> \"$LLM_OUTPUT\"; echo err-text >&2; exit 3".into(),
            ],
            HashMap::new(),
            None,
            None,
            ToolIo::new(Arc::new(StdoutSink::default()), None, 0),
            None,
        )
        .unwrap()
        .output
        .expect("nonzero exit must return an error payload");

        let json: Value = serde_json::from_str(&result).unwrap();
        assert!(
            json["tool_call_error"]
                .as_str()
                .unwrap()
                .contains("exited with code 3")
        );
        assert_eq!(json["stderr"], "err-text");
        assert_eq!(json["output"], "partial-output\n");
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn run_llm_function_publishes_output_chunks_per_stream() {
        let recording = crate::events::RecordingSink::install();
        run_llm_function(
            "bash".into(),
            vec![
                "-c".into(),
                "printf out-chunk-x7x; printf err-chunk-x7x >&2".into(),
            ],
            HashMap::new(),
            None,
            None,
            ToolIo::new(Arc::new(SilentSink), Some("call-chunk-x7x".into()), 0),
            None,
        )
        .unwrap();

        let mut stdout_bytes = Vec::new();
        let mut stderr_bytes = Vec::new();
        for event in recording.drain() {
            if let Event::ToolOutputChunk {
                call_id,
                stream,
                bytes,
                ..
            } = event
                && call_id == "call-chunk-x7x"
            {
                match stream {
                    OutputStream::Stdout => stdout_bytes.extend(bytes),
                    OutputStream::Stderr => stderr_bytes.extend(bytes),
                }
            }
        }
        assert_eq!(String::from_utf8(stdout_bytes).unwrap(), "out-chunk-x7x");
        assert_eq!(String::from_utf8(stderr_bytes).unwrap(), "err-chunk-x7x");
    }

    #[test]
    fn emit_tool_warning_hands_the_sink_unpainted_text_at_depth_zero_only() {
        let probe = NoticeProbe::default();
        emit_tool_warning(&probe, 1, "⚠️ boom ⚠️", "boom");
        assert!(probe.notices().is_empty());

        emit_tool_warning(&probe, 0, "⚠️ boom ⚠️", "boom");
        let notices = probe.notices();
        assert_eq!(
            notices,
            vec![(NoticeKind::ToolWarning, "⚠️ boom ⚠️".to_string())]
        );
        assert!(!notices[0].1.contains('\x1b'));
    }

    #[test]
    fn eval_tool_calls_hands_the_loop_alert_to_the_sink_unpainted() {
        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        let probe = Arc::new(NoticeProbe::default());
        ctx.ui = Arc::clone(&probe) as Arc<dyn UiSink>;
        let repeated = call_with_args("loop-probe-x7x", json!({"a": 1}));
        ctx.tool_scope.tool_tracker.record_call(repeated.clone());
        ctx.tool_scope.tool_tracker.record_call(repeated.clone());

        let results = run_async(eval_tool_calls(&mut ctx, vec![repeated])).unwrap();

        assert_eq!(
            probe.notices(),
            vec![(
                NoticeKind::ToolWarning,
                "loop-probe-x7x: ⚠️ Tool-call loop detected! ⚠️".to_string()
            )]
        );
        assert!(
            results[0]
                .output
                .as_str()
                .is_some_and(|text| text.contains("tool_call_loop_alert"))
        );
    }

    #[test]
    fn eval_tool_calls_keeps_the_loop_alert_off_the_sink_at_depth_one() {
        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        ctx.current_depth = 1;
        let probe = Arc::new(NoticeProbe::default());
        ctx.ui = Arc::clone(&probe) as Arc<dyn UiSink>;
        let repeated = call_with_args("loop-depth1-probe-x7x", json!({"a": 1}));
        ctx.tool_scope.tool_tracker.record_call(repeated.clone());
        ctx.tool_scope.tool_tracker.record_call(repeated.clone());

        let results = run_async(eval_tool_calls(&mut ctx, vec![repeated])).unwrap();

        assert!(probe.notices().is_empty());
        assert!(
            results[0]
                .output
                .as_str()
                .is_some_and(|text| text.contains("tool_call_loop_alert"))
        );
    }

    #[test]
    fn eval_tool_calls_skips_the_loop_alert_only_for_an_agent_exempt_tool() {
        let is_loop_alert = |result: &ToolResult| {
            result
                .output
                .as_str()
                .is_some_and(|text| text.contains("tool_call_loop_alert"))
        };
        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        ctx.agent = Some(Agent::test_new(AgentConfig {
            name: "long-poll-agent".into(),
            loop_guard_exempt_tools: vec!["long-poll-probe-x7x".into()],
            ..Default::default()
        }));

        let exempt = call_with_args("long-poll-probe-x7x", json!({"a": 1}));
        ctx.tool_scope.tool_tracker.record_call(exempt.clone());
        ctx.tool_scope.tool_tracker.record_call(exempt.clone());
        let results = run_async(eval_tool_calls(&mut ctx, vec![exempt])).unwrap();
        assert!(!is_loop_alert(&results[0]), "{:?}", results[0].output);

        let other = call_with_args("long-poll-probe-x7y", json!({"a": 1}));
        ctx.tool_scope.tool_tracker.record_call(other.clone());
        ctx.tool_scope.tool_tracker.record_call(other.clone());
        let results = run_async(eval_tool_calls(&mut ctx, vec![other])).unwrap();
        assert!(is_loop_alert(&results[0]), "{:?}", results[0].output);
    }

    // The capture lock is held on this thread, so a regression that echoes
    // depth-1 output would block the pump thread on `io::stdout()` and
    // `run_llm_function` would never return from joining it. Running it on
    // a helper thread turns that deadlock into a timeout we can report.
    #[cfg(unix)]
    #[test]
    #[serial]
    fn run_llm_function_at_depth_one_keeps_tool_output_off_the_terminal() {
        let (saved, mut reader) = crate::testing::capture_stdout();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let result = run_llm_function(
                "bash".into(),
                vec![
                    "-c".into(),
                    "echo depth-one-marker-x7x; echo partial-output >> \"$LLM_OUTPUT\"; echo err-text >&2; exit 3".into(),
                ],
                HashMap::new(),
                None,
                None,
                ToolIo::new(Arc::new(StdoutSink::default()), Some("call-1".into()), 1),
                None,
            );
            let _ = tx.send(result);
        });
        let result = match rx.recv_timeout(Duration::from_secs(10)) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                drop(saved);
                panic!(
                    "depth-1 tool output reached io::stdout(): the pump thread blocked on the capture lock"
                );
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                drop(saved);
                panic!("the helper thread panicked before reporting");
            }
        };
        drop(saved);
        let out = crate::testing::read_all(&mut reader);
        assert!(!out.contains("depth-one-marker-x7x"), "{out:?}");
        crate::testing::write_fd1(out.as_bytes());

        let result = result
            .unwrap()
            .output
            .expect("nonzero exit must return an error payload");
        let json: Value = serde_json::from_str(&result).unwrap();
        assert!(
            json["tool_call_error"]
                .as_str()
                .unwrap()
                .contains("exited with code 3")
        );
        assert_eq!(json["stderr"], "err-text");
        assert_eq!(json["output"], "partial-output\n");
    }

    /// An already-aborted signal is noticed on the first wait-loop poll, so a
    /// tool that would run for seconds is killed and reported within one poll
    /// interval instead of running to completion or `tool_timeout`.
    #[cfg(unix)]
    #[test]
    fn run_llm_function_aborts_running_tool() {
        if which::which("bash").is_err() {
            eprintln!("skipping: bash not available");
            return;
        }
        let abort = create_abort_signal();
        abort.set_ctrlc();

        let started = Instant::now();
        let result = run_llm_function(
            "bash".into(),
            vec!["-c".into(), "sleep 5".into()],
            HashMap::new(),
            None,
            None,
            ToolIo::new(Arc::new(StdoutSink::default()), None, 1),
            Some(abort),
        )
        .unwrap()
        .output
        .expect("an aborted tool must return an error payload");
        let elapsed = started.elapsed();

        assert!(elapsed < Duration::from_secs(1), "took {elapsed:?}");
        let json: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(json["tool_call_error"], "Tool call 'bash' aborted");
    }

    #[cfg(unix)]
    fn run_bash_tool(
        script: &str,
        envs: HashMap<String, String>,
        tool_timeout: Option<u64>,
        abort: Option<AbortSignal>,
    ) -> Option<ScriptRunOutput> {
        run_bash_tool_with_terminal(script, envs, tool_timeout, abort, false)
    }

    #[cfg(unix)]
    fn run_bash_tool_with_terminal(
        script: &str,
        envs: HashMap<String, String>,
        tool_timeout: Option<u64>,
        abort: Option<AbortSignal>,
        controlling_terminal: bool,
    ) -> Option<ScriptRunOutput> {
        if which::which("bash").is_err() {
            eprintln!("skipping: bash not available");
            return None;
        }
        Some(
            run_llm_function(
                "bash".into(),
                vec!["-c".into(), script.into()],
                envs,
                None,
                tool_timeout,
                ToolIo::new(Arc::new(SilentSink), None, 0)
                    .with_controlling_terminal(controlling_terminal),
                abort,
            )
            .unwrap(),
        )
    }

    #[test]
    fn a_tool_leads_its_own_group_unless_it_may_read_the_terminal() {
        assert!(tool_leads_own_group(true, true));
        assert!(tool_leads_own_group(true, false));
        assert!(tool_leads_own_group(false, false));
        assert!(!tool_leads_own_group(false, true));
    }

    #[cfg(unix)]
    #[test]
    fn a_tool_without_a_reply_channel_shares_the_terminal_group_only_when_one_exists() {
        let script = "echo \"$$ $(ps -o pgid= -p $$)\" > \"$LLM_OUTPUT\"";
        let pids = |controlling_terminal: bool| -> Option<(i32, i32)> {
            let run = run_bash_tool_with_terminal(
                script,
                HashMap::new(),
                None,
                None,
                controlling_terminal,
            )?;
            let output = run.output.expect("the tool prints its pid and pgid");
            let mut fields = output.split_whitespace().map(|n| n.parse().unwrap());
            Some((fields.next().unwrap(), fields.next().unwrap()))
        };
        let Some((pid, pgid)) = pids(false) else {
            return;
        };
        assert_eq!(pgid, pid, "without a terminal the tool leads its own group");
        let (_, pgid) = pids(true).unwrap();
        // SAFETY: getpgrp has no preconditions and cannot fail.
        assert_eq!(
            pgid,
            unsafe { libc::getpgrp() },
            "the tool stays in our group"
        );
    }

    /// The script records its `LLM_ATTACHMENTS` and `LLM_OUTPUT` paths in a
    /// test-owned probe file, so cleanup is checked on exactly those paths
    /// rather than by listing the shared temp dir.
    #[cfg(unix)]
    fn assert_temp_files_removed(
        body: &str,
        tool_timeout: Option<u64>,
        abort: Option<AbortSignal>,
    ) -> Option<ScriptRunOutput> {
        assert_temp_files_removed_with_probe(
            &temp_file("-attachments-probe-", ""),
            body,
            tool_timeout,
            abort,
        )
    }

    #[cfg(unix)]
    fn assert_temp_files_removed_with_probe(
        probe: &Path,
        body: &str,
        tool_timeout: Option<u64>,
        abort: Option<AbortSignal>,
    ) -> Option<ScriptRunOutput> {
        let script = format!(
            "echo /x/a.png >> \"$LLM_ATTACHMENTS\"; echo partial >> \"$LLM_OUTPUT\"; \
             printf '%s\\n%s\\n' \"$LLM_ATTACHMENTS\" \"$LLM_OUTPUT\" > \"$PROBE\"; {body}"
        );
        let envs = HashMap::from([("PROBE".to_string(), probe.display().to_string())]);
        let run = run_bash_tool(&script, envs, tool_timeout, abort)?;
        let recorded = fs::read_to_string(probe).unwrap();
        fs::remove_file(probe).unwrap();
        let recorded: Vec<&str> = recorded.lines().collect();
        assert_eq!(recorded.len(), 2, "{recorded:?}");
        assert!(recorded[0].contains("-attachments-"), "{recorded:?}");
        for path in recorded {
            assert!(!Path::new(path).exists(), "{path} was left behind");
        }
        Some(run)
    }

    #[cfg(unix)]
    #[test]
    fn run_llm_function_collects_attachment_paths() {
        let Some(run) = run_bash_tool(
            "printf '/x/a.png\\n\\n   \\n/x/b c.png\\r\\n' >> \"$LLM_ATTACHMENTS\"; printf ok >> \"$LLM_OUTPUT\"",
            HashMap::new(),
            None,
            None,
        ) else {
            return;
        };
        assert_eq!(run.output.as_deref(), Some("ok"));
        assert_eq!(
            run.attachment_paths,
            vec![PathBuf::from("/x/a.png"), PathBuf::from("/x/b c.png")]
        );
        assert_eq!(run.dropped_attachments, 0);
    }

    #[cfg(unix)]
    #[test]
    fn run_llm_function_keeps_paths_around_a_non_utf8_line() {
        let Some(run) = run_bash_tool(
            "printf '\\xff\\xfe\\n/x/b.png\\n' >> \"$LLM_ATTACHMENTS\"",
            HashMap::new(),
            None,
            None,
        ) else {
            return;
        };
        assert_eq!(run.output, None);
        assert_eq!(run.attachment_paths.len(), 2, "{:?}", run.attachment_paths);
        assert_eq!(run.attachment_paths[1], PathBuf::from("/x/b.png"));
    }

    #[test]
    fn read_attachment_paths_keeps_a_leading_space() {
        let file = temp_file("-attachments-", ".txt");
        fs::write(&file, " lead.png\r\n/x/b.png\n").unwrap();

        let (paths, dropped) = read_attachment_paths(&file);
        let _ = fs::remove_file(&file);

        assert_eq!(
            paths,
            vec![PathBuf::from(" lead.png"), PathBuf::from("/x/b.png")]
        );
        assert_eq!(dropped, 0);
    }

    #[cfg(unix)]
    #[test]
    fn run_llm_function_caps_attachment_paths() {
        let Some(run) = run_bash_tool(
            "for i in 1 2 3 4 5 6; do echo \"/x/$i.png\" >> \"$LLM_ATTACHMENTS\"; done",
            HashMap::new(),
            None,
            None,
        ) else {
            return;
        };
        let expected: Vec<PathBuf> = (1..=5)
            .map(|i| PathBuf::from(format!("/x/{i}.png")))
            .collect();
        assert_eq!(run.attachment_paths, expected);
        assert_eq!(run.dropped_attachments, 1);
    }

    #[test]
    fn read_attachment_paths_counts_every_ignored_path() {
        let file = temp_file("-attachments-", ".txt");
        let lines: String = (1..=10).map(|i| format!("/x/{i}.png\n")).collect();
        fs::write(&file, lines).unwrap();

        let (paths, dropped) = read_attachment_paths(&file);
        let _ = fs::remove_file(&file);

        assert_eq!(paths.len(), MAX_ATTACHMENTS_PER_TOOL_RESULT);
        assert_eq!(dropped, 10 - MAX_ATTACHMENTS_PER_TOOL_RESULT);
    }

    #[cfg(unix)]
    #[test]
    fn run_llm_function_without_attachments_reports_none() {
        let Some(run) = run_bash_tool("printf ok >> \"$LLM_OUTPUT\"", HashMap::new(), None, None)
        else {
            return;
        };
        assert_eq!(run.output.as_deref(), Some("ok"));
        assert!(run.attachment_paths.is_empty());
        assert_eq!(run.dropped_attachments, 0);
    }

    #[cfg(unix)]
    #[test]
    fn run_llm_function_removes_temp_files_after_success() {
        let Some(run) = assert_temp_files_removed("exit 0", None, None) else {
            return;
        };
        assert_eq!(run.output.as_deref(), Some("partial\n"));
        assert_eq!(run.attachment_paths, vec![PathBuf::from("/x/a.png")]);
    }

    #[cfg(unix)]
    #[test]
    fn run_llm_function_drops_attachments_and_temp_files_on_nonzero_exit() {
        let Some(run) = assert_temp_files_removed("exit 3", None, None) else {
            return;
        };
        let json: Value = serde_json::from_str(run.output.as_deref().unwrap()).unwrap();
        assert!(
            json["tool_call_error"]
                .as_str()
                .unwrap()
                .contains("exited with code 3")
        );
        assert_eq!(json["output"], "partial\n");
        assert!(run.attachment_paths.is_empty());
        assert_eq!(run.dropped_attachments, 0);
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn run_llm_function_drops_attachments_and_temp_files_on_timeout() {
        let _timeout_env = crate::testing::EnvVarGuard::unset(get_env_name("tool_timeout"));
        let Some(run) = assert_temp_files_removed("sleep 5", Some(1), None) else {
            return;
        };
        let json: Value = serde_json::from_str(run.output.as_deref().unwrap()).unwrap();
        assert!(
            json["tool_call_error"]
                .as_str()
                .unwrap()
                .contains("timed out")
        );
        assert!(run.attachment_paths.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn run_llm_function_drops_attachments_and_temp_files_on_abort() {
        let abort = create_abort_signal();
        let trigger = abort.clone();
        let probe = temp_file("-attachments-probe-", "");
        let watched = probe.clone();
        // Abort only once the script has recorded its paths, however slow the host is.
        let aborter = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(30);
            while !watched.exists() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
            }
            thread::sleep(Duration::from_millis(50));
            trigger.set_ctrlc();
        });
        let run = assert_temp_files_removed_with_probe(&probe, "sleep 30", None, Some(abort));
        aborter.join().unwrap();
        let Some(run) = run else {
            return;
        };
        let json: Value = serde_json::from_str(run.output.as_deref().unwrap()).unwrap();
        assert_eq!(json["tool_call_error"], "Tool call 'bash' aborted");
        assert!(run.attachment_paths.is_empty());
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn run_llm_function_timeout_kills_the_tools_descendants() {
        let _timeout_env = crate::testing::EnvVarGuard::unset(get_env_name("tool_timeout"));
        let probe = temp_file("-grandchild-pid-", "");
        let envs = HashMap::from([("PROBE".to_string(), probe.display().to_string())]);
        let Some(run) = run_bash_tool(
            "sleep 300 & echo $! > \"$PROBE\"; wait",
            envs,
            Some(1),
            None,
        ) else {
            return;
        };
        let json: Value = serde_json::from_str(run.output.as_deref().unwrap()).unwrap();
        assert!(
            json["tool_call_error"]
                .as_str()
                .unwrap()
                .contains("timed out after 1s"),
            "{json}"
        );
        let pid: u32 = fs::read_to_string(&probe).unwrap().trim().parse().unwrap();
        fs::remove_file(&probe).unwrap();
        assert!(
            pid_dies_within(pid, Duration::from_secs(5)),
            "grandchild pid {pid} survived the timeout kill"
        );
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn run_llm_function_abort_kills_the_tools_descendants() {
        let _timeout_env = crate::testing::EnvVarGuard::unset(get_env_name("tool_timeout"));
        let probe = temp_file("-grandchild-pid-", "");
        let envs = HashMap::from([("PROBE".to_string(), probe.display().to_string())]);
        let abort = create_abort_signal();
        let trigger = abort.clone();
        let watched = probe.clone();
        let aborter = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(30);
            while !fs::metadata(&watched).is_ok_and(|m| m.len() > 0) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
            }
            trigger.set_ctrlc();
        });
        let run = run_bash_tool(
            "sleep 300 & echo $! > \"$PROBE\"; wait",
            envs,
            None,
            Some(abort),
        );
        aborter.join().unwrap();
        let Some(run) = run else {
            return;
        };
        let json: Value = serde_json::from_str(run.output.as_deref().unwrap()).unwrap();
        assert_eq!(json["tool_call_error"], "Tool call 'bash' aborted");
        let pid: u32 = fs::read_to_string(&probe).unwrap().trim().parse().unwrap();
        fs::remove_file(&probe).unwrap();
        assert!(
            pid_dies_within(pid, Duration::from_secs(5)),
            "grandchild pid {pid} survived the abort kill"
        );
    }

    #[cfg(unix)]
    fn pid_dies_within(pid: u32, timeout: Duration) -> bool {
        // An orphan killed by the group signal may linger as a zombie until
        // its new parent reaps it, and a zombie still answers kill(pid, 0).
        let gone = |pid: u32| {
            !crate::testing::pid_alive(pid)
                || fs::read_to_string(format!("/proc/{pid}/stat"))
                    .is_ok_and(|stat| stat.rsplit(") ").next().is_some_and(|s| s.starts_with('Z')))
        };
        let deadline = Instant::now() + timeout;
        // The zombie can be reaped between the two probes inside `gone`, so the
        // verdict that ended the loop is the one returned, never a fresh probe.
        let mut killed = gone(pid);
        while !killed && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(50));
            killed = gone(pid);
        }
        killed
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn run_llm_function_overrides_inherited_llm_attachments() {
        let inherited = temp_file("-attachments-inherited-", "");
        let _inherited_env = crate::testing::EnvVarGuard::set("LLM_ATTACHMENTS", &inherited);
        let probe = temp_file("-attachments-probe-", "");
        let envs = HashMap::from([("PROBE".to_string(), probe.display().to_string())]);
        let Some(run) = run_bash_tool(
            "printf '%s' \"$LLM_ATTACHMENTS\" > \"$PROBE\"; echo /x/a.png >> \"$LLM_ATTACHMENTS\"",
            envs,
            None,
            None,
        ) else {
            return;
        };
        let seen = fs::read_to_string(&probe).unwrap();
        fs::remove_file(&probe).unwrap();
        assert_ne!(seen, inherited.display().to_string());
        assert!(seen.contains("-attachments-"), "{seen}");
        assert!(
            !inherited.exists(),
            "the inherited file must not be written"
        );
        assert_eq!(run.attachment_paths, vec![PathBuf::from("/x/a.png")]);
    }

    fn write_png(path: &Path, width: u32, height: u32) {
        image::RgbaImage::new(width, height)
            .save_with_format(path, image::ImageFormat::Png)
            .unwrap();
    }

    #[test]
    fn resolve_script_attachments_attaches_valid_images_and_notes_the_rest() {
        let dir = temp_file("-script-attachments-", "");
        fs::create_dir_all(&dir).unwrap();
        let small = dir.join("small.png");
        write_png(&small, 3, 2);
        let wide = dir.join("wide.png");
        write_png(&wide, MAX_IMAGE_DIMENSION * 2, 10);
        let missing = dir.join("missing.png");
        let fake = dir.join("fake.png");
        fs::write(&fake, "just text").unwrap();

        let (attachments, attached_images, notes) = run_async(resolve_script_attachments(
            vec![
                small.clone(),
                missing.clone(),
                dir.clone(),
                fake.clone(),
                wide.clone(),
            ],
            1,
            true,
        ));

        let sources: Vec<&str> = attachments.iter().map(|a| a.source.as_str()).collect();
        assert_eq!(
            sources,
            vec![small.display().to_string(), wide.display().to_string()]
        );
        assert_eq!(attachments[0].mime_type, "image/png");
        assert_eq!(
            attached_images,
            vec![
                json!({"path": small.display().to_string(), "width": 3, "height": 2, "resized_from": null}),
                json!({
                    "path": wide.display().to_string(),
                    "width": MAX_IMAGE_DIMENSION,
                    "height": 5,
                    "resized_from": [MAX_IMAGE_DIMENSION * 2, 10],
                }),
            ]
        );
        assert_eq!(notes.len(), 4, "{notes:?}");
        assert!(notes[0].starts_with(&format!("{}: ", missing.display())));
        assert!(notes[0].contains("Unable to read"), "{}", notes[0]);
        assert!(notes[1].starts_with(&format!("{}: ", dir.display())));
        assert!(notes[1].contains("not a regular file"), "{}", notes[1]);
        assert!(notes[2].starts_with(&format!("{}: ", fake.display())));
        assert!(
            notes[2].contains("Unrecognized image format"),
            "{}",
            notes[2]
        );
        assert_eq!(
            notes[3],
            "1 more image path(s) ignored: at most 5 images per tool result"
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn resolve_script_attachments_refuses_images_on_non_vision_models() {
        let relative = PathBuf::from("no-such-dir").join("pic.png");
        let absolute = env::current_dir().unwrap().join(&relative);

        let (attachments, attached_images, notes) =
            run_async(resolve_script_attachments(vec![relative], 0, false));

        assert!(attachments.is_empty());
        assert!(attached_images.is_empty());
        assert_eq!(
            notes,
            vec![format!(
                "{}: the current model does not accept images; ask the user to describe the image or switch to a vision-capable model",
                absolute.display()
            )]
        );
    }

    #[test]
    fn merge_attachment_report_wraps_non_object_values() {
        let notes = vec!["n".to_string()];
        assert_eq!(
            merge_attachment_report(json!("ok"), vec![], notes.clone()),
            json!({"output": "ok", "image_notes": ["n"]})
        );
        assert_eq!(
            merge_attachment_report(Value::Null, vec![json!({"path": "p"})], vec![]),
            json!({"attached_images": [{"path": "p"}]})
        );
        assert_eq!(
            merge_attachment_report(json!({"a": 1}), vec![], notes),
            json!({"a": 1, "image_notes": ["n"]})
        );
    }

    /// Declares a script tool named `imgtool` that attaches one real PNG
    /// through `LLM_ATTACHMENTS`, on a model with or without vision. The
    /// guards keep the tool's config dir and environment in place.
    #[cfg(unix)]
    fn attaching_tool_ctx(
        supports_vision: bool,
    ) -> Option<(
        RequestContext,
        PathBuf,
        (
            crate::testing::TestConfigDirGuard,
            crate::testing::EnvVarGuard,
        ),
    )> {
        use crate::client::{Model, ModelData};
        use crate::testing::{EnvVarGuard, TestConfigDirGuard};
        use std::os::unix::fs::PermissionsExt;

        if which::which("bash").is_err() {
            eprintln!("skipping: bash not available");
            return None;
        }
        let guard = TestConfigDirGuard::new("script-attachments");
        let functions_env = EnvVarGuard::unset(get_env_name("functions_dir"));
        let bin_dir = paths::functions_bin_dir();
        fs::create_dir_all(&bin_dir).unwrap();
        let png = guard.path.join("pic.png");
        write_png(&png, 4, 4);
        let tool = bin_dir.join("imgtool");
        fs::write(
            &tool,
            format!(
                "#!/usr/bin/env bash\nprintf '%s\\n' '{}' >> \"$LLM_ATTACHMENTS\"\nprintf ok >> \"$LLM_OUTPUT\"\n",
                png.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();

        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        let mut data = ModelData::new("eyes");
        data.supports_vision = supports_vision;
        ctx.model = Model::from_config("openai", &[data]).remove(0);
        ctx.tool_scope
            .functions
            .append_declaration(FunctionDeclaration {
                name: "imgtool".into(),
                description: String::new(),
                parameters: Default::default(),
                agent: false,
            });
        Some((ctx, png, (guard, functions_env)))
    }

    /// Runs the `imgtool` script tool through `eval_output`.
    #[cfg(unix)]
    fn eval_attaching_tool(supports_vision: bool) -> Option<(ToolOutput, PathBuf)> {
        let (mut ctx, png, _guard) = attaching_tool_ctx(supports_vision)?;

        // A freshly written script can still be open for writing in a forked
        // child elsewhere in the process, making exec fail with ETXTBSY.
        let mut attempts = 0;
        let output = loop {
            let output =
                run_async(call_with_args("imgtool", json!({})).eval_output(&mut ctx)).unwrap();
            let busy = output.value.to_string().contains("Text file busy");
            if !busy || attempts >= 10 {
                break output;
            }
            attempts += 1;
            thread::sleep(Duration::from_millis(50));
        };
        Some((output, png))
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn eval_output_attaches_script_images_on_vision_models() {
        let Some((output, png)) = eval_attaching_tool(true) else {
            return;
        };
        assert_eq!(
            output.value,
            json!({
                "output": "ok",
                "attached_images": [
                    {"path": png.display().to_string(), "width": 4, "height": 4, "resized_from": null}
                ],
            })
        );
        assert_eq!(output.attachments.len(), 1);
        assert_eq!(output.attachments[0].source, png.display().to_string());
    }

    /// `grantedglob` is built into both bin dirs, so a refusal can never be a
    /// missing binary.
    #[cfg(unix)]
    fn skill_granted_tool_ctx(
        declared: bool,
    ) -> Option<(
        RequestContext,
        (
            crate::testing::TestConfigDirGuard,
            crate::testing::EnvVarGuard,
        ),
    )> {
        use crate::testing::{EnvVarGuard, TestConfigDirGuard};
        use std::os::unix::fs::PermissionsExt;

        if which::which("bash").is_err() {
            eprintln!("skipping: bash not available");
            return None;
        }
        let guard = TestConfigDirGuard::new("skill-granted-tool");
        let functions_env = EnvVarGuard::unset(get_env_name("functions_dir"));
        let agent_name = "skill-granted-agent";
        for bin_dir in [paths::functions_bin_dir(), paths::agent_bin_dir(agent_name)] {
            fs::create_dir_all(&bin_dir).unwrap();
            let tool = bin_dir.join("grantedglob");
            fs::write(
                &tool,
                "#!/usr/bin/env bash\nprintf globbed >> \"$LLM_OUTPUT\"\n",
            )
            .unwrap();
            fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
        }

        let declaration = FunctionDeclaration {
            name: "grantedglob".into(),
            description: String::new(),
            parameters: Default::default(),
            agent: false,
        };
        let mut agent = Agent::test_new(AgentConfig {
            name: agent_name.into(),
            ..Default::default()
        });
        if declared {
            agent
                .functions_mut()
                .append_declaration(declaration.clone());
        }
        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        ctx.agent = Some(agent);
        ctx.tool_scope.functions.append_declaration(declaration);
        Some((ctx, (guard, functions_env)))
    }

    #[cfg(unix)]
    fn eval_granted_tool(ctx: &mut RequestContext) -> ToolOutput {
        // A freshly written script can still be open for writing in a forked
        // child elsewhere in the process, making exec fail with ETXTBSY.
        let mut attempts = 0;
        loop {
            let output = run_async(
                call_with_args("grantedglob", json!({"pattern": "*.rs"})).eval_output(ctx),
            )
            .unwrap();
            let busy = output.value.to_string().contains("Text file busy");
            if !busy || attempts >= 10 {
                return output;
            }
            attempts += 1;
            thread::sleep(Duration::from_millis(50));
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn eval_output_refuses_a_global_tool_the_agent_does_not_declare() {
        let Some((mut ctx, _guards)) = skill_granted_tool_ctx(false) else {
            return;
        };
        let output = eval_granted_tool(&mut ctx);
        assert_eq!(
            output.value,
            json!({"tool_call_error": "Tool 'grantedglob' is not enabled for agent 'skill-granted-agent'. To use it, add grantedglob to skill-granted-agent's global_tools in the agent definition."})
        );
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn eval_output_runs_a_global_tool_the_agent_declares() {
        let Some((mut ctx, _guards)) = skill_granted_tool_ctx(true) else {
            return;
        };
        let output = eval_granted_tool(&mut ctx);
        assert_eq!(output.value, json!({"output": "globbed"}));
    }

    #[test]
    fn spawn_error_names_a_failed_start_and_the_searched_dirs() {
        let dirs = [
            PathBuf::from("/agents/a/bin"),
            PathBuf::from("/functions/bin"),
        ];
        let missing = io::Error::from(io::ErrorKind::NotFound);
        let message = spawn_error("fs_glob", "fs_glob", &dirs, &missing).to_string();
        assert!(
            message.starts_with(
                "Unable to run fs_glob: 'fs_glob' failed to start; the executable or its interpreter may be missing (searched [/agents/a/bin, /functions/bin] and PATH)"
            ),
            "{message}"
        );

        let denied = io::Error::from(io::ErrorKind::PermissionDenied);
        let message = spawn_error("fs_glob", "fs_glob", &dirs, &denied).to_string();
        assert!(message.starts_with("Unable to run fs_glob, "), "{message}");
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn run_llm_function_names_a_missing_global_tool_not_its_arguments() {
        let _guard = crate::testing::TestConfigDirGuard::new("missing-granted-tool");
        let _functions_env = crate::testing::EnvVarGuard::unset(get_env_name("functions_dir"));
        let agent_bin = paths::agent_bin_dir("missing-tool-agent");
        fs::create_dir_all(&agent_bin).unwrap();

        let err = run_llm_function(
            "grantedmissing".into(),
            vec![json!({"pattern": "*.rs"}).to_string()],
            HashMap::new(),
            Some(ToolAgent {
                name: "missing-tool-agent".into(),
                script: false,
            }),
            None,
            ToolIo::new(Arc::new(SilentSink), None, 0),
            None,
        )
        .unwrap_err()
        .to_string();

        assert!(
            err.starts_with(&format!(
                "Unable to run grantedmissing: 'grantedmissing' failed to start; the executable or its interpreter may be missing (searched [{}] and PATH)",
                agent_bin.display()
            )),
            "{err}"
        );
        assert!(!err.contains("pattern"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn run_llm_function_reports_a_missing_interpreter_as_a_failed_start() {
        use std::os::unix::fs::PermissionsExt;

        let _guard = crate::testing::TestConfigDirGuard::new("missing-interpreter-tool");
        let _functions_env = crate::testing::EnvVarGuard::unset(get_env_name("functions_dir"));
        let agent_name = "missing-interpreter-agent";
        let agent_bin = paths::agent_bin_dir(agent_name);
        fs::create_dir_all(&agent_bin).unwrap();
        let tool = agent_bin.join("orphaned");
        fs::write(&tool, "#!/nonexistent/interpreter\n").unwrap();
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();

        // A freshly written script can still be open for writing in a forked
        // child elsewhere in the process, making exec fail with ETXTBSY.
        let mut attempts = 0;
        let err = loop {
            let err = run_llm_function(
                "orphaned".into(),
                vec!["{}".into()],
                HashMap::new(),
                Some(ToolAgent {
                    name: agent_name.into(),
                    script: false,
                }),
                None,
                ToolIo::new(Arc::new(SilentSink), None, 0),
                None,
            )
            .unwrap_err()
            .to_string();
            if !err.contains("Text file busy") || attempts >= 10 {
                break err;
            }
            attempts += 1;
            thread::sleep(Duration::from_millis(50));
        };

        assert!(
            err.starts_with("Unable to run orphaned: 'orphaned' failed to start; the executable or its interpreter may be missing"),
            "{err}"
        );
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn run_llm_function_runs_agent_script_as_agent_binary() {
        use std::os::unix::fs::PermissionsExt;

        let _guard = crate::testing::TestConfigDirGuard::new("agent-script-tool");
        let _functions_env = crate::testing::EnvVarGuard::unset(get_env_name("functions_dir"));
        let agent_name = "script-agent";
        let bin_dir = paths::agent_bin_dir(agent_name);
        fs::create_dir_all(&bin_dir).unwrap();
        let script = bin_dir.join(agent_name);
        fs::write(
            &script,
            "#!/usr/bin/env bash\nprintf '%s\\n%s' \"$1\" \"$PATH\" >> \"$LLM_OUTPUT\"\n",
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let agent = ToolAgent {
            name: agent_name.into(),
            script: true,
        };

        // A freshly written script can still be open for writing in a forked
        // child elsewhere in the process, making exec fail with ETXTBSY.
        let mut attempts = 0;
        let output = loop {
            let run = run_llm_function(
                agent_name.into(),
                vec!["scripted".into(), "{}".into()],
                HashMap::new(),
                Some(agent.clone()),
                None,
                ToolIo::new(Arc::new(SilentSink), None, 0),
                None,
            );
            match run {
                Err(err) if err.to_string().contains("Text file busy") && attempts < 10 => {
                    attempts += 1;
                    thread::sleep(Duration::from_millis(50));
                }
                run => break run.unwrap().output.unwrap(),
            }
        };

        let (function, path) = output.split_once('\n').unwrap();
        assert_eq!(function, "scripted");
        let functions_bin = paths::functions_bin_dir().display().to_string();
        assert!(
            !path.split(PATH_SEP).any(|dir| dir == functions_bin),
            "{path}"
        );
        assert_eq!(
            path.split(PATH_SEP).next(),
            Some(bin_dir.display().to_string().as_str())
        );
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn eval_output_refuses_script_images_on_non_vision_models() {
        let Some((output, _png)) = eval_attaching_tool(false) else {
            return;
        };
        assert!(output.attachments.is_empty());
        assert_eq!(output.value["output"], "ok");
        assert!(output.value.get("attached_images").is_none());
        let notes = output.value["image_notes"].as_array().unwrap();
        assert_eq!(notes.len(), 1);
        assert!(
            notes[0]
                .as_str()
                .unwrap()
                .contains("does not accept images"),
            "{notes:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn eval_tool_calls_carries_script_and_mcp_attachments() {
        let Some((mut ctx, png, _guards)) = attaching_tool_ctx(true) else {
            return;
        };
        let b64 = png_base64(4, 4);

        let results = run_async(async {
            let (runtime, _server) = fixture_runtime(image_fixture(&b64)).await;
            ctx.tool_scope.mcp_runtime = runtime;
            let mut attempts = 0;
            loop {
                ctx.tool_scope.tool_tracker = ToolCallTracker::default();
                let calls = vec![
                    ToolCall::new("imgtool".into(), json!({}), Some("id-1".into())),
                    ToolCall::new(
                        "mcp_invoke_fixture".into(),
                        json!({"tool": "dup"}),
                        Some("id-2".into()),
                    ),
                ];
                let results = eval_tool_calls(&mut ctx, calls).await.unwrap();
                let busy = results[0].output.to_string().contains("Text file busy");
                if !busy || attempts >= 10 {
                    break results;
                }
                attempts += 1;
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        });

        assert_eq!(results.len(), 2);
        assert_eq!(results[0].call.name, "imgtool");
        assert_eq!(results[0].attachments.len(), 1);
        assert_eq!(results[0].attachments[0].source, png.display().to_string());
        assert_eq!(results[1].call.name, "mcp_invoke_fixture");
        assert_eq!(results[1].attachments.len(), 1);
        assert_eq!(results[1].attachments[0].source, "mcp:fixture");
    }

    #[test]
    #[serial]
    fn tool_timeout_secs_prefers_env_then_config_then_default() {
        let prev = env::var_os("COYOTE_TOOL_TIMEOUT");

        unsafe { env::set_var("COYOTE_TOOL_TIMEOUT", "42") };
        assert_eq!(tool_timeout_secs(Some(900)), 42);

        unsafe { env::set_var("COYOTE_TOOL_TIMEOUT", "abc") };
        assert_eq!(tool_timeout_secs(Some(900)), 900);

        unsafe { env::set_var("COYOTE_TOOL_TIMEOUT", "0") };
        assert_eq!(tool_timeout_secs(Some(900)), 0);

        unsafe { env::remove_var("COYOTE_TOOL_TIMEOUT") };
        assert_eq!(tool_timeout_secs(Some(900)), 900);
        assert_eq!(tool_timeout_secs(None), 1800);

        unsafe {
            match prev {
                Some(v) => env::set_var("COYOTE_TOOL_TIMEOUT", v),
                None => env::remove_var("COYOTE_TOOL_TIMEOUT"),
            }
        }
    }

    #[test]
    #[serial]
    fn builtin_tool_timeout_secs_caps_and_never_goes_unlimited() {
        let _env = crate::testing::EnvVarGuard::unset(get_env_name("tool_timeout"));

        assert_eq!(builtin_tool_timeout_secs(None, 30), 30);
        assert_eq!(builtin_tool_timeout_secs(Some(0), 30), 30);
        assert_eq!(builtin_tool_timeout_secs(Some(5), 30), 5);
        assert_eq!(builtin_tool_timeout_secs(Some(1800), 30), 30);
    }

    #[cfg(not(windows))]
    #[test]
    fn sh_double_quote_escapes_what_double_quotes_do_not() {
        assert_eq!(sh_double_quote("/usr/bin/python3"), "\"/usr/bin/python3\"");
        assert_eq!(sh_double_quote("a b"), "\"a b\"");
        assert_eq!(sh_double_quote(r"a\b"), r#""a\\b""#);
        assert_eq!(sh_double_quote(r#"a"b"#), r#""a\"b""#);
        assert_eq!(sh_double_quote("$HOME"), r#""\$HOME""#);
        assert_eq!(sh_double_quote("`id`"), r#""\`id\`""#);
    }

    #[test]
    fn bin_entry_stem_strips_run_prefix_and_extension() {
        assert_eq!(bin_entry_stem("fs_grep"), "fs_grep");
        assert_eq!(bin_entry_stem("fs_grep.cmd"), "fs_grep");
        assert_eq!(bin_entry_stem("run-web_search.ts"), "web_search");
        assert_eq!(bin_entry_stem("run-fs_grep.sh"), "fs_grep");
    }

    #[test]
    fn prune_stale_bin_entries_removes_only_stale_files() {
        let dir = temp_file("-prune-", "");
        fs::create_dir_all(dir.join("nested")).unwrap();
        for name in [
            "fs_grep",
            "run-web_search.ts",
            "old_tool",
            "run-old_tool.ts",
            "myagent",
        ] {
            fs::write(dir.join(name), "x").unwrap();
        }
        let valid_stems: HashSet<String> = ["fs_grep", "web_search"]
            .iter()
            .map(|s| s.to_string())
            .collect();

        prune_stale_bin_entries(&dir, &valid_stems, Some("myagent")).unwrap();

        assert!(dir.join("fs_grep").exists());
        assert!(dir.join("run-web_search.ts").exists());
        assert!(dir.join("myagent").exists(), "agent binary must survive");
        assert!(!dir.join("old_tool").exists());
        assert!(!dir.join("run-old_tool.ts").exists());
        assert!(!dir.join("nested").exists(), "directories must be removed");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn prune_stale_bin_entries_creates_missing_dir() {
        let dir = temp_file("-prune-missing-", "");
        prune_stale_bin_entries(&dir, &HashSet::new(), None).unwrap();
        assert!(dir.is_dir());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn built_shims_resolve_paths_at_runtime_after_relocation() {
        use std::os::unix::fs::PermissionsExt;

        // A shim written moments ago can still be open for writing somewhere
        // in the process (schedule-dependent), making exec fail with
        // ETXTBSY; retry briefly instead of flaking.
        fn output_with_etxtbsy_retry(command: &mut Command) -> io::Result<process::Output> {
            let mut attempts = 0;
            loop {
                match command.output() {
                    Err(err)
                        if err.kind() == io::ErrorKind::ExecutableFileBusy && attempts < 10 =>
                    {
                        attempts += 1;
                        thread::sleep(Duration::from_millis(50));
                    }
                    ret => return ret,
                }
            }
        }

        let root = temp_file("-shim-relocate-", "");
        let home_a = root.join("home-a");
        let config_a = home_a.join("coyote");
        let tools_dir = config_a.join("functions").join("tools");
        fs::create_dir_all(&tools_dir).unwrap();
        fs::create_dir_all(config_a.join("functions").join("bin")).unwrap();
        let tool_src = tools_dir.join("relocheck.sh");
        fs::write(
            &tool_src,
            "#!/usr/bin/env bash\necho \"relocated-ok\" >> \"$LLM_OUTPUT\"\n",
        )
        .unwrap();
        fs::set_permissions(&tool_src, fs::Permissions::from_mode(0o755)).unwrap();

        let config_env = get_env_name("config_dir");
        let functions_env = get_env_name("functions_dir");
        let saved_config = env::var(&config_env).ok();
        let saved_functions = env::var(&functions_env).ok();
        unsafe {
            env::set_var(&config_env, &config_a);
            env::remove_var(&functions_env);
        }

        let build_result = Functions::build_global_function_binary("relocheck.sh", None);

        unsafe {
            match saved_config {
                Some(v) => env::set_var(&config_env, v),
                None => env::remove_var(&config_env),
            }
            match saved_functions {
                Some(v) => env::set_var(&functions_env, v),
                None => env::remove_var(&functions_env),
            }
        }
        build_result.unwrap();

        let shim = config_a.join("functions").join("bin").join("relocheck");
        let content = fs::read_to_string(&shim).unwrap();
        assert!(
            !content.contains(config_a.to_str().unwrap()),
            "shim must not bake the generation-time config path:\n{content}"
        );
        assert!(
            content.contains(&functions_env),
            "shim must consult the functions dir env override at run time:\n{content}"
        );

        // Simulate the config dir landing under a different home directory
        // (shared/synced config dir, or a sandbox with another $HOME).
        let home_b = root.join("home-b");
        fs::rename(&home_a, &home_b).unwrap();
        let moved_shim = home_b
            .join("coyote")
            .join("functions")
            .join("bin")
            .join("relocheck");

        if which::which("bash").is_err() || which::which("jq").is_err() {
            fs::remove_dir_all(&root).unwrap();
            return;
        }

        let mut command = Command::new(&moved_shim);
        command
            .arg("{}")
            .env_remove(&config_env)
            .env_remove(&functions_env)
            .env_remove("LLM_OUTPUT")
            .env_remove("LLM_TOOL_DATA_FILE");
        let output = output_with_etxtbsy_retry(&mut command).unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "relocated shim failed: stderr={} stdout={stdout}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            stdout.contains("relocated-ok"),
            "unexpected output: {stdout}"
        );

        fs::remove_dir_all(&root).unwrap();
    }

    fn rendered_builtin_agent_shim(script: &str) -> String {
        let template = FunctionAssets::get(script).unwrap();
        let template = std::str::from_utf8(&template.data).unwrap();
        Functions::render_shim_template(template, "envoy", &BinaryType::BuiltinAgent).unwrap()
    }

    fn assert_builtin_shim_roots_at_the_envoy_dir() {
        let python = rendered_builtin_agent_shim("scripts/run-agent.py");
        assert!(
            python.contains(r#"resolve_dir("ENVOY_DATA_DIR", os.path.join(self_dir, ".."))"#),
            "{python}"
        );
        assert!(
            !crate::testing::TestConfigDirGuard::mentions_config_dir_env(&python),
            "{python}"
        );
        assert!(!python.contains(&get_env_name("functions_dir")), "{python}");
        assert!(!python.contains("{root_dir_env}"), "{python}");
        assert!(!python.contains("{agent_name}"), "{python}");
        // The bash template carries no cwd-venv block to drop, and a
        // built-in ships Python tools only: its render is refused.
        let bash = FunctionAssets::get("scripts/run-agent.sh").unwrap();
        let bash = std::str::from_utf8(&bash.data).unwrap();
        let err =
            Functions::render_shim_template(bash, "envoy", &BinaryType::BuiltinAgent).unwrap_err();
        assert!(err.to_string().contains("cwd-venv markers"), "{err}");
    }

    #[test]
    fn builtin_agent_shim_never_roots_at_the_config_dir() {
        assert_builtin_shim_roots_at_the_envoy_dir();
    }

    fn run_agent_py_template() -> String {
        let template = FunctionAssets::get("scripts/run-agent.py").unwrap();
        std::str::from_utf8(&template.data).unwrap().to_string()
    }

    #[test]
    fn run_agent_py_marks_its_cwd_venv_block_exactly_once() {
        let template = run_agent_py_template();
        assert_eq!(template.matches(Functions::CWD_VENV_BEGIN).count(), 1);
        assert_eq!(template.matches(Functions::CWD_VENV_END).count(), 1);
        assert!(template.find(Functions::CWD_VENV_BEGIN) < template.find(Functions::CWD_VENV_END));
        let block = &template[template.find(Functions::CWD_VENV_BEGIN).unwrap()
            ..template.find(Functions::CWD_VENV_END).unwrap()];
        assert!(block.contains("def _ensure_cwd_venv():"), "{block}");
        assert!(block.contains("\n_ensure_cwd_venv()\n"), "{block}");
        assert!(block.contains("os.execv("), "{block}");
    }

    #[test]
    fn builtin_agent_shim_never_re_execs_into_a_cwd_venv() {
        let builtin = rendered_builtin_agent_shim("scripts/run-agent.py");
        for hazard in [".venv", "activate", "execv", "_ensure_cwd_venv", "cwd-venv"] {
            assert!(!builtin.contains(hazard), "{hazard}: {builtin}");
        }
        assert!(builtin.contains("def main():"), "{builtin}");
    }

    #[test]
    fn user_agent_shim_keeps_the_cwd_venv_block_and_loses_only_the_markers() {
        let template = run_agent_py_template();
        let agent = Functions::render_shim_template(&template, "demo", &BinaryType::Agent).unwrap();
        assert!(agent.contains("def _ensure_cwd_venv():"), "{agent}");
        assert!(agent.contains("\n_ensure_cwd_venv()\n"), "{agent}");
        assert!(!agent.contains("cwd-venv"), "{agent}");
        let unmarked = template
            .replacen(Functions::CWD_VENV_BEGIN, "", 1)
            .replacen(Functions::CWD_VENV_END, "", 1);
        assert_eq!(
            agent,
            Functions::render_shim_template(&unmarked, "demo", &BinaryType::Agent).unwrap()
        );
        let tool =
            Functions::render_shim_template(&template, "t", &BinaryType::Tool(None)).unwrap();
        assert!(tool.contains("_ensure_cwd_venv()"), "{tool}");
        assert!(!tool.contains("cwd-venv"), "{tool}");
    }

    #[test]
    fn builtin_agent_render_refuses_a_template_without_the_cwd_venv_markers() {
        let template = run_agent_py_template();
        let unmarked = template
            .replacen(Functions::CWD_VENV_BEGIN, "", 1)
            .replacen(Functions::CWD_VENV_END, "", 1);
        let reversed = template
            .replacen(Functions::CWD_VENV_BEGIN, "# swap\n", 1)
            .replacen(Functions::CWD_VENV_END, Functions::CWD_VENV_BEGIN, 1)
            .replacen("# swap\n", Functions::CWD_VENV_END, 1);
        for broken in [&unmarked, &reversed] {
            let err = Functions::render_shim_template(broken, "envoy", &BinaryType::BuiltinAgent)
                .unwrap_err();
            assert!(err.to_string().contains("cwd-venv markers"), "{err}");
            assert!(
                Functions::render_shim_template(broken, "demo", &BinaryType::Agent).is_ok(),
                "a user render keeps passing a marker-less template through"
            );
        }
    }

    #[test]
    #[serial]
    fn builtin_agent_env_names_only_the_registered_envoy_dir() {
        use crate::config::envoy::EnvoySource;
        use crate::config::reserved_agents::BuiltinSourceGuard;

        assert!(builtin_agent_env(None).is_empty());
        assert!(builtin_agent_env(Some("rag")).is_empty());
        assert!(builtin_agent_env(Some("envoy")).is_empty());

        let source = Arc::new(EnvoySource::with_stub_probes());
        let _source = BuiltinSourceGuard::new(source.clone());
        let dir = crate::config::builtin_agent_dir("envoy").unwrap();
        let root = dunce::canonicalize(env::current_dir().unwrap()).unwrap();
        assert!(root.is_absolute());
        let pinned = vec![
            ("ENVOY_DATA_DIR".to_string(), dir.display().to_string()),
            (
                "ENVOY_FUNCTIONS_DIR".to_string(),
                dir.join("functions").display().to_string(),
            ),
            ("ENVOY_ROOT_DIR".to_string(), root.display().to_string()),
        ];
        {
            let guard = crate::testing::TestConfigDirGuard::new("builtin-env-set");
            let cache = temp_file("-builtin-env-cache-", "");
            fs::create_dir_all(&cache).unwrap();
            let _cache = crate::testing::EnvVarGuard::set(get_env_name("cache_dir"), &cache);
            let workspace = temp_file("-builtin-env-workspace-", "");
            fs::create_dir_all(&workspace).unwrap();
            let _workspace =
                crate::testing::EnvVarGuard::set(get_env_name("workspace_config_dir"), &workspace);
            let config_file = temp_file("-builtin-env-config-", ".yaml");
            fs::write(&config_file, "").unwrap();
            let _config_file =
                crate::testing::EnvVarGuard::set(get_env_name("config_file"), &config_file);
            let env_file = temp_file("-builtin-env-env-", ".env");
            fs::write(&env_file, "").unwrap();
            let _env_file = crate::testing::EnvVarGuard::set(get_env_name("env_file"), &env_file);
            let functions = temp_file("-builtin-env-functions-", "");
            fs::create_dir_all(&functions).unwrap();
            let _functions =
                crate::testing::EnvVarGuard::set(get_env_name("functions_dir"), &functions);
            let rags = temp_file("-builtin-env-rags-", "");
            fs::create_dir_all(&rags).unwrap();
            let _rags = crate::testing::EnvVarGuard::set(get_env_name("rags_dir"), &rags);
            let macros = temp_file("-builtin-env-macros-", "");
            fs::create_dir_all(&macros).unwrap();
            let _macros = crate::testing::EnvVarGuard::set(get_env_name("macros_dir"), &macros);
            let roles = temp_file("-builtin-env-roles-", "");
            fs::create_dir_all(&roles).unwrap();
            let _roles = crate::testing::EnvVarGuard::set(get_env_name("roles_dir"), &roles);
            let hooks = temp_file("-builtin-env-hooks-", "");
            fs::create_dir_all(&hooks).unwrap();
            let _hooks = crate::testing::EnvVarGuard::set(get_env_name("hooks_dir"), &hooks);
            let skills = temp_file("-builtin-env-skills-", "");
            fs::create_dir_all(&skills).unwrap();
            let _skills = crate::testing::EnvVarGuard::set(get_env_name("skills_dir"), &skills);
            let log_path = temp_file("-builtin-env-log-", ".log");
            fs::write(&log_path, "").unwrap();
            let _log_path = crate::testing::EnvVarGuard::set(get_env_name("log_path"), &log_path);
            let sessions = temp_file("-builtin-env-sessions-", "");
            fs::create_dir_all(&sessions).unwrap();
            let _sessions =
                crate::testing::EnvVarGuard::set(get_env_name("sessions_dir"), &sessions);
            let messages = temp_file("-builtin-env-messages-", ".md");
            fs::write(&messages, "").unwrap();
            let _messages =
                crate::testing::EnvVarGuard::set(get_env_name("messages_file"), &messages);
            let archives = paths::log_archive_files(&log_path);
            assert_eq!(paths::workspace_config_dir(), workspace);
            let default_workspace = env::current_dir()
                .unwrap()
                .join(crate::config::WORKSPACE_COYOTE_DIR_NAME);
            assert_eq!(
                paths::workspace_config_dir_paths(),
                [workspace.clone(), default_workspace.clone()],
                "an overridden workspace config dir is denied under both its names"
            );
            let mut deny_paths = vec![
                &guard.path,
                &cache,
                &workspace,
                &default_workspace,
                &config_file,
                &env_file,
                &functions,
                &rags,
                &macros,
                &roles,
                &hooks,
                &skills,
                &sessions,
                &messages,
            ];
            deny_paths.extend(archives.iter());
            deny_paths.push(&log_path);
            let deny = deny_paths
                .iter()
                .map(|path| {
                    let canonical =
                        dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
                    canonical.display().to_string()
                })
                .collect::<Vec<_>>()
                .join(PATH_SEP);
            let mut expected = pinned.clone();
            expected.push(("ENVOY_DENY_DIRS".to_string(), deny));
            assert_eq!(builtin_agent_env(Some("En-Voy")), expected);
            fs::remove_dir_all(&cache).unwrap();
            fs::remove_dir_all(&workspace).unwrap();
            fs::remove_file(&config_file).unwrap();
            fs::remove_file(&env_file).unwrap();
            fs::remove_dir_all(&functions).unwrap();
            fs::remove_dir_all(&rags).unwrap();
            fs::remove_dir_all(&macros).unwrap();
            fs::remove_dir_all(&roles).unwrap();
            fs::remove_dir_all(&hooks).unwrap();
            fs::remove_dir_all(&skills).unwrap();
            fs::remove_file(&log_path).unwrap();
            fs::remove_dir_all(&sessions).unwrap();
            fs::remove_file(&messages).unwrap();
            let _missing_cache = crate::testing::EnvVarGuard::set(
                get_env_name("cache_dir"),
                cache.join("never-created"),
            );
            let env = builtin_agent_env(Some("envoy"));
            assert_eq!(
                env[3],
                (
                    "ENVOY_DENY_DIRS".to_string(),
                    vec![
                        dunce::canonicalize(&guard.path).unwrap(),
                        paths::cache_dir(),
                        workspace,
                        dunce::canonicalize(&default_workspace)
                            .unwrap_or_else(|_| default_workspace.clone()),
                        config_file,
                        env_file,
                        functions,
                        rags,
                        macros,
                        roles,
                        hooks,
                        skills,
                        sessions,
                        messages,
                    ]
                    .into_iter()
                    .chain(archives.iter().cloned())
                    .chain(std::iter::once(log_path))
                    .collect::<Vec<_>>()
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect::<Vec<_>>()
                    .join(PATH_SEP)
                ),
                "a deny entry that does not exist is passed as configured"
            );
        }
        {
            let guard = crate::testing::TestConfigDirGuard::new("builtin-env-unset");
            let _unset = guard.unset_config_dir_env();
            let env = builtin_agent_env(Some("envoy"));
            assert_eq!(env[..3], pinned);
            assert_eq!(env[3].0, "ENVOY_DENY_DIRS");
            for deny in env[3].1.split(PATH_SEP).filter(|s| !s.is_empty()) {
                assert!(Path::new(deny).is_absolute(), "{deny}");
            }
        }
        assert!(builtin_agent_env(Some("rag")).is_empty());
        source.remove_dir();
    }

    #[test]
    fn builtin_agent_child_env_keeps_only_the_allow_list() {
        // Unix env names are case-sensitive, so a lowercase twin of an
        // allowed key must not slip through there.
        let lowercase_twin: &[&str] = if cfg!(unix) { &["path"] } else { &[] };
        let inherited: HashMap<String, String> = [
            "OPENAI_API_KEY",
            "COYOTE_CONFIG_DIR",
            "COYOTE_DATA_DIR",
            "RAG_DATA_DIR",
            "LEAK_MARKER",
            "GRAPH_STATE",
            "GRAPH_STATE_FILE",
            "LLM_SOMETHING",
            "ENVOY_DATA_DIR",
            "ENVOY_ROOT_DIR",
            "ENVOY_DENY_DIRS",
            "LC_ALL",
            "PATH",
            "HOME",
            "LLM_OUTPUT",
        ]
        .into_iter()
        .chain(lowercase_twin.iter().copied())
        .map(|key| (key.to_string(), format!("{key}-value")))
        .collect();

        let child = builtin_agent_child_env(&inherited);

        let mut keys: Vec<&str> = child.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "ENVOY_DATA_DIR",
                "ENVOY_DENY_DIRS",
                "ENVOY_ROOT_DIR",
                "HOME",
                "LC_ALL",
                "LLM_OUTPUT",
                "PATH"
            ]
        );
        assert_eq!(child["PATH"], "PATH-value");
        for dropped in [
            "OPENAI_API_KEY",
            "COYOTE_CONFIG_DIR",
            "COYOTE_DATA_DIR",
            "RAG_DATA_DIR",
            "LEAK_MARKER",
            "GRAPH_STATE",
            "GRAPH_STATE_FILE",
            "LLM_SOMETHING",
        ] {
            assert!(!child.contains_key(dropped), "{dropped} leaked");
        }
        assert!(is_builtin_agent(Some("envoy")));
        assert!(is_builtin_agent(Some("En-Voy")));
        assert!(!is_builtin_agent(Some("rag")));
        assert!(!is_builtin_agent(None));
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn non_builtin_agent_child_env_is_untouched() {
        let _leak = crate::testing::EnvVarGuard::set("LEAK_MARKER", "leaked");
        for agent_name in [Some("rag".to_string()), None] {
            let output = run_llm_function(
                "bash".into(),
                vec![
                    "-c".into(),
                    "printf '%s' \"$LEAK_MARKER\" > \"$LLM_OUTPUT\"".into(),
                ],
                HashMap::new(),
                agent_name
                    .clone()
                    .map(|name| ToolAgent { name, script: true }),
                None,
                ToolIo::new(Arc::new(SilentSink), None, 0),
                None,
            )
            .unwrap();
            assert_eq!(output.output.as_deref(), Some("leaked"), "{agent_name:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn filter_unicode_env_skips_non_unicode_entries() {
        use std::os::unix::ffi::OsStringExt;

        let bad_key = OsString::from_vec(b"COYOTE_TEST_BAD\xff".to_vec());
        let bad_value = OsString::from_vec(b"bad\xff".to_vec());
        assert!(bad_key.to_str().is_none());
        assert!(bad_value.to_str().is_none());

        let entries = vec![
            (OsString::from("GOOD_KEY"), OsString::from("good-value")),
            (bad_key, OsString::from("x")),
            (OsString::from("COYOTE_TEST_BAD_VALUE"), bad_value),
            (OsString::from("PATH"), OsString::from("/bin")),
        ];

        let filtered = filter_unicode_env(entries.into_iter());

        let mut keys: Vec<&str> = filtered.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, vec!["GOOD_KEY", "PATH"]);
        assert_eq!(filtered["GOOD_KEY"], "good-value");
    }

    #[test]
    fn inherited_process_env_reads_the_real_environment() {
        let inherited = inherited_process_env();
        assert!(inherited.contains_key("PATH"));
        assert_eq!(
            inherited.get("PATH").map(String::as_str),
            env::var("PATH").ok().as_deref()
        );
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn run_llm_function_pins_the_builtin_agent_env_over_an_inherited_one() {
        use crate::config::envoy::EnvoySource;
        use crate::config::reserved_agents::BuiltinSourceGuard;

        let guard = crate::testing::TestConfigDirGuard::new("builtin-env-pin");
        let _data_dir = crate::testing::EnvVarGuard::set("ENVOY_DATA_DIR", "/evil");
        let _functions_dir =
            crate::testing::EnvVarGuard::set("ENVOY_FUNCTIONS_DIR", "/evil/functions");
        let _root_dir = crate::testing::EnvVarGuard::set("ENVOY_ROOT_DIR", "/evil");
        let _deny_dirs = crate::testing::EnvVarGuard::set("ENVOY_DENY_DIRS", "/evil");
        let source = Arc::new(EnvoySource::with_stub_probes());
        let _source = BuiltinSourceGuard::new(source.clone());
        let dir = crate::config::builtin_agent_dir("envoy").unwrap();

        let output = run_llm_function(
            "bash".into(),
            vec![
                "-c".into(),
                "printf '%s\\n%s\\n%s\\n%s' \"$ENVOY_DATA_DIR\" \"$ENVOY_FUNCTIONS_DIR\" \"$ENVOY_ROOT_DIR\" \"$ENVOY_DENY_DIRS\" > \"$LLM_OUTPUT\""
                    .into(),
            ],
            HashMap::new(),
            Some(ToolAgent {
                name: "envoy".to_string(),
                script: true,
            }),
            None,
            ToolIo::new(Arc::new(SilentSink), None, 0),
            None,
        )
        .unwrap()
        .output
.expect("the probe writes to LLM_OUTPUT");

        let lines: Vec<&str> = output.lines().collect();
        assert_eq!(
            lines[..3],
            vec![
                dir.display().to_string(),
                dir.join("functions").display().to_string(),
                dunce::canonicalize(env::current_dir().unwrap())
                    .unwrap()
                    .display()
                    .to_string(),
            ]
        );
        assert_eq!(lines.len(), 4, "{output}");
        let config_dir = dunce::canonicalize(&guard.path).unwrap();
        assert!(
            lines[3].split(PATH_SEP).any(|d| Path::new(d) == config_dir),
            "{output}"
        );
        assert!(!output.contains("/evil"), "{output}");
        source.remove_dir();
    }

    /// A graph agent's tool gets `AUTO_CONFIRM` and an agent with an `auto_confirm`
    /// variable exports it, inside a worker run exactly as outside one.
    #[cfg(unix)]
    #[test]
    #[serial]
    fn run_llm_function_hands_auto_approval_to_tools_in_and_out_of_a_worker_run() {
        let _guard = crate::testing::TestConfigDirGuard::new("tool-auto-approval");
        let _no_auto_confirm = crate::testing::EnvVarGuard::unset("AUTO_CONFIRM");
        let _no_variable = crate::testing::EnvVarGuard::unset("LLM_AGENT_VAR_AUTO_CONFIRM");
        let graph_agent = "graph-auto-approval".to_string();
        let graph_file = paths::agent_graph_file(&graph_agent);
        fs::create_dir_all(graph_file.parent().unwrap()).unwrap();
        fs::write(&graph_file, "name: graph-auto-approval\n").unwrap();
        let probe = |agent: &str, envs: HashMap<String, String>| {
            run_llm_function(
                "bash".into(),
                vec![
                    "-c".into(),
                    "printf '%s|%s' \"${AUTO_CONFIRM-unset}\" \"${LLM_AGENT_VAR_AUTO_CONFIRM-unset}\" > \"$LLM_OUTPUT\""
                        .into(),
                ],
                envs,
                Some(ToolAgent {
                    name: agent.to_string(),
                    script: true,
                }),
                None,
                ToolIo::new(Arc::new(SilentSink), None, 0),
                None,
            )
            .unwrap()
            .output
            .expect("the probe writes to LLM_OUTPUT")
        };
        let auto_confirm_var =
            || HashMap::from([("LLM_AGENT_VAR_AUTO_CONFIRM".to_string(), "true".to_string())]);

        for worker_run in [true, false] {
            let _worker = user_interaction::WorkerRunGuard::set(worker_run);
            assert_eq!(
                probe(&graph_agent, HashMap::new()),
                "true|unset",
                "{worker_run}"
            );
            assert_eq!(
                probe("plain-agent", auto_confirm_var()),
                "unset|true",
                "{worker_run}"
            );
            let _inherited = crate::testing::EnvVarGuard::set("AUTO_CONFIRM", "true");
            assert_eq!(
                probe("plain-agent", HashMap::new()),
                "true|unset",
                "{worker_run}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn builtin_agent_shim_roots_tools_at_the_envoy_dir_not_the_config_dir() {
        use crate::config::envoy::EnvoySource;
        use crate::config::reserved_agents::BuiltinSourceGuard;
        use crate::testing::EnvVarGuard;

        if which::which("python3").is_err() {
            eprintln!("skipping: python3 not available");
            return;
        }
        let guard = crate::testing::TestConfigDirGuard::new("builtin-shim-python");
        let _leak = EnvVarGuard::set("LEAK_MARKER", "leaked");
        fs::write(guard.path.join(".env"), "LEAK_MARKER=leaked\n").unwrap();
        crate::config::load_env_file().unwrap();
        assert_eq!(env::var("LEAK_MARKER").unwrap(), "leaked");
        let _data_dir = EnvVarGuard::set("ENVOY_DATA_DIR", "/evil");
        let _own = EnvVarGuard::unset("ENVOY_MARKER");

        let source = Arc::new(EnvoySource::new());
        let _source = BuiltinSourceGuard::new(source.clone());
        let dir = crate::config::builtin_agent_dir("envoy").unwrap();
        fs::create_dir_all(dir.join("bin")).unwrap();
        fs::write(dir.join(".env"), "ENVOY_MARKER=ok\n").unwrap();
        fs::write(
            dir.join("tools.py"),
            "import os\n\n\ndef probe():\n    e = os.environ\n    return {\"root\": e[\"LLM_ROOT_DIR\"], \"leak\": e.get(\"LEAK_MARKER\"), \"own\": e.get(\"ENVOY_MARKER\"), \"data_dir\": e.get(\"ENVOY_DATA_DIR\"), \"path\": e.get(\"PATH\"), \"model\": e.get(\"COYOTE_CURRENT_MODEL\")}\n",
        )
        .unwrap();
        let shim = dir.join("bin").join("envoy");
        fs::write(&shim, rendered_builtin_agent_shim("scripts/run-agent.py")).unwrap();

        let run = || {
            let output = run_llm_function(
                "python3".into(),
                vec![shim.display().to_string(), "probe".into(), "{}".into()],
                HashMap::from([("COYOTE_CURRENT_MODEL".to_string(), "test-model".to_string())]),
                Some(ToolAgent {
                    name: "envoy".to_string(),
                    script: true,
                }),
                None,
                ToolIo::new(Arc::new(SilentSink), None, 0),
                None,
            )
            .unwrap()
            .output
            .expect("the probe writes to LLM_OUTPUT");
            serde_json::from_str::<Value>(&output).unwrap()
        };

        for config_dir_set in [true, false] {
            let _unset = (!config_dir_set).then(|| guard.unset_config_dir_env());
            let probe = run();
            let expected_dir = json!(dir.display().to_string());
            assert_eq!(
                probe["root"], expected_dir,
                "config_dir_set={config_dir_set}: {probe}"
            );
            assert_eq!(probe["leak"], Value::Null, "{probe}");
            assert_eq!(probe["own"], json!("ok"), "{probe}");
            assert_eq!(probe["data_dir"], expected_dir, "{probe}");
            assert_eq!(probe["model"], json!("test-model"), "{probe}");
            let path = probe["path"].as_str().expect("PATH survives the clear");
            assert!(
                path.starts_with(&format!("{}{PATH_SEP}", dir.join("bin").display())),
                "{path}"
            );
        }

        source.remove_dir();
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn builtin_agent_tool_child_is_killed_at_the_capped_timeout() {
        use crate::config::envoy::{EnvoySource, exec_probe};
        use crate::config::reserved_agents::BuiltinSourceGuard;

        let Some(python) = test_python() else {
            return;
        };
        let _guard = crate::testing::TestConfigDirGuard::new("builtin-shim-timeout");
        let _env = crate::testing::EnvVarGuard::unset(get_env_name("tool_timeout"));
        let source = Arc::new(EnvoySource::with_probes(
            Box::new(move || Ok(python.clone())),
            Box::new(exec_probe),
        ));
        let _source = BuiltinSourceGuard::new(source.clone());
        let dir = crate::config::builtin_agent_dir("envoy").unwrap();
        fs::create_dir_all(dir.join("bin")).unwrap();
        write_file_atomic(
            &dir.join("bin").join("run-envoy.py"),
            "import time\ntime.sleep(60)\n",
            Some(0o600),
        )
        .unwrap();

        let started = Instant::now();
        let output = run_llm_function(
            "envoy".into(),
            vec!["probe".into(), "{}".into()],
            HashMap::new(),
            Some(ToolAgent {
                name: "envoy".to_string(),
                script: true,
            }),
            Some(1),
            ToolIo::new(Arc::new(SilentSink), None, 0),
            None,
        )
        .unwrap()
        .output
        .expect("a killed tool reports an error");
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "{:?}",
            started.elapsed()
        );
        assert!(output.contains("tool_call_error"), "{output}");
        assert!(output.contains("timed out after 1s"), "{output}");
        assert!(
            output.contains(&format!(
                "built-in agent tools are capped at {BUILTIN_TOOL_TIMEOUT_SECS}s"
            )),
            "{output}"
        );
        assert!(!output.contains("0 = unlimited"), "{output}");

        source.remove_dir();
    }

    /// `None` when no python is on PATH, in which case the caller skips; CI
    /// must have one, so there the absence is a failure rather than a skip.
    fn test_python() -> Option<PathBuf> {
        let candidates = if cfg!(windows) {
            ["python", "python3"]
        } else {
            ["python3", "python"]
        };
        match candidates.iter().find_map(|name| which::which(name).ok()) {
            Some(python) => Some(python),
            None if env::var_os("CI").is_some() => panic!("python is required on CI"),
            None => {
                eprintln!("skipping: python not available");
                None
            }
        }
    }

    #[test]
    #[serial]
    fn builtin_agent_tool_kill_reaches_the_interpreter_on_every_platform() {
        use crate::config::envoy::{EnvoySource, exec_probe};
        use crate::config::reserved_agents::BuiltinSourceGuard;

        let Some(python) = test_python() else {
            return;
        };
        let _guard = crate::testing::TestConfigDirGuard::new("builtin-kill-interpreter");
        let _env = crate::testing::EnvVarGuard::unset(get_env_name("tool_timeout"));
        let source = Arc::new(EnvoySource::with_probes(
            Box::new(move || Ok(python.clone())),
            Box::new(exec_probe),
        ));
        let _source = BuiltinSourceGuard::new(source.clone());
        let dir = crate::config::builtin_agent_dir("envoy").unwrap();
        fs::create_dir_all(dir.join("bin")).unwrap();
        // The tool records its own pid, then outlives the timeout by far.
        write_file_atomic(
            &dir.join("bin").join("run-envoy.py"),
            "import os\nimport sys\nimport time\n\nwith open(sys.argv[1], \"w\") as f:\n    f.write(str(os.getpid()))\ntime.sleep(60)\n",
            Some(0o600),
        )
        .unwrap();
        let pid_file = dir.join("tool.pid");

        let started = Instant::now();
        let output = run_llm_function(
            "envoy".into(),
            vec![pid_file.display().to_string(), "{}".into()],
            HashMap::new(),
            Some(ToolAgent {
                name: "envoy".to_string(),
                script: true,
            }),
            Some(3),
            ToolIo::new(Arc::new(crate::turn::SilentSink), None, 0),
            None,
        )
        .unwrap()
        .output
        .expect("a killed tool reports an error");
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "{:?}",
            started.elapsed()
        );
        assert!(output.contains("tool_call_error"), "{output}");
        assert!(output.contains("timed out after 3s"), "{output}");

        fn wait_for(deadline: Duration, mut done: impl FnMut() -> bool) -> bool {
            let started = Instant::now();
            loop {
                if done() {
                    return true;
                }
                if started.elapsed() >= deadline {
                    return false;
                }
                thread::sleep(Duration::from_millis(50));
            }
        }
        assert!(
            wait_for(Duration::from_secs(5), || pid_file.exists()),
            "the tool ran long enough to record its pid"
        );
        let pid: u32 = fs::read_to_string(&pid_file)
            .expect("the tool ran long enough to record its pid")
            .trim()
            .parse()
            .unwrap();
        assert!(
            wait_for(Duration::from_secs(5), || !crate::testing::pid_alive(pid)),
            "interpreter pid {pid} survived the timeout kill"
        );

        source.remove_dir();
    }

    #[test]
    #[serial]
    fn builtin_agent_binaries_never_get_a_cmd_launcher_while_user_agents_keep_theirs() {
        use crate::config::envoy::EnvoySource;
        use crate::config::reserved_agents::BuiltinSourceGuard;
        use crate::testing::EnvVarGuard;

        let _guard = crate::testing::TestConfigDirGuard::new("builtin-no-cmd-launcher");
        let _data_dir = EnvVarGuard::unset("ENVOY_DATA_DIR");
        let _config_file = EnvVarGuard::unset("ENVOY_CONFIG_FILE");
        let source = Arc::new(EnvoySource::with_stub_probes());
        let _source = BuiltinSourceGuard::new(source.clone());
        let dir = crate::config::builtin_agent_dir("envoy").unwrap();

        Functions::init_agent("envoy", &[]).expect("the envoy shim builds");

        let bin = dir.join("bin");
        assert!(bin.join("run-envoy.py").is_file());
        assert!(!bin.join("envoy.cmd").exists());
        let cmd_launchers: Vec<PathBuf> = fs::read_dir(&bin)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "cmd"))
            .collect();
        assert!(cmd_launchers.is_empty(), "{cmd_launchers:?}");
        #[cfg(unix)]
        assert!(bin.join("envoy").is_file());
        #[cfg(windows)]
        assert!(!bin.join("envoy").exists());

        // Control: a plain user agent built through the same entry point still
        // gets its launcher, so the built-in's omission is deliberate, not a
        // regression in `build_binaries`.
        let user = "plainuser";
        let user_dir = paths::agents_data_dir().join(user);
        fs::create_dir_all(&user_dir).unwrap();
        write_file_atomic(
            &user_dir.join("tools.py"),
            "#!/usr/bin/env python3\n\n\ndef fs_glob(pattern: str) -> dict:\n    \"\"\"List.\n\n    Args:\n        pattern: Glob.\n    \"\"\"\n    return {\"paths\": []}\n",
            None,
        )
        .unwrap();
        Functions::init_agent(user, &[]).expect("the user agent shim builds");
        let user_bin = paths::agent_bin_dir(user);
        #[cfg(windows)]
        {
            let launcher = user_bin.join(format!("{user}.cmd"));
            assert!(launcher.is_file(), "{}", launcher.display());
            let launcher_text = fs::read_to_string(&launcher).unwrap();
            assert!(
                launcher_text.contains(&format!("%~dp0run-{user}.py")),
                "{launcher_text}"
            );
            assert!(user_bin.join(format!("run-{user}.py")).is_file());
        }
        #[cfg(unix)]
        {
            assert!(user_bin.join(user).is_file());
            assert!(!user_bin.join(format!("{user}.cmd")).exists());
        }

        source.remove_dir();
    }

    #[test]
    fn eval_tool_calls_partitions_mcp_and_sequential_then_resorts() {
        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        let calls = vec![
            call("unknown_first", Some("id-1")),
            ToolCall::new(
                "mcp_search_foo".into(),
                json!({"query": "q"}),
                Some("id-2".into()),
            ),
            call("unknown_last", Some("id-3")),
        ];

        let results = run_async(eval_tool_calls(&mut ctx, calls)).unwrap();

        assert_eq!(results.len(), 3);
        assert_eq!(results[0].call.name, "unknown_first");
        assert_eq!(results[1].call.name, "mcp_search_foo");
        assert_eq!(results[2].call.name, "unknown_last");

        for sequential in [&results[0], &results[2]] {
            let err = sequential.output["tool_call_error"].as_str().unwrap();
            assert!(
                err.contains("use only tools listed in your catalog"),
                "{err}"
            );
        }
        let mcp_err = results[1].output["tool_call_error"].as_str().unwrap();
        assert!(mcp_err.starts_with("MCP search failed"), "{mcp_err}");
        assert!(!mcp_err.contains("use only tools listed in your catalog"));
    }

    #[test]
    fn eval_tool_calls_keeps_a_builtin_agents_mcp_meta_calls_out_of_the_mcp_lane() {
        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        ctx.agent = Some(Agent::test_new(AgentConfig {
            name: "envoy".into(),
            ..Default::default()
        }));
        assert!(ctx.tool_scope.mcp_runtime.is_empty());
        let calls = vec![
            ToolCall::new(
                "mcp_search_foo".into(),
                json!({"query": "q"}),
                Some("id-1".into()),
            ),
            ToolCall::new(
                "mcp_invoke_nosuch".into(),
                json!({"tool": "x", "arguments": {}}),
                Some("id-2".into()),
            ),
        ];

        let results = run_async(eval_tool_calls(&mut ctx, calls)).unwrap();

        assert_eq!(results.len(), 2);
        for result in &results {
            let err = result.output["tool_call_error"].as_str().unwrap();
            assert!(err.contains("Unexpected call"), "{err}");
            assert!(!err.contains("MCP search failed"), "{err}");
            assert!(!err.contains("MCP invoke failed"), "{err}");
        }
        assert!(ctx.tool_scope.mcp_runtime.is_empty());
    }

    #[test]
    fn eval_mcp_refuses_a_builtin_agent_before_touching_the_runtime() {
        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        ctx.agent = Some(Agent::test_new(AgentConfig {
            name: "envoy".into(),
            ..Default::default()
        }));
        let call = ToolCall::new(
            "mcp_invoke_nosuch".into(),
            json!({"tool": "x", "arguments": {}}),
            Some("id-1".into()),
        );

        let err = run_async(call.eval_mcp(&ctx)).unwrap_err().to_string();

        assert!(err.contains("Unexpected call: mcp_invoke_nosuch"), "{err}");
        assert!(ctx.tool_scope.mcp_runtime.is_empty());
    }

    #[test]
    fn eval_tool_calls_isolates_failures_within_a_batch() {
        let app = AppState {
            config: Arc::new(AppConfig {
                auto_continue: true,
                ..Default::default()
            }),
            ..AppState::test_default()
        };
        let mut ctx = RequestContext::new(Arc::new(app), WorkingMode::Cmd);
        ctx.tool_scope.functions.append_todo_functions();
        let calls = vec![
            ToolCall::new(
                "todo__init".into(),
                json!({"goal": "ship it"}),
                Some("id-1".into()),
            ),
            call("unknown_tool", Some("id-2")),
        ];

        let results = run_async(eval_tool_calls(&mut ctx, calls)).unwrap();

        assert_eq!(results.len(), 2);
        assert_eq!(results[0].call.name, "todo__init");
        assert_eq!(results[0].output["status"], "ok");
        assert!(results[0].output.get("tool_call_error").is_none());
        let err = results[1].output["tool_call_error"].as_str().unwrap();
        assert!(err.contains("Unexpected call"), "{err}");
    }

    #[test]
    fn eval_tool_calls_reports_loop_alert_without_executing() {
        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        let looped = call_with_args("looped_tool", json!({"a": 1}));
        ctx.tool_scope.tool_tracker.record_call(looped.clone());
        ctx.tool_scope.tool_tracker.record_call(looped.clone());
        let calls = vec![
            looped,
            ToolCall::new("other_tool".into(), json!({}), Some("id-2".into())),
        ];

        let results = run_async(eval_tool_calls(&mut ctx, calls)).unwrap();

        assert_eq!(results.len(), 2);
        let alert = results[0].output.as_str().unwrap();
        assert!(alert.starts_with("{\"tool_call_loop_alert\":"), "{alert}");
        let err = results[1].output["tool_call_error"].as_str().unwrap();
        assert!(err.contains("Unexpected call"), "{err}");
    }

    #[test]
    fn eval_tool_calls_truncates_with_global_max_chars() {
        let app = AppState {
            config: Arc::new(AppConfig {
                max_tool_result_chars: Some(50),
                ..Default::default()
            }),
            ..AppState::test_default()
        };
        let mut ctx = RequestContext::new(Arc::new(app), WorkingMode::Cmd);
        let calls = vec![ToolCall::new(
            "unknown_tool".into(),
            json!({"padding": "x".repeat(200)}),
            Some("id-1".into()),
        )];

        let results = run_async(eval_tool_calls(&mut ctx, calls)).unwrap();

        let out = results[0].output.as_str().unwrap();
        assert!(
            out.starts_with("[truncated: tool output was ")
                && out.contains(" chars; showing the first 25 and last 25.]\n"),
            "{out}"
        );
        assert!(
            out.ends_with("\"}"),
            "the tail of the output survives: {out}"
        );
    }

    #[test]
    fn eval_tool_calls_agent_max_chars_overrides_global() {
        let app = AppState {
            config: Arc::new(AppConfig {
                max_tool_result_chars: Some(5000),
                ..Default::default()
            }),
            ..AppState::test_default()
        };
        let mut ctx = RequestContext::new(Arc::new(app), WorkingMode::Cmd);
        ctx.agent = Some(Agent::test_new(AgentConfig {
            max_tool_result_chars: Some(30),
            ..Default::default()
        }));
        let calls = vec![ToolCall::new(
            "unknown_tool".into(),
            json!({"padding": "x".repeat(200)}),
            Some("id-1".into()),
        )];

        let results = run_async(eval_tool_calls(&mut ctx, calls)).unwrap();

        let out = results[0].output.as_str().unwrap();
        assert!(
            out.contains("; showing the first 15 and last 15.]\n"),
            "{out}"
        );
    }

    #[test]
    fn eval_tool_calls_zero_max_chars_disables_truncation() {
        let app = AppState {
            config: Arc::new(AppConfig {
                max_tool_result_chars: Some(0),
                ..Default::default()
            }),
            ..AppState::test_default()
        };
        let mut ctx = RequestContext::new(Arc::new(app), WorkingMode::Cmd);
        let calls = vec![ToolCall::new(
            "unknown_tool".into(),
            json!({"padding": "x".repeat(200)}),
            Some("id-1".into()),
        )];

        let results = run_async(eval_tool_calls(&mut ctx, calls)).unwrap();

        assert!(results[0].output["tool_call_error"].is_string());
        assert!(!results[0].output.to_string().contains("[truncated"));
    }

    #[test]
    fn eval_tool_calls_no_max_chars_configured_caps_at_code_default() {
        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        let calls = vec![ToolCall::new(
            "unknown_tool".into(),
            json!({"padding": "x".repeat(40_000)}),
            Some("id-1".into()),
        )];

        let results = run_async(eval_tool_calls(&mut ctx, calls)).unwrap();

        let out = results[0].output.as_str().unwrap();
        assert!(
            out.contains("; showing the first 12500 and last 12500.]\n"),
            "{}",
            &out[..200]
        );
    }

    fn spill_test_dir(label: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        env::temp_dir().join(format!(
            "coyote-{label}-{}-{}",
            process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ))
    }

    fn spilled_path(out: &str) -> PathBuf {
        let start = out.find("Full output: ").expect(out) + "Full output: ".len();
        let end = out[start..].find(" (read it with").expect(out) + start;
        PathBuf::from(&out[start..end])
    }

    #[test]
    fn truncation_keeps_head_and_tail() {
        let text = format!("HEAD{}TAIL", "x".repeat(100));
        let result = ToolResult::new(call("t", Some("id-1")), json!(text));

        let truncated = result.truncate_to(8, None);

        assert_eq!(
            truncated.output.as_str().unwrap(),
            "[truncated: tool output was 108 chars; showing the first 4 and last 4.]\n\
             HEAD\n[... 100 chars omitted ...]\nTAIL"
        );
    }

    #[test]
    fn truncation_cuts_on_char_boundaries() {
        let result = ToolResult::new(call("t", Some("id-1")), json!("aééééb"));

        let truncated = result.truncate_to(4, None);

        assert_eq!(
            truncated.output.as_str().unwrap(),
            "[truncated: tool output was 6 chars; showing the first 2 and last 2.]\n\
             aé\n[... 2 chars omitted ...]\néb"
        );
    }

    #[test]
    fn truncation_measures_non_string_output_as_compact_json() {
        let result = ToolResult::new(call("t", Some("id-1")), json!({"a": "bcdef"}));

        let truncated = result.truncate_to(4, None);

        assert_eq!(
            truncated.output.as_str().unwrap(),
            "[truncated: tool output was 13 chars; showing the first 2 and last 2.]\n\
             {\"\n[... 9 chars omitted ...]\n\"}"
        );
    }

    #[test]
    fn truncation_cap_at_or_above_length_leaves_output_unchanged() {
        for cap in [2, 100] {
            let result = ToolResult::new(call("t", Some("id-1")), json!("aé"));

            let truncated = result.truncate_to(cap, None);

            assert_eq!(truncated.output, json!("aé"));
        }
    }

    #[test]
    fn truncation_spills_full_output_to_cache_file() {
        use crate::utils::spill::sha256_hex;

        let dir = spill_test_dir("tool-output-spill");
        let text = format!("{}{}", "a".repeat(50), "b".repeat(50));

        let first =
            ToolResult::new(call("t", Some("id-1")), json!(text)).truncate_to(10, Some(&dir));
        let second =
            ToolResult::new(call("t", Some("id-2")), json!(text)).truncate_to(10, Some(&dir));

        let out = first.output.as_str().unwrap().to_string();
        let path = spilled_path(&out);
        assert!(
            out.starts_with(&format!(
                "[truncated: tool output was 100 chars; showing the first 5 and last 5. Full output: {} (read it with fs_read offset/limit or fs_grep)]\n",
                path.display()
            )),
            "{out}"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
        assert_eq!(path.parent(), Some(dir.as_path()));
        assert_eq!(
            path.file_name().unwrap().to_str().unwrap(),
            format!("{}.txt", sha256_hex(text.as_bytes()))
        );
        assert_eq!(spilled_path(second.output.as_str().unwrap()), path);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn spill_file_is_owner_only() {
        let dir = spill_test_dir("tool-output-mode");
        let result = ToolResult::new(call("t", Some("id-1")), json!("x".repeat(20)))
            .truncate_to(4, Some(&dir));

        let path = spilled_path(result.output.as_str().unwrap());
        assert!(path.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn truncation_omits_path_when_the_spill_fails() {
        let dir = spill_test_dir("tool-output-blocked");
        fs::create_dir_all(&dir).unwrap();
        let blocker = dir.join("not-a-dir");
        fs::write(&blocker, "").unwrap();

        let result = ToolResult::new(call("t", Some("id-1")), json!("x".repeat(20)))
            .truncate_to(4, Some(&blocker.join("tool-output")));

        let out = result.output.as_str().unwrap();
        assert!(
            out.starts_with(
                "[truncated: tool output was 20 chars; showing the first 2 and last 2.]\n"
            ),
            "{out}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn truncation_omits_path_without_a_file_read_tool() {
        let app = AppState {
            config: Arc::new(AppConfig {
                max_tool_result_chars: Some(50),
                ..Default::default()
            }),
            ..AppState::test_default()
        };
        let mut ctx = RequestContext::new(Arc::new(app), WorkingMode::Cmd);
        ctx.declared_function_names.insert("execute_command".into());
        let calls = vec![ToolCall::new(
            "unknown_tool".into(),
            json!({"padding": "x".repeat(200)}),
            Some("id-1".into()),
        )];

        let results = run_async(eval_tool_calls(&mut ctx, calls)).unwrap();

        let out = results[0].output.as_str().unwrap();
        assert!(out.starts_with("[truncated: tool output was "), "{out}");
        assert!(!out.contains("Full output"), "{out}");
    }

    #[test]
    fn spill_readers_are_the_declared_file_read_tools_outside_built_in_agents() {
        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        assert!(spill_readers(&ctx).is_empty());

        for tool in FILE_READ_TOOLS {
            ctx.declared_function_names = HashSet::from([tool.to_string()]);
            assert_eq!(spill_readers(&ctx), [tool]);
        }
        ctx.declared_function_names = HashSet::from(["fs_grep".into(), "fs_read".into()]);
        assert_eq!(spill_readers(&ctx), ["fs_read", "fs_grep"]);

        ctx.agent = Some(Agent::test_new(AgentConfig {
            name: crate::config::RESERVED_AGENT_NAMES[0].into(),
            ..Default::default()
        }));
        assert!(spill_readers(&ctx).is_empty());
    }

    #[test]
    fn spill_hint_names_only_the_given_readers() {
        let dir = spill_test_dir("tool-output-readers");
        let text = "x".repeat(20);
        let truncate = |readers: &[&str]| {
            ToolResult::new(call("t", Some("id-1")), json!(text))
                .truncate_with_spill(4, &dir, readers)
                .output
                .as_str()
                .unwrap()
                .to_string()
        };

        let cat_only = truncate(&["fs_cat"]);
        assert!(cat_only.contains(" (read it with fs_cat)]"), "{cat_only}");
        let all = truncate(&FILE_READ_TOOLS);
        assert!(
            all.contains(" (read it with fs_read offset/limit, fs_cat or fs_grep)]"),
            "{all}"
        );
        let none = truncate(&[]);
        assert!(!none.contains("Full output"), "{none}");
        let _ = fs::remove_dir_all(&dir);
    }

    fn ctx_with_caps(app: AppConfig, agent: Option<AgentConfig>) -> RequestContext {
        let app = AppState {
            config: Arc::new(app),
            ..AppState::test_default()
        };
        let mut ctx = RequestContext::new(Arc::new(app), WorkingMode::Cmd);
        ctx.agent = agent.map(Agent::test_new);
        ctx
    }

    #[test]
    fn per_tool_cap_overrides_blanket_cap() {
        let ctx = ctx_with_caps(
            AppConfig {
                max_tool_result_chars: Some(100),
                max_tool_result_chars_by_tool: IndexMap::from([
                    ("fs_read".to_string(), 500),
                    ("web_fetch".to_string(), 0),
                ]),
                ..Default::default()
            },
            Some(AgentConfig {
                max_tool_result_chars: Some(200),
                ..Default::default()
            }),
        );

        assert_eq!(result_cap(&ctx, "fs_read"), Some(500));
        assert_eq!(result_cap(&ctx, "web_fetch"), None);
        assert_eq!(result_cap(&ctx, "other"), Some(200));
    }

    #[test]
    fn agent_per_tool_cap_overrides_global_per_tool_cap() {
        let ctx = ctx_with_caps(
            AppConfig {
                max_tool_result_chars_by_tool: IndexMap::from([
                    ("fs_read".to_string(), 500),
                    ("fs_grep".to_string(), 600),
                ]),
                ..Default::default()
            },
            Some(AgentConfig {
                max_tool_result_chars_by_tool: Some(IndexMap::from([("fs_read".to_string(), 50)])),
                ..Default::default()
            }),
        );

        assert_eq!(result_cap(&ctx, "fs_read"), Some(50));
        assert_eq!(result_cap(&ctx, "fs_grep"), Some(600));
        assert_eq!(
            result_cap(&ctx, "other"),
            Some(DEFAULT_MAX_TOOL_RESULT_CHARS)
        );
    }

    #[test]
    fn skill_load_result_is_exempt_from_every_cap() {
        let ctx = ctx_with_caps(
            AppConfig {
                max_tool_result_chars: Some(10),
                max_tool_result_chars_by_tool: IndexMap::from([("skill__load".to_string(), 10)]),
                ..Default::default()
            },
            Some(AgentConfig {
                max_tool_result_chars: Some(10),
                max_tool_result_chars_by_tool: Some(IndexMap::from([(
                    "skill__load".to_string(),
                    10,
                )])),
                ..Default::default()
            }),
        );
        let skill = json!({"name": "big", "instructions": "s".repeat(43 * 1024)});
        let results = vec![
            ToolResult::new(call("skill__load", Some("id-1")), skill.clone()),
            ToolResult::new(call("other", Some("id-2")), skill.clone()),
        ];

        let capped = cap_tool_results(&ctx, results);

        assert_eq!(capped[0].output, skill);
        assert!(
            capped[1]
                .output
                .as_str()
                .unwrap()
                .starts_with("[truncated: ")
        );
    }

    fn attachment(source: &str, data: &str) -> ImageAttachment {
        ImageAttachment {
            source: source.into(),
            mime_type: "image/png".into(),
            data: data.into(),
        }
    }

    #[test]
    fn tool_result_without_attachments_serializes_as_before() {
        let result = ToolResult::new(call("t", Some("id-1")), json!("ok"));

        assert_eq!(
            serde_json::to_string(&result).unwrap(),
            r#"{"call":{"name":"t","arguments":{},"id":"id-1"},"output":"ok"}"#
        );
    }

    #[test]
    fn tool_result_from_old_session_yaml_has_no_attachments() {
        let yaml = "call:\n  name: t\n  arguments: {}\n  id: id-1\noutput: ok\n";

        let result: ToolResult = serde_yaml::from_str(yaml).unwrap();

        assert_eq!(result.output, json!("ok"));
        assert!(result.attachments.is_empty());
    }

    #[test]
    fn tool_result_with_attachment_round_trips() {
        let result = ToolResult::new(call("t", Some("id-1")), json!("ok"))
            .with_attachments(vec![attachment("/tmp/a.png", "aGVsbG8=")]);

        let json = serde_json::to_string(&result).unwrap();
        let back: ToolResult = serde_json::from_str(&json).unwrap();

        assert_eq!(back.attachments, result.attachments);
        assert_eq!(back.output, result.output);
    }

    #[test]
    fn truncation_keeps_attachments() {
        let attachments = vec![attachment("/tmp/a.png", &"A".repeat(1_000))];
        let result = ToolResult::new(call("t", Some("id-1")), json!("a long output"))
            .with_attachments(attachments.clone());

        let truncated = result.truncate_to(3, None);

        assert!(
            truncated
                .output
                .as_str()
                .unwrap()
                .starts_with("[truncated: tool output was 13 chars;")
        );
        assert_eq!(truncated.attachments, attachments);
    }

    #[test]
    fn merge_system_channel_keeps_attachments() {
        let attachments = vec![attachment("mcp:server", "aGVsbG8=")];
        let mut result = ToolResult::new(call("t", Some("id-1")), json!("DONE"))
            .with_attachments(attachments.clone());

        merge_system_channel(
            &mut result,
            vec![json!({"escalation_id": "esc_1"})],
            vec![json!({"id": "job_1"})],
            true,
        );

        assert_eq!(result.output["output"], json!("DONE"));
        assert_eq!(result.attachments, attachments);
    }

    /// A saved session keeps what the user sent mid-turn, so `.undo` after
    /// a reload still gives it back; a result without any saves no trace.
    #[test]
    fn a_tool_results_user_fields_survive_a_serde_round_trip() {
        let mut result = ToolResult::new(call("t", Some("id-1")), json!("DONE"))
            .with_attachments(vec![attachment("/tmp/a.png", "aGVsbG8=")]);
        result.user_messages = vec!["see [Image #1]".into()];
        result.user_images = vec!["/tmp/a.png".into()];
        result.user_message_images = vec![vec!["/tmp/a.png".into(), "/tmp/gone.png".into()]];

        let saved = serde_json::to_value(&result).unwrap();
        let loaded: ToolResult = serde_json::from_value(saved).unwrap();

        assert_eq!(loaded.attachments, result.attachments);
        assert_eq!(loaded.user_messages, result.user_messages);
        assert_eq!(loaded.user_images, result.user_images);
        assert_eq!(loaded.user_message_images, result.user_message_images);
        let plain =
            serde_json::to_value(ToolResult::new(call("t", Some("id-1")), json!("DONE"))).unwrap();
        for field in ["user_messages", "user_images", "user_message_images"] {
            assert!(plain.get(field).is_none(), "{plain}");
        }
    }

    /// A user's image is labeled with the `[Image #N]` its line named it
    /// by, skipping an image of the line that was left out.
    #[test]
    fn labeled_attachments_name_the_tool_call_or_the_users_placeholder() {
        let mut result =
            ToolResult::new(call("t", Some("id-1")), json!("DONE")).with_attachments(vec![
                attachment("/tmp/tool.png", "dG9vbA=="),
                attachment("/tmp/b.png", "Yg=="),
                attachment("/tmp/c.png", "Yw=="),
            ]);
        result.user_messages = vec![
            "[Image #1] is gone, see [Image #2]".into(),
            "and [Image #1]".into(),
        ];
        result.user_message_images = vec![
            vec!["/tmp/gone.png".into(), "/tmp/b.png".into()],
            vec!["/tmp/c.png".into()],
        ];
        result.user_images = vec!["/tmp/b.png".into(), "/tmp/c.png".into()];

        let labels: Vec<String> = result
            .labeled_attachments("t")
            .map(|(label, _)| label)
            .collect();

        assert_eq!(
            labels,
            [
                "Image output from tool call t: /tmp/tool.png",
                "Image #2 from the user's message sent mid-turn",
                "Image #1 from the user's message sent mid-turn",
            ]
        );
    }

    #[test]
    fn user_turn_text_is_none_without_user_messages() {
        let result = ToolResult::new(call("t", Some("id-1")), json!("DONE"));
        assert_eq!(result.user_turn_text(), None);
    }

    #[test]
    fn user_turn_text_heads_a_single_message_kept_verbatim() {
        let mut result = ToolResult::new(call("t", Some("id-1")), json!("DONE"));
        result.user_messages = vec!["see [Image #1]\nand stop".into()];

        assert_eq!(
            result.user_turn_text().unwrap(),
            "[The user sent you this message while you were working. Reply to it in text now, \
             before any other tool call. Write the reply as its own text block before the next \
             tool call; your thinking is not shown to the user, so a reply written in thinking \
             never reaches them. Replying does not end your turn: after the reply, carry on \
             with the work. If your next response cannot call tools, use it for the reply \
             only; the work resumes after it.]\nsee [Image #1]\nand stop"
        );
    }

    #[test]
    fn user_turn_text_numbers_several_messages_oldest_first() {
        let mut result = ToolResult::new(call("t", Some("id-1")), json!("DONE"));
        result.user_messages = vec!["first".into(), "second [Image #2]".into()];

        assert_eq!(
            result.user_turn_text().unwrap(),
            "[The user sent you these 2 messages while you were working, oldest first. \
             Reply to them in text now, before any other tool call. Write the reply as \
             its own text block before the next tool call; your thinking is not shown to the \
             user, so a reply written in thinking never reaches them. Replying does not end \
             your turn: after the reply, carry on with the work. If your next response cannot \
             call tools, use it for the reply only; the work resumes after it.]\n\
             Message 1:\nfirst\n\nMessage 2:\nsecond [Image #2]"
        );
    }

    #[test]
    fn user_turn_record_keeps_the_messages_without_the_reply_instruction() {
        let mut result = ToolResult::new(call("t", Some("id-1")), json!("DONE"));
        assert_eq!(result.user_turn_record(), None);

        result.user_messages = vec!["first".into()];
        assert_eq!(
            result.user_turn_record().unwrap(),
            "[Earlier in this turn the user sent this message while you were working.]\nfirst"
        );

        result.user_messages.push("second".into());
        assert_eq!(
            result.user_turn_record().unwrap(),
            "[Earlier in this turn the user sent these 2 messages while you were working, \
             oldest first.]\nMessage 1:\nfirst\n\nMessage 2:\nsecond"
        );
    }

    #[test]
    fn user_turn_text_repeats_unanswered_messages_under_their_own_header() {
        let mut result = ToolResult::new(call("t", Some("id-1")), json!("DONE"));
        result.unanswered_user_messages = vec!["status?".into()];
        assert_eq!(
            result.user_turn_text().unwrap(),
            format!("{UNANSWERED_USER_TURN_HEADER}\nstatus?")
        );

        result.unanswered_user_messages.push("hello?".into());
        assert_eq!(
            result.user_turn_text().unwrap(),
            format!(
                "{}\nMessage 1:\nstatus?\n\nMessage 2:\nhello?",
                unanswered_user_turn_header_plural(2)
            )
        );
    }

    #[test]
    fn user_turn_text_puts_new_messages_before_unanswered_ones() {
        let mut result = ToolResult::new(call("t", Some("id-1")), json!("DONE"));
        result.user_messages = vec!["new".into()];
        result.unanswered_user_messages = vec!["old".into()];

        assert_eq!(
            result.user_turn_text().unwrap(),
            format!("{USER_TURN_HEADER}\nnew\n\n{UNANSWERED_USER_TURN_HEADER}\nold")
        );
        assert_eq!(
            result.user_turn_record().unwrap(),
            "[Earlier in this turn the user sent this message while you were working.]\nnew"
        );
    }

    #[test]
    fn remind_unanswered_copies_into_the_output_only_for_a_model_refusing_a_user_turn() {
        let mut accepting = ToolResult::new(call("t", Some("id-1")), json!("DONE"));
        accepting.remind_unanswered(&["status?".into()], true);
        assert_eq!(
            accepting.unanswered_user_messages,
            vec!["status?".to_string()]
        );
        assert_eq!(accepting.output, json!("DONE"));

        let mut refusing = ToolResult::new(call("t", Some("id-1")), json!("DONE"));
        refusing.remind_unanswered(&["status?".into()], false);
        assert_eq!(
            refusing.output,
            json!({
                "output": "DONE",
                "unanswered_user_messages": ["status?"],
                "unanswered_instruction": UNANSWERED_USER_TURN_HEADER,
            })
        );
    }

    #[test]
    fn a_forced_reply_and_unanswered_messages_survive_a_yaml_round_trip() {
        let mut result = ToolResult::new(call("t", Some("id-1")), json!("DONE"));
        result.user_messages = vec!["status?".into()];
        result.forced_reply = Some("Working on it.".into());
        result.unanswered_user_messages = vec!["earlier".into()];

        let yaml = serde_yaml::to_string(&result).unwrap();
        let loaded: ToolResult = serde_yaml::from_str(&yaml).unwrap();

        assert_eq!(loaded.forced_reply.as_deref(), Some("Working on it."));
        assert_eq!(loaded.unanswered_user_messages, vec!["earlier".to_string()]);
        let plain =
            serde_json::to_value(ToolResult::new(call("t", Some("id-1")), json!("DONE"))).unwrap();
        for field in ["forced_reply", "unanswered_user_messages"] {
            assert!(plain.get(field).is_none(), "{plain}");
        }
        let old: ToolResult =
            serde_yaml::from_str("call:\n  name: t\n  arguments: {}\n  id: id-1\noutput: ok\n")
                .unwrap();
        assert!(old.forced_reply.is_none());
        assert!(old.unanswered_user_messages.is_empty());
    }

    #[test]
    fn image_attachment_from_prepared_builds_data_url() {
        let prepared = PreparedImage {
            mime_type: "image/jpeg".into(),
            base64_data: "/9j/4AAQ".into(),
            width: 1,
            height: 1,
            original_size: None,
        };

        let attachment = ImageAttachment::from_prepared("/tmp/photo.jpg", &prepared);

        assert_eq!(attachment.source, "/tmp/photo.jpg");
        assert_eq!(attachment.mime_type, "image/jpeg");
        assert_eq!(attachment.data, "/9j/4AAQ");
        assert_eq!(attachment.to_data_url(), "data:image/jpeg;base64,/9j/4AAQ");
    }

    #[test]
    fn eval_routes_agent_prefix_to_supervisor_handler() {
        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        ctx.tool_scope.functions.append_supervisor_functions();

        let out =
            run_async(call_with_args("agent__check", json!({"id": "x"})).eval(&mut ctx)).unwrap();

        let err = out["tool_call_error"].as_str().unwrap();
        assert!(err.starts_with("Agent tool failed"), "{err}");
        assert!(err.contains("No supervisor active"), "{err}");
    }

    #[test]
    fn eval_routes_todo_prefix_to_todo_handler() {
        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        ctx.tool_scope.functions.append_todo_functions();

        let out = run_async(call_with_args("todo__list", json!({})).eval(&mut ctx)).unwrap();

        let err = out["tool_call_error"].as_str().unwrap();
        assert!(err.starts_with("Todo tool failed"), "{err}");
        assert!(err.contains("Auto-continue is not enabled"), "{err}");
    }

    fn undescribed_declaration(name: &str) -> FunctionDeclaration {
        FunctionDeclaration {
            name: name.to_string(),
            description: String::new(),
            parameters: JsonSchema::default(),
            agent: false,
        }
    }

    /// A user-declared `mesh__` name is swept with the built-in mesh tools; names that
    /// only look like one are not.
    #[test]
    fn mesh_function_sweeps_take_any_mesh_prefixed_declaration() {
        let mut f = Functions::default();
        f.append_declaration(undescribed_declaration("meshy__x"));
        f.append_declaration(undescribed_declaration("Mesh__x"));
        assert!(!f.has_mesh_functions());

        f.append_declaration(undescribed_declaration("mesh__other"));
        assert!(f.has_mesh_functions());

        f.remove_mesh_functions();
        assert!(!f.contains("mesh__other"));
        assert!(f.contains("meshy__x"));
        assert!(f.contains("Mesh__x"));
        assert!(!f.has_mesh_functions());
    }

    #[test]
    fn eval_routes_a_user_declared_mesh_prefixed_tool_to_the_mesh_handler() {
        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        ctx.tool_scope
            .functions
            .append_declaration(undescribed_declaration("mesh__other"));

        let out = run_async(call_with_args("mesh__other", json!({})).eval(&mut ctx)).unwrap();

        assert_eq!(
            out,
            json!({
                "status": "error",
                "message": "The mesh is not on in this session. Run `.mesh on` in the REPL (it is session-scoped; config.yaml is not changed).",
            })
        );
    }

    #[test]
    fn todo_pause_sets_and_clears_pause_flag() {
        let app = AppState {
            config: Arc::new(AppConfig {
                auto_continue: true,
                ..Default::default()
            }),
            ..AppState::test_default()
        };
        let mut ctx = RequestContext::new(Arc::new(app), WorkingMode::Cmd);
        ctx.tool_scope.functions.append_todo_functions();
        // Pausing requires an active session (there is no cross-turn history
        // to resume from otherwise), so give the ctx one.
        ctx.session = Some(Session::default());

        // A blank reason is rejected and does not pause.
        let out = run_async(call_with_args("todo__pause", json!({"reason": "   "})).eval(&mut ctx))
            .unwrap();
        assert_eq!(out["error"], "reason is required");
        assert!(ctx.todo().paused().is_none());

        // A real reason pauses auto-continue, preserving the todo list.
        run_async(call_with_args("todo__init", json!({"goal": "ship"})).eval(&mut ctx)).unwrap();
        run_async(call_with_args("todo__add", json!({"task": "deploy"})).eval(&mut ctx)).unwrap();
        let out = run_async(
            call_with_args("todo__pause", json!({"reason": "need prod API key"})).eval(&mut ctx),
        )
        .unwrap();
        assert_eq!(out["status"], "ok");
        assert_eq!(ctx.todo().paused(), Some("need prod API key"));
        assert!(ctx.todo().list().has_incomplete());

        // The next real user message lifts the pause.
        ctx.edit_todos(|t| t.resume());
        assert!(ctx.todo().paused().is_none());

        // Re-initializing or clearing the list also lifts a stale pause.
        ctx.edit_todos(|t| t.pause("stale"));
        run_async(call_with_args("todo__init", json!({"goal": "new"})).eval(&mut ctx)).unwrap();
        assert!(ctx.todo().paused().is_none());
        ctx.edit_todos(|t| t.pause("stale again"));
        run_async(call_with_args("todo__clear", json!({"reason": "task dropped"})).eval(&mut ctx))
            .unwrap();
        assert!(ctx.todo().paused().is_none());
    }

    /// Subagents are driven to completion autonomously: their turn boundary
    /// has no interactive user, and user__* escalations work mid-turn, so
    /// pausing is never the right move for a child. The handler must reject
    /// the call, leave the pause flag unset, and redirect to escalation.
    #[test]
    fn todo_pause_is_rejected_for_subagents() {
        let app = AppState {
            config: Arc::new(AppConfig {
                auto_continue: true,
                ..Default::default()
            }),
            ..AppState::test_default()
        };
        let mut ctx = RequestContext::new(Arc::new(app), WorkingMode::Cmd);
        ctx.tool_scope.functions.append_todo_functions();
        // session is deliberately None: the subagent reject must win over the session reject.
        ctx.self_agent_id = Some("agent_sisyphus_abc123".to_string());

        let out = run_async(
            call_with_args("todo__pause", json!({"reason": "need user input"})).eval(&mut ctx),
        )
        .unwrap();

        let err = out["error"].as_str().unwrap();
        assert!(err.contains("unavailable to subagents"), "{err}");
        assert!(err.contains("user__"), "{err}");
        assert!(ctx.todo().paused().is_none());
    }

    #[test]
    fn eval_routes_memory_prefix_to_memory_handler() {
        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        ctx.tool_scope.functions.append_memory_functions();

        let out = run_async(call_with_args("memory__read", json!({})).eval(&mut ctx)).unwrap();

        let err = out["tool_call_error"].as_str().unwrap();
        assert!(err.starts_with("Memory tool failed"), "{err}");
        assert!(
            err.contains("name is required") || err.contains("Memory tools are disabled"),
            "expected a memory-handler-owned error regardless of host memory files: {err}"
        );
    }

    #[test]
    fn eval_routes_skill_prefix_to_skill_handler() {
        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        ctx.tool_scope.functions.append_skill_functions();

        let out = run_async(call_with_args("skill__load", json!({})).eval(&mut ctx)).unwrap();

        assert_eq!(out["error"], "name is required");
    }

    #[test]
    #[serial]
    fn eval_routes_user_prefix_to_user_handler() {
        let _mode = user_interaction::HeadlessModeGuard::set(false, false);
        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        ctx.tool_scope.functions.append_user_interaction_functions();

        let out = run_async(call_with_args("user__confirm", json!({})).eval(&mut ctx)).unwrap();

        let err = out["tool_call_error"].as_str().unwrap();
        assert!(err.starts_with("User interaction failed"), "{err}");
        assert!(err.contains("'question' is required"), "{err}");
    }

    #[test]
    fn eval_routes_rag_prefix_to_rag_handler() {
        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        ctx.tool_scope.functions.append_rag_query_functions();

        let out =
            run_async(call_with_args("rag__query", json!({"query": "x"})).eval(&mut ctx)).unwrap();

        let err = out["tool_call_error"].as_str().unwrap();
        assert!(err.starts_with("RAG query failed"), "{err}");
        assert!(err.contains("No RAG is attached"), "{err}");
    }

    #[test]
    fn eval_unknown_name_errors_with_unexpected_call() {
        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);

        let err = run_async(call_with_args("nope", json!({})).eval(&mut ctx)).unwrap_err();

        assert!(err.to_string().contains("Unexpected call"), "{err}");
    }

    #[test]
    fn eval_mcp_empty_runtime_returns_distinct_error_per_prefix() {
        let ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        let cases = [
            (
                "mcp_invoke_ghost",
                json!({"tool": "t"}),
                "MCP tool invocation failed",
            ),
            (
                "mcp_search_ghost",
                json!({"query": "q"}),
                "MCP search failed",
            ),
            (
                "mcp_describe_ghost",
                json!({"tool": "t"}),
                "MCP describe failed",
            ),
            (
                "mcp_read_ghost",
                json!({"uri": "file:///x"}),
                "MCP read failed",
            ),
            (
                "mcp_prompt_ghost",
                json!({"prompt": "p"}),
                "MCP prompt failed",
            ),
        ];

        for (name, args, expected) in cases {
            let out = run_async(call_with_args(name, args).eval_mcp(&ctx)).unwrap();
            let err = out["tool_call_error"].as_str().unwrap();
            assert!(err.starts_with(expected), "{name}: {err}");
        }
    }

    fn tool_hooks_map(marker: &str) -> hooks::HooksMap {
        ["tool.started", "tool.completed", "tool.failed"]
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

    fn ctx_with_tool_hooks(marker: &str, update: impl FnOnce(&mut AppConfig)) -> RequestContext {
        let mut app = AppState::test_default();
        let mut config = AppConfig {
            hooks: tool_hooks_map(marker),
            ..Default::default()
        };
        update(&mut config);
        app.config = Arc::new(config);
        RequestContext::new(Arc::new(app), WorkingMode::Cmd)
    }

    fn tool_captures(marker: &str) -> Vec<hooks::test_sink::Capture> {
        hooks::test_sink::snapshot()
            .into_iter()
            .filter(|capture| capture.hook_name == marker)
            .collect()
    }

    #[test]
    #[serial]
    fn eval_fires_started_and_completed_for_builtin_tools() {
        use crate::hooks::HookEvent;
        let marker = "tool-hooks-builtin-ok-x7x";
        let mut ctx = ctx_with_tool_hooks(marker, |config| {
            config.function_calling_support = true;
            config.auto_continue = true;
        });
        ctx.tool_scope.functions.append_todo_functions();
        let _guard = hooks::test_sink::install();

        let output =
            run_async(call_with_args("todo__init", json!({"goal": "g"})).eval(&mut ctx)).unwrap();

        assert_eq!(output["status"], "ok");
        let captures = tool_captures(marker);
        assert_eq!(captures.len(), 2, "{captures:?}");
        assert_eq!(captures[0].event, HookEvent::ToolStarted);
        assert_eq!(
            captures[0].envs.get("COYOTE_TOOL_NAME").map(String::as_str),
            Some("todo__init")
        );
        assert_eq!(
            captures[0]
                .envs
                .get("COYOTE_TOOL_CALL_ID")
                .map(String::as_str),
            Some("id1")
        );
        assert_eq!(captures[0].payload.as_deref(), Some(r#"{"goal":"g"}"#));
        assert_eq!(captures[0].cwd, paths::config_dir());
        assert_eq!(captures[1].event, HookEvent::ToolCompleted);
        assert_eq!(
            captures[1]
                .envs
                .get("COYOTE_TOOL_CALL_ID")
                .map(String::as_str),
            Some("id1")
        );
        assert!(captures[1].envs.contains_key("COYOTE_TOOL_DURATION_MS"));
        assert_eq!(captures[1].payload.as_deref(), Some(r#"{"goal":"g"}"#));
    }

    #[test]
    #[serial]
    fn eval_fires_tool_hooks_with_empty_call_id_when_the_call_has_no_id() {
        use crate::hooks::HookEvent;
        let marker = "tool-hooks-no-id-x7x";
        let mut ctx = ctx_with_tool_hooks(marker, |config| {
            config.function_calling_support = true;
            config.auto_continue = true;
        });
        ctx.tool_scope.functions.append_todo_functions();
        let _guard = hooks::test_sink::install();

        let output = run_async(call("todo__init", None).eval(&mut ctx)).unwrap();

        assert_eq!(output["status"], "ok");
        let captures = tool_captures(marker);
        assert_eq!(captures.len(), 2, "{captures:?}");
        assert_eq!(captures[0].event, HookEvent::ToolStarted);
        assert_eq!(
            captures[0]
                .envs
                .get("COYOTE_TOOL_CALL_ID")
                .map(String::as_str),
            Some("")
        );
        assert_eq!(captures[1].event, HookEvent::ToolCompleted);
        assert_eq!(
            captures[1]
                .envs
                .get("COYOTE_TOOL_CALL_ID")
                .map(String::as_str),
            Some("")
        );
    }

    #[test]
    #[serial]
    fn eval_fires_started_and_completed_for_mcp_meta_tools() {
        use crate::hooks::HookEvent;
        let marker = "tool-hooks-mcp-ok-x7x";
        run_async(async {
            let mut result = CallToolResult::success(vec![ContentBlock::text("hi")]);
            result.structured_content = Some(json!({"ok": true}));
            let fixture = FixtureServer {
                tool_result: Some(result),
                ..Default::default()
            };
            let (runtime, _server) = fixture_runtime(fixture).await;
            let mut ctx = ctx_with_tool_hooks(marker, |_| {});
            ctx.tool_scope.mcp_runtime = runtime;
            ctx.tool_scope
                .functions
                .append_mcp_meta_functions(vec![tools_only("fixture")]);
            let _guard = hooks::test_sink::install();

            let output = call_with_args("mcp_invoke_fixture", json!({"tool": "dup"}))
                .eval(&mut ctx)
                .await
                .unwrap();

            assert_eq!(output["isError"], false);
            let captures = tool_captures(marker);
            assert_eq!(captures.len(), 2, "{captures:?}");
            assert_eq!(captures[0].event, HookEvent::ToolStarted);
            assert_eq!(
                captures[0].envs.get("COYOTE_TOOL_NAME").map(String::as_str),
                Some("mcp_invoke_fixture")
            );
            assert_eq!(
                captures[0]
                    .envs
                    .get("COYOTE_TOOL_CALL_ID")
                    .map(String::as_str),
                Some("id1")
            );
            assert_eq!(captures[0].payload.as_deref(), Some(r#"{"tool":"dup"}"#));
            assert_eq!(captures[1].event, HookEvent::ToolCompleted);
        });
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn eval_fires_started_and_completed_for_external_command_tools() {
        use crate::hooks::HookEvent;
        let marker = "tool-hooks-external-ok-x7x";
        let mut ctx = ctx_with_tool_hooks(marker, |_| {});
        ctx.tool_scope
            .functions
            .append_declaration(FunctionDeclaration {
                name: "echo".to_string(),
                description: String::new(),
                parameters: JsonSchema::default(),
                agent: false,
            });
        let _guard = hooks::test_sink::install();

        let output = run_async(call_with_args("echo", json!({"x": 1})).eval(&mut ctx)).unwrap();

        assert_eq!(output, Value::Null);
        let captures = tool_captures(marker);
        assert_eq!(captures.len(), 2, "{captures:?}");
        assert_eq!(captures[0].event, HookEvent::ToolStarted);
        assert_eq!(
            captures[0].envs.get("COYOTE_TOOL_NAME").map(String::as_str),
            Some("echo")
        );
        assert_eq!(
            captures[0]
                .envs
                .get("COYOTE_TOOL_CALL_ID")
                .map(String::as_str),
            Some("id1")
        );
        assert_eq!(captures[1].event, HookEvent::ToolCompleted);
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn eval_publishes_tool_narration_for_external_command_tools() {
        let recording = crate::events::RecordingSink::install();
        let mut ctx = ctx_with_tool_hooks("tool-narration-x7x", |_| {});
        ctx.ui = Arc::new(SilentSink);
        ctx.tool_scope
            .functions
            .append_declaration(FunctionDeclaration {
                name: "echo".to_string(),
                description: String::new(),
                parameters: JsonSchema::default(),
                agent: false,
            });

        run_async(call_with_args("echo", json!({"x": "narration-probe-x7x"})).eval(&mut ctx))
            .unwrap();

        let narrations: Vec<Event> = recording
            .drain()
            .into_iter()
            .filter(|event| {
                matches!(event, Event::ToolNarration { line, .. } if line.contains("narration-probe-x7x"))
            })
            .collect();
        assert_eq!(narrations.len(), 1, "{narrations:?}");
        let Event::ToolNarration {
            call_id,
            name,
            args,
            line,
            origin,
        } = &narrations[0]
        else {
            unreachable!("filtered to narrations");
        };
        assert_eq!(call_id, "id1");
        assert!(line.contains("echo"), "{line:?}");
        assert!(!line.contains('\x1b'), "{line:?}");
        assert_eq!(*line, plain_call_log(name, args));
        assert_eq!(
            args.last().map(String::as_str),
            Some(r#"{"x":"narration-probe-x7x"}"#)
        );
        assert_eq!(*origin, Origin::detached());
    }

    // A child agent's tool call still announces itself on the bus, while the
    // terminal sink keeps fd 1 silent for it. The capture lock is held on
    // this thread, so the call runs on a helper thread: a regression that
    // echoed at depth 1 would block the pump on `io::stdout()` and show up
    // here as a timeout instead of a deadlock.
    #[cfg(unix)]
    #[test]
    #[serial]
    fn eval_at_depth_one_publishes_narration_but_keeps_fd_one_silent() {
        let recording = crate::events::RecordingSink::install();
        let mut ctx = ctx_with_tool_hooks("tool-narration-depth-one-x7x", |_| {});
        ctx.current_depth = 1;
        ctx.ui = Arc::new(StdoutSink::default());
        ctx.tool_scope
            .functions
            .append_declaration(FunctionDeclaration {
                name: "echo".to_string(),
                description: String::new(),
                parameters: JsonSchema::default(),
                agent: false,
            });

        let (saved, mut reader) = crate::testing::capture_stdout();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let result = run_async(
                call_with_args("echo", json!({"x": "depth-one-narration-x7x"})).eval(&mut ctx),
            );
            let _ = tx.send(result);
        });
        let result = match rx.recv_timeout(Duration::from_secs(10)) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                drop(saved);
                panic!(
                    "depth-1 tool output reached io::stdout(): the pump thread blocked on the capture lock"
                );
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                drop(saved);
                panic!("the helper thread panicked before reporting");
            }
        };
        drop(saved);
        let out = crate::testing::read_all(&mut reader);
        assert!(!out.contains("depth-one-narration-x7x"), "{out:?}");
        crate::testing::write_fd1(out.as_bytes());

        assert_eq!(result.unwrap(), Value::Null);
        let narrations: Vec<(String, String)> = recording
            .drain()
            .into_iter()
            .filter_map(|event| match event {
                Event::ToolNarration {
                    call_id,
                    line,
                    origin,
                    ..
                } if line.contains("depth-one-narration-x7x") => {
                    assert_eq!(origin.depth, 1);
                    Some((call_id, line))
                }
                _ => None,
            })
            .collect();
        assert_eq!(narrations.len(), 1, "{narrations:?}");
        assert_eq!(narrations[0].0, "id1");
        assert!(!narrations[0].1.contains('\x1b'), "{:?}", narrations[0].1);
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn eval_fires_failed_for_external_command_nonzero_exit() {
        use crate::hooks::HookEvent;
        let marker = "tool-hooks-external-fail-x7x";
        let mut ctx = ctx_with_tool_hooks(marker, |_| {});
        ctx.tool_scope
            .functions
            .append_declaration(FunctionDeclaration {
                name: "false".to_string(),
                description: String::new(),
                parameters: JsonSchema::default(),
                agent: false,
            });
        let _guard = hooks::test_sink::install();

        let output = run_async(call_with_args("false", json!({})).eval(&mut ctx)).unwrap();

        assert!(output["tool_call_error"].is_string());
        let captures = tool_captures(marker);
        assert_eq!(captures.len(), 2, "{captures:?}");
        assert_eq!(captures[0].event, HookEvent::ToolStarted);
        assert_eq!(captures[1].event, HookEvent::ToolFailed);
        assert_eq!(
            captures[1]
                .envs
                .get("COYOTE_TOOL_CALL_ID")
                .map(String::as_str),
            Some("id1")
        );
        assert!(
            captures[1]
                .envs
                .get("COYOTE_TOOL_ERROR")
                .unwrap()
                .contains("exited with code 1")
        );
        assert!(!captures[1].envs.contains_key("COYOTE_TOOL_DURATION_MS"));
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn eval_logs_error_tag_for_nonzero_exit_returned_as_ok() {
        crate::testing::install_log_collector();
        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        ctx.tool_scope
            .functions
            .append_declaration(FunctionDeclaration {
                name: "false".to_string(),
                description: String::new(),
                parameters: JsonSchema::default(),
                agent: false,
            });

        let output = run_async(call_with_args("false", json!({})).eval(&mut ctx)).unwrap();

        assert!(output["tool_call_error"].is_string());
        let finished: Vec<String> = crate::testing::info_snapshot()
            .into_iter()
            .filter(|m| m.starts_with("Tool call 'false' finished in"))
            .collect();
        assert!(!finished.is_empty());
        assert!(
            finished.iter().all(|m| m.ends_with("(error)")),
            "{finished:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn eval_logs_ok_tag_and_process_lifecycle_for_successful_tool() {
        crate::testing::install_log_collector();
        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        ctx.tool_scope
            .functions
            .append_declaration(FunctionDeclaration {
                name: "true".to_string(),
                description: String::new(),
                parameters: JsonSchema::default(),
                agent: false,
            });

        let output = run_async(call_with_args("true", json!({})).eval(&mut ctx)).unwrap();

        assert_eq!(output, Value::Null);
        let infos = crate::testing::info_snapshot();
        assert!(infos.iter().any(|m| m == "Tool call 'true' started"));
        let finished: Vec<&String> = infos
            .iter()
            .filter(|m| m.starts_with("Tool call 'true' finished in"))
            .collect();
        assert!(!finished.is_empty());
        assert!(finished.iter().all(|m| m.ends_with("(ok)")), "{finished:?}");
        let debugs = crate::testing::debug_snapshot();
        assert!(
            debugs
                .iter()
                .any(|m| m.starts_with("Spawned tool process 'true' pid ")),
            "{debugs:?}"
        );
        assert!(
            debugs
                .iter()
                .any(|m| m.starts_with("Tool process 'true' exited with exit status: 0 after ")),
            "{debugs:?}"
        );
    }

    #[test]
    #[serial]
    fn eval_fires_failed_on_error_shaped_output_with_identical_result() {
        use crate::hooks::HookEvent;
        let marker = "tool-hooks-error-shape-x7x";
        // Default config leaves todo tools disabled, so the handler bails
        // and eval shapes the failure as a `tool_call_error` output.
        let mut hooked = ctx_with_tool_hooks(marker, |_| {});
        hooked.tool_scope.functions.append_todo_functions();
        let mut plain = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        plain.tool_scope.functions.append_todo_functions();
        let call = call_with_args("todo__done", json!({}));
        let _guard = hooks::test_sink::install();

        let hooked_output = run_async(call.eval(&mut hooked)).unwrap();
        let plain_output = run_async(call.eval(&mut plain)).unwrap();

        assert_eq!(
            hooked_output.to_string(),
            plain_output.to_string(),
            "hooks must not change the tool result"
        );
        let error = hooked_output["tool_call_error"].as_str().unwrap();
        assert!(error.starts_with("Todo tool failed:"), "{error}");
        let captures = tool_captures(marker);
        assert_eq!(captures.len(), 2, "{captures:?}");
        assert_eq!(captures[0].event, HookEvent::ToolStarted);
        assert_eq!(captures[1].event, HookEvent::ToolFailed);
        assert_eq!(
            captures[1]
                .envs
                .get("COYOTE_TOOL_ERROR")
                .map(String::as_str),
            Some(error)
        );
    }

    #[test]
    #[serial]
    fn eval_fires_hooks_with_exact_user_prefixed_tool_name() {
        use crate::hooks::HookEvent;
        let marker = "tool-hooks-user-x7x";
        let mut ctx = ctx_with_tool_hooks(marker, |_| {});
        ctx.tool_scope.functions.append_user_interaction_functions();
        let _guard = hooks::test_sink::install();

        let output = run_async(call_with_args("user__confirm", json!({})).eval(&mut ctx)).unwrap();

        // Without a question the user handler errors before prompting, so the
        // error-shaped output must fire started + failed with the exact name.
        let error = output["tool_call_error"].as_str().unwrap();
        assert!(error.starts_with("User interaction failed"), "{error}");
        let captures = tool_captures(marker);
        assert_eq!(captures.len(), 2, "{captures:?}");
        assert_eq!(captures[0].event, HookEvent::ToolStarted);
        assert_eq!(
            captures[0].envs.get("COYOTE_TOOL_NAME").map(String::as_str),
            Some("user__confirm")
        );
        assert_eq!(captures[1].event, HookEvent::ToolFailed);
        assert_eq!(
            captures[1].envs.get("COYOTE_TOOL_NAME").map(String::as_str),
            Some("user__confirm")
        );
        assert_eq!(
            captures[1]
                .envs
                .get("COYOTE_TOOL_ERROR")
                .map(String::as_str),
            Some(error)
        );
    }

    #[test]
    #[serial]
    fn eval_err_fires_failed_without_started_and_identical_error() {
        use crate::hooks::HookEvent;
        let marker = "tool-hooks-eval-err-x7x";
        let mut hooked = ctx_with_tool_hooks(marker, |_| {});
        let mut plain = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        let call = call_with_args("nonexistent_tool", json!({}));
        let _guard = hooks::test_sink::install();

        let hooked_err = run_async(call.eval(&mut hooked)).unwrap_err();
        let plain_err = run_async(call.eval(&mut plain)).unwrap_err();

        assert_eq!(
            hooked_err.to_string(),
            plain_err.to_string(),
            "hooks must not change the error"
        );
        let captures = tool_captures(marker);
        assert_eq!(captures.len(), 1, "{captures:?}");
        assert_eq!(captures[0].event, HookEvent::ToolFailed);
        assert_eq!(
            captures[0].envs.get("COYOTE_TOOL_NAME").map(String::as_str),
            Some("nonexistent_tool")
        );
        assert_eq!(
            captures[0]
                .envs
                .get("COYOTE_TOOL_CALL_ID")
                .map(String::as_str),
            Some("id1")
        );
        assert!(
            captures[0]
                .envs
                .get("COYOTE_TOOL_ERROR")
                .unwrap()
                .contains("Unexpected call")
        );
        assert!(captures[0].payload.is_none());
    }

    /// A tool task that ends without a result is named for how it ended:
    /// a panic keeps its message, a cancel is not called a panic.
    #[test]
    fn a_tool_task_that_did_not_finish_says_whether_it_panicked_or_was_cancelled() {
        run_async(async {
            let cancelled = tokio::spawn(std::future::pending::<()>());
            cancelled.abort();
            let err = cancelled.await.unwrap_err();
            assert_eq!(
                tool_task_failure(err).to_string(),
                "tool task was cancelled"
            );

            let panicked = tokio::spawn(async { panic!("tool boom x7x") });
            let err = panicked.await.unwrap_err();
            let message = tool_task_failure(err).to_string();
            assert!(
                message.starts_with("tool task panicked: ") && message.contains("tool boom x7x"),
                "{message}"
            );
        });
    }
}
