use crate::config::request_context::RequestContext;
use crate::config::request_context::test_support::{
    HelperConfigDirGuard, StubServers, TOGGLE_AGENT, agent_mcp_toggle_ctx, blocked_mcp_ctx,
    create_test_ctx, gh_get_only_map, mcp_app_state, run_async, strings, toggle_mcp,
    use_session_with_stubs,
};
use crate::config::session::Session;
use crate::config::{Role, RoleLike, WorkingMode};
use crate::utils;
use indexmap::IndexMap;
use serial_test::serial;
use std::sync::Arc;

#[test]
#[serial]
fn set_enabled_mcp_servers_is_refused_under_a_top_level_agent() {
    let _guard = HelperConfigDirGuard::new();
    let mut servers = StubServers::new();
    let mut ctx = agent_mcp_toggle_ctx(&["declsrv"], &["declsrv", "othersrv"]);
    let set_othersrv = |ctx: &mut RequestContext| {
        run_async(ctx.update("enabled_mcp_servers othersrv", utils::create_abort_signal()))
            .unwrap_err()
            .to_string()
    };
    let expected = format!(
        "Under an agent, add or remove MCP servers for now with `{}` or `{}`; \
             the agent's own servers come from its config, edit it with `{}`.",
        ctx.render_hints(".mcp enable"),
        ctx.render_hints(".mcp disable"),
        ctx.render_hints(".edit agent-config")
    );

    assert_eq!(set_othersrv(&mut ctx), expected);
    assert_eq!(
        ctx.agent.as_ref().unwrap().mcp_server_names(),
        strings(&["declsrv"])
    );

    use_session_with_stubs(&mut ctx, &mut servers, "mcp-set");
    let snapshot = ctx.session.as_ref().unwrap().enabled_mcp_servers();
    assert_eq!(set_othersrv(&mut ctx), expected);
    assert_eq!(
        ctx.session.as_ref().unwrap().enabled_mcp_servers(),
        snapshot
    );
    assert!(
        ctx.session
            .as_ref()
            .unwrap()
            .mcp_server_additions()
            .is_empty()
    );
    assert_eq!(
        ctx.agent.as_ref().unwrap().mcp_server_names(),
        strings(&["declsrv"])
    );
}

#[test]
#[serial]
fn set_mcp_tools_under_an_agent_is_allowed_only_for_a_user_addition() {
    let _guard = HelperConfigDirGuard::new();
    let mut servers = StubServers::new();
    let mut ctx = agent_mcp_toggle_ctx(&["declsrv"], &["declsrv", "othersrv"]);

    let err = run_async(ctx.update("mcp_tools.declsrv read_*", utils::create_abort_signal()))
        .unwrap_err()
        .to_string();
    assert_eq!(
        err,
        format!(
            "MCP server 'declsrv' and its tool filters come from the config of agent '{TOGGLE_AGENT}'; \
                 edit them there with `{}` instead.",
            ctx.render_hints(".edit agent-config")
        )
    );
    assert_eq!(ctx.agent.as_ref().unwrap().mcp_tools(), None);

    let err = run_async(ctx.update("mcp_tools.othersrv read_*", utils::create_abort_signal()))
        .unwrap_err()
        .to_string();
    assert!(err.contains("is not enabled in this context"), "{err}");

    toggle_mcp(&mut ctx, &mut servers, "enable", "othersrv").unwrap();
    run_async(ctx.update("mcp_tools.othersrv read_*", utils::create_abort_signal())).unwrap();
    assert_eq!(
        ctx.agent.as_ref().unwrap().mcp_tools(),
        Some(IndexMap::from([(
            "othersrv".to_string(),
            strings(&["read_*"])
        )]))
    );
}

