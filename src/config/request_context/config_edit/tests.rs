use super::*;
use crate::config::agent::AgentConfig;
use crate::config::request_context::test_support::{
    HelperConfigDirGuard, assert_no_lender_under_the_tui, create_test_ctx, strings,
};
use crate::config::session::Session;
use crate::config::{
    Agent, MacroAllowlistLevel, RESERVED_MACRO_NAMES, Role, TEMP_ROLE_NAME, paths,
};
use crate::prompt::{HeadlessPrompter, PromptAction, PromptAnswer, ScriptedPrompter};
use crate::testing::AtomicFlagGuard;
use crate::utils;
use serial_test::serial;
use std::fs::{self, create_dir_all, write};
use std::sync::Arc;

#[test]
fn use_temp_role_creates_temp_role() {
    let mut ctx = create_test_ctx();
    let app = ctx.app.config.clone();
    ctx.use_temp_role(&app, "you are a pirate").unwrap();
    assert!(ctx.role.is_some());
    assert_eq!(ctx.role.as_ref().unwrap().name(), "temp");
    assert!(
        ctx.role
            .as_ref()
            .unwrap()
            .prompt()
            .contains("you are a pirate")
    );
}

/// `.edit session` saves the session before opening it; under the
/// full-screen UI with nobody lending the terminal the failure comes
/// first, so the file is never written.
#[test]
#[serial]
fn edit_session_under_the_tui_without_a_lender_fails_before_saving_the_session() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    let mut session = Session::default();
    session.set_name("tui-refused-session".into());
    let path = ctx.session_file_for(session.name(), session.scope());
    ctx.session = Some(session);
    let _tui_on = crate::tui::OwnerGuard::tui_for_test();
    let app = ctx.app.config.clone();
    assert_no_lender_under_the_tui(ctx.edit_session(&app).unwrap_err());
    assert!(
        !path.exists(),
        "the failed lend saved the session to {}",
        path.display()
    );
}

/// `.edit agent-config` writes a stub config when the agent has none;
/// a stub left behind by a failed lend would redirect every later edit
/// of a graph-only agent to it.
#[test]
#[serial]
fn edit_agent_config_under_the_tui_without_a_lender_fails_before_writing_the_stub() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    ctx.agent = Some(Agent::test_new(AgentConfig {
        name: "tui-refused-agent".to_string(),
        ..AgentConfig::default()
    }));
    let _tui_on = crate::tui::OwnerGuard::tui_for_test();
    let app = ctx.app.config.clone();
    assert_no_lender_under_the_tui(ctx.edit_agent_config(&app).unwrap_err());
    let path = paths::agent_config_file("tui-refused-agent");
    assert!(
        !path.exists(),
        "the failed lend left a stub config at {}",
        path.display()
    );
}

/// `.macro new` asks `Create a new macro?` through the prompter; a
/// `no` leaves neither the file nor its directory behind.
#[test]
#[serial]
fn new_macro_declined_through_the_prompter_creates_nothing() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    let app = ctx.app.config.clone();
    let macro_path = paths::macro_file("declined-macro");
    assert!(!macro_path.parent().unwrap().exists());
    let prompter = Arc::new(ScriptedPrompter::new(vec![PromptAnswer::Confirmed(false)]));
    ctx.prompter = prompter.clone();

    let err = ctx.new_macro(&app, "declined-macro").unwrap_err();

    assert_eq!(err.to_string(), "No macro");
    assert!(
        !macro_path.exists() && !macro_path.parent().unwrap().exists(),
        "the declined macro created {} or its directory",
        macro_path.display()
    );
    let requests = prompter.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].action, PromptAction::Confirm);
    assert_eq!(requests[0].question, "Create a new macro?");
    assert_eq!(requests[0].default, Some(serde_json::json!(true)));
}

