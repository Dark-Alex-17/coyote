use crate::config::agent::AgentConfig;
use crate::config::request_context::test_support::{
    HelperConfigDirGuard, StubServers, TOGGLE_AGENT, agent_mcp_toggle_ctx, blocked_mcp_ctx,
    bootstrap_mcp_servers, create_test_ctx, declare_mesh_tools, fc_model, lacks_message,
    load_grants_mcp, mcp_app_state, run_async, running_mcp_servers, seat_session_file, string_set,
    strings, toggle_mcp, use_session_with_stubs, write_grants_mcp_skill, write_session_file,
};
use crate::config::request_context::{McpTogglePlan, RequestContext};
use crate::config::session::{Session, SessionScope};
use crate::config::{Agent, RoleLike, StubSpawnsGuard, WorkingMode};
use crate::utils;
use anyhow::{Result, anyhow};
use indexmap::IndexMap;
use serial_test::serial;

#[test]
#[serial]
fn mcp_disable_refuses_a_server_the_agent_declares_and_enable_is_a_no_op() {
    let _guard = HelperConfigDirGuard::new();
    let mut servers = StubServers::new();
    let mut ctx = agent_mcp_toggle_ctx(&["declsrv"], &["declsrv", "othersrv"]);
    ctx.update_app_config(|app| {
        app.mapping_mcp_servers = IndexMap::from([("decl".to_string(), "declsrv".to_string())]);
    });

    for name in ["declsrv", "decl"] {
        let err = toggle_mcp(&mut ctx, &mut servers, "disable", name).unwrap_err();
        assert!(
            err.to_string().contains(&format!(
                "MCP server '{name}' comes from the config of agent '{TOGGLE_AGENT}'"
            )),
            "{err}"
        );
        let agent = ctx.agent.as_ref().unwrap();
        assert_eq!(
            ctx.plan_agent_mcp_toggle(agent, true, name).unwrap(),
            McpTogglePlan::NoOp(format!(
                "MCP server '{name}' is already enabled (declared by agent '{TOGGLE_AGENT}')."
            ))
        );
        toggle_mcp(&mut ctx, &mut servers, "enable", name).unwrap();
    }
    assert!(ctx.agent_mcp_additions.is_empty());
    assert!(running_mcp_servers(&ctx).is_empty());

    let mut open = agent_mcp_toggle_ctx(&["all"], &["declsrv", "othersrv"]);
    let err = toggle_mcp(&mut open, &mut servers, "disable", "othersrv").unwrap_err();
    assert!(err.to_string().contains("comes from the config"), "{err}");
    toggle_mcp(&mut open, &mut servers, "enable", "othersrv").unwrap();
    assert!(open.agent_mcp_additions.is_empty());
}

#[test]
#[serial]
fn enabling_a_declared_server_leaves_the_session_additions_unchanged() {
    let _guard = HelperConfigDirGuard::new();
    let mut servers = StubServers::new();
    let mut ctx = agent_mcp_toggle_ctx(&["declsrv"], &["declsrv", "othersrv"]);
    let mut session = Session::default();
    session.set_mcp_server_additions(strings(&["othersrv"]));
    ctx.session = Some(session);

    let agent = ctx.agent.as_ref().unwrap();
    assert_eq!(
        ctx.plan_agent_mcp_toggle(agent, true, "declsrv").unwrap(),
        McpTogglePlan::NoOp(format!(
            "MCP server 'declsrv' is already enabled (declared by agent '{TOGGLE_AGENT}')."
        ))
    );
    toggle_mcp(&mut ctx, &mut servers, "enable", "declsrv").unwrap();

    assert_eq!(
        ctx.session.as_ref().unwrap().mcp_server_additions(),
        strings(&["othersrv"])
    );
    assert!(ctx.agent_mcp_additions.is_empty());
    assert!(running_mcp_servers(&ctx).is_empty());
}

/// A built-in agent's MCP servers are fixed: neither verb adds to or takes
/// from them, and nothing is kept for a later session.
#[test]
#[serial]
fn mcp_enable_and_disable_are_refused_under_a_builtin_agent() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = RequestContext::new(mcp_app_state(&["othersrv"]), WorkingMode::Cmd);
    ctx.agent = Some(Agent::test_new(AgentConfig {
        name: crate::config::reserved_agents::ENVOY_AGENT_NAME.into(),
        ..Default::default()
    }));

    for action in ["enable", "disable"] {
        let err =
            run_async(ctx.toggle_mcp_server(action, "othersrv", utils::create_abort_signal()))
                .unwrap_err()
                .to_string();
        assert_eq!(
            err,
            "Agent 'envoy' is built in, so its MCP servers cannot be enabled or disabled."
        );
    }
    assert!(ctx.agent_mcp_additions.is_empty());
    assert!(ctx.agent_accepting_mcp_additions().is_none());
}

