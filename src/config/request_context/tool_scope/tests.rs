use crate::config::agent::AgentConfig;
use crate::config::child_sessions::{self, ChildMeta};
use crate::config::request_context::test_support::{
    ALL_MESH_TOOLS, HelperConfigDirGuard, add_turn, all_tool_names, allowlisted_skill_session_ctx,
    app_state_with_mcp_config, attach_uid_root, body_copies, claude_body, cmd_available,
    create_test_ctx, declare_mesh_tools, gh_get_only_map, lacks_message, load_echo_skill,
    loaded_session_ctx, make_running_job, mcp_app_state, mcp_app_state_with_blocked,
    mesh_tool_names, retention_time, run_async, selected_mesh_tools, strings, test_decl,
    tools_only_features, yaml_rag,
};
use crate::config::request_context::{RequestContext, mesh_tools_available};
use crate::config::session::Session;
use crate::config::skill::Skill;
use crate::config::{Agent, AppConfig, AppState, Input, Role, RoleLike, WorkingMode, paths};
use crate::function::rag_query::RAG_FUNCTION_PREFIX;
use crate::function::todo::TODO_FUNCTION_PREFIX;
use crate::function::{FunctionDeclaration, ToolCall, skill};
use crate::mcp::{McpServerFeatures, is_mcp_meta_function};
use crate::supervisor::mailbox::Inbox;
use crate::supervisor::{AgentExitStatus, AgentHandle, AgentResult, Supervisor};
use crate::testing::{install_log_collector, warn_snapshot};
use crate::utils;
use crate::utils::process::ProcessStamp;
use anyhow::Result;
use parking_lot::RwLock;
use serde_json::json;
use serial_test::serial;
use std::fs::{create_dir_all, write};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[test]
#[serial]
fn rebuild_tool_scope_mcp_disabled_skips_servers() {
    let _guard = HelperConfigDirGuard::new();
    let app_state = app_state_with_mcp_config(false, &["github", "slack"]);
    let mut ctx = RequestContext::new(app_state, WorkingMode::Cmd);
    let app = ctx.app.config.clone();
    let abort = utils::create_abort_signal();

    run_async(ctx.rebuild_tool_scope(&app, Some(vec!["all".to_string()]), abort)).unwrap();

    assert!(ctx.tool_scope.mcp_runtime.is_empty());
}

#[test]
#[serial]
fn rebuild_tool_scope_no_enabled_servers_yields_empty_runtime() {
    let _guard = HelperConfigDirGuard::new();
    let app_state = app_state_with_mcp_config(true, &["github"]);
    let mut ctx = RequestContext::new(app_state, WorkingMode::Cmd);
    let app = ctx.app.config.clone();
    let abort = utils::create_abort_signal();

    run_async(ctx.rebuild_tool_scope(&app, None, abort)).unwrap();

    assert!(ctx.tool_scope.mcp_runtime.is_empty());
}

#[test]
#[serial]
fn rebuild_tool_scope_no_mcp_config_yields_empty_runtime() {
    let _guard = HelperConfigDirGuard::new();
    let app_state = app_state_with_mcp_config(true, &[]);
    let mut ctx = RequestContext::new(app_state, WorkingMode::Cmd);
    let app = ctx.app.config.clone();
    let abort = utils::create_abort_signal();

    run_async(ctx.rebuild_tool_scope(&app, Some(vec!["all".to_string()]), abort)).unwrap();

    assert!(ctx.tool_scope.mcp_runtime.is_empty());
}

#[test]
#[serial]
fn rebuild_tool_scope_preserves_tool_tracker() {
    let _guard = HelperConfigDirGuard::new();
    let app_state = app_state_with_mcp_config(false, &[]);
    let mut ctx = RequestContext::new(app_state, WorkingMode::Cmd);
    let dummy = ToolCall {
        name: "test_tool".to_string(),
        ..Default::default()
    };
    ctx.tool_scope.tool_tracker.record_call(dummy);

    let app = ctx.app.config.clone();
    let abort = utils::create_abort_signal();
    run_async(ctx.rebuild_tool_scope(&app, None, abort)).unwrap();

    let check_call = ToolCall {
        name: "test_tool".to_string(),
        ..Default::default()
    };
    assert!(
        ctx.tool_scope
            .tool_tracker
            .check_loop(&check_call)
            .is_none()
    );
}

#[test]
#[serial]
fn rebuild_tool_scope_repl_mode_appends_user_interaction_functions() {
    let _guard = HelperConfigDirGuard::new();
    let app_state = app_state_with_mcp_config(false, &[]);
    let mut ctx = RequestContext::new(app_state, WorkingMode::Repl);
    let app = ctx.app.config.clone();
    let abort = utils::create_abort_signal();

    run_async(ctx.rebuild_tool_scope(&app, None, abort)).unwrap();

    let names: Vec<String> = ctx
        .tool_scope
        .functions
        .declarations()
        .iter()
        .map(|f| f.name.clone())
        .collect();
    assert!(
        names.iter().any(|n| n.starts_with("user__")),
        "REPL mode should include user interaction functions, got: {names:?}"
    );
}

#[test]
#[serial]
fn rebuild_tool_scope_cmd_mode_no_user_interaction_functions() {
    let _guard = HelperConfigDirGuard::new();
    let app_state = app_state_with_mcp_config(false, &[]);
    let mut ctx = RequestContext::new(app_state, WorkingMode::Cmd);
    let app = ctx.app.config.clone();
    let abort = utils::create_abort_signal();

    run_async(ctx.rebuild_tool_scope(&app, None, abort)).unwrap();

    let names: Vec<String> = ctx
        .tool_scope
        .functions
        .declarations()
        .iter()
        .map(|f| f.name.clone())
        .collect();
    assert!(
        !names.iter().any(|n| n.starts_with("user__")),
        "CMD mode should NOT include user interaction functions, got: {names:?}"
    );
}

#[test]
fn select_functions_returns_none_when_no_tools_enabled() {
    let ctx = create_test_ctx();
    let role = Role::default();
    assert!(ctx.select_functions(&role).is_none());
}

