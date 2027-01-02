use crate::config::request_context::test_support::{
    ECHO_SKILL_BODY, HelperConfigDirGuard, add_turn, allowlisted_skill_session_ctx,
    assert_no_lender_under_the_tui, body_copies, claude_body, create_test_ctx, hooks_map_of,
    load_skill_tool_result, marker_captures, offered_tool_names, run_async, save_and_resume,
    skill_grant_ctx,
};
use crate::config::skill_registry::SkillRegistry;
use crate::config::{AppConfig, Input, Role, ensure_parent_exists, paths};
use crate::hooks::test_sink;
use crate::prompt::{PromptAction, PromptAnswer, ScriptedPrompter};
use crate::rag::Rag;
use crate::testing::TempNeedleGuard;
use crate::utils;
use serial_test::serial;
use std::fs::{read_to_string, write};
use std::sync::Arc;

/// `.skill <name>` under the full-screen UI needs the terminal lent
/// to the editor; with nobody lending it the command fails before the
/// scaffold is written, since a scaffold left behind would turn the
/// next `.skill` into an edit of an empty template.
#[test]
#[serial]
fn upsert_skill_under_the_tui_without_a_lender_fails_before_scaffolding_the_file() {
    let _guard = HelperConfigDirGuard::new();
    let ctx = create_test_ctx();
    let _tui_on = crate::tui::OwnerGuard::tui_for_test();
    let err = ctx
        .upsert_skill(&ctx.app.config, "tui-refused-skill")
        .unwrap_err();
    assert_no_lender_under_the_tui(err);
    let path = paths::skill_file("tui-refused-skill");
    assert!(
        !path.exists(),
        "the failed lend left a scaffold at {}",
        path.display()
    );
}

/// `.rag` with no name rebuilds the temp rag through the wizard;
/// under the full-screen UI the wizard's first question, the
/// embedding model, is a closed select through the prompter. A
/// rebuild that fails on it keeps the previous temp rag.
#[test]
#[serial]
fn use_rag_under_the_tui_asks_through_the_prompter() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    let rag_path = ctx.rag_file(super::super::super::TEMP_RAG_NAME);
    ensure_parent_exists(&rag_path).unwrap();
    write(&rag_path, "driver: yaml\n").unwrap();
    let _tui_on = crate::tui::OwnerGuard::tui_for_test();
    let scripted = Arc::new(ScriptedPrompter::new(vec![PromptAnswer::Selected(
        "not-an-offered-model".to_string(),
    )]));
    ctx.prompter = scripted.clone();
    let err = run_async(ctx.use_rag(None, utils::create_abort_signal())).unwrap_err();
    assert!(
        err.to_string()
            .contains("is not one of the offered options"),
        "{err}"
    );
    let [req] = scripted.requests().try_into().unwrap();
    assert_eq!(req.action, PromptAction::Select);
    assert_eq!(req.question, "Select embedding model:");
    assert!(req.closed);
    assert!(!req.options.is_empty());
    assert!(
        rag_path.exists(),
        "the failed rebuild removed the previous temp rag at {}",
        rag_path.display()
    );
    assert!(ctx.rag.is_none());
}

/// `.rag` with no name and nowhere to ask is refused the way the
/// wizard refuses, before the previous temp rag is removed: a refused
/// rebuild must not cost the knowledge base it would have replaced.
#[test]
#[serial]
fn use_rag_without_a_name_and_without_a_tty_refuses_before_removing_the_temp_rag() {
    let _guard = HelperConfigDirGuard::new();
    let _script = crate::config::conflict::prompt_script::install_non_interactive();
    let _tui_off = crate::tui::OwnerGuard::shell_for_test();
    let mut ctx = create_test_ctx();
    let rag_path = ctx.rag_file(super::super::super::TEMP_RAG_NAME);
    ensure_parent_exists(&rag_path).unwrap();
    write(&rag_path, "driver: yaml\n").unwrap();
    let scripted = Arc::new(ScriptedPrompter::refusing());
    ctx.prompter = scripted.clone();
    let err = run_async(ctx.use_rag(None, utils::create_abort_signal())).unwrap_err();
    assert!(
        err.to_string()
            .starts_with("Refusing to initialize RAG knowledge base 'temp' non-interactively."),
        "{err}"
    );
    assert!(
        rag_path.exists(),
        "the refused rebuild removed the previous temp rag at {}",
        rag_path.display()
    );
    assert!(scripted.requests().is_empty());
    assert!(ctx.rag.is_none());
}

