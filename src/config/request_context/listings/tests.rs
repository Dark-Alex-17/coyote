use super::*;
use crate::config::mcp_tool_policy::{LayerSource, ToolFilter};
use crate::config::request_context::RequestContext;
use crate::config::request_context::test_support::{
    HelperConfigDirGuard, StubServers, TOGGLE_AGENT, agent_mcp_toggle_ctx, blocked_mcp_ctx,
    fc_model, lacks_message, load_grants_mcp, mcp_app_state, offered_tool_names, resolved,
    run_async, running_mcp_servers, skill_mcp_ctx, string_set, strings, toggle_mcp,
    write_grants_mcp_skill,
};
use crate::config::session::Session;
use crate::config::{MacroAllowlistLevel, MacroSource, MacroState, RoleLike, WorkingMode, paths};
use crate::function::ToolCall;
use crate::mcp::CatalogItem;
use indexmap::IndexMap;
use rmcp::model::PromptArgument;
use serde_json::json;
use serial_test::serial;
use std::fs::{create_dir_all, write};

#[test]
fn a_listing_table_given_a_width_wraps_its_cells_to_fit_it() {
    let description = "a long description that cannot fit on one row of a narrow screen";
    let mut table = fitted_table(&["name", "description"], Some(40));
    table.add_row(vec!["planner", description]);
    let text = table.to_string();
    for line in text.lines() {
        assert!(
            unicode_width::UnicodeWidthStr::width(line) <= 40,
            "{line:?} is wider than 40:\n{text}"
        );
    }
    let words: Vec<&str> = text
        .lines()
        .flat_map(|line| line.split(|c: char| c == '│' || c.is_whitespace()))
        .filter(|word| !word.is_empty())
        .collect();
    for word in description.split(' ') {
        assert!(words.contains(&word), "{word:?} was lost:\n{text}");
    }
}

#[test]
fn a_listing_table_without_a_width_keeps_each_row_on_one_line() {
    let description = "a long description that cannot fit on one row of a narrow screen";
    let mut table = fitted_table(&["name", "description"], None);
    // No width and no terminal to read one from, wherever the tests run.
    table.force_no_tty();
    table.add_row(vec!["planner", description]);
    assert!(table.to_string().contains(description));
}

#[test]
fn mcp_prompt_rows_assembles_columns() {
    let items = vec![
        CatalogItem {
            name: "summarize".to_string(),
            server: "docs".to_string(),
            description: "Summarize a document".to_string(),
            arguments: Some(vec![
                PromptArgument::new("path").with_required(true),
                PromptArgument::new("style"),
            ]),
            ..Default::default()
        },
        CatalogItem {
            name: "greet".to_string(),
            server: "misc".to_string(),
            ..Default::default()
        },
    ];

    let rows = mcp_prompt_rows(&items);

    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows[0],
        [
            "docs",
            "summarize",
            "Summarize a document",
            "path (required), style"
        ]
    );
    assert_eq!(rows[1], ["misc", "greet", "", ""]);
}

#[test]
#[serial]
fn skill_load_inside_an_agent_withholds_an_undeclared_mcp_server_and_warns() {
    let _guard = HelperConfigDirGuard::new();
    crate::testing::install_log_collector();
    let (mut ctx, agent_name) = skill_mcp_ctx(Some(&[]));
    let agent_name = agent_name.unwrap();

    let result = load_grants_mcp(&mut ctx);

    let warning = format!(
        "Skill 'grants-mcp' grants MCP server 'skillsrv', but it is not enabled for agent '{agent_name}' and will not be offered. To use it with this skill, add skillsrv to {agent_name}'s mcp_servers in the agent definition, or the user can run `.mcp enable skillsrv` to add it for now."
    );
    assert_eq!(result["warnings"], json!([warning]), "{result}");
    let logged = crate::testing::warn_snapshot();
    assert!(logged.contains(&warning), "{logged:?}");
    assert!(
        ctx.skill_mcp_servers().is_empty(),
        "the server must not be started"
    );
    let offered = offered_tool_names(&ctx);
    assert!(
        !offered.iter().any(|name| name == "mcp_invoke_skillsrv"),
        "{offered:?}"
    );

    let refusal = format!(
        "MCP server 'skillsrv' is not enabled for agent '{agent_name}'. To use it, add skillsrv to {agent_name}'s mcp_servers in the agent definition."
    );
    let output = run_async(
        ToolCall::new(
            "mcp_invoke_skillsrv".into(),
            json!({"tool": "anything", "arguments": {}}),
            Some("id1".into()),
        )
        .eval(&mut ctx),
    )
    .unwrap();
    assert_eq!(output, json!({"tool_call_error": refusal}));
}

