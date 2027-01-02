use crate::client::TokenUsage;
use crate::config::agent::AgentConfig;
use crate::config::conflict::InstallMode;
use crate::config::notices::NoticeChange;
use crate::config::request_context::RequestContext;
use crate::config::request_context::test_support::{
    GAUNTLET_ADVERSARY_CRASH_STUB, GAUNTLET_ADVERSARY_DEGRADED,
    GAUNTLET_ADVERSARY_DEGRADED_COUNTED, GAUNTLET_ADVERSARY_DEGRADED_DIED,
    GAUNTLET_ADVERSARY_DIVERGES, GAUNTLET_ADVERSARY_FAULT, GAUNTLET_ADVERSARY_QUOTED_DEGRADED,
    GAUNTLET_MERGE_READY, HelperConfigDirGuard, REVIEW_DIFF_FLAGS, StubServers, TOGGLE_AGENT,
    agent_mcp_toggle_ctx, assert_a_share_warning_is_due, attach_uid_root, blocked_mcp_ctx,
    bootstrap_mcp_servers, changed_files, child_bytes, clean_loaded_session_ctx, cmd_available,
    complete_turn, create_test_ctx, debris_cli, debris_git, debris_paths, debris_repo,
    default_app_state, diverged_pr_repo, fork_session, gauntlet_lane_ran, hooks_map_of,
    knock_filed, lacks_message, load_bundled_graph, loaded_session_ctx, marker_captures,
    mcp_app_state, now_secs, python_regex_literal, retention_time, root_uid, run_adversary_script,
    run_adversary_script_env, run_async, run_code_reviewer_script, run_code_reviewer_script_env,
    run_deep_research_script, run_end_only_graph, run_fv_script, run_gauntlet_script,
    run_step_runner_script, running_mcp_servers, seat_session_file, session_dirty, session_uid,
    share_warning_state, skip_step_runner_bash_harness, sorted_child_names, string_set, strings,
    todo_updates_bearing, toggle_mcp, windowed_model, write_child, write_global_memory_store,
    write_session_file,
};
use crate::config::run_stats::RunCallOutcome;
use crate::config::session::{Session, SessionScope};
use crate::config::todo::{TodoError, TodoList};
use crate::config::todo_state::TodoState;
use crate::config::{
    Agent, AppState, Role, RoleLike, StateFlags, UiKind, UiMode, WorkingMode, child_sessions,
    ensure_parent_exists, paths,
};
use crate::function::FunctionDeclaration;
use crate::hooks::test_sink;
use crate::prompt::{PromptAction, PromptAnswer, ScriptedPrompter};
use crate::supervisor::mailbox::Inbox;
use crate::testing::AtomicFlagGuard;
use crate::utils::{self, UserInterrupt};
use anyhow::Result;
use serde_json::json;
use serial_test::serial;
use std::collections::{BTreeSet, HashMap};
use std::env;
use std::fs::{create_dir_all, read_dir, read_to_string, remove_dir_all, write};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Both review graphs import the lint from `<agents dir>/.shared`, so
/// the installed tree, not the source tree, is what production runs.
/// A dot-directory the embed or the installer skipped would leave every
/// gauntlet BLOCKED with `GAUNTLET_REVIEW_INCOMPLETE: debris`.
#[test]
#[serial]
fn install_builtin_agents_ships_the_shared_debris_lint_the_review_graphs_import() {
    if !cmd_available("python3") || !cmd_available("git") {
        eprintln!("skipping: python3 or git not available");
        return;
    }
    let _guard = HelperConfigDirGuard::new();
    Agent::install_builtin_agents(InstallMode::Skip, &ScriptedPrompter::refusing()).unwrap();

    let agents = paths::agents_data_dir();
    let shared = agents.join(".shared").join("debris.py");
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/agents/.shared/debris.py");
    assert_eq!(
        read_to_string(&shared).expect(".shared/debris.py must be installed"),
        read_to_string(&source).unwrap(),
        "the installed shared module must be the embedded source"
    );

    let repo = debris_repo();
    for wrapper in [
        "review-gauntlet/scripts/debris_lint.py",
        "adversary/scripts/debris_lint.py",
    ] {
        let state = serde_json::json!({
            "project_dir": repo.to_string_lossy(),
            "diff_spec": "staged",
            "diff_spec_resolved": "staged",
        });
        let out = Command::new("python3")
            .arg(agents.join(wrapper))
            .env("GRAPH_STATE", state.to_string())
            .env_remove("GRAPH_STATE_FILE")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{wrapper}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let result: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let summary = result["debris_summary"].as_str().unwrap_or_default();
        assert!(
            summary.contains("1 hit(s)"),
            "the installed {wrapper} must find the planted em dash through the installed \
                 .shared module, got {result}"
        );
        assert!(
            result["debris_error"]
                .as_str()
                .unwrap_or_default()
                .is_empty()
                && result["pipeline_faults"]
                    .as_array()
                    .map(|f| f.is_empty())
                    .unwrap_or(true),
            "the installed {wrapper} must not report an import fault: {result}"
        );
    }
    let _ = remove_dir_all(&repo);
    for dir in [
        agents.join(".shared"),
        agents.join("review-gauntlet/scripts"),
        agents.join("adversary/scripts"),
    ] {
        let _ = remove_dir_all(dir.join("__pycache__"));
    }
}

#[test]
#[serial]
fn edit_todos_publishes_root_list_changes_and_syncs_saved_changes() {
    const PROBE: &str = "edit-todos-probe-x7x";
    type Edit = fn(&mut TodoState) -> Result<(), TodoError>;
    type Case = (&'static str, Edit, Result<(), TodoError>, bool, bool);
    let edits: [Case; 4] = [
        (
            "list change",
            |t| t.add("edit-todos-added-x7x", None).map(|_| ()),
            Ok(()),
            true,
            true,
        ),
        (
            "rejected edit",
            |t| t.add("edit-todos-added-x7x", Some(99)).map(|_| ()),
            Err(TodoError::ParentNotFound(99)),
            false,
            false,
        ),
        (
            "pause-only change",
            |t| {
                t.pause("why");
                Ok(())
            },
            Ok(()),
            false,
            true,
        ),
        ("no change", |_| Ok(()), Ok(()), false, false),
    ];
    let recording = crate::events::RecordingSink::install();
    for child in [false, true] {
        for with_session in [false, true] {
            for (name, edit, expected, list_changed, saved_changed) in &edits {
                let case = format!("child={child} session={with_session} {name}");
                let mut ctx = create_test_ctx();
                if child {
                    ctx.self_agent_id = Some("agent-todo-x7x".into());
                }
                let mut list = TodoList::new("g");
                list.add(PROBE, None).unwrap();
                ctx.edit_todos(|t| t.adopt(TodoState::from_saved(list, None)));
                if with_session {
                    // A YAML round trip yields a clean session that already
                    // mirrors the context's state.
                    let mut session = Session::default();
                    session.sync_todo_state(ctx.todo());
                    let yaml = serde_yaml::to_string(&session).unwrap();
                    ctx.session = Some(serde_yaml::from_str(&yaml).unwrap());
                }
                todo_updates_bearing(&recording, PROBE);

                let result = ctx.edit_todos(*edit);

                assert_eq!(&result, expected, "{case}");
                let published = !todo_updates_bearing(&recording, PROBE).is_empty();
                assert_eq!(published, !child && *list_changed, "{case}");
                let dirty = ctx.session.as_ref().is_some_and(Session::dirty);
                assert_eq!(dirty, with_session && *saved_changed, "{case}");
            }
        }
    }
}

#[test]
fn update_app_config_persists_changes() {
    let mut ctx = RequestContext::new(default_app_state(), WorkingMode::Cmd);
    let previous = Arc::clone(&ctx.app.config);

    ctx.update_app_config(|app| {
        app.save = true;
        app.compression_threshold = 1234;
    });

    assert!(ctx.app.config.save);
    assert_eq!(ctx.app.config.compression_threshold, 1234);
    assert!(!Arc::ptr_eq(&ctx.app.config, &previous));
}

#[test]
#[serial]
fn mcp_enable_and_disable_under_a_sessionless_agent_stay_in_memory() {
    let _guard = HelperConfigDirGuard::new();
    let mut servers = StubServers::new();
    let mut ctx = agent_mcp_toggle_ctx(&["declsrv"], &["declsrv", "othersrv"]);

    toggle_mcp(&mut ctx, &mut servers, "enable", "othersrv").unwrap();

    assert_eq!(ctx.agent_mcp_additions, strings(&["othersrv"]));
    assert_eq!(
        ctx.agent.as_ref().unwrap().mcp_server_names(),
        strings(&["declsrv"])
    );
    assert_eq!(
        bootstrap_mcp_servers(&ctx),
        Some(strings(&["declsrv", "othersrv"]))
    );
    assert_eq!(
        running_mcp_servers(&ctx),
        string_set(&["declsrv", "othersrv"])
    );
    assert!(ctx.session.is_none());
    assert!(!paths::agent_data_dir(TOGGLE_AGENT).exists());
    assert!(!ctx.sessions_dir_for(SessionScope::Global).exists());

    toggle_mcp(&mut ctx, &mut servers, "disable", "othersrv").unwrap();

    assert!(ctx.agent_mcp_additions.is_empty());
    assert_eq!(bootstrap_mcp_servers(&ctx), Some(strings(&["declsrv"])));
    assert_eq!(running_mcp_servers(&ctx), string_set(&["declsrv"]));
}

/// Unknown names and `all` are rejected first; for a configured name the
/// support check comes before the declared or already-added outcome.
#[test]
#[serial]
fn mcp_enable_under_an_agent_is_refused_while_mcp_support_is_off() {
    let _guard = HelperConfigDirGuard::new();
    let mut servers = StubServers::new();
    let mut ctx = agent_mcp_toggle_ctx(&["declsrv"], &["declsrv", "othersrv", "thirdsrv"]);
    ctx.agent_mcp_additions = strings(&["thirdsrv"]);
    ctx.update_app_config(|app| app.mcp_server_support = false);

    for name in ["othersrv", "declsrv", "thirdsrv"] {
        let err = toggle_mcp(&mut ctx, &mut servers, "enable", name).unwrap_err();
        assert!(
            err.to_string().contains("MCP support is disabled"),
            "{name}: {err}"
        );
    }
    assert_eq!(ctx.agent_mcp_additions, strings(&["thirdsrv"]));

    let err = toggle_mcp(&mut ctx, &mut servers, "enable", "nosuchsrv").unwrap_err();
    assert!(err.to_string().contains("is not configured"), "{err}");
    let err = toggle_mcp(&mut ctx, &mut servers, "enable", "all").unwrap_err();
    assert!(err.to_string().contains("'all' is not accepted"), "{err}");
}

#[test]
#[serial]
fn a_resumed_snapshot_naming_servers_the_agent_does_not_run_says_how_to_add_them() {
    let _guard = HelperConfigDirGuard::new();
    let ctx = agent_mcp_toggle_ctx(&["declsrv"], &["declsrv", "othersrv", "legacysrv"]);
    write_session_file(
        &ctx,
        "mcp-legacy",
        SessionScope::Global,
        "enabled_mcp_servers:\n- declsrv\n- othersrv\n- legacysrv\n- all\nmcp_server_additions:\n- othersrv\nmessages: []\n",
    );

    let (_, notices) = seat_session_file(&ctx, "mcp-legacy");

    assert_eq!(notices.len(), 2, "{notices:?}");
    assert_eq!(
        notices[1],
        format!(
            "This session's 'enabled_mcp_servers' names MCP servers agent '{TOGGLE_AGENT}' does not use: legacysrv. Run `{}` to add one for this session.",
            ctx.render_hints(".mcp enable <server>")
        )
    );
}

#[test]
#[serial]
fn a_stored_all_addition_is_not_announced_on_resume() {
    let _guard = HelperConfigDirGuard::new();
    let ctx = agent_mcp_toggle_ctx(&["declsrv"], &["declsrv", "othersrv"]);
    write_session_file(
        &ctx,
        "mcp-all",
        SessionScope::Global,
        "mcp_server_additions:\n- all\n- othersrv\nmessages: []\n",
    );

    let (additions, notices) = seat_session_file(&ctx, "mcp-all");

    assert_eq!(additions, strings(&["othersrv"]));
    assert_eq!(
        notices,
        vec![format!(
            "MCP servers enabled for this session in addition to agent '{TOGGLE_AGENT}': othersrv. Run `{}` to remove one.",
            ctx.render_hints(".mcp disable <server>")
        )]
    );
}

#[test]
#[serial]
fn memory_tools_info_does_not_store_split_or_warn() {
    let _guard = HelperConfigDirGuard::new();
    write_global_memory_store();
    let mut ctx = create_test_ctx();
    let mut role = Role::new("windowed", "prompt");
    role.set_model(windowed_model(100));
    ctx.role = Some(role);
    let app = ctx.app.config.clone();
    assert_a_share_warning_is_due(&ctx, &app);
    let before = share_warning_state(&ctx);
    assert_eq!(before.2, None);

    ctx.tools_info().unwrap();

    assert_eq!(share_warning_state(&ctx), before);
}

#[test]
fn ensure_inbox_allocates_once_and_is_stable() {
    let mut ctx = create_test_ctx();
    let first = ctx.ensure_inbox();
    let second = ctx.ensure_inbox();

    assert!(Arc::ptr_eq(&first, &second));
    assert!(ctx.inbox.is_some());
}

#[test]
fn new_for_child_inherits_parent_inbox() {
    let mut parent = create_test_ctx();
    let parent_inbox = parent.ensure_inbox();
    let child = RequestContext::new_for_child(
        Arc::clone(&parent.app),
        &parent,
        1,
        Arc::new(Inbox::new()),
        "agent_test_1".to_string(),
    );

    let child_parent_inbox = child.parent_inbox.expect("child should see parent's inbox");

    assert!(Arc::ptr_eq(&parent_inbox, &child_parent_inbox));
}

#[test]
fn user_interrupts_here_for_root_and_inline_node_but_not_spawned_child() {
    let root = create_test_ctx();
    assert!(root.user_interrupts_here());

    let mut inline_node = create_test_ctx();
    inline_node.self_agent_id = Some("graph_agent_a_1".to_string());
    inline_node.session_abort = Some(utils::create_abort_signal());
    assert!(inline_node.user_interrupts_here());

    let mut parent = create_test_ctx();
    parent.session_abort = Some(utils::create_abort_signal());
    let child = RequestContext::new_for_child(
        Arc::clone(&parent.app),
        &parent,
        1,
        Arc::new(Inbox::new()),
        "agent_test_1".to_string(),
    );
    assert!(!child.user_interrupts_here());
}

/// A spawned child must not carry the SIGINT arm on any of its spinners,
/// or the first Ctrl-C of a turn would kill every child mid-request.
#[test]
#[serial]
fn interrupt_policy_is_owned_for_root_and_not_owned_for_spawned_child() {
    let root = create_test_ctx();
    assert_eq!(root.interrupt_policy(), UserInterrupt::Owned);

    let mut parent = create_test_ctx();
    parent.session_abort = Some(utils::create_abort_signal());
    let child = RequestContext::new_for_child(
        Arc::clone(&parent.app),
        &parent,
        1,
        Arc::new(Inbox::new()),
        "agent_test_1".to_string(),
    );
    assert_eq!(child.interrupt_policy(), UserInterrupt::NotOwned);
}

/// Under the full-screen UI the loop owns the keyboard, so even the
/// root turn's spinners must not arm SIGINT.
#[test]
#[serial]
fn interrupt_policy_is_not_owned_while_the_tui_is_active() {
    let root = create_test_ctx();
    assert_eq!(root.interrupt_policy(), UserInterrupt::Owned);
    let _tui_on = crate::tui::OwnerGuard::tui_for_test();
    assert_eq!(root.interrupt_policy(), UserInterrupt::NotOwned);
}

/// An interactive run configured for the full-screen UI is `Tui` from
/// the start, but the spinners it runs before the loop takes the
/// terminal (the MCP start, the models refresh) still paint the normal
/// screen with nobody reading Esc, so they keep SIGINT armed until the
/// UI is actually up.
#[test]
#[serial]
fn interrupt_policy_stays_owned_until_the_configured_tui_takes_the_terminal() {
    let _headless = AtomicFlagGuard::set(&utils::HEADLESS, false);
    let _acp = AtomicFlagGuard::set(&utils::ACP_SERVER, false);
    let mut ctx = RequestContext::new(default_app_state(), WorkingMode::Repl);
    ctx.update_app_config(|app| app.ui = Some(UiMode::Tui));
    assert!(!crate::tui::active());
    assert_eq!(ctx.ui_kind(), UiKind::Tui);
    assert_eq!(ctx.interrupt_policy(), UserInterrupt::Owned);
    let _tui_on = crate::tui::OwnerGuard::tui_for_test();
    assert_eq!(ctx.interrupt_policy(), UserInterrupt::NotOwned);
}

/// A prompt run never starts the full-screen UI, so the config value
/// does not change its surface or who owns its interrupt.
#[test]
#[serial]
fn configured_tui_is_ignored_on_the_command_path() {
    let _headless = AtomicFlagGuard::set(&utils::HEADLESS, false);
    let _acp = AtomicFlagGuard::set(&utils::ACP_SERVER, false);
    let mut ctx = RequestContext::new(default_app_state(), WorkingMode::Cmd);
    ctx.update_app_config(|app| app.ui = Some(UiMode::Tui));
    assert_eq!(ctx.ui_kind(), UiKind::Repl);
    assert_eq!(ctx.interrupt_policy(), UserInterrupt::Owned);
}

/// A seeded child hands out the very signal `agent__cancel` sets; the
/// root, with nothing seeded, gets a fresh one each time.
#[test]
fn work_abort_is_the_seeded_task_signal_for_a_child_and_fresh_for_root() {
    let root = create_test_ctx();
    assert!(root.task_abort.is_none());
    let first = root.work_abort();
    let second = root.work_abort();
    assert!(!Arc::ptr_eq(&first, &second));

    let parent = create_test_ctx();
    let mut child = RequestContext::new_for_child(
        Arc::clone(&parent.app),
        &parent,
        1,
        Arc::new(Inbox::new()),
        "agent_test_1".to_string(),
    );
    assert!(child.task_abort.is_none(), "the spawn path seeds it");
    let task_abort = utils::create_abort_signal();
    child.task_abort = Some(task_abort.clone());
    assert!(Arc::ptr_eq(&child.work_abort(), &task_abort));

    let branch = child.fork_for_branch();
    assert!(Arc::ptr_eq(&branch.work_abort(), &task_abort));

    task_abort.set_ctrlc();
    assert!(child.work_abort().aborted());
}

#[test]
fn begin_run_stats_hands_out_the_contexts_own_stats() {
    let mut ctx = create_test_ctx();

    let first = ctx.begin_run_stats();
    let second = ctx.begin_run_stats();

    assert!(Arc::ptr_eq(&ctx.run_stats, &first));
    assert!(Arc::ptr_eq(&first, &second));
}

#[test]
fn run_stats_are_shared_with_branch_forks_and_spawned_children() {
    let mut parent = create_test_ctx();
    let stats = parent.begin_run_stats();
    let branch = parent.fork_for_branch();
    let child = RequestContext::new_for_child(
        Arc::clone(&parent.app),
        &parent,
        1,
        Arc::new(Inbox::new()),
        "agent_test_1".to_string(),
    );

    assert!(Arc::ptr_eq(&stats, &branch.run_stats));
    assert!(Arc::ptr_eq(&stats, &child.run_stats));

    let usage = TokenUsage {
        input_tokens: Some(1),
        ..Default::default()
    };
    for ctx in [&parent, &branch, &child] {
        ctx.record_run_call(RunCallOutcome::Succeeded {
            usage: Some(&usage),
            cost: Some(0.5),
        });
    }

    let snapshot = parent.run_stats.snapshot();
    assert_eq!(snapshot.model_calls, 3);
    assert_eq!(snapshot.input_tokens, Some(3));
    assert_eq!(snapshot.total_cost_usd, Some(1.5));
}

#[test]
fn escalation_queue_defaults_to_none() {
    let ctx = create_test_ctx();
    assert!(ctx.root_escalation_queue().is_none());
}

#[test]
#[serial]
fn headless_run_seats_the_headless_prompter() {
    let _headless = AtomicFlagGuard::set(&utils::HEADLESS, true);
    let ctx = create_test_ctx();
    let seat = format!("{:?}", ctx.prompter);
    assert!(seat.starts_with("HeadlessPrompter"), "{seat}");
    let req = ctx.prompt_request(PromptAction::Confirm, "go? hl-ctx-5r", Vec::new(), None);
    assert_eq!(ctx.prompt(req).unwrap(), PromptAnswer::NeedsHuman);
    assert_eq!(ctx.prompter.reach(), crate::prompt::Reach::Headless);
}

#[test]
fn state_empty_context_has_no_context_flags() {
    let ctx = create_test_ctx();

    let state = ctx.state();

    assert!(!state.contains(StateFlags::ROLE));
    assert!(!state.contains(StateFlags::SESSION));
    assert!(!state.contains(StateFlags::SESSION_EMPTY));
    assert!(!state.contains(StateFlags::AGENT));
    assert!(!state.contains(StateFlags::RAG));
}

#[test]
fn state_includes_function_calling_when_app_enables_it() {
    let ctx = create_test_ctx();

    assert!(ctx.state().contains(StateFlags::FUNCTION_CALLING));
}

#[test]
fn state_includes_skills_enabled_when_app_enables_it() {
    let ctx = create_test_ctx();

    assert!(ctx.state().contains(StateFlags::SKILLS_ENABLED));
}

#[test]
fn state_omits_skills_enabled_when_app_disables_it() {
    let mut ctx = create_test_ctx();

    ctx.update_app_config(|app| app.skills_enabled = false);

    assert!(!ctx.state().contains(StateFlags::SKILLS_ENABLED));
}

#[test]
fn state_skills_enabled_respects_session_override() {
    let mut ctx = create_test_ctx();
    let mut session = Session::default();
    session.set_skills_enabled(Some(false));

    ctx.session = Some(session);

    assert!(!ctx.state().contains(StateFlags::SKILLS_ENABLED));
}

#[test]
fn state_skills_enabled_respects_role_override() {
    let mut ctx = create_test_ctx();
    let role = Role::new("r", "---\nskills_enabled: false\n---\nbody");

    ctx.role = Some(role);

    assert!(!ctx.state().contains(StateFlags::SKILLS_ENABLED));
}

#[test]
fn state_omits_function_calling_when_app_disables_it() {
    let app_state = AppState::test_with(|config| config.function_calling_support = false);

    let ctx = RequestContext::new(app_state, WorkingMode::Cmd);

    assert!(!ctx.state().contains(StateFlags::FUNCTION_CALLING));
}

#[test]
fn state_with_role_only() {
    let mut ctx = create_test_ctx();
    ctx.role = Some(Role::new("r", "p"));
    assert!(ctx.state().contains(StateFlags::ROLE));
    assert!(!ctx.state().contains(StateFlags::SESSION));
}

#[test]
fn state_with_empty_session() {
    let mut ctx = create_test_ctx();
    ctx.session = Some(Session::default());
    assert!(ctx.state().contains(StateFlags::SESSION_EMPTY));
    assert!(!ctx.state().contains(StateFlags::SESSION));
}

#[test]
fn state_flags_combine_role_and_session() {
    let mut ctx = create_test_ctx();
    ctx.session = Some(Session::default());
    ctx.role = Some(Role::new("r", "p"));
    let state = ctx.state();
    assert!(state.contains(StateFlags::SESSION_EMPTY));
}

#[test]
fn todo_info_errors_when_auto_continue_disabled() {
    let ctx = create_test_ctx();
    let err = ctx.todo_info().unwrap_err();

    let msg = err.to_string();

    assert!(
        msg.contains("Auto-continuation is disabled"),
        "expected error to mention auto-continuation, got: {msg}"
    );
}

#[test]
fn todo_info_returns_empty_message_when_every_item_is_removed() {
    let mut ctx = create_test_ctx();
    ctx.update_app_config(|app| app.auto_continue = true);
    ctx.edit_todos(|t| t.init("Map Labs"));
    ctx.edit_todos(|t| t.add("Discover columns", None)).unwrap();
    ctx.edit_todos(|t| t.remove(1, "not needed")).unwrap();

    assert!(!ctx.todo().list().is_empty());
    assert_eq!(ctx.todo_info().unwrap(), "No todos in the running list.\n");
}

#[test]
fn todo_markdown_errors_like_todo_info_when_auto_continue_disabled() {
    let ctx = create_test_ctx();

    assert_eq!(
        ctx.todo_markdown().unwrap_err().to_string(),
        ctx.todo_info().unwrap_err().to_string()
    );
}

#[test]
fn todo_markdown_returns_empty_message_when_list_is_empty() {
    let mut ctx = create_test_ctx();
    ctx.update_app_config(|app| app.auto_continue = true);

    assert_eq!(
        ctx.todo_markdown().unwrap(),
        "No todos in the running list.\n"
    );
}

#[test]
fn todo_markdown_prints_a_list_of_only_removed_items() {
    let mut ctx = create_test_ctx();
    ctx.update_app_config(|app| app.auto_continue = true);
    ctx.edit_todos(|t| t.init("Map Labs"));
    ctx.edit_todos(|t| t.add("Discover columns", None)).unwrap();
    ctx.edit_todos(|t| t.remove(1, "not needed")).unwrap();

    assert_eq!(
        ctx.todo_markdown().unwrap(),
        "**Goal:** Map Labs\n\nProgress: 0/0 completed\n\n- ~~1. Discover columns~~ (removed: not needed)\n"
    );
}

#[test]
fn todo_markdown_renders_nested_list_with_removed_subtree() {
    let mut ctx = create_test_ctx();
    ctx.update_app_config(|app| app.auto_continue = true);
    ctx.edit_todos(|t| t.init("Ship X"));
    ctx.edit_todos(|t| t.add("Design", None)).unwrap();
    ctx.edit_todos(|t| t.add("Implement", None)).unwrap();
    ctx.edit_todos(|t| t.add("Parser", Some(2))).unwrap();
    ctx.edit_todos(|t| t.add("Old approach", None)).unwrap();
    ctx.edit_todos(|t| t.add("Prototype", Some(4))).unwrap();
    ctx.edit_todos(|t| t.mark_done(1)).unwrap();
    ctx.edit_todos(|t| t.remove(4, "switched to the event bus"))
        .unwrap();

    let markdown = ctx.todo_markdown().unwrap();

    assert_eq!(
        markdown,
        format!("{}\n", ctx.todo().list().render_markdown())
    );
    assert!(
        markdown.contains("- ~~4. Old approach~~ (removed: switched to the event bus)\n"),
        "{markdown}"
    );
    assert!(
        markdown.contains("  - ~~5. Prototype~~ (removed with todo 4)\n"),
        "{markdown}"
    );
}

#[test]
fn tools_info_lists_exactly_the_role_selection() {
    let mut ctx = create_test_ctx();
    for name in ["web_search", "fs_read", "execute_command"] {
        ctx.tool_scope
            .functions
            .append_declaration(FunctionDeclaration {
                name: name.to_string(),
                description: String::new(),
                parameters: Default::default(),
                agent: false,
            });
    }
    let mut role = Role::new("r", "p");
    role.set_enabled_tools(Some(vec!["web_search".to_string(), "fs_read".to_string()]));
    ctx.role = Some(role);

    assert_eq!(
        ctx.tools_info().unwrap(),
        "Tools enabled for the next request: 2\n\n  fs_read\n  web_search\n"
    );
}

#[test]
fn tools_info_errors_when_function_calling_disabled() {
    let app_state = AppState::test_with(|config| config.function_calling_support = false);
    let ctx = RequestContext::new(app_state, WorkingMode::Cmd);

    let err = ctx.tools_info().unwrap_err();

    let msg = err.to_string();
    assert!(
        msg.contains("Function calling is disabled"),
        "expected error to mention function calling, got: {msg}"
    );
}

#[test]
fn role_info_errors_when_no_role() {
    let ctx = create_test_ctx();
    assert!(ctx.role_info().is_err());
}

#[test]
fn agent_info_errors_when_no_agent() {
    let ctx = create_test_ctx();
    assert!(ctx.agent_info().is_err());
}

#[test]
fn rag_info_errors_when_no_rag() {
    let ctx = create_test_ctx();
    assert!(ctx.rag_info().is_err());
}

#[test]
fn session_file_returns_yaml_path() {
    let ctx = create_test_ctx();
    let path = ctx.session_file("my-session");
    assert!(path.to_string_lossy().ends_with("my-session.yaml"));
}

#[test]
fn session_file_with_subdir() {
    let ctx = create_test_ctx();
    let path = ctx.session_file("subdir/my-session");
    let path_str = path.to_string_lossy();
    assert!(path_str.contains("subdir"));
    assert!(path_str.ends_with("my-session.yaml"));
}

#[test]
#[serial]
fn session_save_creates_file() {
    let _guard = HelperConfigDirGuard::new();
    let ctx = create_test_ctx();
    let mut session = Session::new_from_ctx(&ctx, &ctx.app.config, "save-test").unwrap();
    let session_path = ctx.session_file("save-test");
    ensure_parent_exists(&session_path).unwrap();

    session.save("save-test", &session_path, false).unwrap();
    assert!(session_path.exists());
}

#[test]
#[serial]
fn after_chat_completion_does_not_mint_a_path_for_a_temp_session() {
    let _config = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    ctx.session = Some(Session::default());
    ctx.session.as_mut().unwrap().set_save_session(Some(true));

    complete_turn(&mut ctx, "hello", "reply");

    for scope in [SessionScope::Workspace, SessionScope::Global] {
        let dir = ctx.sessions_dir_for(scope);
        assert!(!dir.join("_").exists(), "{} must stay empty", dir.display());
        assert!(
            read_dir(&dir).map_or(true, |mut entries| entries.next().is_none()),
            "{} must stay empty",
            dir.display()
        );
    }
    assert!(ctx.session.as_ref().unwrap().dirty());
}

#[test]
#[serial]
fn fork_session_treats_a_children_dir_holding_only_temp_files_as_childless() {
    let _config = HelperConfigDirGuard::new();
    let (mut ctx, path) = loaded_session_ctx("fork-only-tmp");
    let root = attach_uid_root(&mut ctx, &path, Some(retention_time()));
    write(root.children_dir().join("only.yaml.1.0.tmp"), "half").unwrap();
    let roots_before = read_dir(child_sessions::sessions_root()).unwrap().count();

    fork_session(&mut ctx, Some("fork-only-tmp-fork")).unwrap();

    let fork_path = ctx.session_file_for("fork-only-tmp-fork", SessionScope::Workspace);
    let text = read_to_string(&fork_path).unwrap();
    assert!(!text.contains("uid:"), "{text}");
    assert_eq!(session_uid(&ctx), None);
    assert_eq!(
        read_dir(child_sessions::sessions_root()).unwrap().count(),
        roots_before
    );
}

#[test]
#[serial]
fn fork_session_removes_the_new_uid_dir_when_a_child_cannot_be_copied() {
    let _config = HelperConfigDirGuard::new();
    let _sink = test_sink::install();
    let marker = "fork-uncopied-quiet-e3g";
    let (mut ctx, path) = loaded_session_ctx("fork-unreadable-child");
    ctx.update_app_config(|app| app.hooks = hooks_map_of(&["session.deleted"], marker));
    let root = attach_uid_root(&mut ctx, &path, Some(retention_time()));
    let old_uid = root_uid(&root);
    let sid = "sess_coder_0123456789ab";
    write_child(&root, sid, retention_time());
    // The copy reads each file as text, so bytes that are not UTF-8
    // fail it the way an unreadable file would, on every platform.
    write(root.child_session_file(sid), [0xff, 0xfe, b'x']).unwrap();
    assert!(read_to_string(root.child_session_file(sid)).is_err());
    let before = child_bytes(&root, sid);
    let names_before = sorted_child_names(&root);
    let roots_before = read_dir(child_sessions::sessions_root()).unwrap().count();

    let err = fork_session(&mut ctx, Some("fork-unreadable-child-fork")).unwrap_err();

    assert!(
        format!("{err:#}").contains(&root.child_session_file(sid).display().to_string()),
        "{err:#}"
    );
    assert_eq!(
        read_dir(child_sessions::sessions_root()).unwrap().count(),
        roots_before
    );
    assert!(root.dir().is_dir());
    assert_eq!(child_bytes(&root, sid), before);
    assert_eq!(sorted_child_names(&root), names_before);
    assert!(path.is_file());
    let fork_path = ctx.session_file_for("fork-unreadable-child-fork", SessionScope::Workspace);
    assert!(!fork_path.exists());
    assert_eq!(
        ctx.session.as_ref().unwrap().name(),
        "fork-unreadable-child"
    );
    assert_eq!(session_uid(&ctx), Some(old_uid));
    assert!(
        marker_captures(marker).is_empty(),
        "a failed fork's cleanup is not an operator delete"
    );
}

#[test]
#[serial]
fn fork_session_removes_the_new_uid_dir_when_the_fork_cannot_be_saved() {
    let _config = HelperConfigDirGuard::new();
    let _sink = test_sink::install();
    let marker = "fork-unsaved-quiet-u7d";
    let (mut ctx, path) = loaded_session_ctx("fork-unsaveable");
    ctx.update_app_config(|app| app.hooks = hooks_map_of(&["session.deleted"], marker));
    let root = attach_uid_root(&mut ctx, &path, Some(retention_time()));
    let old_uid = root_uid(&root);
    let sid = "sess_coder_0123456789ab";
    write_child(&root, sid, retention_time());
    let before = child_bytes(&root, sid);
    let names_before = sorted_child_names(&root);
    // A regular file where the fork's subdirectory would go lets the
    // original save into its own directory and the pre-flight existence
    // check pass, then fails the fork's temp file open with ENOTDIR.
    let fork_path = ctx.session_file_for("blocked/fork", SessionScope::Workspace);
    write(fork_path.parent().unwrap(), "").unwrap();
    assert!(!fork_path.exists());
    let roots_before = read_dir(child_sessions::sessions_root()).unwrap().count();

    let err = fork_session(&mut ctx, Some("blocked/fork")).unwrap_err();

    assert!(
        format!("{err:#}").contains(&fork_path.display().to_string()),
        "{err:#}"
    );
    assert_eq!(
        read_dir(child_sessions::sessions_root()).unwrap().count(),
        roots_before
    );
    assert!(root.dir().is_dir());
    assert_eq!(child_bytes(&root, sid), before);
    assert_eq!(sorted_child_names(&root), names_before);
    assert!(path.is_file());
    assert!(!fork_path.exists());
    assert_eq!(ctx.session.as_ref().unwrap().name(), "fork-unsaveable");
    assert_eq!(session_uid(&ctx), Some(old_uid));
    assert!(ctx.child_session_root.is_some());
    assert!(
        marker_captures(marker).is_empty(),
        "a failed fork's cleanup is not an operator delete"
    );
}

#[test]
#[serial]
fn fork_session_of_a_session_without_a_uid_writes_none() {
    let _config = HelperConfigDirGuard::new();
    let (mut ctx, _) = loaded_session_ctx("fork-no-uid");
    assert_eq!(session_uid(&ctx), None);

    fork_session(&mut ctx, Some("fork-no-uid-fork")).unwrap();

    let fork_path = ctx.session_file_for("fork-no-uid-fork", SessionScope::Workspace);
    let text = read_to_string(&fork_path).unwrap();
    assert!(!text.contains("uid:"), "{text}");
    assert_eq!(session_uid(&ctx), None);
    assert!(!child_sessions::sessions_root().exists());
}

#[test]
#[serial]
fn a_dry_run_graph_leaves_the_session_uid_unset() {
    let config = HelperConfigDirGuard::new();
    let mut ctx = clean_loaded_session_ctx("child-root-graph-dry");
    ctx.update_app_config(|app| app.dry_run = true);

    run_end_only_graph(&config, &mut ctx);

    assert_eq!(session_uid(&ctx), None);
    assert!(!session_dirty(&ctx));
}

#[test]
#[serial]
fn a_graph_run_with_child_sessions_off_leaves_the_session_uid_unset() {
    let config = HelperConfigDirGuard::new();
    let mut ctx = clean_loaded_session_ctx("child-root-graph-off");
    ctx.update_app_config(|app| app.child_sessions = Some(false));

    run_end_only_graph(&config, &mut ctx);

    assert_eq!(session_uid(&ctx), None);
    assert!(!session_dirty(&ctx));
}

#[test]
#[serial]
fn sessions_dir_for_is_agent_aware_in_both_scopes() {
    let _config = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    ctx.agent = Some(Agent::test_new(AgentConfig {
        name: "helper".to_string(),
        ..AgentConfig::default()
    }));

    assert_eq!(
        ctx.sessions_dir_for(SessionScope::Workspace),
        paths::workspace_agent_sessions_dir("helper")
    );
    assert_eq!(
        ctx.sessions_dir_for(SessionScope::Global),
        paths::agent_sessions_dir("helper")
    );
    // `sessions_dir()` / `session_file()` still mean Global.
    assert_eq!(
        ctx.sessions_dir(),
        ctx.sessions_dir_for(SessionScope::Global)
    );
    assert_eq!(
        ctx.session_file("notes"),
        ctx.session_file_for("notes", SessionScope::Global)
    );
    // Autoname subdir layout is preserved in the workspace scope.
    assert_eq!(
        ctx.session_file_for("_/x", SessionScope::Workspace),
        paths::workspace_agent_sessions_dir("helper")
            .join("_")
            .join("x.yaml")
    );
    assert!(
        ctx.sessions_dir_for(SessionScope::Workspace)
            .starts_with(paths::workspace_config_dir()),
        "agent workspace sessions must live under the workspace .coyote dir"
    );
}

#[test]
fn todo_mutators_eagerly_sync_to_session() {
    let mut ctx = create_test_ctx();
    ctx.session = Some(Session::default());

    ctx.edit_todos(|t| t.init("Ship feature"));
    let id = ctx.edit_todos(|t| t.add("Write code", None)).unwrap();
    {
        let session = ctx.session.as_ref().unwrap();
        assert_eq!(session.todo_list().goal, "Ship feature");
        assert_eq!(session.todo_list().todos.len(), 1);
        assert!(session.dirty());
    }

    ctx.edit_todos(|t| t.mark_done(id)).unwrap();
    assert!(ctx.session.as_ref().unwrap().todo_list().todos[0].done);

    ctx.edit_todos(|t| t.pause("Need credentials"));
    assert_eq!(
        ctx.session.as_ref().unwrap().auto_continue_paused(),
        Some("Need credentials")
    );

    ctx.edit_todos(TodoState::resume);
    assert!(
        ctx.session
            .as_ref()
            .unwrap()
            .auto_continue_paused()
            .is_none()
    );

    ctx.edit_todos(TodoState::clear);
    assert!(ctx.session.as_ref().unwrap().todo_list().is_default());
}

#[test]
fn filed_notices_sync_to_the_session_without_dirtying_it() {
    let mut ctx = create_test_ctx();
    ctx.session = Some(Session::default());

    ctx.apply_notice_changes([knock_filed()]);

    let session = ctx.session.as_ref().unwrap();
    assert_eq!(session.notices(), &ctx.notices);
    assert_eq!(session.notices().unread(), 1);
    assert!(!session.dirty());
}

#[test]
fn a_read_or_dismiss_marks_the_session_incidentally_and_its_yaml_keeps_it() {
    let mut ctx = create_test_ctx();
    ctx.session = Some(Session::default());
    ctx.apply_notice_changes([knock_filed(), knock_filed()]);
    let ids = ctx.notices.ids();

    ctx.apply_notice_changes([NoticeChange::read(ids[0].clone())]);
    let session = ctx.session.as_ref().unwrap();
    assert!(session.incidental_dirty());
    assert!(!session.dirty());
    let yaml = serde_yaml::to_string(session).unwrap();
    assert!(yaml.contains("read: true"), "{yaml}");

    ctx.session = Some(Session::default());
    ctx.apply_notice_changes([NoticeChange::dismissed(ids[1].clone())]);
    let session = ctx.session.as_ref().unwrap();
    assert!(session.incidental_dirty());
    assert!(!session.dirty());
    let yaml = serde_yaml::to_string(session).unwrap();
    assert!(!yaml.contains(&ids[1]), "{yaml}");
    assert!(yaml.contains(&ids[0]), "{yaml}");
}

#[test]
fn a_read_or_dismiss_that_changes_nothing_leaves_the_session_clean() {
    let mut ctx = create_test_ctx();
    ctx.session = Some(Session::default());
    ctx.apply_notice_changes([knock_filed()]);
    let ids = ctx.notices.ids();
    ctx.apply_notice_changes([NoticeChange::read(ids[0].clone())]);
    ctx.session = Some(Session::default());

    ctx.apply_notice_changes([
        NoticeChange::read(ids[0].clone()),
        NoticeChange::Read(ids),
        NoticeChange::dismissed("no-such-id"),
        NoticeChange::Dismissed(vec!["no-such-id".to_string()]),
    ]);

    let session = ctx.session.as_ref().unwrap();
    assert!(!session.dirty());
    assert!(!session.incidental_dirty());
}

/// The tool handlers against a running node A with no second node: the peer table is
/// seeded with an unheard, untrusted B, so the send and ask paths prove the trust
/// refusal shape, the collect path is fed B's reply through the slot, and a
/// broadcast finds nobody to send to.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn mesh_tool_handlers_run_against_an_installed_node() {
    use crate::function::mesh::{PEER_TEXT_IS_DATA, handle_mesh_tool};
    use crate::mesh::Rfc3339;
    use crate::mesh::hex_lower;
    use crate::mesh::message::{PeerKind, PeerMessage};
    use crate::mesh::pending::{
        CorrelationKind, DEFAULT_COLLECT_TIMEOUT, PENDING_RECORD_VERSION, PendingRecord,
        PendingState, SentBy,
    };
    use crate::mesh::test_support::PeerSighting;
    use crate::utils::untrusted_content::wrap_short;

    let _guard = HelperConfigDirGuard::new();
    let started = crate::mesh::test_support::started_runtime("rc-mesh-tools").await;
    let mut ctx = create_test_ctx();
    ctx.update_app_config(|app| app.mesh.enabled = true);
    ctx.app.mesh.install(started.runtime.clone()).unwrap();
    let b_dest = hex_lower(&[0xb0; 16]);
    let b_identity = hex_lower(&[0xb1; 16]);
    started.runtime.peers().observe(
        PeerSighting {
            destination_hash: b_dest.clone(),
            identity_hash: b_identity.clone(),
            name_hash: String::new(),
            public_key: None,
            display_name: Some("Bea".into()),
            protocol_version: 1,
        },
        SystemTime::now(),
    );

    let peers = handle_mesh_tool(&mut ctx, "mesh__peers", &json!({}))
        .await
        .unwrap();
    assert_eq!(peers["count"], 1, "{peers}");
    assert_eq!(peers["peers"][0]["destination"], b_dest);
    assert_eq!(peers["peers"][0]["identity"], b_identity);
    assert_eq!(peers["peers"][0]["display_name"], "Bea");
    assert_eq!(peers["peers"][0]["trust"], "untrusted");
    assert_eq!(peers["peers"][0]["compatibility"], "compatible", "{peers}");
    assert!(
        peers["peers"][0].get("compatibility_note").is_none(),
        "a compatible peer carries no note, {peers}"
    );
    assert_eq!(peers["peers"][0]["reachable"], false);

    for tool in ["mesh__send", "mesh__ask"] {
        let refused = handle_mesh_tool(&mut ctx, tool, &json!({"to": b_dest, "message": "hi"}))
            .await
            .unwrap();
        assert_eq!(refused["status"], "error", "{tool}: {refused}");
        assert_eq!(refused["kind"], "not_trusted", "{tool}: {refused}");
        let text = refused["message"].as_str().unwrap();
        assert!(
            text.contains(&format!(".mesh access trust session {b_dest}")),
            "{tool}: {text}"
        );
        assert!(text.contains(".mesh people list"), "{tool}: {text}");
    }
    assert!(
        ctx.app.mesh.correlations().list().is_empty(),
        "a refused ask opens no question"
    );

    let now = SystemTime::now();
    ctx.app
        .mesh
        .correlations()
        .open(PendingRecord {
            version: PENDING_RECORD_VERSION,
            id: "q1".into(),
            peer_destination: b_dest.clone(),
            peer_identity: b_identity.clone(),
            thread: "q1".into(),
            question: "what now?".into(),
            sent_at: Rfc3339::at(now),
            timeout_at: Rfc3339::at(now + DEFAULT_COLLECT_TIMEOUT),
            state: PendingState::Open,
            reply: None,
            kind: CorrelationKind::Ask,
            profile: None,
            sent_by: SentBy::Human,
        })
        .unwrap();
    ctx.app.mesh.deliver_peer(
        PeerMessage::fixture()
            .with_source_identity(b_identity.clone())
            .with_source_destination(b_dest.clone())
            .with_destination(started.runtime.current_destination_hash())
            .with_content("all good here")
            .with_message_id("r1")
            .with_in_reply_to(Some("q1".into()))
            .with_kind(PeerKind::Reply),
    );
    let replied = handle_mesh_tool(
        &mut ctx,
        "mesh__collect",
        &json!({"id": "q1", "timeout_secs": 5}),
    )
    .await
    .unwrap();
    assert_eq!(replied["status"], "replied", "{replied}");
    assert_eq!(replied["from"], b_dest);
    assert_eq!(
        replied["reply"]["text"],
        wrap_short(crate::mesh::request::short(&b_dest), "all good here")
    );
    assert_eq!(replied["note"], PEER_TEXT_IS_DATA);

    let inbox = handle_mesh_tool(&mut ctx, "mesh__check_inbox", &json!({}))
        .await
        .unwrap();
    assert_eq!(inbox["count"], 1, "{inbox}");
    assert_eq!(inbox["messages"][0]["payload"]["message_id"], "r1");
    assert_eq!(inbox["note"], PEER_TEXT_IS_DATA);

    let broadcast = handle_mesh_tool(
        &mut ctx,
        "mesh__broadcast",
        &json!({"message": "all hands"}),
    )
    .await
    .unwrap();
    assert_eq!(broadcast["status"], "sent", "{broadcast}");
    assert_eq!(broadcast["count"], 0);
    assert_eq!(broadcast["recipients"], json!([]));
    assert!(
        broadcast["message"]
            .as_str()
            .unwrap()
            .starts_with("No session you trust is reachable right now;"),
        "{broadcast}"
    );

    assert!(ctx.app.mesh.stop().await.unwrap());
    started.relay_handle.abort();
}

