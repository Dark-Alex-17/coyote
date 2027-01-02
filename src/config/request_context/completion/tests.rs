use super::*;
use crate::config::bundles::{self, BundleStore};
use crate::config::request_context::RequestContext;
use crate::config::request_context::test_support::{
    GRAPH_SESSION_BLOCK, HelperConfigDirGuard, agent_mcp_toggle_ctx, blocked_mcp_ctx,
    create_test_ctx, mcp_app_state, run_async, strings, unique_name, write_graph_agent,
    write_session_file,
};
use crate::config::reserved_agents::{BuiltinSourceGuard, FixedDirSource};
use crate::config::session::SessionScope;
use crate::config::tool_scope::test_fixtures::{FixtureServer, fixture_runtime};
use crate::config::{
    AppConfig, AppState, SESSIONS_DIR_NAME, WORKSPACE_COYOTE_DIR_NAME, WorkingMode, paths,
};
use crate::testing::EnvVarGuard;
use crate::utils::get_env_name;
use serial_test::serial;
use std::fs::{create_dir_all, write};
use std::sync::Arc;

#[test]
#[serial]
fn mcp_completion_under_an_agent_offers_undeclared_servers_and_the_additions() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = agent_mcp_toggle_ctx(
        &["declsrv"],
        &["declsrv", "othersrv", "thirdsrv", "fourthsrv"],
    );
    ctx.agent_mcp_additions = strings(&["thirdsrv", "othersrv", "thirdsrv"]);
    let offered = |ctx: &RequestContext, action: &str| -> Vec<String> {
        ctx.repl_complete(".mcp", &[action, ""], "")
            .into_iter()
            .map(|(value, _, _)| value)
            .collect()
    };

    assert_eq!(offered(&ctx, "enable"), strings(&["fourthsrv"]));
    assert_eq!(offered(&ctx, "disable"), strings(&["othersrv", "thirdsrv"]));
}

#[test]
#[serial]
fn repl_complete_uninstall_offers_installed_bundle_names() {
    let _guard = HelperConfigDirGuard::new();
    let mut store = BundleStore::load().unwrap();
    store
        .upsert_bundle(
            "omc",
            bundles::InstallMetadata {
                source: "https://github.com/x/omc".to_string(),
                git_ref: None,
                commit: "abc123".to_string(),
                version: None,
                description: None,
                homepage: None,
            },
        )
        .unwrap();
    let ctx = create_test_ctx();

    let values = ctx.repl_complete(".uninstall", &[""], "");

    assert!(
        values.iter().any(|(name, _, _)| name == "omc"),
        "got: {values:?}"
    );
}

#[test]
#[serial]
fn repl_complete_install_offers_categories_and_bundles() {
    let _guard = HelperConfigDirGuard::new();
    let mut store = BundleStore::load().unwrap();
    store
        .upsert_bundle(
            "omc",
            bundles::InstallMetadata {
                source: "https://github.com/x/omc".to_string(),
                git_ref: None,
                commit: "abc123".to_string(),
                version: None,
                description: None,
                homepage: None,
            },
        )
        .unwrap();
    let ctx = create_test_ctx();

    let values = ctx.repl_complete(".install", &[""], "");

    for expected in ["agents", "omc"] {
        assert!(
            values.iter().any(|(name, _, _)| name == expected),
            "missing '{expected}'; got: {values:?}"
        );
    }
}

#[test]
fn repl_complete_client_offers_add() {
    let ctx = create_test_ctx();

    let values = ctx.repl_complete(".client", &[""], "");

    let names: Vec<&str> = values.iter().map(|(name, _, _)| name.as_str()).collect();
    assert_eq!(names, ["add"]);
}

