use crate::client::{Model, ModelType};
use crate::config::agent::AgentConfig;
use crate::config::child_sessions::{self, ChildSessionRoot, RootFile};
use crate::config::notices::NoticeChange;
use crate::config::rag_cache::RagKey;
use crate::config::request_context::RequestContext;
#[cfg(unix)]
use crate::config::request_context::test_support::mesh_tool_names;
use crate::config::request_context::test_support::{
    ADMIT_GLOBAL_HOOKS, ALL_MESH_TOOLS, GRAPH_SESSION_BLOCK, HelperConfigDirGuard, StubServers,
    agent_mcp_toggle_ctx, app_state_with_mcp_command, complete_turn, create_test_ctx,
    declaration_names, fc_model, fork_session, hooks_map_of, knock_filed, make_running_job,
    marker_captures, mcp_app_state, retention_root_file, retention_time, run_async,
    selected_mesh_tools_for, strings, todo_updates_bearing, toggle_mcp, uid_session_body,
    unique_name, write_global_tool_stubs, write_graph_agent, write_paused_todo_session,
    write_session_file,
};
use crate::config::reserved_agents::{BuiltinAgentUnavailable, BuiltinSourceGuard, FixedDirSource};
use crate::config::session::{Session, SessionScope};
use crate::config::todo::TodoList;
use crate::config::todo_state::TodoState;
use crate::config::{
    Agent, AppConfig, Input, LastMessage, Role, RoleLike, TEMP_SESSION_NAME, WorkingMode,
    ensure_parent_exists, paths,
};
use crate::hooks::{HookEvent, test_sink};
use crate::prompt::{PromptAction, PromptAnswer, ScriptedPrompter};
use crate::supervisor::mailbox::Inbox;
use crate::supervisor::{AgentExitStatus, AgentHandle, AgentResult, Supervisor};
use crate::testing::{EnvVarGuard, install_log_collector, warn_snapshot};
use crate::utils;
use crate::utils::process::ProcessStamp;
use parking_lot::RwLock;
use serial_test::serial;
use std::fs::{create_dir_all, read_dir, read_to_string, write};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

#[test]
#[serial]
fn exit_agent_drops_the_in_memory_mcp_additions() {
    let _guard = HelperConfigDirGuard::new();
    let mut servers = StubServers::new();
    let mut ctx = agent_mcp_toggle_ctx(&[], &["othersrv"]);
    toggle_mcp(&mut ctx, &mut servers, "enable", "othersrv").unwrap();
    let app = ctx.app.config.clone();
    assert_eq!(ctx.agent_mcp_additions, strings(&["othersrv"]));

    ctx.exit_agent(&app).unwrap();

    assert!(ctx.agent_mcp_additions.is_empty());
}

#[test]
#[serial]
fn use_agent_surfaces_unavailable_builtin_without_shadow_config() {
    let _guard = HelperConfigDirGuard::new();
    let _data_dir = EnvVarGuard::unset("ENVOY_DATA_DIR");
    let _config_file = EnvVarGuard::unset("ENVOY_CONFIG_FILE");
    let shadow = paths::agents_data_dir().join("envoy");
    create_dir_all(&shadow).unwrap();
    write(
        shadow.join("config.yaml"),
        "name: envoy\ninstructions: hi\nmodel: shadow-model-XYZ\n",
    )
    .unwrap();
    let mut ctx = create_test_ctx();
    let app = ctx.app.config.clone();
    assert!(app.function_calling_support);

    let err = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(ctx.use_agent(&app, "envoy", None, utils::create_abort_signal()))
        .expect_err("an unregistered built-in must not load");

    assert!(
        err.downcast_ref::<BuiltinAgentUnavailable>().is_some(),
        "{err:?}"
    );
    assert!(err.to_string().contains("built in"), "{err}");
    assert!(!err.to_string().contains("reserved"), "{err}");
    assert!(!format!("{err:?}").contains("shadow-model-XYZ"), "{err:?}");
    assert!(ctx.agent.is_none());
}

#[test]
#[serial]
fn use_agent_reports_canonical_name_for_aliased_builtin() {
    let _guard = HelperConfigDirGuard::new();
    let _data_dir = EnvVarGuard::unset("ENVOY_DATA_DIR");
    let _config_file = EnvVarGuard::unset("ENVOY_CONFIG_FILE");
    let shadow = paths::agents_data_dir().join("envoy");
    create_dir_all(&shadow).unwrap();
    write(
        shadow.join("config.yaml"),
        "name: envoy\ninstructions: hi\nmodel: shadow-model-XYZ\n",
    )
    .unwrap();
    let mut ctx = create_test_ctx();
    let app = ctx.app.config.clone();

    let err = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(ctx.use_agent(&app, "En-Voy", None, utils::create_abort_signal()))
        .expect_err("an unregistered built-in must not load");

    assert!(
        err.downcast_ref::<BuiltinAgentUnavailable>().is_some(),
        "{err:?}"
    );
    assert!(err.to_string().contains("'envoy'"), "{err}");
    assert!(!err.to_string().contains("En-Voy"), "{err}");
    assert!(!format!("{err:?}").contains("shadow-model-XYZ"), "{err:?}");
    assert!(ctx.agent.is_none());
}

#[test]
#[serial]
fn use_agent_does_not_carry_stale_rag_key() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    let app = ctx.app.config.clone();
    let agent_name = format!(
        "test_agent_{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let agent_dir = paths::agent_data_dir(&agent_name);
    create_dir_all(&agent_dir).unwrap();
    write(
        agent_dir.join("config.yaml"),
        format!("name: {agent_name}\ninstructions: hi\n"),
    )
    .unwrap();

    ctx.rag_key = Some(RagKey::Named("docs".to_string()));

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            ctx.use_agent(&app, &agent_name, None, utils::create_abort_signal())
                .await
                .unwrap();
        });

    assert!(ctx.rag.is_none());
    assert_eq!(ctx.rag_key, None);
}

#[test]
#[serial]
fn use_agent_cancels_previous_supervisor() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    let app = ctx.app.config.clone();
    let agent_name = format!(
        "test_agent_{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let agent_dir = paths::agent_data_dir(&agent_name);
    create_dir_all(&agent_dir).unwrap();
    write(
        agent_dir.join("config.yaml"),
        format!("name: {agent_name}\ninstructions: hi\n"),
    )
    .unwrap();

    let old_sig = utils::create_abort_signal();

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let join_handle = tokio::spawn(async {
                Ok(AgentResult {
                    id: "a1".into(),
                    agent_name: "explore".into(),
                    output: String::new(),
                    exit_status: AgentExitStatus::Completed,
                    session_id: None,
                })
            });
            let handle = AgentHandle {
                id: "a1".to_string(),
                agent_name: "explore".to_string(),
                depth: 1,
                inbox: Arc::new(Inbox::new()),
                abort_signal: old_sig.clone(),
                join_handle,
                child_supervisor: None,
                session_id: None,
                child_session_root: None,
                succeeded: Default::default(),
                started_at: std::time::Instant::now(),
            };
            let old_sup = Arc::new(RwLock::new(Supervisor::new(4, 3)));
            old_sup.write().register(handle).unwrap();
            ctx.supervisor = Some(old_sup);

            ctx.use_agent(&app, &agent_name, None, utils::create_abort_signal())
                .await
                .unwrap();
        });

    assert!(old_sig.aborted());
    assert!(ctx.supervisor.is_some());
}

#[test]
#[serial]
fn use_agent_inits_job_capable_supervisor_without_spawning() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    let app = ctx.app.config.clone();
    let agent_name = format!(
        "test_agent_{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let agent_dir = paths::agent_data_dir(&agent_name);
    create_dir_all(&agent_dir).unwrap();
    write(
        agent_dir.join("config.yaml"),
        format!("name: {agent_name}\ninstructions: hi\n"),
    )
    .unwrap();

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            ctx.use_agent(&app, &agent_name, None, utils::create_abort_signal())
                .await
                .unwrap();
        });

    let supervisor = ctx.supervisor.as_ref().expect("supervisor for jobs");
    let supervisor = supervisor.read();
    assert_eq!(supervisor.max_concurrent(), 0);
    assert_eq!(supervisor.max_concurrent_jobs(), 5);
}