/// The tool handlers' success paths against a trusted peer node A can reach: a
/// `PeerStub` behind the real dispatcher over TCP. Sends and asks land as the kinds the
/// tool built, an ask opens a correlation the stub's reply resolves, a waited ask
/// with no reply stays open, a broadcast reaches the one peer, and an ask to a trusted
/// peer with no path fails and abandons its correlation.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn mesh_ask_and_send_succeed_against_a_trusted_reachable_peer() {
    use crate::function::mesh::handle_mesh_tool;
    use crate::mesh::message::{PeerKind, PeerMessage};
    use crate::mesh::test_support::{PeerStub, derived_sighting, started_runtime_on};
    use crate::mesh::trust::TrustOptions;
    use crate::utils::untrusted_content::wrap_short;
    use rns_transport::iface::tcp_server::TcpServer;

    let _guard = HelperConfigDirGuard::new();
    let stub = PeerStub::listen("rc-peer-stub", TcpServer::DEFAULT_CLIENT_MTU).await;
    let started = started_runtime_on("rc-peer-stub-a", stub.port()).await;
    let runtime = started.runtime.clone();
    let mut ctx = create_test_ctx();
    ctx.update_app_config(|app| app.mesh.enabled = true);
    ctx.app.mesh.install(runtime.clone()).unwrap();

    stub.trust(&runtime.current_destination_hash(), runtime.fingerprint());
    stub.announce(Some("Stub")).await;
    let to = stub.destination_hex();
    let peers = runtime.peers();
    stub.wait_to_be_filed(&peers, &to).await;
    runtime
        .trust()
        .trust_destination(
            ctx.app.mesh.as_ref(),
            &to,
            TrustOptions::default(),
            SystemTime::now(),
        )
        .unwrap();
    stub.wait_until_reachable(&runtime).await;

    let sent = handle_mesh_tool(&mut ctx, "mesh__send", &json!({"to": to, "message": "hi"}))
        .await
        .unwrap();
    assert_eq!(sent["status"], "sent", "{sent}");
    assert_eq!(sent["via"], "direct", "{sent}");
    assert_eq!(sent["to"], to);
    let seen = stub.seen();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(seen[0].kind, PeerKind::Message);
    assert_eq!(seen[0].content, "hi");
    assert_eq!(sent["id"], seen[0].id);

    let replied = handle_mesh_tool(
        &mut ctx,
        "mesh__send",
        &json!({"to": to, "message": "yes", "in_reply_to": "q1"}),
    )
    .await
    .unwrap();
    assert_eq!(replied["status"], "sent", "{replied}");
    assert_eq!(replied["kind"], "reply", "{replied}");
    let seen = stub.seen();
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert_eq!(seen[1].kind, PeerKind::Reply);
    assert_eq!(seen[1].in_reply_to.as_deref(), Some("q1"));

    let asked = handle_mesh_tool(
        &mut ctx,
        "mesh__ask",
        &json!({"to": to, "message": "when?"}),
    )
    .await
    .unwrap();
    assert_eq!(asked["status"], "asked", "{asked}");
    assert_eq!(asked["via"], "direct", "{asked}");
    let id = asked["id"].as_str().unwrap().to_string();
    assert_eq!(asked["next_action"], format!("mesh__collect --id {id}"));
    let seen = stub.seen();
    assert_eq!(seen.len(), 3, "{seen:?}");
    assert_eq!(seen[2].kind, PeerKind::Ask);
    assert_eq!(seen[2].id, id);
    let question = ctx
        .app
        .mesh
        .correlations()
        .get(&id)
        .expect("the ask opens a correlation");
    assert_eq!(question.record.peer_destination, to);
    assert_eq!(question.record.peer_identity, stub.identity_hex());
    ctx.app.mesh.deliver_peer(
        PeerMessage::fixture()
            .with_source_identity(stub.identity_hex())
            .with_source_destination(to.clone())
            .with_destination(runtime.current_destination_hash())
            .with_content("soon")
            .with_message_id("r1")
            .with_in_reply_to(Some(id.clone()))
            .with_kind(PeerKind::Reply),
    );
    let collected = handle_mesh_tool(
        &mut ctx,
        "mesh__collect",
        &json!({"id": id, "timeout_secs": 5}),
    )
    .await
    .unwrap();
    assert_eq!(collected["status"], "replied", "{collected}");
    assert_eq!(collected["from"], to);
    assert_eq!(
        collected["reply"]["text"],
        wrap_short(crate::mesh::request::short(&to), "soon")
    );
    assert!(ctx.app.mesh.correlations().get(&id).is_none());

    let pending = handle_mesh_tool(
        &mut ctx,
        "mesh__ask",
        &json!({"to": to, "message": "still there?", "wait": true, "timeout_secs": 1}),
    )
    .await
    .unwrap();
    assert_eq!(pending["status"], "pending", "{pending}");
    let waited_id = pending["id"].as_str().unwrap();
    assert_eq!(
        pending["next_action"],
        format!("mesh__collect --id {waited_id}")
    );
    assert_eq!(stub.seen().len(), 4);
    assert!(
        ctx.app.mesh.correlations().get(waited_id).is_some(),
        "an unanswered waited ask stays open"
    );

    let broadcast = handle_mesh_tool(
        &mut ctx,
        "mesh__broadcast",
        &json!({"message": "all hands"}),
    )
    .await
    .unwrap();
    assert_eq!(broadcast["status"], "sent", "{broadcast}");
    assert_eq!(broadcast["count"], 1, "{broadcast}");
    assert_eq!(broadcast["delivered"], 1, "{broadcast}");
    assert_eq!(broadcast["recipients"][0]["destination"], to);
    assert_eq!(broadcast["recipients"][0]["outcome"], "delivered");
    let seen = stub.seen();
    assert_eq!(seen.len(), 5, "{seen:?}");
    assert_eq!(seen[4].kind, PeerKind::Bulletin);

    let unheard = derived_sighting("rc-unheard", Some("Ghost"));
    let ghost = unheard.destination_hash.clone();
    peers.observe(unheard, SystemTime::now());
    runtime
        .trust()
        .trust_destination(
            ctx.app.mesh.as_ref(),
            &ghost,
            TrustOptions::default(),
            SystemTime::now(),
        )
        .unwrap();
    let unreachable = handle_mesh_tool(
        &mut ctx,
        "mesh__ask",
        &json!({"to": ghost, "message": "anyone?"}),
    )
    .await
    .unwrap();
    assert_eq!(unreachable["status"], "error", "{unreachable}");
    assert_eq!(unreachable["kind"], "unknown_destination", "{unreachable}");
    assert!(
        ctx.app
            .mesh
            .correlations()
            .list()
            .iter()
            .all(|correlation| correlation.record.peer_destination != ghost),
        "a failed ask abandons its correlation"
    );
    assert_eq!(stub.seen().len(), 5, "nothing reached the stub");

    assert!(ctx.app.mesh.stop().await.unwrap());
    stub.stop().await;
    started.relay_handle.abort();
}

// `state_updates::apply` merges only the keys an llm/agent node's
// `output_schema.properties` declares, so a bundled graph that relied on
// an undeclared model-emitted key reaching state would now break at
// runtime. Every key a graph consumes must have a declared writer, and a
// schema node's field list must not name a state key its schema omits.
#[test]
#[serial]
fn bundled_graph_output_schemas_declare_every_key_relied_on() {
    use crate::graph::types::{ConcurrencyCap, Node};
    use crate::graph::{GraphParser, NodeType};
    use fancy_regex::Regex;
    use std::collections::BTreeMap;

    fn idents(re: &Regex, text: &str) -> BTreeSet<String> {
        re.captures_iter(text)
            .flatten()
            .filter_map(|c| c.get(1).map(|m| m.as_str().to_string()))
            .collect()
    }

    fn state_updates_of(node: &Node) -> Option<&HashMap<String, String>> {
        match &node.node_type {
            NodeType::Llm(n) => n.state_updates.as_ref(),
            NodeType::Agent(n) => n.state_updates.as_ref(),
            NodeType::Rag(n) => n.state_updates.as_ref(),
            NodeType::Approval(n) => n.state_updates.as_ref(),
            NodeType::Input(n) => n.state_updates.as_ref(),
            NodeType::Script(n) => n.state_updates.as_ref(),
            NodeType::End(n) => n.state_updates.as_ref(),
            NodeType::Map(_) => None,
        }
    }

    fn templated_fields(node: &Node) -> Vec<&str> {
        let mut fields: Vec<&str> = match &node.node_type {
            NodeType::Llm(n) => {
                let mut v = vec![n.prompt.as_str()];
                v.extend(n.instructions.as_deref());
                v
            }
            NodeType::Agent(n) => {
                let mut v = vec![n.prompt.as_str()];
                v.extend(n.inputs.iter().flat_map(|m| m.values().map(String::as_str)));
                v
            }
            NodeType::Rag(n) => {
                let mut v: Vec<&str> = n.documents.iter().map(String::as_str).collect();
                v.extend(n.query.as_deref());
                v.extend(n.extractor_prompt.as_deref());
                v
            }
            NodeType::Approval(n) => vec![n.question.as_str()],
            NodeType::Input(n) => {
                let mut v = vec![n.question.as_str()];
                v.extend(n.default.as_deref());
                v
            }
            NodeType::End(n) => vec![n.output.as_str()],
            NodeType::Map(n) => {
                let mut v = vec![n.over.as_str()];
                if let Some(ConcurrencyCap::Template(t)) = &n.max_concurrency {
                    v.push(t);
                }
                v
            }
            NodeType::Script(_) => Vec::new(),
        };
        fields.extend(
            state_updates_of(node)
                .into_iter()
                .flat_map(|m| m.values().map(String::as_str)),
        );
        fields
    }

    fn schema_node_text(node: &Node) -> Option<(Option<&serde_json::Value>, String)> {
        match &node.node_type {
            NodeType::Llm(n) => Some((
                n.output_schema.as_ref(),
                format!("{}\n{}", n.instructions.as_deref().unwrap_or(""), n.prompt),
            )),
            NodeType::Agent(n) => Some((n.output_schema.as_ref(), n.prompt.clone())),
            _ => None,
        }
    }

    let template_root = Regex::new(r"\{\{\s*([A-Za-z_][A-Za-z0-9_]*)").unwrap();
    let script_read =
        Regex::new(r#"state(?:\.get\(|\[)\s*["']([A-Za-z_][A-Za-z0-9_]*)["']"#).unwrap();
    let script_dict_key = Regex::new(r#"["']([A-Za-z_][A-Za-z0-9_]*)["']\s*:"#).unwrap();
    let script_subscript_assign =
        Regex::new(r#"\[["']([A-Za-z_][A-Za-z0-9_]*)["']\]\s*=[^=]"#).unwrap();
    let backticked_field = Regex::new(r"(?m)^\s*-\s*`([a-z][a-z0-9_]*)`").unwrap();

    // Seeded by the engine rather than any graph author: the dispatcher's
    // reserved keys and the per-node scoped `output`/`choice`/`input`
    // bindings.
    let engine_seeded: Vec<&str> = crate::graph::RESERVED_STATE_KEYS
        .into_iter()
        .chain(["output", "choice", "input"])
        .collect();

    let _guard = HelperConfigDirGuard::new();
    Agent::install_builtin_agents(InstallMode::Skip, &ScriptedPrompter::refusing()).unwrap();

    let mut checked = Vec::new();
    for entry in std::fs::read_dir(paths::agents_data_dir()).unwrap() {
        let dir = entry.unwrap().path();
        let graph_path = dir.join("graph.yaml");
        if !graph_path.exists() {
            continue;
        }
        let name = dir.file_name().unwrap().to_string_lossy().to_string();
        let graph = GraphParser::new(&dir)
            .load_from_file(&graph_path)
            .unwrap_or_else(|e| panic!("graph.yaml for '{name}' failed to parse: {e}"));

        let mut scripts = String::new();
        if let Ok(entries) = std::fs::read_dir(dir.join("scripts")) {
            for script in entries.map(|e| e.unwrap().path()) {
                if script.extension().is_some_and(|ext| ext == "py") {
                    scripts.push_str(&read_to_string(&script).unwrap());
                    scripts.push('\n');
                }
            }
        }

        let mut writers: BTreeSet<String> = engine_seeded.iter().map(|k| k.to_string()).collect();
        writers.extend(graph.initial_state.keys().cloned());
        writers.extend(graph.variables.iter().map(|v| v.name.clone()));
        writers.extend(idents(&script_dict_key, &scripts));
        writers.extend(idents(&script_subscript_assign, &scripts));

        let mut consumed = idents(&script_read, &scripts);
        let mut declared: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
        for (id, node) in &graph.nodes {
            for field in templated_fields(node) {
                consumed.extend(idents(&template_root, field));
            }
            writers.extend(
                state_updates_of(node)
                    .into_iter()
                    .flat_map(|m| m.keys().cloned()),
            );
            if let NodeType::Map(m) = &node.node_type {
                writers.extend([
                    m.as_name.clone(),
                    m.output_key.clone(),
                    m.collect_into.clone(),
                ]);
            }
            if let Some((Some(schema), _)) = schema_node_text(node) {
                let properties = schema
                    .get("properties")
                    .and_then(serde_json::Value::as_object)
                    .unwrap_or_else(|| {
                        panic!(
                            "{name}/{id}: output_schema has no object `properties`, so the \
                                 engine would merge nothing from its output: {schema}"
                        )
                    });
                declared.insert(id, properties.keys().cloned().collect());
            }
        }
        let schema_keys: BTreeSet<&String> = declared.values().flatten().collect();

        let unwritten: Vec<&String> = consumed
            .iter()
            .filter(|k| !writers.contains(*k) && !schema_keys.contains(k))
            .collect();
        assert!(
            unwritten.is_empty(),
            "{name}: state keys consumed with no declared writer (initial_state, variable, \
                 state_updates target, map key, script-emitted key, or output_schema property): \
                 {unwritten:?}"
        );

        for (id, properties) in &declared {
            let (_, text) = schema_node_text(&graph.nodes[*id]).unwrap();
            let omitted: Vec<String> = idents(&backticked_field, &text)
                .into_iter()
                .filter(|k| {
                    (consumed.contains(k) || schema_keys.contains(&k))
                        && !properties.contains(k)
                        && !writers.contains(k)
                })
                .collect();
            assert!(
                omitted.is_empty(),
                "{name}/{id}: the node's field list names state keys its output_schema does \
                     not declare, so the engine would drop them when the model emits them: \
                     {omitted:?}"
            );
        }
        checked.push(name);
    }
    for expected in ["adversary", "review-gauntlet"] {
        assert!(
            checked.iter().any(|n| n == expected),
            "expected bundled graph agent '{expected}' to be checked; found {checked:?}"
        );
    }
}

/// An explicit `..` range is the caller's choice and must stay two-dot,
/// so main_only.txt legitimately appears in every lane's file list.
#[test]
fn review_scripts_pass_explicit_range_through_untouched() {
    if !cmd_available("python3") || !cmd_available("git") {
        eprintln!("skipping: python3 or git not available");
        return;
    }
    let repo = diverged_pr_repo();
    let project_dir = repo.to_string_lossy().to_string();
    let state = json!({"project_dir_in": project_dir, "diff_spec": "main..pr"});
    let adversary = run_adversary_script("diff_facts.py", &state);
    let reviewer = run_code_reviewer_script("facts.py", &state);
    let gauntlet = run_gauntlet_script("signals.py", &state);
    let _ = remove_dir_all(&repo);
    for (script, out) in [("facts.py", &reviewer), ("signals.py", &gauntlet)] {
        assert_eq!(
            changed_files(out),
            vec!["main_only.txt", "pr.txt"],
            "{script} must diff an explicit range exactly as given: {out}"
        );
    }
    assert!(
        adversary["diff_text"]
            .as_str()
            .is_some_and(|t| t.contains("a/main_only.txt")),
        "diff_facts.py must diff an explicit range exactly as given: {adversary}"
    );
    assert_eq!(
        adversary["diff_note"], "",
        "no normalization note for an explicit range: {adversary}"
    );
    assert_eq!(
        reviewer["resolved_diff_spec"], "main..pr",
        "the explicit range must flow downstream unchanged: {reviewer}"
    );
    assert!(
        reviewer.get("facts_note").is_none(),
        "no normalization note for an explicit range: {reviewer}"
    );
}

#[test]
fn adversary_verdict_pipeline_fault_forces_diverges() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let state = json!({
        "pipeline_faults": ["PIPELINE-FAULT: parse failed — cannot review: LLM node failed: boom"],
        "crit_verdicts": [
            {"id": "c1", "text": "does X", "status": "MET",
             "evidence": "src/x.rs:1 + test src/x.rs:99", "complaint": ""},
            {"id": "c2", "text": "does Y", "status": "UNMET",
             "evidence": "", "complaint": "nothing in the diff does Y"}
        ],
        "extra_complaints": [],
        "observations": "",
        "exec_results": ""
    });
    let out = run_adversary_script("verdict.py", &state);
    let report = out["adv_report"].as_str().unwrap();
    assert!(
        report.starts_with("ADVERSARIAL_REVIEW: DIVERGES"),
        "a pipeline fault must force DIVERGES: {report}"
    );
    assert!(
        report.contains("1. PIPELINE-FAULT: parse failed — cannot review"),
        "the fault must be complaint #1: {report}"
    );
    assert!(
        report.contains("2. Acceptance criterion \"does Y\""),
        "per-criterion results must still be reported after the fault: {report}"
    );
    assert!(
        report.contains("Verification runs:"),
        "the report must carry the Verification runs section: {report}"
    );
}

#[test]
fn adversary_verdict_invalid_declaration_fault_forces_diverges() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    const FAULT: &str = "PIPELINE-FAULT: verification_commands declaration invalid — \
                             expected a JSON array of strings, got dict";
    let state = json!({
        "pipeline_faults": [FAULT],
        "crit_verdicts": [
            {"id": "c1", "text": "tests pass", "status": "MET",
             "evidence": "src/x.rs:1 + test src/x.rs:99", "complaint": ""}
        ],
        "extra_complaints": [],
        "observations": "",
        "exec_results": FAULT
    });
    let out = run_adversary_script("verdict.py", &state);
    let report = out["adv_report"].as_str().unwrap();
    assert!(
        report.starts_with("ADVERSARIAL_REVIEW: DIVERGES"),
        "an invalid declaration must force DIVERGES even with every criterion MET: {report}"
    );
    assert!(
        report.contains(&format!("1. {FAULT}")),
        "the declaration fault must be complaint #1: {report}"
    );
}

#[test]
fn adversary_verdict_holistic_failure_is_a_pipeline_fault() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let state = json!({
        "pipeline_faults": [],
        "crit_verdicts": [
            {"id": "c1", "text": "does X", "status": "MET",
             "evidence": "src/x.rs:1 + test src/x.rs:99", "complaint": ""}
        ],
        "extra_complaints": [],
        "observations": "",
        "holistic_failure": "LLM node failed: provider exploded",
        "exec_results": ""
    });
    let out = run_adversary_script("verdict.py", &state);
    let report = out["adv_report"].as_str().unwrap();
    assert!(
        report.starts_with("ADVERSARIAL_REVIEW: DIVERGES"),
        "a holistic-pass failure must force DIVERGES: {report}"
    );
    assert!(
        report.contains(
            "PIPELINE-FAULT: holistic pass failed — criterion verdicts stand \
                 but cross-cutting hunt did not run"
        ),
        "the holistic failure must become a PIPELINE-FAULT complaint: {report}"
    );
}