#[test]
fn select_functions_returns_none_when_function_calling_disabled() {
    let app_state = AppState::test_with(|config| config.function_calling_support = false);
    let ctx = RequestContext::new(app_state, WorkingMode::Cmd);
    let mut role = Role::new("r", "p");
    role.set_enabled_tools(Some(vec!["all".to_string()]));
    assert!(ctx.select_functions(&role).is_none());
}

#[test]
fn select_functions_hides_job_functions_without_backgroundable_tools() {
    let mut ctx = create_test_ctx();
    ctx.tool_scope.functions.append_job_functions();

    assert!(
        ctx.select_functions(&Role::default()).is_none(),
        "job__ tools must not be declared when nothing backgroundable is declared"
    );
}

#[test]
fn select_functions_keeps_job_tools_when_filter_includes_backgroundable_tool() {
    let mut ctx = create_test_ctx();
    ctx.tool_scope.functions.append_job_functions();
    ctx.tool_scope
        .functions
        .append_declaration(test_decl("my_build_tool"));

    let mut role = Role::new("r", "p");
    role.set_enabled_tools(Some(vec!["my_build_tool".to_string()]));

    let fns = ctx.select_functions(&role).unwrap();
    assert!(
        fns.iter().any(|f| f.name == "job__start"),
        "job__ tools must survive a role tool filter that declares a backgroundable tool"
    );
}

#[test]
fn select_functions_hides_job_tools_when_filter_has_only_non_backgroundable_tools() {
    let mut ctx = create_test_ctx();
    ctx.tool_scope.functions.append_job_functions();
    ctx.tool_scope
        .functions
        .append_declaration(test_decl("fs_cat"));

    let mut role = Role::new("r", "p");
    role.set_enabled_tools(Some(vec!["fs_cat".to_string()]));

    let fns = ctx.select_functions(&role).unwrap();
    assert!(
        !fns.iter().any(|f| f.name.starts_with("job__")),
        "job__ tools must be hidden when no declared tool is backgroundable"
    );
}

#[test]
fn select_enabled_functions_passes_the_mesh_tools_through_by_default() {
    let mut ctx = create_test_ctx();
    declare_mesh_tools(&mut ctx);

    let selected: Vec<String> = ctx
        .select_enabled_functions(&Role::new("r", "p"))
        .into_iter()
        .map(|f| f.name)
        .collect();

    assert_eq!(selected, ALL_MESH_TOOLS);
}

#[test]
#[serial]
fn rebuild_tool_scope_gates_job_functions_on_jobs_enabled() {
    let _guard = HelperConfigDirGuard::new();
    let app_state = app_state_with_mcp_config(false, &[]);
    let mut ctx = RequestContext::new(app_state, WorkingMode::Cmd);
    let app = ctx.app.config.clone();
    let abort = utils::create_abort_signal();

    run_async(ctx.rebuild_tool_scope(&app, None, abort.clone())).unwrap();
    assert!(ctx.tool_scope.functions.contains("job__start"));

    let jobs_off = AppConfig {
        max_concurrent_jobs: Some(0),
        ..(*app).clone()
    };
    run_async(ctx.rebuild_tool_scope(&jobs_off, None, abort.clone())).unwrap();
    assert!(
        !ctx.tool_scope
            .functions
            .declarations()
            .iter()
            .any(|f| f.name.starts_with("job__"))
    );

    let fc_off = AppConfig {
        function_calling_support: false,
        ..(*app).clone()
    };
    run_async(ctx.rebuild_tool_scope(&fc_off, None, abort)).unwrap();
    assert!(
        !ctx.tool_scope
            .functions
            .declarations()
            .iter()
            .any(|f| f.name.starts_with("job__"))
    );
}

#[test]
#[serial]
fn rebuild_tool_scope_withholds_the_rag_tools_from_a_builtin_agent() {
    let _guard = HelperConfigDirGuard::new();
    let app_state = app_state_with_mcp_config(false, &[]);
    let mut ctx = RequestContext::new(app_state, WorkingMode::Cmd);
    let app = ctx.app.config.clone();
    ctx.rag = Some(yaml_rag("rag-gate"));

    for (name, expected) in [("plain", true), ("envoy", false)] {
        ctx.agent = Some(Agent::test_new(AgentConfig {
            name: name.into(),
            ..Default::default()
        }));
        run_async(ctx.rebuild_tool_scope(&app, None, utils::create_abort_signal())).unwrap();
        let has_rag = ctx
            .tool_scope
            .functions
            .declarations()
            .iter()
            .any(|f| f.name.starts_with(RAG_FUNCTION_PREFIX));
        assert_eq!(has_rag, expected, "{name}");
    }
}

#[test]
fn select_functions_all_enabled_tools_returns_all_non_mcp() {
    let mut ctx = create_test_ctx();
    ctx.update_app_config(|app| app.auto_continue = true);
    ctx.tool_scope.functions.append_todo_functions();
    ctx.tool_scope.functions.append_user_interaction_functions();

    let mut role = Role::new("r", "p");
    role.set_enabled_tools(Some(vec!["all".to_string()]));

    let fns = ctx.select_functions(&role).unwrap();
    let names: Vec<&str> = fns.iter().map(|f| f.name.as_str()).collect();
    assert!(names.contains(&"todo__init"));
    assert!(names.contains(&"user__select"));
}

#[test]
fn select_functions_comma_separated_filters() {
    let mut ctx = create_test_ctx();
    ctx.tool_scope.functions.append_memory_functions();

    let mut role = Role::new("r", "p");
    role.set_enabled_tools(Some(vec![
        "memory__read".to_string(),
        "memory__write".to_string(),
    ]));

    let fns = ctx.select_functions(&role).unwrap();
    let names: Vec<&str> = fns.iter().map(|f| f.name.as_str()).collect();
    assert!(names.contains(&"memory__read"));
    assert!(names.contains(&"memory__write"));
    assert!(!names.contains(&"memory__list"));
}