#[test]
#[serial]
fn skill_load_inside_an_agent_keeps_a_declared_mcp_server_without_warning() {
    let _guard = HelperConfigDirGuard::new();
    let (mut ctx, _) = skill_mcp_ctx(Some(&["skillsrv"]));

    let result = load_grants_mcp(&mut ctx);

    assert!(result.get("warnings").is_none(), "{result}");
    assert!(ctx.skill_mcp_servers().contains("skillsrv"));
    assert_eq!(ctx.mcp_server_refusal("skillsrv"), None);
    let offered = offered_tool_names(&ctx);
    assert!(
        offered.iter().any(|name| name == "mcp_invoke_skillsrv"),
        "{offered:?}"
    );
}

#[test]
#[serial]
fn skill_load_without_an_agent_keeps_every_granted_mcp_server() {
    let _guard = HelperConfigDirGuard::new();
    let (mut ctx, _) = skill_mcp_ctx(None);

    let result = load_grants_mcp(&mut ctx);

    assert!(result.get("warnings").is_none(), "{result}");
    assert!(ctx.skill_mcp_servers().contains("skillsrv"));
    assert_eq!(ctx.mcp_server_refusal("skillsrv"), None);
}

#[test]
#[serial]
fn mcp_server_refusal_honours_only_the_servers_the_session_adds() {
    let _guard = HelperConfigDirGuard::new();
    let (mut ctx, agent_name) = skill_mcp_ctx(Some(&[]));
    let agent_name = agent_name.unwrap();
    let mut session = Session::default();
    session.set_enabled_mcp_servers(Some(vec!["othersrv".to_string()]));
    session.set_mcp_server_additions(vec!["skillsrv".to_string()]);
    ctx.session = Some(session);

    assert_eq!(ctx.mcp_server_refusal("skillsrv"), None);
    assert_eq!(
        ctx.mcp_server_refusal("othersrv"),
        Some(format!(
            "MCP server 'othersrv' is not enabled for agent '{agent_name}'. To use it, add othersrv to {agent_name}'s mcp_servers in the agent definition."
        ))
    );
}

#[test]
#[serial]
fn a_skill_loaded_after_mcp_enable_gets_the_server_until_mcp_disable() {
    let _guard = HelperConfigDirGuard::new();
    write_grants_mcp_skill();
    let mut servers = StubServers::new();
    let mut ctx = agent_mcp_toggle_ctx(&[], &["skillsrv"]);
    ctx.model = fc_model("agent-model");

    toggle_mcp(&mut ctx, &mut servers, "enable", "skillsrv").unwrap();
    assert!(ctx.tool_scope.mcp_runtime.servers.contains_key("skillsrv"));

    let result = load_grants_mcp(&mut ctx);

    assert!(result.get("warnings").is_none(), "{result}");
    assert!(ctx.skill_mcp_servers().contains("skillsrv"));
    assert_eq!(ctx.mcp_server_refusal("skillsrv"), None);

    toggle_mcp(&mut ctx, &mut servers, "disable", "skillsrv").unwrap();

    assert!(ctx.tool_scope.mcp_runtime.servers.is_empty());
    assert!(ctx.skill_mcp_servers().is_empty());
    ctx.skill_registry.unload("grants-mcp").unwrap();
    let result = load_grants_mcp(&mut ctx);
    assert_eq!(
        result["warnings"],
        json!([crate::config::mcp_not_enabled_warning(
            "grants-mcp",
            "skillsrv",
            TOGGLE_AGENT,
            Some(ctx.command_prefix())
        )]),
        "{result}"
    );
    assert!(ctx.mcp_server_refusal("skillsrv").is_some());
}