#[test]
#[serial]
fn use_agent_skips_supervisor_when_jobs_disabled() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    let mut app = ctx.app.config.as_ref().clone();
    app.max_concurrent_jobs = Some(0);
    let agent_name = format!(
        "test_agent_{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let agent_dir = paths::agent_data_dir(&agent_name);
    create_dir_all(&agent_dir).unwrap();
    write(
        agent_dir.join("config.yaml"),
        format!("name: {agent_name}\ninstructions: hi\n"),
    )
    .unwrap();

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            ctx.use_agent(&app, &agent_name, None, utils::create_abort_signal())
                .await
                .unwrap();
        });

    assert!(ctx.supervisor.is_none());
}

#[test]
#[serial]
fn use_role_rolls_back_when_mcp_startup_fails() {
    let _guard = HelperConfigDirGuard::new();
    let roles_dir = paths::roles_dir();
    create_dir_all(&roles_dir).unwrap();
    write(
        roles_dir.join("broken_mcp.md"),
        "---\nenabled_mcp_servers: failing\n---\nYou use MCP servers.",
    )
    .unwrap();

    let app_state =
        app_state_with_mcp_command(true, &["failing"], "/nonexistent/coyote-test-mcp-binary");
    let mut ctx = RequestContext::new(app_state, WorkingMode::Cmd);
    let app = ctx.app.config.clone();
    let abort = utils::create_abort_signal();

    let result = run_async(ctx.use_role(&app, "broken_mcp", abort));

    assert!(result.is_err());
    assert!(
        ctx.role.is_none(),
        "role must be rolled back when MCP startup fails"
    );
}

#[test]
#[serial]
fn use_role_rollback_snapshot_keeps_mesh_instance_id_same_session() {
    let _guard = HelperConfigDirGuard::new();
    let roles_dir = paths::roles_dir();
    create_dir_all(&roles_dir).unwrap();
    write(
        roles_dir.join("broken_mcp.md"),
        "---\nenabled_mcp_servers: failing\n---\nYou use MCP servers.",
    )
    .unwrap();

    let app_state =
        app_state_with_mcp_command(true, &["failing"], "/nonexistent/coyote-test-mcp-binary");
    let mut ctx = RequestContext::new(app_state, WorkingMode::Cmd);
    let mut session = Session::default();
    let id = session.ensure_mesh_instance_id().to_string();
    ctx.session = Some(session);
    let app = ctx.app.config.clone();
    let abort = utils::create_abort_signal();

    let result = run_async(ctx.use_role(&app, "broken_mcp", abort));

    assert!(result.is_err());
    let restored = ctx.session.as_ref().unwrap();
    assert_eq!(
        restored.role_name(),
        None,
        "the pre-role snapshot must be restored when MCP startup fails"
    );
    assert_eq!(
        restored.mesh_instance_id(),
        Some(id.as_str()),
        "the rollback snapshot is the same session and keeps its id"
    );
}

#[test]
#[serial]
fn exit_agent_rebuild_retains_job_functions_when_enabled() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    let app = ctx.app.config.clone();

    ctx.exit_agent(&app).unwrap();
    assert!(ctx.tool_scope.functions.contains("job__start"));

    let jobs_off = AppConfig {
        max_concurrent_jobs: Some(0),
        ..(*app).clone()
    };
    ctx.exit_agent(&jobs_off).unwrap();
    assert!(!ctx.tool_scope.functions.contains("job__start"));
}

#[test]
#[serial]
fn select_functions_graph_llm_node_suppresses_mesh_tools_under_agent_filter() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    let app = ctx.app.config.clone();
    let agent_name = format!(
        "test_node_mesh_agent_{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let agent_dir = paths::agent_data_dir(&agent_name);
    create_dir_all(&agent_dir).unwrap();
    write(
        agent_dir.join("config.yaml"),
        format!("name: {agent_name}\ninstructions: hi\n"),
    )
    .unwrap();

    let abort = utils::create_abort_signal();
    run_async(ctx.use_agent(&app, &agent_name, None, abort)).unwrap();
    let agent_functions = ctx.agent.as_mut().unwrap().functions_mut();
    for declaration in crate::function::mesh::mesh_function_declarations() {
        agent_functions.append_declaration(declaration);
    }

    let mut role = Role::new("r", "p");
    role.set_enabled_tools(Some(vec!["foo".to_string()]));

    ctx.in_graph_llm_node = true;
    assert!(
        selected_mesh_tools_for(&ctx, &role).is_empty(),
        "mesh__ tools must not leak into a graph llm node under an agent filter"
    );

    ctx.in_graph_llm_node = false;
    assert_eq!(selected_mesh_tools_for(&ctx, &role), ALL_MESH_TOOLS);
}

#[test]
#[serial]
fn use_session_errors_when_already_in_session() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    ctx.session = Some(Session::default());

    let app = ctx.app.config.clone();
    let abort = utils::create_abort_signal();
    let result = run_async(ctx.use_session(&app, Some("new"), abort));
    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("Already in a session")
    );
}

#[test]
#[serial]
fn use_session_creates_temp_session() {
    let _guard = HelperConfigDirGuard::new();
    let sessions_dir = paths::local_dir("sessions");
    create_dir_all(&sessions_dir).unwrap();

    let mut ctx = create_test_ctx();
    let app = ctx.app.config.clone();
    let abort = utils::create_abort_signal();
    run_async(ctx.use_session(&app, None, abort)).unwrap();

    assert!(ctx.session.is_some());
    assert_eq!(ctx.session.as_ref().unwrap().name(), TEMP_SESSION_NAME);
}

/// After a recorded exchange the question whether to carry it into the
/// new session goes through the context's prompter, so under the TUI
/// it is a modal rather than a refusal; "no" still seats the session.
#[test]
#[serial]
fn use_session_after_an_exchange_asks_through_the_prompter_under_the_tui() {
    let _guard = HelperConfigDirGuard::new();
    let _tui_on = crate::tui::OwnerGuard::tui_for_test();
    let sessions_dir = paths::local_dir("sessions");
    create_dir_all(&sessions_dir).unwrap();

    let mut ctx = create_test_ctx();
    let prompter = Arc::new(ScriptedPrompter::new(vec![PromptAnswer::Confirmed(false)]));
    ctx.prompter = prompter.clone();
    let input = Input::from_str(&ctx, "what happened?", None).unwrap();
    ctx.last_message = Some(LastMessage::new(input, "reply".to_string()));
    let app = ctx.app.config.clone();
    run_async(ctx.use_session(&app, None, utils::create_abort_signal())).unwrap();

    let session = ctx.session.as_ref().expect("the temp session was seated");
    assert_eq!(session.name(), TEMP_SESSION_NAME);
    assert!(session.is_empty(), "a declined exchange was incorporated");
    let requests = prompter.requests();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_eq!(requests[0].action, PromptAction::Confirm);
    assert!(
        requests[0]
            .question
            .contains("incorporates the last question"),
        "{requests:?}"
    );
    assert_eq!(requests[0].default, Some(serde_json::json!(false)));
}

#[test]
#[serial]
fn use_session_after_an_exchange_incorporates_it_when_confirmed() {
    let _guard = HelperConfigDirGuard::new();
    let sessions_dir = paths::local_dir("sessions");
    create_dir_all(&sessions_dir).unwrap();

    let mut ctx = create_test_ctx();
    ctx.prompter = Arc::new(ScriptedPrompter::new(vec![PromptAnswer::Confirmed(true)]));
    let input = Input::from_str(&ctx, "what happened?", None).unwrap();
    ctx.last_message = Some(LastMessage::new(input, "reply".to_string()));
    let app = ctx.app.config.clone();
    run_async(ctx.use_session(&app, None, utils::create_abort_signal())).unwrap();

    let session = ctx.session.as_ref().expect("the temp session was seated");
    assert!(!session.is_empty(), "the confirmed exchange was dropped");
}

/// Esc on the incorporate question is neither yes nor no: the command
/// fails and no session is opened.
#[test]
#[serial]
fn use_session_after_an_exchange_opens_nothing_when_the_question_is_cancelled() {
    let _guard = HelperConfigDirGuard::new();
    let sessions_dir = paths::local_dir("sessions");
    create_dir_all(&sessions_dir).unwrap();

    let mut ctx = create_test_ctx();
    ctx.prompter = Arc::new(ScriptedPrompter::new(vec![PromptAnswer::Cancelled]));
    let input = Input::from_str(&ctx, "what happened?", None).unwrap();
    ctx.last_message = Some(LastMessage::new(input, "reply".to_string()));
    let app = ctx.app.config.clone();
    let err = run_async(ctx.use_session(&app, None, utils::create_abort_signal()))
        .expect_err("a cancelled question opened a session");
    assert!(ctx.session.is_none(), "a session was seated: {err:#}");
}

