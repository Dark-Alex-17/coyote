use crate::client::{Message, MessageContent, MessageRole, Model, ModelData, TokenUsage};
use crate::config::agent::AgentConfig;
use crate::config::child_sessions::{self, ChildSessionRoot, RootFile};
use crate::config::mcp_factory::McpFactory;
use crate::config::notices::NoticeChange;
use crate::config::rag_cache::RagCache;
use crate::config::request_context::compression::SummaryUnit;
use crate::config::request_context::roles_model::system_prompt_share_warning;
use crate::config::request_context::{
    Delegate, RequestContext, SYSTEM_PROMPT_SHARE_WARNINGS_PRINTED, plan_summarization_chunks,
    system_prompt_share_warning_already_fired,
};
use crate::config::session::{Session, SessionScope, SystemPromptSplit};
use crate::config::tool_scope::McpRuntime;
use crate::config::tool_scope::test_fixtures::{FixtureServer, fixture_runtime};
use crate::config::{
    Agent, AppConfig, AppState, ChatText, Input, MacroSource, MacroState, ResolvedMacro, Role,
    RoleLike, StubSpawnsGuard, WorkingMode, ensure_parent_exists, paths,
};
use crate::events::Event;
use crate::function::jobs::RingBuf;
use crate::function::memory::MEMORY_FUNCTION_PREFIX;
use crate::function::mesh::MESH_FUNCTION_PREFIX;
use crate::function::rag_query::RAG_FUNCTION_PREFIX;
use crate::function::{FunctionDeclaration, Functions, ToolCall, ToolResult, skill};
use crate::hooks::{HookDef, HooksMap, test_sink};
use crate::mcp::{
    ConnectedServer, McpServer, McpServerFeatures, McpServersConfig, McpTransportType,
};
use crate::rag::Rag;
use crate::supervisor::{JobHandle, JobResult, JobState, JobStatus};
use crate::testing::{EnvVarGuard, TestConfigDirGuard};
use crate::utils::process::ProcessStamp;
use crate::utils::{self, temp_file};
use crate::vault::Vault;
use anyhow::Result;
use indexmap::IndexMap;
use rmcp::RoleServer;
use rmcp::service::RunningService;
use serde_json::json;
use std::collections::BTreeSet;
use std::fs::{create_dir_all, read_dir, write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use std::{env, mem};
use uuid::Uuid;

/// The shared config dir guard with the `helper` fixture agent's
/// `HELPER_DATA_DIR` override cleared too, so that agent's Global-scope
/// writes cannot escape into the developer's real sessions dir either.
pub(crate) struct HelperConfigDirGuard {
    config: TestConfigDirGuard,
    _helper_data_env: EnvVarGuard,
}

impl HelperConfigDirGuard {
    pub(crate) fn new() -> Self {
        Self {
            config: TestConfigDirGuard::new("request-context-tests"),
            _helper_data_env: EnvVarGuard::unset(helper_data_dir_env()),
        }
    }
}

impl std::ops::Deref for HelperConfigDirGuard {
    type Target = TestConfigDirGuard;

    fn deref(&self) -> &TestConfigDirGuard {
        &self.config
    }
}

pub(super) fn helper_data_dir_env() -> String {
    format!("{}_DATA_DIR", utils::normalize_env_name("helper"))
}

pub(super) fn default_app_state() -> Arc<AppState> {
    Arc::new(AppState::test_default())
}

pub(crate) fn create_test_ctx() -> RequestContext {
    RequestContext::new(default_app_state(), WorkingMode::Cmd)
}

pub(super) fn priced_model() -> Model {
    let mut data = ModelData::new("test");
    data.input_price = Some(10.0);
    data.output_price = Some(100.0);
    data.cache_read_price = Some(1.0);
    data.cache_write_price = Some(20.0);
    Model::from_config("provider", &[data]).remove(0)
}

pub(super) fn ledger_lines(guard: &TestConfigDirGuard) -> Vec<serde_json::Value> {
    let files: Vec<PathBuf> = std::fs::read_dir(guard.cache_root().join("usage"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(files.len(), 1, "{files:?}");
    std::fs::read_to_string(&files[0])
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// 100 input tokens at $10/1M plus 10 output tokens at $100/1M on
/// `priced_model`: $0.002 a call.
pub(super) fn usage_call(cache_read: u64) -> TokenUsage {
    TokenUsage {
        input_tokens: Some(100),
        output_tokens: Some(10),
        cache_read_input_tokens: Some(cache_read),
        ..Default::default()
    }
}

pub(super) fn todo_updates_bearing(
    recording: &crate::events::RecordingSink,
    desc: &str,
) -> Vec<Vec<crate::config::todo::TodoItem>> {
    recording
        .drain()
        .into_iter()
        .filter_map(|event| match event {
            Event::TodoUpdated { list } if list.todos.iter().any(|item| item.desc == desc) => {
                Some(list.todos)
            }
            _ => None,
        })
        .collect()
}

pub(super) fn test_decl(name: &str) -> FunctionDeclaration {
    FunctionDeclaration {
        name: name.to_string(),
        description: String::new(),
        parameters: Default::default(),
        agent: false,
    }
}

pub(super) fn tools_only_features(name: &str) -> McpServerFeatures {
    McpServerFeatures {
        name: name.to_string(),
        tools: true,
        resources: false,
        prompts: false,
    }
}

pub(super) fn windowed_model(max_input_tokens: usize) -> Model {
    let mut data = ModelData::new("test-window");
    data.max_input_tokens = Some(max_input_tokens);
    Model::from_config("openai", &[data]).remove(0)
}

pub(super) fn text_message(role: MessageRole, text: &str) -> Message {
    Message::new(role, MessageContent::Text(text.to_string()))
}

pub(super) fn tool_results(ids: std::ops::Range<usize>, output_chars: usize) -> Vec<ToolResult> {
    ids.map(|i| {
        ToolResult::new(
            ToolCall::new("t".into(), json!({}), Some(format!("id-{i}"))),
            json!("x".repeat(output_chars)),
        )
    })
    .collect()
}

/// `plan_summarization_chunks` without the first-message tags, for tests
/// that only care how units are grouped.
pub(super) fn slice_summarization_chunks<'a>(
    model: &Model,
    messages: &'a [Message],
    budget: usize,
) -> Vec<Vec<SummaryUnit<'a>>> {
    plan_summarization_chunks(model, messages, budget)
        .into_iter()
        .map(|(_, units)| units)
        .collect()
}

/// The error a provider returns for a request past its window, as it
/// reaches `compress_session_impl` through the client layer.
pub(super) fn prompt_too_long_error() -> anyhow::Error {
    crate::client::catch_error(
        &json!({"error": {
            "type": "invalid_request_error",
            "message": "prompt is too long: 1018552 tokens > 1000000 maximum",
        }}),
        400,
    )
    .unwrap_err()
    .context("Failed to call chat-completions api")
}

/// A context whose session holds `exchanges` user/assistant pairs of
/// ~`chars`-character text each, on a 2_000-token model (1_200-token
/// chunk budget).
pub(super) fn ctx_with_text_exchanges(exchanges: usize, chars: usize) -> RequestContext {
    let mut ctx = RequestContext::new(default_app_state(), WorkingMode::Cmd);
    let mut session = Session::default();
    session.set_model(windowed_model(2_000));
    ctx.session = Some(session);
    for i in 0..exchanges {
        let text = format!("msg-{i} {}", "u".repeat(chars));
        let input = Input::from_str(&ctx, &text, Some(Role::new("", ""))).unwrap();
        ctx.session
            .as_mut()
            .unwrap()
            .add_message(&input, &format!("reply-{i} {}", "a".repeat(chars)))
            .unwrap();
    }
    ctx
}

/// Runs the fold with `fetch` answering every request, returning the
/// requests the fold made in order.
pub(super) fn fold_requests(
    ctx: &mut RequestContext,
    fetch: impl Fn(&[String]) -> Result<()>,
) -> Result<Vec<String>> {
    let requests = std::cell::RefCell::new(Vec::new());
    let requests_ref = &requests;
    let fetch_ref = &fetch;
    let outcome = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(
            ctx.compress_session_impl(Some(0), move |input: Input| async move {
                input.prepare_completion_data(input.role().model(), false)?;
                let mut requests = requests_ref.borrow_mut();
                requests.push(input.text());
                fetch_ref(&requests)?;
                Ok(ChatText::text_only(format!(
                    "folded-summary-{}",
                    requests.len()
                )))
            }),
        );
    outcome.map(|()| requests.into_inner())
}

/// `None` runs without an agent.
pub(super) fn skill_mcp_ctx(agent_servers: Option<&[&str]>) -> (RequestContext, Option<String>) {
    write_grants_mcp_skill();

    let mut ctx = create_test_ctx();
    ctx.model = fc_model("agent-model");
    let app = ctx.app.config.clone();
    let agent_name = agent_servers.map(|servers| {
        let agent_name = unique_name("test_skill_mcp_agent");
        let agent_dir = paths::agent_data_dir(&agent_name);
        create_dir_all(&agent_dir).unwrap();
        let mcp_servers: String = servers
            .iter()
            .map(|server| format!("  - {server}\n"))
            .collect();
        let mcp_block = if servers.is_empty() {
            String::new()
        } else {
            format!("mcp_servers:\n{mcp_servers}")
        };
        write(
            agent_dir.join("config.yaml"),
            format!("name: {agent_name}\ninstructions: hi\n{mcp_block}"),
        )
        .unwrap();
        run_async(ctx.use_agent(&app, &agent_name, None, utils::create_abort_signal())).unwrap();
        agent_name
    });
    (ctx, agent_name)
}

pub(super) fn write_grants_mcp_skill() {
    let skill_file = paths::skill_file("grants-mcp");
    create_dir_all(skill_file.parent().unwrap()).unwrap();
    write(
        &skill_file,
        "---\ndescription: D\nenabled_mcp_servers: skillsrv\n---\nUse the server.\n",
    )
    .unwrap();
}

pub(super) fn load_grants_mcp(ctx: &mut RequestContext) -> serde_json::Value {
    let result = run_async(skill::handle_skill_tool(
        ctx,
        "skill__load",
        &json!({"name": "grants-mcp"}),
    ))
    .unwrap();
    assert_eq!(result["status"], "ok", "{result}");
    // No MCP config here, so add the meta tools a started server would have.
    ctx.tool_scope
        .functions
        .append_mcp_meta_functions(vec![tools_only_features("skillsrv")]);
    result
}

pub(super) const TOGGLE_AGENT: &str = "mcp_toggle_agent";

/// The server halves of stubbed connections; each must outlive the
/// connection the context holds to it.
pub(super) type StubServers = Vec<RunningService<RoleServer, FixtureServer>>;

pub(super) fn toggle_agent(declared: &[&str]) -> Agent {
    let mut agent = Agent::test_new(AgentConfig {
        name: TOGGLE_AGENT.into(),
        mcp_servers: declared.iter().map(|server| server.to_string()).collect(),
        ..Default::default()
    });
    // Resuming a session resolves the saved model id, which the bare test agent lacks.
    agent.set_model(Model::from_config("test-seeded", &[ModelData::new("plain")]).remove(0));
    agent
}

/// A sessionless context under a hand-built agent declaring `declared`,
/// with `configured` in the MCP config.
pub(super) fn agent_mcp_toggle_ctx(declared: &[&str], configured: &[&str]) -> RequestContext {
    let mut ctx = RequestContext::new(mcp_app_state(configured), WorkingMode::Cmd);
    ctx.agent = Some(toggle_agent(declared));
    ctx
}

/// One stubbed connection per configured MCP server covers every server
/// a rebuild could start.
pub(super) fn stub_budget(ctx: &RequestContext) -> usize {
    let budget = ctx
        .app
        .mcp_config
        .as_ref()
        .map_or(0, |config| config.mcp_servers.len());
    assert!(
        budget > 0,
        "the toggle fixture configures no MCP servers to stub"
    );
    budget
}

/// Runs `f` with `budget` stubbed connections queued, so nothing is
/// spawned for real.
pub(super) fn with_stub_spawns<T>(
    servers: &mut StubServers,
    budget: usize,
    f: impl Future<Output = T>,
) -> T {
    run_async(async {
        let mut stubs = vec![];
        for _ in 0..budget {
            let (handle, server) = stub_mcp_connection().await;
            servers.push(server);
            stubs.push(StubSpawnsGuard::push(Ok(handle)));
        }
        f.await
    })
}

pub(super) fn toggle_mcp(
    ctx: &mut RequestContext,
    servers: &mut StubServers,
    action: &str,
    name: &str,
) -> Result<()> {
    let budget = stub_budget(ctx);
    with_stub_spawns(
        servers,
        budget,
        ctx.toggle_mcp_server(action, name, utils::create_abort_signal()),
    )
}

pub(super) fn use_session_with_stubs(
    ctx: &mut RequestContext,
    servers: &mut StubServers,
    name: &str,
) {
    let app = ctx.app.config.clone();
    let budget = stub_budget(ctx);
    with_stub_spawns(
        servers,
        budget,
        ctx.use_session(&app, Some(name), utils::create_abort_signal()),
    )
    .unwrap();
}

pub(super) fn bootstrap_mcp_servers(ctx: &RequestContext) -> Option<Vec<String>> {
    ctx.enabled_mcp_servers_for_current_scope(&ctx.app.config, true)
}

pub(super) fn running_mcp_servers(ctx: &RequestContext) -> BTreeSet<String> {
    server_keys(&ctx.tool_scope.mcp_runtime)
}

pub(super) fn string_set(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|item| item.to_string()).collect()
}

pub(super) fn seat_session_file(ctx: &RequestContext, name: &str) -> (Vec<String>, Vec<String>) {
    let (path, scope) = ctx.resolve_session_file(name);
    let session = Session::load_from_ctx(ctx, &ctx.app.config, name, &path, scope).unwrap();
    ctx.seated_session_mcp_additions(&ctx.app.config, &session)
        .unwrap()
}

/// Snapshot of every side effect the share warning path can leave, so a
/// read-only command can be checked against it.
pub(super) fn share_warning_state(
    ctx: &RequestContext,
) -> (bool, usize, Option<SystemPromptSplit>) {
    (
        system_prompt_share_warning_already_fired(),
        SYSTEM_PROMPT_SHARE_WARNINGS_PRINTED.load(std::sync::atomic::Ordering::Relaxed),
        *ctx.system_prompt_split.lock(),
    )
}

pub(super) fn assert_a_share_warning_is_due(ctx: &RequestContext, app: &AppConfig) {
    let split = ctx.extract_role_impl(app, true).unwrap().1.unwrap();
    assert!(
        system_prompt_share_warning(&split, Some(100)).is_some(),
        "{split:?}"
    );
}

/// A ctx holding a session whose model declares `window` as
/// `max_input_tokens`, or no window at all for `None`.
pub(super) fn checkpoint_ctx(window: Option<usize>, config: AppConfig) -> RequestContext {
    let app = AppState::test_with(|app_config| *app_config = config);
    let mut ctx = RequestContext::new(app, WorkingMode::Cmd);
    let mut session = Session::default();
    if let Some(window) = window {
        session.set_model(windowed_model(window));
    }
    ctx.session = Some(session);
    ctx
}

/// An input bound to `ctx`'s session holding `rounds` tool rounds of ten
/// results each, as a live tool loop would.
pub(super) fn in_flight_input(ctx: &RequestContext, rounds: usize, output_chars: usize) -> Input {
    let mut input = Input::from_str(ctx, "do things", None).unwrap();
    for round in 0..rounds {
        let ids = round * 10..(round + 1) * 10;
        input = input.merge_tool_results(String::new(), tool_results(ids, output_chars));
    }
    input
}

pub(super) fn in_flight_tokens(input: &Input) -> usize {
    Model::default().tool_calls_tokens(input.tool_calls().as_ref().unwrap())
}

/// A session at 80% of a 100k window with `last_prompt_token_usage`
/// reporting the same, as the REPL would see after a valve-level turn.
pub(super) fn over_valve_ctx() -> RequestContext {
    let config = AppConfig {
        compression_safety_valve: 0.8,
        compression_threshold: 1_000_000,
        ..AppConfig::default()
    };
    let mut ctx = checkpoint_ctx(Some(100_000), config);
    let filler = Input::from_str(&ctx, &"y".repeat(320_000), None).unwrap();
    ctx.session
        .as_mut()
        .unwrap()
        .add_message(&filler, "ok")
        .unwrap();
    ctx.last_prompt_token_usage = Some(80_000);
    ctx
}

pub(super) fn assert_no_lender_under_the_tui(err: anyhow::Error) {
    assert!(
        err.to_string()
            .contains("the TUI is not lending its terminal"),
        "{err}"
    );
}

pub(super) fn app_state_with_mcp_config(
    mcp_server_support: bool,
    server_names: &[&str],
) -> Arc<AppState> {
    app_state_with_mcp_command(mcp_server_support, server_names, "echo")
}

pub(super) fn app_state_with_mcp_command(
    mcp_server_support: bool,
    server_names: &[&str],
    command: &str,
) -> Arc<AppState> {
    let app_config = AppConfig {
        mcp_server_support,
        ..AppConfig::default()
    };

    let mcp_config = if server_names.is_empty() {
        None
    } else {
        let mut servers = IndexMap::new();
        for name in server_names {
            servers.insert(
                name.to_string(),
                McpServer {
                    transport_type: McpTransportType::Stdio,
                    command: Some(command.to_string()),
                    args: None,
                    env: None,
                    cwd: None,
                    url: None,
                    headers: None,
                    oauth: None,
                    allowed_tools: None,
                    initialize_timeout: None,
                },
            );
        }
        Some(McpServersConfig {
            mcp_servers: servers,
            ..Default::default()
        })
    };

    Arc::new(AppState {
        config: Arc::new(app_config),
        vault: Arc::new(Vault::default()),
        mcp_factory: Arc::new(McpFactory::default()),
        rag_cache: Arc::new(RagCache::default()),
        mcp_config,
        mcp_log_path: None,
        mcp_registry: None,
        functions: Functions::default(),
        mesh: Default::default(),
    })
}

pub(super) fn run_async<F: Future>(f: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(f)
}

pub(super) fn yaml_rag(label: &str) -> Arc<Rag> {
    let dir = std::env::temp_dir().join(format!(
        "coyote-{label}-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("kb.yaml");
    std::fs::write(
        &path,
        "driver: yaml\nembedding_model: test-seeded:test-embedder\nchunk_size: 1000\nchunk_overlap: 100\ntop_k: 5\n",
    )
    .unwrap();
    let rag = run_async(Rag::load(&AppConfig::default(), "kb", &path)).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    Arc::new(rag)
}

/// A context with a memory store, a RAG attached and the mesh enabled, rebuilt and
/// then offered the mesh tools, as the scope refreshes do.
pub(super) fn worker_run_scope_ctx() -> RequestContext {
    let index = paths::global_memory_index_file();
    create_dir_all(index.parent().unwrap()).unwrap();
    write(index, "# Memory\n").unwrap();
    let mut ctx = RequestContext::new(app_state_with_mcp_config(false, &[]), WorkingMode::Cmd);
    ctx.update_app_config(|app| {
        app.memory = Some(true);
        app.mesh.enabled = true;
    });
    ctx.rag = Some(yaml_rag("worker-run-scope"));
    let app = ctx.app.config.clone();
    run_async(ctx.rebuild_tool_scope(&app, None, utils::create_abort_signal())).unwrap();
    ctx.tool_scope.functions.append_mesh_functions();
    ctx
}

fn every_tool_role() -> Role {
    let mut role = Role::new("r", "p");
    role.set_enabled_tools(Some(vec!["all".to_string()]));
    role
}

pub(super) fn withheld_families(names: impl IntoIterator<Item = String>) -> BTreeSet<&'static str> {
    let mut families = BTreeSet::new();
    for name in names {
        for prefix in [
            MEMORY_FUNCTION_PREFIX,
            RAG_FUNCTION_PREFIX,
            MESH_FUNCTION_PREFIX,
        ] {
            if name.starts_with(prefix) {
                families.insert(prefix);
            }
        }
    }
    families
}

pub(super) fn scope_names(ctx: &RequestContext) -> Vec<String> {
    ctx.tool_scope
        .functions
        .declarations()
        .iter()
        .map(|f| f.name.clone())
        .collect()
}

pub(super) fn enabled_names(ctx: &RequestContext) -> Vec<String> {
    ctx.select_enabled_functions(&every_tool_role())
        .into_iter()
        .map(|f| f.name)
        .collect()
}

/// `None` runs without an agent.
pub(super) fn skill_grant_ctx(
    agent_global_tools: Option<&[&str]>,
) -> (RequestContext, Option<String>) {
    write_global_tool_stubs(&["fs_read", "execute_command"]);
    let skill_file = paths::skill_file("grants-exec");
    create_dir_all(skill_file.parent().unwrap()).unwrap();
    write(
        &skill_file,
        "---\ndescription: D\nenabled_tools: fs_read, execute_command\n---\nUse the tools.\n",
    )
    .unwrap();

    let mut ctx = create_test_ctx();
    ctx.model = fc_model("agent-model");
    let app = ctx.app.config.clone();
    let agent_name = agent_global_tools.map(|tools| {
        let agent_name = unique_name("test_skill_grant_agent");
        let agent_dir = paths::agent_data_dir(&agent_name);
        create_dir_all(&agent_dir).unwrap();
        let global_tools: String = tools
            .iter()
            .map(|tool| format!("  - {tool}.sh\n"))
            .collect();
        write(
            agent_dir.join("config.yaml"),
            format!("name: {agent_name}\ninstructions: hi\nglobal_tools:\n{global_tools}"),
        )
        .unwrap();
        run_async(ctx.use_agent(&app, &agent_name, None, utils::create_abort_signal())).unwrap();
        agent_name
    });
    if agent_name.is_none() {
        run_async(ctx.refresh_tool_scope(utils::create_abort_signal())).unwrap();
    }
    (ctx, agent_name)
}

pub(super) fn offered_tool_names(ctx: &RequestContext) -> Vec<String> {
    let role = ctx.extract_role(&ctx.app.config.clone()).unwrap();
    ctx.select_functions(&role)
        .unwrap_or_default()
        .into_iter()
        .map(|function| function.name)
        .collect()
}

pub(super) const ECHO_SKILL_BODY: &str = "Answer through echo_tool every time.";

pub(super) fn write_skill(name: &str, frontmatter: &str, body: &str) {
    let skill_file = paths::skill_file(name);
    create_dir_all(skill_file.parent().unwrap()).unwrap();
    write(
        &skill_file,
        format!("---\ndescription: D\n{frontmatter}\n---\n{body}\n"),
    )
    .unwrap();
}

/// A session-backed context whose policy allowlists `grants-echo`, the
/// skill that grants `echo_tool`.
pub(super) fn allowlisted_skill_session_ctx() -> RequestContext {
    write_skill("grants-echo", "enabled_tools: echo_tool", ECHO_SKILL_BODY);
    let mut app = AppState::test_default();
    app.config = Arc::new(AppConfig {
        enabled_skills: Some(vec!["grants-echo".to_string()]),
        ..(*app.config).clone()
    });
    let mut ctx = RequestContext::new(Arc::new(app), WorkingMode::Cmd);
    ctx.model = fc_model("skill-model");
    run_async(ctx.refresh_tool_scope(utils::create_abort_signal())).unwrap();
    ctx.tool_scope
        .functions
        .append_declaration(test_decl("echo_tool"));
    let app = ctx.app.config.clone();
    ctx.session = Some(Session::new_from_ctx(&ctx, &app, "skills").unwrap());
    ctx
}

pub(super) fn claude_body(input: &Input) -> serde_json::Value {
    let model = input.role().model().clone();
    let data = input.prepare_completion_data(&model, false).unwrap();
    crate::client::claude_build_chat_completions_body(data, &model, false).unwrap()
}

pub(super) fn load_skill_tool_result(ctx: &mut RequestContext, name: &str) -> ToolResult {
    let args = json!({"name": name});
    let result = run_async(skill::handle_skill_tool(ctx, "skill__load", &args)).unwrap();
    let call = crate::function::ToolCall::new(
        "skill__load".to_string(),
        args,
        Some(format!("call-{name}")),
    );
    ToolResult::new(call, result)
}

/// Loads `grants-echo` into an `allowlisted_skill_session_ctx`. The load
/// rebuilds the tool pool from disk, where `echo_tool` is not installed,
/// so its declaration is put back the way an installed tool would be.
pub(super) fn load_echo_skill(ctx: &mut RequestContext) -> ToolResult {
    let load = load_skill_tool_result(ctx, "grants-echo");
    ctx.tool_scope
        .functions
        .append_declaration(test_decl("echo_tool"));
    load
}

pub(super) fn body_copies(body: &serde_json::Value) -> usize {
    body["messages"]
        .to_string()
        .matches(ECHO_SKILL_BODY)
        .count()
}

pub(super) fn add_turn(ctx: &mut RequestContext, input: &Input) {
    ctx.session
        .as_mut()
        .unwrap()
        .add_message(input, "reply")
        .unwrap();
}

/// Saves the session to a file, leaves it, and resumes it from the file.
/// The model line is dropped for the one `write_session_file` writes.
pub(super) fn save_and_resume(ctx: &mut RequestContext) {
    let yaml = serde_yaml::to_string(ctx.session.as_ref().unwrap())
        .unwrap()
        .lines()
        .filter(|line| !line.starts_with("model: "))
        .collect::<Vec<_>>()
        .join("\n");
    ctx.session = None;
    write_session_file(ctx, "resumed", SessionScope::Global, &yaml);
    let app = ctx.app.config.clone();
    run_async(ctx.use_session(&app, Some("resumed"), utils::create_abort_signal())).unwrap();
}

pub(super) fn write_session_file(
    ctx: &RequestContext,
    name: &str,
    scope: SessionScope,
    body: &str,
) {
    let path = ctx.session_file_for(name, scope);
    ensure_parent_exists(&path).unwrap();
    write(&path, format!("model: test-seeded:test-chat\n{body}")).unwrap();
}

/// The fork is `prepare_fork` + `commit_fork` so the REPL can re-key the mesh node
/// between the two; these tests only care about the committed end state.
pub(super) fn fork_session(ctx: &mut RequestContext, fork_name: Option<&str>) -> Result<()> {
    let pending = ctx.prepare_fork(fork_name)?;
    ctx.commit_fork(pending);
    Ok(())
}

/// A ctx holding a named session loaded from disk, plus that file's path.
pub(super) fn loaded_session_ctx(name: &str) -> (RequestContext, PathBuf) {
    let mut ctx = create_test_ctx();
    write_session_file(&ctx, name, SessionScope::Workspace, "messages: []\n");
    let app = ctx.app.config.clone();
    run_async(ctx.use_session(&app, Some(name), utils::create_abort_signal())).unwrap();
    let path = ctx.session_file_for(name, SessionScope::Workspace);
    (ctx, path)
}

pub(super) fn complete_turn(ctx: &mut RequestContext, text: &str, reply: &str) {
    let app = Arc::clone(&ctx.app.config);
    let input = Input::from_str(ctx, text, None).unwrap();
    ctx.after_chat_completion(&app, &input, reply, &[]).unwrap();
}

/// A REPL-root ctx whose loaded, auto-saving workspace session has just
/// been written to disk, so any later dirtying is the test's own doing.
pub(super) fn clean_loaded_session_ctx(name: &str) -> RequestContext {
    let (mut ctx, _) = loaded_session_ctx(name);
    ctx.session.as_mut().unwrap().set_save_session(Some(true));
    ctx.checkpoint_session_to_disk(false).unwrap();
    assert!(!ctx.session.as_ref().unwrap().dirty());
    ctx
}

pub(super) fn session_uid(ctx: &RequestContext) -> Option<Uuid> {
    ctx.session.as_ref().unwrap().uid()
}

pub(super) fn session_dirty(ctx: &RequestContext) -> bool {
    ctx.session.as_ref().unwrap().dirty()
}

pub(super) fn retention_time() -> chrono::DateTime<chrono::Utc> {
    use chrono::TimeZone;
    chrono::Utc.with_ymd_and_hms(2026, 1, 2, 3, 4, 5).unwrap()
}

pub(super) fn retention_root_file(
    parent_paths: Vec<PathBuf>,
    last_saved_at: Option<chrono::DateTime<chrono::Utc>>,
) -> child_sessions::RootFile {
    child_sessions::RootFile {
        version: 1,
        created_at: retention_time(),
        parent_paths,
        last_pid: 0,
        last_pid_start: 0,
        last_saved_at,
    }
}

/// Gives `ctx`'s session a uid and a root directory whose identity file
/// names `parent` as the saved copy, the way a graph run that spawned
/// children would have left it.
pub(super) fn attach_uid_root(
    ctx: &mut RequestContext,
    parent: &Path,
    last_saved_at: Option<chrono::DateTime<chrono::Utc>>,
) -> ChildSessionRoot {
    let parent = std::fs::canonicalize(parent).unwrap();
    attach_uid_root_with(ctx, retention_root_file(vec![parent], last_saved_at))
}

pub(super) fn attach_uid_root_with(
    ctx: &mut RequestContext,
    root_file: child_sessions::RootFile,
) -> ChildSessionRoot {
    let uid = Uuid::new_v4();
    ctx.session.as_mut().unwrap().set_uid(Some(uid));
    let root = ChildSessionRoot::Uid(uid);
    root.ensure_dir(&root_file).unwrap();
    ctx.child_session_root = Some(Arc::new(root.clone()));
    root
}

/// A child's sidecar plus a session file with some bytes, so the pair is
/// observable on disk.
pub(super) fn write_child(
    root: &ChildSessionRoot,
    session_id: &str,
    created_at: chrono::DateTime<chrono::Utc>,
) {
    let meta = child_sessions::ChildMeta::new_running_at(
        created_at,
        session_id,
        "coder",
        "agent_child_1",
        ProcessStamp::current(),
        None,
        None,
        "do the thing",
        None,
    );
    root.save_child_meta(&meta).unwrap();
    write(root.child_session_file(session_id), "messages: []\n").unwrap();
}

pub(super) fn child_present(root: &ChildSessionRoot, session_id: &str) -> bool {
    let meta = root.child_meta_file(session_id).exists();
    let session = root.child_session_file(session_id).exists();
    assert_eq!(
        meta, session,
        "{session_id}: sidecar and session file must go together"
    );
    meta
}

pub(super) fn uid_session_body(uid: Uuid) -> String {
    format!("messages: []\nuid: {uid}\n")
}

pub(super) fn root_uid(root: &ChildSessionRoot) -> Uuid {
    match root {
        ChildSessionRoot::Uid(uid) => *uid,
        other => panic!("expected a uid root, got {other:?}"),
    }
}

pub(super) fn child_bytes(root: &ChildSessionRoot, session_id: &str) -> (Vec<u8>, Vec<u8>) {
    (
        std::fs::read(root.child_session_file(session_id)).unwrap(),
        std::fs::read(root.child_meta_file(session_id)).unwrap(),
    )
}

pub(super) fn sorted_child_names(root: &ChildSessionRoot) -> Vec<String> {
    let mut names: Vec<String> = read_dir(root.children_dir())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    names.sort();
    names
}

pub(super) fn proc_root_with_dir() -> ChildSessionRoot {
    let root = ChildSessionRoot::from_stamp(ProcessStamp::current());
    root.ensure_dir(&RootFile::seed(ProcessStamp::current(), None))
        .unwrap();
    root
}

/// Runs a one-node graph through `GraphExecutor` under `ctx`, the way a
/// graph agent's dispatch does.
pub(super) fn run_end_only_graph(config: &HelperConfigDirGuard, ctx: &mut RequestContext) {
    use crate::graph::{GraphExecutor, GraphParser};

    let dir = config.path.join("agents").join("uid-probe");
    create_dir_all(&dir).unwrap();
    let graph_path = dir.join("graph.yaml");
    write(
        &graph_path,
        "name: uid-probe\ninitial_state:\n  initial_prompt: \"\"\nstart: done\nnodes:\n  done:\n    type: end\n    output: \"ok\"\n",
    )
    .unwrap();
    let graph = GraphParser::new(&dir).load_from_file(&graph_path).unwrap();
    run_async(
        GraphExecutor::new(graph, &dir).execute_with_trace(ctx, utils::create_abort_signal()),
    )
    .unwrap();
}

/// Names of the entries directly under the session's directory, so a
/// test can pin "exactly the session file, nothing else" (no stray temp
/// file from the atomic write, no second session minted elsewhere).
pub(super) fn dir_entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = read_dir(dir)
        .map(|entries| {
            entries
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// `(user, assistant)` message counts of a session, ignoring the system
/// message a role prompt adds at the front.
pub(super) fn exchange_counts(session: &Session) -> (usize, usize) {
    let count = |role: MessageRole| session.messages().iter().filter(|m| m.role == role).count();
    (count(MessageRole::User), count(MessageRole::Assistant))
}

pub(super) fn hooks_map_of(events: &[&str], marker: &str) -> HooksMap {
    let mut map = HooksMap::default();
    for event in events {
        map.insert(
            event.to_string(),
            vec![HookDef {
                name: format!("{marker}-{event}"),
                command: "true".to_string(),
            }],
        );
    }
    map
}

pub(super) fn marker_captures(marker: &str) -> Vec<test_sink::Capture> {
    test_sink::snapshot()
        .into_iter()
        .filter(|capture| capture.hook_name.starts_with(marker))
        .collect()
}

pub(super) fn unique_name(prefix: &str) -> String {
    format!(
        "{prefix}_{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )
}

pub(super) fn write_paused_todo_session(ctx: &RequestContext, name: &str) {
    let session_path = ctx.session_file(name);
    ensure_parent_exists(&session_path).unwrap();
    write(
        &session_path,
        "model: test-seeded:test-chat\nmessages: []\ntodo_list:\n  goal: Ship feature\n  todos:\n    - id: 1\n      desc: Write code\n      done: false\nauto_continue_paused: Which database?\n",
    )
    .unwrap();
}

pub(super) fn knock_filed() -> NoticeChange {
    NoticeChange::Filed(crate::config::notices::Notice::new(
        crate::config::notices::NoticeSource::Knock,
        "Jo",
        "Jo wants to message you",
        "",
        1,
    ))
}

pub(super) fn mesh_tool_names(ctx: &RequestContext) -> Vec<&str> {
    ctx.tool_scope
        .functions
        .declarations()
        .iter()
        .map(|f| f.name.as_str())
        .filter(|name| name.starts_with("mesh__"))
        .collect()
}

pub(super) const ALL_MESH_TOOLS: [&str; 11] = [
    "mesh__peers",
    "mesh__send",
    "mesh__ask",
    "mesh__collect",
    "mesh__wait",
    "mesh__check_inbox",
    "mesh__broadcast",
    "mesh__list",
    "mesh__fetch",
    "mesh__request_access",
    "mesh__whoami",
];

/// Puts the mesh declarations in the pool the way an installed node would, with no
/// node: the tests of what the pool does with them need only the names.
pub(super) fn declare_mesh_tools(ctx: &mut RequestContext) {
    for declaration in crate::function::mesh::mesh_function_declarations() {
        ctx.tool_scope.functions.append_declaration(declaration);
    }
}

pub(super) fn selected_mesh_tools(ctx: &RequestContext) -> Vec<String> {
    selected_mesh_tools_for(ctx, &Role::new("r", "p"))
}

pub(super) fn selected_mesh_tools_for(ctx: &RequestContext, role: &Role) -> Vec<String> {
    ctx.select_enabled_functions(role)
        .into_iter()
        .map(|f| f.name)
        .filter(|name| name.starts_with("mesh__"))
        .collect()
}

pub(super) fn all_tool_names(ctx: &RequestContext) -> Vec<String> {
    ctx.tool_scope
        .functions
        .declarations()
        .iter()
        .map(|f| f.name.clone())
        .collect()
}

pub(super) const GRAPH_SESSION_BLOCK: &str =
    "session:\n  chat:\n    instructions: Answer about the last run.\n";

/// An agent gates the global hooks; this admits them all.
pub(super) const ADMIT_GLOBAL_HOOKS: &str = "global_hooks:\n  - \"*\"\n";

/// A graph agent whose end node echoes `initial_prompt`, carrying
/// `extra` (a session block, hook admission) verbatim.
pub(super) fn write_graph_agent(name: &str, extra: &str) {
    let agent_dir = paths::agent_data_dir(name);
    create_dir_all(&agent_dir).unwrap();
    write(
        agent_dir.join("graph.yaml"),
        format!(
            "name: {name}\n{extra}initial_state:\n  initial_prompt: \"\"\nstart: done\nnodes:\n  done:\n    type: end\n    output: \"{{{{initial_prompt}}}}\"\n"
        ),
    )
    .unwrap();
}

pub(super) fn fc_model(name: &str) -> Model {
    let mut data = ModelData::new(name);
    data.supports_function_calling = true;
    Model::from_config("openai", &[data]).remove(0)
}

pub(super) fn write_global_memory_store() {
    let index = paths::global_memory_index_file();
    create_dir_all(index.parent().unwrap()).unwrap();
    write(index, "# Memory\n").unwrap();
}

/// Argc stubs for global tools, one `<name>.sh` each; the body only has
/// to parse for the declaration to enter the agent's pool.
pub(super) fn write_global_tool_stubs(names: &[&str]) {
    let tools_dir = paths::global_tools_dir();
    create_dir_all(&tools_dir).unwrap();
    for name in names {
        write(
            tools_dir.join(format!("{name}.sh")),
            "#!/usr/bin/env bash\n# @describe Stub.\n# @option --path! The file\nmain() { cat \"$argc_path\"; }\n",
        )
        .unwrap();
    }
}

/// A config agent a graph agent's session block can delegate its chat
/// turns to, on a chat model without function calling, carrying `body`
/// verbatim after the name and model.
pub(super) fn write_chat_agent(name: &str, body: &str) {
    let agent_dir = paths::agent_data_dir(name);
    create_dir_all(&agent_dir).unwrap();
    write(
        agent_dir.join("config.yaml"),
        format!("name: {name}\nmodel: test-seeded:plain\n{body}"),
    )
    .unwrap();
}

/// `write_graph_agent` extra that delegates the chat turns to `chat_agent`,
/// preceded by `prefix` (top-level graph keys) and followed by
/// `chat_extra` (keys under `session.chat`, four-space indented).
pub(super) fn delegating_graph(prefix: &str, chat_agent: &str, chat_extra: &str) -> String {
    format!("{prefix}session:\n  chat:\n    agent: {chat_agent}\n{chat_extra}")
}

/// A stubbed MCP connection for the factory to hand out on its next
/// acquire. The server half must outlive the handle; both live on the
/// runtime this is awaited on, so engage on that same runtime.
pub(super) async fn stub_mcp_connection() -> (
    Arc<ConnectedServer>,
    RunningService<RoleServer, FixtureServer>,
) {
    let (mut runtime, server) = fixture_runtime(FixtureServer::default()).await;
    (runtime.servers.remove("fixture").unwrap(), server)
}

pub(super) fn declaration_names(functions: &Functions) -> BTreeSet<String> {
    functions
        .declarations()
        .iter()
        .map(|d| d.name.clone())
        .collect()
}

pub(super) fn server_keys(runtime: &McpRuntime) -> BTreeSet<String> {
    runtime.servers.keys().cloned().collect()
}

/// A graph agent whose block seeds `tone`, or nothing, parked over a chat
/// agent that requires `tone` without a default; the session is fresh so
/// seating must seed the shared variables.
pub(super) fn ctx_seating_a_chat_agent_that_requires_tone(
    block_variables: &[(&str, &str)],
    interactive: bool,
) -> RequestContext {
    use crate::config::AgentVariable;
    use crate::graph::types::{ChatBlock, SessionBlock};

    let mut ctx = create_test_ctx();
    let mut graph_agent = Agent::test_new(AgentConfig {
        name: "graph-agent".to_string(),
        ..AgentConfig::default()
    });
    graph_agent.set_graph_session(Some(SessionBlock {
        expose: Vec::new(),
        route: None,
        chat: ChatBlock {
            model: None,
            instructions: None,
            memory: false,
            tools: Vec::new(),
            agent: Some("helper".to_string()),
            variables: block_variables
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        },
    }));
    ctx.agent = Some(graph_agent);
    ctx.delegate = Some(Delegate {
        name: "helper".to_string(),
        agent: Agent::test_new(AgentConfig {
            name: "helper".to_string(),
            instructions: "Speak {{tone}}.".to_string(),
            variables: vec![AgentVariable {
                name: "tone".to_string(),
                description: "t".to_string(),
                default: None,
                value: String::new(),
            }],
            ..AgentConfig::default()
        }),
        functions: Functions::default(),
        mcp_runtime: McpRuntime::default(),
        rag: None,
        rag_key: None,
        parked: None,
        interactive,
    });
    ctx.session = Some(Session::default());
    ctx
}

pub(super) fn cmd_available(name: &str) -> bool {
    which::which(name).is_ok()
}

pub(super) fn run_adversary_script(script: &str, state: &serde_json::Value) -> serde_json::Value {
    run_adversary_script_env(script, state, &[])
}

// Scripts' load_state() prefers GRAPH_STATE_FILE over GRAPH_STATE, so an
// inherited live state file (adversary verifying this repo) must not win.
// run_checks.py's review-stack flock defaults to ONE system-wide path;
// concurrent tests (or a real review running on this machine) would
// contend on it, and the losers' 5s-sleep retry loop burns the tight
// test deadlines. Every spawned script gets its own throwaway lock path.
pub(super) fn adversary_script_command(script: &str, state: &serde_json::Value) -> Command {
    static STACK_LOCK_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("assets/agents/adversary/scripts")
        .join(script);
    let lock_path = env::temp_dir().join(format!(
        "coyote-adversary-test-stack-{}-{}.lock",
        std::process::id(),
        STACK_LOCK_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let mut cmd = Command::new("python3");
    cmd.arg(&path)
        .env("GRAPH_STATE", state.to_string())
        .env("ADVERSARY_STACK_LOCK_PATH", &lock_path)
        .env_remove("GRAPH_STATE_FILE");
    cmd
}

pub(super) fn run_adversary_script_env(
    script: &str,
    state: &serde_json::Value,
    envs: &[(&str, &str)],
) -> serde_json::Value {
    let mut cmd = adversary_script_command(script, state);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let out = cmd
        .output()
        .unwrap_or_else(|e| panic!("failed to invoke python3 {script}: {e}"));
    assert!(
        out.status.success(),
        "{script} exited nonzero: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "{script} stdout is not JSON ({e}): {}",
            String::from_utf8_lossy(&out.stdout)
        )
    })
}

/// A repo checked out on `pr` whose base `main` advanced past the fork
/// point. A two-dot `git diff main` here reports main_only.txt as a
/// phantom deletion; merge-base semantics report only pr.txt.
pub(super) fn diverged_pr_repo() -> PathBuf {
    let dir = temp_file("-diverged-pr-", "");
    create_dir_all(&dir).unwrap();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init", "-q", "-b", "main"]);
    write(dir.join("base.txt"), "a\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "A"]);
    git(&["checkout", "-qb", "pr"]);
    write(dir.join("pr.txt"), "p\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "pr"]);
    git(&["checkout", "-q", "main"]);
    write(dir.join("main_only.txt"), "m\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "main_only"]);
    git(&["checkout", "-q", "pr"]);
    dir
}

pub(super) fn changed_files(out: &serde_json::Value) -> Vec<&str> {
    out["changed_files"]
        .as_array()
        .unwrap_or_else(|| panic!("changed_files missing: {out}"))
        .iter()
        .filter_map(|v| v.as_str())
        .collect()
}

pub(super) fn load_bundled_graph(name: &str) -> crate::graph::Graph {
    use crate::graph::GraphParser;
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("assets/agents")
        .join(name);
    GraphParser::new(&dir)
        .load_from_file(dir.join("graph.yaml"))
        .unwrap_or_else(|e| panic!("{name} graph.yaml must parse: {e}"))
}

pub(super) fn run_gauntlet_script(script: &str, state: &serde_json::Value) -> serde_json::Value {
    run_gauntlet_script_env(script, state, &[])
}

pub(super) fn run_gauntlet_script_env(
    script: &str,
    state: &serde_json::Value,
    envs: &[(&str, &str)],
) -> serde_json::Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("assets/agents/review-gauntlet/scripts")
        .join(script);
    let mut cmd = Command::new("python3");
    cmd.arg(&path)
        .env("GRAPH_STATE", state.to_string())
        .env_remove("GRAPH_STATE_FILE")
        .envs(envs.iter().copied());
    let out = cmd
        .output()
        .unwrap_or_else(|e| panic!("failed to invoke python3 {script}: {e}"));
    assert!(
        out.status.success(),
        "{script} exited nonzero: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "{script} stdout is not JSON ({e}): {}",
            String::from_utf8_lossy(&out.stdout)
        )
    })
}

pub(super) fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

/// State for a single gauntlet lane whose map ran one item and collected
/// `report`, stamped with a fresh start so the retry budget is open.
pub(super) fn gauntlet_lane_ran(lane: &str, report: &str) -> serde_json::Value {
    let key = lane.replace('-', "_");
    let mut state = json!({ "gauntlet_started_at": now_secs() });
    state[format!("{key}_items").as_str()] = json!([{ "lane": lane }]);
    state[format!("{key}_results").as_str()] = json!([report]);
    state
}

pub(super) const GAUNTLET_MERGE_READY: &str = "# Review\n\n**Verdict: MERGE-READY**\n";

pub(super) const GAUNTLET_ADVERSARY_FAULT: &str =
    "PIPELINE-FAULT: adversary lane failed after retries — Agent node failed: boom";

pub(super) const GAUNTLET_ADVERSARY_DEGRADED: &str = "ADVERSARIAL_REVIEW: DIVERGES\nCriteria: none verified — degraded run: pipeline fault recorded (fail-closed).\nComplaints:\n1. PIPELINE-FAULT: run_checks died";

pub(super) const GAUNTLET_ADVERSARY_DEGRADED_COUNTED: &str = "ADVERSARIAL_REVIEW: DIVERGES\nCriteria: 2/3 met, 0 partial, 1 unmet/diverged — degraded run: pipeline fault recorded (fail-closed).\nComplaints:\n1. PIPELINE-FAULT: run_checks died";

pub(super) const GAUNTLET_ADVERSARY_DEGRADED_DIED: &str = "ADVERSARIAL_REVIEW: DIVERGES\nCriteria: 2/3 met, 0 partial, 1 unmet/diverged — degraded run: 1 criterion check(s) died (fail-closed).\nComplaints:\n1. c3: check died — boom";

pub(super) const GAUNTLET_ADVERSARY_CRASH_STUB: &str = "ADVERSARIAL_REVIEW: DIVERGES\nCriteria: verdict computation error: boom — treat as failed, not as conforming.";

pub(super) const GAUNTLET_ADVERSARY_DIVERGES: &str = "ADVERSARIAL_REVIEW: DIVERGES\nCriteria: 2/3 met, 0 partial, 1 unmet/diverged.\nComplaints:\n1. c3: nothing in the diff does Z";

pub(super) const GAUNTLET_ADVERSARY_QUOTED_DEGRADED: &str = "ADVERSARIAL_REVIEW: CONFORMS\nCriteria: 3/3 met, 0 partial, 0 unmet/diverged.\nComplaints:\n- none\n\nObservations:\n- an earlier run printed 'Criteria: none verified — degraded run: pipeline fault recorded' but this one is clean";

/// The regex a Python script assigns to `name`: the raw-string pieces of
/// its `NAME = r"..."` line or parenthesised multi-line form, joined the
/// way Python's adjacent-literal concatenation joins them.
pub(super) fn python_regex_literal(source: &str, name: &str) -> String {
    let head = format!("\n{name} = ");
    let start = source
        .find(&head)
        .unwrap_or_else(|| panic!("{name} is not assigned"))
        + head.len();
    let rest = &source[start..];
    let statement = if rest.starts_with('(') {
        &rest[..rest.find("\n)").unwrap()]
    } else {
        &rest[..rest.find('\n').unwrap()]
    };
    statement
        .split("r\"")
        .skip(1)
        .map(|piece| piece.split('"').next().unwrap())
        .collect()
}

pub(super) fn run_code_reviewer_script(
    script: &str,
    state: &serde_json::Value,
) -> serde_json::Value {
    run_code_reviewer_script_raw(script, &state.to_string())
}

pub(super) fn run_code_reviewer_script_raw(script: &str, raw_state: &str) -> serde_json::Value {
    run_code_reviewer_script_raw_env(script, raw_state, &[])
}

pub(super) fn run_code_reviewer_script_env(
    script: &str,
    state: &serde_json::Value,
    envs: &[(&str, &str)],
) -> serde_json::Value {
    run_code_reviewer_script_raw_env(script, &state.to_string(), envs)
}

fn run_code_reviewer_script_raw_env(
    script: &str,
    raw_state: &str,
    envs: &[(&str, &str)],
) -> serde_json::Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("assets/agents/code-reviewer/scripts")
        .join(script);
    let out = Command::new("python3")
        .arg(&path)
        .env("GRAPH_STATE", raw_state)
        .env_remove("GRAPH_STATE_FILE")
        .envs(envs.iter().copied())
        .output()
        .unwrap_or_else(|e| panic!("failed to invoke python3 {script}: {e}"));
    assert!(
        out.status.success(),
        "{script} exited nonzero: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "{script} stdout is not JSON ({e}): {}",
            String::from_utf8_lossy(&out.stdout)
        )
    })
}

pub(super) const REVIEW_DIFF_FLAGS: &str =
    "--no-color --no-ext-diff --no-textconv --no-relative --src-prefix=a/ --dst-prefix=b/";

pub(super) fn run_fv_script(script: &str, state: &serde_json::Value) -> serde_json::Value {
    run_fv_script_raw(script, &state.to_string())
}

pub(super) fn run_fv_script_raw(script: &str, raw_state: &str) -> serde_json::Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("assets/agents/finding-verifier/scripts")
        .join(script);
    let out = Command::new("python3")
        .arg(&path)
        .env("GRAPH_STATE", raw_state)
        .env_remove("GRAPH_STATE_FILE")
        .output()
        .unwrap_or_else(|e| panic!("failed to invoke python3 {script}: {e}"));
    assert!(
        out.status.success(),
        "{script} exited nonzero: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "{script} stdout is not JSON ({e}): {}",
            String::from_utf8_lossy(&out.stdout)
        )
    })
}