#[test]
#[serial]
fn bare_set_mcp_tools_is_refused_under_a_top_level_agent() {
    let _guard = HelperConfigDirGuard::new();
    let mut servers = StubServers::new();
    let mut ctx = agent_mcp_toggle_ctx(&["declsrv"], &["declsrv", "othersrv"]);
    toggle_mcp(&mut ctx, &mut servers, "enable", "othersrv").unwrap();
    run_async(ctx.update("mcp_tools.othersrv read_*", utils::create_abort_signal())).unwrap();
    let before = ctx.agent.as_ref().unwrap().mcp_tools();

    let err = run_async(ctx.update("mcp_tools null", utils::create_abort_signal()))
        .unwrap_err()
        .to_string();

    assert_eq!(
        err,
        format!(
            "The MCP servers of agent '{TOGGLE_AGENT}' and their tool filters come from its config; \
                 edit them with `{}` instead. For a server you added, use `{}`.",
            ctx.render_hints(".edit agent-config"),
            ctx.render_hints(".set mcp_tools.<server>")
        )
    );
    assert!(before.is_some());
    assert_eq!(ctx.agent.as_ref().unwrap().mcp_tools(), before);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn mesh_runtime_survives_set_and_update_app_config() {
    let _guard = HelperConfigDirGuard::new();
    let started = crate::mesh::test_support::started_runtime("rc-set").await;
    let mut ctx = create_test_ctx();
    ctx.app.mesh.install(started.runtime.clone()).unwrap();
    let runtime_before = ctx.app.mesh.get().unwrap();
    let slot_before = Arc::clone(&ctx.app.mesh);
    let app_before = Arc::clone(&ctx.app);

    ctx.update("temperature 0.5", utils::create_abort_signal())
        .await
        .unwrap();
    ctx.update_app_config(|app| app.save = true);

    assert!(
        !Arc::ptr_eq(&app_before, &ctx.app),
        "the AppState must have been replaced for this test to prove anything"
    );
    assert_eq!(ctx.app.config.temperature, Some(0.5));
    assert!(ctx.app.config.save);
    assert!(Arc::ptr_eq(&runtime_before, &ctx.app.mesh.get().unwrap()));
    assert!(Arc::ptr_eq(&slot_before, &ctx.app.mesh));
    assert!(ctx.app.mesh.stop().await.unwrap());
    started.relay_handle.abort();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn set_function_calling_false_refuses_while_mesh_runtime_is_live() {
    let _guard = HelperConfigDirGuard::new();
    let started = crate::mesh::test_support::started_runtime("rc-fc-refuse").await;
    let mut ctx = create_test_ctx();
    ctx.app.mesh.install(started.runtime.clone()).unwrap();
    assert!(ctx.app.config.function_calling_support);
    let app_before = Arc::clone(&ctx.app);

    let err = ctx
        .update(
            "function_calling_support false",
            utils::create_abort_signal(),
        )
        .await
        .unwrap_err()
        .to_string();

    assert!(err.contains("the mesh is running"), "{err}");
    assert!(err.contains(".mesh off"), "{err}");
    assert!(ctx.app.config.function_calling_support);
    assert!(
        Arc::ptr_eq(&app_before, &ctx.app),
        "a refused .set must leave the AppState untouched"
    );
    assert!(ctx.app.mesh.stop().await.unwrap());
    started.relay_handle.abort();
}

#[test]
fn set_function_calling_false_refuses_when_mesh_enabled_in_config_without_a_runtime() {
    let mut ctx = create_test_ctx();
    ctx.update_app_config(|app| app.mesh.enabled = true);
    assert!(ctx.app.mesh.get().is_none());
    assert!(ctx.app.config.function_calling_support);

    let err = run_async(ctx.update(
        "function_calling_support false",
        utils::create_abort_signal(),
    ))
    .unwrap_err()
    .to_string();

    assert!(err.contains("mesh.enabled is true"), "{err}");
    assert!(err.contains(".mesh off"), "{err}");
    assert!(ctx.app.config.function_calling_support);
    assert!(ctx.app.config.mesh.enabled);
}

#[test]
fn set_function_calling_false_succeeds_while_mesh_is_off() {
    let mut ctx = create_test_ctx();
    assert!(ctx.app.mesh.get().is_none());
    assert!(!ctx.app.config.mesh.enabled);
    assert!(ctx.app.config.function_calling_support);

    run_async(ctx.update(
        "function_calling_support false",
        utils::create_abort_signal(),
    ))
    .unwrap();

    assert!(!ctx.app.config.function_calling_support);
    assert!(!ctx.app.config.mesh.enabled);
}

#[test]
fn set_function_calling_true_is_unaffected_by_the_mesh_guard() {
    let mut ctx = create_test_ctx();
    assert!(ctx.tool_scope.functions.is_empty());

    let err = run_async(ctx.update(
        "function_calling_support true",
        utils::create_abort_signal(),
    ))
    .unwrap_err()
    .to_string();
    assert!(err.contains("no functions are installed"), "{err}");
    assert!(!err.contains(".mesh off"), "{err}");

    ctx.update_app_config(|app| app.mesh.enabled = true);
    let err = run_async(ctx.update(
        "function_calling_support true",
        utils::create_abort_signal(),
    ))
    .unwrap_err()
    .to_string();
    assert!(err.contains("no functions are installed"), "{err}");
    assert!(!err.contains(".mesh off"), "{err}");
}

#[test]
fn mesh_slot_survives_update_app_config_without_a_runtime() {
    let mut ctx = create_test_ctx();
    let slot_before = Arc::clone(&ctx.app.mesh);
    let app_before = Arc::clone(&ctx.app);

    run_async(ctx.update("temperature 0.5", utils::create_abort_signal())).unwrap();
    ctx.update_app_config(|app| app.save = true);

    assert!(
        !Arc::ptr_eq(&app_before, &ctx.app),
        "the AppState must have been replaced for this test to prove anything"
    );
    assert_eq!(ctx.app.config.temperature, Some(0.5));
    assert!(ctx.app.config.save);
    assert!(Arc::ptr_eq(&slot_before, &ctx.app.mesh));
    assert!(ctx.app.mesh.get().is_none());
}

#[test]
#[serial]
fn set_enabled_mcp_servers_accepts_a_blocked_server() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = blocked_mcp_ctx();

    run_async(ctx.update("enabled_mcp_servers gh,lacks", utils::create_abort_signal())).unwrap();

    assert_eq!(
        ctx.app.config.enabled_mcp_servers,
        Some(strings(&["gh", "lacks"]))
    );
}

#[test]
#[serial]
fn set_mcp_tools_accepts_a_blocked_server() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = blocked_mcp_ctx();
    ctx.update_app_config(|app| app.enabled_mcp_servers = Some(strings(&["lacks"])));

    run_async(ctx.update("mcp_tools.lacks get_*", utils::create_abort_signal())).unwrap();

    let map = ctx.app.config.mcp_tools.as_ref().unwrap();
    assert_eq!(map.get("lacks"), Some(&strings(&["get_*"])));
}