/// `.role <new>` asks `Create a new role?` through the prompter, with
/// yes as the default; a `no` is `No role`, a cancel is the
/// prompter's cancel error, and neither leaves a role file. The yes
/// path opens the configured editor, a process-wide choice a unit
/// test cannot stub, so it is not driven here.
#[test]
#[serial]
fn new_role_asks_through_the_prompter() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    let app = ctx.app.config.clone();
    let prompter = Arc::new(ScriptedPrompter::new(vec![PromptAnswer::Confirmed(false)]));
    ctx.prompter = prompter.clone();

    let err = ctx.new_role(&app, "declined-role").unwrap_err();

    assert_eq!(err.to_string(), "No role");
    assert!(!paths::role_file("declined-role").exists());
    let requests = prompter.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].action, PromptAction::Confirm);
    assert_eq!(requests[0].question, "Create a new role?");
    assert_eq!(requests[0].default, Some(serde_json::json!(true)));

    ctx.prompter = Arc::new(ScriptedPrompter::new(vec![PromptAnswer::Cancelled]));
    let err = ctx.new_role(&app, "cancelled-role").unwrap_err();
    assert_eq!(err.to_string(), "Operation was canceled by the user");
    assert!(!paths::role_file("cancelled-role").exists());
}

/// `.save role` on the temp role asks for a name through the prompter
/// and asks again after an empty or the reserved one, with the reason
/// in the question; the role is saved under the first usable answer,
/// trimmed.
#[test]
#[serial]
fn save_role_re_asks_until_the_name_is_usable() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    let app = ctx.app.config.clone();
    ctx.use_temp_role(&app, "a temporary role").unwrap();
    let prompter = Arc::new(ScriptedPrompter::new(vec![
        PromptAnswer::Text(String::new()),
        PromptAnswer::Text(TEMP_ROLE_NAME.to_string()),
        PromptAnswer::Text(" mine ".to_string()),
    ]));
    ctx.prompter = prompter.clone();

    ctx.save_role(None).unwrap();

    assert!(paths::role_file("mine").exists());
    assert!(!paths::role_file(TEMP_ROLE_NAME).exists());
    assert_eq!(ctx.role.as_ref().unwrap().name(), "mine");
    let requests = prompter.requests();
    assert!(requests.iter().all(|req| req.action == PromptAction::Input));
    let questions: Vec<&str> = requests.iter().map(|req| req.question.as_str()).collect();
    assert_eq!(
        questions,
        [
            "Role name:",
            "Role name (required):",
            "Role name ('temp' is reserved):",
        ]
    );

    ctx.use_temp_role(&app, "another temporary role").unwrap();
    ctx.prompter = Arc::new(ScriptedPrompter::new(vec![PromptAnswer::Cancelled]));
    let err = ctx.save_role(None).unwrap_err();
    assert_eq!(err.to_string(), "Operation was canceled by the user");
}

/// With no human to name it, saving the temp role fails instead of
/// writing a role under whatever the headless prompter answered.
#[test]
#[serial]
fn save_role_with_no_human_writes_nothing() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    let app = ctx.app.config.clone();
    ctx.use_temp_role(&app, "a temporary role").unwrap();
    ctx.prompter = Arc::new(HeadlessPrompter);

    let err = ctx.save_role(None).unwrap_err();

    assert!(err.is::<crate::prompt::NeedsHuman>(), "{err}");
    let roles = paths::roles_dir();
    let written: Vec<_> = fs::read_dir(&roles)
        .map(|entries| entries.map(|entry| entry.unwrap().path()).collect())
        .unwrap_or_default();
    assert!(written.is_empty(), "{written:?}");
    assert_eq!(ctx.role.as_ref().unwrap().name(), TEMP_ROLE_NAME);
}

/// With no human to confirm, `.role <new>` and `.macro new` fail on
/// the headless prompter's refusal, by name, and open no editor and
/// write nothing, not even the macros directory.
#[test]
#[serial]
fn new_role_and_new_macro_with_no_human_create_nothing() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    let app = ctx.app.config.clone();
    ctx.prompter = Arc::new(HeadlessPrompter);

    let err = ctx.new_role(&app, "headless-role").unwrap_err();
    assert!(err.is::<crate::prompt::NeedsHuman>(), "{err}");
    assert!(
        err.to_string().contains("confirm prompt needs a human"),
        "{err}"
    );
    assert!(!paths::role_file("headless-role").exists());

    let err = ctx.new_macro(&app, "headless-macro").unwrap_err();
    assert!(err.is::<crate::prompt::NeedsHuman>(), "{err}");
    assert!(!paths::macros_dir().exists());
}