/// An alias added with `.mcp enable` lets its members
/// through; a member is already enabled and cannot be disabled alone.
#[test]
#[serial]
fn an_alias_addition_covers_its_members_until_the_alias_is_disabled() {
    let _guard = HelperConfigDirGuard::new();
    let mut servers = StubServers::new();
    let mut ctx = agent_mcp_toggle_ctx(&["declsrv"], &["declsrv", "ghsrv", "glsrv"]);
    ctx.update_app_config(|app| {
        app.mapping_mcp_servers = IndexMap::from([("gh".to_string(), "ghsrv,glsrv".to_string())]);
    });

    toggle_mcp(&mut ctx, &mut servers, "enable", "gh").unwrap();
    assert_eq!(ctx.agent_mcp_additions, strings(&["gh"]));
    assert_eq!(ctx.mcp_server_refusal("ghsrv"), None);
    assert_eq!(ctx.mcp_server_refusal("glsrv"), None);
    assert_eq!(
        running_mcp_servers(&ctx),
        string_set(&["declsrv", "ghsrv", "glsrv"])
    );

    toggle_mcp(&mut ctx, &mut servers, "enable", "ghsrv").unwrap();
    assert_eq!(ctx.agent_mcp_additions, strings(&["gh"]));
    let err = toggle_mcp(&mut ctx, &mut servers, "disable", "ghsrv").unwrap_err();
    assert!(err.to_string().contains("alias"), "{err}");

    toggle_mcp(&mut ctx, &mut servers, "disable", "gh").unwrap();
    assert!(ctx.agent_mcp_additions.is_empty());
    assert!(ctx.mcp_server_refusal("ghsrv").is_some());
    assert_eq!(running_mcp_servers(&ctx), string_set(&["declsrv"]));
}

#[test]
#[serial]
fn mcp_server_listing_under_an_agent_marks_its_servers_and_the_additions_enabled() {
    let _guard = HelperConfigDirGuard::new();
    let mut servers = StubServers::new();
    let mut ctx = agent_mcp_toggle_ctx(&["declsrv"], &["declsrv", "othersrv", "thirdsrv"]);
    toggle_mcp(&mut ctx, &mut servers, "enable", "othersrv").unwrap();

    let listing = ctx.mcp_servers_listing().unwrap();
    let line = |name: &str| {
        listing
            .lines()
            .find(|line| line.ends_with(&format!(" {name}")))
            .unwrap_or_else(|| panic!("{name} missing from {listing}"))
            .to_string()
    };

    assert!(line("declsrv").contains('✓'), "{listing}");
    assert!(line("othersrv").contains('✓'), "{listing}");
    assert!(line("thirdsrv").contains('✗'), "{listing}");
}

#[test]
#[serial]
fn agents_table_rows_include_builtin_envoy() {
    let _guard = HelperConfigDirGuard::new();
    let agent_dir = paths::agents_data_dir().join("other");
    create_dir_all(&agent_dir).unwrap();
    write(
        agent_dir.join("config.yaml"),
        "name: other\ninstructions: hi\ndescription: other-desc\n",
    )
    .unwrap();

    let rows = agents_table_rows();

    assert!(rows.contains(&["other".to_string(), "other-desc".to_string()]));
    let envoy = rows.iter().find(|row| row[0] == "envoy").unwrap();
    assert!(envoy[1].starts_with("(built-in) "), "got: {envoy:?}");
}

#[test]
fn macro_state_display_covers_all_states() {
    let owner = |level: MacroAllowlistLevel| format!("{level}:test");
    let cases = vec![
        (MacroState::Enabled, "enabled"),
        (MacroState::DisabledRuntime, "disabled (runtime)"),
        (
            MacroState::Locked {
                level: MacroAllowlistLevel::Agent,
            },
            "locked (agent:test enabled_macros)",
        ),
        (MacroState::Missing, "missing"),
        (MacroState::ShadowedBuiltin, "shadowed (built-in)"),
        (
            MacroState::Invalid {
                reason: "boom".to_string(),
            },
            "invalid (boom)",
        ),
    ];
    for (state, expected) in cases {
        assert_eq!(macro_state_display(&resolved(state), owner), expected);
    }
}