#[test]
fn set_mcp_tools_writes_app_layer_and_refreshes_filters() {
    let mut ctx = RequestContext::new(mcp_app_state(&["gh"]), WorkingMode::Cmd);
    ctx.update_app_config(|app| app.enabled_mcp_servers = Some(vec!["all".to_string()]));

    run_async(ctx.update(
        "mcp_tools.gh get_*,list_issues",
        utils::create_abort_signal(),
    ))
    .unwrap();

    let map = ctx.app.config.mcp_tools.as_ref().unwrap();
    assert_eq!(
        map.get("gh").unwrap(),
        &vec!["get_*".to_string(), "list_issues".to_string()]
    );
    let filter = ctx.tool_scope.mcp_runtime.tool_filters.get("gh").unwrap();
    assert!(filter.allows("get_issue"));
    assert!(!filter.allows("delete_repo"));
}

#[test]
fn set_mcp_tools_writes_session_layer_when_attached() {
    let mut ctx = RequestContext::new(mcp_app_state(&["gh"]), WorkingMode::Cmd);
    let mut session = Session::default();
    session.set_enabled_mcp_servers(Some(vec!["all".to_string()]));
    ctx.session = Some(session);

    run_async(ctx.update("mcp_tools.gh get_*", utils::create_abort_signal())).unwrap();

    let map = ctx.session.as_ref().unwrap().mcp_tools().unwrap();
    assert_eq!(map.get("gh").unwrap(), &vec!["get_*".to_string()]);
    assert!(ctx.app.config.mcp_tools.is_none());
}