#[test]
fn adversary_verdict_conforms_is_unaffected_without_faults() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    // holistic_failure carries the rendered SUCCESS output here — it must
    // not be mistaken for a failure, and a recorded green run must render
    // as [PASS] in the Verification runs section.
    let state = json!({
        "pipeline_faults": [],
        "crit_verdicts": [
            {"id": "c1", "text": "does X", "status": "MET",
             "evidence": "src/x.rs:1 + test src/x.rs:99", "complaint": ""}
        ],
        "extra_complaints": [],
        "observations": "",
        "holistic_failure": "{\"extra_complaints\": [], \"observations\": \"\"}",
        "exec_results": [{"cmd": "cargo test --all", "exit": 0, "duration_s": 42.0, "tail": "ok"}]
    });
    let out = run_adversary_script("verdict.py", &state);
    let report = out["adv_report"].as_str().unwrap();
    assert!(
        report.starts_with("ADVERSARIAL_REVIEW: CONFORMS\nCriteria: 1/1 met"),
        "non-degraded all-MET semantics must be unchanged: {report}"
    );
    assert!(
        report.contains("Verification runs:") && report.contains("- [PASS] `cargo test --all`"),
        "a recorded green run must render as PASS evidence: {report}"
    );
}

#[test]
fn adversary_run_checks_records_green_and_failing_runs() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let state = json!({"verification_commands": ["echo ok", "false"]});
    let out = run_adversary_script("run_checks.py", &state);
    let results = out["exec_results"].as_array().unwrap();
    assert_eq!(
        results.len(),
        2,
        "one record per declared command: {results:?}"
    );
    assert_eq!(results[0]["cmd"], "echo ok");
    assert_eq!(results[0]["exit"], 0, "green command must record exit 0");
    assert!(
        results[0]["tail"].as_str().unwrap().contains("ok"),
        "the output tail must be recorded: {results:?}"
    );
    assert!(results[0]["duration_s"].is_number());
    assert_ne!(
        results[1]["exit"], 0,
        "failing command must record its nonzero exit: {results:?}"
    );
}

// Graph variables land in state as strings, so the gauntlet's `inputs:`
// passthrough and `--agent-variable` both deliver a JSON-encoded list.
#[test]
fn adversary_run_checks_accepts_json_string_declaration() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let state = json!({"verification_commands": "[\"echo ok\", \"false\"]"});
    let out = run_adversary_script("run_checks.py", &state);
    let results = out["exec_results"].as_array().unwrap();
    assert_eq!(
        results.len(),
        2,
        "one record per declared command: {results:?}"
    );
    assert_eq!(results[0]["cmd"], "echo ok");
    assert_eq!(results[0]["exit"], 0, "green command must record exit 0");
    assert!(
        results[0]["tail"].as_str().unwrap().contains("ok"),
        "the output tail must be recorded: {results:?}"
    );
    assert!(results[0]["duration_s"].is_number());
    assert_ne!(
        results[1]["exit"], 0,
        "failing command must record its nonzero exit: {results:?}"
    );
}

#[test]
fn adversary_run_checks_empty_declarations_mean_none_declared() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    for state in [
        json!({"verification_commands": "[]"}),
        json!({"verification_commands": []}),
        json!({"verification_commands": null}),
        json!({}),
    ] {
        let out = run_adversary_script("run_checks.py", &state);
        let marker = out["exec_results"].as_str().unwrap();
        assert!(
            marker.starts_with("none declared"),
            "{state} must degrade to the 'none declared' marker: {marker}"
        );
        assert!(
            marker.contains("verification_commands variable"),
            "the marker must point at the variable, not the prompt: {marker}"
        );
        assert!(
            out.get("pipeline_faults").is_none(),
            "an empty declaration is not a fault: {out}"
        );
    }
}

#[test]
fn adversary_run_checks_invalid_declaration_fails_closed_without_executing() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    const FAULT: &str = "PIPELINE-FAULT: verification_commands declaration invalid";
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let pwned = env::temp_dir().join(format!("coyote-adversary-run-checks-pwned-{unique}"));
    let touch = format!("touch {}", pwned.display());
    for declared in [
        json!("not json"),
        json!("{\"a\":1}"),
        json!([1, 2]),
        json!("   "),
        json!([touch, 42]),
        json!(format!("[\"{touch}\", 42]")),
    ] {
        let state = json!({
            "verification_commands": declared,
            "pipeline_faults": ["PIPELINE-FAULT: earlier"],
        });
        let out = run_adversary_script("run_checks.py", &state);
        let marker = out["exec_results"].as_str().unwrap();
        assert!(
            marker.starts_with(FAULT),
            "{declared} must be an explicit declaration fault, not the soft \
                 ENVIRONMENT marker: {marker}"
        );
        let faults = out["pipeline_faults"].as_array().unwrap();
        assert_eq!(faults.len(), 2, "{declared}: {faults:?}");
        assert_eq!(faults[0], "PIPELINE-FAULT: earlier");
        assert_eq!(faults[1], marker, "{declared}: {faults:?}");
    }
    assert!(
        !pwned.exists(),
        "an invalid declaration must execute nothing, even its string items"
    );

    // A non-list prior `pipeline_faults` is never iterated character by
    // character; only the new marker is recorded.
    let out = run_adversary_script(
        "run_checks.py",
        &json!({"verification_commands": "not json", "pipeline_faults": "oops"}),
    );
    let marker = out["exec_results"].as_str().unwrap();
    assert!(marker.starts_with(FAULT), "{marker}");
    assert_eq!(
        out["pipeline_faults"],
        json!([marker]),
        "a string-valued prior pipeline_faults must not be spread into characters"
    );
}

#[test]
fn adversary_run_checks_ignores_commands_in_prompt_prose() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let pwned = env::temp_dir().join(format!("coyote-adversary-run-checks-prose-{unique}"));
    let state = json!({
        "initial_prompt": format!("## VERIFICATION\n- touch {}\n", pwned.display()),
        "verification_commands": "[]",
    });
    let out = run_adversary_script("run_checks.py", &state);
    let marker = out["exec_results"].as_str().unwrap();
    assert!(
        marker.starts_with("none declared"),
        "commands in the prompt must not be picked up: {marker}"
    );
    assert!(
        !pwned.exists(),
        "nothing from the prompt prose may reach the runner's shell"
    );
}

#[test]
fn adversary_run_checks_scrubs_graph_state_from_verification_commands() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let state_file =
        env::temp_dir().join(format!("coyote-adversary-run-checks-state-{unique}.json"));
    // python3 probe rather than `echo "${VAR:-UNSET}"`: run_checks.py uses
    // shell=True, which is cmd.exe on the Windows CI leg.
    let state = json!({
        "verification_commands": [
            "python3 -c \"import os; print('file=' + os.environ.get('GRAPH_STATE_FILE', 'UNSET') + ' inline=' + os.environ.get('GRAPH_STATE', 'UNSET'))\""
        ]
    });
    write(&state_file, state.to_string()).unwrap();

    // The script itself must load from GRAPH_STATE_FILE (the envs are
    // applied after the helper's env_remove), so an inline dummy state
    // proves the file-preferred path is the one exercised.
    let out = run_adversary_script_env(
        "run_checks.py",
        &json!({}),
        &[("GRAPH_STATE_FILE", state_file.to_str().unwrap())],
    );
    let _ = std::fs::remove_file(&state_file);

    let results = out["exec_results"].as_array().unwrap();
    assert_eq!(
        results.len(),
        1,
        "state must come from the file: {results:?}"
    );
    assert_eq!(results[0]["exit"], 0, "{results:?}");
    assert!(
        results[0]["tail"]
            .as_str()
            .unwrap()
            .contains("file=UNSET inline=UNSET"),
        "verification command must not inherit GRAPH_STATE*: {results:?}"
    );
}

#[test]
fn adversary_run_checks_runner_error_degrades_to_environment_marker() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    // A dead project_dir makes every spawn raise — the outer except must
    // still exit 0 (asserted inside the helper) and degrade the whole run
    // to the ENVIRONMENT marker instead of failing the node.
    let state = json!({
        "verification_commands": ["echo hi"],
        "project_dir": "/nonexistent/xyz"
    });
    let out = run_adversary_script("run_checks.py", &state);
    let marker = out["exec_results"].as_str().unwrap();
    assert!(
        marker.starts_with("ENVIRONMENT"),
        "a runner error must degrade to an ENVIRONMENT marker: {marker}"
    );
}

#[test]
fn adversary_run_checks_deadline_skips_remaining_commands() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    // Deadline seam: a 1s total budget. The hung first command must be cut
    // off at min(per-command, remaining)≈1s and recorded as a timeout; the
    // second must be recorded as skipped — the in-script handling stays
    // authoritative instead of the NODE timeout killing the script from
    // outside (which would bypass the ENVIRONMENT degradation entirely).
    let state = json!({"verification_commands": [
        r#"python3 -c "import time; time.sleep(5)""#,
        "echo never"
    ]});
    let out = run_adversary_script_env(
        "run_checks.py",
        &state,
        &[("ADVERSARY_RUN_CHECKS_DEADLINE_SECS", "1")],
    );
    let results = out["exec_results"].as_array().unwrap();
    assert_eq!(
        results.len(),
        2,
        "every declared command gets a record: {results:?}"
    );
    assert_eq!(
        results[0]["exit"], -1,
        "a command outliving its budget must record a timeout: {results:?}"
    );
    assert!(
        results[0]["tail"].as_str().unwrap().contains("TIMEOUT"),
        "the timeout must be named in the tail: {results:?}"
    );
    assert_eq!(
        results[1]["skipped"], "deadline",
        "commands past the deadline must be recorded as skipped: {results:?}"
    );
}

#[test]
fn adversary_run_checks_tolerates_non_utf8_output() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let state = json!({"verification_commands": [
        r#"python3 -c "import sys; sys.stdout.buffer.write(b'ok \xff\xfe bytes\n')""#
    ]});
    let out = run_adversary_script("run_checks.py", &state);
    let results = out["exec_results"].as_array().unwrap_or_else(|| {
        panic!("invalid UTF-8 output must not collapse the record to a marker: {out}")
    });
    assert_eq!(
        results[0]["exit"], 0,
        "the command itself succeeded: {results:?}"
    );
    let tail = results[0]["tail"].as_str().unwrap();
    assert!(
        tail.contains("ok") && tail.contains("bytes"),
        "decodable parts of the output must survive with replacement: {results:?}"
    );
}

#[test]
#[cfg(unix)]
fn adversary_run_checks_timeout_kills_the_whole_process_group() {
    if !cmd_available("python3") || !cmd_available("sh") {
        eprintln!("skipping: python3 or sh not available");
        return;
    }
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let tmp = env::temp_dir().join(format!(
        "coyote-adversary-run-checks-pgroup-{}-{unique}",
        std::process::id()
    ));
    create_dir_all(&tmp).unwrap();
    let pid_file = tmp.join("grandchild.pid");

    // run_one() starts each command in its own session and SIGKILLs the
    // process group on timeout. A plain p.kill() would only take the
    // shell, leaving a backgrounded `sleep 30` holding the stdout pipe —
    // and, in the real graph, a leaked cargo/pytest tree.
    let cmd = format!("sleep 30 & echo $! > {}; wait", pid_file.display());
    let state = json!({"verification_commands": [cmd]});
    let out = run_adversary_script_env(
        "run_checks.py",
        &state,
        &[("ADVERSARY_RUN_CHECKS_DEADLINE_SECS", "1")],
    );
    let results = out["exec_results"].as_array().unwrap();
    assert_eq!(
        results[0]["exit"], -1,
        "the hung shell must record a timeout: {results:?}"
    );
    assert!(
        results[0]["tail"].as_str().unwrap().contains("TIMEOUT"),
        "the timeout must be named in the tail: {results:?}"
    );

    let mut pid = String::new();
    for _ in 0..20 {
        pid = read_to_string(&pid_file)
            .unwrap_or_default()
            .trim()
            .to_string();
        if !pid.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = remove_dir_all(&tmp);
    assert!(
        !pid.is_empty(),
        "the shell must have recorded its grandchild pid at {}",
        pid_file.display()
    );

    // `kill -0` also succeeds on zombies, and in sandboxed environments
    // orphaned zombies may never get reaped — a Z state counts as dead.
    let alive = |pid: &str| {
        let out = Command::new("ps")
            .args(["-o", "stat=", "-p", pid])
            .output()
            .unwrap();
        out.status.success()
            && !String::from_utf8_lossy(&out.stdout)
                .trim_start()
                .starts_with('Z')
    };
    let mut polls = 0;
    let mut still_alive = alive(&pid);
    while still_alive && polls < 40 {
        std::thread::sleep(Duration::from_millis(50));
        polls += 1;
        still_alive = alive(&pid);
    }
    assert!(
        !still_alive,
        "grandchild {pid} must die with the process group, still alive after {polls} polls: {results:?}"
    );
}

#[test]
#[cfg(unix)]
fn adversary_run_checks_timeout_drain_is_bounded_by_session_escaped_grandchild() {
    if !cmd_available("python3") || !cmd_available("sh") {
        eprintln!("skipping: python3 or sh not available");
        return;
    }
    // The grandchild starts its own session, so the SIGKILL of the
    // command's process group misses it — but it inherited the stdout
    // pipe, so an unbounded post-kill drain would block until it exits
    // (~40s). DRAIN_TIMEOUT_SECS (10) must cap that. The orphaned `sleep
    // 40` exits on its own.
    let cmd = "python3 -c \"import subprocess,time; \
                   subprocess.Popen(['sleep','40'], start_new_session=True); time.sleep(60)\"";
    let state = json!({"verification_commands": [cmd]});
    let started = Instant::now();
    let out = run_adversary_script_env(
        "run_checks.py",
        &state,
        &[("ADVERSARY_RUN_CHECKS_DEADLINE_SECS", "1")],
    );
    let elapsed = started.elapsed();
    let results = out["exec_results"].as_array().unwrap();
    assert_eq!(
        results[0]["exit"], -1,
        "the hung command must record a timeout: {results:?}"
    );
    assert!(
        elapsed < Duration::from_secs(30),
        "the post-kill drain must be bounded by DRAIN_TIMEOUT_SECS, took {elapsed:?}: {results:?}"
    );
}

/// ADVERSARY_STACK_LOCK_PATH must relocate the review-stack flock:
/// without it, every concurrent run_checks.py (parallel tests, or a real
/// review on the same machine) contends on the one system-wide lock path
/// and the losers' retry loop burns the total deadline budget.
#[test]
#[cfg(unix)]
fn adversary_run_checks_stack_lock_path_is_env_overridable() {
    if !cmd_available("python3") || !cmd_available("sh") {
        eprintln!("skipping: python3 or sh not available");
        return;
    }
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let tmp = env::temp_dir().join(format!(
        "coyote-adversary-run-checks-lockpath-{}-{unique}",
        std::process::id()
    ));
    create_dir_all(&tmp).unwrap();
    // A not-yet-existing subdir pins the makedirs-on-override behavior.
    let lock_path = tmp.join("override").join("stack.lock");
    let lock_env = lock_path.to_str().unwrap();
    let state = json!({"verification_commands": ["true"]});

    // Two sequential runs with the same override: the lock fd is held
    // only for the process lifetime, so the second run must acquire
    // immediately — and both use the OVERRIDDEN location.
    for run in 0..2 {
        let out = run_adversary_script_env(
            "run_checks.py",
            &state,
            &[("ADVERSARY_STACK_LOCK_PATH", lock_env)],
        );
        assert_eq!(
            out["exec_results"][0]["exit"], 0,
            "run {run}: the declared command must run to completion: {out}"
        );
        assert!(
            lock_path.exists(),
            "run {run}: the stack lock must be taken at the overridden path {}",
            lock_path.display()
        );
    }

    // No declared commands → the lock is skipped entirely: a fresh
    // override path must never be created.
    let skipped = tmp.join("skipped.lock");
    let _ = run_adversary_script_env(
        "run_checks.py",
        &json!({}),
        &[("ADVERSARY_STACK_LOCK_PATH", skipped.to_str().unwrap())],
    );
    assert!(
        !skipped.exists(),
        "with no declared commands the lock must be skipped, but {} was created",
        skipped.display()
    );
    let _ = remove_dir_all(&tmp);
}

#[test]
fn adversary_check_criterion_prompt_cites_exec_results() {
    use crate::graph::{GraphParser, NodeType};
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/agents/adversary");
    let graph = GraphParser::new(&dir)
        .load_from_file(dir.join("graph.yaml"))
        .expect("adversary graph.yaml must parse");
    let node = graph
        .nodes
        .get("check_criterion")
        .expect("adversary graph must have a check_criterion node");
    let NodeType::Llm(llm) = &node.node_type else {
        panic!("check_criterion must be an llm node");
    };
    assert!(
        llm.prompt.contains("{{exec_results}}"),
        "check_criterion's prompt must cite the recorded verification runs: {}",
        llm.prompt
    );
}

#[test]
fn adversary_verdict_renders_skipped_runs() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let state = json!({
        "pipeline_faults": [],
        "crit_verdicts": [
            {"id": "c1", "text": "does X", "status": "MET",
             "evidence": "src/x.rs:1 + test src/x.rs:99", "complaint": ""}
        ],
        "extra_complaints": [],
        "observations": "",
        "exec_results": [{"cmd": "cargo test --all", "skipped": "deadline"}]
    });
    let out = run_adversary_script("verdict.py", &state);
    let report = out["adv_report"].as_str().unwrap();
    assert!(
        report.contains("- [SKIPPED] `cargo test --all`"),
        "a skipped record must render as SKIPPED: {report}"
    );
    assert!(
        !report.contains("[FAIL] `cargo test --all`"),
        "a skipped record must not render as FAIL: {report}"
    );
}

#[test]
fn adversary_verdict_green_runs_keep_conforms() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let state = json!({
        "pipeline_faults": [],
        "crit_verdicts": [
            {"id": "c1", "text": "does X", "status": "MET",
             "evidence": "src/x.rs:1 + test src/x.rs:99", "complaint": ""}
        ],
        "extra_complaints": [],
        "observations": "",
        "exec_results": [{"cmd": "cargo test", "exit": 0, "duration_s": 1.0, "tail": "ok"}]
    });
    let out = run_adversary_script("verdict.py", &state);
    let report = out["adv_report"].as_str().unwrap();
    assert!(
        report.starts_with("ADVERSARIAL_REVIEW: CONFORMS"),
        "an all-green run record must not block CONFORMS: {report}"
    );
}

#[test]
fn adversary_verdict_red_run_forces_diverges() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    // A criterion judged MET cannot outrank a recorded failing run of a
    // declared command — the verdict is fail-closed on exec_results.
    let mut state = json!({
        "pipeline_faults": [],
        "crit_verdicts": [
            {"id": "c1", "text": "does X", "status": "MET",
             "evidence": "src/x.rs:1 + test src/x.rs:99", "complaint": ""}
        ],
        "extra_complaints": [],
        "observations": "",
        "exec_results": [{"cmd": "cargo test", "exit": 101, "duration_s": 1.0, "tail": "FAILED"}]
    });
    let out = run_adversary_script("verdict.py", &state);
    let report = out["adv_report"].as_str().unwrap();
    assert!(
        report.starts_with("ADVERSARIAL_REVIEW: DIVERGES"),
        "a recorded red run must force DIVERGES: {report}"
    );
    assert!(
        report.contains("1. Verification run `cargo test` — exit 101"),
        "the red run must be a numbered complaint naming the command: {report}"
    );
    assert!(
        report.contains("Criteria: 1/1 met, 0 partial, 0 unmet/diverged — 1 red verification run(s) (fail-closed)."),
        "a reds-only DIVERGES header must count the red runs: {report}"
    );

    state["exec_results"] = json!([{"cmd": "cargo clippy", "skipped": "deadline"}]);
    let out = run_adversary_script("verdict.py", &state);
    let report = out["adv_report"].as_str().unwrap();
    assert!(
        report.starts_with("ADVERSARIAL_REVIEW: DIVERGES"),
        "a skipped (unproven) run must force DIVERGES: {report}"
    );
    assert!(
        report.contains("1. Verification run `cargo clippy` — never ran"),
        "the skipped run must be a numbered complaint naming the command: {report}"
    );
}

#[test]
fn adversary_verdict_none_declared_marker_is_not_red() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let state = json!({
        "pipeline_faults": [],
        "crit_verdicts": [
            {"id": "c1", "text": "does X", "status": "MET",
             "evidence": "src/x.rs:1 + test src/x.rs:99", "complaint": ""}
        ],
        "extra_complaints": [],
        "observations": "",
        "exec_results": "none declared — the caller supplied no verification_commands; criteria relying on tests are unproven"
    });
    let out = run_adversary_script("verdict.py", &state);
    let report = out["adv_report"].as_str().unwrap();
    assert!(
        report.starts_with("ADVERSARIAL_REVIEW: CONFORMS"),
        "the none-declared marker must not block CONFORMS: {report}"
    );
    assert!(
        !report.contains("Verification run `"),
        "the none-declared marker must not yield a run complaint: {report}"
    );
}

#[test]
fn adversary_verdict_environment_marker_with_declared_commands_blocks() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    // Commands were declared and the runner died before running them:
    // the criteria are unproven, and an all-MET set of criterion
    // judgments must not turn that into CONFORMS.
    let state = json!({
        "pipeline_faults": [],
        "verification_commands": ["cargo test"],
        "crit_verdicts": [
            {"id": "c1", "text": "does X", "status": "MET",
             "evidence": "src/x.rs:1 + test src/x.rs:99", "complaint": ""}
        ],
        "extra_complaints": [],
        "observations": "",
        "exec_results": "ENVIRONMENT: verification runner error: x — the declared commands could not be executed"
    });
    let out = run_adversary_script("verdict.py", &state);
    let report = out["adv_report"].as_str().unwrap();
    assert!(
        report.starts_with("ADVERSARIAL_REVIEW: DIVERGES"),
        "an ENVIRONMENT marker with declared commands must block CONFORMS: {report}"
    );
    assert!(
        report.contains("1. Verification runner error"),
        "the runner error must be a numbered complaint: {report}"
    );
    assert!(
        report.contains("0 unmet/diverged — 1 red verification run(s) (fail-closed)."),
        "the header must count the runner error as a red run: {report}"
    );
}

#[test]
fn adversary_verdict_environment_marker_without_declaration_is_not_red() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let state = json!({
        "pipeline_faults": [],
        "verification_commands": "[]",
        "crit_verdicts": [
            {"id": "c1", "text": "does X", "status": "MET",
             "evidence": "src/x.rs:1 + test src/x.rs:99", "complaint": ""}
        ],
        "extra_complaints": [],
        "observations": "",
        "exec_results": "ENVIRONMENT: verification runner error: x — the declared commands could not be executed"
    });
    let out = run_adversary_script("verdict.py", &state);
    let report = out["adv_report"].as_str().unwrap();
    assert!(
        report.starts_with("ADVERSARIAL_REVIEW: CONFORMS"),
        "with nothing declared the ENVIRONMENT marker is doctrine-PARTIAL, not a red run: {report}"
    );
    assert!(
        !report.contains("Verification runner error"),
        "the ENVIRONMENT marker must not yield a run complaint: {report}"
    );
}

#[test]
fn adversary_verdict_timeout_run_named_as_timeout() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let state = json!({
        "pipeline_faults": [],
        "crit_verdicts": [
            {"id": "c1", "text": "does X", "status": "MET",
             "evidence": "src/x.rs:1 + test src/x.rs:99", "complaint": ""}
        ],
        "extra_complaints": [],
        "observations": "",
        "exec_results": [{"cmd": "cargo test", "exit": -1, "duration_s": 900.0, "tail": "TIMEOUT after 900s"}]
    });
    let out = run_adversary_script("verdict.py", &state);
    let report = out["adv_report"].as_str().unwrap();
    assert!(
        report.starts_with("ADVERSARIAL_REVIEW: DIVERGES"),
        "a timed-out run must force DIVERGES: {report}"
    );
    assert!(
        report.contains("1. Verification run `cargo test` — TIMEOUT (exit -1)"),
        "the -1 sentinel must be named as a TIMEOUT, not a bare exit code: {report}"
    );
}

#[test]
fn adversary_verdict_red_runs_number_after_faults_and_criteria() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let state = json!({
        "pipeline_faults": ["PIPELINE-FAULT: x"],
        "crit_verdicts": [
            {"id": "c1", "text": "does X", "status": "UNMET",
             "evidence": "", "complaint": "no impl found"}
        ],
        "extra_complaints": [],
        "observations": "",
        "exec_results": [{"cmd": "cargo test", "exit": 101, "duration_s": 1.0, "tail": "FAILED"}]
    });
    let out = run_adversary_script("verdict.py", &state);
    let report = out["adv_report"].as_str().unwrap();
    let fault = report
        .find("1. PIPELINE-FAULT")
        .expect("the pipeline fault must be complaint 1");
    let criterion = report
        .find("2. Acceptance criterion")
        .expect("the unmet criterion must be complaint 2");
    let red = report
        .find("3. Verification run")
        .expect("the red run must be complaint 3");
    assert!(
        fault < criterion && criterion < red,
        "complaints must be ordered fault, criterion, red run: {report}"
    );
}

#[test]
fn adversary_verdict_no_criteria_still_lists_red_runs() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let state = json!({
        "pipeline_faults": [],
        "crit_verdicts": [],
        "extra_complaints": [],
        "observations": "",
        "exec_results": [{"cmd": "cargo test", "exit": 101, "duration_s": 1.0, "tail": "FAILED"}]
    });
    let out = run_adversary_script("verdict.py", &state);
    let report = out["adv_report"].as_str().unwrap();
    assert!(
        report.starts_with("ADVERSARIAL_REVIEW: DIVERGES"),
        "no criteria must fail closed: {report}"
    );
    assert!(
        report.contains("Criteria: none provided."),
        "the no-criteria header must be kept: {report}"
    );
    assert!(
        report.contains("2. Verification run `cargo test`"),
        "the red run must be numbered after the no-criteria complaint: {report}"
    );
}

#[test]
fn adversary_verdict_environment_marker_with_string_declaration_blocks() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    // Production path: graph variables land in state as strings, so the
    // declaration is a JSON-encoded list, not a list.
    let mut state = json!({
        "pipeline_faults": [],
        "verification_commands": "[\"cargo test\"]",
        "crit_verdicts": [
            {"id": "c1", "text": "does X", "status": "MET",
             "evidence": "src/x.rs:1 + test src/x.rs:99", "complaint": ""}
        ],
        "extra_complaints": [],
        "observations": "",
        "exec_results": "ENVIRONMENT: verification runner error: x — the declared commands could not be executed"
    });
    let out = run_adversary_script("verdict.py", &state);
    let report = out["adv_report"].as_str().unwrap();
    assert!(
        report.starts_with("ADVERSARIAL_REVIEW: DIVERGES"),
        "a JSON-string declaration must count as declared: {report}"
    );
    assert!(
        report.contains("1. Verification runner error"),
        "the runner error must be a numbered complaint: {report}"
    );

    state["verification_commands"] = json!("[\"  \"]");
    let out = run_adversary_script("verdict.py", &state);
    let report = out["adv_report"].as_str().unwrap();
    assert!(
        report.starts_with("ADVERSARIAL_REVIEW: CONFORMS"),
        "blank items are not a declaration, so the ENVIRONMENT marker is not a red run: {report}"
    );
}