/// A macro step reaches the creation gate before any prompter. With
/// no human on the run the refusal names what would have been created
/// and who is missing; an interactive macro keeps its terse refusal.
#[test]
#[serial]
fn a_macro_step_creating_a_role_or_macro_names_the_missing_human_when_headless() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    let app = ctx.app.config.clone();
    ctx.macro_flag = true;
    let scripted = Arc::new(ScriptedPrompter::refusing());
    ctx.prompter = scripted.clone();
    {
        let _headless = AtomicFlagGuard::set(&utils::HEADLESS, true);
        let err = ctx.new_role(&app, "gate-role").unwrap_err();
        assert!(err.is::<crate::prompt::NeedsHuman>(), "{err}");
        assert_eq!(
            err.to_string(),
            "Creating role 'gate-role' needs a human to answer the prompt and none is \
                 attached to this run; run it without --headless or --acp-server"
        );
        let err = ctx.new_macro(&app, "gate-macro").unwrap_err();
        assert_eq!(
            err.to_string(),
            "Creating macro 'gate-macro' needs a human to answer the prompt and none is \
                 attached to this run; run it without --headless or --acp-server"
        );
        assert!(scripted.requests().is_empty(), "{:?}", scripted.requests());
    }
    let _headless = AtomicFlagGuard::set(&utils::HEADLESS, false);
    assert_eq!(
        ctx.new_role(&app, "gate-role").unwrap_err().to_string(),
        "No role"
    );
    assert_eq!(
        ctx.new_macro(&app, "gate-macro").unwrap_err().to_string(),
        "No macro"
    );
    assert!(!paths::role_file("gate-role").exists());
    assert!(!paths::macros_dir().exists());
}

#[test]
#[serial]
fn retrieve_role_from_markdown_file() {
    let _guard = HelperConfigDirGuard::new();
    let roles_dir = paths::roles_dir();
    create_dir_all(&roles_dir).unwrap();
    write(
        roles_dir.join("pirate.md"),
        "You are a pirate. Speak only in pirate language.",
    )
    .unwrap();

    let ctx = create_test_ctx();
    let role = ctx.retrieve_role(&ctx.app.config, "pirate").unwrap();
    assert_eq!(role.name(), "pirate");
    assert!(role.prompt().contains("pirate"));
}

#[test]
#[serial]
fn retrieve_role_builtin_exists() {
    let _guard = HelperConfigDirGuard::new();
    let ctx = create_test_ctx();
    let names = paths::list_roles(true);
    if !names.is_empty() {
        let role = ctx.retrieve_role(&ctx.app.config, &names[0]);
        assert!(role.is_ok());
    }
}

#[test]
#[serial]
fn retrieve_role_nonexistent_errors() {
    let _guard = HelperConfigDirGuard::new();
    let ctx = create_test_ctx();
    let result = ctx.retrieve_role(&ctx.app.config, "definitely_not_a_real_role_xyz");
    assert!(result.is_err());
}

#[test]
fn toggled_enabled_macros_covers_all_transitions() {
    let all_active = strings(&["a", "b", "c"]);
    type ToggleCase = (Option<Vec<String>>, &'static str, bool, Option<Vec<String>>);
    let cases: Vec<ToggleCase> = vec![
        (None, "a", true, None),
        (Some(strings(&["a"])), "a", true, None),
        (Some(strings(&["a"])), "b", true, Some(strings(&["a", "b"]))),
        (None, "b", false, Some(strings(&["a", "c"]))),
        (
            Some(strings(&["a", "b"])),
            "b",
            false,
            Some(strings(&["a"])),
        ),
        (Some(strings(&["a"])), "b", false, None),
    ];
    for (current, name, enable, expected) in cases {
        let result = toggled_enabled_macros(current.as_deref(), &all_active, name, enable);
        assert_eq!(
            result, expected,
            "current={current:?} name={name} enable={enable}"
        );
    }
}

#[test]
fn new_macro_rejects_reserved_names() {
    let ctx = create_test_ctx();
    let app = ctx.app.config.clone();
    for name in RESERVED_MACRO_NAMES {
        let err = ctx.new_macro(&app, name).unwrap_err();
        assert_eq!(
            err.to_string(),
            format!("'{name}' is a reserved macro name")
        );
    }
}

#[test]
fn macro_lock_owner_names_the_owning_config() {
    let mut ctx = create_test_ctx();
    assert_eq!(ctx.macro_lock_owner(MacroAllowlistLevel::Role), "role");
    ctx.role = Some(Role::new("coder", "prompt"));
    assert_eq!(
        ctx.macro_lock_owner(MacroAllowlistLevel::Role),
        "role:coder"
    );
    assert_eq!(
        ctx.macro_lock_owner(MacroAllowlistLevel::Global),
        "global config"
    );
}