#[test]
fn select_functions_strips_todo_pause_without_session() {
    let mut ctx = create_test_ctx();
    ctx.update_app_config(|app| app.auto_continue = true);
    ctx.tool_scope.functions.append_todo_functions();
    let mut role = Role::new("r", "p");
    role.set_enabled_tools(Some(vec!["all".to_string()]));

    let fns = ctx.select_functions(&role).unwrap();
    let names: Vec<&str> = fns.iter().map(|f| f.name.as_str()).collect();
    assert!(!names.contains(&"todo__pause"));
    assert!(names.contains(&"todo__init"));

    ctx.session = Some(Session::default());
    let fns = ctx.select_functions(&role).unwrap();
    let names: Vec<&str> = fns.iter().map(|f| f.name.as_str()).collect();
    assert!(names.contains(&"todo__pause"));
}

#[test]
fn select_functions_offers_no_todo_tools_while_auto_continue_is_off() {
    let mut ctx = create_test_ctx();
    ctx.update_app_config(|app| app.auto_continue = false);
    ctx.tool_scope.functions.append_todo_functions();
    ctx.tool_scope.functions.append_user_interaction_functions();
    let mut role = Role::new("r", "p");
    role.set_enabled_tools(Some(vec!["all".to_string()]));

    let fns = ctx.select_functions(&role).unwrap();
    let names: Vec<&str> = fns.iter().map(|f| f.name.as_str()).collect();
    assert!(names.contains(&"user__select"));
    assert!(!names.iter().any(|name| name.starts_with("todo__")));

    ctx.update_app_config(|app| app.auto_continue = true);
    let fns = ctx.select_functions(&role).unwrap();
    let names: Vec<&str> = fns.iter().map(|f| f.name.as_str()).collect();
    assert!(names.contains(&"todo__init"));
}

#[test]
fn select_functions_re_adds_skill_tools_when_role_skills_enabled_unset() {
    let mut ctx = create_test_ctx();
    ctx.tool_scope.functions.append_skill_functions();

    let mut role = Role::new("r", "p");
    role.set_enabled_tools(Some(vec!["foo".to_string()]));

    let fns = ctx.select_functions(&role).unwrap();
    let names: Vec<&str> = fns.iter().map(|f| f.name.as_str()).collect();
    assert!(names.contains(&"skill__list"));
    assert!(names.contains(&"skill__load"));
    assert!(names.contains(&"skill__unload"));
}

#[test]
fn select_functions_suppresses_skill_tools_when_role_skills_enabled_false() {
    let mut ctx = create_test_ctx();
    ctx.update_app_config(|app| app.auto_continue = true);
    ctx.tool_scope.functions.append_skill_functions();
    ctx.tool_scope.functions.append_todo_functions();

    let mut role = Role::new("r", "---\nskills_enabled: false\n---\np");
    role.set_enabled_tools(Some(vec!["todo__init".to_string()]));

    let fns = ctx.select_functions(&role).unwrap();
    let names: Vec<&str> = fns.iter().map(|f| f.name.as_str()).collect();
    assert!(names.contains(&"todo__init"));
    assert!(!names.contains(&"skill__list"));
    assert!(!names.contains(&"skill__load"));
    assert!(!names.contains(&"skill__unload"));
}

#[test]
fn select_functions_still_re_adds_user_tools_when_role_skills_enabled_false() {
    let mut ctx = create_test_ctx();
    ctx.tool_scope.functions.append_user_interaction_functions();
    ctx.tool_scope.functions.append_skill_functions();

    let mut role = Role::new("r", "---\nskills_enabled: false\n---\np");
    role.set_enabled_tools(Some(vec!["foo".to_string()]));

    let fns = ctx.select_functions(&role).unwrap();
    let names: Vec<&str> = fns.iter().map(|f| f.name.as_str()).collect();
    assert!(names.contains(&"user__select"));
    assert!(!names.contains(&"skill__list"));
}

#[test]
fn select_functions_all_enabled_tools_exposes_user_tools_despite_node_flag() {
    // `all` is a role/session `enabled_tools` semantic — graph llm nodes
    // cannot declare it (validate_tools_subset rejects it at run()). The
    // flag being set documents that the `all` expansion path bypasses the
    // in-node gate by design.
    let mut ctx = create_test_ctx();
    ctx.tool_scope.functions.append_user_interaction_functions();
    ctx.in_graph_llm_node = true;

    let mut role = Role::new("r", "p");
    role.set_enabled_tools(Some(vec!["all".to_string()]));

    let fns = ctx.select_functions(&role).unwrap();
    let names: Vec<&str> = fns.iter().map(|f| f.name.as_str()).collect();
    assert!(
        names.contains(&"user__select"),
        "`all` enabled_tools must expose user tools even inside a node, got: {names:?}"
    );
}

#[test]
fn select_functions_graph_llm_node_suppresses_user_tools_without_agent() {
    let mut ctx = create_test_ctx();
    ctx.tool_scope.functions.append_user_interaction_functions();

    let mut role = Role::new("r", "p");
    role.set_enabled_tools(Some(vec!["foo".to_string()]));

    ctx.in_graph_llm_node = true;
    assert!(
        ctx.select_functions(&role).is_none(),
        "user__ tools must not leak into a graph llm node without an agent"
    );

    ctx.in_graph_llm_node = false;
    let fns = ctx.select_functions(&role).unwrap();
    let names: Vec<&str> = fns.iter().map(|f| f.name.as_str()).collect();
    assert!(names.contains(&"user__select"));
}

#[test]
fn select_functions_graph_llm_node_suppresses_todo_tools_without_agent() {
    let mut ctx = create_test_ctx();
    ctx.update_app_config(|app| app.auto_continue = true);
    ctx.tool_scope.functions.append_todo_functions();

    let mut role = Role::new("r", "p");
    role.set_enabled_tools(Some(vec!["foo".to_string()]));

    ctx.in_graph_llm_node = true;
    assert!(
        ctx.select_functions(&role).is_none(),
        "todo__ tools must not leak into a graph llm node without an agent"
    );

    ctx.in_graph_llm_node = false;
    let fns = ctx.select_functions(&role).unwrap();
    let names: Vec<&str> = fns.iter().map(|f| f.name.as_str()).collect();
    assert!(names.contains(&"todo__init"));
}