#[test]
fn adversary_verdict_died_and_red_header_has_single_period() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let state = json!({
        "pipeline_faults": [],
        "crit_verdicts": [
            {"id": "c1", "text": "does X", "status": "UNMET",
             "evidence": "PIPELINE-FAULT: criterion x", "complaint": ""}
        ],
        "extra_complaints": [],
        "observations": "",
        "exec_results": [{"cmd": "cargo test", "exit": 101, "duration_s": 1.0, "tail": "FAILED"}]
    });
    let out = run_adversary_script("verdict.py", &state);
    let report = out["adv_report"].as_str().unwrap();
    assert!(
        report.contains("died (fail-closed) — 1 red verification run(s) (fail-closed)."),
        "both header notes must be joined with a single em dash: {report}"
    );
    assert!(
        !report.contains(".."),
        "the header must end with exactly one period: {report}"
    );
}

#[test]
fn adversary_criterion_fault_happy_path() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let state = json!({
        "criterion": {"id": "c7", "text": "the spec"},
        "crit_verdict": "LLM node failed: LLM call failed: llm node hit max_iterations (10) before LLM concluded"
    });
    let out = run_adversary_script("criterion_fault.py", &state);
    let v = &out["crit_verdict"];
    assert_eq!(v["status"], "UNMET", "a dead check must fail closed: {out}");
    assert_eq!(
        v["id"], "c7",
        "id must be stamped from the criterion: {out}"
    );
    assert_eq!(v["text"], "the spec");
    assert!(
        v["evidence"]
            .as_str()
            .unwrap()
            .starts_with("PIPELINE-FAULT: criterion check failed — LLM node failed:"),
        "evidence must carry the fault marker and the captured chain: {out}"
    );
    assert!(
        v["complaint"].as_str().unwrap().contains("DIED"),
        "the complaint must say the check died rather than judged: {out}"
    );
}

#[test]
fn adversary_verdict_renders_died_criterion_and_never_conforms() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let state = json!({
        "pipeline_faults": [],
        "crit_verdicts": [
            {"id": "c1", "text": "does X", "status": "MET",
             "evidence": "src/x.rs:1 + test src/x.rs:99", "complaint": ""},
            {"id": "c2", "text": "does Y", "status": "UNMET",
             "evidence": "PIPELINE-FAULT: criterion check failed — LLM node failed: boom",
             "complaint": "criterion check DIED (pipeline fault) — LLM node failed: boom; the criterion was NOT verified and is treated as unmet (fail-closed)"}
        ],
        "extra_complaints": [],
        "observations": "",
        "exec_results": []
    });
    let out = run_adversary_script("verdict.py", &state);
    let report = out["adv_report"].as_str().unwrap();
    assert!(
        report.starts_with("ADVERSARIAL_REVIEW: DIVERGES"),
        "a died criterion must never conform: {report}"
    );
    assert!(
        report.contains("Criteria: 1/2 met, 0 partial, 1 unmet/diverged — degraded run: 1 criterion check(s) died (fail-closed)."),
        "the died criterion counts as unmet and the header flags the degraded run: {report}"
    );
    assert!(
        report
            .contains("Acceptance criterion \"does Y\" — criterion check DIED (pipeline fault) — "),
        "a died criterion must render as died rather than judged: {report}"
    );
    assert!(
        !report.contains("— Unmet —"),
        "a died criterion must not render as a judged Unmet: {report}"
    );
    assert_eq!(
        report
            .matches("criterion check DIED (pipeline fault)")
            .count(),
        1,
        "the died marker must not be doubled: {report}"
    );
}

#[test]
fn adversary_verdict_met_with_fault_evidence_never_conforms() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let state = json!({
        "pipeline_faults": [],
        "crit_verdicts": [
            {"id": "c1", "text": "does X", "status": "MET",
             "evidence": "src/x.rs:1 + test src/x.rs:99", "complaint": ""},
            {"id": "c2", "text": "does Y", "status": "MET",
             "evidence": "PIPELINE-FAULT: criterion check failed — LLM node failed: boom",
             "complaint": ""}
        ],
        "extra_complaints": [],
        "observations": "",
        "exec_results": []
    });
    let out = run_adversary_script("verdict.py", &state);
    let report = out["adv_report"].as_str().unwrap();
    assert!(
        report.starts_with("ADVERSARIAL_REVIEW: DIVERGES"),
        "a fault-marked verdict must never conform, whatever status it carries: {report}"
    );
    assert!(
        report.contains("Criteria: 1/2 met, 0 partial, 1 unmet/diverged — degraded run: 1 criterion check(s) died (fail-closed)."),
        "the fault-marked verdict counts as unmet, not met, and the header flags the degraded run: {report}"
    );
    let died_line = report
        .lines()
        .find(|l| l.contains("criterion check DIED (pipeline fault)"))
        .unwrap_or_else(|| panic!("a fault-marked verdict must render as died: {report}"));
    assert!(
        !died_line.ends_with("— "),
        "an empty complaint must not leave a dangling em-dash: {died_line:?}"
    );
    assert!(
        died_line.ends_with("criterion check DIED (pipeline fault)"),
        "with no complaint the died marker stands alone: {died_line:?}"
    );
    let met_section = report
        .split("Met criteria (evidence):")
        .nth(1)
        .expect("the genuine MET criterion produces an evidence appendix");
    assert!(
        !met_section.contains("does Y"),
        "the fault-marked verdict must not be listed as met: {report}"
    );
}

#[test]
fn adversary_verdict_quoted_marker_in_met_evidence_is_not_died() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    // Free-text evidence that merely quotes the marker (not the exact
    // prefix criterion_fault emits) is a genuine MET, not a died check.
    let state = json!({
        "pipeline_faults": [],
        "crit_verdicts": [
            {"id": "c1", "text": "renders the fault marker", "status": "MET",
             "evidence": "PIPELINE-FAULT: is emitted by criterion_fault.py per verdict.py:70",
             "complaint": ""}
        ],
        "extra_complaints": [],
        "observations": "",
        "exec_results": []
    });
    let out = run_adversary_script("verdict.py", &state);
    let report = out["adv_report"].as_str().unwrap();
    assert!(
        report.starts_with("ADVERSARIAL_REVIEW: CONFORMS"),
        "evidence quoting the marker must not be reclassified as died: {report}"
    );
    assert!(
        !report.contains("DIED"),
        "no died rendering for a genuine MET: {report}"
    );
}

#[test]
fn adversary_verdict_died_criterion_under_pipeline_fault_banner() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let state = json!({
        "pipeline_faults": ["PIPELINE-FAULT: parse failed — cannot review: LLM node failed: boom"],
        "crit_verdicts": [
            {"id": "c1", "text": "does X", "status": "MET",
             "evidence": "src/x.rs:1 + test src/x.rs:99", "complaint": ""},
            {"id": "c2", "text": "does Y", "status": "UNMET",
             "evidence": "PIPELINE-FAULT: criterion check failed — LLM node failed: boom",
             "complaint": "criterion check DIED (pipeline fault) — LLM node failed: boom; the criterion was NOT verified and is treated as unmet (fail-closed)"}
        ],
        "extra_complaints": [],
        "observations": "",
        "exec_results": []
    });
    let out = run_adversary_script("verdict.py", &state);
    let report = out["adv_report"].as_str().unwrap();
    assert!(
        report.starts_with("ADVERSARIAL_REVIEW: DIVERGES"),
        "a pipeline fault plus a died criterion must never conform: {report}"
    );
    assert!(
        report.contains("Criteria: 1/2 met, 0 partial, 1 unmet/diverged — degraded run: pipeline fault recorded (fail-closed)."),
        "the pipeline-fault banner takes precedence in the header: {report}"
    );
    assert!(
        report.contains("1. PIPELINE-FAULT: parse failed — cannot review: LLM node failed: boom"),
        "the pipeline fault is complaint #1: {report}"
    );
    assert!(
        report.contains(
            "2. Acceptance criterion \"does Y\" — criterion check DIED (pipeline fault) — "
        ),
        "the died criterion is complaint #2: {report}"
    );
    let met_section = report
        .split("Met criteria (evidence):")
        .nth(1)
        .expect("the genuine MET criterion produces an evidence appendix");
    assert!(
        !met_section.contains("does Y"),
        "the died criterion must not be listed as met: {report}"
    );
}

#[test]
fn adversary_verdict_prepends_died_marker_once_when_complaint_lacks_it() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let state = json!({
        "pipeline_faults": [],
        "crit_verdicts": [
            {"id": "c1", "text": "does Y", "status": "UNMET",
             "evidence": "PIPELINE-FAULT: criterion check failed — LLM node failed: boom",
             "complaint": "LLM node failed: boom"}
        ],
        "extra_complaints": [],
        "observations": "",
        "exec_results": []
    });
    let out = run_adversary_script("verdict.py", &state);
    let report = out["adv_report"].as_str().unwrap();
    assert!(
        report.contains(
            "1. Acceptance criterion \"does Y\" — criterion check DIED (pipeline fault) — LLM node failed: boom"
        ),
        "the died marker is prepended to a bare complaint: {report}"
    );
    assert_eq!(
        report
            .matches("criterion check DIED (pipeline fault)")
            .count(),
        1,
        "the died marker must appear exactly once: {report}"
    );
}

#[test]
fn gauntlet_verdict_gate_blocks_lane_fault_distinctly() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    // One run exercising all three failure classes at once — a faulted
    // lane, an unselected lane, and a lane that returned no sentinel —
    // each must be reported distinctly.
    let state = json!({
        "code_review_results": ["...**Verdict: MERGE-READY**..."],
        "adversary_results": ["PIPELINE-FAULT: adversary lane failed after retries — Agent node failed: boom"],
        "security_results": [],
        "probe_results": ["some text with no sentinel"]
    });
    let out = run_gauntlet_script("verdict_gate.py", &state);
    assert_eq!(out["gauntlet_verdict"], "BLOCKED");
    let report = out["gauntlet_report"].as_str().unwrap();
    assert!(
        report.contains("adversary: PIPELINE-FAULT — the lane failed after retries"),
        "the faulted lane must be named as a blocker: {report}"
    );
    assert!(
        report.contains("| adversary | BLOCKED | PIPELINE-FAULT (lane failed) |"),
        "the lane table must carry the fault detail: {report}"
    );
    assert!(
        report.contains("| security | SKIPPED | not selected |"),
        "an unselected lane must stay SKIPPED: {report}"
    );
    assert!(
        report.contains("| probe | BLOCKED | missing verdict sentinel |"),
        "a sentinel-less lane must stay a missing-sentinel failure: {report}"
    );
}

#[test]
fn gauntlet_verdict_gate_signals_error_fault_blocks() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let state = json!({
        "code_review_results": [],
        "adversary_results": [],
        "security_results": [],
        "probe_results": [],
        "signals_error": "PIPELINE-FAULT: lane builder crashed — boom; no lanes were run"
    });
    let out = run_gauntlet_script("verdict_gate.py", &state);
    assert_eq!(out["gauntlet_verdict"], "BLOCKED");
    let report = out["gauntlet_report"].as_str().unwrap();
    assert!(
        report.contains(
            "## Blockers\n- pipeline: PIPELINE-FAULT: lane builder crashed — boom; no lanes were run"
        ),
        "the pipeline fault must appear in the Blockers section: {report}"
    );
}

#[test]
fn gauntlet_verdict_gate_happy_path_regression() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let state = json!({
        "code_review_results": ["**Verdict: MERGE-READY**"],
        "adversary_results": ["ADVERSARIAL_REVIEW: CONFORMS"],
        "security_results": [],
        "probe_results": []
    });
    let out = run_gauntlet_script("verdict_gate.py", &state);
    assert_eq!(
        out["gauntlet_verdict"], "PASS",
        "non-degraded semantics must be unchanged: {out}"
    );
}

#[test]
fn gauntlet_verdict_gate_reds_block_despite_merge_ready() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let state = json!({
        "code_review_results": ["🔴 [correctness] broken invariant\n\n**Verdict: MERGE-READY**"],
        "adversary_results": ["ADVERSARIAL_REVIEW: CONFORMS"],
        "security_results": [],
        "probe_results": []
    });
    let out = run_gauntlet_script("verdict_gate.py", &state);
    assert_eq!(out["gauntlet_verdict"], "BLOCKED");
    let report = out["gauntlet_report"].as_str().unwrap();
    assert!(
        report.contains("code-review: 1 🔴 CRITICAL finding(s)"),
        "🔴 findings must block regardless of the verdict line: {report}"
    );
    assert!(
        report.contains("| code-review | BLOCKED | 1 🔴 finding(s) |"),
        "the lane table must carry the 🔴 count: {report}"
    );
}

#[test]
fn gauntlet_verdict_gate_needs_human_without_reds_passes_with_attention() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let state = json!({
        "code_review_results": ["🟡 [convention] minor nit\n\n**Verdict: NEEDS-HUMAN**"],
        "adversary_results": ["ADVERSARIAL_REVIEW: CONFORMS"],
        "security_results": [],
        "probe_results": []
    });
    let out = run_gauntlet_script("verdict_gate.py", &state);
    assert_eq!(
        out["gauntlet_verdict"], "PASS",
        "NEEDS-HUMAN without 🔴 must pass: {out}"
    );
    let report = out["gauntlet_report"].as_str().unwrap();
    assert!(
        report.contains("## Human attention required"),
        "the attention section must be surfaced: {report}"
    );
    assert!(
        report.contains("| code-review | GREEN (attention) | NEEDS-HUMAN, no 🔴 |"),
        "the lane table must record the attention status: {report}"
    );
}

#[test]
fn gauntlet_verdict_gate_probe_inconclusive_blocks_with_environment_note() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let state = json!({
        "code_review_results": ["**Verdict: MERGE-READY**"],
        "adversary_results": ["ADVERSARIAL_REVIEW: CONFORMS"],
        "security_results": [],
        "probe_results": ["could not boot the stack\n\nUSAGE_PROBE: INCONCLUSIVE\n"]
    });
    let out = run_gauntlet_script("verdict_gate.py", &state);
    assert_eq!(out["gauntlet_verdict"], "BLOCKED");
    let report = out["gauntlet_report"].as_str().unwrap();
    assert!(
        report.contains("the ENVIRONMENT could not be established"),
        "INCONCLUSIVE must carry the environment note: {report}"
    );
    assert!(
        report.contains("| probe | BLOCKED | INCONCLUSIVE (environment) |"),
        "the lane table must record the environment block: {report}"
    );
}

#[test]
fn gauntlet_verdict_gate_quoted_fault_marker_not_misrouted() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    // A real review that merely QUOTES the marker mid-text (e.g. a code
    // review of the gauntlet itself) must flow to the normal verdict
    // rules: the 🔴 count blocks it, NOT the lane-fault rule.
    let state = json!({
        "code_review_results": ["🔴 [correctness] gate mishandles reports quoting 'PIPELINE-FAULT:' mid-text\n\n**Verdict: MERGE-READY**"],
        "adversary_results": ["ADVERSARIAL_REVIEW: CONFORMS"],
        "security_results": [],
        "probe_results": []
    });
    let out = run_gauntlet_script("verdict_gate.py", &state);
    assert_eq!(out["gauntlet_verdict"], "BLOCKED");
    let report = out["gauntlet_report"].as_str().unwrap();
    assert!(
        report.contains("| code-review | BLOCKED | 1 🔴 finding(s) |"),
        "the quoting report must be routed to the 🔴 rule: {report}"
    );
    assert!(
        !report.contains("code-review: PIPELINE-FAULT — the lane failed"),
        "a quoting report must NOT be treated as a lane fault: {report}"
    );
}

#[test]
fn gauntlet_verdict_gate_quoted_red_marker_uses_summary_count() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    // A 🔴 quoted inside a Changes-table row is not a finding: the
    // critical count comes from render.py's summary line, not a raw
    // marker count over the whole report.
    let state = json!({
        "code_review_results": ["| `route_review.sh` | Fault guard before the 🔴 grep | — |\n\n**Verdict: NEEDS-HUMAN**\n\n*Reviewed 3 files, found 0 critical, 1 warnings, 0 suggestions, 0 nitpicks (0 deferred by quality bar)*"],
        "adversary_results": ["ADVERSARIAL_REVIEW: CONFORMS"],
        "security_results": [],
        "probe_results": []
    });
    let out = run_gauntlet_script("verdict_gate.py", &state);
    assert_eq!(out["gauntlet_verdict"], "PASS", "{out}");
    let report = out["gauntlet_report"].as_str().unwrap();
    assert!(
        report.contains("| code-review | GREEN (attention) | NEEDS-HUMAN, no 🔴 |"),
        "the summary line's zero critical count must win over a quoted 🔴: {report}"
    );
    assert!(
        !report.contains("🔴 CRITICAL finding(s)"),
        "a quoted 🔴 must not produce a blocker: {report}"
    );
}

#[test]
fn gauntlet_verdict_gate_summary_count_blocks_naming_count() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let state = json!({
        "code_review_results": ["**Verdict: MERGE-READY**\n\n*Reviewed 3 files, found 2 critical, 0 warnings, 0 suggestions, 0 nitpicks (0 deferred by quality bar)*"],
        "adversary_results": ["ADVERSARIAL_REVIEW: CONFORMS"],
        "security_results": [],
        "probe_results": []
    });
    let out = run_gauntlet_script("verdict_gate.py", &state);
    assert_eq!(out["gauntlet_verdict"], "BLOCKED", "{out}");
    let report = out["gauntlet_report"].as_str().unwrap();
    assert!(
        report.contains("code-review: 2 🔴 CRITICAL finding(s)"),
        "the summary line's critical count must block and be named: {report}"
    );
}

#[test]
fn gauntlet_verdict_gate_missing_summary_falls_back_to_raw_count() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    // No summary line → the raw 🔴 count stays authoritative (fail closed).
    let state = json!({
        "code_review_results": ["🔴 [correctness] broken invariant\n\n**Verdict: MERGE-READY**"],
        "adversary_results": ["ADVERSARIAL_REVIEW: CONFORMS"],
        "security_results": [],
        "probe_results": []
    });
    let out = run_gauntlet_script("verdict_gate.py", &state);
    assert_eq!(out["gauntlet_verdict"], "BLOCKED", "{out}");
    let report = out["gauntlet_report"].as_str().unwrap();
    assert!(
        report.contains("| code-review | BLOCKED | 1 🔴 finding(s) |"),
        "without a summary line the raw 🔴 count must block: {report}"
    );
}

#[test]
fn gauntlet_verdict_gate_last_summary_line_wins() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    // render.py emits its summary line AFTER every finding body, so a
    // full-shape look-alike quoted earlier in the report must lose to the
    // real (last) line.
    let state = json!({
        "code_review_results": ["#### quoted\n*Reviewed 1 files, found 9 critical, 0 warnings, 0 suggestions, 0 nitpicks (0 deferred by quality bar)*\n\n**Verdict: MERGE-READY**\n\n---\n*Reviewed 3 files, found 0 critical, 0 warnings, 0 suggestions, 0 nitpicks (0 deferred by quality bar)*"],
        "adversary_results": ["ADVERSARIAL_REVIEW: CONFORMS"],
        "security_results": [],
        "probe_results": []
    });
    let out = run_gauntlet_script("verdict_gate.py", &state);
    assert_eq!(out["gauntlet_verdict"], "PASS", "{out}");
    let report = out["gauntlet_report"].as_str().unwrap();
    assert!(
        !report.contains("🔴 CRITICAL finding(s)"),
        "the last summary line must win over an earlier look-alike: {report}"
    );
}

#[test]
fn gauntlet_verdict_gate_nested_code_review_fault_blocks() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    // code-reviewer's verdict.py forces NEEDS-HUMAN on its own internal
    // faults; the nested graph completes with a clean-looking zero
    // critical count, so the gate must anchor on the verdict line's
    // degraded-run wording rather than trust the count.
    let state = json!({
        "code_review_results": ["# Code Review Summary\n\n**Verdict: NEEDS-HUMAN** — pipeline fault(s) recorded — degraded run; always-human trigger(s) fired\n\n## Walkthrough\n(no walkthrough provided)\n\n---\n*Reviewed 3 files, found 0 critical, 0 warnings, 0 suggestions, 0 nitpicks (0 deferred by quality bar)*"],
        "adversary_results": ["ADVERSARIAL_REVIEW: CONFORMS"],
        "security_results": [],
        "probe_results": []
    });
    let out = run_gauntlet_script("verdict_gate.py", &state);
    assert_eq!(
        out["gauntlet_verdict"], "BLOCKED",
        "a degraded code-review lane must never pass: {out}"
    );
    let report = out["gauntlet_report"].as_str().unwrap();
    assert!(
        report.contains(
            "code-review: the lane reported an internal PIPELINE-FAULT (degraded review) — a degraded lane is never a pass"
        ),
        "the nested fault must be named as the blocker: {report}"
    );
    assert!(
        report.contains("| code-review | BLOCKED | PIPELINE-FAULT (degraded lane) |"),
        "the lane table must record the degraded status: {report}"
    );
    assert!(
        !report.contains("GREEN (attention)"),
        "a degraded lane must not be recorded as attention-only: {report}"
    );

    // A degraded lane that ALSO carries 🔴 findings must name both
    // blockers — neither may shadow the other.
    let state = json!({
        "code_review_results": ["# Code Review Summary\n\n**Verdict: NEEDS-HUMAN** — 2 🔴 CRITICAL finding(s); pipeline fault(s) recorded — degraded run\n\n---\n*Reviewed 3 files, found 2 critical, 0 warnings, 0 suggestions, 0 nitpicks (0 deferred by quality bar)*"],
        "adversary_results": ["ADVERSARIAL_REVIEW: CONFORMS"],
        "security_results": [],
        "probe_results": []
    });
    let out = run_gauntlet_script("verdict_gate.py", &state);
    assert_eq!(out["gauntlet_verdict"], "BLOCKED", "{out}");
    let report = out["gauntlet_report"].as_str().unwrap();
    assert!(
        report.contains(
            "code-review: the lane reported an internal PIPELINE-FAULT (degraded review) — a degraded lane is never a pass"
        ),
        "the fault blocker must survive alongside the reds: {report}"
    );
    assert!(
        report.contains("code-review: 2 🔴 CRITICAL finding(s) — fix before claiming done"),
        "the reds blocker must survive alongside the fault: {report}"
    );
    assert!(
        report.contains("| code-review | BLOCKED | PIPELINE-FAULT (degraded lane); 2 🔴 |"),
        "the lane table must record both: {report}"
    );
}

#[test]
fn gauntlet_verdict_gate_attempt_counts_on_faulted_rows() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let degraded = "# Code Review Summary\n\n**Verdict: NEEDS-HUMAN** — pipeline fault(s) recorded — degraded run; always-human trigger(s) fired\n\n## Walkthrough\n(no walkthrough provided)\n\n---\n*Reviewed 3 files, found 0 critical, 0 warnings, 0 suggestions, 0 nitpicks (0 deferred by quality bar)*";
    let state = json!({
        "lane_attempts": {"adversary": 3, "code-review": 2},
        "code_review_results": [degraded],
        "adversary_results": [GAUNTLET_ADVERSARY_FAULT],
        "security_results": [],
        "probe_results": []
    });
    let out = run_gauntlet_script("verdict_gate.py", &state);
    let report = out["gauntlet_report"].as_str().unwrap();
    assert!(
        report.contains("| adversary | BLOCKED | PIPELINE-FAULT (lane failed ×3) |"),
        "a re-run faulted lane must show its attempt count: {report}"
    );
    assert!(
        report.contains("| code-review | BLOCKED | PIPELINE-FAULT (degraded lane ×2) |"),
        "a re-run degraded lane must show its attempt count: {report}"
    );

    let state = json!({
        "lane_attempts": {"code-review": 2},
        "code_review_results": ["# Code Review Summary\n\n**Verdict: NEEDS-HUMAN** — 2 🔴 CRITICAL finding(s); pipeline fault(s) recorded — degraded run\n\n---\n*Reviewed 3 files, found 2 critical, 0 warnings, 0 suggestions, 0 nitpicks (0 deferred by quality bar)*"],
        "adversary_results": [],
        "security_results": [],
        "probe_results": []
    });
    let out = run_gauntlet_script("verdict_gate.py", &state);
    let report = out["gauntlet_report"].as_str().unwrap();
    assert!(
        report.contains("| code-review | BLOCKED | PIPELINE-FAULT (degraded lane ×2); 2 🔴 |"),
        "the attempt count must sit inside the degraded detail, before the reds: {report}"
    );

    let state = json!({
        "lane_attempts": {"adversary": 1},
        "code_review_results": [],
        "adversary_results": [GAUNTLET_ADVERSARY_FAULT],
        "security_results": [],
        "probe_results": []
    });
    let out = run_gauntlet_script("verdict_gate.py", &state);
    let report = out["gauntlet_report"].as_str().unwrap();
    assert!(
        report.contains("| adversary | BLOCKED | PIPELINE-FAULT (lane failed) |"),
        "a single attempt must render without a suffix: {report}"
    );

    let state = json!({
        "lane_attempts": {"code-review": 1},
        "code_review_results": [degraded],
        "adversary_results": [],
        "security_results": [],
        "probe_results": []
    });
    let out = run_gauntlet_script("verdict_gate.py", &state);
    let report = out["gauntlet_report"].as_str().unwrap();
    assert!(
        report.contains("| code-review | BLOCKED | PIPELINE-FAULT (degraded lane) |"),
        "a single-attempt degraded lane must render without a suffix: {report}"
    );

    let state = json!({
        "lane_attempts": {"code-review": 1},
        "code_review_results": ["# Code Review Summary\n\n**Verdict: NEEDS-HUMAN** — 2 🔴 CRITICAL finding(s); pipeline fault(s) recorded — degraded run\n\n---\n*Reviewed 3 files, found 2 critical, 0 warnings, 0 suggestions, 0 nitpicks (0 deferred by quality bar)*"],
        "adversary_results": [],
        "security_results": [],
        "probe_results": []
    });
    let out = run_gauntlet_script("verdict_gate.py", &state);
    let report = out["gauntlet_report"].as_str().unwrap();
    assert!(
        report.contains("| code-review | BLOCKED | PIPELINE-FAULT (degraded lane); 2 🔴 |"),
        "a single-attempt degraded lane with reds must render without a suffix: {report}"
    );

    let state = json!({
        "lane_attempts": {"adversary": 2},
        "code_review_results": [],
        "adversary_results": ["ADVERSARIAL_REVIEW: DIVERGES"],
        "security_results": [],
        "probe_results": []
    });
    let out = run_gauntlet_script("verdict_gate.py", &state);
    let report = out["gauntlet_report"].as_str().unwrap();
    assert!(
        report.contains("| adversary | BLOCKED | DIVERGES |"),
        "a real verdict must render its own detail: {report}"
    );
    assert!(
        !report.contains("×2"),
        "the attempt suffix must stay on PIPELINE-FAULT rows only: {report}"
    );
}

#[test]
fn gauntlet_verdict_gate_incomplete_line_names_exhausted_lanes() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let state = json!({
        "review_incomplete": ["probe", "adversary"],
        "lane_attempts": {"adversary": 3, "probe": 3},
        "code_review_results": [GAUNTLET_MERGE_READY],
        "adversary_results": [GAUNTLET_ADVERSARY_FAULT],
        "security_results": [],
        "probe_results": ["PIPELINE-FAULT: probe lane failed after retries — Agent node failed: boom"],
        "signals_error": "git diff unavailable"
    });
    let out = run_gauntlet_script("verdict_gate.py", &state);
    assert_eq!(out["gauntlet_verdict"], "BLOCKED", "{out}");
    assert_eq!(
        out["gauntlet_incomplete_line"], "\nGAUNTLET_REVIEW_INCOMPLETE: adversary, probe",
        "the machine line must name every exhausted lane, sorted: {out}"
    );
    let report = out["gauntlet_report"].as_str().unwrap();
    assert!(
        report.contains(
            "## Review incomplete\n- adversary: no completed review after 3 attempt(s)\n- probe: no completed review after 3 attempt(s)\n\n## Full lane reports"
        ),
        "the section must list the exhausted lanes sorted, with attempt counts, directly above the full lane reports: {report}"
    );
    assert!(
        report.find("> git diff unavailable").unwrap()
            < report.find("## Review incomplete").unwrap(),
        "the section must follow the signals_error blockquote: {report}"
    );

    // No lane_attempts at all (retry_gate never ran, or crashed before
    // recording): the section still names the lane, without a count.
    let state = json!({
        "review_incomplete": ["probe"],
        "code_review_results": [GAUNTLET_MERGE_READY],
        "adversary_results": ["ADVERSARIAL_REVIEW: CONFORMS"],
        "security_results": [],
        "probe_results": ["PIPELINE-FAULT: probe lane failed after retries — Agent node failed: boom"]
    });
    let out = run_gauntlet_script("verdict_gate.py", &state);
    assert_eq!(
        out["gauntlet_incomplete_line"], "\nGAUNTLET_REVIEW_INCOMPLETE: probe",
        "{out}"
    );
    assert!(
        out["gauntlet_report"]
            .as_str()
            .unwrap()
            .contains("## Review incomplete\n- probe: no completed review\n\n## Full lane reports"),
        "a lane with no recorded attempts must render without a count: {out}"
    );

    // The incomplete line must coexist with real findings, never
    // suppress them.
    let state = json!({
        "review_incomplete": ["adversary"],
        "lane_attempts": {"adversary": 3},
        "code_review_results": ["# Code Review Summary\n\n**Verdict: NEEDS-HUMAN** — 2 🔴 CRITICAL finding(s)\n\n---\n*Reviewed 3 files, found 2 critical, 0 warnings, 0 suggestions, 0 nitpicks (0 deferred by quality bar)*"],
        "adversary_results": [GAUNTLET_ADVERSARY_FAULT],
        "security_results": [],
        "probe_results": []
    });
    let out = run_gauntlet_script("verdict_gate.py", &state);
    assert_eq!(out["gauntlet_verdict"], "BLOCKED", "{out}");
    assert_eq!(
        out["gauntlet_incomplete_line"], "\nGAUNTLET_REVIEW_INCOMPLETE: adversary",
        "{out}"
    );
    assert!(
        out["gauntlet_report"]
            .as_str()
            .unwrap()
            .contains("code-review: 2 🔴 CRITICAL finding(s) — fix before claiming done"),
        "a real finding must still be named as a blocker alongside the incomplete line: {out}"
    );

    let state = json!({
        "code_review_results": [GAUNTLET_MERGE_READY],
        "adversary_results": ["ADVERSARIAL_REVIEW: CONFORMS"],
        "security_results": [],
        "probe_results": []
    });
    let out = run_gauntlet_script("verdict_gate.py", &state);
    assert_eq!(out["gauntlet_verdict"], "PASS", "{out}");
    assert_eq!(
        out["gauntlet_incomplete_line"], "",
        "a complete review must emit an empty line, not a missing key: {out}"
    );
    assert!(
        !out["gauntlet_report"]
            .as_str()
            .unwrap()
            .contains("## Review incomplete"),
        "a complete review must not render the section: {out}"
    );
}