#[test]
#[serial]
fn use_session_creates_named_session() {
    let _guard = HelperConfigDirGuard::new();
    let sessions_dir = paths::local_dir("sessions");
    create_dir_all(&sessions_dir).unwrap();

    let mut ctx = create_test_ctx();
    let app = ctx.app.config.clone();
    let abort = utils::create_abort_signal();
    run_async(ctx.use_session(&app, Some("my-session"), abort)).unwrap();

    assert!(ctx.session.is_some());
    assert_eq!(ctx.session.as_ref().unwrap().name(), "my-session");
}

#[test]
#[serial]
fn use_session_resets_graph_chat_fc_warned() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    ctx.graph_chat_fc_warned = true;
    let app = ctx.app.config.clone();

    run_async(ctx.use_session(&app, Some("fresh"), utils::create_abort_signal())).unwrap();

    assert!(ctx.session.is_some());
    assert!(!ctx.graph_chat_fc_warned);
}

#[test]
#[serial]
fn use_session_prefers_workspace_file_over_global() {
    let _config = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    write_session_file(
        &ctx,
        "shared",
        SessionScope::Global,
        "messages: []\ntodo_list:\n  goal: global goal\n",
    );
    write_session_file(
        &ctx,
        "shared",
        SessionScope::Workspace,
        "messages: []\ntodo_list:\n  goal: workspace goal\n",
    );
    let app = ctx.app.config.clone();

    run_async(ctx.use_session(&app, Some("shared"), utils::create_abort_signal())).unwrap();

    let session = ctx.session.as_ref().unwrap();
    assert_eq!(session.scope(), SessionScope::Workspace);
    assert_eq!(session.todo_list().goal, "workspace goal");
}

#[test]
#[serial]
fn fork_session_preserves_workspace_scope() {
    let _config = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    write_session_file(&ctx, "base", SessionScope::Workspace, "messages: []\n");
    let app = ctx.app.config.clone();
    run_async(ctx.use_session(&app, Some("base"), utils::create_abort_signal())).unwrap();
    let base = ctx.session.as_ref().unwrap().instance();

    fork_session(&mut ctx, None).unwrap();

    let session = ctx.session.as_ref().unwrap();
    assert_eq!(session.name(), "base-fork-1");
    assert_ne!(session.instance(), base);
    assert_eq!(session.scope(), SessionScope::Workspace);
    assert!(
        ctx.session_file_for("base-fork-1", SessionScope::Workspace)
            .exists()
    );
    assert!(
        !ctx.session_file_for("base-fork-1", SessionScope::Global)
            .exists()
    );
}

/// Only a process root is settled at the attach; a uid root already
/// cached stays as it is.
#[test]
#[serial]
fn use_session_leaves_a_cached_uid_root_alone() {
    let _config = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    let uid_root = ChildSessionRoot::Uid(Uuid::new_v4());
    uid_root
        .ensure_dir(&RootFile::seed(ProcessStamp::current(), None))
        .unwrap();
    ctx.child_session_root = Some(Arc::new(uid_root.clone()));
    write_session_file(&ctx, "keep-uid", SessionScope::Workspace, "messages: []\n");
    let app = ctx.app.config.clone();

    run_async(ctx.use_session(&app, Some("keep-uid"), utils::create_abort_signal())).unwrap();

    assert!(uid_root.dir().is_dir());
    assert_eq!(
        ctx.child_session_root.as_deref(),
        Some(&uid_root),
        "a cached uid root is not the attach's to settle"
    );
}

/// Starting a temp session deletes the previous `temp.yaml`, which must
/// settle that file's child session root like any other deletion.
#[test]
#[serial]
fn retention_temp_session_cleanup_follows_the_parent_paths() {
    let _config = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    let app = ctx.app.config.clone();
    let temp_path = ctx.session_file(TEMP_SESSION_NAME);

    let solo_uid = Uuid::new_v4();
    write_session_file(
        &ctx,
        TEMP_SESSION_NAME,
        SessionScope::Global,
        &uid_session_body(solo_uid),
    );
    let solo_root = ChildSessionRoot::Uid(solo_uid);
    solo_root
        .ensure_dir(&retention_root_file(
            vec![std::fs::canonicalize(&temp_path).unwrap()],
            None,
        ))
        .unwrap();
    run_async(ctx.use_session(&app, None, utils::create_abort_signal())).unwrap();
    assert!(!solo_root.dir().exists());
    assert!(ctx.session.is_some());

    let mut ctx = create_test_ctx();
    let shared_uid = Uuid::new_v4();
    write_session_file(
        &ctx,
        TEMP_SESSION_NAME,
        SessionScope::Global,
        &uid_session_body(shared_uid),
    );
    write_session_file(
        &ctx,
        "promoted",
        SessionScope::Global,
        &uid_session_body(shared_uid),
    );
    let promoted =
        std::fs::canonicalize(ctx.session_file_for("promoted", SessionScope::Global)).unwrap();
    let shared_root = ChildSessionRoot::Uid(shared_uid);
    shared_root
        .ensure_dir(&retention_root_file(
            vec![std::fs::canonicalize(&temp_path).unwrap(), promoted.clone()],
            Some(retention_time()),
        ))
        .unwrap();
    run_async(ctx.use_session(&app, None, utils::create_abort_signal())).unwrap();
    assert!(shared_root.dir().is_dir());
    assert!(promoted.is_file());
    let record = child_sessions::RootFile::load(&shared_root.root_file()).unwrap();
    assert_eq!(record.parent_paths, vec![promoted]);

    let mut ctx = create_test_ctx();
    write_session_file(
        &ctx,
        TEMP_SESSION_NAME,
        SessionScope::Global,
        "messages: []\n",
    );
    let unrelated = ChildSessionRoot::Uid(Uuid::new_v4());
    unrelated
        .ensure_dir(&retention_root_file(
            vec![std::fs::canonicalize(&temp_path).unwrap()],
            None,
        ))
        .unwrap();
    run_async(ctx.use_session(&app, None, utils::create_abort_signal())).unwrap();
    assert!(unrelated.dir().is_dir());
    assert!(unrelated.root_file().is_file());
}

#[test]
#[serial]
fn usage_probe_global_scope_named_session_is_written_per_turn_to_its_own_file() {
    let _config = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    write_session_file(
        &ctx,
        "per-turn-global",
        SessionScope::Global,
        "messages: []\n",
    );
    let app = ctx.app.config.clone();
    run_async(ctx.use_session(&app, Some("per-turn-global"), utils::create_abort_signal()))
        .unwrap();
    assert_eq!(ctx.session.as_ref().unwrap().scope(), SessionScope::Global);
    ctx.session.as_mut().unwrap().set_save_session(Some(true));

    complete_turn(&mut ctx, "hello", "reply");

    let global = ctx.session_file_for("per-turn-global", SessionScope::Global);
    assert!(read_to_string(&global).unwrap().contains("reply"));
    assert!(
        !ctx.session_file_for("per-turn-global", SessionScope::Workspace)
            .exists(),
        "a global session must not be rehomed by the per-turn write"
    );
    assert!(
        read_dir(ctx.sessions_dir_for(SessionScope::Workspace))
            .map_or(true, |mut entries| entries.next().is_none())
    );
    assert!(!ctx.session.as_ref().unwrap().dirty());
}