#[test]
fn set_mcp_tools_keeps_dotted_server_names_verbatim() {
    let mut ctx = RequestContext::new(mcp_app_state(&["my.server"]), WorkingMode::Cmd);
    ctx.update_app_config(|app| app.enabled_mcp_servers = Some(vec!["all".to_string()]));

    run_async(ctx.update("mcp_tools.my.server get_*", utils::create_abort_signal())).unwrap();

    let map = ctx.app.config.mcp_tools.as_ref().unwrap();
    assert!(map.contains_key("my.server"));
    assert!(ctx.tool_scope.mcp_runtime.tool_filters["my.server"].allows("get_issue"));
}

#[test]
fn set_mcp_tools_rejects_unknown_and_disabled_servers() {
    let mut ctx = RequestContext::new(mcp_app_state(&["gh"]), WorkingMode::Cmd);
    ctx.update_app_config(|app| app.enabled_mcp_servers = Some(vec!["all".to_string()]));

    let err = run_async(ctx.update("mcp_tools.nope x", utils::create_abort_signal())).unwrap_err();
    assert!(err.to_string().contains("not configured"), "got: {err}");

    ctx.update_app_config(|app| app.enabled_mcp_servers = None);
    let err =
        run_async(ctx.update("mcp_tools.gh get_*", utils::create_abort_signal())).unwrap_err();
    let message = err.to_string();
    assert!(message.contains("not enabled"), "got: {message}");
    assert!(message.contains(".list mcp-servers"), "got: {message}");
}

#[test]
fn set_mcp_tools_null_removes_entries_and_clears_layer() {
    let mut ctx = RequestContext::new(mcp_app_state(&["gh", "jira"]), WorkingMode::Cmd);
    ctx.update_app_config(|app| app.enabled_mcp_servers = Some(vec!["all".to_string()]));
    let abort = utils::create_abort_signal;

    run_async(ctx.update("mcp_tools.gh get_*", abort())).unwrap();
    run_async(ctx.update("mcp_tools.gh null", abort())).unwrap();
    assert!(
        ctx.app.config.mcp_tools.is_none(),
        "removing the only entry must store None, not an empty map"
    );
    assert!(!ctx.tool_scope.mcp_runtime.tool_filters.contains_key("gh"));

    run_async(ctx.update("mcp_tools.gh get_*", abort())).unwrap();
    run_async(ctx.update("mcp_tools.jira list_*", abort())).unwrap();
    run_async(ctx.update("mcp_tools.gh null", abort())).unwrap();
    let map = ctx.app.config.mcp_tools.as_ref().unwrap();
    assert!(!map.contains_key("gh"));
    assert!(map.contains_key("jira"));

    run_async(ctx.update("mcp_tools null", abort())).unwrap();
    assert!(ctx.app.config.mcp_tools.is_none());
    assert!(ctx.tool_scope.mcp_runtime.tool_filters.is_empty());

    let err = run_async(ctx.update("mcp_tools get_*", abort())).unwrap_err();
    assert!(
        err.to_string().contains("Usage: .set mcp_tools.<server>"),
        "got: {err}"
    );
}

#[test]
fn set_mcp_tools_session_layer_cannot_widen_role_layer() {
    let mut ctx = RequestContext::new(mcp_app_state(&["gh"]), WorkingMode::Cmd);
    let mut role = Role::new("dev", "prompt");
    role.set_mcp_tools(Some(gh_get_only_map()));
    ctx.role = Some(role);
    let mut session = Session::default();
    session.set_enabled_mcp_servers(Some(vec!["all".to_string()]));
    ctx.session = Some(session);

    run_async(ctx.update("mcp_tools.gh *", utils::create_abort_signal())).unwrap();

    let filter = &ctx.tool_scope.mcp_runtime.tool_filters["gh"];
    assert!(filter.allows("get_issue"));
    assert!(
        !filter.allows("delete_repo"),
        "a session layer can only narrow, never widen"
    );
}
