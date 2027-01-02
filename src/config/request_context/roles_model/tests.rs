use super::*;
use crate::client::{Model, ModelType};
use crate::config::agent::AgentConfig;
use crate::config::memory::{self, MemorySection, MemoryStore};
use crate::config::request_context::test_support::{
    ECHO_SKILL_BODY, HelperConfigDirGuard, create_test_ctx, default_app_state, enabled_names,
    fc_model, load_skill_tool_result, run_async, scope_names, windowed_model, withheld_families,
    worker_run_scope_ctx, write_global_memory_store, write_skill,
};
use crate::config::request_context::{
    Delegate, Parked, RequestContext, SYSTEM_PROMPT_SHARE_WARNINGS_PRINTED,
    system_prompt_share_warning_already_fired,
};
use crate::config::session::{Session, SystemPromptSplit};
use crate::config::skill_policy::SkillPolicy;
use crate::config::tool_scope::McpRuntime;
use crate::config::{
    Agent, AppConfig, AppState, Role, RoleLike, UiKind, UiMode, WORKSPACE_COYOTE_DIR_NAME,
    WorkingMode, paths, prompts,
};
use crate::function::jobs::JOB_FUNCTION_PREFIX;
use crate::function::user_interaction::WorkerRunGuard;
use crate::function::{Functions, skill};
use crate::supervisor::mailbox::Inbox;
use crate::testing::AtomicFlagGuard;
use crate::utils::{self, estimate_token_length, get_env_name};
use indexmap::IndexMap;
use serde_json::json;
use serial_test::serial;
use std::env;
use std::fs::{create_dir_all, write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// The guard's memory-root pin, felt the way a prompt-building test
/// feels it. `memory_config()` starts its workspace walk at the process
/// cwd, and under `cargo test` that cwd sits inside a checkout whose
/// ancestors may carry a live `.coyote/memory/MEMORY.md`; with the guard
/// up the walk starts at the guard's own workspace root instead, so no
/// workspace memory is discovered and the rendered prompt carries no
/// workspace index lines under `<facts>`. An index planted under that
/// root is what the walk then finds (the pin steers discovery rather
/// than switching it off), and dropping the guard puts the variable back.
#[test]
#[serial]
fn usage_probe_the_guard_pins_the_workspace_memory_root_and_restores_it_on_drop() {
    let key = memory::WORKSPACE_MEMORY_ROOT_TEST_ENV;
    let before = env::var_os(key);
    let workspace_root = {
        let guard = HelperConfigDirGuard::new();
        write_global_memory_store();
        let pinned = env::var_os(key).expect("memory root pinned while the guard lives");
        assert_eq!(PathBuf::from(&pinned), guard.workspace_root());
        assert_eq!(
            guard.workspace_root().join(WORKSPACE_COYOTE_DIR_NAME),
            PathBuf::from(env::var_os(get_env_name("workspace_config_dir")).unwrap()),
            "the pinned root is the parent of the pinned workspace config dir"
        );

        let mut ctx = create_test_ctx();
        ctx.update_app_config(|app| {
            app.workspace_instructions = Some(false);
            app.skills_enabled = false;
            app.memory = None;
        });
        let app = ctx.app.config.clone();
        let config = ctx.memory_config();
        assert!(config.enabled, "the guarded global store keeps memory on");
        assert!(
            config.workspace.is_none(),
            "the walk never leaves the guard's workspace root: {:?}",
            config.workspace
        );
        let role = ctx.extract_role(&app).unwrap();
        let prompt = role.prompt();
        assert!(
            prompt.contains("<facts>\n# Memory\n</facts>\n"),
            "only the global index rides in: {prompt}"
        );

        let index = paths::workspace_memory_dir_for(guard.workspace_root())
            .join(crate::config::MEMORY_INDEX_FILE_NAME);
        create_dir_all(index.parent().unwrap()).unwrap();
        write(
            &index,
            "# Workspace Memory Index\n- planted under the pinned root\n",
        )
        .unwrap();
        let config = ctx.memory_config();
        assert_eq!(
            config.workspace.as_ref().map(|w| w.workspace_root.clone()),
            Some(guard.workspace_root().to_path_buf()),
            "an index under the pinned root is the one the walk finds"
        );
        let role = ctx.extract_role(&app).unwrap();
        let prompt = role.prompt();
        assert!(
            prompt.contains("# Workspace Memory Index")
                && prompt.contains("planted under the pinned root"),
            "{prompt}"
        );
        guard.workspace_root().to_path_buf()
    };
    assert_eq!(env::var_os(key), before);
    assert!(!workspace_root.exists());
}

#[test]
fn memory_config_app_some_false_disables_via_cascade() {
    let mut ctx = create_test_ctx();

    ctx.update_app_config(|app| app.memory = Some(false));

    assert!(
        !ctx.should_inject_memory(),
        "AppConfig.memory=Some(false) must disable memory regardless of on-disk content (this is the --no-memory CLI path)"
    );
}

#[test]
fn memory_config_role_false_beats_app_true_in_cascade() {
    let mut ctx = create_test_ctx();
    ctx.update_app_config(|app| app.memory = Some(true));
    let role = Role::new("memory_off_role", "---\nmemory: false\n---\n");
    assert_eq!(role.memory(), Some(false), "metadata parser sanity check");
    ctx.role = Some(role);
    assert!(
        !ctx.should_inject_memory(),
        "Role::memory=Some(false) must win over AppConfig::memory=Some(true)"
    );
}

/// A graph agent whose graph.yaml carries `session_block` verbatim (or no
/// session block at all), with a global memory store already on disk so
/// the only variable is the block.
fn graph_agent_ctx_with_memory_store(session_block: Option<&str>) -> RequestContext {
    let index = paths::global_memory_index_file();
    create_dir_all(index.parent().unwrap()).unwrap();
    write(index, "# Memory\n").unwrap();

    let agent_name = format!(
        "test_graph_memory_{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let agent_dir = paths::agent_data_dir(&agent_name);
    create_dir_all(&agent_dir).unwrap();
    let session = session_block.unwrap_or("");
    write(
        agent_dir.join("graph.yaml"),
        format!(
            "name: {agent_name}\n{session}start: done\nnodes:\n  done:\n    type: end\n    output: ok\n"
        ),
    )
    .unwrap();

    let mut ctx = create_test_ctx();
    let app = ctx.app.config.clone();
    let abort = utils::create_abort_signal();
    run_async(ctx.use_agent(&app, &agent_name, None, abort)).unwrap();
    ctx
}

#[test]
#[serial]
fn memory_config_graph_agent_follows_the_session_block_memory_flag() {
    let _guard = HelperConfigDirGuard::new();

    let ctx = graph_agent_ctx_with_memory_store(None);
    assert!(!ctx.memory_config().enabled, "block-less graph agent");

    let ctx = graph_agent_ctx_with_memory_store(Some(
        "session:\n  chat:\n    instructions: hi\n    memory: false\n",
    ));
    assert!(
        !ctx.memory_config().enabled,
        "session block with memory off"
    );

    let ctx = graph_agent_ctx_with_memory_store(Some(
        "session:\n  chat:\n    instructions: hi\n    memory: true\n",
    ));
    assert!(
        ctx.memory_config().enabled,
        "session block with memory on and a store present"
    );
}

#[test]
#[serial]
fn memory_tools_register_for_a_graph_agent_only_when_the_block_enables_memory() {
    let _guard = HelperConfigDirGuard::new();

    let ctx = graph_agent_ctx_with_memory_store(None);
    assert!(
        !ctx.should_register_memory_tools(),
        "block-less graph agent"
    );

    let ctx = graph_agent_ctx_with_memory_store(Some(
        "session:\n  chat:\n    instructions: hi\n    memory: false\n",
    ));
    assert!(
        !ctx.should_register_memory_tools(),
        "session block with memory off"
    );

    let ctx = graph_agent_ctx_with_memory_store(Some(
        "session:\n  chat:\n    instructions: hi\n    memory: true\n",
    ));
    assert!(
        ctx.should_register_memory_tools(),
        "session block with memory on: the tools are executable in the graph's own llm nodes too"
    );
}

#[test]
fn should_register_memory_tools_false_when_function_calling_off() {
    let mut ctx = create_test_ctx();

    ctx.update_app_config(|app| {
        app.memory = Some(true);
        app.function_calling_support = false;
    });

    assert!(
        !ctx.should_register_memory_tools(),
        "memory tools must require function_calling_support even when memory itself would otherwise be enabled"
    );
}

#[test]
fn use_role_obj_sets_role() {
    let mut ctx = create_test_ctx();
    let role = Role::new("test", "test prompt");
    ctx.use_role_obj(role).unwrap();
    assert!(ctx.role.is_some());
    assert_eq!(ctx.role.as_ref().unwrap().name(), "test");
}

#[test]
fn exit_role_clears_role() {
    let mut ctx = create_test_ctx();
    let role = Role::new("test", "prompt");
    ctx.use_role_obj(role).unwrap();
    assert!(ctx.role.is_some());
    ctx.exit_role().unwrap();
    assert!(ctx.role.is_none());
}

#[test]
fn extract_role_returns_standalone_role() {
    let mut ctx = create_test_ctx();
    let app = ctx.app.config.clone();
    let role = Role::new("myrole", "my prompt");
    ctx.use_role_obj(role).unwrap();
    let extracted = ctx.extract_role(&app).unwrap();
    assert_eq!(extracted.name(), "myrole");
}

#[test]
fn extract_role_returns_default_when_nothing_active() {
    let ctx = create_test_ctx();
    let app = ctx.app.config.clone();
    let extracted = ctx.extract_role(&app).unwrap();
    assert_eq!(extracted.name(), "");
}

#[test]
fn extract_role_agent_without_reasoning_effort_inherits_app_config() {
    let mut ctx = create_test_ctx();
    ctx.agent = Some(Agent::test_new(AgentConfig {
        name: "test-agent".to_string(),
        reasoning_effort: None,
        ..AgentConfig::default()
    }));
    let app = AppConfig {
        reasoning_effort: Some("max".to_string()),
        ..AppConfig::default()
    };

    let extracted = ctx.extract_role(&app).unwrap();

    assert_eq!(extracted.reasoning_effort(), Some("max".to_string()));
}

#[test]
fn extract_role_agent_with_explicit_reasoning_effort_takes_priority_over_app_config() {
    let mut ctx = create_test_ctx();
    ctx.agent = Some(Agent::test_new(AgentConfig {
        name: "test-agent".to_string(),
        reasoning_effort: Some("low".to_string()),
        ..AgentConfig::default()
    }));
    let app = AppConfig {
        reasoning_effort: Some("max".to_string()),
        ..AppConfig::default()
    };

    let extracted = ctx.extract_role(&app).unwrap();

    assert_eq!(extracted.reasoning_effort(), Some("low".to_string()));
}

/// A session stores its System row from the extracted role, so the hint
/// stays out of it and `Input::build_messages` adds it per request.
#[test]
#[serial]
fn the_role_prompt_never_carries_the_chart_hint() {
    let _guard = HelperConfigDirGuard::new();
    let _headless = AtomicFlagGuard::set(&utils::HEADLESS, false);
    let _acp = AtomicFlagGuard::set(&utils::ACP_SERVER, false);
    let mut ctx = RequestContext::new(default_app_state(), WorkingMode::Repl);
    ctx.update_app_config(|app| {
        app.ui = Some(UiMode::Tui);
        app.tui_chart_hint = true;
    });
    assert_eq!(ctx.ui_kind(), UiKind::Tui);

    let app = ctx.app.config.clone();
    assert!(
        !ctx.extract_role(&app)
            .unwrap()
            .prompt()
            .contains(crate::config::input::TUI_CHART_HINT)
    );
}

#[test]
#[serial]
fn extract_role_records_a_memoryless_split_when_memory_is_off() {
    let _guard = HelperConfigDirGuard::new();
    write_global_memory_store();
    let app = AppState::test_with(|config| config.memory = Some(false));
    let ctx = RequestContext::new(app, WorkingMode::Cmd);
    let app = ctx.app.config.clone();

    ctx.extract_role(&app).unwrap();
    let split = ctx.system_prompt_split.lock().unwrap();
    assert_eq!((split.memory_tokens, split.instructions_tokens), (0, 0));
}

#[test]
#[serial]
fn memory_role_tokens_pins_the_role_prompt_estimate() {
    let _guard = HelperConfigDirGuard::new();
    let app = AppState::test_with(|config| {
        config.memory = Some(false);
        config.workspace_instructions = Some(false);
        config.function_calling_support = false;
    });
    let mut ctx = RequestContext::new(app, WorkingMode::Cmd);
    let prompt = "You are a careful reviewer of pull requests.";
    ctx.role = Some(Role::new("pinned", prompt));
    let app = ctx.app.config.clone();

    assert_eq!(ctx.extract_role(&app).unwrap().prompt(), prompt);
    let split = ctx.system_prompt_split.lock().unwrap();
    assert_eq!(split.role_tokens, estimate_token_length(prompt));
    assert_eq!((split.memory_tokens, split.instructions_tokens), (0, 0));
}

#[test]
fn memory_system_prompt_share_warning_fires_only_above_a_quarter_of_the_window() {
    let split = |memory_tokens| SystemPromptSplit {
        role_tokens: 100,
        memory_tokens,
        instructions_tokens: 0,
        truncated: None,
    };
    assert_eq!(system_prompt_share_warning(&split(150), Some(1_000)), None);
    assert_eq!(system_prompt_share_warning(&split(159), Some(1_000)), None);
    assert_eq!(
        system_prompt_share_warning(&split(160), Some(1_000)).as_deref(),
        Some(
            "system prompt is at least 26% of the model window (160 memory tokens); prune memory or lower memory_facts_cap"
        )
    );
    assert_eq!(system_prompt_share_warning(&split(0), Some(1_000)), None);
    assert_eq!(system_prompt_share_warning(&split(10_000), None), None);
    assert_eq!(system_prompt_share_warning(&split(10_000), Some(0)), None);
}

#[test]
#[serial]
fn memory_extract_role_prints_the_share_warning_once_per_process() {
    let _guard = HelperConfigDirGuard::new();
    write_global_memory_store();
    let mut ctx = create_test_ctx();
    let mut role = Role::new("windowed", "prompt");
    role.set_model(windowed_model(100));
    ctx.role = Some(role);
    let app = ctx.app.config.clone();
    let printed =
        || SYSTEM_PROMPT_SHARE_WARNINGS_PRINTED.load(std::sync::atomic::Ordering::Relaxed);
    let already_fired = system_prompt_share_warning_already_fired();
    let before = printed();

    ctx.extract_role(&app).unwrap();
    let split = ctx.system_prompt_split.lock().unwrap();
    assert!(
        system_prompt_share_warning(&split, Some(100)).is_some(),
        "{split:?}"
    );
    let expected = if already_fired { before } else { before + 1 };
    assert_eq!(printed(), expected);
    assert!(system_prompt_share_warning_already_fired());

    ctx.extract_role(&app).unwrap();
    assert_eq!(printed(), expected);
}

#[test]
fn should_inject_skill_instructions_requires_function_calling() {
    let app = AppConfig {
        function_calling_support: false,
        ..AppConfig::default()
    };

    let policy = SkillPolicy {
        skills_enabled: true,
        enabled: ["a".to_string()].into_iter().collect(),
        compatible_enabled: ["a".to_string()].into_iter().collect(),
        explicit_allowlist: false,
    };

    assert!(!should_inject_skill_instructions(&app, &policy));
}

#[test]
fn should_inject_skill_instructions_requires_skills_enabled() {
    let app = AppConfig {
        function_calling_support: true,
        ..AppConfig::default()
    };

    let policy = SkillPolicy {
        skills_enabled: false,
        enabled: ["a".to_string()].into_iter().collect(),
        compatible_enabled: ["a".to_string()].into_iter().collect(),
        explicit_allowlist: false,
    };

    assert!(!should_inject_skill_instructions(&app, &policy));
}

#[test]
fn should_inject_skill_instructions_suppresses_when_no_compatible_skills() {
    let app = AppConfig {
        function_calling_support: true,
        ..AppConfig::default()
    };

    // `enabled` has names, but none survive the compatibility filter — hint must suppress.
    let policy = SkillPolicy {
        skills_enabled: true,
        enabled: ["a".to_string()].into_iter().collect(),
        compatible_enabled: Default::default(),
        explicit_allowlist: false,
    };

    assert!(!should_inject_skill_instructions(&app, &policy));
}

#[test]
fn should_inject_skill_instructions_when_all_conditions_met() {
    let app = AppConfig {
        function_calling_support: true,
        ..AppConfig::default()
    };

    let policy = SkillPolicy {
        skills_enabled: true,
        enabled: ["a".to_string()].into_iter().collect(),
        compatible_enabled: ["a".to_string()].into_iter().collect(),
        explicit_allowlist: false,
    };

    assert!(should_inject_skill_instructions(&app, &policy));
}

#[test]
fn skill_instructions_config_falls_back_to_app_default() {
    let ctx = create_test_ctx();

    let cfg = ctx.skill_instructions_config();

    assert!(cfg.inject);
    assert!(cfg.instructions.is_none());
}

#[test]
fn skill_instructions_config_respects_role_disable() {
    let mut ctx = create_test_ctx();
    let role = Role::new("r", "---\ninject_skill_instructions: false\n---\nhello");
    ctx.use_role_obj(role).unwrap();

    let cfg = ctx.skill_instructions_config();

    assert!(!cfg.inject);
}

#[test]
fn skill_instructions_config_session_overrides_role() {
    let mut ctx = create_test_ctx();
    let role = Role::new("r", "---\ninject_skill_instructions: false\n---\nhello");
    ctx.use_role_obj(role).unwrap();
    let mut session = Session::default();
    session.set_inject_skill_instructions(Some(true));
    session.set_skill_instructions(Some("custom hint".into()));
    ctx.session = Some(session);

    let cfg = ctx.skill_instructions_config();

    assert!(cfg.inject);
    assert_eq!(cfg.instructions.as_deref(), Some("custom hint"));
}

#[test]
fn skill_instructions_config_follows_the_chat_agent() {
    let mut ctx = create_test_ctx();
    ctx.agent = Some(Agent::test_new(AgentConfig {
        name: "graph-agent".to_string(),
        inject_skill_instructions: true,
        skill_instructions: Some("graph hint".to_string()),
        ..AgentConfig::default()
    }));
    ctx.delegate = Some(Delegate {
        name: "helper".to_string(),
        agent: Agent::test_new(AgentConfig {
            name: "helper".to_string(),
            inject_skill_instructions: false,
            skill_instructions: Some("helper hint".to_string()),
            ..AgentConfig::default()
        }),
        functions: Functions::default(),
        mcp_runtime: McpRuntime::default(),
        rag: None,
        rag_key: None,
        parked: None,
        interactive: true,
    });

    let cfg = ctx.skill_instructions_config();
    assert!(!cfg.inject);
    assert_eq!(cfg.instructions.as_deref(), Some("helper hint"));

    ctx.delegate.as_mut().unwrap().parked = Some(Parked {
        functions: Functions::default(),
        mcp_runtime: McpRuntime::default(),
        rag: None,
        rag_key: None,
    });
    let cfg = ctx.skill_instructions_config();
    assert!(cfg.inject);
    assert_eq!(cfg.instructions.as_deref(), Some("graph hint"));
}

#[test]
#[serial]
fn a_worker_run_scope_declares_no_memory_rag_or_mesh_tool() {
    let _guard = HelperConfigDirGuard::new();
    let _worker = WorkerRunGuard::set(true);
    let mut ctx = worker_run_scope_ctx();

    assert!(!ctx.should_register_memory_tools());
    let declared = scope_names(&ctx);
    assert!(
        withheld_families(declared.clone()).is_empty(),
        "{declared:?}"
    );
    assert!(
        declared
            .iter()
            .any(|name| name.starts_with(JOB_FUNCTION_PREFIX))
    );

    // A declaration that bypasses the `append_*` calls is still never selected.
    let bypassing = crate::function::memory::memory_function_declarations()
        .into_iter()
        .chain(crate::function::rag_query::rag_query_function_declarations())
        .chain(crate::function::mesh::mesh_function_declarations());
    for declaration in bypassing {
        ctx.tool_scope.functions.append_declaration(declaration);
    }
    let selected = enabled_names(&ctx);
    assert!(
        withheld_families(selected.clone()).is_empty(),
        "{selected:?}"
    );
    assert!(
        selected
            .iter()
            .any(|name| name.starts_with(JOB_FUNCTION_PREFIX))
    );
}

#[test]
fn handle_skill_tool_returns_error_when_skills_disabled() {
    let mut ctx = create_test_ctx();
    let role = Role::new("r", "---\nskills_enabled: false\n---\np");
    ctx.use_role_obj(role).unwrap();

    let result = run_async(skill::handle_skill_tool(
        &mut ctx,
        "skill__list",
        &json!({}),
    ))
    .unwrap();

    assert!(
        result.get("error").is_some(),
        "Expected error when skills are disabled, got: {result:?}"
    );
}

#[test]
fn continue_policy_needs_function_calling_and_auto_continue() {
    let cases = [
        ("function calling off", false, true, false),
        ("auto_continue off", true, false, false),
        ("both on", true, true, true),
    ];
    for (name, function_calling, auto_continue, enabled) in cases {
        let mut ctx = create_test_ctx();
        ctx.update_app_config(|app| {
            app.function_calling_support = function_calling;
            app.auto_continue = auto_continue;
            app.max_auto_continues = 7;
        });

        let policy = ctx.continue_policy();

        assert_eq!(policy.enabled, enabled, "{name}");
        assert_eq!(policy.max, 7, "{name}");
    }
}

#[test]
fn continue_policy_prompt_falls_back_to_the_default() {
    let mut ctx = create_test_ctx();
    assert_eq!(
        ctx.continue_policy().prompt,
        prompts::DEFAULT_CONTINUATION_PROMPT
    );

    ctx.update_app_config(|app| app.continuation_prompt = Some("Keep going".to_string()));

    assert_eq!(ctx.continue_policy().prompt, "Keep going");
}

#[test]
#[serial]
fn sessionless_skill_load_appends_the_body_to_the_next_system_prompt() {
    let _guard = HelperConfigDirGuard::new();
    write_skill("grants-echo", "enabled_tools: echo_tool", ECHO_SKILL_BODY);
    let mut ctx = create_test_ctx();

    let load = load_skill_tool_result(&mut ctx, "grants-echo");

    assert!(
        load.output["instructions"]
            .as_str()
            .unwrap()
            .contains(ECHO_SKILL_BODY)
    );
    let app = ctx.app.config.clone();
    assert!(
        ctx.extract_role(&app)
            .unwrap()
            .prompt()
            .contains(ECHO_SKILL_BODY)
    );
}

#[test]
fn role_like_mut_returns_none_when_empty() {
    let mut ctx = create_test_ctx();
    assert!(ctx.role_like_mut().is_none());
}

#[test]
fn role_like_mut_returns_role_when_only_role() {
    let mut ctx = create_test_ctx();
    ctx.role = Some(Role::new("r", "p"));
    assert!(ctx.role_like_mut().is_some());
}

#[test]
fn role_like_mut_prefers_session_over_role() {
    let mut ctx = create_test_ctx();
    ctx.role = Some(Role::new("r", "p"));
    ctx.session = Some(Session::default());
    let rl = ctx.role_like_mut().unwrap();
    rl.set_temperature(Some(0.5));
    assert_eq!(ctx.session.as_ref().unwrap().temperature(), Some(0.5));
}

/// The workspace memory pin is process-global, so this passes whether
/// or not forks and children copy anything; it trips if per-context
/// memory discovery state comes back and a copy drops it.
#[test]
#[serial]
fn forks_and_children_resolve_the_pinned_workspace_memory() {
    let guard = HelperConfigDirGuard::new();
    let workspace_index = paths::workspace_memory_index_file_for(guard.workspace_root());
    create_dir_all(workspace_index.parent().unwrap()).unwrap();
    write(workspace_index, "# Workspace Memory\n").unwrap();
    let expected_dir = MemoryStore::new(guard.workspace_root())
        .workspace
        .map(|w| w.dir);
    assert!(expected_dir.is_some());

    let ctx = create_test_ctx();
    let fork = ctx.fork_for_branch();
    let child = RequestContext::new_for_child(
        Arc::clone(&ctx.app),
        &ctx,
        1,
        Arc::new(Inbox::new()),
        "agent_child_1".to_string(),
    );

    for copy in [&ctx, &fork, &child] {
        let config = copy.memory_config();
        assert!(config.enabled);
        assert_eq!(config.workspace.map(|w| w.dir), expected_dir);
    }
}

#[test]
#[serial]
fn use_role_obj_and_exit_role_full_cycle() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();

    ctx.use_role_obj(Role::new("test-role", "test prompt"))
        .unwrap();
    assert!(ctx.role.is_some());
    assert_eq!(ctx.role.as_ref().unwrap().name(), "test-role");

    let _ = ctx.exit_role();
    assert!(ctx.role.is_none());
}

#[test]
#[serial]
fn use_role_obj_twice_replaces_role() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();

    ctx.use_role_obj(Role::new("first", "prompt 1")).unwrap();
    assert_eq!(ctx.role.as_ref().unwrap().name(), "first");

    ctx.use_role_obj(Role::new("second", "prompt 2")).unwrap();
    assert_eq!(ctx.role.as_ref().unwrap().name(), "second");
}