/// A spawned child agent's context owns whatever session it loads for
/// itself, so its turns persist the same way the root's do.
#[test]
#[serial]
fn usage_probe_a_child_context_persists_the_session_it_loads() {
    let _config = HelperConfigDirGuard::new();
    let parent = create_test_ctx();
    write_session_file(
        &parent,
        "per-turn-child",
        SessionScope::Workspace,
        "messages: []\n",
    );
    let mut child = RequestContext::new_for_child(
        Arc::clone(&parent.app),
        &parent,
        1,
        Arc::new(Inbox::new()),
        "agent_child_1".to_string(),
    );
    assert!(child.persists_session, "a child owns its own session file");
    let app = child.app.config.clone();
    run_async(child.use_session(&app, Some("per-turn-child"), utils::create_abort_signal()))
        .unwrap();
    let path = child.session_file_for("per-turn-child", SessionScope::Workspace);
    child.session.as_mut().unwrap().set_save_session(Some(true));

    complete_turn(&mut child, "hello", "child reply");

    assert!(read_to_string(&path).unwrap().contains("child reply"));
    assert!(!child.session.as_ref().unwrap().dirty());
    // ...while a branch forked from that child is still not an owner.
    let mut branch = child.fork_for_branch();
    assert!(!branch.persists_session);
    let before = read_to_string(&path).unwrap();
    complete_turn(&mut branch, "again", "branch reply");
    assert_eq!(read_to_string(&path).unwrap(), before);
}

#[test]
#[serial]
fn fork_session_rejects_name_taken_in_other_scope() {
    let _config = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    write_session_file(&ctx, "base", SessionScope::Global, "messages: []\n");
    write_session_file(&ctx, "taken", SessionScope::Workspace, "messages: []\n");
    write_session_file(
        &ctx,
        "base-fork-1",
        SessionScope::Workspace,
        "messages: []\n",
    );
    let app = ctx.app.config.clone();
    run_async(ctx.use_session(&app, Some("base"), utils::create_abort_signal())).unwrap();

    let err = fork_session(&mut ctx, Some("taken")).unwrap_err();
    assert_eq!(err.to_string(), "Session 'taken' already exists");
    assert!(!ctx.session_file_for("taken", SessionScope::Global).exists());

    fork_session(&mut ctx, None).unwrap();
    let session = ctx.session.as_ref().unwrap();
    assert_eq!(session.name(), "base-fork-2");
    assert_eq!(session.scope(), SessionScope::Global);
}

#[test]
#[serial]
fn fork_session_rejects_the_reserved_temp_name() {
    let _config = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    write_session_file(&ctx, "base", SessionScope::Workspace, "messages: []\n");
    let app = ctx.app.config.clone();
    run_async(ctx.use_session(&app, Some("base"), utils::create_abort_signal())).unwrap();

    let err = fork_session(&mut ctx, Some(TEMP_SESSION_NAME)).unwrap_err();
    assert_eq!(
        err.to_string(),
        format!("'{TEMP_SESSION_NAME}' is a reserved session name")
    );
    assert!(
        !ctx.session_file_for(TEMP_SESSION_NAME, SessionScope::Workspace)
            .exists()
    );
    assert!(
        !ctx.session_file_for(TEMP_SESSION_NAME, SessionScope::Global)
            .exists()
    );
    assert_eq!(ctx.session.as_ref().unwrap().name(), "base");
}

#[test]
#[serial]
fn use_session_autoname_prefers_workspace() {
    let _config = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    write_session_file(
        &ctx,
        "_/20260101T000000-x",
        SessionScope::Global,
        "messages: []\n",
    );
    write_session_file(
        &ctx,
        "_/20260101T000000-x",
        SessionScope::Workspace,
        "messages: []\n",
    );
    let app = ctx.app.config.clone();

    run_async(ctx.use_session(
        &app,
        Some("_/20260101T000000-x"),
        utils::create_abort_signal(),
    ))
    .unwrap();

    let session = ctx.session.as_ref().unwrap();
    assert_eq!(session.scope(), SessionScope::Workspace);
    assert_eq!(session.autoname(), Some("x"));
}

#[test]
#[serial]
fn use_session_temp_branch_stays_global_when_workspace_temp_exists() {
    let _config = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    write_session_file(
        &ctx,
        TEMP_SESSION_NAME,
        SessionScope::Workspace,
        "messages: []\ntodo_list:\n  goal: workspace goal\n",
    );
    let app = ctx.app.config.clone();

    run_async(ctx.use_session(&app, None, utils::create_abort_signal())).unwrap();

    let session = ctx.session.as_ref().unwrap();
    assert_eq!(session.name(), TEMP_SESSION_NAME);
    assert_eq!(session.scope(), SessionScope::Global);
    assert!(session.todo_list().goal.is_empty());
    assert!(
        ctx.session_file_for(TEMP_SESSION_NAME, SessionScope::Workspace)
            .exists()
    );
}

#[test]
#[serial]
fn use_session_discriminates_session_started_from_session_resumed() {
    let _guard = HelperConfigDirGuard::new();
    let sessions_dir = paths::local_dir("sessions");
    create_dir_all(&sessions_dir).unwrap();
    let _sink = test_sink::install();
    let marker = "sess-started-q8n";

    let mut ctx = create_test_ctx();
    ctx.update_app_config(|app| {
        app.hooks = hooks_map_of(&["session.started", "session.resumed"], marker)
    });
    ctx.role = Some(Role::new("started-role", "Prompt"));
    let app = ctx.app.config.clone();
    let abort = utils::create_abort_signal();
    run_async(ctx.use_session(&app, Some("hook-fresh"), abort.clone())).unwrap();

    let captures = marker_captures(marker);
    assert_eq!(captures.len(), 1, "a new session fires exactly one event");
    assert_eq!(captures[0].hook_name, format!("{marker}-session.started"));
    assert_eq!(
        captures[0]
            .envs
            .get("COYOTE_SESSION_ID")
            .map(String::as_str),
        Some("hook-fresh")
    );
    assert_eq!(
        captures[0].envs.get("COYOTE_ROLE").map(String::as_str),
        Some("started-role"),
        "session.started must carry the active role"
    );

    // Resuming a persisted session fires session.resumed, never
    // session.started, and carries the role the session holds.
    let session_path = ctx.session_file("hook-resume");
    ensure_parent_exists(&session_path).unwrap();
    write(
        &session_path,
        "model: test-seeded:test-chat\nrole_name: resumed-role\nmessages: []\n",
    )
    .unwrap();
    let mut resumed_ctx = create_test_ctx();
    resumed_ctx.update_app_config(|app| {
        app.hooks = hooks_map_of(&["session.started", "session.resumed"], marker)
    });
    let resumed_app = resumed_ctx.app.config.clone();
    run_async(resumed_ctx.use_session(&resumed_app, Some("hook-resume"), abort)).unwrap();
    let captures = marker_captures(marker);
    let started: Vec<_> = captures
        .iter()
        .filter(|capture| capture.hook_name == format!("{marker}-session.started"))
        .collect();
    let resumed: Vec<_> = captures
        .iter()
        .filter(|capture| capture.hook_name == format!("{marker}-session.resumed"))
        .collect();
    assert_eq!(started.len(), 1, "resume must not fire session.started");
    assert_eq!(resumed.len(), 1, "resume fires exactly one session.resumed");
    assert_eq!(
        resumed[0].envs.get("COYOTE_SESSION_ID").map(String::as_str),
        Some("hook-resume")
    );
    assert_eq!(
        resumed[0].envs.get("COYOTE_ROLE").map(String::as_str),
        Some("resumed-role"),
        "session.resumed must carry the session-held role"
    );
}

#[test]
#[serial]
fn resolved_hooks_resolves_role_hooks_after_session_resume() {
    let _guard = HelperConfigDirGuard::new();
    let sessions_dir = paths::local_dir("sessions");
    create_dir_all(&sessions_dir).unwrap();
    let roles_dir = paths::roles_dir();
    create_dir_all(&roles_dir).unwrap();
    write(
        roles_dir.join("resume-hooked.md"),
        "---\nhooks:\n  session.ended:\n    - name: resume-role-probe\n      command: role-cmd\n---\nYou are hooked.",
    )
    .unwrap();

    let seed_ctx = create_test_ctx();
    let session_path = seed_ctx.session_file("resume-role");
    ensure_parent_exists(&session_path).unwrap();
    write(
        &session_path,
        "model: test-seeded:test-chat\nrole_name: resume-hooked\nmessages: []\n",
    )
    .unwrap();

    let mut ctx = create_test_ctx();
    let app = ctx.app.config.clone();
    let abort = utils::create_abort_signal();
    run_async(ctx.use_session(&app, Some("resume-role"), abort)).unwrap();
    assert!(ctx.role.is_none());

    let resolved = ctx.resolved_hooks(HookEvent::SessionEnded);
    assert_eq!(resolved.len(), 1, "resumed session must restore role hooks");
    assert_eq!(resolved[0].name, "resume-role-probe");
}