#[test]
fn select_functions_graph_llm_node_drops_todo_tools_named_through_a_tool_alias() {
    let mut ctx = create_test_ctx();
    ctx.update_app_config(|app| {
        app.mapping_tools
            .insert("planning".to_string(), "todo__init,todo__add".to_string());
    });
    ctx.agent = Some(Agent::test_new(AgentConfig {
        auto_continue: true,
        ..AgentConfig::default()
    }));
    ctx.tool_scope.functions.append_todo_functions();
    ctx.tool_scope.functions.append_user_interaction_functions();

    let mut role = Role::new("r", "p");
    role.set_enabled_tools(Some(vec![
        "planning".to_string(),
        "user__select".to_string(),
    ]));

    ctx.in_graph_llm_node = true;
    let fns = ctx.select_functions(&role).unwrap();
    let names: Vec<&str> = fns.iter().map(|f| f.name.as_str()).collect();
    assert!(
        !names.iter().any(|n| n.starts_with(TODO_FUNCTION_PREFIX)),
        "{names:?}"
    );
    assert!(names.contains(&"user__select"), "{names:?}");

    ctx.in_graph_llm_node = false;
    let fns = ctx.select_functions(&role).unwrap();
    let names: Vec<&str> = fns.iter().map(|f| f.name.as_str()).collect();
    assert!(names.contains(&"todo__init"), "{names:?}");
}

#[test]
fn select_functions_offers_a_builtin_agent_no_todo_tools() {
    let mut ctx = create_test_ctx();
    ctx.update_app_config(|app| app.auto_continue = true);
    let mut agent = Agent::test_new(AgentConfig {
        name: "envoy".into(),
        auto_continue: true,
        ..AgentConfig::default()
    });
    assert!(agent.is_builtin());
    agent.functions_mut().append_todo_functions();
    agent.functions_mut().append_user_interaction_functions();
    ctx.agent = Some(agent);
    ctx.session = Some(Session::default());

    let names: Vec<String> = ctx
        .select_functions(&Role::new("r", "p"))
        .unwrap_or_default()
        .into_iter()
        .map(|f| f.name)
        .collect();
    assert!(
        !names.iter().any(|n| n.starts_with(TODO_FUNCTION_PREFIX)),
        "{names:?}"
    );
    assert!(names.iter().any(|n| n == "user__select"), "{names:?}");
}

#[test]
fn select_functions_graph_llm_node_suppresses_mesh_tools_without_agent() {
    let mut ctx = create_test_ctx();
    declare_mesh_tools(&mut ctx);

    let mut role = Role::new("r", "p");
    role.set_enabled_tools(Some(vec!["foo".to_string()]));

    ctx.in_graph_llm_node = true;
    assert!(
        ctx.select_functions(&role).is_none(),
        "mesh__ tools must not leak into a graph llm node without an agent"
    );

    ctx.in_graph_llm_node = false;
    let names: Vec<String> = ctx
        .select_functions(&role)
        .unwrap()
        .into_iter()
        .map(|f| f.name)
        .collect();
    assert_eq!(names, ALL_MESH_TOOLS);
}

#[test]
fn select_enabled_mcp_servers_returns_empty_when_mcp_disabled() {
    let app_state = AppState::test_with(|config| config.mcp_server_support = false);
    let ctx = RequestContext::new(app_state, WorkingMode::Cmd);
    let mut role = Role::new("r", "p");
    role.set_enabled_mcp_servers(Some(vec!["all".to_string()]));
    let result = ctx.select_enabled_mcp_servers(&role);
    assert!(result.is_empty());
}

#[test]
fn select_enabled_mcp_servers_all_returns_all_mcp_functions() {
    let mut ctx = create_test_ctx();
    ctx.tool_scope.functions.append_mcp_meta_functions(vec![
        tools_only_features("github"),
        tools_only_features("slack"),
    ]);

    let mut role = Role::new("r", "p");
    role.set_enabled_mcp_servers(Some(vec!["all".to_string()]));

    let fns = ctx.select_enabled_mcp_servers(&role);
    let names: Vec<&str> = fns.iter().map(|f| f.name.as_str()).collect();
    assert!(names.contains(&"mcp_invoke_github"));
    assert!(names.contains(&"mcp_search_github"));
    assert!(names.contains(&"mcp_invoke_slack"));
}

#[test]
fn select_enabled_mcp_servers_comma_filters() {
    let mut ctx = create_test_ctx();
    ctx.tool_scope.functions.append_mcp_meta_functions(vec![
        tools_only_features("github"),
        tools_only_features("slack"),
    ]);

    let mut role = Role::new("r", "p");
    role.set_enabled_mcp_servers(Some(vec!["github".to_string()]));

    let fns = ctx.select_enabled_mcp_servers(&role);
    let names: Vec<&str> = fns.iter().map(|f| f.name.as_str()).collect();
    assert!(names.contains(&"mcp_invoke_github"));
    assert!(!names.contains(&"mcp_invoke_slack"));
}

#[test]
fn select_enabled_mcp_servers_keeps_resources_only_server() {
    let mut ctx = create_test_ctx();
    ctx.tool_scope
        .functions
        .append_mcp_meta_functions(vec![McpServerFeatures {
            name: "res".to_string(),
            tools: false,
            resources: true,
            prompts: false,
        }]);

    let mut role = Role::new("r", "p");
    role.set_enabled_mcp_servers(Some(vec!["res".to_string()]));

    let fns = ctx.select_enabled_mcp_servers(&role);
    let names: Vec<&str> = fns.iter().map(|f| f.name.as_str()).collect();
    assert!(names.contains(&"mcp_search_res"));
    assert!(names.contains(&"mcp_describe_res"));
    assert!(!names.contains(&"mcp_invoke_res"));
}