#[test]
fn gauntlet_verdict_gate_pipeline_incomplete_alongside_real_lanes() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    // default_lanes' own crash guard fired (the ordinary degraded fallback
    // emits no PIPELINE-FAULT and is not incomplete): real lanes ran to a
    // verdict, but the selection stage faulted, so the review is incomplete
    // at the pipeline level even though no lane row is faulted.
    let fault = run_gauntlet_script(
        "default_lanes.py",
        &json!({"forced_lanes": 42, "touches_auth": true}),
    )["signals_error"]
        .clone();
    let fault = fault
        .as_str()
        .expect("default_lanes crash guard must fire on a non-list forced_lanes");
    assert!(
        fault.starts_with("PIPELINE-FAULT: lane-selection fallback crashed"),
        "{fault}"
    );
    let state = json!({
        "signals_error": fault,
        "code_review_results": ["**Verdict: MERGE-READY**"],
        "adversary_results": ["ADVERSARIAL_REVIEW: CONFORMS"],
        "security_results": ["SECURITY_REVIEW: PASS"],
        "probe_results": []
    });
    let out = run_gauntlet_script("verdict_gate.py", &state);
    assert_eq!(out["gauntlet_verdict"], "BLOCKED", "{out}");
    assert_eq!(
        out["gauntlet_incomplete_line"], "\nGAUNTLET_REVIEW_INCOMPLETE: pipeline",
        "a pipeline-level fault must name the pipeline pseudo-lane: {out}"
    );
    let report = out["gauntlet_report"].as_str().unwrap();
    assert!(
        report.contains("| code-review | GREEN | MERGE-READY |"),
        "real lane verdicts must still render: {report}"
    );
    assert!(
        report.contains(
            "## Review incomplete\n- pipeline: PIPELINE-FAULT: lane-selection fallback crashed"
        ),
        "the section must carry the pipeline fault text: {report}"
    );

    let state = json!({
        "signals_error": fault,
        "review_incomplete": ["adversary"],
        "lane_attempts": {"adversary": 3},
        "code_review_results": ["**Verdict: MERGE-READY**"],
        "adversary_results": [GAUNTLET_ADVERSARY_FAULT],
        "security_results": [],
        "probe_results": []
    });
    let out = run_gauntlet_script("verdict_gate.py", &state);
    assert_eq!(
        out["gauntlet_incomplete_line"], "\nGAUNTLET_REVIEW_INCOMPLETE: adversary, pipeline",
        "exhausted lanes and the pipeline pseudo-lane must sort together: {out}"
    );
}

#[test]
fn gauntlet_verdict_gate_incomplete_lane_forces_blocked() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    // retry_gate restores an exhausted lane's LAST report, which can be
    // an earlier clean verdict; the incomplete lane must block anyway.
    let state = json!({
        "review_incomplete": ["adversary"],
        "lane_attempts": {"adversary": 3},
        "code_review_results": [GAUNTLET_MERGE_READY],
        "adversary_results": ["ADVERSARIAL_REVIEW: CONFORMS"],
        "security_results": [],
        "probe_results": []
    });
    let out = run_gauntlet_script("verdict_gate.py", &state);
    assert_eq!(out["gauntlet_verdict"], "BLOCKED", "{out}");
    assert_eq!(
        out["gauntlet_incomplete_line"], "\nGAUNTLET_REVIEW_INCOMPLETE: adversary",
        "{out}"
    );
    let report = out["gauntlet_report"].as_str().unwrap();
    assert!(
        report.contains("| adversary | BLOCKED | review incomplete after 3 attempt(s) |"),
        "an incomplete lane must render as BLOCKED with its attempt count: {report}"
    );
    assert!(
        report.contains(
            "adversary: review incomplete after 3 attempt(s) — the lane never produced a usable verdict"
        ),
        "an incomplete lane must be named as a blocker: {report}"
    );
    assert!(
        !report.contains("| adversary | GREEN | CONFORMS |"),
        "a restored clean verdict must not render as GREEN for an incomplete lane: {report}"
    );
    assert!(
        !(out["gauntlet_verdict"] == "PASS" && out["gauntlet_incomplete_line"] != ""),
        "PASS must never co-occur with an incomplete line: {out}"
    );

    let mut state = state;
    state.as_object_mut().unwrap().remove("lane_attempts");
    let out = run_gauntlet_script("verdict_gate.py", &state);
    assert_eq!(out["gauntlet_verdict"], "BLOCKED", "{out}");
    let report = out["gauntlet_report"].as_str().unwrap();
    assert!(
        report.contains("| adversary | BLOCKED | review incomplete |"),
        "no recorded attempts must render without a count: {report}"
    );
    assert!(
        report.contains("adversary: review incomplete — the lane never produced a usable verdict"),
        "{report}"
    );
    assert!(
        !(out["gauntlet_verdict"] == "PASS" && out["gauntlet_incomplete_line"] != ""),
        "PASS must never co-occur with an incomplete line: {out}"
    );

    state.as_object_mut().unwrap().remove("review_incomplete");
    let out = run_gauntlet_script("verdict_gate.py", &state);
    assert_eq!(out["gauntlet_verdict"], "PASS", "{out}");
    assert_eq!(out["gauntlet_incomplete_line"], "", "{out}");
    assert!(
        out["gauntlet_report"]
            .as_str()
            .unwrap()
            .contains("| adversary | GREEN | CONFORMS |"),
        "a complete clean lane must still render GREEN: {out}"
    );
    assert!(
        !(out["gauntlet_verdict"] == "PASS" && out["gauntlet_incomplete_line"] != ""),
        "PASS must never co-occur with an incomplete line: {out}"
    );

    // A bare `pipeline` entry with no fault text must still block and
    // must never render Python's None into the report.
    let state = json!({
        "review_incomplete": ["pipeline"],
        "code_review_results": [GAUNTLET_MERGE_READY],
        "adversary_results": ["ADVERSARIAL_REVIEW: CONFORMS"],
        "security_results": [],
        "probe_results": []
    });
    let out = run_gauntlet_script("verdict_gate.py", &state);
    assert_eq!(out["gauntlet_verdict"], "BLOCKED", "{out}");
    assert_eq!(
        out["gauntlet_incomplete_line"], "\nGAUNTLET_REVIEW_INCOMPLETE: pipeline",
        "{out}"
    );
    let report = out["gauntlet_report"].as_str().unwrap();
    assert!(
        report.contains("pipeline: review incomplete"),
        "a pipeline entry without fault text must still be named as a blocker: {report}"
    );
    assert!(
        !report.contains("pipeline: None"),
        "missing fault text must not render as None: {report}"
    );

    // An incomplete lane whose map collected nothing must not fall back
    // to the SKIPPED row.
    let state = json!({
        "review_incomplete": ["security"],
        "code_review_results": [GAUNTLET_MERGE_READY],
        "adversary_results": ["ADVERSARIAL_REVIEW: CONFORMS"],
        "security_results": [],
        "probe_results": []
    });
    let out = run_gauntlet_script("verdict_gate.py", &state);
    assert_eq!(out["gauntlet_verdict"], "BLOCKED", "{out}");
    let report = out["gauntlet_report"].as_str().unwrap();
    assert!(
        report.contains("| security | BLOCKED | review incomplete |"),
        "an incomplete lane with no report must render BLOCKED: {report}"
    );
    assert!(
        !report.contains("| security | SKIPPED | not selected |"),
        "an incomplete lane must never read as SKIPPED: {report}"
    );
}

#[test]
fn gauntlet_verdict_gate_adversary_degraded_header_is_fault_not_finding() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let state = json!({
        "lane_attempts": {"adversary": 2},
        "code_review_results": [GAUNTLET_MERGE_READY],
        "adversary_results": [GAUNTLET_ADVERSARY_DEGRADED],
        "security_results": [],
        "probe_results": []
    });
    let out = run_gauntlet_script("verdict_gate.py", &state);
    assert_eq!(out["gauntlet_verdict"], "BLOCKED", "{out}");
    let report = out["gauntlet_report"].as_str().unwrap();
    assert!(
        report.contains("| adversary | BLOCKED | PIPELINE-FAULT (degraded lane ×2) |"),
        "the adversary's own degraded-run header is a pipeline fault with its attempt count: {report}"
    );
    assert!(
        report.contains(
            "adversary: PIPELINE-FAULT — degraded run, pipeline fault recorded inside the adversary"
        ),
        "{report}"
    );
    assert!(
        !report.contains("adversary: DIVERGES — the implementation does not conform"),
        "a degraded run must not be reported as a DIVERGES finding: {report}"
    );

    let mut state = state;
    state.as_object_mut().unwrap().remove("lane_attempts");
    let out = run_gauntlet_script("verdict_gate.py", &state);
    assert!(
        out["gauntlet_report"]
            .as_str()
            .unwrap()
            .contains("| adversary | BLOCKED | PIPELINE-FAULT (degraded lane) |"),
        "a first-pass degraded run renders without a count: {out}"
    );

    // The predicate is anchored to the line under the sentinel: a clean
    // report that quotes the wording later stays a real verdict.
    state["adversary_results"] = json!([GAUNTLET_ADVERSARY_QUOTED_DEGRADED]);
    let out = run_gauntlet_script("verdict_gate.py", &state);
    assert_eq!(out["gauntlet_verdict"], "PASS", "{out}");
    let report = out["gauntlet_report"].as_str().unwrap();
    assert!(
        report.contains("| adversary | GREEN | CONFORMS |"),
        "a quoted degraded-run phrase must not trip the fault predicate: {report}"
    );
    assert!(!report.contains("adversary: PIPELINE-FAULT"), "{report}");

    // Every degraded header the adversary's verdict.py can emit is a
    // pipeline fault, not a DIVERGES finding.
    for degraded in [
        GAUNTLET_ADVERSARY_DEGRADED_COUNTED,
        GAUNTLET_ADVERSARY_DEGRADED_DIED,
        GAUNTLET_ADVERSARY_CRASH_STUB,
    ] {
        state["adversary_results"] = json!([degraded]);
        let out = run_gauntlet_script("verdict_gate.py", &state);
        assert_eq!(out["gauntlet_verdict"], "BLOCKED", "{degraded:?}: {out}");
        let report = out["gauntlet_report"].as_str().unwrap();
        assert!(
            report.contains("| adversary | BLOCKED | PIPELINE-FAULT (degraded lane) |"),
            "{degraded:?} must render as a degraded lane: {report}"
        );
        assert!(
            !report.contains("adversary: DIVERGES — the implementation does not conform"),
            "{degraded:?} must not be reported as a DIVERGES finding: {report}"
        );
    }

    // A plain DIVERGES header is a real finding.
    state["adversary_results"] = json!([GAUNTLET_ADVERSARY_DIVERGES]);
    let out = run_gauntlet_script("verdict_gate.py", &state);
    assert_eq!(out["gauntlet_verdict"], "BLOCKED", "{out}");
    let report = out["gauntlet_report"].as_str().unwrap();
    assert!(
        report.contains("| adversary | BLOCKED | DIVERGES |"),
        "a real DIVERGES must stay a finding: {report}"
    );
    assert!(!report.contains("adversary: PIPELINE-FAULT"), "{report}");
}

#[test]
fn gauntlet_verdict_gate_malformed_attempts_keeps_lane_rows() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    // Malformed bookkeeping must not crash the gate into the error stub
    // that loses every lane row: a non-dict lane_attempts only affects
    // counts, while a non-list review_incomplete is itself a pipeline
    // fault — a bare string is never adopted as a lane name.
    let state = json!({
        "lane_attempts": 42,
        "review_incomplete": "adversary",
        "code_review_results": [GAUNTLET_MERGE_READY],
        "adversary_results": [GAUNTLET_ADVERSARY_FAULT],
        "security_results": [],
        "probe_results": [],
        "signals_error": "PIPELINE-FAULT: lane-selection fallback crashed — boom"
    });
    let out = run_gauntlet_script("verdict_gate.py", &state);
    assert_eq!(out["gauntlet_verdict"], "BLOCKED", "{out}");
    let report = out["gauntlet_report"].as_str().unwrap();
    assert!(
        !report.contains("verdict gate error"),
        "malformed bookkeeping must not reach the crash stub: {report}"
    );
    assert!(
        report.contains("| code-review | GREEN | MERGE-READY |"),
        "{report}"
    );
    assert!(
        report.contains("| adversary | BLOCKED | PIPELINE-FAULT (lane failed) |"),
        "unreadable attempts must render without a count: {report}"
    );
    assert_eq!(
        out["gauntlet_incomplete_line"], "\nGAUNTLET_REVIEW_INCOMPLETE: pipeline",
        "a string-valued review_incomplete is a pipeline fault, not a lane name; the pipeline is named: {out}"
    );

    // Without any upstream fault text, the malformed bookkeeping alone
    // must block as a pipeline fault.
    let state = json!({
        "lane_attempts": 42,
        "review_incomplete": "adversary",
        "code_review_results": [GAUNTLET_MERGE_READY],
        "adversary_results": ["ADVERSARIAL_REVIEW: CONFORMS"],
        "security_results": [],
        "probe_results": []
    });
    let out = run_gauntlet_script("verdict_gate.py", &state);
    assert_eq!(out["gauntlet_verdict"], "BLOCKED", "{out}");
    assert_eq!(
        out["gauntlet_incomplete_line"], "\nGAUNTLET_REVIEW_INCOMPLETE: pipeline",
        "{out}"
    );
    let report = out["gauntlet_report"].as_str().unwrap();
    assert!(
        report.contains("pipeline: PIPELINE-FAULT — malformed review_incomplete bookkeeping"),
        "malformed bookkeeping must be named as a pipeline fault: {report}"
    );
    assert!(
        report.contains("| code-review | GREEN | MERGE-READY |"),
        "{report}"
    );
    assert!(!report.contains("verdict gate error"), "{report}");

    // A list with a non-str entry keeps its str lanes and still records
    // the fault.
    let state = json!({
        "review_incomplete": ["adversary", 7],
        "code_review_results": [GAUNTLET_MERGE_READY],
        "adversary_results": ["ADVERSARIAL_REVIEW: CONFORMS"],
        "security_results": [],
        "probe_results": []
    });
    let out = run_gauntlet_script("verdict_gate.py", &state);
    assert_eq!(out["gauntlet_verdict"], "BLOCKED", "{out}");
    assert_eq!(
        out["gauntlet_incomplete_line"], "\nGAUNTLET_REVIEW_INCOMPLETE: adversary, pipeline",
        "{out}"
    );
    let report = out["gauntlet_report"].as_str().unwrap();
    assert!(
        report.contains("| adversary | BLOCKED | review incomplete |"),
        "the str lane entries must still force their rows: {report}"
    );
    assert!(
        report.contains("pipeline: PIPELINE-FAULT — malformed review_incomplete bookkeeping"),
        "{report}"
    );

    // Per-lane values that are not ints count as zero: the row renders
    // without a ×N suffix and the incomplete line without "after N".
    let state = json!({
        "lane_attempts": {"adversary": "three", "code-review": [1]},
        "review_incomplete": ["adversary"],
        "code_review_results": [GAUNTLET_MERGE_READY],
        "adversary_results": [GAUNTLET_ADVERSARY_FAULT],
        "security_results": [],
        "probe_results": []
    });
    let out = run_gauntlet_script("verdict_gate.py", &state);
    assert_eq!(out["gauntlet_verdict"], "BLOCKED", "{out}");
    let report = out["gauntlet_report"].as_str().unwrap();
    assert!(!report.contains("verdict gate error"), "{report}");
    assert!(
        report.contains("| adversary | BLOCKED | PIPELINE-FAULT (lane failed) |"),
        "a non-int per-lane count must render without a count: {report}"
    );
    assert!(!report.contains('×'), "{report}");
    assert!(
        report.contains("## Review incomplete\n- adversary: no completed review\n"),
        "a non-int per-lane count must not render an attempt count: {report}"
    );

    let state = json!({
        "lane_attempts": {"security": "x"},
        "review_incomplete": ["security"],
        "code_review_results": [GAUNTLET_MERGE_READY],
        "adversary_results": ["ADVERSARIAL_REVIEW: CONFORMS"],
        "security_results": [],
        "probe_results": []
    });
    let out = run_gauntlet_script("verdict_gate.py", &state);
    assert_eq!(out["gauntlet_verdict"], "BLOCKED", "{out}");
    let report = out["gauntlet_report"].as_str().unwrap();
    assert!(!report.contains("verdict gate error"), "{report}");
    assert!(
        report.contains("| security | BLOCKED | review incomplete |"),
        "{report}"
    );
    assert!(!report.contains("review incomplete after"), "{report}");
}

#[test]
fn gauntlet_verdict_gate_non_string_lane_result_blocks() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    // The map collected an object instead of the lane's rendered text;
    // it cannot carry a sentinel and must never read as a pass.
    let state = json!({
        "code_review_results": [{"verdict": "MERGE-READY"}],
        "adversary_results": ["ADVERSARIAL_REVIEW: CONFORMS"],
        "security_results": [],
        "probe_results": []
    });
    let out = run_gauntlet_script("verdict_gate.py", &state);
    assert_eq!(out["gauntlet_verdict"], "BLOCKED", "{out}");
    let report = out["gauntlet_report"].as_str().unwrap();
    assert!(
        report.contains("code-review: malformed lane result (non-string item) — never a pass"),
        "{report}"
    );
    assert!(
        report.contains("| code-review | BLOCKED | malformed lane result (non-string) |"),
        "{report}"
    );
}

// "No debris findings" is exactly `null` (key absent or explicit) and
// `[]`. Every other value, however falsy, is a shape the lint never
// emits and is a pipeline fault, so the lane goes incomplete rather
// than green; a well-formed list stays the coder's to fix.
#[test]
fn gauntlet_verdict_gate_reads_only_null_and_empty_list_as_no_debris_findings() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let summary = "debris: clean (1 added line(s) scanned)";

    let mut absent = gauntlet_happy_state();
    absent["debris_summary"] = json!(summary);
    let mut explicit_null = absent.clone();
    explicit_null["debris_findings"] = json!(null);
    let mut empty = absent.clone();
    empty["debris_findings"] = json!([]);
    for (label, state) in [
        ("absent", &absent),
        ("null", &explicit_null),
        ("[]", &empty),
    ] {
        let out = run_gauntlet_script("verdict_gate.py", state);
        assert_eq!(out["gauntlet_verdict"], "PASS", "{label}: {out}");
        assert_eq!(out["gauntlet_incomplete_line"], "", "{label}: {out}");
        let report = out["gauntlet_report"].as_str().unwrap();
        assert!(
            report.contains(&format!("| debris | GREEN | {summary} |")),
            "{label}: {report}"
        );
        assert!(!report.contains("malformed"), "{label}: {report}");
    }

    for fixture in [
        json!(0),
        json!(0.0),
        json!(1),
        json!(true),
        json!("[]"),
        json!("x"),
    ] {
        let mut state = absent.clone();
        state["debris_findings"] = fixture.clone();
        let out = run_gauntlet_script("verdict_gate.py", &state);
        assert_eq!(out["gauntlet_verdict"], "BLOCKED", "{fixture}: {out}");
        assert_eq!(
            out["gauntlet_incomplete_line"], "\nGAUNTLET_REVIEW_INCOMPLETE: debris",
            "{fixture}: {out}"
        );
        let report = out["gauntlet_report"].as_str().unwrap();
        assert!(
            report.contains("| debris | BLOCKED | malformed findings (non-list) |"),
            "{fixture}: {report}"
        );
        assert!(
            report.contains(
                "- debris: PIPELINE-FAULT -- malformed debris_findings (non-list) -- never a pass"
            ),
            "{fixture}: {report}"
        );
        assert!(
            !report.contains("| debris | GREEN |"),
            "{fixture}: {report}"
        );
    }
}

#[test]
fn gauntlet_verdict_gate_non_fault_needs_human_reason_passes() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    // The fault anchor must not over-match: a rendered NEEDS-HUMAN reason
    // made of ordinary findings still passes with attention.
    let state = json!({
        "code_review_results": ["# Code Review Summary\n\n**Verdict: NEEDS-HUMAN** — 1 🟡 [correctness] finding(s) outside the deferred section\n\n---\n*Reviewed 2 files, found 0 critical, 1 warnings, 0 suggestions, 0 nitpicks (0 deferred by quality bar)*"],
        "adversary_results": ["ADVERSARIAL_REVIEW: CONFORMS"],
        "security_results": [],
        "probe_results": []
    });
    let out = run_gauntlet_script("verdict_gate.py", &state);
    assert_eq!(out["gauntlet_verdict"], "PASS", "{out}");
    let report = out["gauntlet_report"].as_str().unwrap();
    assert!(
        report.contains("| code-review | GREEN (attention) | NEEDS-HUMAN, no 🔴 |"),
        "a non-fault NEEDS-HUMAN must surface as attention: {report}"
    );
    assert!(
        !report.contains("PIPELINE-FAULT"),
        "no fault may be inferred from an ordinary reason: {report}"
    );
}

#[test]
fn gauntlet_build_items_folds_degradation_note_into_summary() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let state = json!({
        "forced_lanes": ["code-review", "adversary"],
        "lanes_degraded": "lane selection degraded to deterministic defaults"
    });
    let out = run_gauntlet_script("build_items.py", &state);
    let summary = out["lanes_summary"].as_str().unwrap();
    assert!(
        summary.contains("lane selection degraded to deterministic defaults"),
        "the degradation note must survive into lanes_summary: {summary}"
    );
    assert!(
        summary.contains("forced lanes (additive): ['adversary', 'code-review']"),
        "the forced-lanes reason must still be recorded: {summary}"
    );
}

#[test]
fn gauntlet_parse_fault_blocks_verdict_gate() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    // End-to-end over the fallback route: parse_fault's emitted
    // signals_error must make the gate BLOCK even with every lane empty.
    let fault = run_gauntlet_script(
        "parse_fault.py",
        &json!({"parse_failure": "LLM node 'parse' failed: provider exploded"}),
    );
    let state = json!({
        "code_review_results": [],
        "adversary_results": [],
        "security_results": [],
        "probe_results": [],
        "signals_error": fault["signals_error"]
    });
    let out = run_gauntlet_script("verdict_gate.py", &state);
    assert_eq!(out["gauntlet_verdict"], "BLOCKED");
    let report = out["gauntlet_report"].as_str().unwrap();
    assert!(
        report.contains("## Blockers\n- pipeline: PIPELINE-FAULT: parse failed"),
        "the parse fault must appear in the Blockers section: {report}"
    );
    assert!(
        report.contains("provider exploded"),
        "the failure detail must survive into the report: {report}"
    );
    assert_eq!(
        out["gauntlet_incomplete_line"], "\nGAUNTLET_REVIEW_INCOMPLETE: pipeline",
        "a dead parse stage is an incomplete review under the pipeline pseudo-lane: {out}"
    );
}

#[test]
fn gauntlet_default_lanes_security_signals_force_security_lane() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    // The deterministic security signals are already in state when the
    // fallback runs; degradation must never drop the security lane
    // build_items' hard rules would have selected.
    for state in [
        json!({"touches_auth": true}),
        json!({"touches_deps": true}),
        json!({"touches_exec": true}),
        json!({"security_posture": "hardened"}),
    ] {
        let out = run_gauntlet_script("default_lanes.py", &state);
        assert_eq!(
            out["forced_lanes"],
            json!(["code-review", "adversary", "security"]),
            "security signal {state} must force the security lane: {out}"
        );
    }
}

#[test]
fn gauntlet_lane_prompts_carry_passthroughs() {
    use crate::graph::{GraphParser, NodeType};
    let dir =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/agents/review-gauntlet");
    let graph = GraphParser::new(&dir)
        .load_from_file(dir.join("graph.yaml"))
        .expect("review-gauntlet graph.yaml must parse");
    let node = graph
        .nodes
        .get("run_adversary")
        .expect("review-gauntlet graph must have a run_adversary node");
    let NodeType::Agent(adv) = &node.node_type else {
        panic!("run_adversary must be an agent node");
    };
    assert_eq!(
        adv.inputs
            .as_ref()
            .and_then(|inputs| inputs.get("verification_commands"))
            .map(String::as_str),
        Some("{{verification_commands}}"),
        "run_adversary must forward verification_commands as a lone-template input (raw \
             passthrough): {:?}",
        adv.inputs
    );
    assert!(
        !adv.prompt.contains("{{verification_commands}}"),
        "verification commands are a structured input, never lane-prompt prose: {}",
        adv.prompt
    );
    assert!(
        adv.prompt.contains("arrive as a structured input"),
        "run_adversary's prompt must say where the commands come from instead: {}",
        adv.prompt
    );
    let node = graph
        .nodes
        .get("run_probe")
        .expect("review-gauntlet graph must have a run_probe node");
    let NodeType::Agent(probe) = &node.node_type else {
        panic!("run_probe must be an agent node");
    };
    assert!(
        probe.prompt.contains("reconcile rather than duplicate"),
        "run_probe's prompt must carry the reconcile line: {}",
        probe.prompt
    );
}

#[test]
fn gauntlet_retry_gate_classifies_lane_reports() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let completed = run_gauntlet_script(
        "retry_gate.py",
        &gauntlet_lane_ran("code-review", GAUNTLET_MERGE_READY),
    );
    assert_eq!(
        completed["retry_lanes"],
        json!([]),
        "a report carrying its sentinel is completed, never re-run: {completed}"
    );
    assert!(completed.get("_next").is_none(), "{completed}");

    let faulted = [
        ("adversary", GAUNTLET_ADVERSARY_FAULT),
        ("security", "some text"),
        (
            "code-review",
            "# Review\n\n**Verdict: NEEDS-HUMAN** — 1 pipeline fault(s) recorded; see Human attention required\n\n## Findings\n",
        ),
        (
            "adversary",
            "ADVERSARIAL_REVIEW: DIVERGES\nCriteria: none verified — degraded run: pipeline fault recorded (fail-closed).\nComplaints:\n- none",
        ),
    ];
    for (lane, report) in faulted {
        let out = run_gauntlet_script("retry_gate.py", &gauntlet_lane_ran(lane, report));
        assert_eq!(
            out["retry_lanes"],
            json!([lane]),
            "{lane} report {report:?} must classify as faulted: {out}"
        );
        assert_eq!(out["_next"], "build_items", "{lane}: {out}");
    }

    // A lane whose map ran nothing (items []) is skipped: no attempt, no
    // retry, no incompleteness — and nothing to restore without a stash.
    let mut state = gauntlet_lane_ran("adversary", GAUNTLET_ADVERSARY_FAULT);
    state["probe_items"] = json!([]);
    state["probe_results"] = json!([]);
    let out = run_gauntlet_script("retry_gate.py", &state);
    assert_eq!(out["retry_lanes"], json!(["adversary"]), "{out}");
    assert_eq!(out["review_incomplete"], json!([]), "{out}");
    assert!(
        out["lane_attempts"].get("probe").is_none(),
        "a skipped lane must not count an attempt: {out}"
    );
    assert!(out.get("probe_results").is_none(), "{out}");
}

#[test]
fn gauntlet_retry_gate_malformed_bookkeeping_degrades() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    // Malformed bookkeeping must not crash the gate: attempts are still
    // counted, the faulted lane is still retried, a stashed report is
    // still restored, and the malformation is recorded as a pipeline
    // fault rather than adopted as lane names.
    let mut state = gauntlet_lane_ran("adversary", GAUNTLET_ADVERSARY_FAULT);
    state["lane_attempts"] = json!(42);
    state["review_incomplete"] = json!("probe");
    state["kept_results"] = json!({"code-review": GAUNTLET_MERGE_READY});
    state["code_review_items"] = json!([]);
    state["code_review_results"] = json!([]);
    let out = run_gauntlet_script("retry_gate.py", &state);
    let fault = out["signals_error"].as_str().unwrap_or_default();
    assert!(
        !fault.starts_with("PIPELINE-FAULT: retry gate crashed"),
        "malformed bookkeeping must not reach the crash stub: {out}"
    );
    assert_eq!(out["retry_lanes"], json!(["adversary"]), "{out}");
    assert_eq!(out["lane_attempts"], json!({"adversary": 1}), "{out}");
    assert_eq!(
        out["review_incomplete"],
        json!([]),
        "a bare string is never split or adopted as a lane name: {out}"
    );
    assert_eq!(
        out["code_review_results"],
        json!([GAUNTLET_MERGE_READY]),
        "the stashed report must still be restored: {out}"
    );
    assert!(
        fault.contains("malformed review_incomplete bookkeeping"),
        "the malformation must be recorded as a fault: {out}"
    );
    assert!(
        fault.starts_with("PIPELINE-FAULT: malformed review_incomplete bookkeeping ("),
        "{out}"
    );

    // Merged over the input state as the graph would, the verdict gate
    // must block and name the pipeline.
    let mut merged = state;
    for (k, v) in out.as_object().unwrap() {
        merged[k.as_str()] = v.clone();
    }
    let verdict = run_gauntlet_script("verdict_gate.py", &merged);
    assert_eq!(verdict["gauntlet_verdict"], "BLOCKED", "{verdict}");
    assert!(
        verdict["gauntlet_incomplete_line"]
            .as_str()
            .unwrap()
            .contains("pipeline"),
        "{verdict}"
    );

    // Per-lane values that are not ints count as zero, so the lane that
    // ran lands on its first attempt.
    let mut state = gauntlet_lane_ran("adversary", GAUNTLET_ADVERSARY_FAULT);
    state["lane_attempts"] = json!({"adversary": [1], "probe": "x"});
    let out = run_gauntlet_script("retry_gate.py", &state);
    assert!(
        !out["signals_error"]
            .as_str()
            .unwrap_or_default()
            .contains("retry gate crashed"),
        "{out}"
    );
    assert_eq!(out["retry_lanes"], json!(["adversary"]), "{out}");
    assert_eq!(out["lane_attempts"]["adversary"], json!(1), "{out}");

    // A list with a non-str entry keeps its str lanes and records the
    // fault; the retried lane is not declined.
    let mut state = gauntlet_lane_ran("adversary", GAUNTLET_ADVERSARY_FAULT);
    state["review_incomplete"] = json!(["probe", 7]);
    let out = run_gauntlet_script("retry_gate.py", &state);
    assert_eq!(out["retry_lanes"], json!(["adversary"]), "{out}");
    assert_eq!(out["review_incomplete"], json!(["probe"]), "{out}");
    assert!(
        out["signals_error"]
            .as_str()
            .unwrap_or_default()
            .starts_with("PIPELINE-FAULT: malformed review_incomplete bookkeeping ("),
        "{out}"
    );

    // The bookkeeping fault appends to a prior signals_error.
    let mut state = gauntlet_lane_ran("adversary", GAUNTLET_ADVERSARY_FAULT);
    state["review_incomplete"] = json!("probe");
    state["signals_error"] = json!("PIPELINE-FAULT: earlier");
    let out = run_gauntlet_script("retry_gate.py", &state);
    assert!(
        out["signals_error"]
            .as_str()
            .unwrap_or_default()
            .starts_with(
                "PIPELINE-FAULT: earlier; PIPELINE-FAULT: malformed review_incomplete bookkeeping ("
            ),
        "{out}"
    );
}