#[test]
#[serial]
fn use_session_adopts_persisted_todo_state() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    ctx.edit_todos(|t| t.init("stale goal"));
    ctx.edit_todos(|t| t.pause("stale question"));
    write_paused_todo_session(&ctx, "with-todos");
    let app = ctx.app.config.clone();

    run_async(ctx.use_session(&app, Some("with-todos"), utils::create_abort_signal())).unwrap();

    assert_eq!(ctx.todo().list().goal, "Ship feature");
    assert_eq!(ctx.todo().list().todos.len(), 1);
    assert_eq!(ctx.todo().paused(), Some("Which database?"));
}

#[test]
#[serial]
fn use_session_with_the_same_todo_state_leaves_it_clean_and_publishes_once() {
    const PROBE: &str = "switch-probe-x7x";
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    ctx.edit_todos(|t| t.init("Ship feature"));
    ctx.edit_todos(|t| t.add(PROBE, None)).unwrap();
    ctx.edit_todos(|t| t.pause("Which database?"));
    let session_path = ctx.session_file("same-todos");
    ensure_parent_exists(&session_path).unwrap();
    write(
        &session_path,
        format!(
            "model: test-seeded:test-chat\nmessages: []\ntodo_list:\n  goal: Ship feature\n  todos:\n    - id: 1\n      desc: {PROBE}\n      done: false\nauto_continue_paused: Which database?\n"
        ),
    )
    .unwrap();
    let app = ctx.app.config.clone();
    let recording = crate::events::RecordingSink::install();

    run_async(ctx.use_session(&app, Some("same-todos"), utils::create_abort_signal())).unwrap();

    assert_eq!(todo_updates_bearing(&recording, PROBE).len(), 1);
    assert!(!ctx.session.as_ref().unwrap().dirty());
}

#[test]
#[serial]
fn use_session_without_todo_state_resets_ctx() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    ctx.edit_todos(|t| t.init("stale goal"));
    ctx.edit_todos(|t| t.add("stale task", None)).unwrap();
    ctx.edit_todos(|t| t.pause("stale question"));
    let session_path = ctx.session_file("plain");
    ensure_parent_exists(&session_path).unwrap();
    write(
        &session_path,
        "model: test-seeded:test-chat\nmessages: []\n",
    )
    .unwrap();
    let app = ctx.app.config.clone();

    run_async(ctx.use_session(&app, Some("plain"), utils::create_abort_signal())).unwrap();

    assert_eq!(*ctx.todo().list(), TodoList::default());
    assert!(ctx.todo().paused().is_none());
}

#[test]
#[serial]
fn use_session_new_session_carries_in_flight_todo_state() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    ctx.edit_todos(|t| t.init("Ship feature"));
    ctx.edit_todos(|t| t.add("Write code", None)).unwrap();
    ctx.edit_todos(|t| t.pause("Which database?"));
    let app = ctx.app.config.clone();

    run_async(ctx.use_session(&app, Some("mid-task"), utils::create_abort_signal())).unwrap();

    assert_eq!(ctx.todo().list().goal, "Ship feature");
    assert_eq!(ctx.todo().paused(), Some("Which database?"));
    let session = ctx.session.as_ref().unwrap();
    assert_eq!(session.todo_list().goal, "Ship feature");
    assert_eq!(session.auto_continue_paused(), Some("Which database?"));
}

#[test]
#[serial]
fn restored_pause_resumes_in_ctx_and_session_mirror() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    write_paused_todo_session(&ctx, "paused");
    let app = ctx.app.config.clone();
    run_async(ctx.use_session(&app, Some("paused"), utils::create_abort_signal())).unwrap();
    assert_eq!(ctx.todo().paused(), Some("Which database?"));
    assert!(ctx.todo().list().has_incomplete());

    ctx.edit_todos(TodoState::resume);

    assert!(ctx.todo().paused().is_none());
    assert!(
        ctx.session
            .as_ref()
            .unwrap()
            .auto_continue_paused()
            .is_none(),
        "a subsequent save must not resurrect the pause"
    );
}

/// A read-all or dismiss-all the UI made before a session switch names
/// the notices it saw, so the session switched to keeps its own.
#[test]
#[serial]
fn read_all_and_dismiss_all_from_before_a_switch_leave_the_new_sessions_notices() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    let session_path = ctx.session_file("other-notices");
    ensure_parent_exists(&session_path).unwrap();
    write(
        &session_path,
        "model: test-seeded:test-chat\nmessages: []\nnotifications:\n- id: n1\n  source: job\n  who: job_1\n  summary: execute_command finished\n  received: 7\n",
    )
    .unwrap();
    ctx.apply_notice_changes([knock_filed()]);
    let seen = ctx.notices.ids();
    let app = ctx.app.config.clone();

    run_async(ctx.use_session(&app, Some("other-notices"), utils::create_abort_signal())).unwrap();
    ctx.apply_notice_changes([
        NoticeChange::Read(seen.clone()),
        NoticeChange::Dismissed(seen),
    ]);
    assert_eq!(ctx.notices.ids(), ["n1"]);
    assert_eq!(ctx.notices.unread(), 1);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn mesh_runtime_survives_use_agent_and_exit_agent() {
    let _guard = HelperConfigDirGuard::new();
    let started = crate::mesh::test_support::started_runtime("rc-agent").await;
    let mut ctx = create_test_ctx();
    ctx.app.mesh.install(started.runtime.clone()).unwrap();
    let runtime_before = ctx.app.mesh.get().unwrap();
    let slot_before = Arc::clone(&ctx.app.mesh);

    let app = ctx.app.config.clone();
    let agent_name = format!(
        "test_mesh_agent_{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let agent_dir = paths::agent_data_dir(&agent_name);
    create_dir_all(&agent_dir).unwrap();
    write(
        agent_dir.join("config.yaml"),
        format!("name: {agent_name}\ninstructions: hi\n"),
    )
    .unwrap();

    ctx.use_agent(&app, &agent_name, None, utils::create_abort_signal())
        .await
        .unwrap();
    assert!(ctx.agent.is_some());
    ctx.exit_agent(&app).unwrap();
    assert!(ctx.agent.is_none());

    assert!(Arc::ptr_eq(&runtime_before, &ctx.app.mesh.get().unwrap()));
    assert!(Arc::ptr_eq(&slot_before, &ctx.app.mesh));
    assert!(ctx.app.mesh.stop().await.unwrap());
    started.relay_handle.abort();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn exit_agent_keeps_the_mesh_tools_declared_at_top_level() {
    let _guard = HelperConfigDirGuard::new();
    let started = crate::mesh::test_support::started_runtime("rc-exit-mesh").await;
    let mut ctx = create_test_ctx();
    ctx.update_app_config(|app| app.mesh.enabled = true);
    ctx.app.mesh.install(started.runtime.clone()).unwrap();
    let app = ctx.app.config.clone();

    ctx.exit_agent(&app).unwrap();
    assert_eq!(mesh_tool_names(&ctx), ALL_MESH_TOOLS);

    let mesh_off = AppConfig {
        mesh: crate::config::MeshConfig {
            enabled: false,
            ..app.mesh.clone()
        },
        ..(*app).clone()
    };
    ctx.exit_agent(&mesh_off).unwrap();
    assert!(mesh_tool_names(&ctx).is_empty());

    assert!(ctx.app.mesh.stop().await.unwrap());
    started.relay_handle.abort();
}

#[test]
#[serial]
fn use_agent_errors_when_already_in_session() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    ctx.session = Some(Session::default());

    let app = ctx.app.config.clone();
    let agent_name = format!(
        "test_agent_{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let agent_dir = paths::agent_data_dir(&agent_name);
    create_dir_all(&agent_dir).unwrap();
    write(
        agent_dir.join("config.yaml"),
        format!("name: {agent_name}\ninstructions: hi\n"),
    )
    .unwrap();

    ctx.tool_scope.functions.append_job_functions();
    let before_names = declaration_names(&ctx.tool_scope.functions);
    let abort = utils::create_abort_signal();
    let result = run_async(ctx.use_agent(&app, &agent_name, Some("test_session"), abort));
    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("Already in a session")
    );
    assert!(
        ctx.agent.is_none(),
        "Agent should not be set when session check fails"
    );
    assert!(ctx.delegate.is_none());
    assert_eq!(declaration_names(&ctx.tool_scope.functions), before_names);
}

#[test]
#[serial]
fn use_agent_errors_when_already_in_session_even_without_session_name() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    ctx.session = Some(Session::default());

    let app = ctx.app.config.clone();
    let agent_name = format!(
        "test_agent_{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let agent_dir = paths::agent_data_dir(&agent_name);
    create_dir_all(&agent_dir).unwrap();
    write(
        agent_dir.join("config.yaml"),
        format!("name: {agent_name}\ninstructions: hi\n"),
    )
    .unwrap();

    ctx.tool_scope.functions.append_job_functions();
    let before_names = declaration_names(&ctx.tool_scope.functions);
    let abort = utils::create_abort_signal();
    let result = run_async(ctx.use_agent(&app, &agent_name, None, abort));
    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("Already in a session")
    );
    assert!(
        ctx.agent.is_none(),
        "Agent should not be set when session check fails"
    );
    assert!(ctx.delegate.is_none());
    assert_eq!(declaration_names(&ctx.tool_scope.functions), before_names);
}