/// On a terminal with no human to answer (a headless run), the
/// wizard's first question is refused as a typed select, and the
/// previous temp rag is still there, byte for byte.
#[test]
#[serial]
fn use_rag_without_a_name_and_without_a_human_refuses_with_a_typed_select_and_keeps_the_temp_rag() {
    use crate::prompt::{HeadlessPrompter, NeedsHuman};

    let _guard = HelperConfigDirGuard::new();
    let _script = crate::config::conflict::prompt_script::install(&[]);
    let _tui_off = crate::tui::OwnerGuard::shell_for_test();
    let mut ctx = create_test_ctx();
    let rag_path = ctx.rag_file(super::super::super::TEMP_RAG_NAME);
    ensure_parent_exists(&rag_path).unwrap();
    write(&rag_path, "driver: yaml\n").unwrap();
    ctx.prompter = Arc::new(HeadlessPrompter);
    let err = run_async(ctx.use_rag(None, utils::create_abort_signal())).unwrap_err();
    assert!(NeedsHuman::caused(&err), "{err}");
    assert!(
        err.chain().any(|cause| matches!(
            cause.downcast_ref::<NeedsHuman>(),
            Some(NeedsHuman::Prompt(PromptAction::Select))
        )),
        "{err}"
    );
    assert_eq!(
        read_to_string(&rag_path).unwrap(),
        "driver: yaml\n",
        "the refused rebuild touched the previous temp rag at {}",
        rag_path.display()
    );
    assert!(ctx.rag.is_none());
}

/// `.edit rag-docs` hands the document list to the editor through a
/// temp file; with nobody lending the terminal the failure comes
/// before that file is created. The leak check looks for the file's
/// own name in the shared temp dir, nothing another test wrote.
#[test]
#[serial]
fn edit_rag_docs_under_the_tui_without_a_lender_fails_before_writing_the_temp_file() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    let name = "tui-refused-kb";
    let temp = TempNeedleGuard::new(&format!("-rag-{name}"));
    let rag_path = ctx.rag_file(name);
    ensure_parent_exists(&rag_path).unwrap();
    write(
        &rag_path,
        "driver: yaml\nembedding_model: test-seeded:test-embedder\nchunk_size: 512\nchunk_overlap: 64\ntop_k: 5\n",
    )
    .unwrap();
    ctx.rag = Some(Arc::new(run_async(async {
        Rag::load(&AppConfig::default(), name, &rag_path)
            .await
            .unwrap()
    })));
    let _tui_on = crate::tui::OwnerGuard::tui_for_test();
    let err = run_async(ctx.edit_rag_docs(utils::create_abort_signal())).unwrap_err();
    assert_no_lender_under_the_tui(err);
    let leftovers = temp.leftovers();
    assert!(
        leftovers.is_empty(),
        "the failed lend left the editor's temp file behind: {leftovers:?}"
    );
}

#[test]
#[serial]
fn repl_skill_load_inside_an_agent_withholds_an_undeclared_global_tool_and_warns() {
    let _guard = HelperConfigDirGuard::new();
    crate::testing::install_log_collector();
    let (mut ctx, agent_name) = skill_grant_ctx(Some(&["fs_read"]));
    let agent_name = agent_name.unwrap();

    run_async(ctx.load_skill_repl("grants-exec", utils::create_abort_signal())).unwrap();

    let warning = format!(
        "Skill 'grants-exec' grants tool 'execute_command', but it is not enabled for agent '{agent_name}' and will not be offered. To use it with this skill, add execute_command to {agent_name}'s global_tools in the agent definition."
    );
    let logged = crate::testing::warn_snapshot();
    assert!(logged.contains(&warning), "{logged:?}");
    let offered = offered_tool_names(&ctx);
    assert_eq!(
        (
            offered.iter().any(|name| name == "fs_read"),
            offered.iter().any(|name| name == "execute_command")
        ),
        (true, false),
        "{offered:?}"
    );
}