const ECHO_SKILL_REFUSAL: &str =
    "tool echo_tool requires skill grants-echo; call skill__load first";

fn echo_tool_call() -> Vec<crate::function::ToolCall> {
    vec![crate::function::ToolCall::new(
        "echo_tool".to_string(),
        json!({}),
        Some("call-echo".to_string()),
    )]
}

#[test]
#[serial]
fn skill_only_tool_is_refused_until_its_skill_loads_and_again_after_unload() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = allowlisted_skill_session_ctx();

    let refused = run_async(crate::function::eval_tool_calls(&mut ctx, echo_tool_call())).unwrap();
    assert_eq!(refused[0].output["error"], ECHO_SKILL_REFUSAL);
    assert!(refused[0].output.get("tool_call_error").is_none());

    load_echo_skill(&mut ctx);
    assert_eq!(ctx.skill_required_for_tool("echo_tool"), None);

    let unloaded = run_async(skill::handle_skill_tool(
        &mut ctx,
        "skill__unload",
        &json!({"name": "grants-echo"}),
    ))
    .unwrap();
    assert_eq!(
        unloaded["message"],
        "<skill name=\"grants-echo\"> unloaded: its instructions no longer apply </skill>"
    );
    let refused = run_async(crate::function::eval_tool_calls(&mut ctx, echo_tool_call())).unwrap();
    assert_eq!(refused[0].output["error"], ECHO_SKILL_REFUSAL);
}

#[test]
#[serial]
fn restoring_skills_queues_only_a_body_the_history_lacks() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = allowlisted_skill_session_ctx();
    let app = ctx.app.config.clone();
    let turn = Input::from_str(&ctx, "turn", None).unwrap();
    let load = load_echo_skill(&mut ctx);
    add_turn(
        &mut ctx,
        &turn.merge_tool_results(String::new(), vec![load]),
    );

    let mut session = ctx.session.take().unwrap();
    ctx.restore_session_skills(&app, &mut session);
    ctx.session = Some(session);
    let next = Input::from_str(&ctx, "next", None).unwrap();
    assert_eq!(body_copies(&claude_body(&next)), 1);

    let mut fresh = Session::new_from_ctx(&ctx, &app, "fresh").unwrap();
    ctx.restore_session_skills(&app, &mut fresh);
    ctx.session = Some(fresh);
    let next = Input::from_str(&ctx, "next", None).unwrap();
    assert_eq!(body_copies(&claude_body(&next)), 1);
}

fn never_finishing_agent_handle(
    id: &str,
    join_handle: tokio::task::JoinHandle<Result<AgentResult>>,
) -> AgentHandle {
    AgentHandle {
        id: id.to_string(),
        agent_name: "explore".to_string(),
        depth: 1,
        inbox: Arc::new(Inbox::new()),
        abort_signal: utils::create_abort_signal(),
        join_handle,
        child_supervisor: None,
        session_id: None,
        child_session_root: None,
        succeeded: Default::default(),
        started_at: std::time::Instant::now(),
    }
}

fn stuck_agent_result(id: &str) -> Result<AgentResult> {
    Ok(AgentResult {
        id: id.to_string(),
        agent_name: "explore".to_string(),
        output: String::new(),
        exit_status: AgentExitStatus::Completed,
        session_id: None,
    })
}

/// A graph agent whose only node runs a script that sleeps for two
/// seconds, so a cancel has something in flight to wait on.
fn write_sleeping_graph_agent(agent_name: &str) {
    let agent_dir = paths::agent_data_dir(agent_name);
    create_dir_all(&agent_dir).unwrap();
    let script = agent_dir.join("sleeper.sh");
    write(&script, "#!/bin/bash\nsleep 2\necho '{}'\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    write(
        agent_dir.join("graph.yaml"),
        format!(
            "name: {agent_name}\n\
                 start: sleeper\n\
                 settings:\n\
                 \x20 validate_before_run: false\n\
                 nodes:\n\
                 \x20 sleeper:\n\
                 \x20   type: script\n\
                 \x20   script: sleeper.sh\n\
                 \x20   state_updates: {{}}\n\
                 \x20   next: done\n\
                 \x20 done:\n\
                 \x20   type: end\n\
                 \x20   output: done\n"
        ),
    )
    .unwrap();
}