#[test]
#[serial]
fn use_agent_errors_when_graph_agent_given_explicit_session() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();

    let app = ctx.app.config.clone();
    let agent_name = format!(
        "test_graph_agent_{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let agent_dir = paths::agent_data_dir(&agent_name);
    create_dir_all(&agent_dir).unwrap();
    write(
        agent_dir.join("graph.yaml"),
        format!(
            "name: {agent_name}\nversion: \"1.0\"\nstart: done\nnodes:\n  done:\n    type: end\n    output: ok\n"
        ),
    )
    .unwrap();

    let abort = utils::create_abort_signal();
    let result = run_async(ctx.use_agent(&app, &agent_name, Some("test_session"), abort));

    assert!(result.is_err());
    assert_eq!(
        result.unwrap_err().to_string(),
        format!(
            "Graph-based agent '{agent_name}' has no `session:` block in its graph.yaml, so it cannot hold a session. Add a `session:` block (see the Graph Agents wiki page, \"Sessions\") to enable one."
        )
    );
    assert!(
        ctx.agent.is_none(),
        "Agent should not be set when the graph-agent session guard fails"
    );
}

#[test]
#[serial]
fn use_agent_graph_session_error_names_canonical_reserved_agent() {
    let guard = HelperConfigDirGuard::new();
    let dir = guard.path.join("builtin-envoy");
    create_dir_all(&dir).unwrap();
    write(
        dir.join("graph.yaml"),
        "name: envoy\nversion: \"1.0\"\nstart: done\nnodes:\n  done:\n    type: end\n    output: ok\n",
    )
    .unwrap();
    let _data_dir = EnvVarGuard::set("ENVOY_DATA_DIR", &dir);
    let _config_file = EnvVarGuard::unset("ENVOY_CONFIG_FILE");
    let _source = BuiltinSourceGuard::new(Arc::new(FixedDirSource(dir)));
    let mut ctx = create_test_ctx();
    let app = ctx.app.config.clone();

    let abort = utils::create_abort_signal();
    let err = run_async(ctx.use_agent(&app, "En-Voy", Some("sess"), abort))
        .expect_err("graph agent with explicit session must be refused");

    let msg = err.to_string();
    assert!(msg.contains("has no `session:` block"), "{msg}");
    assert!(msg.contains("'envoy'"), "{msg}");
    assert!(!msg.contains("En-Voy"), "{msg}");
    assert!(ctx.agent.is_none());
}

#[test]
#[serial]
fn use_agent_skips_inherited_session_for_graph_agent() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    ctx.update_app_config(|app| app.agent_session = Some("inherited".to_string()));

    let app = ctx.app.config.clone();
    let agent_name = format!(
        "test_graph_agent_{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let agent_dir = paths::agent_data_dir(&agent_name);
    create_dir_all(&agent_dir).unwrap();
    write(
        agent_dir.join("graph.yaml"),
        format!(
            "name: {agent_name}\nversion: \"1.0\"\nstart: done\nnodes:\n  done:\n    type: end\n    output: ok\n"
        ),
    )
    .unwrap();

    let abort = utils::create_abort_signal();
    run_async(ctx.use_agent(&app, &agent_name, None, abort)).unwrap();

    assert!(ctx.agent.is_some(), "Graph agent should load successfully");
    assert!(
        ctx.session.is_none(),
        "A graph agent without a session block must not engage a session, not even an inherited default"
    );
}

#[test]
#[serial]
fn use_agent_engages_an_explicit_session_for_a_block_graph_agent() {
    let _guard = HelperConfigDirGuard::new();
    let agent_name = unique_name("test_block_graph_agent");
    write_graph_agent(&agent_name, GRAPH_SESSION_BLOCK);
    let mut ctx = create_test_ctx();
    let app = ctx.app.config.clone();

    run_async(ctx.use_agent(&app, &agent_name, Some("s"), utils::create_abort_signal())).unwrap();

    assert!(ctx.agent.is_some());
    assert_eq!(ctx.session.as_ref().map(|s| s.name()), Some("s"));
}

#[test]
#[serial]
fn use_agent_engages_the_inherited_session_for_a_block_graph_agent() {
    let _guard = HelperConfigDirGuard::new();
    let agent_name = unique_name("test_block_graph_agent");
    write_graph_agent(&agent_name, GRAPH_SESSION_BLOCK);
    let mut ctx = create_test_ctx();
    ctx.update_app_config(|app| app.agent_session = Some("inherited".to_string()));
    let app = ctx.app.config.clone();

    run_async(ctx.use_agent(&app, &agent_name, None, utils::create_abort_signal())).unwrap();

    assert_eq!(ctx.session.as_ref().map(|s| s.name()), Some("inherited"));
}

#[test]
#[serial]
fn use_agent_refuses_a_block_graph_agent_whose_chat_tools_are_denied() {
    let _guard = HelperConfigDirGuard::new();
    let tools_dir = paths::global_tools_dir();
    create_dir_all(&tools_dir).unwrap();
    write(
        tools_dir.join("fs_read.sh"),
        "#!/usr/bin/env bash\n# @describe Read a file.\n# @option --path! The file\nmain() { cat \"$argc_path\"; }\n",
    )
    .unwrap();
    let agent_name = unique_name("test_block_graph_agent");
    write_graph_agent(
        &agent_name,
        "global_tools:\n  - fs_read.sh\nsession:\n  chat:\n    instructions: hi\n    tools: [user__select]\n",
    );
    let mut ctx = create_test_ctx();
    ctx.model = fc_model("agent-model");
    let app = ctx.app.config.clone();

    let err = run_async(ctx.use_agent(&app, &agent_name, None, utils::create_abort_signal()))
        .unwrap_err();

    let text = format!("{err:#}");
    assert!(
        text.contains(&format!(
            "Failed to load graph.yaml for agent '{agent_name}'"
        )),
        "{text}"
    );
    assert!(
        text.contains(
            "session.chat.tools entry 'user__select' is not allowed in the chat turn (the agent__, job__, todo__, user__, memory__ and mesh__ built-in families are refused)"
        ),
        "{text}"
    );
    assert!(ctx.agent.is_none());
}

#[test]
#[serial]
fn use_agent_engages_a_block_graph_agent_whose_chat_tools_name_write_and_exec_globals() {
    let _guard = HelperConfigDirGuard::new();
    write_global_tool_stubs(&["fs_write", "execute_command"]);
    let agent_name = unique_name("test_block_graph_agent");
    write_graph_agent(
        &agent_name,
        "global_tools:\n  - fs_write.sh\n  - execute_command.sh\nsession:\n  chat:\n    instructions: hi\n    tools: [fs_write, execute_command]\n",
    );
    let mut ctx = create_test_ctx();
    ctx.model = fc_model("agent-model");
    let app = ctx.app.config.clone();

    run_async(ctx.use_agent(&app, &agent_name, None, utils::create_abort_signal())).unwrap();

    assert!(ctx.agent.is_some());
}