/// The defensive arm: a `chat.model` that no longer resolves falls back to
/// the role's model, so the cap follows whatever the role can do.
#[test]
fn graph_chat_model_supports_fc_falls_back_to_the_role_model_when_chat_model_is_unresolvable() {
    use crate::graph::types::{ChatBlock, SessionBlock};

    let mut ctx = create_test_ctx();
    let mut agent = Agent::test_new(AgentConfig {
        name: "test-agent".to_string(),
        ..AgentConfig::default()
    });
    agent.set_graph_session(Some(SessionBlock {
        expose: Vec::new(),
        route: None,
        chat: ChatBlock {
            model: Some("nope:x".to_string()),
            instructions: Some("hi".to_string()),
            memory: true,
            tools: Vec::new(),
            agent: None,
            variables: IndexMap::new(),
        },
    }));
    ctx.agent = Some(agent);
    let app = ctx.app.config.clone();
    assert!(Model::retrieve_model(&app, "nope:x", ModelType::Chat).is_err());

    let mut role = Role::default();
    role.set_model(fc_model("agent-model"));
    assert!(ctx.graph_chat_model_supports_fc(&app, &role));

    role.set_model(Model::retrieve_model(&app, "test-seeded:plain", ModelType::Chat).unwrap());
    assert!(!ctx.graph_chat_model_supports_fc(&app, &role));

    // A parked delegate answers instead: a config agent has no block, so
    // the role's model is not consulted. Swapped in, `agent` answers.
    ctx.delegate = Some(Delegate {
        name: "helper".to_string(),
        agent: Agent::test_new(AgentConfig {
            name: "helper".to_string(),
            ..AgentConfig::default()
        }),
        functions: Functions::default(),
        mcp_runtime: McpRuntime::default(),
        rag: None,
        rag_key: None,
        parked: None,
        interactive: true,
    });
    assert!(ctx.graph_chat_model_supports_fc(&app, &role));
    ctx.delegate.as_mut().unwrap().parked = Some(Parked {
        functions: Functions::default(),
        mcp_runtime: McpRuntime::default(),
        rag: None,
        rag_key: None,
    });
    assert!(!ctx.graph_chat_model_supports_fc(&app, &role));
}

#[test]
fn memory_section_notice_counts_an_untruncated_section() {
    let section = MemorySection {
        text: String::new(),
        facts_chars: 154,
        catalogue_chars: 71,
        truncated: None,
    };
    assert_eq!(
        memory_section_notice(&section, 4_000),
        "memory: 154 fact chars + 71 catalogue chars injected under memory_facts_cap=4000"
    );
}

#[test]
fn memory_section_notice_reports_the_cut_and_points_at_lint() {
    let section = MemorySection {
        text: String::new(),
        facts_chars: 154,
        catalogue_chars: 24_435,
        truncated: Some(memory::Truncated {
            lines: 338,
            chars: 20_618,
            global_lines: 338,
            workspace_lines: 0,
        }),
    };
    assert_eq!(
        memory_section_notice(&section, 4_000),
        "memory: 154 fact chars + 24435 catalogue chars; 338 lines / 20618 chars \
             truncated at memory_facts_cap=4000 (global 338, workspace 0); run memory__lint"
    );
}