#[test]
#[serial]
fn cancel_background_tasks_and_wait_outlasts_a_real_child_and_keeps_it_collectable() {
    if !cmd_available("bash") {
        eprintln!("skipping: bash not available");
        return;
    }
    let _config = HelperConfigDirGuard::new();
    let agent_name = format!(
        "cancel_wait_sleeper_{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    write_sleeping_graph_agent(&agent_name);
    let (mut ctx, _) = loaded_session_ctx("cancel-wait-real");
    ctx.supervisor = Some(Arc::new(RwLock::new(Supervisor::new(4, 3))));

    let (id, sid, elapsed, collected) = run_async(async {
        let spawned = crate::function::agents::handle_agent_tool(
            &mut ctx,
            "agent__spawn",
            &json!({"agent": agent_name, "prompt": "hi"}),
        )
        .await
        .unwrap();
        assert_eq!(spawned["status"], "ok", "{spawned}");
        let id = spawned["id"].as_str().unwrap().to_string();
        let sid = spawned["session_id"].as_str().unwrap().to_string();
        // The spawn task first runs when this future yields; give the
        // child's script time to start so the cancel finds it in flight.
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(
            ctx.supervisor.as_ref().unwrap().read().is_finished(&id),
            Some(false),
            "the child must still be running when the cancel lands"
        );

        let start = Instant::now();
        ctx.cancel_background_tasks_and_wait(Duration::from_secs(5))
            .await;
        let elapsed = start.elapsed();

        {
            let sup = ctx.supervisor.as_ref().unwrap().read();
            assert!(sup.has_agent(&id), "the handle stays registered");
            assert_eq!(sup.is_finished(&id), Some(true));
        }
        let collected = crate::function::agents::handle_agent_tool(
            &mut ctx,
            "agent__collect",
            &json!({"id": id}),
        )
        .await;
        (id, sid, elapsed, collected)
    });

    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
    let root = ctx.child_session_root.clone().unwrap();
    let meta = ChildMeta::load(&root.child_meta_file(&sid)).unwrap();
    assert_eq!(meta.status, child_sessions::ChildStatus::Cancelled);
    let rendered = match &collected {
        Ok(value) => value.to_string(),
        Err(error) => format!("{error:#}"),
    };
    assert!(
        !rendered.contains(&format!("Agent '{id}' not found")),
        "{rendered}"
    );
}

#[test]
#[serial]
fn cancel_background_tasks_and_wait_gives_up_at_the_budget_and_keeps_the_handle() {
    let _config = HelperConfigDirGuard::new();
    install_log_collector();
    let (mut ctx, path) = loaded_session_ctx("cancel-wait-stuck");
    let root = attach_uid_root(&mut ctx, &path, Some(retention_time()));
    let dead = ProcessStamp {
        pid: u32::MAX - 1,
        start: 0,
    };
    let sid = "sess_coder_0123456789ab";
    let meta = ChildMeta::new_running_at(
        retention_time(),
        sid,
        "coder",
        "a1",
        dead,
        None,
        None,
        "hi",
        None,
    );
    root.save_child_meta(&meta).unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let join_handle = rt.spawn(async {
        tokio::time::sleep(Duration::from_secs(60)).await;
        stuck_agent_result("a1")
    });
    let mut sup = Supervisor::new(4, 3);
    sup.register(never_finishing_agent_handle("a1", join_handle))
        .unwrap();
    ctx.supervisor = Some(Arc::new(RwLock::new(sup)));
    let warns_before = warn_snapshot().len();

    let elapsed = rt.block_on(async {
        let start = Instant::now();
        ctx.cancel_background_tasks_and_wait(Duration::from_millis(100))
            .await;
        start.elapsed()
    });

    assert!(elapsed >= Duration::from_millis(100), "{elapsed:?}");
    assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
    let new_warns: Vec<String> = warn_snapshot().into_iter().skip(warns_before).collect();
    assert!(
        new_warns
            .iter()
            .any(|line| line == "1 background agent(s) still running after 100ms: a1"),
        "{new_warns:?}"
    );
    {
        let sup = ctx.supervisor.as_ref().unwrap().read();
        assert!(sup.has_agent("a1"));
        assert_eq!(sup.is_finished("a1"), Some(false));
    }
    let on_disk = ChildMeta::load(&root.child_meta_file(sid)).unwrap();
    assert_eq!(
        on_disk.effective_status(),
        child_sessions::EffectiveStatus::Crashed
    );
}

#[tokio::test(start_paused = true)]
async fn cancel_background_tasks_and_wait_returns_at_the_budget_under_paused_time() {
    let mut ctx = create_test_ctx();
    let join_handle = tokio::spawn(async {
        std::future::pending::<()>().await;
        stuck_agent_result("a1")
    });
    let mut sup = Supervisor::new(4, 3);
    sup.register(never_finishing_agent_handle("a1", join_handle))
        .unwrap();
    ctx.supervisor = Some(Arc::new(RwLock::new(sup)));

    let start = tokio::time::Instant::now();
    ctx.cancel_background_tasks_and_wait(Duration::from_secs(5))
        .await;

    assert!(start.elapsed() >= Duration::from_secs(5));
    let sup = ctx.supervisor.as_ref().unwrap().read();
    assert!(sup.has_agent("a1"));
    assert_eq!(sup.is_finished("a1"), Some(false));
}

#[test]
fn cancel_background_tasks_and_wait_without_supervisor_returns_at_once() {
    let ctx = create_test_ctx();
    assert!(ctx.supervisor.is_none());
    run_async(ctx.cancel_background_tasks_and_wait(Duration::from_secs(5)));
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_spawned_child_declares_no_mesh_tools_while_the_parent_does() {
    let _guard = HelperConfigDirGuard::new();
    let started = crate::mesh::test_support::started_runtime("rc-child-fence").await;
    let mut parent = create_test_ctx();
    parent.update_app_config(|app| app.mesh.enabled = true);
    parent.app.mesh.install(started.runtime.clone()).unwrap();
    let app = parent.app.config.clone();
    let abort = utils::create_abort_signal();

    parent
        .rebuild_tool_scope(&app, None, abort.clone())
        .await
        .unwrap();
    assert_eq!(mesh_tool_names(&parent), ALL_MESH_TOOLS);
    assert_eq!(selected_mesh_tools(&parent), ALL_MESH_TOOLS);

    let child_app = crate::function::agents::child_app_state(&parent.app);
    let mut child = RequestContext::new_for_child(
        child_app,
        &parent,
        1,
        Arc::new(Inbox::new()),
        "child".into(),
    );
    assert!(
        child.app.config.mesh.enabled,
        "the child sees the same config"
    );
    assert!(!mesh_tools_available(&app, &child.app.mesh));

    child.rebuild_tool_scope(&app, None, abort).await.unwrap();
    assert!(
        mesh_tool_names(&child).is_empty(),
        "{:?}",
        mesh_tool_names(&child)
    );
    let child_tools: Vec<&str> = child
        .tool_scope
        .functions
        .declarations()
        .iter()
        .map(|f| f.name.as_str())
        .collect();
    for reader in ["mesh__list", "mesh__fetch", "mesh__request_access"] {
        assert!(
            !child_tools.contains(&reader),
            "{reader} reached a child: {child_tools:?}"
        );
    }
    assert!(selected_mesh_tools(&child).is_empty());

    assert!(parent.app.mesh.stop().await.unwrap());
    started.relay_handle.abort();
}

#[test]
#[serial]
fn a_child_ctx_over_an_enabled_mesh_config_declares_no_mesh_tools() {
    let _guard = HelperConfigDirGuard::new();
    let mut parent = RequestContext::new(app_state_with_mcp_config(false, &[]), WorkingMode::Cmd);
    parent.update_app_config(|app| app.mesh.enabled = true);
    let child_app = crate::function::agents::child_app_state(&parent.app);
    let mut child = RequestContext::new_for_child(
        child_app,
        &parent,
        1,
        Arc::new(Inbox::new()),
        "child".into(),
    );
    let app = child.app.config.clone();
    assert!(app.mesh.enabled);
    assert!(!mesh_tools_available(&app, &child.app.mesh));

    run_async(child.rebuild_tool_scope(&app, None, utils::create_abort_signal())).unwrap();

    assert!(mesh_tool_names(&child).is_empty());
    assert!(selected_mesh_tools(&child).is_empty());
}

#[test]
fn refresh_mesh_tools_removes_exactly_the_mesh_tools_over_an_empty_slot() {
    let mut ctx = create_test_ctx();
    ctx.update_app_config(|app| app.mesh.enabled = true);
    ctx.tool_scope.functions.append_job_functions();
    ctx.tool_scope
        .functions
        .append_declaration(test_decl("echo"));
    let app = ctx.app.config.clone();
    assert!(!mesh_tools_available(&app, &ctx.app.mesh));
    let before = all_tool_names(&ctx);
    declare_mesh_tools(&mut ctx);
    assert_eq!(mesh_tool_names(&ctx), ALL_MESH_TOOLS);

    ctx.refresh_mesh_tools(&app);

    assert_eq!(all_tool_names(&ctx), before);
}

#[test]
fn refresh_mesh_tools_leaves_a_catalog_without_them_unchanged() {
    let mut ctx = create_test_ctx();
    ctx.tool_scope.functions.append_job_functions();
    let app = ctx.app.config.clone();
    assert!(!mesh_tools_available(&app, &ctx.app.mesh));
    let before = all_tool_names(&ctx);

    ctx.refresh_mesh_tools(&app);

    assert_eq!(all_tool_names(&ctx), before);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn refresh_mesh_tools_follows_a_runtime_installed_and_stopped_after_the_build() {
    let _guard = HelperConfigDirGuard::new();
    let started = crate::mesh::test_support::started_runtime("rc-refresh").await;
    let mut ctx = create_test_ctx();
    ctx.update_app_config(|app| app.mesh.enabled = true);
    let app = ctx.app.config.clone();
    ctx.rebuild_tool_scope(&app, None, utils::create_abort_signal())
        .await
        .unwrap();
    assert!(mesh_tool_names(&ctx).is_empty());
    let before = all_tool_names(&ctx);

    ctx.app.mesh.install(started.runtime.clone()).unwrap();
    ctx.refresh_mesh_tools(&app);
    assert_eq!(mesh_tool_names(&ctx), ALL_MESH_TOOLS);
    assert_eq!(selected_mesh_tools(&ctx), ALL_MESH_TOOLS);

    ctx.refresh_mesh_tools(&app);
    assert_eq!(mesh_tool_names(&ctx), ALL_MESH_TOOLS, "idempotent");

    assert!(ctx.app.mesh.stop().await.unwrap());
    ctx.refresh_mesh_tools(&app);
    assert_eq!(all_tool_names(&ctx), before);
    started.relay_handle.abort();
}

#[test]
fn select_functions_hides_job_tools_under_empty_role_filter() {
    let mut ctx = create_test_ctx();
    ctx.tool_scope.functions.append_job_functions();

    let mut role = Role::new("r", "p");
    role.set_enabled_tools(Some(vec![]));

    assert!(
        ctx.select_functions(&role).is_none(),
        "an empty tool filter declares nothing backgroundable, so job__ tools must be hidden"
    );
}

#[test]
fn select_functions_keeps_lifecycle_job_tools_when_context_owns_jobs() {
    let mut ctx = create_test_ctx();
    ctx.tool_scope.functions.append_job_functions();
    let sup = Arc::new(RwLock::new(
        Supervisor::new(4, 3).with_max_concurrent_jobs(1),
    ));
    sup.write()
        .register(make_running_job(utils::create_abort_signal()))
        .unwrap();
    ctx.supervisor = Some(sup);

    let mut role = Role::new("r", "p");
    role.set_enabled_tools(Some(vec![]));

    let fns = ctx.select_functions(&role).unwrap();
    let names: Vec<&str> = fns.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "job__check",
            "job__collect",
            "job__wait",
            "job__cancel",
            "job__list"
        ],
        "lifecycle verbs must stay reachable while the context owns a job; job__start must not"
    );
}

#[test]
fn owns_active_jobs_respects_node_scope() {
    let mut ctx = create_test_ctx();
    let sup = Arc::new(RwLock::new(
        Supervisor::new(4, 3).with_max_concurrent_jobs(1),
    ));
    sup.write()
        .register(make_running_job(utils::create_abort_signal()))
        .unwrap();
    ctx.supervisor = Some(sup);

    assert!(
        ctx.owns_active_jobs(),
        "outside a node, the context owns every registry job"
    );

    ctx.node_job_scope = Some(vec![]);
    assert!(
        !ctx.owns_active_jobs(),
        "a node owns only jobs it started, not other registry entries"
    );

    ctx.node_job_scope = Some(vec!["j1".to_string()]);
    assert!(ctx.owns_active_jobs());
}

#[test]
#[serial]
fn select_functions_when_jobs_disabled_is_byte_identical_to_no_jobs_baseline() {
    let _guard = HelperConfigDirGuard::new();
    let app_state = app_state_with_mcp_config(false, &[]);
    let mut ctx = RequestContext::new(app_state, WorkingMode::Repl);
    let app = ctx.app.config.clone();
    let abort = utils::create_abort_signal();

    let mut role = Role::new("r", "p");
    role.set_enabled_tools(Some(vec!["all".to_string()]));

    let jobs_off = AppConfig {
        max_concurrent_jobs: Some(0),
        ..(*app).clone()
    };
    run_async(ctx.rebuild_tool_scope(&jobs_off, None, abort.clone())).unwrap();
    ctx.tool_scope
        .functions
        .append_declaration(test_decl("echo"));
    let without_jobs = serde_json::to_string(&ctx.select_functions(&role)).unwrap();
    assert!(
        !without_jobs.contains("job__"),
        "no job__ declarations may leak when jobs are disabled, got: {without_jobs}"
    );

    run_async(ctx.rebuild_tool_scope(&app, None, abort)).unwrap();
    ctx.tool_scope
        .functions
        .append_declaration(test_decl("echo"));
    let with_jobs = ctx.select_functions(&role).unwrap();
    assert!(with_jobs.iter().any(|f| f.name.starts_with("job__")));
    let stripped: Vec<FunctionDeclaration> = with_jobs
        .into_iter()
        .filter(|f| !f.name.starts_with("job__"))
        .collect();

    assert_eq!(
        without_jobs,
        serde_json::to_string(&Some(stripped)).unwrap(),
        "jobs-disabled tool list must be byte-identical to the jobs-enabled list minus job__ declarations"
    );
}

#[test]
fn select_functions_returns_none_when_no_tools_enabled_and_jobs_disabled() {
    let app_state = AppState::test_with(|config| config.max_concurrent_jobs = Some(0));
    let ctx = RequestContext::new(app_state, WorkingMode::Cmd);
    assert!(ctx.select_functions(&Role::default()).is_none());
}

#[test]
fn cancel_background_tasks_cancels_running_agents_and_jobs() {
    let mut ctx = create_test_ctx();
    // Keep the runtime alive so the spawned task is never polled and the
    // child counts as running.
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
    let agent_sig = utils::create_abort_signal();
    let job_sig = utils::create_abort_signal();
    let mut sup = Supervisor::new(4, 3).with_max_concurrent_jobs(1);
    sup.register(AgentHandle {
        id: "a1".to_string(),
        agent_name: "explore".to_string(),
        depth: 1,
        inbox: Arc::new(Inbox::new()),
        abort_signal: agent_sig.clone(),
        join_handle,
        child_supervisor: None,
        session_id: None,
        child_session_root: None,
        succeeded: Default::default(),
        started_at: std::time::Instant::now(),
    })
    .unwrap();
    sup.register(make_running_job(job_sig.clone())).unwrap();
    ctx.supervisor = Some(Arc::new(RwLock::new(sup)));

    ctx.cancel_background_tasks();

    assert!(agent_sig.aborted_ctrlc(), "a live child agent is cancelled");
    assert!(job_sig.aborted_ctrlc(), "a live job is cancelled");
    assert!(
        ctx.supervisor.is_some(),
        "cancelling leaves the supervisor in place for the exit path"
    );
}

#[test]
fn cancel_background_tasks_without_supervisor_is_a_no_op() {
    let ctx = create_test_ctx();
    assert!(ctx.supervisor.is_none());
    ctx.cancel_background_tasks();
}

#[test]
#[serial]
fn rebuild_tool_scope_populates_filters_from_a_filtered_role() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = RequestContext::new(mcp_app_state(&["gh"]), WorkingMode::Cmd);
    let mut role = Role::new("dev", "prompt");
    role.set_mcp_tools(Some(gh_get_only_map()));
    ctx.role = Some(role);

    run_async(ctx.refresh_tool_scope(utils::create_abort_signal())).unwrap();

    let filter = ctx
        .tool_scope
        .mcp_runtime
        .tool_filters
        .get("gh")
        .expect("a rebuild must never leave a filtered role unfiltered");
    assert!(filter.allows("get_issue"));
    assert!(!filter.allows("delete_repo"));
}