#[test]
#[serial]
fn repl_complete_agent_offers_builtin_envoy_with_marker() {
    let _guard = HelperConfigDirGuard::new();
    let ctx = create_test_ctx();

    let values = ctx.repl_complete(".agent", &[""], "");

    let (_, help, _) = values
        .iter()
        .find(|(name, _, _)| name == "envoy")
        .unwrap_or_else(|| panic!("missing envoy; got: {values:?}"));
    assert!(
        help.as_deref().is_some_and(|h| h.contains("(built-in)")),
        "got: {help:?}"
    );
}

#[test]
fn repl_complete_authenticate_offers_only_the_oauth_clients() {
    let mut ctx = create_test_ctx();
    let clients = ["work", "keyed", "home"].map(|name| {
        let auth = if name == "keyed" { "" } else { "auth: oauth\n" };
        serde_yaml::from_str(&format!("type: claude\nname: {name}\n{auth}")).unwrap()
    });
    ctx.app = Arc::new(AppState {
        config: Arc::new(AppConfig {
            clients: clients.to_vec(),
            ..(*ctx.app.config).clone()
        }),
        ..(*ctx.app).clone()
    });

    let names: Vec<String> = ctx
        .repl_complete(".authenticate", &[""], "")
        .into_iter()
        .map(|(name, _, _)| name)
        .collect();

    assert_eq!(names, ["work", "home"]);
}

#[test]
#[serial]
fn repl_complete_agent_session_never_lists_shadow_reserved_dir() {
    let _guard = HelperConfigDirGuard::new();
    let shadow_sessions = paths::agents_data_dir()
        .join("envoy")
        .join(SESSIONS_DIR_NAME);
    create_dir_all(&shadow_sessions).unwrap();
    write(shadow_sessions.join("leak.yaml"), "").unwrap();
    let ctx = create_test_ctx();

    let values = ctx.repl_complete(".agent", &["envoy", ""], "");

    assert!(
        !values.iter().any(|(name, _, _)| name == "leak"),
        "got: {values:?}"
    );
}

#[test]
#[serial]
fn repl_complete_agent_session_lists_registered_builtin_sessions() {
    let guard = HelperConfigDirGuard::new();
    let shadow_sessions = paths::agents_data_dir()
        .join("envoy")
        .join(SESSIONS_DIR_NAME);
    create_dir_all(&shadow_sessions).unwrap();
    write(shadow_sessions.join("leak.yaml"), "").unwrap();
    let dir = guard.path.join("builtin-envoy");
    create_dir_all(dir.join(SESSIONS_DIR_NAME)).unwrap();
    write(dir.join(SESSIONS_DIR_NAME).join("real.yaml"), "").unwrap();
    let _source = BuiltinSourceGuard::new(Arc::new(FixedDirSource(dir)));
    let ctx = create_test_ctx();

    let values = ctx.repl_complete(".agent", &["envoy", ""], "");

    let names: Vec<&str> = values.iter().map(|(name, _, _)| name.as_str()).collect();
    assert_eq!(names, vec!["real"]);
}

#[test]
#[serial]
fn repl_complete_session_labels_workspace_and_global() {
    let _config = HelperConfigDirGuard::new();
    let ctx = create_test_ctx();
    write_session_file(&ctx, "both", SessionScope::Global, "messages: []\n");
    write_session_file(&ctx, "both", SessionScope::Workspace, "messages: []\n");
    write_session_file(&ctx, "only-global", SessionScope::Global, "messages: []\n");

    let mut values = ctx.repl_complete(".session", &[""], "");
    values.sort_unstable();

    assert_eq!(
        values,
        vec![
            ("both".to_string(), Some("workspace".to_string()), None),
            ("only-global".to_string(), Some("global".to_string()), None),
        ]
    );
}