#[test]
#[serial]
fn in_memory_mcp_additions_carry_into_a_session_started_afterwards() {
    let _guard = HelperConfigDirGuard::new();
    let mut servers = StubServers::new();
    let mut ctx = agent_mcp_toggle_ctx(&["declsrv"], &["declsrv", "othersrv"]);
    toggle_mcp(&mut ctx, &mut servers, "enable", "othersrv").unwrap();

    use_session_with_stubs(&mut ctx, &mut servers, "mcp-carry");

    assert!(ctx.agent_mcp_additions.is_empty());
    assert_eq!(
        ctx.session.as_ref().unwrap().enabled_mcp_servers(),
        Some(strings(&["declsrv"]))
    );
    assert_eq!(
        ctx.session.as_ref().unwrap().mcp_server_additions(),
        strings(&["othersrv"])
    );
    assert_eq!(ctx.user_mcp_additions(), strings(&["othersrv"]));
    assert_eq!(
        running_mcp_servers(&ctx),
        string_set(&["declsrv", "othersrv"])
    );
}

/// Disabling something never added, or enabling an
/// unconfigured server, leaves the agent's additions untouched.
#[test]
#[serial]
fn agent_mcp_toggles_that_change_nothing_leave_the_additions_alone() {
    let _guard = HelperConfigDirGuard::new();
    let mut servers = StubServers::new();
    let mut ctx = agent_mcp_toggle_ctx(&["declsrv"], &["declsrv", "othersrv"]);

    let agent = ctx.agent.as_ref().unwrap();
    assert_eq!(
        ctx.plan_agent_mcp_toggle(agent, false, "othersrv").unwrap(),
        McpTogglePlan::NoOp("MCP server 'othersrv' is not enabled; nothing to do.".to_string())
    );
    toggle_mcp(&mut ctx, &mut servers, "disable", "othersrv").unwrap();
    assert!(ctx.agent_mcp_additions.is_empty());
    assert!(toggle_mcp(&mut ctx, &mut servers, "enable", "nosuchsrv").is_err());
    assert!(ctx.agent_mcp_additions.is_empty());
    assert_eq!(bootstrap_mcp_servers(&ctx), Some(strings(&["declsrv"])));
}

#[test]
#[serial]
fn a_failed_mcp_enable_under_an_agent_records_no_addition() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = agent_mcp_toggle_ctx(&["declsrv"], &["declsrv", "othersrv"]);

    let enable_failing = |ctx: &mut RequestContext| {
        run_async(async {
            let _stub = StubSpawnsGuard::push(Err(anyhow!("boom")));
            ctx.toggle_mcp_server("enable", "othersrv", utils::create_abort_signal())
                .await
                .unwrap_err()
        })
    };

    let err = enable_failing(&mut ctx);
    assert!(format!("{err:#}").contains("boom"), "{err:#}");
    assert!(ctx.agent_mcp_additions.is_empty());

    ctx.session = Some(Session::default());
    let err = enable_failing(&mut ctx);
    assert!(format!("{err:#}").contains("boom"), "{err:#}");
    assert!(
        ctx.session
            .as_ref()
            .unwrap()
            .mcp_server_additions()
            .is_empty()
    );
}

#[test]
#[serial]
fn a_padded_session_addition_can_be_disabled_by_its_name() {
    let _guard = HelperConfigDirGuard::new();
    let mut servers = StubServers::new();
    let mut ctx = agent_mcp_toggle_ctx(&["declsrv"], &["declsrv", "othersrv"]);
    let mut session = Session::default();
    session.set_mcp_server_additions(strings(&[" othersrv", "othersrv "]));
    ctx.session = Some(session);
    assert_eq!(ctx.user_mcp_additions(), strings(&["othersrv"]));

    toggle_mcp(&mut ctx, &mut servers, "disable", "othersrv").unwrap();

    assert!(
        ctx.session
            .as_ref()
            .unwrap()
            .mcp_server_additions()
            .is_empty()
    );
    assert_eq!(bootstrap_mcp_servers(&ctx), Some(strings(&["declsrv"])));
}