#[test]
fn macro_source_display_names_source_or_dash() {
    assert_eq!(
        macro_source_display(Some(MacroSource::Workspace)),
        "workspace"
    );
    assert_eq!(macro_source_display(Some(MacroSource::Global)), "global");
    assert_eq!(macro_source_display(None), "-");
}

#[test]
fn mcp_servers_listing_tags_filtered_servers() {
    let mut ctx = RequestContext::new(mcp_app_state(&["gh", "jira"]), WorkingMode::Cmd);
    let mut filter = ToolFilter::default();
    filter.push_layer(LayerSource::Global, &["get_*".to_string()]);
    ctx.tool_scope
        .mcp_runtime
        .tool_filters
        .insert("gh".to_string(), filter);
    ctx.tool_scope
        .mcp_runtime
        .tool_filters
        .insert("jira".to_string(), ToolFilter::default());

    let listing = ctx.mcp_servers_listing().unwrap();

    let gh_line = listing.lines().find(|line| line.contains(" gh")).unwrap();
    assert!(gh_line.contains("[filtered]"), "got:\n{listing}");
    let jira_line = listing.lines().find(|line| line.contains("jira")).unwrap();
    assert!(
        !jira_line.contains("[filtered]"),
        "a zero-layer filter entry must not count as filtered, got:\n{listing}"
    );
}

#[test]
fn mcp_servers_listing_tags_aliases_of_filtered_servers() {
    let mut ctx = RequestContext::new(mcp_app_state(&["gh"]), WorkingMode::Cmd);
    ctx.update_app_config(|app| {
        app.mapping_mcp_servers
            .insert("hub".to_string(), "gh".to_string());
    });
    let mut filter = ToolFilter::default();
    filter.push_layer(LayerSource::Global, &["get_*".to_string()]);
    ctx.tool_scope
        .mcp_runtime
        .tool_filters
        .insert("gh".to_string(), filter);

    let listing = ctx.mcp_servers_listing().unwrap();

    let hub_line = listing.lines().find(|line| line.contains("hub")).unwrap();
    assert!(hub_line.contains("[filtered]"), "got:\n{listing}");
}

#[test]
fn blocked_server_warning_lines_warn_once_per_requested_blocked_server() {
    let ctx = blocked_mcp_ctx();
    let app = &ctx.app.config;
    let mcp_config = ctx.app.mcp_config.as_ref().unwrap();
    let lacks = format!("Warning: {}", lacks_message(&ctx));
    let twice = format!(
        "Warning: {}",
        ctx.mcp_missing_secrets_message("twice", &strings(&["KEY_A", "KEY_B"]))
    );

    assert_eq!(
        ctx.blocked_server_warning_lines(app, mcp_config, &strings(&["gh", "lacks", "all"])),
        vec![lacks.clone(), twice.clone()]
    );
    assert_eq!(
        ctx.blocked_server_warning_lines(app, mcp_config, &strings(&["twice"])),
        vec![twice]
    );
    assert!(
        ctx.blocked_server_warning_lines(app, mcp_config, &strings(&["gh", "nope"]))
            .is_empty()
    );
}

#[test]
fn mcp_servers_listing_tags_blocked_servers_with_their_missing_secrets() {
    let ctx = blocked_mcp_ctx();

    let listing = ctx.mcp_servers_listing().unwrap();

    let line = |name: &str| {
        listing
            .lines()
            .find(|line| line.contains(&format!(" {name}")))
            .unwrap_or_else(|| panic!("no {name} line in:\n{listing}"))
            .to_string()
    };
    assert!(line("gh").ends_with(" gh"), "got:\n{listing}");
    assert!(
        line("lacks").ends_with(" lacks (missing secret: LACKS_TOKEN)"),
        "got:\n{listing}"
    );
    assert!(
        line("twice").ends_with(" twice (missing secrets: KEY_A and KEY_B)"),
        "got:\n{listing}"
    );
}