#[test]
fn gauntlet_retry_gate_counts_attempts_per_lane_that_ran() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let out = run_gauntlet_script(
        "retry_gate.py",
        &json!({
            "code_review_items": [{"lane": "code-review"}],
            "code_review_results": [GAUNTLET_MERGE_READY],
            "adversary_items": [{"lane": "adversary"}],
            "adversary_results": [GAUNTLET_ADVERSARY_FAULT],
            "security_items": [],
            "probe_items": [],
            "gauntlet_started_at": now_secs(),
        }),
    );
    assert_eq!(
        out["lane_attempts"],
        json!({"code-review": 1, "adversary": 1}),
        "only lanes that ran count an attempt: {out}"
    );

    let mut state = gauntlet_lane_ran("adversary", GAUNTLET_ADVERSARY_FAULT);
    state["lane_attempts"] = json!({"adversary": 1});
    let out = run_gauntlet_script("retry_gate.py", &state);
    assert_eq!(out["lane_attempts"]["adversary"], 2, "{out}");
}

#[test]
fn gauntlet_retry_gate_retries_until_attempts_are_exhausted() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    for prior in [0, 1] {
        let mut state = gauntlet_lane_ran("adversary", GAUNTLET_ADVERSARY_FAULT);
        state["lane_attempts"] = json!({"adversary": prior});
        let out = run_gauntlet_script("retry_gate.py", &state);
        assert_eq!(
            out["_next"],
            "build_items",
            "attempt {} must route back into the builder: {out}",
            prior + 1
        );
        assert_eq!(out["retry_lanes"], json!(["adversary"]), "{out}");
        assert_eq!(
            out["kept_results"]["adversary"], GAUNTLET_ADVERSARY_FAULT,
            "{out}"
        );
        assert_eq!(out["review_incomplete"], json!([]), "{out}");
    }

    let mut state = gauntlet_lane_ran("adversary", GAUNTLET_ADVERSARY_FAULT);
    state["lane_attempts"] = json!({"adversary": 2});
    let out = run_gauntlet_script("retry_gate.py", &state);
    assert!(
        out.get("_next").is_none(),
        "the third attempt must fall through to the verdict gate: {out}"
    );
    assert_eq!(out["lane_attempts"]["adversary"], 3, "{out}");
    assert_eq!(out["retry_lanes"], json!([]), "{out}");
    assert_eq!(out["review_incomplete"], json!(["adversary"]), "{out}");
}

#[test]
fn gauntlet_retry_gate_declines_outside_wall_clock_budget() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let mut state = gauntlet_lane_ran("adversary", GAUNTLET_ADVERSARY_FAULT);
    state["gauntlet_started_at"] = json!(now_secs() - 100000.0);
    let out = run_gauntlet_script("retry_gate.py", &state);
    assert!(
        out.get("_next").is_none(),
        "a first-attempt fault past the budget must not retry: {out}"
    );
    assert_eq!(out["retry_lanes"], json!([]), "{out}");
    assert_eq!(out["review_incomplete"], json!(["adversary"]), "{out}");
}

/// The sentinel contract is stated the same way everywhere it is read:
/// the lane selector's settled-lanes line names its source, the README
/// states the whole-line and last-wins rules and where the line is split,
/// the auth-path regex the README quotes is the one signals.py runs, and
/// the probe's own instructions show each sentinel as a bare fenced line.
#[test]
fn gauntlet_sentinel_prose_matches_the_gate_scripts() {
    use crate::graph::NodeType;
    let graph = load_bundled_graph("review-gauntlet");
    let NodeType::Llm(select) = &graph.get_node("select_lanes").unwrap().node_type else {
        panic!("select_lanes must be an llm node");
    };
    assert!(
        select
            .prompt
            .contains("caller-supplied `Settled lanes:` tokens"),
        "select_lanes must label settled lanes as caller-supplied: {}",
        select.prompt
    );
    assert!(
        !select.prompt.contains("green last round"),
        "select_lanes must not restate settled lanes as a judgement: {}",
        select.prompt
    );

    let assets = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/agents");
    let readme = read_to_string(assets.join("review-gauntlet/README.md"))
        .unwrap()
        .replace("\r\n", "\n");
    for claim in [
        "split in `signals.py`",
        "`build_items.ALIASES`",
        "A leading `none` makes the rest of the line\n  a comment",
        "a sentinel followed by text on the same line is treated as missing and re-runs the lane",
        "the last such line wins",
    ] {
        assert!(
            readme.contains(claim),
            "review-gauntlet README must state the sentinel contract: {claim:?}"
        );
    }
    let signals = read_to_string(assets.join("review-gauntlet/scripts/signals.py")).unwrap();
    let auth_path_re = python_regex_literal(&signals, "AUTH_PATH_RE");
    let auth_word = auth_path_re
        .split('|')
        .next()
        .expect("AUTH_PATH_RE starts with its auth alternative");
    assert_eq!(auth_word, "auth(?!or(?!i[sz]))");
    assert!(
        readme.contains(&format!("over-fires (`{auth_word}` matches")),
        "review-gauntlet README must quote signals.py's auth-path regex {auth_word}"
    );

    let probe = read_to_string(assets.join("probe/config.yaml"))
        .unwrap()
        .replace("\r\n", "\n");
    for sentinel in [
        "USAGE_PROBE: PASS",
        "USAGE_PROBE: FAIL",
        "USAGE_PROBE: INCONCLUSIVE",
    ] {
        assert!(
            probe.contains(&format!("  ```\n  {sentinel}\n  ```\n")),
            "probe/config.yaml must show {sentinel} as a bare fenced whole line"
        );
    }
    assert!(
        probe.contains("nothing before or after it on that line"),
        "probe/config.yaml must state the whole-line rule"
    );
}

/// With the clock already stamped (the normal graph path — signals.py
/// runs first), a first pass must serialize exactly the five-key payload
/// it always has: same keys, same order, same values, nothing extra.
#[test]
fn gauntlet_build_items_first_pass_payload_is_unchanged_when_stamped() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("assets/agents/review-gauntlet/scripts/build_items.py");
    let state = json!({"forced_lanes": ["code-review", "adversary"], "gauntlet_started_at": 5.0});
    let out = Command::new("python3")
        .arg(&path)
        .env("GRAPH_STATE", state.to_string())
        .env_remove("GRAPH_STATE_FILE")
        .output()
        .expect("failed to invoke python3 build_items.py");
    assert!(
        out.status.success(),
        "build_items.py exited nonzero: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        stdout.trim_end(),
        r#"{"code_review_items": [{"lane": "code-review"}], "adversary_items": [{"lane": "adversary"}], "security_items": [], "probe_items": [], "lanes_summary": "- code-review: always on \u2014 the gauntlet is only spawned for non-trivial work\n- forced lanes (additive): ['adversary', 'code-review'] \u2014 newly added: ['adversary']\n- adversary: forced without spec/plan context \u2014 it fails closed (DIVERGES) without extractable criteria"}"#,
        "the stamped first-pass payload must be byte-identical to the pre-loop form"
    );
}

/// downstream_sweep.py reads the diff body with the same flags and a
/// terminating `--`, and refuses an option-shaped `resolved_diff_spec`
/// on its degraded-notes path without running git at all.
#[test]
fn code_reviewer_downstream_sweep_passes_the_lint_diff_flags_and_refuses_option_shaped_specs() {
    if !cmd_available("python3") || !cmd_available("git") {
        eprintln!("skipping: python3 or git not available");
        return;
    }
    let repo = debris_repo();
    let repo_str = repo.to_string_lossy().to_string();
    let trace = utils::temp_file("-sweep-flags-trace-", "");
    let trace_str = trace.to_string_lossy().to_string();
    let state = |spec: &str| {
        json!({
            "project_dir": repo_str,
            "resolved_diff_spec": spec,
            "consumer_surface": true,
        })
    };

    let sweep = run_code_reviewer_script_env(
        "downstream_sweep.py",
        &state("worktree"),
        &[("GIT_TRACE", &trace_str)],
    );
    assert!(
        sweep["downstream_notes"]
            .as_str()
            .is_some_and(|n| !n.starts_with("(sweep degraded")),
        "{sweep}"
    );
    let trace_text = std::fs::read_to_string(&trace).unwrap();
    let call = format!("built-in: git diff {REVIEW_DIFF_FLAGS} HEAD --");
    assert!(
        trace_text.lines().any(|l| l.ends_with(&call)),
        "downstream_sweep.py must issue `{call}`:\n{trace_text}"
    );

    for spec in ["--no-index", "-h", "--output=/tmp/x", "-- -x"] {
        let _ = std::fs::remove_file(&trace);
        let sweep = run_code_reviewer_script_env(
            "downstream_sweep.py",
            &state(spec),
            &[("GIT_TRACE", &trace_str)],
        );
        assert!(
            sweep["downstream_notes"].as_str().is_some_and(|n| {
                n.starts_with("(sweep degraded: ") && n.contains("is option-shaped")
            }),
            "downstream_sweep.py must refuse {spec:?}: {sweep}"
        );
        let trace_text = std::fs::read_to_string(&trace).unwrap_or_default();
        assert!(
            !trace_text.contains("built-in: git"),
            "downstream_sweep.py ran git for {spec:?}:\n{trace_text}"
        );
    }
    let _ = std::fs::remove_file(&trace);
    let _ = remove_dir_all(&repo);
}

#[test]
fn code_reviewer_verdict_domain_fault_forces_needs_human() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let state = json!({
        "changed_files": ["a.rs"],
        "domain_reports": ["> ⚠️ PIPELINE-FAULT: domain review lane failed after retries — domain 'engine' (files: a.rs): Agent node failed: dead"],
        "findings": []
    });
    let out = run_code_reviewer_script("verdict.py", &state);
    let v = &out["verdict_out"];
    assert_eq!(
        v["verdict"], "NEEDS-HUMAN",
        "a faulted domain lane must force NEEDS-HUMAN: {out}"
    );
    let first = v["attention"][0].as_str().unwrap();
    assert!(
        first.starts_with("PIPELINE-FAULT:"),
        "the fault must lead the attention list: {out}"
    );
}

#[test]
fn code_reviewer_verdict_synthesis_fault_blocks() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    // Keyed off synth_failure, never off findings == [] — the empty
    // findings list here is exactly what a dead synthesis leaves behind.
    let state = json!({
        "changed_files": ["a.rs"],
        "domain_reports": ["clean report. DOMAIN_REVIEW_COMPLETE"],
        "findings": [],
        "synth_failure": "LLM node failed: boom"
    });
    let out = run_code_reviewer_script("verdict.py", &state);
    let v = &out["verdict_out"];
    assert_eq!(
        v["verdict"], "NEEDS-HUMAN",
        "a dead synthesis must block: {out}"
    );
    assert!(
        v["attention"].as_array().unwrap().iter().any(|a| a
            .as_str()
            .unwrap_or("")
            .contains("PIPELINE-FAULT: synthesis failed")),
        "the synthesis fault must be in attention: {out}"
    );
}

#[test]
fn code_reviewer_verdict_verifier_fault_attention() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let state = json!({
        "changed_files": ["a.rs"],
        "domain_reports": ["clean report. DOMAIN_REVIEW_COMPLETE"],
        "findings": [{
            "id": "f1", "severity": "🟡 WARNING", "marker": "",
            "file": "a.rs", "lines": "10", "title": "possible issue",
            "block": "#### possible issue"
        }],
        "verifier_output": "Agent node failed: dead"
    });
    let out = run_code_reviewer_script("verdict.py", &state);
    let v = &out["verdict_out"];
    assert_eq!(
        v["verdict"], "NEEDS-HUMAN",
        "a dead verifier must block: {out}"
    );
    assert!(
        v["attention"].as_array().unwrap().iter().any(|a| a
            .as_str()
            .unwrap_or("")
            .contains("PIPELINE-FAULT: finding verification failed")),
        "the verifier fault must be in attention: {out}"
    );
    let block = v["findings_final"][0]["block"].as_str().unwrap();
    assert!(
        block.contains("(unverified: no verifier verdict returned"),
        "the kept finding must render as unverified: {out}"
    );
}

fn fv_degraded_fault(out: &serde_json::Value) -> Option<String> {
    out["verdict_out"]["attention"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|a| a.as_str())
        .find(|a| a.starts_with("PIPELINE-FAULT: finding verification degraded"))
        .map(str::to_owned)
}

fn fv_soft_note(out: &serde_json::Value) -> Option<String> {
    out["verdict_out"]["attention"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|a| a.as_str())
        .find(|a| a.starts_with("Verifier: ") && a.contains("could not be verified"))
        .map(str::to_owned)
}

#[test]
fn code_reviewer_verdict_fv_duplicate_unknown_faults_count_individually() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    // finding-verifier's crash guard emits every fault entry under the
    // same "unknown" id; an id-indexed dict would collapse them to one.
    // Non-sentinel faults are SOFT: the findings stand unverified with a
    // human-attention note, but the lane is NOT flagged as a re-runnable
    // pipeline fault.
    let entry = json!({
        "id": "unknown",
        "verdict": "UNVERIFIABLE",
        "note": "PIPELINE-FAULT: verdict gate error: x"
    });
    let state = json!({
        "changed_files": ["a.rs"],
        "domain_reports": ["clean report. DOMAIN_REVIEW_COMPLETE"],
        "findings": [],
        "verifier_output": json!([entry, entry]).to_string()
    });
    let out = run_code_reviewer_script("verdict.py", &state);
    assert_eq!(out["verdict_out"]["verdict"], "NEEDS-HUMAN", "{out}");
    assert!(
        fv_degraded_fault(&out).is_none(),
        "crash-guard entries are soft faults, not a degraded lane: {out}"
    );
    let note = fv_soft_note(&out).unwrap_or_else(|| panic!("{out}"));
    assert!(
        note.contains("2 finding(s) could not be verified"),
        "each crash-guard entry must count: {note}"
    );
    let reason = out["verdict_out"]["reason"].as_str().unwrap();
    assert!(
        reason.contains("2 finding(s) unverified (verifier branch fault)"),
        "the reason must count the unverified findings: {out}"
    );
    assert!(
        !reason.contains("pipeline fault(s) recorded"),
        "soft faults must not trip the gauntlet's degraded-run anchor: {out}"
    );
}

#[test]
fn code_reviewer_verdict_fv_parse_fault_forces_needs_human() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    // finding-verifier completes "successfully" with parse_fault's
    // sentinel entry inside the payload — not an "Agent node failed:"
    // banner — so the gate must read the sentinel id as a fault.
    // The sentinel means the verifier verified NOTHING: this is the HARD,
    // lane-degrading path.
    let state = json!({
        "changed_files": ["a.rs"],
        "domain_reports": ["clean report. DOMAIN_REVIEW_COMPLETE"],
        "findings": [{
            "id": "f1", "severity": "🟡 WARNING", "marker": "",
            "file": "a.rs", "lines": "10", "title": "possible issue",
            "block": "#### possible issue"
        }],
        "verifier_output": "FINDING_VERIFIER_RESULTS\n[{\"id\":\"pipeline-fault\",\"verdict\":\"UNVERIFIABLE\",\"evidence\":\"\",\"note\":\"PIPELINE-FAULT: parse failed — findings could not be extracted…\"}]"
    });
    let out = run_code_reviewer_script("verdict.py", &state);
    let v = &out["verdict_out"];
    assert_eq!(
        v["verdict"], "NEEDS-HUMAN",
        "a parse-faulted verifier payload must block: {out}"
    );
    assert!(
        v["reason"]
            .as_str()
            .unwrap()
            .contains("pipeline fault(s) recorded"),
        "the reason must name the fault: {out}"
    );
    let fault = fv_degraded_fault(&out)
        .unwrap_or_else(|| panic!("the degraded-verification fault must be in attention: {out}"));
    assert!(
        fault.contains("the verifier verified nothing"),
        "the fault must state that nothing was verified: {fault}"
    );
    assert!(
        fault.contains("parse failed"),
        "the fault must carry the sentinel's detail: {fault}"
    );
}

#[test]
fn code_reviewer_verdict_fv_lane_fault_forces_needs_human() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    // verify_fault's per-finding entry keeps the real finding id; the
    // fault is recognized by the note's PIPELINE-FAULT prefix.
    // Per-finding faults are SOFT: the finding stands unverified with a
    // human-attention note instead of a lane-degrading pipeline fault
    // (re-running an entire ~1h lane over a few unverified findings is
    // the wrong trade).
    let state = json!({
        "changed_files": ["a.rs"],
        "domain_reports": ["clean report. DOMAIN_REVIEW_COMPLETE"],
        "findings": [{
            "id": "f1", "severity": "🟡 WARNING", "marker": "",
            "file": "a.rs", "lines": "10", "title": "possible issue",
            "block": "#### possible issue"
        }],
        "verifier_output": "[{\"id\":\"f1\",\"verdict\":\"UNVERIFIABLE\",\"evidence\":\"\",\"note\":\"PIPELINE-FAULT: verifier lane failed after retries — LLM node failed: x\"}]"
    });
    let out = run_code_reviewer_script("verdict.py", &state);
    let v = &out["verdict_out"];
    assert_eq!(
        v["verdict"], "NEEDS-HUMAN",
        "a lane-faulted verifier verdict must block: {out}"
    );
    assert!(
        fv_degraded_fault(&out).is_none(),
        "a per-finding fault must not degrade the lane: {out}"
    );
    let note = fv_soft_note(&out)
        .unwrap_or_else(|| panic!("the unverified-findings note must be in attention: {out}"));
    assert!(
        note.contains("verifier lane failed after retries"),
        "the note must carry the verifier's fault detail: {note}"
    );
    let reason = v["reason"].as_str().unwrap();
    assert!(
        reason.contains("1 finding(s) unverified (verifier branch fault)"),
        "the reason must count the unverified finding: {out}"
    );
    assert!(
        !reason.contains("pipeline fault(s) recorded"),
        "soft faults must not trip the gauntlet's degraded-run anchor: {out}"
    );
}

#[test]
fn code_reviewer_verdict_quoted_fault_in_note_body_not_a_fault() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    // PREFIX-anchored on the note field: a verdict whose evidence/note
    // merely QUOTES the marker mid-text is a real verdict, not a fault.
    let state = json!({
        "changed_files": ["a.rs"],
        "domain_reports": ["clean report. DOMAIN_REVIEW_COMPLETE"],
        "findings": [{
            "id": "f1", "severity": "🟢 SUGGESTION", "marker": "",
            "file": "a.rs", "lines": "10", "title": "minor",
            "block": "#### minor"
        }],
        "verifier_output": "[{\"id\":\"f1\",\"verdict\":\"VERIFIED\",\"evidence\":\"the code mentions 'PIPELINE-FAULT:' at line 3\",\"note\":\"mentions PIPELINE-FAULT: mid-text\"}]"
    });
    let out = run_code_reviewer_script("verdict.py", &state);
    let v = &out["verdict_out"];
    assert_eq!(
        v["verdict"], "MERGE-READY",
        "a quoted marker in a verdict body must not read as a fault: {out}"
    );
    assert!(
        fv_degraded_fault(&out).is_none(),
        "no degraded-verification fault may be recorded: {out}"
    );
}

#[test]
fn code_reviewer_verdict_quoted_marker_precedence() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    // PREFIX-anchored fault detection: a clean report that merely QUOTES
    // the banner mid-text must not read as a faulted lane.
    let state = json!({
        "changed_files": ["a.rs"],
        "domain_reports": ["The gate prepends '> ⚠️ PIPELINE-FAULT:' when a lane dies; this slice reviewed that logic and it is correct. DOMAIN_REVIEW_COMPLETE"],
        "findings": []
    });
    let out = run_code_reviewer_script("verdict.py", &state);
    assert_eq!(
        out["verdict_out"]["verdict"], "MERGE-READY",
        "a quoted marker mid-text must not trip the fault check: {out}"
    );
}

#[test]
fn code_reviewer_verdict_happy_path_regression() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let state = json!({
        "changed_files": ["a.rs"],
        "domain_reports": ["clean report. DOMAIN_REVIEW_COMPLETE"],
        "findings": [],
        "verifier_output": "",
        "parse_failure": "",
        "refine_failure": "",
        "aux_failure": "",
        "synth_failure": ""
    });
    let out = run_code_reviewer_script("verdict.py", &state);
    let v = &out["verdict_out"];
    assert_eq!(
        v["verdict"], "MERGE-READY",
        "a clean run must stay MERGE-READY: {out}"
    );
    assert_eq!(
        v["reason"], "no blocking findings and no always-human triggers",
        "the happy-path reason must be byte-compatible: {out}"
    );
}

#[test]
fn code_reviewer_domain_fault_normalizes() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let state = json!({
        "domain_group": {"domain": "engine", "files": ["a.rs"]},
        "domain_report": "Agent node failed: spawn dead\nline2"
    });
    let out = run_code_reviewer_script("domain_fault.py", &state);
    let report = out["domain_report"].as_str().unwrap();
    assert!(
        report.starts_with("> ⚠️ PIPELINE-FAULT: domain review lane failed after retries — "),
        "the banner prefix verdict.py anchors on must be exact: {report}"
    );
    assert!(
        report.contains("domain 'engine' (files: a.rs)"),
        "the fault must name the slice: {report}"
    );
    assert!(
        !report.contains('\n'),
        "the failure detail must be newline-normalized: {report}"
    );
}

#[test]
fn code_reviewer_parse_fault_renders_well_formed() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    // A parse fault dies before facts, so changed_files is empty — the
    // fault verdict must still render as a full report, not the
    // "No changes to review." stub.
    let fault = run_code_reviewer_script(
        "parse_fault.py",
        &json!({"parse_failure": "LLM node failed: x"}),
    );
    let state = json!({
        "changed_files": [],
        "verdict_out": fault["verdict_out"].clone()
    });
    let out = run_code_reviewer_script("render.py", &state);
    let report = out["final_report"].as_str().unwrap();
    assert!(
        report.contains("**Verdict: NEEDS-HUMAN**"),
        "the fault verdict must render: {report}"
    );
    assert!(
        report.contains("PIPELINE-FAULT: parse failed"),
        "the fault reason must render: {report}"
    );
}

#[test]
fn code_reviewer_render_no_changes_regression() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let state = json!({
        "changed_files": [],
        "verdict_out": {
            "verdict": "MERGE-READY",
            "reason": "no blocking findings and no always-human triggers"
        }
    });
    let out = run_code_reviewer_script("render.py", &state);
    assert!(
        out["final_report"]
            .as_str()
            .unwrap()
            .contains("No changes to review."),
        "an empty non-fault diff must keep the stub report: {out}"
    );
}

#[test]
fn code_reviewer_cover_gate_notes_refine_failure() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    // refine_groups' fallback lands in cover_gate with `groups` never set;
    // the deterministic proposal must win and the degradation must be
    // noted for the synthesis prompt.
    let state = json!({
        "changed_files": ["a.rs"],
        "proposed_groups": [{"domain": "engine", "files": ["a.rs"]}],
        "refine_failure": "LLM node failed: z"
    });
    let out = run_code_reviewer_script("cover_gate.py", &state);
    assert_eq!(
        out["group_items"],
        json!([{"domain": "engine", "files": ["a.rs"]}]),
        "the deterministic proposal must be used: {out}"
    );
    assert!(
        out["groups_note"]
            .as_str()
            .unwrap()
            .contains("fell back to the deterministic grouping"),
        "the refine failure must be noted: {out}"
    );
}

#[test]
fn code_reviewer_render_verifier_fault_empty_diff_renders_fault() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    // The verifier fault check is deliberately not gated on a non-empty
    // diff, and verdict.py carries the marker in attention rather than
    // the reason — render.py must not swallow that verdict into the
    // "No changes to review." stub.
    let fault = run_code_reviewer_script(
        "verdict.py",
        &json!({
            "changed_files": [],
            "domain_reports": [],
            "findings": [],
            "verifier_output": "Agent node failed: dead"
        }),
    );
    let state = json!({
        "changed_files": [],
        "verdict_out": fault["verdict_out"].clone()
    });
    let out = run_code_reviewer_script("render.py", &state);
    let report = out["final_report"].as_str().unwrap();
    assert!(
        report.contains("**Verdict: NEEDS-HUMAN**"),
        "the fault verdict must render: {report}"
    );
    assert!(
        report.contains("PIPELINE-FAULT: finding verification failed"),
        "the verifier fault must render: {report}"
    );
    assert!(
        !report.contains("No changes to review."),
        "a fault-degraded verdict must not collapse into the stub: {report}"
    );
}

#[test]
fn code_reviewer_verdict_crash_fails_closed() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    // A truthy non-iterable attention_flags raises TypeError inside main;
    // the guard must still emit a fail-closed verdict.
    let state = json!({"changed_files": ["a.rs"], "attention_flags": 42});
    let out = run_code_reviewer_script("verdict.py", &state);
    let v = &out["verdict_out"];
    assert_eq!(
        v["verdict"], "NEEDS-HUMAN",
        "a crashed verdict gate must fail closed: {out}"
    );
    assert!(
        v["reason"]
            .as_str()
            .unwrap()
            .starts_with("PIPELINE-FAULT: verdict computation error"),
        "the reason must carry the fault prefix render.py anchors on: {out}"
    );
    assert!(
        v["attention"][0]
            .as_str()
            .unwrap()
            .starts_with("PIPELINE-FAULT: verdict script error"),
        "the attention entry must carry the fault prefix: {out}"
    );
}

#[test]
fn code_reviewer_verdict_crash_empty_diff_renders_fault() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    // A crashed verdict gate on an EMPTY diff: render.py's stub bypass is
    // anchored on the "PIPELINE-FAULT:" prefix, so the crash-guard verdict
    // must carry it — otherwise the fail-closed NEEDS-HUMAN collapses into
    // the "No changes to review." stub and never reaches the final report.
    let fault = run_code_reviewer_script(
        "verdict.py",
        &json!({"changed_files": [], "attention_flags": 42}),
    );
    let state = json!({
        "changed_files": [],
        "verdict_out": fault["verdict_out"].clone()
    });
    let out = run_code_reviewer_script("render.py", &state);
    let report = out["final_report"].as_str().unwrap();
    assert!(
        report.contains("**Verdict: NEEDS-HUMAN**"),
        "the crash verdict must render: {report}"
    );
    assert!(
        report.contains("PIPELINE-FAULT: verdict computation error"),
        "the crash reason must render: {report}"
    );
    assert!(
        !report.contains("No changes to review."),
        "a crashed gate on an empty diff must not collapse into the stub: {report}"
    );
}

#[test]
fn code_reviewer_verdict_fault_survives_attention_cap() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    // Faults lead attention and the [:5] cap applies only to the
    // non-fault entries — pack 7 user flags alongside a verifier fault
    // and assert 1 fault + 5 capped flags, fault first.
    let state = json!({
        "changed_files": ["a.rs"],
        "domain_reports": ["clean report. DOMAIN_REVIEW_COMPLETE"],
        "findings": [],
        "verifier_output": "Agent node failed: dead",
        "attention_flags": ["f1", "f2", "f3", "f4", "f5", "f6", "f7"]
    });
    let out = run_code_reviewer_script("verdict.py", &state);
    let v = &out["verdict_out"];
    assert_eq!(
        v["verdict"], "NEEDS-HUMAN",
        "a dead verifier must block: {out}"
    );
    let attention = v["attention"].as_array().unwrap();
    assert_eq!(
        attention.len(),
        6,
        "attention must be 1 uncapped fault + 5 capped flags: {out}"
    );
    assert!(
        attention[0]
            .as_str()
            .unwrap()
            .starts_with("PIPELINE-FAULT: finding verification failed"),
        "the fault must survive the attention cap by leading the list: {out}"
    );
    assert_eq!(
        attention[5], "f5",
        "the cap must apply to the non-fault entries only: {out}"
    );
}

#[test]
fn code_reviewer_cover_gate_crash_fails_closed() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    // A domain-less proposed group raises KeyError while building the
    // fallback grouping; the guard must emit one catch-all group, never
    // an empty review.
    let state = json!({"changed_files": ["a.rs"], "proposed_groups": [{}]});
    let out = run_code_reviewer_script("cover_gate.py", &state);
    assert_eq!(
        out["group_items"],
        json!([{"domain": "all-changes", "files": ["a.rs"]}]),
        "a crashed gate must fall back to a catch-all group: {out}"
    );
    assert!(
        out["groups_note"]
            .as_str()
            .unwrap()
            .contains("cover gate error"),
        "the crash must be noted: {out}"
    );
}

#[test]
fn finding_verifier_verify_fault_normalizes_failure_text() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    // The engine wrote the failure text into `verdict` via verify_one's
    // state_updates before routing here; the marker normalizes it into a
    // schema-conformant UNVERIFIABLE verdict with the authoritative id.
    let state = json!({
        "finding": {"id": "f3", "severity": "🔴 CRITICAL", "path": "a.rs", "lines": "10", "claim": "x"},
        "verdict": "LLM node failed: boom\nline2"
    });
    let out = run_fv_script("verify_fault.py", &state);
    let v = &out["verdict"];
    assert_eq!(v["id"], "f3", "the finding's id must be stamped: {out}");
    assert_eq!(v["verdict"], "UNVERIFIABLE", "{out}");
    assert_eq!(v["evidence"], "", "{out}");
    let note = v["note"].as_str().unwrap();
    assert!(
        note.starts_with("PIPELINE-FAULT: verifier lane failed after retries — "),
        "the note must carry the fault prefix: {note}"
    );
    assert!(
        note.contains("boom") && !note.contains('\n'),
        "the failure detail must be carried, newline-normalized: {note}"
    );
}

#[test]
fn finding_verifier_verify_fault_without_detail_degrades() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    // A `verdict` value that is not the engine's failure string (stale
    // model output here) must degrade to a generic detail — never leak
    // non-fault text into the fault note.
    let state = json!({
        "finding": {"id": "f3"},
        "verdict": "some stale model output"
    });
    let out = run_fv_script("verify_fault.py", &state);
    let v = &out["verdict"];
    assert_eq!(v["id"], "f3", "{out}");
    assert_eq!(v["verdict"], "UNVERIFIABLE", "{out}");
    let note = v["note"].as_str().unwrap();
    assert!(
        note.contains("died without recording a failure detail"),
        "a non-engine detail must be named as missing: {note}"
    );
}