#[test]
fn repl_complete_save_session_offers_scope_flags() {
    let ctx = create_test_ctx();

    let names = |args: &[&str]| -> Vec<String> {
        let mut names: Vec<String> = ctx
            .repl_complete(".save", args, "")
            .into_iter()
            .map(|(name, _, _)| name)
            .collect();
        names.sort_unstable();
        names
    };

    assert_eq!(names(&["session", ""]), vec!["--global", "--workspace"]);
    assert_eq!(names(&["session", "notes", "--g"]), vec!["--global"]);
    assert!(names(&["session", "--workspace", ""]).is_empty());
    assert!(names(&["session", "notes", "--global", ""]).is_empty());

    for (name, description, _) in ctx.repl_complete(".save", &["session", ""], "") {
        assert!(
            description.as_deref().is_some_and(|d| !d.is_empty()),
            "{name} has no description"
        );
    }
}

/// The `.save session` completer describes `--workspace` by the workspace config
/// directory the process runs with, so an override renames it in the completion
/// popup too; `--global` keeps its own wording and nothing offered spells the default.
#[test]
#[serial]
fn save_session_completion_describes_workspace_by_the_runtime_config_dir() {
    let ctx = create_test_ctx();
    let describe = |ctx: &RequestContext, flag: &str| -> String {
        ctx.repl_complete(".save", &["session", ""], "")
            .into_iter()
            .find(|(name, _, _)| name == flag)
            .unwrap_or_else(|| panic!("{flag} is not offered"))
            .1
            .unwrap_or_else(|| panic!("{flag} has no description"))
    };
    {
        let _unset = EnvVarGuard::unset(get_env_name("workspace_config_dir"));
        assert_eq!(
            describe(&ctx, "--workspace"),
            format!("Save the session under {WORKSPACE_COYOTE_DIR_NAME}/ in the current workspace")
        );
    }
    let _override = EnvVarGuard::set(get_env_name("workspace_config_dir"), ".cfg-complete");
    assert_eq!(
        describe(&ctx, "--workspace"),
        "Save the session under .cfg-complete/ in the current workspace"
    );
    assert_eq!(
        describe(&ctx, "--global"),
        "Save the session under the global config dir"
    );
    for (name, description, _) in ctx.repl_complete(".save", &["session", ""], "") {
        let description = description.unwrap_or_default();
        assert!(
            !description.contains(WORKSPACE_COYOTE_DIR_NAME),
            "{name}'s description spells the default under an override: {description}"
        );
    }
}

#[test]
#[serial]
fn repl_complete_agent_sessions_labels_workspace_and_global() {
    let _config = HelperConfigDirGuard::new();
    let ctx = create_test_ctx();
    for (dir, name) in [
        (paths::workspace_agent_sessions_dir("helper"), "both"),
        (paths::agent_sessions_dir("helper"), "both"),
        (paths::agent_sessions_dir("helper"), "only-global"),
    ] {
        create_dir_all(&dir).unwrap();
        write(dir.join(format!("{name}.yaml")), "model: x\n").unwrap();
    }

    let mut values = ctx.repl_complete(".agent", &["helper", ""], "");
    values.sort_unstable();

    assert_eq!(
        values,
        vec![
            (
                "both".to_string(),
                Some("workspace".to_string()),
                Some("session")
            ),
            (
                "only-global".to_string(),
                Some("global".to_string()),
                Some("session")
            ),
        ]
    );
}

#[test]
#[serial]
#[cfg(not(windows))]
fn repl_complete_session_strips_terminal_escapes_from_names() {
    let _config = HelperConfigDirGuard::new();
    let ctx = create_test_ctx();
    write_session_file(
        &ctx,
        "evil\x1b[31mred",
        SessionScope::Workspace,
        "messages: []\n",
    );

    let values = ctx.repl_complete(".session", &[""], "");
    assert_eq!(
        values,
        vec![("evilred".to_string(), Some("workspace".to_string()), None)]
    );
}