pub(super) fn run_step_runner_script(script: &str, state: &serde_json::Value) -> serde_json::Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("assets/agents/step-runner/scripts")
        .join(script);
    let bash = crate::testing::bash_program().expect("bash resolved by the harness guard");
    let out = Command::new(bash)
        .arg(&path)
        .env("GRAPH_STATE", state.to_string())
        .env_remove("GRAPH_STATE_FILE")
        .output()
        .unwrap_or_else(|e| panic!("failed to invoke bash {script}: {e}"));
    assert!(
        out.status.success(),
        "{script} exited nonzero: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "{script} stdout is not JSON ({e}): {}",
            String::from_utf8_lossy(&out.stdout)
        )
    })
}

/// Gate for the bash-harness tests below. The spawn side uses the same
/// resolver, so a bash found here is the bash that runs (on Windows a
/// bare `bash` would instead hit the WSL launcher in System32).
pub(super) fn skip_step_runner_bash_harness() -> bool {
    if cfg!(unix) {
        assert!(
            crate::testing::bash_program().is_some(),
            "bash must resolve on unix; a silent skip would hide the harness"
        );
        assert!(
            cmd_available("jq"),
            "jq must be on PATH on unix; a silent skip would hide the harness"
        );
    }
    if crate::testing::bash_program().is_none() || !cmd_available("jq") {
        eprintln!("skipping: bash/jq not available");
        return true;
    }
    false
}