#[test]
fn step_runner_route_review_fault_text_skips_fix_loop() {
    if skip_step_runner_bash_harness() {
        return;
    }
    // The engine's failure text must never be mistaken for review
    // findings — even a 🔴 embedded in the error chain must not spend a
    // fix-loop attempt (the guard sits BEFORE the 🔴 grep).
    let state = json!({
        "review_report": "Agent node failed: reviewer died mid-report: 🔴 CRITICAL",
        "review_attempts": 0,
        "max_review_attempts": 1
    });
    let out = run_step_runner_script("route_review.sh", &state);
    assert_eq!(
        out,
        json!({"_next": "write_handoff"}),
        "a fault report must route straight to the handoff"
    );
}

#[test]
fn step_runner_route_review_critical_finding_still_loops() {
    if skip_step_runner_bash_harness() {
        return;
    }
    // Non-fault routing regression: a real 🔴 report still enters the
    // bounded fix loop exactly as before.
    let state = json!({
        "review_report": "🔴 CRITICAL: bug in a.rs",
        "review_attempts": 0,
        "max_review_attempts": 1
    });
    let out = run_step_runner_script("route_review.sh", &state);
    assert_eq!(out["_next"], "implement", "{out}");
    assert_eq!(out["review_attempts"], 1, "{out}");
    assert_eq!(out["needs_independent_review"], false, "{out}");
    assert!(
        out["fix_instructions"]
            .as_str()
            .unwrap()
            .contains("🔴 CRITICAL: bug in a.rs"),
        "the findings must reach the implementer verbatim: {out}"
    );
}

#[test]
fn step_runner_note_llm_fault_orient_failure() {
    if skip_step_runner_bash_harness() {
        return;
    }
    let state = json!({
        "orient_failure": "LLM node failed: boom",
        "handoff_failure": ""
    });
    let out = run_step_runner_script("note_llm_fault.sh", &state);
    assert_eq!(
        out,
        json!({"fault_note": "PIPELINE-FAULT: orient stage failed — LLM node failed: boom"})
    );
}

#[test]
fn step_runner_note_llm_fault_handoff_failure() {
    if skip_step_runner_bash_harness() {
        return;
    }
    // On success orient_failure holds the node's structured JSON output,
    // which never starts with the engine's "LLM node" prefix — only the
    // handoff fault must be reported.
    let state = json!({
        "orient_failure": "{\"plan_summary\":\"ok\"}",
        "handoff_failure": "LLM node structured-extraction failed: bad schema"
    });
    let out = run_step_runner_script("note_llm_fault.sh", &state);
    assert!(
        out["fault_note"].as_str().unwrap().starts_with(
            "PIPELINE-FAULT: handoff stage failed — LLM node structured-extraction failed:"
        ),
        "{out}"
    );
}

#[test]
fn step_runner_note_llm_fault_clean_path() {
    if skip_step_runner_bash_harness() {
        return;
    }
    let state = json!({
        "orient_failure": "{\"plan_summary\":\"ok\"}",
        "handoff_failure": ""
    });
    let out = run_step_runner_script("note_llm_fault.sh", &state);
    assert_eq!(out, json!({"fault_note": ""}));
}

#[test]
fn step_runner_fault_wiring_preserves_sentinels() {
    use crate::graph::{GraphParser, NodeType};
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/agents/step-runner");
    let graph = GraphParser::new(&dir)
        .load_from_file(dir.join("graph.yaml"))
        .unwrap();

    let NodeType::Agent(implement) = &graph.get_node("implement").unwrap().node_type else {
        panic!("implement must be an agent node")
    };
    assert_eq!(implement.fallback.as_deref(), Some("end_failure"));
    assert_eq!(
        implement.max_attempts, 1,
        "rerunning a coder that died mid-edit against a mutated tree is unsafe — never retried"
    );

    let NodeType::Agent(review) = &graph.get_node("independent_review").unwrap().node_type else {
        panic!("independent_review must be an agent node")
    };
    assert_eq!(review.fallback.as_deref(), Some("write_handoff"));

    // The llm nodes with fallbacks capture their failure text so the
    // fallback path can see why it was reached (the validator's
    // fallback-capture warning — this is what shrank the step-runner
    // warning baseline to zero).
    // orient and write_handoff route their fallbacks through
    // note_llm_fault, which distills the capture into fault_note;
    // edge_case_sweep still falls back to write_handoff, which renders
    // sweep_failure in its prompt.
    for (node_id, key, fallback) in [
        ("orient", "orient_failure", "note_llm_fault"),
        ("edge_case_sweep", "sweep_failure", "write_handoff"),
        ("write_handoff", "handoff_failure", "note_llm_fault"),
    ] {
        let NodeType::Llm(llm) = &graph.get_node(node_id).unwrap().node_type else {
            panic!("{node_id} must be an llm node")
        };
        assert!(
            llm.state_updates
                .as_ref()
                .is_some_and(|u| u.contains_key(key)),
            "{node_id} must capture its failure text into {key}"
        );
        assert_eq!(
            llm.fallback.as_deref(),
            Some(fallback),
            "{node_id} must fall back to {fallback}"
        );
    }

    // note_llm_fault sits on the failure path; its own fallback also
    // lands on end_failure so a broken script can never strand the step.
    let note_node = graph.get_node("note_llm_fault").unwrap();
    let NodeType::Script(note) = &note_node.node_type else {
        panic!("note_llm_fault must be a script node")
    };
    assert_eq!(note_node.next_target(), Some("end_failure"));
    assert_eq!(note.fallback.as_deref(), Some("end_failure"));

    // write_handoff must teach the review-fault flag: a review_report
    // holding the engine's failure text is "review DID NOT RUN", flagged
    // prominently — never presented as findings.
    let NodeType::Llm(handoff) = &graph.get_node("write_handoff").unwrap().node_type else {
        panic!("write_handoff must be an llm node")
    };
    assert!(
        handoff
            .instructions
            .as_ref()
            .is_some_and(|i| i.contains("Agent node failed:")),
        "write_handoff instructions must handle the review-fault text"
    );
    // Same treatment for the sweep fault: sweep_failure is interpolated
    // in the prompt and the instructions teach the "LLM node" anchor.
    assert!(
        handoff.prompt.contains("{{sweep_failure}}"),
        "write_handoff prompt must surface the sweep capture"
    );
    assert!(
        handoff
            .instructions
            .as_ref()
            .is_some_and(|i| i.contains("LLM node")),
        "write_handoff instructions must handle the sweep-fault text"
    );

    // end_failure renders sensibly when reached via implement's fallback:
    // STEP_FAILED leads, and every interpolated key has an initial_state
    // default (coder_result carries the failure text via state_updates).
    let NodeType::End(end) = &graph.get_node("end_failure").unwrap().node_type else {
        panic!("end_failure must be an end node")
    };
    assert!(
        end.output.starts_with("STEP_FAILED"),
        "the sentinel must lead the output: {}",
        end.output
    );
    assert!(
        end.output.contains("{{fault_note}}"),
        "end_failure must render the distilled fault note: {}",
        end.output
    );
    for chunk in end.output.split("{{").skip(1) {
        let key = chunk.split("}}").next().unwrap().trim();
        assert!(
            graph.initial_state.contains_key(key),
            "end_failure interpolates '{key}' which has no initial_state default"
        );
    }
}

#[test]
fn deep_research_combine_findings_happy_path_unchanged() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let state = json!({
        "questions": ["Q1", "Q2"],
        "question_findings": ["finding one", "finding two"],
        "pipeline_faults": []
    });
    let out = run_deep_research_script("combine_findings.py", &state);
    assert_eq!(
        out,
        json!({
            "findings": "## Q1\n\nfinding one\n\n## Q2\n\nfinding two",
            "pipeline_faults": []
        })
    );
}

#[test]
fn info_mcp_server_errors_when_unconfigured_or_not_running() {
    let ctx = RequestContext::new(mcp_app_state(&["gh"]), WorkingMode::Cmd);

    let err = run_async(ctx.mcp_server_info("nope")).unwrap_err();
    assert!(err.to_string().contains("not configured"), "got: {err}");

    let err = run_async(ctx.mcp_server_info("gh")).unwrap_err();
    assert!(err.to_string().contains("not running"), "got: {err}");
}

#[test]
fn info_mcp_server_reports_missing_secrets_for_a_blocked_server() {
    let ctx = blocked_mcp_ctx();

    let err = run_async(ctx.mcp_server_info("lacks")).unwrap_err();

    assert_eq!(err.to_string(), lacks_message(&ctx));
}

/// `debris_exclude` is optional and "empty means none" for every shape
/// the wrappers accept: a missing key, `""`, `"  "`, `"[]"` and `[]` all
/// leave the plan file in the diff, while an empty *element* inside a list is
/// not an empty exclude but a malformed one and takes the fail-closed path.
#[test]
fn usage_probe_debris_exclude_empty_string_and_missing_key_mean_no_exclude() {
    if !cmd_available("python3") || !cmd_available("git") {
        eprintln!("skipping: python3 or git not available");
        return;
    }
    let repo = utils::temp_file("-debris-wrapper-exclude-empty-", "");
    create_dir_all(repo.join("plans")).unwrap();
    let repo_str = repo.to_string_lossy().to_string();
    debris_git(&repo, &["init", "-q", "-b", "main"]);
    write(repo.join("base.txt"), "base\n").unwrap();
    debris_git(&repo, &["add", "."]);
    debris_git(&repo, &["commit", "-qm", "base"]);
    write(repo.join("plans/x.md"), format!("a {} b\n", '\u{2014}')).unwrap();
    debris_git(&repo, &["add", "."]);

    let mut gauntlet_state = json!({"project_dir": repo_str, "diff_spec_resolved": "worktree"});
    let mut adversary_state =
        json!({"project_dir": repo_str, "diff_spec": "staged", "pipeline_faults": []});
    let with = |state: &serde_json::Value, exclude: Option<&serde_json::Value>| {
        let mut s = state.clone();
        if let Some(e) = exclude {
            s["debris_exclude"] = e.clone();
        }
        s
    };
    for exclude in [
        None,
        Some(json!("")),
        Some(json!("  ")),
        Some(json!("[]")),
        Some(json!([])),
    ] {
        let gauntlet =
            run_gauntlet_script("debris_lint.py", &with(&gauntlet_state, exclude.as_ref()));
        assert_eq!(
            gauntlet["debris_findings"][0]["path"], "plans/x.md",
            "gauntlet debris_exclude={exclude:?} must exclude nothing: {gauntlet}"
        );
        assert!(gauntlet.get("debris_error").is_none(), "{gauntlet}");
        let adversary =
            run_adversary_script("debris_lint.py", &with(&adversary_state, exclude.as_ref()));
        assert_eq!(
            adversary["debris_findings"][0]["path"], "plans/x.md",
            "adversary debris_exclude={exclude:?} must exclude nothing: {adversary}"
        );
        assert!(
            adversary["pipeline_faults"]
                .as_array()
                .is_none_or(Vec::is_empty),
            "{adversary}"
        );
    }

    gauntlet_state["debris_exclude"] = json!(["plans", ""]);
    adversary_state["debris_exclude"] = json!(["plans", ""]);
    let gauntlet = run_gauntlet_script("debris_lint.py", &gauntlet_state);
    assert_eq!(gauntlet["debris_findings"], json!([]), "{gauntlet}");
    assert!(
        gauntlet["debris_error"]
            .as_str()
            .is_some_and(|e| e.starts_with("debris lint crashed: ") && e.contains("''")),
        "an empty element is malformed, not an empty exclude: {gauntlet}"
    );
    let adversary = run_adversary_script("debris_lint.py", &adversary_state);
    assert_eq!(adversary["debris_findings"], json!([]), "{adversary}");
    assert!(
        adversary["pipeline_faults"][0]
            .as_str()
            .is_some_and(|f| f.starts_with("PIPELINE-FAULT: debris lint crashed -- ")),
        "{adversary}"
    );
    let _ = remove_dir_all(&repo);
}

fn gauntlet_happy_state() -> serde_json::Value {
    json!({
        "code_review_results": ["**Verdict: MERGE-READY**"],
        "adversary_results": ["ADVERSARIAL_REVIEW: CONFORMS"],
        "security_results": [],
        "probe_results": []
    })
}

#[test]
fn gauntlet_verdict_gate_debris_row_green_blocked_and_skipped() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let mut state = gauntlet_happy_state();
    state["debris_findings"] = json!([]);
    state["debris_summary"] = json!("debris: clean (12 added line(s) scanned)");
    let out = run_gauntlet_script("verdict_gate.py", &state);
    assert_eq!(out["gauntlet_verdict"], "PASS", "{out}");
    assert!(
        out["gauntlet_report"]
            .as_str()
            .unwrap()
            .contains("| debris | GREEN | debris: clean (12 added line(s) scanned) |"),
        "{out}"
    );

    let mut state = gauntlet_happy_state();
    state["debris_findings"] = json!([{
        "path": "src/x.rs", "line": 3, "rule": "non-ascii-punctuation",
        "excerpt": "// a -- b", "fix": "replace U+2014 (em dash) with -- or a comma"
    }]);
    state["debris_summary"] =
        json!("debris: 1 hit(s) in 1 file(s), 0 debris-exempt line(s), 3 added line(s) scanned");
    let out = run_gauntlet_script("verdict_gate.py", &state);
    assert_eq!(out["gauntlet_verdict"], "BLOCKED", "{out}");
    let report = out["gauntlet_report"].as_str().unwrap();
    assert!(
        report.contains(
            "| debris | BLOCKED | 1 hit(s); debris: 1 hit(s) in 1 file(s), 0 debris-exempt line(s), 3 added line(s) scanned |"
        ),
        "the hit row carries the lint summary so a truncation record reaches the report: {report}"
    );
    assert!(
        report.contains(
            "- debris: Implementation debris -- src/x.rs:3 -- non-ascii-punctuation: // a -- b -- fix: replace U+2014 (em dash) with -- or a comma"
        ),
        "each finding must be a lane-prefixed blocker line: {report}"
    );
    assert_eq!(out["gauntlet_incomplete_line"], "", "{out}");

    let out = run_gauntlet_script("verdict_gate.py", &gauntlet_happy_state());
    assert_eq!(out["gauntlet_verdict"], "PASS", "{out}");
    assert!(
        out["gauntlet_report"]
            .as_str()
            .unwrap()
            .contains("| debris | SKIPPED | lint did not run |"),
        "{out}"
    );
}

#[test]
fn gauntlet_verdict_gate_debris_crash_is_a_pipeline_fault_and_incomplete() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let mut state = gauntlet_happy_state();
    state["debris_findings"] = json!([]);
    state["debris_summary"] = json!("");
    state["debris_error"] = json!("debris lint crashed: boom");
    let out = run_gauntlet_script("verdict_gate.py", &state);
    assert_eq!(out["gauntlet_verdict"], "BLOCKED", "{out}");
    let report = out["gauntlet_report"].as_str().unwrap();
    assert!(
        report.contains("| debris | BLOCKED | PIPELINE-FAULT (debris lint crashed) |"),
        "{report}"
    );
    assert!(
        report.contains("- debris: PIPELINE-FAULT -- debris lint crashed: boom"),
        "{report}"
    );
    assert!(
        report.contains("## Review incomplete\n- debris: debris lint crashed: boom"),
        "{report}"
    );
    assert_eq!(
        out["gauntlet_incomplete_line"], "\nGAUNTLET_REVIEW_INCOMPLETE: debris",
        "{out}"
    );
}

#[test]
fn adversary_verdict_debris_hits_force_diverges() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let mut state = json!({
        "pipeline_faults": [],
        "crit_verdicts": [
            {"id": "c1", "text": "does X", "status": "MET",
             "evidence": "src/x.rs:1 + test src/x.rs:99", "complaint": ""}
        ],
        "extra_complaints": [],
        "observations": "",
        "exec_results": [{"cmd": "cargo test", "exit": 0, "duration_s": 1.0, "tail": "ok"}],
        "debris_findings": []
    });
    let out = run_adversary_script("verdict.py", &state);
    assert!(
        out["adv_report"]
            .as_str()
            .unwrap()
            .starts_with("ADVERSARIAL_REVIEW: CONFORMS"),
        "no debris keeps CONFORMS: {out}"
    );

    state["debris_findings"] = json!([{
        "path": "docs/a.md", "line": 9, "rule": "planning-artefact",
        "excerpt": "closed under TASK-7", "fix": "drop 'TASK-7'; state the reason in code terms"
    }]);
    let out = run_adversary_script("verdict.py", &state);
    let report = out["adv_report"].as_str().unwrap();
    let header = report.split("Complaints:").next().unwrap();
    assert!(
        header.starts_with("ADVERSARIAL_REVIEW: DIVERGES"),
        "{report}"
    );
    assert!(
        header.contains("1 implementation-debris hit(s) (fail-closed"),
        "{report}"
    );
    assert!(
        !header.contains("degraded run") && !header.contains("criterion check(s) died"),
        "a debris-only DIVERGES must not read as a degraded run: {report}"
    );
    assert_eq!(
        report.lines().nth(2),
        Some("Debris: no summary recorded (the lint did not run)"),
        "DIVERGES carries the Debris: line too: {report}"
    );
    assert!(
        report.contains(
            "1. Implementation debris -- docs/a.md:9 -- planning-artefact: closed under TASK-7 -- fix: drop 'TASK-7'; state the reason in code terms"
        ),
        "{report}"
    );

    // The summary is where a truncated run says how many hits were kept.
    state["debris_summary"] = json!(
        "debris: 230 hit(s) (first 200 kept) in 4 file(s), 0 debris-exempt line(s), 900 added line(s) scanned"
    );
    let out = run_adversary_script("verdict.py", &state);
    let report = out["adv_report"].as_str().unwrap();
    assert_eq!(
        report.lines().nth(2),
        Some(
            "Debris: 230 hit(s) (first 200 kept) in 4 file(s), 0 debris-exempt line(s), 900 added line(s) scanned"
        ),
        "{report}"
    );
    assert_eq!(report.lines().nth(3), Some("Complaints:"), "{report}");

    // The faulted and no-criteria branches carry the Debris: line too, so
    // every verdict shape shows whether the lint ran.
    let summary = "Debris: 230 hit(s) (first 200 kept) in 4 file(s), 0 debris-exempt line(s), 900 added line(s) scanned";
    state["pipeline_faults"] = json!(["PIPELINE-FAULT: holistic pass died"]);
    let out = run_adversary_script("verdict.py", &state);
    let report = out["adv_report"].as_str().unwrap();
    assert!(
        report.starts_with("ADVERSARIAL_REVIEW: DIVERGES"),
        "{report}"
    );
    assert!(
        report.lines().nth(1).unwrap().contains("degraded run"),
        "{report}"
    );
    assert_eq!(report.lines().nth(2), Some(summary), "{report}");
    assert_eq!(report.lines().nth(3), Some("Complaints:"), "{report}");

    state["pipeline_faults"] = json!([]);
    state["crit_verdicts"] = json!([]);
    let out = run_adversary_script("verdict.py", &state);
    let report = out["adv_report"].as_str().unwrap();
    assert_eq!(
        report.lines().nth(1),
        Some("Criteria: none provided."),
        "{report}"
    );
    assert_eq!(report.lines().nth(2), Some(summary), "{report}");
    assert_eq!(report.lines().nth(3), Some("Complaints:"), "{report}");
}

#[test]
fn usage_probe_gauntlet_debris_row_lists_one_blocker_per_finding_in_order() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let mut state = gauntlet_happy_state();
    state["debris_findings"] = json!([
        {"path": "a.rs", "line": 1, "rule": "non-ascii-punctuation", "excerpt": "x", "fix": "f1"},
        {"path": "a.rs", "line": 9, "rule": "planning-artefact", "excerpt": "y", "fix": "f2"},
        {"path": "docs/b.md", "line": 4, "rule": "planning-artefact", "excerpt": "z", "fix": "f3"},
    ]);
    state["debris_summary"] =
        json!("debris: 3 hit(s) in 2 file(s), 0 debris-exempt line(s), 20 added line(s) scanned");
    let out = run_gauntlet_script("verdict_gate.py", &state);
    assert_eq!(out["gauntlet_verdict"], "BLOCKED", "{out}");
    assert_eq!(
        out["gauntlet_incomplete_line"], "",
        "hits are not a crash: {out}"
    );
    let report = out["gauntlet_report"].as_str().unwrap();
    assert!(
        report.contains("| debris | BLOCKED | 3 hit(s); debris: 3 hit(s) in 2 file(s), "),
        "{report}"
    );
    let blockers: Vec<&str> = report
        .lines()
        .filter(|l| l.starts_with("- debris: Implementation debris -- "))
        .collect();
    assert_eq!(
        blockers,
        vec![
            "- debris: Implementation debris -- a.rs:1 -- non-ascii-punctuation: x -- fix: f1",
            "- debris: Implementation debris -- a.rs:9 -- planning-artefact: y -- fix: f2",
            "- debris: Implementation debris -- docs/b.md:4 -- planning-artefact: z -- fix: f3",
        ],
        "one blocker per finding, in finding order: {report}"
    );
    assert!(
        !report.contains("\n- Implementation debris -- "),
        "no debris blocker may escape the `<lane>: <text>` grammar: {report}"
    );
}

#[test]
fn usage_probe_adversary_debris_complaints_follow_red_runs_with_both_header_notes() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let state = json!({
        "pipeline_faults": [],
        "crit_verdicts": [
            {"id": "c1", "text": "does X", "status": "MET",
             "evidence": "src/x.rs:1 + test src/x.rs:99", "complaint": ""}
        ],
        "extra_complaints": [],
        "observations": "",
        "exec_results": [{"cmd": "cargo test", "exit": 1, "duration_s": 1.0, "tail": "FAILED"}],
        "debris_findings": [
            {"path": "docs/a.md", "line": 9, "rule": "planning-artefact",
             "excerpt": "closed under TASK-7", "fix": "drop 'TASK-7'"},
            {"path": "src/b.rs", "line": 2, "rule": "non-ascii-punctuation",
             "excerpt": "a -- b", "fix": "use --"}
        ]
    });
    let out = run_adversary_script("verdict.py", &state);
    let report = out["adv_report"].as_str().unwrap();
    let header = report.split("Complaints:").next().unwrap();
    assert!(
        header.starts_with("ADVERSARIAL_REVIEW: DIVERGES"),
        "{report}"
    );
    assert!(
        header.contains("1 red verification run(s) (fail-closed)")
            && header.contains("2 implementation-debris hit(s) (fail-closed"),
        "a red run and debris are two distinct header notes, never folded: {report}"
    );
    let complaints: Vec<&str> = report
        .lines()
        .filter(|l| l.len() > 2 && l.as_bytes()[0].is_ascii_digit() && l[1..].starts_with(". "))
        .collect();
    assert_eq!(complaints.len(), 3, "{report}");
    assert!(
        complaints[0].starts_with("1. Verification run `cargo test`"),
        "red runs come first: {report}"
    );
    assert_eq!(
        complaints[1],
        "2. Implementation debris -- docs/a.md:9 -- planning-artefact: closed under TASK-7 -- fix: drop 'TASK-7'"
    );
    assert_eq!(
        complaints[2],
        "3. Implementation debris -- src/b.rs:2 -- non-ascii-punctuation: a -- b -- fix: use --"
    );
}

#[test]
fn gauntlet_verdict_gate_malformed_debris_findings_never_pass() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    for (fixture, row, blocker) in [
        (
            json!(["x"]),
            "| debris | BLOCKED | malformed findings (1 non-dict item(s)) |",
            "- debris: PIPELINE-FAULT -- malformed debris_findings (1 non-dict item(s)) -- never a pass",
        ),
        (
            json!([{"path": "a.md", "line": 1, "rule": "r", "excerpt": "e", "fix": "f"}, 7, null]),
            "| debris | BLOCKED | malformed findings (2 non-dict item(s)) |",
            "- debris: PIPELINE-FAULT -- malformed debris_findings (2 non-dict item(s)) -- never a pass",
        ),
        (
            json!({"a": 1}),
            "| debris | BLOCKED | malformed findings (non-list) |",
            "- debris: PIPELINE-FAULT -- malformed debris_findings (non-list) -- never a pass",
        ),
        // Falsy non-lists are shapes the lint never emits: they must not
        // read as "no findings" the way `null` and `[]` do.
        (
            json!(""),
            "| debris | BLOCKED | malformed findings (non-list) |",
            "- debris: PIPELINE-FAULT -- malformed debris_findings (non-list) -- never a pass",
        ),
        (
            json!(false),
            "| debris | BLOCKED | malformed findings (non-list) |",
            "- debris: PIPELINE-FAULT -- malformed debris_findings (non-list) -- never a pass",
        ),
        (
            json!(0),
            "| debris | BLOCKED | malformed findings (non-list) |",
            "- debris: PIPELINE-FAULT -- malformed debris_findings (non-list) -- never a pass",
        ),
        (
            json!({}),
            "| debris | BLOCKED | malformed findings (non-list) |",
            "- debris: PIPELINE-FAULT -- malformed debris_findings (non-list) -- never a pass",
        ),
    ] {
        let mut state = gauntlet_happy_state();
        state["debris_findings"] = fixture.clone();
        state["debris_summary"] = json!("debris: clean (1 added line(s) scanned)");
        let out = run_gauntlet_script("verdict_gate.py", &state);
        assert_eq!(out["gauntlet_verdict"], "BLOCKED", "{fixture}: {out}");
        let report = out["gauntlet_report"].as_str().unwrap();
        assert!(report.contains(row), "{fixture}: {report}");
        assert!(report.contains(blocker), "{fixture}: {report}");
        assert!(
            report
                .lines()
                .filter(|l| l.starts_with("- ") && l.contains("debris"))
                .all(|l| l.starts_with("- debris: ")),
            "{fixture}: every debris blocker keeps the `<lane>: <text>` grammar: {report}"
        );
        assert!(
            !report.contains("| debris | GREEN |"),
            "{fixture}: a clean summary beside unrenderable findings is not green: {report}"
        );
        // A shape the lint never emits is a pipeline fault: the lane is
        // incomplete, so the caller re-runs rather than hands it to the coder.
        assert_eq!(
            out["gauntlet_incomplete_line"], "\nGAUNTLET_REVIEW_INCOMPLETE: debris",
            "{fixture}: {out}"
        );
        assert!(
            report.contains(&format!(
                "## Review incomplete\n- debris: malformed debris_findings ({})",
                row.trim_start_matches("| debris | BLOCKED | malformed findings (")
                    .trim_end_matches(") |")
            )),
            "{fixture}: {report}"
        );
    }

    // Real hits are the coder's to fix: the lane completed and is not incomplete.
    let mut state = gauntlet_happy_state();
    state["debris_findings"] = json!([
        {"path": "a.md", "line": 1, "rule": "non-ascii-punctuation", "excerpt": "e", "fix": "f"}
    ]);
    state["debris_summary"] =
        json!("debris: 1 hit(s) in 1 file(s), 0 debris-exempt line(s), 1 added line(s) scanned");
    let out = run_gauntlet_script("verdict_gate.py", &state);
    assert_eq!(out["gauntlet_verdict"], "BLOCKED", "{out}");
    assert_eq!(out["gauntlet_incomplete_line"], "", "{out}");
    let report = out["gauntlet_report"].as_str().unwrap();
    assert!(
        report.contains("| debris | BLOCKED | 1 hit(s); debris: 1 hit(s) in 1 file(s), "),
        "{report}"
    );
    assert!(!report.contains("## Review incomplete"), "{report}");

    // Without a summary string the row is the bare count; with one, the
    // lint's own truncation record travels on the row.
    state["debris_summary"] = json!(null);
    let out = run_gauntlet_script("verdict_gate.py", &state);
    let report = out["gauntlet_report"].as_str().unwrap();
    assert!(
        report.contains("| debris | BLOCKED | 1 hit(s) |"),
        "{report}"
    );
    state["debris_findings"] = json!(vec![
        json!({"path": "a.md", "line": 1, "rule": "non-ascii-punctuation", "excerpt": "e", "fix": "f"});
        200
    ]);
    state["debris_summary"] = json!(
        "debris: 230 hit(s) (first 200 kept) in 1 file(s), 0 debris-exempt line(s), 230 added line(s) scanned"
    );
    let out = run_gauntlet_script("verdict_gate.py", &state);
    let report = out["gauntlet_report"].as_str().unwrap();
    assert!(
        report.contains(
            "| debris | BLOCKED | 200 hit(s); debris: 230 hit(s) (first 200 kept) in 1 file(s), "
        ),
        "{report}"
    );
}

#[test]
fn adversary_verdict_debris_import_failure_is_a_complaint_not_the_crash_stub() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    // A copy outside assets/agents/adversary/scripts cannot resolve
    // ../../.shared, which is exactly the broken-install shape.
    let dir = utils::temp_file("-debris-orphan-verdict-", "");
    create_dir_all(&dir).unwrap();
    let script = dir.join("verdict.py");
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/agents/adversary/scripts/verdict.py"),
        &script,
    )
    .unwrap();
    let run = |state: serde_json::Value| -> String {
        let out = Command::new("python3")
            .arg(&script)
            .env("GRAPH_STATE", state.to_string())
            .env_remove("GRAPH_STATE_FILE")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        v["adv_report"].as_str().unwrap().to_string()
    };
    let met = json!([{"id": "c1", "text": "does X", "status": "MET",
                      "evidence": "src/x.rs:1 + test src/x.rs:99", "complaint": ""}]);

    let report = run(json!({
        "crit_verdicts": met, "exec_results": [],
        "debris_findings": [{"path": "a.md", "line": 1, "rule": "r", "excerpt": "e", "fix": "f"}]
    }));
    assert!(
        report.starts_with("ADVERSARIAL_REVIEW: DIVERGES"),
        "{report}"
    );
    assert!(
        !report.contains("verdict computation error"),
        "an unresolvable shared module must not collapse the report: {report}"
    );
    assert!(
        report.contains("1 implementation-debris hit(s) (fail-closed"),
        "{report}"
    );
    assert!(
        report.contains(
            "1. Implementation debris lint unavailable: No module named 'debris' -- fail-closed"
        ),
        "{report}"
    );
    assert!(report.contains("Verification runs:"), "{report}");

    let report = run(json!({"crit_verdicts": met, "exec_results": [], "debris_findings": []}));
    assert!(
        report.starts_with("ADVERSARIAL_REVIEW: CONFORMS"),
        "no findings means the shared module is never imported: {report}"
    );
    let _ = remove_dir_all(&dir);

    let out = run_adversary_script(
        "verdict.py",
        &json!({"crit_verdicts": met, "exec_results": [], "debris_findings": ["x"]}),
    );
    let report = out["adv_report"].as_str().unwrap();
    assert!(
        report.starts_with("ADVERSARIAL_REVIEW: DIVERGES"),
        "{report}"
    );
    assert!(
        report.contains(
            "1. Implementation debris findings malformed (list with 1 non-dict item(s)) -- fail-closed"
        ),
        "{report}"
    );

    // Falsy non-lists are shapes the lint never emits: like the gauntlet
    // gate, only `null` and `[]` read as no findings.
    for (fixture, shape) in [
        (json!({"a": 1}), "dict"),
        (json!(""), "str"),
        (json!(false), "bool"),
        (json!(0), "int"),
    ] {
        let out = run_adversary_script(
            "verdict.py",
            &json!({"crit_verdicts": met, "exec_results": [], "debris_findings": fixture}),
        );
        let report = out["adv_report"].as_str().unwrap();
        assert!(
            report.starts_with("ADVERSARIAL_REVIEW: DIVERGES")
                && report.contains(&format!(
                    "1. Implementation debris findings malformed ({shape}, not a list) -- fail-closed"
                )),
            "the adversary applies the gate's non-list predicate to {fixture}: {report}"
        );
    }
}