#[test]
#[serial]
fn use_agent_refuses_a_block_graph_agent_whose_chat_tools_name_undeclared_write_and_exec_globals() {
    let _guard = HelperConfigDirGuard::new();
    write_global_tool_stubs(&["fs_read"]);
    let agent_name = unique_name("test_block_graph_agent");
    write_graph_agent(
        &agent_name,
        "global_tools:\n  - fs_read.sh\nsession:\n  chat:\n    instructions: hi\n    tools: [fs_write, execute_command]\n",
    );
    let mut ctx = create_test_ctx();
    ctx.model = fc_model("agent-model");
    let app = ctx.app.config.clone();

    let err = run_async(ctx.use_agent(&app, &agent_name, None, utils::create_abort_signal()))
        .unwrap_err();

    let text = format!("{err:#}");
    for tool in ["fs_write", "execute_command"] {
        assert!(
            text.contains(&format!(
                "session.chat.tools entry '{tool}' must name a GLOBAL tool declared for this agent (agent-local tools.* subcommands are not allowed)"
            )),
            "{text}"
        );
    }
    assert!(
        text.contains("Graph validation failed with 2 error(s)"),
        "{text}"
    );
    assert!(ctx.agent.is_none());
}

#[test]
#[serial]
fn use_agent_refuses_a_block_graph_agent_whose_chat_tools_name_an_agent_local_tool() {
    let _guard = HelperConfigDirGuard::new();
    let agent_name = unique_name("test_block_graph_agent");
    write_graph_agent(
        &agent_name,
        "session:\n  chat:\n    instructions: hi\n    tools: [local_probe]\n",
    );
    write(
        paths::agent_data_dir(&agent_name).join("tools.sh"),
        "#!/usr/bin/env bash\n# @describe Agent-local tools\n\n# @cmd Probe the agent\nlocal_probe() { echo probe; }\n",
    )
    .unwrap();
    let mut ctx = create_test_ctx();
    ctx.model = fc_model("agent-model");
    let app = ctx.app.config.clone();

    let err = run_async(ctx.use_agent(&app, &agent_name, None, utils::create_abort_signal()))
        .unwrap_err();

    let text = format!("{err:#}");
    assert!(
        text.contains(
            "session.chat.tools entry 'local_probe' must name a GLOBAL tool declared for this agent (agent-local tools.* subcommands are not allowed)"
        ),
        "{text}"
    );
    assert!(
        text.contains("Graph validation failed with 1 error(s)"),
        "{text}"
    );
    assert!(ctx.agent.is_none());
    assert!(ctx.session.is_none());
}

#[test]
#[serial]
fn use_agent_refuses_a_block_graph_agent_whose_chat_tools_need_function_calling() {
    let _guard = HelperConfigDirGuard::new();
    let tools_dir = paths::global_tools_dir();
    create_dir_all(&tools_dir).unwrap();
    write(
        tools_dir.join("fs_read.sh"),
        "#!/usr/bin/env bash\n# @describe Read a file.\n# @option --path! The file\nmain() { cat \"$argc_path\"; }\n",
    )
    .unwrap();
    let agent_name = unique_name("test_block_graph_agent");
    write_graph_agent(
        &agent_name,
        "global_tools:\n  - fs_read.sh\nsession:\n  chat:\n    instructions: hi\n    tools: [fs_read]\n    model: test-seeded:plain\n",
    );
    let mut ctx = create_test_ctx();
    ctx.model = fc_model("agent-model");
    let app = ctx.app.config.clone();

    let err = run_async(ctx.use_agent(&app, &agent_name, None, utils::create_abort_signal()))
        .unwrap_err();

    let text = format!("{err:#}");
    assert!(
        text.contains(
            "session.chat.tools: tools unavailable on 'test-seeded:plain' (no function calling)"
        ),
        "{text}"
    );
    assert!(ctx.agent.is_none());
}

#[test]
#[serial]
fn use_agent_accepts_a_skill_tool_by_name_and_only_warns_when_skills_are_off() {
    install_log_collector();
    let _guard = HelperConfigDirGuard::new();
    let agent_name = unique_name("test_block_graph_agent");
    write_graph_agent(
        &agent_name,
        "session:\n  chat:\n    instructions: hi\n    tools: [skill__load]\n",
    );
    // The warn buffer is process-global; keep only this entry's lines.
    const MARKER: &str = "session.chat.tools entry 'skill__load'";
    let skill_warnings_since = |before: usize| -> Vec<String> {
        warn_snapshot()
            .split_off(before)
            .into_iter()
            .filter(|m| m.contains(MARKER))
            .collect()
    };

    let mut ctx = create_test_ctx();
    ctx.model = fc_model("agent-model");
    let app = ctx.app.config.clone();
    let before = warn_snapshot().len();
    run_async(ctx.use_agent(&app, &agent_name, None, utils::create_abort_signal())).unwrap();
    assert!(ctx.agent.is_some());
    let added = skill_warnings_since(before);
    assert!(added.is_empty(), "{added:?}");

    let mut ctx = create_test_ctx();
    ctx.model = fc_model("agent-model");
    ctx.update_app_config(|app| app.skills_enabled = false);
    let app = ctx.app.config.clone();
    let before = warn_snapshot().len();
    run_async(ctx.use_agent(&app, &agent_name, None, utils::create_abort_signal())).unwrap();
    assert!(ctx.agent.is_some());
    assert_eq!(
        skill_warnings_since(before),
        [
            "Warning: session.chat.tools entry 'skill__load' names a skill tool, but skill tools are not declared for this agent (skills_enabled: false or function calling off), so it will not be declared"
        ]
    );

    let typo_agent = unique_name("test_block_graph_agent");
    write_graph_agent(
        &typo_agent,
        "session:\n  chat:\n    instructions: hi\n    tools: [skill__nonexistent]\n",
    );
    let mut ctx = create_test_ctx();
    ctx.model = fc_model("agent-model");
    let app = ctx.app.config.clone();
    let err = run_async(ctx.use_agent(&app, &typo_agent, None, utils::create_abort_signal()))
        .unwrap_err();
    let text = format!("{err:#}");
    assert!(
        text.contains(
            "session.chat.tools entry 'skill__nonexistent' must name a GLOBAL tool declared for this agent (agent-local tools.* subcommands are not allowed)"
        ),
        "{text}"
    );
    assert!(ctx.agent.is_none());
}

#[test]
#[serial]
fn use_agent_warns_once_for_memory_on_a_non_fc_chat_model() {
    install_log_collector();
    let _guard = HelperConfigDirGuard::new();
    let model_name = unique_name("plain");
    let agent_name = unique_name("test_block_graph_agent");
    write_graph_agent(
        &agent_name,
        &format!(
            "session:\n  chat:\n    instructions: hi\n    memory: true\n    model: test-seeded:{model_name}\n"
        ),
    );
    let mut ctx = create_test_ctx();
    ctx.model = fc_model("agent-model");
    let app = ctx.app.config.clone();

    run_async(ctx.use_agent(&app, &agent_name, Some("s"), utils::create_abort_signal())).unwrap();
    assert!(ctx.graph_chat_fc_warned);
    let block = ctx.agent.as_ref().unwrap().graph_session().unwrap().clone();
    let non_fc_model =
        Model::retrieve_model(&app, &format!("test-seeded:{model_name}"), ModelType::Chat).unwrap();
    assert!(
        crate::graph::session_turn::chat_tool_declarations(&mut ctx, &block, &non_fc_model)
            .is_none()
    );

    let warnings: Vec<String> = warn_snapshot()
        .into_iter()
        .filter(|m| m.contains(&model_name))
        .collect();
    assert_eq!(
        warnings,
        [format!(
            "Warning: session.chat.memory: memory tools unavailable on 'test-seeded:{model_name}' (no function calling); the MEMORY.md section is inlined with the without-tools cap"
        )]
    );
    assert!(ctx.agent.is_some());
}

#[test]
#[serial]
fn use_agent_with_a_session_fires_session_started_for_a_block_graph_agent() {
    let _guard = HelperConfigDirGuard::new();
    let _sink = test_sink::install();
    let marker = "graph-sess-started-t3k";
    let agent_name = unique_name("test_block_graph_agent");
    write_graph_agent(
        &agent_name,
        &format!("{GRAPH_SESSION_BLOCK}{ADMIT_GLOBAL_HOOKS}"),
    );
    let mut ctx = create_test_ctx();
    ctx.update_app_config(|app| {
        app.hooks = hooks_map_of(&["session.started", "session.resumed"], marker)
    });
    let app = ctx.app.config.clone();

    run_async(ctx.use_agent(&app, &agent_name, Some("s"), utils::create_abort_signal())).unwrap();

    let captures = marker_captures(marker);
    assert_eq!(captures.len(), 1, "{captures:?}");
    assert_eq!(captures[0].hook_name, format!("{marker}-session.started"));
}