pub(super) fn run_deep_research_script(
    script: &str,
    state: &serde_json::Value,
) -> serde_json::Value {
    run_deep_research_script_raw(script, &state.to_string())
}

pub(super) fn run_deep_research_script_raw(script: &str, raw_state: &str) -> serde_json::Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("assets/agents/deep-research/scripts")
        .join(script);
    let out = Command::new("python3")
        .arg(&path)
        .env("GRAPH_STATE", raw_state)
        .env_remove("GRAPH_STATE_FILE")
        .output()
        .unwrap_or_else(|e| panic!("failed to invoke python3 {script}: {e}"));
    assert!(
        out.status.success(),
        "{script} exited nonzero: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "{script} stdout is not JSON ({e}): {}",
            String::from_utf8_lossy(&out.stdout)
        )
    })
}

pub(super) fn strings(names: &[&str]) -> Vec<String> {
    names.iter().map(|s| s.to_string()).collect()
}

pub(super) fn resolved(state: MacroState) -> ResolvedMacro {
    ResolvedMacro {
        name: "m".to_string(),
        source: Some(MacroSource::Global),
        description: None,
        isolated: None,
        shadowed_by_workspace: false,
        state,
    }
}

pub(super) fn make_running_job(abort_signal: utils::AbortSignal) -> JobHandle {
    // Leak the runtime so the spawned task is never polled and the job
    // stays running for the duration of the test.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let join_handle = rt.spawn(async {
        Ok(JobResult {
            output: serde_json::Value::Null,
            exit_code: Some(0),
            output_bytes_captured: 0,
        })
    });
    mem::forget(rt);
    JobHandle {
        id: "j1".to_string(),
        tool: "execute_command".to_string(),
        started_at: Instant::now(),
        join_handle,
        abort_signal,
        state: Arc::new(parking_lot::Mutex::new(JobState {
            status: JobStatus::Running,
            pgid: None,
        })),
        output_buf: Arc::new(parking_lot::Mutex::new(RingBuf::default())),
        no_change_checks: 0,
        last_check_state: None,
    }
}