#[test]
fn gauntlet_debris_fault_marks_a_killed_lint_as_incomplete() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let marker = run_gauntlet_script(
        "debris_fault.py",
        &json!({"last_script_error": "script 'debris_lint' failed: timed out\nafter 120s"}),
    );
    assert_eq!(marker["debris_findings"], json!([]), "{marker}");
    assert_eq!(marker["debris_summary"], "", "{marker}");
    assert_eq!(
        marker["debris_error"],
        "debris lint node killed: script 'debris_lint' failed: timed out after 120s",
        "{marker}"
    );
    assert_eq!(
        marker["last_script_error"], "",
        "the engine detail is consumed, never left for a later node: {marker}"
    );

    let mut state = gauntlet_happy_state();
    for (key, value) in marker.as_object().unwrap() {
        state[key] = value.clone();
    }
    let out = run_gauntlet_script("verdict_gate.py", &state);
    assert_eq!(out["gauntlet_verdict"], "BLOCKED", "{out}");
    assert_eq!(
        out["gauntlet_incomplete_line"], "\nGAUNTLET_REVIEW_INCOMPLETE: debris",
        "{out}"
    );
    let report = out["gauntlet_report"].as_str().unwrap();
    assert!(
        report.contains("| debris | BLOCKED | PIPELINE-FAULT (debris lint crashed) |"),
        "{report}"
    );
    assert!(
        report.contains(
            "- debris: PIPELINE-FAULT -- debris lint node killed: script 'debris_lint' failed"
        ),
        "{report}"
    );

    let bare = run_gauntlet_script("debris_fault.py", &json!({}));
    assert_eq!(
        bare["debris_error"], "debris lint node killed: (no engine detail recorded)",
        "{bare}"
    );
    let long = run_gauntlet_script(
        "debris_fault.py",
        &json!({"last_script_error": "x".repeat(900)}),
    );
    let detail = long["debris_error"].as_str().unwrap();
    assert!(
        detail.ends_with("...") && detail.len() < 600,
        "long engine detail is truncated: {}",
        detail.len()
    );
}

/// The lint runs inside whatever environment the operator launched coyote
/// from: a diff-tool env var, a pager, GIT_DIFF_OPTS, and a blank or
/// absent gauntlet spec must not change what is scanned, and a spec
/// carrying shell metacharacters is one git argument, never a shell line.
#[test]
fn usage_probe_debris_lint_ignores_diff_env_and_defaults_the_gauntlet_spec_to_worktree() {
    if !cmd_available("python3") || !cmd_available("git") {
        eprintln!("skipping: python3 or git not available");
        return;
    }
    let repo = utils::temp_file("-debris-env-", "");
    create_dir_all(&repo).unwrap();
    let repo_str = repo.to_string_lossy().to_string();
    debris_git(&repo, &["init", "-q", "-b", "main"]);
    write(repo.join("notes.md"), "clean\n").unwrap();
    debris_git(&repo, &["add", "."]);
    debris_git(&repo, &["commit", "-qm", "base"]);
    write(repo.join("staged.md"), format!("staged {}\n", '\u{2014}')).unwrap();
    debris_git(&repo, &["add", "staged.md"]);
    write(
        repo.join("notes.md"),
        format!("clean\nunstaged {}\n", '\u{2026}'),
    )
    .unwrap();
    let both = vec![("notes.md".to_string(), 2), ("staged.md".to_string(), 1)];

    let fake_tool = repo.join("fake-diff.sh");
    write(&fake_tool, "#!/bin/sh\necho EXTERNAL-DIFF-RAN\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake_tool, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let cli = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/agents/.shared/debris.py");
    let out = Command::new("python3")
        .arg(&cli)
        .arg(&repo_str)
        .arg("worktree")
        .env("GIT_EXTERNAL_DIFF", &fake_tool)
        .env("GIT_PAGER", "false")
        .env("PAGER", "false")
        .env("GIT_DIFF_OPTS", "-u0")
        .env("GIT_CONFIG_COUNT", "2")
        .env("GIT_CONFIG_KEY_0", "diff.external")
        .env("GIT_CONFIG_VALUE_0", &fake_tool)
        .env("GIT_CONFIG_KEY_1", "diff.noprefix")
        .env("GIT_CONFIG_VALUE_1", "true")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains("EXTERNAL-DIFF-RAN")
            && stdout.contains("Implementation debris -- notes.md:2 -- ")
            && stdout.contains("Implementation debris -- staged.md:1 -- ")
            && stdout.contains("debris: 2 hit(s) in 2 file(s)"),
        "env-level diff tooling must not reach the lint's git call:\n{stdout}"
    );

    for state in [
        json!({"project_dir": repo_str}),
        json!({"project_dir": repo_str, "diff_spec": ""}),
        json!({"project_dir": repo_str, "diff_spec": null}),
        json!({"project_dir": repo_str, "diff_spec": " worktree "}),
    ] {
        let out = run_gauntlet_script("debris_lint.py", &state);
        let mut got = debris_paths(&out);
        got.sort();
        assert_eq!(
            got, both,
            "gauntlet state {state} defaults to the worktree diff: {out}"
        );
    }

    let hostile = "main;echo pwned > pwned.txt";
    let out = run_gauntlet_script(
        "debris_lint.py",
        &json!({"project_dir": repo_str, "diff_spec_resolved": hostile}),
    );
    let err = out["debris_error"].as_str().unwrap_or_default();
    assert!(
        err.contains(&format!("bad revision '{hostile}'")),
        "the whole spec is one git argument: {out}"
    );
    assert!(
        !repo.join("pwned.txt").exists(),
        "a spec never reaches a shell"
    );
    let _ = remove_dir_all(&repo);
}

/// The gate only needs the shared module when there are findings to
/// render; an unresolvable `.shared` must degrade the `debris` row to a
/// named PIPELINE-FAULT, not collapse the whole gate into its crash stub.
#[test]
fn gauntlet_verdict_gate_debris_import_failure_blocks_the_row_not_the_gate() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let dir = utils::temp_file("-debris-orphan-gate-", "");
    create_dir_all(&dir).unwrap();
    let script = dir.join("verdict_gate.py");
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("assets/agents/review-gauntlet/scripts/verdict_gate.py"),
        &script,
    )
    .unwrap();
    let run = |state: serde_json::Value| -> serde_json::Value {
        let out = Command::new("python3")
            .arg(&script)
            .env("GRAPH_STATE", state.to_string())
            .env_remove("GRAPH_STATE_FILE")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    };

    let mut state = gauntlet_happy_state();
    state["debris_findings"] =
        json!([{"path": "a.md", "line": 1, "rule": "r", "excerpt": "e", "fix": "f"}]);
    state["debris_summary"] = json!("debris: 1 hit(s) in 1 file(s)");
    let out = run(state);
    assert_eq!(out["gauntlet_verdict"], "BLOCKED", "{out}");
    let report = out["gauntlet_report"].as_str().unwrap();
    assert!(
        !report.contains("verdict gate error"),
        "the import failure must not reach the crash stub: {report}"
    );
    assert!(
        report.contains("| code-review | GREEN | MERGE-READY |")
            && report.contains("| debris | BLOCKED | lint module unavailable |"),
        "the other lanes still render: {report}"
    );
    assert!(
        report.contains(
            "- debris: PIPELINE-FAULT -- lint module unavailable: No module named 'debris' -- never a pass"
        ),
        "the blocker carries the same PIPELINE-FAULT token as the crash branch: {report}"
    );
    assert!(
        report.contains(
            "## Review incomplete\n- debris: lint module unavailable: No module named 'debris'"
        ),
        "{report}"
    );
    assert_eq!(
        out["gauntlet_incomplete_line"], "\nGAUNTLET_REVIEW_INCOMPLETE: debris",
        "{out}"
    );

    let mut state = gauntlet_happy_state();
    state["debris_findings"] = json!([]);
    state["debris_summary"] = json!("debris: clean (4 added line(s) scanned)");
    let out = run(state);
    assert_eq!(
        out["gauntlet_verdict"], "PASS",
        "no findings means the shared module is never imported: {out}"
    );
    let _ = remove_dir_all(&dir);
}

/// The engine records `last_script_error` as `script '<node>' failed: ...`
/// on a script fallback; that names the dead stage directly and must win
/// over the presence heuristics, which only apply without it.
#[test]
fn adversary_pipeline_fault_reads_the_engine_script_error_before_guessing() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let script = read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("assets/agents/adversary/scripts/pipeline_fault.py"),
    )
    .unwrap();
    assert!(
        script.contains("last_script_error") && !script.contains("writes NOTHING"),
        "the docstring must describe the engine's last_script_error write"
    );

    // Heuristics alone would blame debris_lint here (exec_results is set).
    let out = run_adversary_script(
        "pipeline_fault.py",
        &json!({
            "last_script_error": "script 'run_checks' failed: timed out\nafter 10s",
            "diff_text": "diff --git a/x b/x",
            "exec_results": [{"cmd": "true", "exit": 0, "duration_s": 0.1, "tail": ""}]
        }),
    );
    assert_eq!(
        out["pipeline_faults"],
        json!([
            "PIPELINE-FAULT: verification runner killed -- the run_checks stage died at \
                 the node level; execution criteria are unproven (timed out after 10s)"
        ]),
        "{out}"
    );

    // Heuristics alone would blame facts here (diff_text is empty).
    let out = run_adversary_script(
        "pipeline_fault.py",
        &json!({
            "last_script_error": "script 'debris_lint' failed: boom",
            "diff_text": "",
            "exec_results": "",
            "pipeline_faults": ["PIPELINE-FAULT: earlier"]
        }),
    );
    let faults = out["pipeline_faults"].as_array().unwrap();
    assert_eq!(faults[0], "PIPELINE-FAULT: earlier", "{out}");
    assert!(
        faults[1]
            .as_str()
            .unwrap()
            .starts_with("PIPELINE-FAULT: debris lint killed -- ")
            && faults[1].as_str().unwrap().ends_with("(boom)"),
        "{out}"
    );

    let out = run_adversary_script(
        "pipeline_fault.py",
        &json!({"last_script_error": "script 'facts' failed: git: not found"}),
    );
    assert!(
        out["pipeline_faults"][0]
            .as_str()
            .unwrap()
            .starts_with("PIPELINE-FAULT: diff resolution failed -- "),
        "{out}"
    );

    let out = run_adversary_script(
        "pipeline_fault.py",
        &json!({"last_script_error": "script 'later_stage' failed: x"}),
    );
    assert_eq!(
        out["pipeline_faults"][0],
        "PIPELINE-FAULT: script stage 'later_stage' died at the node level (x)",
        "an unknown node name is still attributed by name: {out}"
    );

    let long = run_adversary_script(
        "pipeline_fault.py",
        &json!({"last_script_error": format!("script 'facts' failed: {}", "y".repeat(900))}),
    );
    let detail = long["pipeline_faults"][0].as_str().unwrap();
    assert!(
        detail.ends_with("...)") && detail.len() < 700,
        "long engine detail is clipped: {}",
        detail.len()
    );

    // Without the engine key, or with a key in another shape, the
    // presence heuristics still decide.
    for state in [
        json!({"diff_text": "d", "exec_results": [{"cmd": "true", "exit": 0}]}),
        json!({
            "last_script_error": "",
            "diff_text": "d",
            "exec_results": [{"cmd": "true", "exit": 0}]
        }),
        json!({
            "last_script_error": "something else entirely",
            "diff_text": "d",
            "exec_results": [{"cmd": "true", "exit": 0}]
        }),
    ] {
        let out = run_adversary_script("pipeline_fault.py", &state);
        assert!(
            out["pipeline_faults"][0]
                .as_str()
                .unwrap()
                .starts_with("PIPELINE-FAULT: debris lint killed"),
            "{state}: {out}"
        );
    }
}

/// CONFORMS carries the lint's summary so the reader can see the debris
/// stage ran; the header line under the sentinel is unchanged, so the
/// gauntlet's degraded-run detection still reads `Criteria:`.
#[test]
fn adversary_verdict_conforms_echoes_the_debris_summary() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let met = json!([{"id": "c1", "text": "does X", "status": "MET",
                      "evidence": "src/x.rs:1 + test src/x.rs:99", "complaint": ""}]);
    let out = run_adversary_script(
        "verdict.py",
        &json!({
            "crit_verdicts": met, "exec_results": [], "debris_findings": [],
            "debris_summary": "debris: clean (3 added line(s) scanned, 1 debris-exempt line(s))"
        }),
    );
    let report = out["adv_report"].as_str().unwrap().to_string();
    let lines: Vec<&str> = report.lines().collect();
    assert_eq!(lines[0], "ADVERSARIAL_REVIEW: CONFORMS", "{report}");
    assert_eq!(lines[1], "Criteria: 1/1 met (all with tests).", "{report}");
    assert_eq!(
        lines[2], "Debris: clean (3 added line(s) scanned, 1 debris-exempt line(s))",
        "{report}"
    );

    let mut state = gauntlet_happy_state();
    state["adversary_results"] = json!([report]);
    let gate = run_gauntlet_script("verdict_gate.py", &state);
    assert_eq!(gate["gauntlet_verdict"], "PASS", "{gate}");
    assert!(
        gate["gauntlet_report"]
            .as_str()
            .unwrap()
            .contains("| adversary | GREEN | CONFORMS |"),
        "{gate}"
    );

    let out = run_adversary_script(
        "verdict.py",
        &json!({"crit_verdicts": met, "exec_results": [], "debris_findings": []}),
    );
    let report = out["adv_report"].as_str().unwrap();
    assert_eq!(
        report.lines().nth(2),
        Some("Debris: no summary recorded (the lint did not run)"),
        "{report}"
    );
}

/// A repository with no commits yet is the coldest start the lint meets:
/// `worktree` has no HEAD to diff against, so the CLI must refuse (exit 2)
/// rather than read as clean, the gauntlet wrapper must record the error
/// and the gate must turn it into a PIPELINE-FAULT that names `debris`
/// on the incomplete line; the staged dialects still scan what is there.
#[test]
fn usage_probe_debris_cold_start_in_an_empty_repo_fails_closed_through_the_gauntlet() {
    if !cmd_available("python3") || !cmd_available("git") {
        eprintln!("skipping: python3 or git not available");
        return;
    }
    let repo = utils::temp_file("-debris-empty-", "");
    create_dir_all(&repo).unwrap();
    let repo_str = repo.to_string_lossy().to_string();
    debris_git(&repo, &["init", "-q", "-b", "main"]);
    write(repo.join("notes.md"), format!("a {} b\n", '\u{2014}')).unwrap();
    debris_git(&repo, &["add", "."]);

    let cli = debris_cli(&[&repo_str, "worktree"]);
    assert_eq!(
        cli.status.code(),
        Some(2),
        "no HEAD is an error, not clean: {cli:?}"
    );
    assert!(
        String::from_utf8_lossy(&cli.stderr).starts_with("debris: error: "),
        "{cli:?}"
    );
    assert!(
        cli.stdout.is_empty(),
        "an error prints no hit lines and no clean summary: {cli:?}"
    );
    for spec in ["staged", "auto"] {
        let cli = debris_cli(&[&repo_str, spec]);
        assert_eq!(cli.status.code(), Some(1), "{spec}: {cli:?}");
        let stdout = String::from_utf8_lossy(&cli.stdout);
        assert!(
            stdout.starts_with("Implementation debris -- notes.md:1 -- non-ascii-punctuation:"),
            "{spec} diffs the index against the empty tree:\n{stdout}"
        );
    }

    let wrapper = run_gauntlet_script(
        "debris_lint.py",
        &json!({"project_dir": repo_str, "diff_spec_resolved": "worktree"}),
    );
    assert_eq!(wrapper["debris_findings"], json!([]), "{wrapper}");
    assert_eq!(wrapper["debris_summary"], "", "{wrapper}");
    let error = wrapper["debris_error"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(
        error.starts_with("debris lint crashed: ") && error.contains("HEAD"),
        "the wrapper carries git's reason: {wrapper}"
    );

    let mut state = gauntlet_happy_state();
    for (key, value) in wrapper.as_object().unwrap() {
        state[key] = value.clone();
    }
    let gate = run_gauntlet_script("verdict_gate.py", &state);
    assert_eq!(gate["gauntlet_verdict"], "BLOCKED", "{gate}");
    let report = gate["gauntlet_report"].as_str().unwrap();
    assert!(
        report.contains("| debris | BLOCKED | PIPELINE-FAULT (debris lint crashed) |"),
        "{report}"
    );
    assert!(
        report.contains(&format!("- debris: PIPELINE-FAULT -- {error}")),
        "{report}"
    );
    assert_eq!(
        gate["gauntlet_incomplete_line"], "\nGAUNTLET_REVIEW_INCOMPLETE: debris",
        "{gate}"
    );

    let adversary = run_adversary_script(
        "debris_lint.py",
        &json!({"project_dir": repo_str, "diff_spec": "auto", "pipeline_faults": []}),
    );
    assert_eq!(
        debris_paths(&adversary),
        vec![("notes.md".to_string(), 1)],
        "{adversary}"
    );
    assert!(
        adversary.get("pipeline_faults").is_none(),
        "auto finds the staged change and records no fault: {adversary}"
    );
    let _ = remove_dir_all(&repo);
}

/// The README promises that binary and lockfile extensions are skipped,
/// and the binary-marker guard exists because under a `-diff` rule "the
/// lines exist and were not scanned". A genuine binary has no lines: a
/// change that adds `module.wasm`, `data.tar.gz` or an extension-less
/// executable beside one clean text line must lint clean and reach a
/// GREEN `debris` row, not exit 2 and park the lane on
/// `GAUNTLET_REVIEW_INCOMPLETE: debris` with no `--exclude` to reach for.
/// `git check-attr diff <path>` tells the two apart (`unset` is a `-diff`
/// rule, `unspecified` is git's own NUL-byte call), so the `-diff`
/// control below must keep erroring.
#[test]
fn usage_probe_debris_a_genuine_binary_outside_the_skip_list_does_not_block_the_lane() {
    if !cmd_available("python3") || !cmd_available("git") {
        eprintln!("skipping: python3 or git not available");
        return;
    }
    let repo = utils::temp_file("-debris-real-binary-", "");
    create_dir_all(&repo).unwrap();
    let repo_str = repo.to_string_lossy().to_string();
    debris_git(&repo, &["init", "-q", "-b", "main"]);
    write(repo.join("base.txt"), "base\n").unwrap();
    debris_git(&repo, &["add", "."]);
    debris_git(&repo, &["commit", "-qm", "base"]);
    let blob: Vec<u8> = b"\x00asm\x01\x00\x00\x00\x1f\x8b\x08\x00binary\x00\xff\xfe".to_vec();
    for name in ["module.wasm", "data.tar.gz", "tool"] {
        write(repo.join(name), &blob).unwrap();
    }
    write(repo.join("ok.md"), "plain text\n").unwrap();
    debris_git(&repo, &["add", "."]);
    let attrs = debris_git(
        &repo,
        &["check-attr", "diff", "module.wasm", "data.tar.gz", "tool"],
    );
    assert!(
        attrs.lines().all(|l| l.ends_with(": diff: unspecified")),
        "fixture: git calls these binary on its own, no attribute involved: {attrs}"
    );
    let raw = debris_git(&repo, &["diff", "--cached", "--no-color"]);
    assert_eq!(
        raw.matches("Binary files /dev/null and b/").count(),
        3,
        "fixture: git prints a binary marker for each blob: {raw}"
    );

    let cli = debris_cli(&[&repo_str, "worktree"]);
    let stdout = String::from_utf8_lossy(&cli.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&cli.stderr).to_string();
    assert_eq!(
        cli.status.code(),
        Some(0),
        "a genuine binary beside one clean text line is clean, not an error: \
             stdout=`{stdout}` stderr=`{stderr}`"
    );
    assert_eq!(
        stdout,
        "debris: clean (1 added line(s) scanned, binary skipped: data.tar.gz, module.wasm, tool)"
    );

    let wrapper = run_gauntlet_script(
        "debris_lint.py",
        &json!({"project_dir": repo_str, "diff_spec_resolved": "worktree"}),
    );
    assert_eq!(wrapper["debris_findings"], json!([]), "{wrapper}");
    let mut state = gauntlet_happy_state();
    for (key, value) in wrapper.as_object().unwrap() {
        state[key] = value.clone();
    }
    let gate = run_gauntlet_script("verdict_gate.py", &state);
    let report = gate["gauntlet_report"].as_str().unwrap();
    assert!(
        report.contains(
            "| debris | GREEN | debris: clean (1 added line(s) scanned, binary skipped: data.tar.gz, module.wasm, tool) |"
        ),
        "{report}"
    );
    assert_eq!(gate["gauntlet_incomplete_line"], "", "{gate}");

    // A binary-only diff still names what was left out rather than
    // reading like an empty diff.
    debris_git(&repo, &["rm", "-q", "--cached", "ok.md"]);
    let only = debris_cli(&[&repo_str, "staged"]);
    assert_eq!(only.status.code(), Some(0), "{only:?}");
    assert_eq!(
        String::from_utf8_lossy(&only.stdout).trim(),
        "debris: clean (0 added line(s) scanned across 3 changed file(s), binary skipped: data.tar.gz, module.wasm, tool)"
    );
    debris_git(&repo, &["add", "ok.md"]);

    // Control: the `-diff` case the guard was written for still errors.
    write(repo.join(".gitattributes"), "*.ps1 -diff\n").unwrap();
    write(repo.join("f.ps1"), format!("x {}\n", '\u{2014}')).unwrap();
    debris_git(&repo, &["add", "."]);
    assert!(
        debris_git(&repo, &["check-attr", "diff", "f.ps1"])
            .trim()
            .ends_with(": diff: unset")
    );
    let hidden = debris_cli(&[&repo_str, "worktree"]);
    assert_eq!(hidden.status.code(), Some(2), "{hidden:?}");
    assert!(
        String::from_utf8_lossy(&hidden.stderr).contains("'f.ps1'"),
        "the error names the hidden file: {hidden:?}"
    );
    let _ = remove_dir_all(&repo);
}

/// An unresolved merge reaches both consumers as a fault, never a verdict:
/// the gauntlet's `debris` row is BLOCKED as a PIPELINE-FAULT and
/// `GAUNTLET_REVIEW_INCOMPLETE: debris` is emitted (the line Sisyphus
/// reads as "lint produced no verdict"), and the adversary's verdict
/// carries the fault as complaint #1 and DIVERGES even with every
/// criterion MET. Resolving the merge makes the same spec lint clean.
#[test]
fn usage_probe_debris_unresolved_merge_is_a_fault_in_both_consumers_until_resolved() {
    if !cmd_available("python3") || !cmd_available("git") {
        eprintln!("skipping: python3 or git not available");
        return;
    }
    let repo = utils::temp_file("-debris-merge-fault-", "");
    create_dir_all(&repo).unwrap();
    let repo_str = repo.to_string_lossy().to_string();
    debris_git(&repo, &["init", "-q", "-b", "main"]);
    write(repo.join("c.rs"), "shared\n").unwrap();
    debris_git(&repo, &["add", "."]);
    debris_git(&repo, &["commit", "-qm", "c"]);
    debris_git(&repo, &["checkout", "-qb", "side"]);
    write(repo.join("c.rs"), "side change\n").unwrap();
    debris_git(&repo, &["commit", "-qam", "side"]);
    debris_git(&repo, &["checkout", "-q", "main"]);
    write(repo.join("c.rs"), "main change\n").unwrap();
    debris_git(&repo, &["commit", "-qam", "main"]);
    let merge = Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "merge.conflictStyle=merge",
        ])
        .args(["merge", "-q", "side"])
        .output()
        .unwrap();
    assert!(!merge.status.success(), "the fixture needs a conflict");

    let wrapper = run_gauntlet_script(
        "debris_lint.py",
        &json!({"project_dir": repo_str, "diff_spec_resolved": "auto"}),
    );
    let error = wrapper["debris_error"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(
        error.starts_with("debris lint crashed: ") && error.contains("unresolved merge"),
        "{wrapper}"
    );
    let mut state = gauntlet_happy_state();
    for (key, value) in wrapper.as_object().unwrap() {
        state[key] = value.clone();
    }
    let gate = run_gauntlet_script("verdict_gate.py", &state);
    assert_eq!(gate["gauntlet_verdict"], "BLOCKED", "{gate}");
    let report = gate["gauntlet_report"].as_str().unwrap();
    assert!(
        report.contains("| debris | BLOCKED | PIPELINE-FAULT (debris lint crashed) |"),
        "{report}"
    );
    assert_eq!(
        gate["gauntlet_incomplete_line"], "\nGAUNTLET_REVIEW_INCOMPLETE: debris",
        "{gate}"
    );

    let adversary = run_adversary_script(
        "debris_lint.py",
        &json!({"project_dir": repo_str, "diff_spec": "auto", "pipeline_faults": []}),
    );
    let faults = adversary["pipeline_faults"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(faults.len(), 1, "{adversary}");
    let fault = faults[0].as_str().unwrap();
    assert!(
        fault.starts_with("PIPELINE-FAULT: debris lint crashed -- ")
            && fault.contains("unresolved merge"),
        "{adversary}"
    );
    let met = json!([{"id": "c1", "text": "does X", "status": "MET",
                      "evidence": "src/x.rs:1 + test src/x.rs:99", "complaint": ""}]);
    let verdict = run_adversary_script(
        "verdict.py",
        &json!({
            "crit_verdicts": met, "exec_results": [],
            "debris_findings": adversary["debris_findings"],
            "pipeline_faults": faults,
        }),
    );
    let adv_report = verdict["adv_report"].as_str().unwrap();
    assert!(
        adv_report.starts_with("ADVERSARIAL_REVIEW: DIVERGES"),
        "{adv_report}"
    );
    assert!(
        adv_report.contains(&format!("1. {fault}")),
        "the fault is complaint #1: {adv_report}"
    );

    // Resolve the merge: the same spec now lints clean in both wrappers.
    write(repo.join("c.rs"), "resolved\n").unwrap();
    debris_git(&repo, &["add", "c.rs"]);
    let wrapper = run_gauntlet_script(
        "debris_lint.py",
        &json!({"project_dir": repo_str, "diff_spec_resolved": "auto"}),
    );
    assert!(
        wrapper.get("debris_error").is_none_or(|e| e == ""),
        "a resolved merge records no fault: {wrapper}"
    );
    assert_eq!(wrapper["debris_findings"], json!([]), "{wrapper}");
    assert_eq!(
        wrapper["debris_summary"], "debris: clean (1 added line(s) scanned)",
        "{wrapper}"
    );
    let adversary = run_adversary_script(
        "debris_lint.py",
        &json!({"project_dir": repo_str, "diff_spec": "auto", "pipeline_faults": []}),
    );
    assert!(adversary.get("pipeline_faults").is_none(), "{adversary}");
    assert_eq!(adversary["debris_findings"], json!([]), "{adversary}");
    let _ = remove_dir_all(&repo);
}

#[test]
fn usage_probe_both_consumers_fold_debris_past_twenty_five_into_the_last_complaint() {
    if !cmd_available("python3") {
        eprintln!("skipping: python3 not available");
        return;
    }
    let findings: Vec<serde_json::Value> = (1..=30)
        .map(|i| {
            json!({
                "path": format!("src/f{i}.rs"), "line": i, "rule": "non-ascii-punctuation",
                "excerpt": format!("// hit {i}"), "fix": "replace U+2014 (em dash) with -- or a comma"
            })
        })
        .collect();
    let summary =
        "debris: 30 hit(s) in 30 file(s), 0 debris-exempt line(s), 300 added line(s) scanned";

    // Adversary: the header counts all 30, exactly 25 are numbered, the
    // 25th carries the fold note, and a criterion complaint keeps its own
    // number after them; the Debris: line stays on line 3.
    let state = json!({
        "pipeline_faults": [],
        "crit_verdicts": [
            {"id": "c1", "text": "does X", "status": "UNMET",
             "evidence": "src/x.rs:1", "complaint": "X is never called"}
        ],
        "extra_complaints": [],
        "observations": "",
        "exec_results": [{"cmd": "cargo test", "exit": 0, "duration_s": 1.0, "tail": "ok"}],
        "debris_findings": findings,
        "debris_summary": summary
    });
    let out = run_adversary_script("verdict.py", &state);
    let report = out["adv_report"].as_str().unwrap();
    assert!(
        report.starts_with("ADVERSARIAL_REVIEW: DIVERGES"),
        "{report}"
    );
    assert!(
        report.contains("30 implementation-debris hit(s)"),
        "the header counts every hit, not only the rendered ones: {report}"
    );
    let debris_line = format!("Debris: {}", &summary["debris: ".len()..]);
    assert_eq!(
        report.lines().nth(2),
        Some(debris_line.as_str()),
        "{report}"
    );
    let debris_lines: Vec<&str> = report
        .lines()
        .filter(|l| l.contains("Implementation debris -- "))
        .collect();
    assert_eq!(debris_lines.len(), 25, "{report}");
    assert!(
        debris_lines[24].ends_with("(and 5 more hit(s) not shown)"),
        "{report}"
    );
    assert!(
        !report.contains("src/f26.rs"),
        "the 26th hit is folded, not numbered: {report}"
    );
    let numbered: Vec<usize> = report
        .lines()
        .filter_map(|l| l.split_once(". ").and_then(|(n, _)| n.parse().ok()))
        .collect();
    assert_eq!(numbered, (1..=26).collect::<Vec<_>>(), "{report}");
    assert!(report.contains("X is never called"), "{report}");

    // Gauntlet: 25 lane-prefixed blockers, the last folded; the row detail
    // carries the full count and the lint summary; never incomplete.
    let mut state = gauntlet_happy_state();
    state["debris_findings"] = json!(findings);
    state["debris_summary"] = json!(summary);
    let out = run_gauntlet_script("verdict_gate.py", &state);
    assert_eq!(out["gauntlet_verdict"], "BLOCKED", "{out}");
    let report = out["gauntlet_report"].as_str().unwrap();
    assert!(
        report.contains(&format!("| debris | BLOCKED | 30 hit(s); {summary} |")),
        "{report}"
    );
    let blockers: Vec<&str> = report
        .lines()
        .filter(|l| l.starts_with("- debris: Implementation debris -- "))
        .collect();
    assert_eq!(blockers.len(), 25, "{report}");
    assert!(
        blockers[24].ends_with("(and 5 more hit(s) not shown)"),
        "{report}"
    );
    assert!(!report.contains("src/f26.rs"), "{report}");
    assert_eq!(out["gauntlet_incomplete_line"], "", "{out}");
}