#[test]
#[serial]
fn mcp_disable_of_a_server_an_added_alias_still_covers_changes_nothing() {
    let _guard = HelperConfigDirGuard::new();
    let mut servers = StubServers::new();
    let mut ctx = agent_mcp_toggle_ctx(&["declsrv"], &["declsrv", "ghsrv", "othersrv"]);
    ctx.update_app_config(|app| {
        app.mapping_mcp_servers
            .insert("gh".to_string(), "ghsrv, othersrv".to_string());
    });
    toggle_mcp(&mut ctx, &mut servers, "enable", "ghsrv").unwrap();
    toggle_mcp(&mut ctx, &mut servers, "enable", "gh").unwrap();
    let running = running_mcp_servers(&ctx);

    let err = toggle_mcp(&mut ctx, &mut servers, "disable", "ghsrv").unwrap_err();

    assert_eq!(
        err.to_string(),
        "MCP server 'ghsrv' is enabled via an alias in 'mapping_mcp_servers'. Disable the alias instead."
    );
    assert_eq!(ctx.user_mcp_additions(), strings(&["ghsrv", "gh"]));
    assert!(running.contains("ghsrv"), "{running:?}");
    assert_eq!(running_mcp_servers(&ctx), running);
}

#[test]
#[serial]
fn a_resumed_session_with_additions_names_only_the_ones_it_brought() {
    let _guard = HelperConfigDirGuard::new();
    let mut servers = StubServers::new();
    let mut ctx = agent_mcp_toggle_ctx(&["declsrv"], &["declsrv", "othersrv", "memsrv"]);
    write_session_file(
        &ctx,
        "mcp-notice",
        SessionScope::Global,
        "enabled_mcp_servers:\n- declsrv\nmcp_server_additions:\n- othersrv\nmessages: []\n",
    );
    ctx.agent_mcp_additions = strings(&["memsrv"]);

    let (additions, notices) = seat_session_file(&ctx, "mcp-notice");

    assert_eq!(additions, strings(&["othersrv", "memsrv"]));
    assert_eq!(
        notices,
        vec![format!(
            "MCP servers enabled for this session in addition to agent '{TOGGLE_AGENT}': othersrv. Run `{}` to remove one.",
            ctx.render_hints(".mcp disable <server>")
        )]
    );

    use_session_with_stubs(&mut ctx, &mut servers, "mcp-notice");
    assert_eq!(ctx.user_mcp_additions(), strings(&["othersrv", "memsrv"]));
}

#[test]
#[serial]
fn mcp_disable_all_under_an_agent_has_nothing_to_do() {
    let _guard = HelperConfigDirGuard::new();
    let mut servers = StubServers::new();
    let mut ctx = agent_mcp_toggle_ctx(&["declsrv"], &["declsrv", "othersrv"]);

    let agent = ctx.agent.as_ref().unwrap();
    assert_eq!(
        ctx.plan_agent_mcp_toggle(agent, false, "all").unwrap(),
        McpTogglePlan::NoOp("MCP server 'all' is not enabled; nothing to do.".to_string())
    );
    toggle_mcp(&mut ctx, &mut servers, "disable", "all").unwrap();
    assert!(ctx.agent_mcp_additions.is_empty());
}

#[test]
#[serial]
fn plan_agent_mcp_toggle_decides_every_case_without_side_effects() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = agent_mcp_toggle_ctx(&["declsrv"], &["declsrv", "othersrv", "skillsrv"]);
    ctx.update_app_config(|app| {
        app.mapping_mcp_servers = IndexMap::from([("other".to_string(), "othersrv".to_string())]);
    });

    let declared_refusal = format!(
        "MCP server 'declsrv' comes from the config of agent '{TOGGLE_AGENT}' ('mcp_servers'); \
             edit it there with `{}` instead.",
        ctx.render_hints(".edit agent-config")
    );
    let alias_refusal = "MCP server 'othersrv' is enabled via an alias in 'mapping_mcp_servers'. Disable the alias instead.".to_string();
    let not_enabled = |name: &str| {
        McpTogglePlan::NoOp(format!(
            "MCP server '{name}' is not enabled; nothing to do."
        ))
    };
    type PlanCase = (
        &'static str,
        &'static [&'static str],
        bool,
        &'static str,
        Result<McpTogglePlan, String>,
    );
    let cases: Vec<PlanCase> = vec![
        (
            "declared enable",
            &[],
            true,
            "declsrv",
            Ok(McpTogglePlan::NoOp(format!(
                "MCP server 'declsrv' is already enabled (declared by agent '{TOGGLE_AGENT}')."
            ))),
        ),
        (
            "already added enable",
            &["othersrv"],
            true,
            "othersrv",
            Ok(McpTogglePlan::NoOp(
                "MCP server 'othersrv' is already enabled.".to_string(),
            )),
        ),
        (
            "undeclared enable",
            &["skillsrv"],
            true,
            "othersrv",
            Ok(McpTogglePlan::Apply {
                updated: strings(&["skillsrv", "othersrv"]),
                notes: vec![],
            }),
        ),
        (
            "declared disable",
            &[],
            false,
            "declsrv",
            Err(declared_refusal),
        ),
        (
            "not added disable",
            &[],
            false,
            "othersrv",
            Ok(not_enabled("othersrv")),
        ),
        (
            "member disable while its alias is added",
            &["other"],
            false,
            "othersrv",
            Err(alias_refusal.clone()),
        ),
        (
            "member disable with both member and alias added",
            &["othersrv", "other"],
            false,
            "othersrv",
            Err(alias_refusal),
        ),
        ("all disable", &[], false, "all", Ok(not_enabled("all"))),
    ];

    for (label, additions, enable, name, expected) in cases {
        ctx.agent_mcp_additions = strings(additions);
        let agent = ctx.agent.as_ref().unwrap();
        let plan = ctx
            .plan_agent_mcp_toggle(agent, enable, name)
            .map_err(|err| err.to_string());
        assert_eq!(plan, expected, "{label}");
        assert_eq!(ctx.agent_mcp_additions, strings(additions), "{label}");
    }

    // Disabling a server a loaded skill grants notes that the skill loses it.
    write_grants_mcp_skill();
    let mut granted = agent_mcp_toggle_ctx(&[], &["skillsrv", "othersrv"]);
    granted.model = fc_model("agent-model");
    load_grants_mcp(&mut granted);
    granted.agent_mcp_additions = strings(&["skillsrv", "othersrv"]);
    let agent = granted.agent.as_ref().unwrap();
    assert_eq!(
        granted.plan_agent_mcp_toggle(agent, false, "skillsrv").unwrap(),
        McpTogglePlan::Apply {
            updated: strings(&["othersrv"]),
            notes: vec![
                "Note: 'skillsrv' is granted by a loaded skill, which will no longer be offered the server."
                    .to_string(),
            ],
        }
    );
    assert_eq!(
        granted.agent_mcp_additions,
        strings(&["skillsrv", "othersrv"])
    );
}