pub(super) fn mcp_app_state(servers: &[&str]) -> Arc<AppState> {
    mcp_app_state_with_blocked(servers, &[])
}

/// `servers` start normally; each `blocked` entry is a server left out
/// for the listed missing secrets.
pub(super) fn mcp_app_state_with_blocked(
    servers: &[&str],
    blocked: &[(&str, &[&str])],
) -> Arc<AppState> {
    let mcp_servers = servers
        .iter()
        .map(|name| {
            (
                name.to_string(),
                McpServer {
                    transport_type: McpTransportType::Stdio,
                    command: Some("echo".to_string()),
                    args: None,
                    env: None,
                    cwd: None,
                    url: None,
                    headers: None,
                    oauth: None,
                    allowed_tools: None,
                    initialize_timeout: None,
                },
            )
        })
        .collect();
    Arc::new(AppState {
        config: Arc::new(AppConfig::default()),
        vault: Arc::new(Vault::default()),
        mcp_factory: Arc::new(McpFactory::default()),
        rag_cache: Arc::new(RagCache::default()),
        mcp_config: Some(McpServersConfig {
            mcp_servers,
            blocked: blocked
                .iter()
                .map(|(name, secrets)| (name.to_string(), strings(secrets)))
                .collect(),
        }),
        mcp_log_path: None,
        mcp_registry: None,
        functions: Functions::default(),
        mesh: Default::default(),
    })
}