#[test]
#[serial]
fn use_agent_with_a_persisted_session_fires_session_resumed_for_a_block_graph_agent() {
    let _guard = HelperConfigDirGuard::new();
    let _sink = test_sink::install();
    let marker = "graph-sess-resumed-p7w";
    let agent_name = unique_name("test_block_graph_agent");
    write_graph_agent(
        &agent_name,
        &format!("{GRAPH_SESSION_BLOCK}{ADMIT_GLOBAL_HOOKS}"),
    );
    let session_path = paths::agent_sessions_dir(&agent_name).join("s.yaml");
    ensure_parent_exists(&session_path).unwrap();
    write(
        &session_path,
        "model: test-seeded:test-chat\nmessages: []\n",
    )
    .unwrap();
    let mut ctx = create_test_ctx();
    ctx.update_app_config(|app| {
        app.hooks = hooks_map_of(&["session.started", "session.resumed"], marker)
    });
    let app = ctx.app.config.clone();

    run_async(ctx.use_agent(&app, &agent_name, Some("s"), utils::create_abort_signal())).unwrap();

    let captures = marker_captures(marker);
    assert_eq!(captures.len(), 1, "{captures:?}");
    assert_eq!(captures[0].hook_name, format!("{marker}-session.resumed"));
}

#[test]
#[serial]
fn use_agent_suppresses_inherited_session_in_isolated_macro() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    ctx.macro_flag = true;
    ctx.update_app_config(|app| app.agent_session = Some("inherited".to_string()));

    let app = ctx.app.config.clone();
    let agent_name = format!(
        "test_agent_{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let agent_dir = paths::agent_data_dir(&agent_name);
    create_dir_all(&agent_dir).unwrap();
    write(
        agent_dir.join("config.yaml"),
        format!("name: {agent_name}\ninstructions: hi\n"),
    )
    .unwrap();

    let abort = utils::create_abort_signal();
    run_async(ctx.use_agent(&app, &agent_name, None, abort)).unwrap();

    assert!(
        ctx.session.is_none(),
        "an isolated macro must keep suppressing the agent's default session"
    );
}

#[test]
#[serial]
fn use_agent_engages_inherited_session_in_non_isolated_macro() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    ctx.macro_flag = true;
    ctx.macro_non_isolated = true;
    ctx.update_app_config(|app| app.agent_session = Some("inherited".to_string()));

    let app = ctx.app.config.clone();
    let agent_name = format!(
        "test_agent_{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let agent_dir = paths::agent_data_dir(&agent_name);
    create_dir_all(&agent_dir).unwrap();
    write(
        agent_dir.join("config.yaml"),
        format!("name: {agent_name}\ninstructions: hi\n"),
    )
    .unwrap();

    let abort = utils::create_abort_signal();
    run_async(ctx.use_agent(&app, &agent_name, None, abort)).unwrap();

    assert!(
        ctx.session.is_some(),
        "a non-isolated macro's agent step must engage the default session as if typed"
    );
}

#[test]
#[serial]
fn use_agent_resets_pre_agent_todo_state() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    // No session attached: use_agent bails on an existing one, so the
    // pre-agent state only ever lives on the bare ctx.
    ctx.edit_todos(|t| t.init("pre-agent goal"));
    ctx.edit_todos(|t| t.add("pre-agent task", None)).unwrap();
    ctx.edit_todos(|t| t.pause("pre-agent question"));

    let app = ctx.app.config.clone();
    let agent_name = format!(
        "test_agent_{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let agent_dir = paths::agent_data_dir(&agent_name);
    create_dir_all(&agent_dir).unwrap();
    write(
        agent_dir.join("config.yaml"),
        format!("name: {agent_name}\ninstructions: hi\n"),
    )
    .unwrap();

    let abort = utils::create_abort_signal();
    run_async(ctx.use_agent(&app, &agent_name, Some("agent_session"), abort)).unwrap();

    assert_eq!(*ctx.todo().list(), TodoList::default());
    assert!(ctx.todo().paused().is_none());
    let session = ctx.session.as_ref().expect("agent session should engage");
    assert!(
        session.todo_list().is_default(),
        "pre-agent todo state must not leak into the agent session"
    );
    assert!(session.auto_continue_paused().is_none());
}

#[test]
#[serial]
fn use_agent_cancels_running_jobs_of_previous_supervisor() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    let app = ctx.app.config.clone();
    let agent_name = format!(
        "test_agent_{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let agent_dir = paths::agent_data_dir(&agent_name);
    create_dir_all(&agent_dir).unwrap();
    write(
        agent_dir.join("config.yaml"),
        format!("name: {agent_name}\ninstructions: hi\n"),
    )
    .unwrap();

    let job_sig = utils::create_abort_signal();
    let old_sup = Arc::new(RwLock::new(
        Supervisor::new(4, 3).with_max_concurrent_jobs(1),
    ));
    old_sup
        .write()
        .register(make_running_job(job_sig.clone()))
        .unwrap();
    ctx.supervisor = Some(old_sup);

    run_async(ctx.use_agent(&app, &agent_name, None, utils::create_abort_signal())).unwrap();

    assert!(
        job_sig.aborted(),
        "running jobs of the previous supervisor must be cancelled"
    );
    assert!(ctx.supervisor.is_some());
}

#[test]
#[serial]
fn exit_agent_cancels_running_jobs() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    let app = ctx.app.config.clone();

    let job_sig = utils::create_abort_signal();
    let sup = Arc::new(RwLock::new(
        Supervisor::new(4, 3).with_max_concurrent_jobs(1),
    ));
    sup.write()
        .register(make_running_job(job_sig.clone()))
        .unwrap();
    ctx.agent = Some(Agent::test_new(AgentConfig::default()));
    ctx.supervisor = Some(sup);

    ctx.exit_agent(&app).unwrap();

    assert!(job_sig.aborted(), "exit_agent must cancel running jobs");
    assert!(ctx.supervisor.is_none());
}

#[test]
#[serial]
fn use_session_applies_persisted_mcp_tools_immediately() {
    // use_session rebuilds the tool scope BEFORE `self.session` is
    // assigned, so a re-attached session's persisted allowlist is
    // enforced only by the filter refresh that runs after the
    // assignment. Drive the real use_session against a session file on
    // disk to prove that refresh happens.
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = RequestContext::new(mcp_app_state(&["gh"]), WorkingMode::Cmd);
    let session_path = ctx.session_file("persisted");
    ensure_parent_exists(&session_path).unwrap();
    write(
        &session_path,
        "model: test-seeded:test-chat\nmessages: []\nmcp_tools:\n  gh:\n    - get_*\n",
    )
    .unwrap();
    let app = ctx.app.config.clone();

    run_async(ctx.use_session(&app, Some("persisted"), utils::create_abort_signal())).unwrap();

    let filter = ctx
        .tool_scope
        .mcp_runtime
        .tool_filters
        .get("gh")
        .expect("a re-attached session's persisted map must apply immediately");
    assert!(filter.allows("get_issue"));
    assert!(!filter.allows("delete_repo"));
}

#[test]
#[serial]
fn use_agent_applies_agent_filters_without_a_session() {
    let _guard = HelperConfigDirGuard::new();
    let config_path = paths::agent_config_file("filterer");
    ensure_parent_exists(&config_path).unwrap();
    write(
        &config_path,
        "name: filterer\ninstructions: hi\nmcp_tools:\n  gh:\n    - get_*\n",
    )
    .unwrap();
    let mut ctx = RequestContext::new(mcp_app_state(&["gh"]), WorkingMode::Cmd);
    let app = ctx.app.config.clone();

    run_async(ctx.use_agent(&app, "filterer", None, utils::create_abort_signal())).unwrap();

    let filter = ctx
        .tool_scope
        .mcp_runtime
        .tool_filters
        .get("gh")
        .expect("the agent layer must apply on the no-session use_agent path");
    assert!(filter.allows("get_issue"));
    assert!(!filter.allows("delete_repo"));
}