#[test]
#[serial]
fn mcp_disable_under_an_agent_with_mcp_support_off_changes_nothing() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = agent_mcp_toggle_ctx(&["declsrv"], &["declsrv", "othersrv"]);
    ctx.agent_mcp_additions = strings(&["othersrv"]);
    ctx.update_app_config(|app| app.mcp_server_support = false);

    let messages =
        run_async(ctx.toggle_agent_mcp_server(false, "othersrv", utils::create_abort_signal()))
            .unwrap();

    assert_eq!(
        messages,
        vec![
            "MCP support is disabled, so MCP server 'othersrv' is not running; nothing to do."
                .to_string()
        ]
    );
    assert_eq!(ctx.agent_mcp_additions, strings(&["othersrv"]));
}

#[test]
fn concrete_tool_names_excludes_job_functions() {
    let mut ctx = create_test_ctx();
    ctx.tool_scope.functions.append_job_functions();

    assert!(ctx.concrete_tool_names().is_empty());
}

#[test]
fn concrete_tool_names_excludes_mesh_functions() {
    let mut ctx = create_test_ctx();
    declare_mesh_tools(&mut ctx);

    assert!(ctx.concrete_tool_names().is_empty());
}

#[test]
fn toggle_tool_rejects_job_tools_as_unknown() {
    let mut ctx = create_test_ctx();
    ctx.tool_scope.functions.append_job_functions();

    for action in ["enable", "disable"] {
        let err = ctx.toggle_tool(action, "job__start").unwrap_err();
        assert!(
            err.to_string().contains("Unknown tool 'job__start'"),
            "expected job__start to be rejected on {action}, got: {err}"
        );
    }
}

#[test]
#[serial]
fn mcp_enable_of_a_blocked_server_or_its_alias_reports_missing_secrets() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = blocked_mcp_ctx();

    for name in ["lacks", "hub"] {
        let err = run_async(ctx.toggle_mcp_server("enable", name, utils::create_abort_signal()))
            .unwrap_err();

        assert_eq!(err.to_string(), lacks_message(&ctx), "enabling {name}");
        assert_eq!(ctx.app.config.enabled_mcp_servers, None, "enabling {name}");
    }
}

#[test]
#[serial]
fn mcp_disable_of_a_blocked_server_removes_it() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = blocked_mcp_ctx();
    ctx.update_app_config(|app| app.enabled_mcp_servers = Some(strings(&["gh", "lacks"])));

    run_async(ctx.toggle_mcp_server("disable", "lacks", utils::create_abort_signal())).unwrap();

    assert_eq!(ctx.app.config.enabled_mcp_servers, Some(strings(&["gh"])));
}

#[test]
#[serial]
fn mcp_disable_under_all_keeps_the_blocked_servers() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = blocked_mcp_ctx();
    ctx.update_app_config(|app| app.enabled_mcp_servers = Some(strings(&["all"])));

    run_async(ctx.toggle_mcp_server("disable", "gh", utils::create_abort_signal())).unwrap();

    assert_eq!(
        ctx.app.config.enabled_mcp_servers,
        Some(strings(&["lacks", "twice"]))
    );
}