pub(super) fn gh_get_only_map() -> IndexMap<String, Vec<String>> {
    IndexMap::from([("gh".to_string(), vec!["get_*".to_string()])])
}

/// `gh` starts; `lacks` and `twice` are blocked; the alias `hub` maps
/// to `gh` and `lacks`. MCP support is off so no toggle spawns `gh`.
pub(super) fn blocked_mcp_ctx() -> RequestContext {
    let mut ctx = RequestContext::new(
        mcp_app_state_with_blocked(
            &["gh"],
            &[("lacks", &["LACKS_TOKEN"]), ("twice", &["KEY_A", "KEY_B"])],
        ),
        WorkingMode::Cmd,
    );
    ctx.update_app_config(|app| {
        app.mcp_server_support = false;
        app.mapping_mcp_servers
            .insert("hub".to_string(), "gh,lacks".to_string());
    });
    ctx
}

pub(super) fn lacks_message(ctx: &RequestContext) -> String {
    ctx.mcp_missing_secrets_message("lacks", &strings(&["LACKS_TOKEN"]))
}

pub(super) fn debris_repo() -> PathBuf {
    let dir = utils::temp_file("-debris-repo-", "");
    create_dir_all(&dir).unwrap();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init", "-q", "-b", "main"]);
    write(dir.join("notes.md"), "clean\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "base"]);
    write(
        dir.join("notes.md"),
        format!("clean\nstill clean\nbad {} here\n", '\u{2014}'),
    )
    .unwrap();
    git(&["add", "."]);
    dir
}

pub(super) fn debris_paths(out: &serde_json::Value) -> Vec<(String, u64)> {
    out["debris_findings"]
        .as_array()
        .unwrap_or_else(|| panic!("debris_findings missing: {out}"))
        .iter()
        .map(|f| {
            (
                f["path"].as_str().unwrap().to_string(),
                f["line"].as_u64().unwrap(),
            )
        })
        .collect()
}

pub(super) fn debris_git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

pub(super) fn debris_cli(args: &[&str]) -> std::process::Output {
    let cli = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/agents/.shared/debris.py");
    Command::new("python3")
        .arg(&cli)
        .args(args)
        .output()
        .unwrap()
}