#[test]
#[serial]
fn repl_skill_load_in_a_session_carries_the_body_once_on_the_next_turn() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = allowlisted_skill_session_ctx();
    let turn_one = Input::from_str(&ctx, "turn one", None).unwrap();
    let system = claude_body(&turn_one)["system"].to_string();
    add_turn(&mut ctx, &turn_one);

    run_async(ctx.load_skill_repl("grants-echo", utils::create_abort_signal())).unwrap();
    let turn_two = Input::from_str(&ctx, "turn two", None).unwrap();
    let sent = claude_body(&turn_two);
    assert_eq!(body_copies(&sent), 1, "{}", sent["messages"]);
    assert_eq!(sent["system"].to_string(), system);
    add_turn(&mut ctx, &turn_two);

    let turn_three = Input::from_str(&ctx, "turn three", None).unwrap();
    assert_eq!(body_copies(&claude_body(&turn_three)), 1);
}

#[test]
#[serial]
fn skill_load_after_an_undelivered_repl_load_returns_the_body() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = allowlisted_skill_session_ctx();
    run_async(ctx.load_skill_repl("grants-echo", utils::create_abort_signal())).unwrap();

    let load = load_skill_tool_result(&mut ctx, "grants-echo").output;
    assert!(
        load["instructions"]
            .as_str()
            .is_some_and(|text| text.contains(ECHO_SKILL_BODY)),
        "{load}"
    );
    let next = Input::from_str(&ctx, "next", None).unwrap();
    assert_eq!(body_copies(&claude_body(&next)), 0);

    let again = load_skill_tool_result(&mut ctx, "grants-echo").output;
    assert!(again.get("instructions").is_none(), "{again}");
}

#[test]
#[serial]
fn an_undelivered_repl_skill_load_reaches_the_model_after_save_and_resume() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = allowlisted_skill_session_ctx();
    let turn = Input::from_str(&ctx, "turn", None).unwrap();
    add_turn(&mut ctx, &turn);
    run_async(ctx.load_skill_repl("grants-echo", utils::create_abort_signal())).unwrap();

    save_and_resume(&mut ctx);

    let next = Input::from_str(&ctx, "next", None).unwrap();
    assert_eq!(body_copies(&claude_body(&next)), 1);
    add_turn(&mut ctx, &next);

    save_and_resume(&mut ctx);

    let after = Input::from_str(&ctx, "after", None).unwrap();
    assert_eq!(body_copies(&claude_body(&after)), 1);
}

#[test]
#[serial]
fn resuming_drops_the_queued_body_of_a_skill_the_policy_no_longer_allows() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = allowlisted_skill_session_ctx();
    let turn = Input::from_str(&ctx, "turn", None).unwrap();
    add_turn(&mut ctx, &turn);
    run_async(ctx.load_skill_repl("grants-echo", utils::create_abort_signal())).unwrap();
    ctx.skill_registry = SkillRegistry::default();
    ctx.update_app_config(|app| app.enabled_skills = Some(Vec::new()));

    save_and_resume(&mut ctx);

    assert!(!ctx.skill_registry.is_loaded("grants-echo"));
    let next = Input::from_str(&ctx, "next", None).unwrap();
    assert_eq!(body_copies(&claude_body(&next)), 0);
}

#[test]
#[serial]
fn top_level_agent_helpers_noop_without_agent() {
    let _guard = HelperConfigDirGuard::new();
    let _sink = test_sink::install();
    let marker = "agent-top-role-only-c9k";

    let mut ctx = create_test_ctx();
    ctx.update_app_config(|app| {
        app.hooks = hooks_map_of(
            &["agent.started", "agent.completed", "agent.failed"],
            marker,
        )
    });
    ctx.role = Some(Role::new("plain", "prompt"));

    ctx.top_level_agent_started();
    ctx.top_level_agent_finished(None, None);

    assert!(
        marker_captures(marker).is_empty(),
        "a role-only context must fire no agent events"
    );
    assert!(ctx.top_level_agent_id.is_none());
}