#[test]
#[serial]
fn mid_node_skill_load_keeps_node_filter_layer() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = RequestContext::new(mcp_app_state(&["gh"]), WorkingMode::Cmd);
    ctx.update_app_config(|app| app.mcp_server_support = false);
    ctx.active_node_mcp_tools = Some(("n1".to_string(), gh_get_only_map()));
    ctx.refresh_mcp_tool_filters();
    assert!(!ctx.tool_scope.mcp_runtime.tool_filters["gh"].allows("list_prs"));

    ctx.skill_registry
        .insert(Skill::new(
            "sec",
            "---\nenabled_mcp_servers: gh\nmcp_tools:\n  gh: [get_*, list_*]\n---\nBody",
        ))
        .unwrap();
    run_async(ctx.refresh_tool_scope(utils::create_abort_signal())).unwrap();

    let filter = &ctx.tool_scope.mcp_runtime.tool_filters["gh"];
    assert!(filter.allows("get_issue"));
    assert!(
        !filter.allows("list_prs"),
        "the node layer must survive a mid-node skill load"
    );

    ctx.active_node_mcp_tools = None;
    ctx.refresh_mcp_tool_filters();
    let filter = &ctx.tool_scope.mcp_runtime.tool_filters["gh"];
    assert!(
        filter.allows("list_prs"),
        "the node layer must not outlive the node"
    );
    assert!(!filter.allows("delete_repo"));
}

#[test]
#[serial]
fn rebuild_tool_scope_with_blocked_servers_succeeds_and_offers_them_no_functions() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = RequestContext::new(
        mcp_app_state_with_blocked(&[], &[("lacks", &["LACKS_TOKEN"])]),
        WorkingMode::Cmd,
    );
    let app = ctx.app.config.clone();
    assert!(app.mcp_server_support);
    let requested = strings(&["lacks", "nope", "all"]);

    let warnings = run_async(ctx.rebuild_tool_scope_collecting_warnings(
        &app,
        Some(requested),
        utils::create_abort_signal(),
    ))
    .unwrap();

    assert_eq!(warnings, vec![format!("Warning: {}", lacks_message(&ctx))]);
    assert!(ctx.tool_scope.mcp_runtime.is_empty());
    let meta: Vec<&str> = ctx
        .tool_scope
        .functions
        .declarations()
        .iter()
        .map(|f| f.name.as_str())
        .filter(|name| is_mcp_meta_function(name))
        .collect();
    assert!(meta.is_empty(), "got: {meta:?}");
}