#[test]
#[serial]
fn repl_complete_agent_sessions_lists_both_scopes_for_a_block_graph_agent() {
    let _guard = HelperConfigDirGuard::new();
    let agent_name = unique_name("test_block_graph_agent");
    write_graph_agent(&agent_name, GRAPH_SESSION_BLOCK);
    let ctx = create_test_ctx();
    for (dir, name) in [
        (paths::workspace_agent_sessions_dir(&agent_name), "ws"),
        (paths::agent_sessions_dir(&agent_name), "global"),
    ] {
        create_dir_all(&dir).unwrap();
        write(dir.join(format!("{name}.yaml")), "model: x\n").unwrap();
    }

    let mut values = ctx.repl_complete(".agent", &[&agent_name, ""], "");
    values.sort_unstable();

    assert_eq!(
        values,
        vec![
            (
                "global".to_string(),
                Some("global".to_string()),
                Some("session")
            ),
            (
                "ws".to_string(),
                Some("workspace".to_string()),
                Some("session")
            ),
        ]
    );
}

#[test]
#[serial]
fn repl_complete_agent_sessions_lists_none_for_a_blockless_graph_agent() {
    let _guard = HelperConfigDirGuard::new();
    let agent_name = unique_name("test_blockless_graph_agent");
    write_graph_agent(
        &agent_name,
        "variables:\n  - name: topic\n    description: What to cover\n",
    );
    let ctx = create_test_ctx();
    for dir in [
        paths::workspace_agent_sessions_dir(&agent_name),
        paths::agent_sessions_dir(&agent_name),
    ] {
        create_dir_all(&dir).unwrap();
        write(dir.join("s.yaml"), "model: x\n").unwrap();
    }

    let values = ctx.repl_complete(".agent", &[&agent_name, ""], "");

    assert!(
        values.iter().all(|(_, _, kind)| *kind != Some("session")),
        "{values:?}"
    );
    assert!(
        values.contains(&(
            "topic=".to_string(),
            Some("What to cover".to_string()),
            Some("variable")
        )),
        "{values:?}"
    );
}

#[test]
#[serial]
fn repl_complete_agent_rows_carry_their_kind() {
    let _guard = HelperConfigDirGuard::new();
    let agent_name = unique_name("test_kinds_graph_agent");
    write_graph_agent(
        &agent_name,
        &format!(
            "{GRAPH_SESSION_BLOCK}variables:\n  - name: topic\n    description: What to cover\n"
        ),
    );
    let ctx = create_test_ctx();
    let dir = paths::agent_sessions_dir(&agent_name);
    create_dir_all(&dir).unwrap();
    write(dir.join("s.yaml"), "model: x\n").unwrap();

    let agents = ctx.repl_complete(".agent", &[""], "");
    assert!(
        agents.iter().any(|(name, _, _)| *name == agent_name),
        "{agents:?}"
    );
    assert!(
        agents.iter().all(|(_, _, kind)| kind.is_none()),
        "{agents:?}"
    );

    let values = ctx.repl_complete(".agent", &[&agent_name, ""], "");
    assert_eq!(
        values,
        vec![
            ("s".to_string(), Some("global".to_string()), Some("session")),
            (
                "topic=".to_string(),
                Some("What to cover".to_string()),
                Some("variable")
            ),
        ]
    );

    let narrowed = ctx.repl_complete(".agent", &[&agent_name, "top"], "");
    assert_eq!(
        narrowed,
        vec![(
            "topic=".to_string(),
            Some("What to cover".to_string()),
            Some("variable")
        )]
    );
}

#[test]
#[serial]
fn repl_complete_single_kind_first_arguments_carry_no_kind() {
    let _guard = HelperConfigDirGuard::new();
    let ctx = create_test_ctx();
    write_session_file(&ctx, "plain", SessionScope::Global, "messages: []\n");

    let roles = ctx.repl_complete(".role", &[""], "");
    let sessions = ctx.repl_complete(".session", &[""], "");
    assert!(!roles.is_empty());
    assert!(!sessions.is_empty());
    for cmd in [".role", ".model", ".session"] {
        let values = ctx.repl_complete(cmd, &[""], "");
        assert!(
            values.iter().all(|(_, _, kind)| kind.is_none()),
            "{cmd}: {values:?}"
        );
    }
}

#[test]
fn set_completion_keys_include_enabled_skills_and_macros() {
    assert!(SET_COMPLETION_KEYS.contains(&"enabled_skills"));
    assert!(SET_COMPLETION_KEYS.contains(&"enabled_macros"));
}

#[test]
fn repl_complete_runs_offers_the_verbs_and_narrows_to_the_typed_one() {
    let ctx = create_test_ctx();
    let sorted = |args: &[&str]| {
        let mut rows = crate::testing::completion_pairs(ctx.repl_complete(".runs", args, ""));
        rows.sort();
        let mut expected = crate::repl::runs::completions(args);
        expected.sort();
        (rows, expected)
    };

    for args in [&[""][..], &["group", ""], &["kill", "--"]] {
        let (rows, expected) = sorted(args);
        assert!(!rows.is_empty(), "{args:?}");
        assert_eq!(rows, expected, "{args:?}");
    }
    let typed = crate::testing::completion_pairs(ctx.repl_complete(".runs", &["ki"], ""));
    assert_eq!(typed[0].0, "kill ");
}

#[test]
#[serial]
fn repl_complete_list_offers_runs_and_then_the_run_groups() {
    let ctx = create_test_ctx();
    let lists = crate::testing::completion_pairs(ctx.repl_complete(".list", &[""], ""));
    assert!(lists.contains(&("runs".to_string(), None)), "{lists:?}");

    let _tui = crate::tui::OwnerGuard::tui_for_test();
    crate::runs::completion::cache_snapshot(crate::runs::model::RunsSnapshot {
        groups: vec![crate::runs::model::RunGroup {
            name: "reviews".to_string(),
            status: crate::runs::model::GroupStatus::Running,
            parallel: 1,
        }],
        runs: Vec::new(),
    });
    assert_eq!(
        crate::testing::completion_pairs(ctx.repl_complete(".list", &["runs", ""], "")),
        [("reviews".to_string(), None)]
    );
}

#[test]
fn repl_complete_list_offers_todo() {
    let ctx = create_test_ctx();
    let lists = crate::testing::completion_pairs(ctx.repl_complete(".list", &[""], ""));
    assert!(lists.contains(&("todo".to_string(), None)), "{lists:?}");
}

#[test]
fn repl_complete_info_mcp_server_offers_only_running_servers() {
    let mut ctx = RequestContext::new(mcp_app_state(&["gh"]), WorkingMode::Cmd);
    let (runtime, _server) = run_async(fixture_runtime(FixtureServer::default()));
    ctx.tool_scope.mcp_runtime = runtime;

    let values = ctx.repl_complete(".info", &["mcp-server", ""], "");

    assert!(
        values.iter().any(|(name, _, _)| name == "fixture"),
        "running server must be offered, got: {values:?}"
    );
    assert!(
        !values.iter().any(|(name, _, _)| name == "gh"),
        "configured-but-not-running server must not be offered, got: {values:?}"
    );
}

#[test]
fn mcp_completion_offers_blocked_servers() {
    let mut ctx = blocked_mcp_ctx();
    let offered = |ctx: &RequestContext, cmd: &str, args: &[&str]| -> Vec<String> {
        ctx.repl_complete(cmd, args, "")
            .into_iter()
            .map(|(name, _, _)| name)
            .collect()
    };

    let enable = offered(&ctx, ".mcp", &["enable", ""]);
    assert!(enable.contains(&"lacks".to_string()), "got: {enable:?}");
    let set = offered(&ctx, ".set", &["enabled_mcp_servers", ""]);
    assert!(set.contains(&"lacks".to_string()), "got: {set:?}");

    ctx.update_app_config(|app| app.enabled_mcp_servers = Some(strings(&["all"])));
    let disable = offered(&ctx, ".mcp", &["disable", ""]);
    assert!(disable.contains(&"lacks".to_string()), "got: {disable:?}");
}
