use super::*;
use crate::config::agent::AgentConfig;
use crate::config::child_sessions::{self, ChildSessionRoot, RootFile};
use crate::config::mesh_config::MeshConfig;
use crate::config::notices::NoticeChange;
use crate::config::request_context::test_support::{
    HelperConfigDirGuard, StubServers, agent_mcp_toggle_ctx, attach_uid_root, attach_uid_root_with,
    bootstrap_mcp_servers, child_bytes, child_present, clean_loaded_session_ctx, complete_turn,
    create_test_ctx, ctx_seating_a_chat_agent_that_requires_tone, dir_entries, exchange_counts,
    fork_session, hooks_map_of, knock_filed, loaded_session_ctx, marker_captures,
    proc_root_with_dir, retention_root_file, retention_time, root_uid, running_mcp_servers,
    session_dirty, session_uid, sorted_child_names, string_set, strings, test_decl, toggle_agent,
    toggle_mcp, use_session_with_stubs, write_child, write_session_file,
};
use crate::config::request_context::{BEFORE_EMPTIED_DIR_REMOVAL, RequestContext};
use crate::config::session::{INTERRUPTED_RESPONSE_TEXT, Session, SessionScope};
use crate::config::todo::TodoList;
use crate::config::tool_scope::{ToolScope, sanitize_display_text};
use crate::config::{
    Agent, AppConfig, AppState, Input, LastMessage, Role, RoleLike, TEMP_SESSION_NAME, WorkingMode,
};
use crate::events::{Event, Origin};
use crate::graph;
use crate::hooks::test_sink;
use crate::prompt::{PromptAction, PromptAnswer, PromptRequest, ScriptedPrompter, prompt_events};
use crate::supervisor::mailbox::Inbox;
#[cfg(unix)]
use crate::testing::EnvVarGuard;
use crate::testing::{install_log_collector, warn_snapshot};
use crate::utils::get_env_name;
use crate::utils::process::ProcessStamp;
use serial_test::serial;
use std::env;
use std::fs::{self, create_dir_all, read_dir, read_to_string, remove_dir_all, remove_file, write};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

#[test]
fn compression_model_none_when_unset() {
    let ctx = create_test_ctx();
    assert_eq!(ctx.compression_model(), None);
}

#[test]
fn compression_model_uses_app_config_without_agent() {
    let mut ctx = create_test_ctx();
    ctx.app = Arc::new(AppState {
        config: Arc::new(AppConfig {
            compression_model: Some("openai:app-model".to_string()),
            ..(*ctx.app.config).clone()
        }),
        ..(*ctx.app).clone()
    });
    assert_eq!(
        ctx.compression_model(),
        Some("openai:app-model".to_string())
    );
}

#[test]
fn compression_model_agent_overrides_app_config() {
    let mut ctx = create_test_ctx();
    ctx.app = Arc::new(AppState {
        config: Arc::new(AppConfig {
            compression_model: Some("openai:app-model".to_string()),
            ..(*ctx.app.config).clone()
        }),
        ..(*ctx.app).clone()
    });
    ctx.agent = Some(Agent::test_new(AgentConfig {
        name: "test-agent".to_string(),
        compression_model: Some("openai:agent-model".to_string()),
        ..AgentConfig::default()
    }));
    assert_eq!(
        ctx.compression_model(),
        Some("openai:agent-model".to_string())
    );
}

#[test]
fn brief_model_none_when_unset() {
    let ctx = create_test_ctx();
    assert_eq!(ctx.brief_model(), None);
}

#[test]
fn brief_model_uses_app_config_without_agent() {
    let mut ctx = create_test_ctx();
    ctx.app = Arc::new(AppState {
        config: Arc::new(AppConfig {
            mesh: MeshConfig {
                brief_model: Some("openai:app-model".to_string()),
                ..MeshConfig::default()
            },
            ..(*ctx.app.config).clone()
        }),
        ..(*ctx.app).clone()
    });
    assert_eq!(ctx.brief_model(), Some("openai:app-model".to_string()));
}

#[test]
fn brief_model_agent_overrides_app_config() {
    let mut ctx = create_test_ctx();
    ctx.app = Arc::new(AppState {
        config: Arc::new(AppConfig {
            mesh: MeshConfig {
                brief_model: Some("openai:app-model".to_string()),
                ..MeshConfig::default()
            },
            ..(*ctx.app.config).clone()
        }),
        ..(*ctx.app).clone()
    });
    ctx.agent = Some(Agent::test_new(AgentConfig {
        name: "test-agent".to_string(),
        brief_model: Some("openai:agent-model".to_string()),
        ..AgentConfig::default()
    }));
    assert_eq!(ctx.brief_model(), Some("openai:agent-model".to_string()));
}

#[test]
fn envoy_model_none_when_unset() {
    let ctx = create_test_ctx();
    assert_eq!(ctx.envoy_model(), None);
}

#[test]
fn envoy_model_uses_app_config_without_agent() {
    let mut ctx = create_test_ctx();
    ctx.app = Arc::new(AppState {
        config: Arc::new(AppConfig {
            mesh: MeshConfig {
                envoy_model: Some("openai:app-model".to_string()),
                ..MeshConfig::default()
            },
            ..(*ctx.app.config).clone()
        }),
        ..(*ctx.app).clone()
    });
    assert_eq!(ctx.envoy_model(), Some("openai:app-model".to_string()));
}

#[test]
#[serial]
fn a_resumed_session_starts_the_agents_current_servers_plus_its_additions() {
    let _guard = HelperConfigDirGuard::new();
    let mut servers = StubServers::new();
    let mut ctx =
        agent_mcp_toggle_ctx(&["declsrv", "dropsrv"], &["declsrv", "dropsrv", "othersrv"]);
    use_session_with_stubs(&mut ctx, &mut servers, "mcp-shrink");
    toggle_mcp(&mut ctx, &mut servers, "enable", "othersrv").unwrap();
    assert_eq!(
        running_mcp_servers(&ctx),
        string_set(&["declsrv", "dropsrv", "othersrv"])
    );
    ctx.save_session(None, None).unwrap();
    ctx.session = None;

    ctx.agent = Some(toggle_agent(&["declsrv"]));
    use_session_with_stubs(&mut ctx, &mut servers, "mcp-shrink");

    assert_eq!(
        running_mcp_servers(&ctx),
        string_set(&["declsrv", "othersrv"])
    );
    assert_eq!(
        bootstrap_mcp_servers(&ctx),
        Some(strings(&["declsrv", "othersrv"]))
    );
}

/// A repeated `.mcp enable` adds the server once, and the
/// session file carries it in its own `mcp_server_additions` field.
#[test]
#[serial]
fn repeated_agent_mcp_enable_adds_once_and_persists_the_new_field() {
    let _guard = HelperConfigDirGuard::new();
    let mut servers = StubServers::new();
    let mut ctx = agent_mcp_toggle_ctx(&["declsrv"], &["declsrv", "othersrv"]);

    toggle_mcp(&mut ctx, &mut servers, "enable", "othersrv").unwrap();
    toggle_mcp(&mut ctx, &mut servers, "enable", "othersrv").unwrap();
    assert_eq!(ctx.agent_mcp_additions, strings(&["othersrv"]));

    use_session_with_stubs(&mut ctx, &mut servers, "repeat-adds");
    toggle_mcp(&mut ctx, &mut servers, "enable", "othersrv").unwrap();
    assert_eq!(
        ctx.session.as_ref().unwrap().mcp_server_additions(),
        strings(&["othersrv"])
    );
    ctx.save_session(None, None).unwrap();
    let path = ctx.session.as_ref().unwrap().path().unwrap().to_path_buf();
    let saved: serde_yaml::Value =
        serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        saved["mcp_server_additions"],
        serde_yaml::to_value(strings(&["othersrv"])).unwrap(),
        "{saved:?}"
    );
}

#[test]
#[serial]
fn an_addition_the_agent_declares_by_resume_time_is_pruned() {
    let _guard = HelperConfigDirGuard::new();
    let mut servers = StubServers::new();
    let mut ctx = agent_mcp_toggle_ctx(&["declsrv"], &["declsrv", "othersrv"]);
    use_session_with_stubs(&mut ctx, &mut servers, "mcp-prune");
    toggle_mcp(&mut ctx, &mut servers, "enable", "othersrv").unwrap();
    ctx.save_session(None, None).unwrap();
    ctx.session = None;

    ctx.agent = Some(toggle_agent(&["declsrv", "othersrv"]));
    use_session_with_stubs(&mut ctx, &mut servers, "mcp-prune");

    assert!(
        ctx.session
            .as_ref()
            .unwrap()
            .mcp_server_additions()
            .is_empty()
    );
    assert_eq!(
        running_mcp_servers(&ctx),
        string_set(&["declsrv", "othersrv"])
    );
    let err = toggle_mcp(&mut ctx, &mut servers, "disable", "othersrv").unwrap_err();
    assert!(err.to_string().contains("comes from the config"), "{err}");
}

#[test]
#[serial]
fn a_new_session_carrying_in_memory_additions_stays_clean_and_saves_them() {
    let _guard = HelperConfigDirGuard::new();
    let mut servers = StubServers::new();
    let mut ctx = agent_mcp_toggle_ctx(&["declsrv"], &["declsrv", "othersrv"]);
    ctx.agent_mcp_additions = strings(&["othersrv"]);

    use_session_with_stubs(&mut ctx, &mut servers, "mcp-clean");

    let session = ctx.session.as_ref().unwrap();
    assert!(!session.dirty());
    assert_eq!(session.mcp_server_additions(), strings(&["othersrv"]));
    ctx.save_session(None, None).unwrap();
    let path = ctx.session.as_ref().unwrap().path().unwrap().to_path_buf();
    let saved: serde_yaml::Value =
        serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        saved["mcp_server_additions"],
        serde_yaml::to_value(strings(&["othersrv"])).unwrap(),
        "{saved:?}"
    );
}

#[test]
fn exit_session_clears_session() {
    let mut ctx = create_test_ctx();
    ctx.session = Some(Session::default());
    assert!(ctx.session.is_some());
    ctx.exit_session().unwrap();
    assert!(ctx.session.is_none());
}

#[test]
fn ending_the_session_clears_the_session_note_and_keeps_the_user_note() {
    let mut ctx = create_test_ctx();
    ctx.session = Some(Session::default());
    ctx.app
        .mesh
        .set_user_brief(Some("Ask before merging".into()));
    ctx.app
        .mesh
        .set_session_note(Some("Chose the streaming parser".into()));

    let mut child = create_test_ctx();
    child.app = Arc::clone(&ctx.app);
    child.current_depth = 1;
    child.self_agent_id = Some("child-1".into());
    child.session = Some(Session::default());
    child.exit_session().unwrap();
    assert!(
        ctx.app.mesh.session_note().is_some(),
        "a child's session is not the one the note was written for"
    );

    ctx.exit_session().unwrap();

    assert!(ctx.app.mesh.session_note().is_none());
    assert_eq!(
        ctx.app.mesh.user_brief().unwrap().as_str(),
        "Ask before merging"
    );
}

#[test]
fn a_forked_branch_ending_its_session_leaves_the_roots_session_note() {
    let mut ctx = create_test_ctx();
    ctx.session = Some(Session::default());
    ctx.app
        .mesh
        .set_session_note(Some("Chose the streaming parser".into()));

    let mut branch = create_test_ctx();
    branch.app = Arc::clone(&ctx.app);
    branch.forked_branch = true;
    branch.session = Some(Session::default());
    branch.exit_session().unwrap();

    assert_eq!(
        ctx.app.mesh.session_note().unwrap().as_str(),
        "Chose the streaming parser"
    );
}

#[test]
#[serial]
fn exit_session_asks_to_save_with_the_context_origin() {
    let mut ctx = create_test_ctx();
    ctx.working_mode = WorkingMode::Repl;
    ctx.self_agent_id = Some("exit-origin-x7x".into());
    ctx.current_depth = 1;
    let mut session = Session::default();
    session.set_save_session(None);
    session.mark_dirty();
    ctx.session = Some(session);
    ctx.prompter = Arc::new(ScriptedPrompter::new(vec![PromptAnswer::Confirmed(false)]));
    let recording = crate::events::RecordingSink::install();

    ctx.exit_session().unwrap();

    let (requested, _) = prompt_events(recording.drain(), "Save session?");
    let origins: Vec<Origin> = requested
        .into_iter()
        .filter_map(|event| match event {
            Event::PromptRequested { origin, .. } => Some(origin),
            _ => None,
        })
        .collect();
    assert_eq!(origins, vec![Origin::from(&ctx)]);
    assert_eq!(origins[0].agent_id.as_deref(), Some("exit-origin-x7x"));
}

#[test]
fn empty_session_clears_messages() {
    let mut ctx = create_test_ctx();
    ctx.session = Some(Session::default());
    ctx.empty_session().unwrap();
    assert!(ctx.session.is_some());
    assert!(ctx.session.as_ref().unwrap().is_empty());
}

#[test]
fn last_graph_branch_is_copied_by_fork_for_branch_and_reset_for_a_child() {
    let mut ctx = create_test_ctx();
    ctx.set_last_graph_branch(graph::route::Branch::Chat, true);
    assert_eq!(
        ctx.last_graph_branch,
        Some((graph::route::Branch::Chat, true))
    );

    let branch = ctx.fork_for_branch();
    assert_eq!(branch.last_graph_branch, ctx.last_graph_branch);

    let child = RequestContext::new_for_child(
        Arc::clone(&ctx.app),
        &ctx,
        1,
        Arc::new(Inbox::new()),
        "agent_test_1".to_string(),
    );
    assert_eq!(child.last_graph_branch, None);
}

/// The sessions dir is a regular file, so the save inside `Session::exit`
/// fails; the context must still forget the session's turn state.
#[test]
#[serial]
fn exit_session_breaks_continuity_and_resets_graph_state_even_when_the_save_fails() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    let mut session = Session::default();
    session.set_name("pinned".into());
    session.set_save_session(Some(true));
    let sessions_dir = ctx.sessions_dir_for(session.scope());
    create_dir_all(sessions_dir.parent().unwrap()).unwrap();
    write(&sessions_dir, "not a directory").unwrap();
    ctx.session = Some(session);
    let input = Input::from_str(&ctx, "what happened?", None).unwrap();
    ctx.last_message = Some(LastMessage::new(input, "it worked".to_string()));
    assert!(ctx.last_message.as_ref().unwrap().continuous);
    ctx.set_last_graph_branch(graph::route::Branch::Chat, false);
    ctx.graph_chat_fc_warned = true;
    ctx.edit_todos(|t| t.init("Ship feature"));
    ctx.edit_todos(|t| t.pause("Which database?"));

    let err = ctx.exit_session().unwrap_err();

    assert!(
        format!("{err:#}").contains("Failed to write session"),
        "{err:#}"
    );
    assert!(ctx.session.is_none());
    assert!(!ctx.last_message.as_ref().unwrap().continuous);
    assert_eq!(ctx.last_graph_branch, None);
    assert!(!ctx.graph_chat_fc_warned);
    assert_eq!(*ctx.todo().list(), TodoList::default());
    assert!(ctx.todo().paused().is_none());
}

#[test]
fn exit_session_clears_prompt_memory() {
    let mut ctx = create_test_ctx();
    ctx.session = Some(Session::default());
    let req = PromptRequest {
        tool: Some("fake_tool".to_string()),
        ..ctx.prompt_request(PromptAction::Confirm, "again? mem-9c", Vec::new(), None)
    };
    ctx.prompt_memory.remember(&req);
    assert_eq!(ctx.prompt_memory.auto_answer(&req), Some(true));

    ctx.exit_session().unwrap();

    assert_eq!(ctx.prompt_memory.auto_answer(&req), None);
}

#[test]
fn exit_session_without_a_session_keeps_prompt_memory() {
    let mut ctx = create_test_ctx();
    let req = PromptRequest {
        tool: Some("fake_tool".to_string()),
        ..ctx.prompt_request(PromptAction::Confirm, "again? mem-2v", Vec::new(), None)
    };
    ctx.prompt_memory.remember(&req);

    ctx.exit_session().unwrap();

    assert_eq!(ctx.prompt_memory.auto_answer(&req), Some(true));
}

fn remembered_request(ctx: &RequestContext) -> PromptRequest {
    PromptRequest {
        tool: Some("fake_tool".to_string()),
        ..ctx.prompt_request(PromptAction::Confirm, "run it? ysf-3m1", Vec::new(), None)
    }
}

#[test]
#[serial]
fn yes_for_session_answers_without_the_prompter_until_the_session_exits() {
    let sink = crate::events::RecordingSink::install();
    let mut ctx = create_test_ctx();
    ctx.session = Some(Session::default());
    ctx.prompter = Arc::new(ScriptedPrompter::refusing());
    ctx.prompt_memory.remember(&remembered_request(&ctx));

    let answer = ctx.prompt(remembered_request(&ctx)).unwrap();
    assert_eq!(answer, PromptAnswer::Confirmed(true));
    let (requested, answered) = prompt_events(sink.drain(), "run it? ysf-3m1");
    let [Event::PromptRequested { id, tool, .. }] = requested.as_slice() else {
        panic!("{requested:?}");
    };
    assert_eq!(tool.as_deref(), Some("fake_tool"));
    assert_eq!(
        answered,
        vec![Event::PromptAnswered {
            id: id.clone(),
            answer: "yes".to_string(),
            auto: true,
        }]
    );

    ctx.exit_session().unwrap();
    let prompter = Arc::new(ScriptedPrompter::new(vec![PromptAnswer::Confirmed(false)]));
    ctx.prompter = prompter.clone();
    let answer = ctx.prompt(remembered_request(&ctx)).unwrap();
    assert_eq!(answer, PromptAnswer::Confirmed(false));
    assert_eq!(prompter.requests().len(), 1);
}

#[test]
fn prepare_fork_refuses_forking_onto_own_name() {
    let mut ctx = create_test_ctx();
    let mut session = Session::default();
    session.set_name("same".to_string());
    ctx.session = Some(session);

    let err = ctx.prepare_fork(Some("same")).unwrap_err().to_string();

    assert!(
        err.contains("Cannot fork 'same' onto its own name"),
        "{err}"
    );
    assert_eq!(ctx.session.as_ref().unwrap().mesh_instance_id(), None);
}

#[test]
#[serial]
fn prepare_fork_leaves_context_on_original_until_commit_and_gives_fork_fresh_id() {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let sessions_dir = env::temp_dir().join(format!("coyote-fork-session-mesh-{unique}"));
    let _env = crate::testing::EnvVarGuard::set(get_env_name("sessions_dir"), &sessions_dir);

    let mut ctx = create_test_ctx();
    let mut session = Session::default();
    session.set_name("original".to_string());
    let original_id = session.ensure_mesh_instance_id().to_string();
    ctx.session = Some(session);

    let pending = ctx.prepare_fork(Some("forked")).unwrap();

    let still_live = ctx.session.as_ref().unwrap();
    assert_eq!(still_live.name(), "original");
    assert_eq!(still_live.mesh_instance_id(), Some(original_id.as_str()));
    assert!(sessions_dir.join("forked.yaml").exists());
    let rekey = pending.rekey.clone();

    let forked = ctx.commit_fork(pending);

    let live = ctx.session.as_ref().unwrap();
    assert_eq!(live.name(), "forked");
    assert_eq!(forked.from, "original");
    assert_eq!(forked.to, "forked");
    assert_eq!(
        rekey.original_instance_id.as_deref(),
        Some(original_id.as_str())
    );
    assert_eq!(
        Some(rekey.fork_instance_id.as_str()),
        live.mesh_instance_id()
    );
    assert_ne!(rekey.fork_instance_id, original_id);

    let on_disk = |name: &str| -> Session {
        let yaml = std::fs::read_to_string(sessions_dir.join(format!("{name}.yaml"))).unwrap();
        serde_yaml::from_str(&yaml).unwrap()
    };
    assert_eq!(
        on_disk("original").mesh_instance_id(),
        Some(original_id.as_str())
    );
    assert_eq!(
        on_disk("forked").mesh_instance_id(),
        Some(rekey.fork_instance_id.as_str())
    );

    remove_dir_all(&sessions_dir).unwrap();
}

#[test]
#[serial]
fn abandon_fork_removes_the_fork_file_and_leaves_context_on_original() {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let sessions_dir = env::temp_dir().join(format!("coyote-abandon-fork-{unique}"));
    let _env = crate::testing::EnvVarGuard::set(get_env_name("sessions_dir"), &sessions_dir);

    let mut ctx = create_test_ctx();
    let mut session = Session::default();
    session.set_name("original".to_string());
    ctx.session = Some(session);
    let pending = ctx.prepare_fork(Some("forked")).unwrap();
    assert!(sessions_dir.join("forked.yaml").exists());

    ctx.abandon_fork(pending);

    assert!(!sessions_dir.join("forked.yaml").exists());
    assert!(sessions_dir.join("original.yaml").exists());
    assert_eq!(ctx.session.as_ref().unwrap().name(), "original");

    remove_dir_all(&sessions_dir).unwrap();
}

#[test]
fn before_chat_completion_refreshes_declared_function_names() {
    let mut ctx = create_test_ctx();
    ctx.tool_scope.functions.append_job_functions();
    ctx.tool_scope
        .functions
        .append_declaration(test_decl("echo"));
    let mut role = Role::new("r", "p");
    role.set_enabled_tools(Some(vec!["echo".to_string()]));
    let input = Input::from_str(&ctx, "hello", Some(role)).unwrap();
    ctx.before_chat_completion(&input).unwrap();

    assert_eq!(ctx.declared_function_names.len(), 7);
    assert!(ctx.declared_function_names.contains("job__start"));
    assert!(ctx.declared_function_names.contains("echo"));

    ctx.tool_scope = ToolScope::default();
    let mut role = Role::new("r", "p");
    role.set_enabled_tools(Some(vec!["echo".to_string()]));
    let input = Input::from_str(&ctx, "hello again", Some(role)).unwrap();
    ctx.before_chat_completion(&input).unwrap();

    assert!(
        ctx.declared_function_names.is_empty(),
        "stash must be refreshed on every request"
    );
}

#[test]
fn exit_rag_clears_rag() {
    let mut ctx = create_test_ctx();
    assert!(ctx.rag.is_none());
    ctx.exit_rag().unwrap();
    assert!(ctx.rag.is_none());
}

#[test]
fn discontinuous_last_message_sets_continuous_false() {
    let mut ctx = create_test_ctx();
    let input = Input::from_str(&ctx, "test", None).unwrap();
    ctx.last_message = Some(LastMessage::new(input, "reply".to_string()));
    assert!(ctx.last_message.as_ref().unwrap().continuous);
    ctx.discontinuous_last_message();
    assert!(!ctx.last_message.as_ref().unwrap().continuous);
}

#[test]
fn discontinuous_last_message_noop_when_none() {
    let mut ctx = create_test_ctx();
    assert!(ctx.last_message.is_none());
    ctx.discontinuous_last_message();
    assert!(ctx.last_message.is_none());
}

#[test]
fn before_chat_completion_sets_last_message() {
    let mut ctx = create_test_ctx();
    let input = Input::from_str(&ctx, "hello", None).unwrap();
    ctx.before_chat_completion(&input).unwrap();
    assert!(ctx.last_message.is_some());
    let lm = ctx.last_message.as_ref().unwrap();
    assert_eq!(lm.output, "");
    assert!(lm.continuous);
}

#[test]
fn on_chat_completion_error_without_session_sets_last_message_discontinuous() {
    let mut ctx = create_test_ctx();
    let app = Arc::clone(&ctx.app.config);
    let input = Input::from_str(&ctx, "hello", None).unwrap();

    ctx.on_chat_completion_error(app.as_ref(), &input);

    let lm = ctx.last_message.as_ref().unwrap();
    assert_eq!(lm.output, "");
    assert!(!lm.continuous, "no session means recovery is not possible");
}

#[test]
fn on_chat_completion_error_with_session_sets_last_message_continuous() {
    let mut ctx = create_test_ctx();
    ctx.app = Arc::new(AppState {
        config: Arc::new(AppConfig {
            dry_run: true,
            ..(*ctx.app.config).clone()
        }),
        ..(*ctx.app).clone()
    });
    ctx.session = Some(Session::default());
    let app = Arc::clone(&ctx.app.config);
    let input = Input::from_str(&ctx, "hello", None).unwrap();

    ctx.on_chat_completion_error(app.as_ref(), &input);

    let lm = ctx.last_message.as_ref().unwrap();
    assert_eq!(lm.output, "");
    assert!(lm.continuous, "session present means .recover is available");
}

#[test]
fn on_chat_completion_error_with_session_checkpoints_session_messages() {
    let mut ctx = create_test_ctx();
    ctx.session = Some(Session::default());
    assert!(ctx.session.as_ref().unwrap().is_empty());
    let app = Arc::clone(&ctx.app.config);
    let input = Input::from_str(&ctx, "hello", None).unwrap();
    ctx.on_chat_completion_error(app.as_ref(), &input);
    assert!(
        !ctx.session.as_ref().unwrap().is_empty(),
        "session should have the interrupted turn checkpointed"
    );
}

#[test]
fn has_recoverable_interruption_false_by_default() {
    let ctx = create_test_ctx();
    assert!(!ctx.has_recoverable_interruption());
}

#[test]
fn has_recoverable_interruption_true_for_live_interrupted_turn() {
    let mut ctx = create_test_ctx();
    ctx.session = Some(Session::default());
    let app = Arc::clone(&ctx.app.config);
    let input = Input::from_str(&ctx, "hello", None).unwrap();

    ctx.on_chat_completion_error(app.as_ref(), &input);

    assert!(ctx.has_recoverable_interruption());
}

#[test]
fn has_recoverable_interruption_false_after_normal_exchange() {
    let mut ctx = create_test_ctx();
    ctx.session = Some(Session::default());
    let input = Input::from_str(&ctx, "hello", None).unwrap();
    ctx.session
        .as_mut()
        .unwrap()
        .add_message(&input, "all done")
        .unwrap();

    assert!(!ctx.has_recoverable_interruption());
}

#[test]
fn has_recoverable_interruption_survives_session_save_and_reload() {
    // Simulates the full user flow: a turn crashes mid-tool-loop (the
    // checkpoint lands in the session), the user runs `.save session`,
    // exits, and a fresh process resumes the session. The in-memory
    // last_message is gone; only the persisted checkpoint can mark the
    // session recoverable for `.recover`.
    let mut ctx = create_test_ctx();
    ctx.session = Some(Session::default());
    let app = Arc::clone(&ctx.app.config);
    let input = Input::from_str(&ctx, "hello", None).unwrap();
    ctx.on_chat_completion_error(app.as_ref(), &input);

    let yaml = serde_yaml::to_string(ctx.session.as_ref().unwrap()).unwrap();
    let reloaded: Session = serde_yaml::from_str(&yaml).unwrap();

    let mut resumed_ctx = create_test_ctx();
    resumed_ctx.session = Some(reloaded);
    assert!(resumed_ctx.last_message.is_none());
    assert!(
        resumed_ctx.has_recoverable_interruption(),
        ".recover must work on a session resumed after an interrupted turn"
    );
}

#[test]
fn fork_base_name_strips_fork_suffix() {
    assert_eq!(fork_base_name("my-session-fork-1"), "my-session");
    assert_eq!(fork_base_name("my-session-fork-42"), "my-session");
}

#[test]
fn fork_base_name_leaves_plain_names_unchanged() {
    assert_eq!(fork_base_name("my-session"), "my-session");
    assert_eq!(fork_base_name("research"), "research");
}

#[test]
fn fork_base_name_ignores_non_numeric_suffix() {
    assert_eq!(fork_base_name("my-session-fork-abc"), "my-session-fork-abc");
    assert_eq!(fork_base_name("my-session-fork-"), "my-session-fork-");
}

#[test]
fn fork_base_name_flattens_nested_forks() {
    assert_eq!(
        fork_base_name("my-session-fork-1-fork-2"),
        "my-session-fork-1"
    );
}

#[test]
fn is_compressing_session_false_when_no_session() {
    let ctx = create_test_ctx();
    assert!(!ctx.is_compressing_session());
}

#[test]
fn is_compressing_session_false_with_default_session() {
    let mut ctx = create_test_ctx();
    ctx.session = Some(Session::default());
    assert!(!ctx.is_compressing_session());
}

#[test]
#[serial]
fn after_chat_completion_leaves_the_file_alone_unless_autosaving() {
    let _config = HelperConfigDirGuard::new();
    for save_session in [None, Some(false)] {
        let (mut ctx, path) = loaded_session_ctx("per-turn-off");
        let before = read_to_string(&path).unwrap();
        ctx.session.as_mut().unwrap().set_save_session(save_session);

        complete_turn(&mut ctx, "hello", "reply");

        assert_eq!(
            read_to_string(&path).unwrap(),
            before,
            "save_session {save_session:?} must not write per turn"
        );
        assert!(ctx.session.as_ref().unwrap().dirty());
    }
}

#[test]
#[serial]
fn after_chat_completion_honours_save_session_this_time() {
    let _config = HelperConfigDirGuard::new();
    let (mut ctx, path) = loaded_session_ctx("per-turn-once");
    assert_eq!(ctx.session.as_ref().unwrap().save_session(), None);
    ctx.set_save_session_this_time().unwrap();

    complete_turn(&mut ctx, "hello", "reply");

    assert!(read_to_string(&path).unwrap().contains("reply"));
}

#[test]
#[serial]
fn checkpoint_session_to_disk_skips_dry_run() {
    let _config = HelperConfigDirGuard::new();
    let (mut ctx, path) = loaded_session_ctx("per-turn-dry");
    let before = read_to_string(&path).unwrap();
    ctx.session.as_mut().unwrap().set_save_session(Some(true));
    ctx.update_app_config(|app| app.dry_run = true);
    assert!(ctx.session.as_ref().unwrap().dirty());

    complete_turn(&mut ctx, "hello", "reply");
    let dry_run = ctx.app.config.dry_run;
    ctx.checkpoint_session_to_disk(dry_run).unwrap();

    assert_eq!(read_to_string(&path).unwrap(), before);
    assert!(ctx.session.as_ref().unwrap().dirty());
}

/// A root context's session is the user's own: a write failure is
/// logged and the turn goes on, the session staying dirty for the next
/// attempt. Only a child context turns the failure into an error.
#[cfg(unix)]
#[test]
#[serial]
fn a_root_context_only_warns_when_its_session_cannot_be_written() {
    use std::os::unix::fs::PermissionsExt;
    let _config = HelperConfigDirGuard::new();
    install_log_collector();
    let (mut ctx, path) = loaded_session_ctx("per-turn-root-readonly");
    ctx.session.as_mut().unwrap().set_save_session(Some(true));
    assert!(ctx.self_agent_id.is_none());
    let input = Input::from_str(&ctx, "hello", None).unwrap();
    ctx.session
        .as_mut()
        .unwrap()
        .add_message(&input, "reply")
        .unwrap();
    let sessions_dir = path.parent().unwrap().to_path_buf();
    let before = read_to_string(&path).unwrap();
    let warns_before = warn_snapshot().len();
    std::fs::set_permissions(&sessions_dir, std::fs::Permissions::from_mode(0o500)).unwrap();
    let _restore = crate::testing::RestoreMode(sessions_dir.clone(), 0o700);
    if crate::testing::mode_bits_are_ignored_in(&sessions_dir) {
        return;
    }

    let result = ctx.checkpoint_session_to_disk(false);

    result.unwrap();
    assert_eq!(read_to_string(&path).unwrap(), before);
    assert!(ctx.session.as_ref().unwrap().dirty());
    let new_warns: Vec<String> = warn_snapshot().into_iter().skip(warns_before).collect();
    assert!(
        new_warns.iter().any(|line| {
            line.starts_with("Failed to checkpoint session 'per-turn-root-readonly': ")
        }),
        "{new_warns:?}"
    );
}

#[test]
#[serial]
fn ensure_child_session_root_mints_a_uid_on_a_persisted_root_session_once() {
    let _config = HelperConfigDirGuard::new();
    let mut ctx = clean_loaded_session_ctx("child-root-mint");
    assert_eq!(session_uid(&ctx), None);

    let root = ctx.ensure_child_session_root().unwrap();
    let ChildSessionRoot::Uid(uid) = *root else {
        panic!("expected a uid root, got {root:?}");
    };
    assert_eq!(session_uid(&ctx), Some(uid));
    assert!(session_dirty(&ctx));

    let again = ctx.ensure_child_session_root().unwrap();
    assert!(Arc::ptr_eq(&root, &again));
    assert_eq!(session_uid(&ctx), Some(uid));
}

#[test]
#[serial]
fn ensure_child_session_root_keeps_a_uid_the_session_already_has() {
    let _config = HelperConfigDirGuard::new();
    let mut ctx = clean_loaded_session_ctx("child-root-keep");
    let fixed = Uuid::new_v4();
    ctx.session.as_mut().unwrap().set_uid(Some(fixed));
    ctx.checkpoint_session_to_disk(false).unwrap();
    assert!(!session_dirty(&ctx));

    let root = ctx.ensure_child_session_root().unwrap();

    assert_eq!(*root, ChildSessionRoot::Uid(fixed));
    assert_eq!(session_uid(&ctx), Some(fixed));
    assert!(!session_dirty(&ctx));
}

#[test]
fn ensure_child_session_root_keys_a_sessionless_root_on_the_process_stamp() {
    let mut ctx = create_test_ctx();
    assert!(ctx.session.is_none());

    let root = ctx.ensure_child_session_root().unwrap();

    assert_eq!(*root, ChildSessionRoot::from_stamp(ProcessStamp::current()));
}

#[test]
#[serial]
fn a_child_shares_its_parents_child_session_root_and_never_resolves_its_own() {
    let _config = HelperConfigDirGuard::new();
    let mut parent = clean_loaded_session_ctx("child-root-child");
    let root = parent.ensure_child_session_root().unwrap();
    let mut child = RequestContext::new_for_child(
        Arc::clone(&parent.app),
        &parent,
        1,
        Arc::new(Inbox::new()),
        "agent_child_1".to_string(),
    );
    let shared = child.ensure_child_session_root().unwrap();
    assert!(Arc::ptr_eq(&root, &shared));

    let unresolved = clean_loaded_session_ctx("child-root-orphan");
    let mut orphan = RequestContext::new_for_child(
        Arc::clone(&unresolved.app),
        &unresolved,
        1,
        Arc::new(Inbox::new()),
        "agent_child_2".to_string(),
    );
    assert_eq!(orphan.ensure_child_session_root(), None);
    assert_eq!(session_uid(&unresolved), None);
}

#[test]
#[serial]
fn a_fork_shares_a_resolved_root_and_never_mints_one_for_the_session() {
    let _config = HelperConfigDirGuard::new();
    let mut ctx = clean_loaded_session_ctx("child-root-fork");
    let root = ctx.ensure_child_session_root().unwrap();
    let mut fork = ctx.fork_for_branch();
    let shared = fork.ensure_child_session_root().unwrap();
    assert!(Arc::ptr_eq(&root, &shared));

    let unresolved = clean_loaded_session_ctx("child-root-fork-unresolved");
    let mut fork = unresolved.fork_for_branch();
    assert!(!fork.persists_session);
    assert_eq!(fork.ensure_child_session_root(), None);
    assert_eq!(session_uid(&fork), None);
    assert!(!session_dirty(&fork));

    let mut sessionless_fork = create_test_ctx().fork_for_branch();
    let root = sessionless_fork.ensure_child_session_root().unwrap();
    assert_eq!(*root, ChildSessionRoot::from_stamp(ProcessStamp::current()));
}

fn resolutions_of(recording: &crate::events::RecordingSink, root: &Arc<ChildSessionRoot>) -> usize {
    recording
        .drain()
        .into_iter()
        .filter(|event| {
            matches!(event, Event::ChildSessionRootResolved { root: sent } if Arc::ptr_eq(sent, root))
        })
        .count()
}

#[test]
#[serial]
fn a_root_context_announces_its_child_session_root_once() {
    let _config = HelperConfigDirGuard::new();
    let mut ctx = clean_loaded_session_ctx("child-root-announce");
    let recording = crate::events::RecordingSink::install();

    let root = ctx.ensure_child_session_root().unwrap();
    ctx.ensure_child_session_root();
    ctx.ensure_child_session_root();

    assert_eq!(resolutions_of(&recording, &root), 1);
}

#[test]
#[serial]
fn a_child_context_never_announces_a_child_session_root() {
    let _config = HelperConfigDirGuard::new();
    let mut parent = clean_loaded_session_ctx("child-root-quiet");
    let root = parent.ensure_child_session_root().unwrap();
    let mut child = RequestContext::new_for_child(
        Arc::clone(&parent.app),
        &parent,
        1,
        Arc::new(Inbox::new()),
        "agent_child_quiet".to_string(),
    );
    let recording = crate::events::RecordingSink::install();

    let shared = child.ensure_child_session_root().unwrap();

    assert!(Arc::ptr_eq(&root, &shared));
    assert_eq!(resolutions_of(&recording, &root), 0);
}

/// A non-REPL exit with `save_session` unset declines the save, so a
/// root seeded before the parent was ever written has no parent path to
/// hold it and goes whole, leaving the file on disk as it was.
#[test]
#[serial]
fn exit_session_retention_removes_a_never_saved_root_on_decline() {
    let _config = HelperConfigDirGuard::new();
    let (mut ctx, path) = loaded_session_ctx("retention-decline-never-saved");
    assert!(!ctx.working_mode.is_repl());
    assert_eq!(ctx.session.as_ref().unwrap().save_session(), None);
    let parent_bytes = std::fs::read(&path).unwrap();
    let root = attach_uid_root_with(&mut ctx, retention_root_file(Vec::new(), None));
    write_child(&root, "sess_coder_0123456789ab", retention_time());

    ctx.exit_session().unwrap();

    assert!(ctx.session.is_none());
    assert!(!root.dir().exists());
    assert_eq!(std::fs::read(&path).unwrap(), parent_bytes);

    ctx.exit_session().unwrap();
    assert!(!root.dir().exists());
}

/// The defensive arm: an identity file naming a parent while
/// `last_saved_at` is unset. The producers never write that pair, but a
/// hand-edited or partially defaulted `root.yaml` reads that way, and
/// then every child is newer than a save that never happened.
#[test]
#[serial]
fn exit_session_retention_prunes_every_child_of_a_declined_never_saved_parent() {
    let _config = HelperConfigDirGuard::new();
    let (mut ctx, path) = loaded_session_ctx("retention-never-saved");
    assert!(matches!(ctx.working_mode, WorkingMode::Cmd));
    let root = attach_uid_root(&mut ctx, &path, None);
    write_child(&root, "sess_coder_0123456789ab", retention_time());
    write_child(&root, "sess_other_0123456789ab", retention_time());

    ctx.exit_session().unwrap();

    assert!(ctx.session.is_none());
    assert!(root.root_file().is_file());
    assert!(!child_present(&root, "sess_coder_0123456789ab"));
    assert!(!child_present(&root, "sess_other_0123456789ab"));
    assert!(path.is_file());
}

#[test]
#[serial]
fn exit_session_retention_prunes_only_children_newer_than_the_last_save_on_decline() {
    let _config = HelperConfigDirGuard::new();
    let (mut ctx, path) = loaded_session_ctx("retention-decline");
    assert!(!ctx.working_mode.is_repl());
    let saved_at = retention_time();
    let root = attach_uid_root(&mut ctx, &path, Some(saved_at));
    let root_bytes = std::fs::read(root.root_file()).unwrap();
    write_child(
        &root,
        "sess_old_0123456789ab",
        saved_at - chrono::Duration::seconds(10),
    );
    write_child(
        &root,
        "sess_new_0123456789ab",
        saved_at + chrono::Duration::seconds(10),
    );
    write_child(
        &root,
        "sess_newer_0123456789ab",
        saved_at + chrono::Duration::seconds(20),
    );

    ctx.exit_session().unwrap();

    assert!(root.dir().is_dir());
    assert_eq!(std::fs::read(root.root_file()).unwrap(), root_bytes);
    assert!(child_present(&root, "sess_old_0123456789ab"));
    assert!(!child_present(&root, "sess_new_0123456789ab"));
    assert!(!child_present(&root, "sess_newer_0123456789ab"));
}

#[test]
#[serial]
fn exit_session_retention_keeps_the_children_a_saving_exit_covers() {
    let _config = HelperConfigDirGuard::new();
    let (mut ctx, path) = loaded_session_ctx("retention-saved");
    let now = chrono::Utc::now();
    let old_save = now - chrono::Duration::hours(1);
    let root = attach_uid_root(&mut ctx, &path, Some(old_save));
    write_child(
        &root,
        "sess_new_0123456789ab",
        now - chrono::Duration::minutes(20),
    );
    write_child(
        &root,
        "sess_newer_0123456789ab",
        now - chrono::Duration::minutes(10),
    );
    let session = ctx.session.as_mut().unwrap();
    session.set_save_session(Some(true));
    session.mark_dirty();

    let before_exit = chrono::Utc::now();
    ctx.exit_session().unwrap();

    assert!(root.dir().is_dir());
    assert!(child_present(&root, "sess_new_0123456789ab"));
    assert!(child_present(&root, "sess_newer_0123456789ab"));
    let record = child_sessions::RootFile::load(&root.root_file()).unwrap();
    assert_eq!(
        record.parent_paths,
        vec![std::fs::canonicalize(&path).unwrap()]
    );
    assert!(record.last_saved_at.unwrap() >= before_exit);
}

#[test]
#[serial]
fn exit_session_retention_removes_the_root_when_saving_is_off() {
    let _config = HelperConfigDirGuard::new();
    let (mut ctx, path) = loaded_session_ctx("retention-off");
    let root = attach_uid_root(&mut ctx, &path, Some(retention_time()));
    write_child(
        &root,
        "sess_old_0123456789ab",
        retention_time() - chrono::Duration::seconds(10),
    );
    ctx.session.as_mut().unwrap().set_save_session(Some(false));

    ctx.exit_session().unwrap();

    assert!(path.is_file());
    assert!(!root.dir().exists());
}

#[test]
#[serial]
fn exit_session_retention_removes_the_root_when_the_parent_file_is_gone() {
    let _config = HelperConfigDirGuard::new();
    let (mut ctx, path) = loaded_session_ctx("retention-orphan");
    let root = attach_uid_root(&mut ctx, &path, Some(retention_time()));
    write_child(
        &root,
        "sess_old_0123456789ab",
        retention_time() - chrono::Duration::seconds(10),
    );
    remove_file(&path).unwrap();

    ctx.exit_session().unwrap();

    assert!(!root.dir().exists());
}

#[test]
#[serial]
fn exit_session_retention_removes_a_sessionless_process_root() {
    let _config = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    assert!(ctx.session.is_none());
    let root = ChildSessionRoot::from_stamp(ProcessStamp::current());
    root.ensure_dir(&child_sessions::RootFile::seed_at(
        retention_time(),
        ProcessStamp::current(),
        None,
    ))
    .unwrap();
    write_child(&root, "sess_coder_0123456789ab", retention_time());
    ctx.child_session_root = Some(Arc::new(root.clone()));

    ctx.exit_session().unwrap();

    assert!(!root.dir().exists());
}

/// The sessions dir is a regular file so the save fails; the root still
/// settles, and with the parent never saved its children go.
#[test]
#[serial]
fn exit_session_retention_settles_even_when_the_save_fails() {
    let _config = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    let mut session = Session::default();
    session.set_name("pinned".into());
    session.set_save_session(Some(true));
    let uid = Uuid::new_v4();
    session.set_uid(Some(uid));
    let sessions_dir = ctx.sessions_dir_for(session.scope());
    create_dir_all(sessions_dir.parent().unwrap()).unwrap();
    write(&sessions_dir, "not a directory").unwrap();
    ctx.session = Some(session);
    let root = ChildSessionRoot::Uid(uid);
    root.ensure_dir(&retention_root_file(vec![sessions_dir.clone()], None))
        .unwrap();
    write_child(&root, "sess_coder_0123456789ab", retention_time());
    ctx.child_session_root = Some(Arc::new(root.clone()));

    let err = ctx.exit_session().unwrap_err();

    assert!(
        format!("{err:#}").contains("Failed to write session"),
        "{err:#}"
    );
    assert!(root.dir().is_dir());
    assert!(!child_present(&root, "sess_coder_0123456789ab"));
}

#[test]
#[serial]
fn empty_session_removes_the_uid_dir_and_the_next_spawn_recreates_it_under_the_same_uid() {
    let _config = HelperConfigDirGuard::new();
    let (mut ctx, path) = loaded_session_ctx("empty-children");
    let root = attach_uid_root(&mut ctx, &path, Some(retention_time()));
    write_child(&root, "sess_coder_0123456789ab", retention_time());
    let uid = root_uid(&root);

    ctx.empty_session().unwrap();

    assert!(!root.dir().exists());
    assert_eq!(session_uid(&ctx), Some(uid));
    let again = ctx.ensure_child_session_root().unwrap();
    assert_eq!(*again, root);
    again
        .ensure_dir(&RootFile::seed(ProcessStamp::current(), None))
        .unwrap();
    assert!(root.children_dir().is_dir());
    assert!(!child_present(&root, "sess_coder_0123456789ab"));
}

/// The empty decides under the uid root's lock like every other
/// deleter: a holder elsewhere keeps the directory, and the lock is
/// let go before the delete since its file lives inside.
#[test]
#[serial]
fn empty_session_keeps_a_uid_dir_whose_lock_another_holder_keeps() {
    install_log_collector();
    let _config = HelperConfigDirGuard::new();
    let (mut ctx, path) = loaded_session_ctx("empty-locked");
    let root = attach_uid_root(&mut ctx, &path, Some(retention_time()));
    write_child(&root, "sess_coder_0123456789ab", retention_time());
    let held = crate::utils::fs::ExclusiveLock::acquire(&root.lock_file(), "test", Duration::ZERO)
        .unwrap();

    child_sessions::with_short_root_lock_wait(|| ctx.empty_session()).unwrap();

    assert!(root.dir().is_dir());
    assert!(child_present(&root, "sess_coder_0123456789ab"));
    assert!(ctx.session.as_ref().unwrap().messages().is_empty());
    let dir_text = root.dir().display().to_string();
    assert!(
        warn_snapshot()
            .iter()
            .any(|message| message.starts_with("Keeping ")
                && message.contains(&dir_text)
                && message.contains("is held")),
        "{:?}",
        warn_snapshot()
    );

    drop(held);
    ctx.empty_session().unwrap();
    assert!(!root.dir().exists());
}

#[test]
#[serial]
fn fork_session_settles_an_inherited_process_root() {
    let _config = HelperConfigDirGuard::new();
    let (mut ctx, _path) = loaded_session_ctx("fork-from-proc");
    let proc_root = proc_root_with_dir();
    ctx.child_session_root = Some(Arc::new(proc_root.clone()));

    fork_session(&mut ctx, Some("fork-from-proc-fork")).unwrap();

    assert!(!proc_root.dir().exists());
    assert!(ctx.child_session_root.is_none());
    let next = ctx.ensure_child_session_root().unwrap();
    assert!(matches!(*next, ChildSessionRoot::Uid(_)), "{next:?}");
}

/// Saving an attached session under a new name is not a rename: the
/// old file stays, the root's identity now lists both saved copies, and
/// the children survive the exit even once the new file is gone, since
/// the old entry is still a parent that exists.
#[test]
#[serial]
fn usage_probe_save_session_under_a_new_name_keeps_the_old_file_and_both_parents_live() {
    let _config = HelperConfigDirGuard::new();
    let (mut ctx, old_path) = loaded_session_ctx("renamed-from");
    let root = attach_uid_root(&mut ctx, &old_path, Some(retention_time()));
    write_child(&root, "sess_coder_0123456789ab", retention_time());
    ctx.session.as_mut().unwrap().set_save_session(Some(true));

    ctx.save_session(Some("renamed-to"), None).unwrap();

    let new_path = ctx.session_file_for("renamed-to", SessionScope::Workspace);
    assert!(new_path.is_file());
    assert!(
        old_path.is_file(),
        "the old copy is not removed by a save under a new name"
    );
    assert_eq!(ctx.session.as_ref().unwrap().name(), "renamed-to");
    assert_eq!(session_uid(&ctx), Some(root_uid(&root)));
    let record = child_sessions::RootFile::load(&root.root_file()).unwrap();
    let canonical = |path: &Path| std::fs::canonicalize(path).unwrap();
    assert!(record.parent_paths.contains(&canonical(&old_path)));
    assert!(record.parent_paths.contains(&canonical(&new_path)));
    assert_eq!(record.parent_paths.len(), 2);
    assert!(child_present(&root, "sess_coder_0123456789ab"));

    remove_file(&new_path).unwrap();
    ctx.exit_session().unwrap();

    assert!(root.dir().is_dir(), "the old copy keeps the root alive");
    assert!(child_present(&root, "sess_coder_0123456789ab"));
    assert!(ctx.session.is_none());
    assert!(ctx.child_session_root.is_none());

    remove_file(&old_path).unwrap();
    child_sessions::settle_parent_exit(&root, None, None);
    assert!(
        !root.dir().exists(),
        "with both copies gone the root has no parent left"
    );
}

#[test]
#[serial]
fn fork_session_copies_the_children_under_a_new_uid_and_leaves_the_original_alone() {
    let _config = HelperConfigDirGuard::new();
    let (mut ctx, path) = loaded_session_ctx("fork-children");
    let root = attach_uid_root(&mut ctx, &path, Some(retention_time()));
    let old_uid = root_uid(&root);
    let children = ["sess_coder_0123456789ab", "sess_other_0123456789ab"];
    for sid in children {
        write_child(&root, sid, retention_time());
    }
    // The copy goes by the directory listing, so a child whose sidecar
    // is mid-write or corrupt travels with the fork like any other.
    write(root.child_meta_file(children[1]), "not: [yaml").unwrap();
    assert_eq!(root.list_children().unwrap().len(), 1);
    let before: Vec<_> = children.iter().map(|sid| child_bytes(&root, sid)).collect();
    let names_before = sorted_child_names(&root);

    fork_session(&mut ctx, Some("fork-children-fork")).unwrap();

    let fork_path = ctx.session_file_for("fork-children-fork", SessionScope::Workspace);
    let on_disk: Session = serde_yaml::from_str(&read_to_string(&fork_path).unwrap()).unwrap();
    let new_uid = on_disk
        .uid()
        .expect("the fork's first save carries its own uid");
    assert_ne!(new_uid, old_uid);
    assert_eq!(session_uid(&ctx), Some(new_uid));
    let new_root = ChildSessionRoot::Uid(new_uid);
    for (sid, bytes) in children.iter().zip(&before) {
        assert_eq!(&child_bytes(&new_root, sid), bytes, "{sid}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for file in [
                new_root.child_session_file(sid),
                new_root.child_meta_file(sid),
            ] {
                let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o600, "{}", file.display());
            }
        }
    }
    assert_eq!(sorted_child_names(&new_root), names_before);
    let record = RootFile::load(&new_root.root_file()).unwrap();
    assert_eq!(
        record.parent_paths,
        vec![std::fs::canonicalize(&fork_path).unwrap()]
    );

    for (sid, bytes) in children.iter().zip(&before) {
        assert_eq!(&child_bytes(&root, sid), bytes, "{sid}");
    }
    assert_eq!(sorted_child_names(&root), names_before);
    let original = RootFile::load(&root.root_file()).unwrap();
    assert_eq!(
        original.parent_paths,
        vec![std::fs::canonicalize(&path).unwrap()]
    );

    assert!(ctx.child_session_root.is_none());
    let next = ctx.ensure_child_session_root().unwrap();
    assert_eq!(*next, new_root);

    child_sessions::unlink_parent_yaml(&fork_path).unwrap();
    assert!(!new_root.dir().exists());
    assert!(root.dir().is_dir());
}

#[test]
#[serial]
fn abandon_fork_removes_the_copied_children_and_leaves_the_original_alone() {
    let _config = HelperConfigDirGuard::new();
    let (mut ctx, path) = loaded_session_ctx("abandon-children");
    let root = attach_uid_root(&mut ctx, &path, Some(retention_time()));
    let old_uid = root_uid(&root);
    let sid = "sess_coder_0123456789ab";
    write_child(&root, sid, retention_time());
    let before = child_bytes(&root, sid);

    let pending = ctx.prepare_fork(Some("abandon-children-fork")).unwrap();
    let fork_path = ctx.session_file_for("abandon-children-fork", SessionScope::Workspace);
    let on_disk: Session = serde_yaml::from_str(&read_to_string(&fork_path).unwrap()).unwrap();
    let new_root = ChildSessionRoot::Uid(on_disk.uid().expect("the fork carries a new uid"));
    assert!(new_root.dir().is_dir());

    ctx.abandon_fork(pending);

    assert!(!fork_path.exists());
    assert!(!new_root.dir().exists());
    assert_eq!(child_bytes(&root, sid), before);
    assert_eq!(session_uid(&ctx), Some(old_uid));
    assert!(ctx.child_session_root.is_some());
}

#[test]
#[serial]
fn fork_session_of_a_session_without_children_drops_the_uid_and_creates_no_dir() {
    let _config = HelperConfigDirGuard::new();
    let (mut ctx, path) = loaded_session_ctx("fork-childless");
    let root = attach_uid_root(&mut ctx, &path, Some(retention_time()));
    let old_uid = root_uid(&root);
    let roots_before = read_dir(child_sessions::sessions_root()).unwrap().count();

    fork_session(&mut ctx, Some("fork-childless-fork")).unwrap();

    let fork_path = ctx.session_file_for("fork-childless-fork", SessionScope::Workspace);
    let text = read_to_string(&fork_path).unwrap();
    assert!(!text.contains("uid:"), "{text}");
    assert_eq!(session_uid(&ctx), None);
    assert_eq!(
        read_dir(child_sessions::sessions_root()).unwrap().count(),
        roots_before
    );
    assert!(ctx.child_session_root.is_none());
    let next = ctx.ensure_child_session_root().unwrap();
    assert_ne!(root_uid(&next), old_uid);
    assert!(!next.dir().exists());
    assert!(root.dir().is_dir());
}

#[test]
#[serial]
fn copy_children_into_skips_a_file_gone_since_the_listing() {
    let _config = HelperConfigDirGuard::new();
    let old = ChildSessionRoot::Uid(Uuid::new_v4());
    let new = ChildSessionRoot::Uid(Uuid::new_v4());
    let seed = RootFile::seed(ProcessStamp::current(), None);
    old.ensure_dir(&seed).unwrap();
    new.ensure_dir(&seed).unwrap();
    write(old.children_dir().join("real.yaml"), "messages: []\n").unwrap();
    let files = [
        std::ffi::OsString::from("real.yaml"),
        std::ffi::OsString::from("ghost.yaml"),
    ];

    copy_children_into(&old, &new, &files).unwrap();

    assert_eq!(
        std::fs::read(new.children_dir().join("real.yaml")).unwrap(),
        b"messages: []\n"
    );
    assert!(!new.children_dir().join("ghost.yaml").exists());
}

#[test]
#[serial]
fn exit_session_clears_the_child_session_root_even_when_the_save_fails() {
    let _config = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    let mut session = Session::default();
    session.set_name("pinned".into());
    session.set_save_session(Some(true));
    let sessions_dir = ctx.sessions_dir_for(session.scope());
    create_dir_all(sessions_dir.parent().unwrap()).unwrap();
    write(&sessions_dir, "not a directory").unwrap();
    ctx.session = Some(session);
    ctx.child_session_root = Some(Arc::new(ChildSessionRoot::from_stamp(
        ProcessStamp::current(),
    )));

    assert!(ctx.exit_session().is_err());

    assert!(ctx.child_session_root.is_none());
}

#[test]
#[serial]
fn per_turn_flush_failure_does_not_fail_the_turn() {
    let _config = HelperConfigDirGuard::new();
    let (mut ctx, path) = loaded_session_ctx("per-turn-broken");
    ctx.session.as_mut().unwrap().set_save_session(Some(true));
    // A regular file where the sessions dir was makes every write under
    // it fail, on any platform.
    let dir = path.parent().unwrap();
    remove_dir_all(dir).unwrap();
    write(dir, "").unwrap();

    complete_turn(&mut ctx, "hello", "reply");

    assert!(ctx.session.as_ref().unwrap().dirty());
    assert!(ctx.exit_session().is_err());
}

#[test]
#[serial]
fn on_chat_completion_error_flushes_the_interrupted_checkpoint_to_disk() {
    let _config = HelperConfigDirGuard::new();
    let (mut ctx, path) = loaded_session_ctx("per-turn-error");
    ctx.session.as_mut().unwrap().set_save_session(Some(true));
    let app = Arc::clone(&ctx.app.config);
    let input = Input::from_str(&ctx, "hello", None).unwrap();

    ctx.on_chat_completion_error(app.as_ref(), &input);

    assert!(
        read_to_string(&path)
            .unwrap()
            .contains(INTERRUPTED_RESPONSE_TEXT)
    );
    assert!(!ctx.session.as_ref().unwrap().dirty());
}

#[test]
#[serial]
fn on_chat_completion_error_honours_save_session_this_time() {
    let _config = HelperConfigDirGuard::new();
    let (mut ctx, path) = loaded_session_ctx("per-turn-error-once");
    ctx.set_save_session_this_time().unwrap();
    let app = Arc::clone(&ctx.app.config);
    let input = Input::from_str(&ctx, "hello", None).unwrap();

    ctx.on_chat_completion_error(app.as_ref(), &input);

    assert!(
        read_to_string(&path)
            .unwrap()
            .contains(INTERRUPTED_RESPONSE_TEXT)
    );
}

#[test]
#[serial]
fn usage_probe_error_funnel_skips_dry_run() {
    let _config = HelperConfigDirGuard::new();
    let (mut ctx, path) = loaded_session_ctx("per-turn-error-dry");
    let before = read_to_string(&path).unwrap();
    ctx.session.as_mut().unwrap().set_save_session(Some(true));
    ctx.update_app_config(|app| app.dry_run = true);
    let app = Arc::clone(&ctx.app.config);
    let input = Input::from_str(&ctx, "hello", None).unwrap();

    ctx.on_chat_completion_error(app.as_ref(), &input);

    assert_eq!(read_to_string(&path).unwrap(), before);
    assert!(ctx.session.as_ref().unwrap().dirty());
}

#[test]
#[serial]
fn usage_probe_failed_per_turn_write_recovers_on_the_next_turn_without_leftovers() {
    let _config = HelperConfigDirGuard::new();
    install_log_collector();
    let (mut ctx, path) = loaded_session_ctx("per-turn-recover");
    ctx.session.as_mut().unwrap().set_save_session(Some(true));
    let dir = path.parent().unwrap().to_path_buf();
    remove_dir_all(&dir).unwrap();
    write(&dir, "").unwrap();
    let warns_before = warn_snapshot().len();

    complete_turn(&mut ctx, "one", "first reply");
    let new_warns: Vec<String> = warn_snapshot().into_iter().skip(warns_before).collect();
    assert!(
        new_warns.iter().any(|line| {
            line.contains("Failed to checkpoint session 'per-turn-recover'")
                && line.contains(&path.display().to_string())
        }),
        "the failed flush must be logged with the session name and path, got {new_warns:?}"
    );
    assert!(ctx.session.as_ref().unwrap().dirty());
    assert_eq!(
        exchange_counts(ctx.session.as_ref().unwrap()),
        (1, 1),
        "a failed write keeps the exchange in memory"
    );

    // The sessions dir comes back; the next completed turn writes the
    // whole history, not just the new exchange, and leaves no temp file.
    remove_file(&dir).unwrap();
    create_dir_all(&dir).unwrap();
    complete_turn(&mut ctx, "two", "second reply");

    let on_disk = read_to_string(&path).unwrap();
    assert!(on_disk.contains("first reply") && on_disk.contains("second reply"));
    assert!(!ctx.session.as_ref().unwrap().dirty());
    assert_eq!(dir_entries(&dir), vec!["per-turn-recover.yaml".to_string()]);
    ctx.exit_session().unwrap();
    assert_eq!(read_to_string(&path).unwrap(), on_disk);
}

#[test]
#[serial]
fn usage_probe_temp_session_with_save_session_this_time_is_not_written_per_turn() {
    let _config = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    ctx.session = Some(Session::default());
    ctx.set_save_session_this_time().unwrap();
    assert_eq!(
        ctx.session.as_ref().unwrap().effective_save_session(),
        Some(true)
    );

    complete_turn(&mut ctx, "hello", "reply");
    let app = Arc::clone(&ctx.app.config);
    let input = Input::from_str(&ctx, "again", None).unwrap();
    ctx.on_chat_completion_error(app.as_ref(), &input);

    for scope in [SessionScope::Workspace, SessionScope::Global] {
        let dir = ctx.sessions_dir_for(scope);
        assert!(
            read_dir(&dir).map_or(true, |mut entries| entries.next().is_none()),
            "{} must stay empty",
            dir.display()
        );
    }
    assert!(ctx.session.as_ref().unwrap().dirty());
    assert_eq!(
        exchange_counts(ctx.session.as_ref().unwrap()),
        (2, 2),
        "both the turn and the interrupted checkpoint stay in memory"
    );
}

#[test]
#[serial]
fn usage_probe_checkpoint_without_a_session_is_a_no_op() {
    let _config = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    assert!(ctx.session.is_none());

    ctx.checkpoint_session_to_disk(false).unwrap();
    complete_turn(&mut ctx, "hello", "reply");

    assert!(ctx.session.is_none());
    for scope in [SessionScope::Workspace, SessionScope::Global] {
        let dir = ctx.sessions_dir_for(scope);
        assert!(
            read_dir(&dir).map_or(true, |mut entries| entries.next().is_none()),
            "{} must stay empty",
            dir.display()
        );
    }
}

/// A fork never writes, even when the one-shot `--save-session` flag
/// (which lifts `effective_save_session` to `Some(true)`) is set on it.
#[test]
#[serial]
fn usage_probe_a_branch_fork_ignores_save_session_this_time_too() {
    let _config = HelperConfigDirGuard::new();
    let (mut ctx, path) = loaded_session_ctx("per-turn-fork-once");
    ctx.set_save_session_this_time().unwrap();
    let mut branch = ctx.fork_for_branch();
    assert_eq!(
        branch.session.as_ref().unwrap().effective_save_session(),
        Some(true)
    );
    let before = read_to_string(&path).unwrap();

    complete_turn(&mut branch, "hello", "reply");
    let app = Arc::clone(&branch.app.config);
    let input = Input::from_str(&branch, "again", None).unwrap();
    branch.on_chat_completion_error(app.as_ref(), &input);

    assert_eq!(read_to_string(&path).unwrap(), before);
    assert!(branch.session.as_ref().unwrap().dirty());
    // The root still writes on its next turn.
    complete_turn(&mut ctx, "hello", "root reply");
    assert!(read_to_string(&path).unwrap().contains("root reply"));
}

#[test]
#[serial]
fn list_sessions_merges_scopes_workspace_first() {
    let _config = HelperConfigDirGuard::new();
    let ctx = create_test_ctx();
    write_session_file(&ctx, "both", SessionScope::Global, "messages: []\n");
    write_session_file(&ctx, "both", SessionScope::Workspace, "messages: []\n");
    write_session_file(&ctx, "only-global", SessionScope::Global, "messages: []\n");
    write_session_file(&ctx, "only-ws", SessionScope::Workspace, "messages: []\n");

    assert_eq!(ctx.list_sessions(), vec!["both", "only-global", "only-ws"]);
    assert_eq!(
        ctx.resolve_session_file("both"),
        (
            ctx.session_file_for("both", SessionScope::Workspace),
            SessionScope::Workspace
        )
    );
    assert_eq!(
        ctx.resolve_session_file("only-global"),
        (
            ctx.session_file_for("only-global", SessionScope::Global),
            SessionScope::Global
        )
    );
}

#[test]
fn shadow_warning_names_both_scopes_and_the_load_command() {
    assert_eq!(
        shadow_warning(SessionScope::Global, SessionScope::Workspace, "notes"),
        "⚠ Saved to global, but a workspace session 'notes' shadows it. '.session notes' will load the workspace copy."
    );
}

#[test]
fn shadow_warning_call_site_strips_terminal_escapes_from_names() {
    let shown = sanitize_display_text("evil\x1b[31mred");
    let warning = shadow_warning(SessionScope::Global, SessionScope::Workspace, &shown);
    assert!(!warning.contains('\x1b'), "got: {warning:?}");
    assert!(warning.contains("'evilred'"), "got: {warning:?}");
}

#[test]
#[serial]
fn empty_session_fires_session_deleted_with_the_removed_uid_dir() {
    let _config = HelperConfigDirGuard::new();
    let _sink = test_sink::install();
    let marker = "sess-deleted-empty-f6v";
    let (mut ctx, path) = loaded_session_ctx("empty-fires");
    let root = attach_uid_root(&mut ctx, &path, Some(retention_time()));
    write_child(&root, "sess_coder_0123456789ab", retention_time());
    ctx.update_app_config(|app| app.hooks = hooks_map_of(&["session.deleted"], marker));

    ctx.empty_session().unwrap();

    assert!(!root.dir().exists());
    let captures = marker_captures(marker);
    assert_eq!(captures.len(), 1, "{captures:?}");
    assert_eq!(
        captures[0].envs["COYOTE_SESSION_PATH"],
        root.dir().display().to_string()
    );
    assert_eq!(
        captures[0]
            .envs
            .get("COYOTE_SESSION_ID")
            .map(String::as_str),
        Some("empty-fires"),
        "the event names the attached session, which outlives the empty"
    );
}

#[test]
#[serial]
fn empty_session_fires_nothing_while_another_holder_keeps_the_lock() {
    let _config = HelperConfigDirGuard::new();
    let _sink = test_sink::install();
    let marker = "sess-deleted-empty-locked-j1s";
    let (mut ctx, path) = loaded_session_ctx("empty-locked-quiet");
    let root = attach_uid_root(&mut ctx, &path, Some(retention_time()));
    write_child(&root, "sess_coder_0123456789ab", retention_time());
    ctx.update_app_config(|app| app.hooks = hooks_map_of(&["session.deleted"], marker));
    let held = crate::utils::fs::ExclusiveLock::acquire(&root.lock_file(), "test", Duration::ZERO)
        .unwrap();

    child_sessions::with_short_root_lock_wait(|| ctx.empty_session()).unwrap();

    assert!(root.dir().is_dir());
    assert!(marker_captures(marker).is_empty());
    drop(held);
}

/// A dir another process removes once the lock is let go is not this
/// empty's deletion to announce.
#[test]
#[serial]
fn empty_session_fires_nothing_when_another_process_removes_the_dir_first() {
    let _config = HelperConfigDirGuard::new();
    let _sink = test_sink::install();
    let marker = "sess-deleted-empty-raced-q7k";
    let (mut ctx, path) = loaded_session_ctx("empty-raced-quiet");
    let root = attach_uid_root(&mut ctx, &path, Some(retention_time()));
    write_child(&root, "sess_coder_0123456789ab", retention_time());
    ctx.update_app_config(|app| app.hooks = hooks_map_of(&["session.deleted"], marker));
    BEFORE_EMPTIED_DIR_REMOVAL.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(|dir: &Path| fs::remove_dir_all(dir).unwrap()));
    });

    ctx.empty_session().unwrap();

    assert!(BEFORE_EMPTIED_DIR_REMOVAL.with(|slot| slot.borrow().is_none()));
    assert!(!root.dir().exists());
    assert!(marker_captures(marker).is_empty());
}

#[test]
#[serial]
fn empty_session_fires_nothing_without_a_uid_dir() {
    let _config = HelperConfigDirGuard::new();
    let _sink = test_sink::install();
    let marker = "sess-deleted-empty-none-c8x";
    let (mut ctx, _) = loaded_session_ctx("empty-no-uid");
    ctx.update_app_config(|app| app.hooks = hooks_map_of(&["session.deleted"], marker));

    ctx.empty_session().unwrap();
    ctx.session.as_mut().unwrap().set_uid(Some(Uuid::new_v4()));
    ctx.empty_session().unwrap();

    assert!(marker_captures(marker).is_empty());
}

#[test]
#[serial]
fn exit_session_fires_session_ended_only_with_a_session() {
    let _guard = HelperConfigDirGuard::new();
    let _sink = test_sink::install();
    let marker = "sess-ended-w5c";

    let mut ctx = create_test_ctx();
    ctx.update_app_config(|app| app.hooks = hooks_map_of(&["session.ended"], marker));

    // Sessionless (headless) exit path: nothing fires.
    ctx.exit_session().unwrap();
    assert!(marker_captures(marker).is_empty());

    let mut session = Session::default();
    session.set_role(Role::new("ended-role", "Prompt"));
    ctx.session = Some(session);
    ctx.exit_session().unwrap();
    ctx.exit_session().unwrap();
    let captures = marker_captures(marker);
    assert_eq!(
        captures.len(),
        1,
        "session.ended fires exactly once, only while a session is attached"
    );
    assert_eq!(
        captures[0].envs.get("COYOTE_ROLE").map(String::as_str),
        Some("ended-role"),
        "session.ended must fire while the session-held role is still attached"
    );
}

#[test]
#[serial]
fn an_unset_session_whose_only_change_is_a_notice_read_exits_without_asking() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    ctx.working_mode = WorkingMode::Repl;
    let mut session = Session::default();
    session.set_name(TEMP_SESSION_NAME.to_string());
    ctx.session = Some(session);
    ctx.apply_notice_changes([knock_filed()]);
    ctx.apply_notice_changes([NoticeChange::Read(ctx.notices.ids())]);
    let prompter = Arc::new(ScriptedPrompter::refusing());
    ctx.prompter = prompter.clone();

    ctx.exit_session().unwrap();

    assert!(prompter.requests().is_empty());
    assert_eq!(ctx.exited_session, None);
    assert!(!ctx.sessions_dir().exists());
}

#[test]
#[serial]
fn a_saved_sessions_notice_read_reaches_its_file_on_exit() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    ctx.working_mode = WorkingMode::Repl;
    let session_path = ctx.session_file("read-kept");
    let mut session = Session::default();
    session.save("read-kept", &session_path, false).unwrap();
    ctx.session = Some(session);
    ctx.apply_notice_changes([knock_filed()]);
    ctx.apply_notice_changes([NoticeChange::Read(ctx.notices.ids())]);
    let prompter = Arc::new(ScriptedPrompter::refusing());
    ctx.prompter = prompter.clone();

    ctx.exit_session().unwrap();

    assert!(prompter.requests().is_empty());
    let saved = std::fs::read_to_string(&session_path).unwrap();
    assert!(saved.contains("read: true"), "{saved}");
    assert!(!saved.contains("save_session"), "{saved}");
}

#[test]
#[serial]
fn exit_session_follows_the_configs_save_session_for_a_session_without_its_own() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    ctx.working_mode = WorkingMode::Repl;
    ctx.update_app_config(|app| app.save_session = Some(true));
    let session_path = ctx.session_file("follows-config");
    let mut session = Session::default();
    session
        .save("follows-config", &session_path, false)
        .unwrap();
    session.set_skills_enabled(Some(false));
    ctx.session = Some(session);
    let prompter = Arc::new(ScriptedPrompter::refusing());
    ctx.prompter = prompter.clone();

    ctx.exit_session().unwrap();

    assert!(prompter.requests().is_empty());
    let saved = std::fs::read_to_string(&session_path).unwrap();
    assert!(saved.contains("skills_enabled: false"), "{saved}");
    assert!(!saved.contains("save_session"), "{saved}");
}

#[test]
#[serial]
fn checkpoint_writes_every_turn_when_the_config_says_true_for_a_session_without_its_own() {
    let _config = HelperConfigDirGuard::new();
    let (mut ctx, path) = loaded_session_ctx("per-turn-follows");
    assert_eq!(ctx.session.as_ref().unwrap().save_session(), None);
    ctx.update_app_config(|app| app.save_session = Some(true));

    complete_turn(&mut ctx, "first", "reply one");
    assert!(read_to_string(&path).unwrap().contains("reply one"));
    complete_turn(&mut ctx, "second", "reply two");

    let saved = read_to_string(&path).unwrap();
    assert!(saved.contains("reply two"), "{saved}");
    assert!(!saved.contains("save_session"), "{saved}");
    assert!(!ctx.session.as_ref().unwrap().dirty());
}

#[test]
#[serial]
fn checkpoint_leaves_the_file_alone_when_the_config_says_false_for_a_session_without_its_own() {
    let _config = HelperConfigDirGuard::new();
    let (mut ctx, path) = loaded_session_ctx("per-turn-follows-off");
    let before = read_to_string(&path).unwrap();
    ctx.update_app_config(|app| app.save_session = Some(false));

    complete_turn(&mut ctx, "hello", "reply");

    assert_eq!(read_to_string(&path).unwrap(), before);
    assert!(ctx.session.as_ref().unwrap().dirty());
}

#[test]
#[serial]
fn checkpoint_writes_an_autosaving_sessions_incidental_change_to_its_file() {
    let _config = HelperConfigDirGuard::new();
    let (mut ctx, path) = loaded_session_ctx("per-turn-incidental");
    ctx.update_app_config(|app| app.save_session = Some(true));
    ctx.apply_notice_changes([knock_filed()]);
    ctx.apply_notice_changes([NoticeChange::Read(ctx.notices.ids())]);
    let session = ctx.session.as_ref().unwrap();
    assert!(!session.dirty());
    assert!(session.incidental_dirty());
    assert!(ctx.persists_session);

    ctx.checkpoint_session_to_disk(false).unwrap();

    let saved = read_to_string(&path).unwrap();
    assert!(saved.contains("read: true"), "{saved}");
    assert!(!saved.contains("save_session"), "{saved}");
    assert!(!ctx.session.as_ref().unwrap().incidental_dirty());
}

/// `.save session <name>` switches the context to the new name while the node keeps
/// serving it, as a fork does, so the instance registry files the row under it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn save_session_under_a_new_name_files_the_mesh_row_under_it() {
    use crate::mesh::test_support::{TempDir, loopback_relay, mesh_paths, rnsd_config};
    use crate::mesh::{MeshRuntime, NodeOptions};

    let sessions = TempDir::new("rc-save-session-sessions");
    let _sessions_dir = EnvVarGuard::set(get_env_name("sessions_dir"), &sessions.path);
    let (addr, relay_handle, _) = loopback_relay().await;
    let tmp = TempDir::new("rc-save-session-rows");
    let mut started_for = Session::default();
    started_for.set_name("orig".to_string());
    let node = MeshRuntime::start(
        &rnsd_config(addr.port()),
        true,
        &mut started_for,
        mesh_paths(&tmp),
        NodeOptions {
            agent: Some("coder".to_string()),
            ..NodeOptions::default()
        },
    )
    .await
    .unwrap();
    let mut ctx = RequestContext::new(
        Arc::new(AppState::test_default()),
        crate::config::WorkingMode::Cmd,
    );
    ctx.app.mesh.install(node.clone()).unwrap();
    let mut session = Session::default();
    session.set_name("orig".to_string());
    ctx.session = Some(session);
    let destination = node.current_destination_hash();

    ctx.save_session(None, None).unwrap();
    assert_eq!(node.own_sessions()[&destination], "orig");
    ctx.save_session(Some("renamed"), None).unwrap();

    assert_eq!(node.own_sessions()[&destination], "renamed");
    assert!(ctx.app.mesh.stop().await.unwrap());
    relay_handle.abort();
}

/// A save-as copy shares the original's lineage id, and `InstanceLock` keeps two
/// processes from serving both copies at once.
#[test]
#[serial]
fn save_session_under_new_name_keeps_mesh_instance_id() {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let sessions_dir = env::temp_dir().join(format!("coyote-save-as-mesh-{unique}"));
    let _env = crate::testing::EnvVarGuard::set(get_env_name("sessions_dir"), &sessions_dir);

    let mut ctx = create_test_ctx();
    let mut session = Session::default();
    session.set_name("orig".to_string());
    let id = session.ensure_mesh_instance_id().to_string();
    ctx.session = Some(session);

    ctx.save_session(None, None).unwrap();
    ctx.save_session(Some("copy"), None).unwrap();

    for name in ["orig", "copy"] {
        let yaml = std::fs::read_to_string(sessions_dir.join(format!("{name}.yaml"))).unwrap();
        assert!(
            yaml.contains(&format!("mesh_instance_id: {id}")),
            "{name}.yaml must carry the id:\n{yaml}"
        );
        let on_disk: Session = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(on_disk.mesh_instance_id(), Some(id.as_str()));
    }
    assert_eq!(
        ctx.session.as_ref().unwrap().mesh_instance_id(),
        Some(id.as_str())
    );

    remove_dir_all(&sessions_dir).unwrap();
}

/// `exit_agent_session` is the other point that may first seed the
/// delegate's shared variables; it reads the same flag, not the
/// context's child identity, which is unconditionally reset by then.
#[test]
fn exit_agent_session_seeds_a_non_interactive_chat_agent_without_a_prompt() {
    let mut ctx = ctx_seating_a_chat_agent_that_requires_tone(&[], false);
    ctx.working_mode = WorkingMode::Repl;
    assert!(ctx.self_agent_id.is_none());

    let err = ctx.exit_agent_session().unwrap_err();

    let text = format!("{err:#}");
    assert!(
        text.contains("The following agent variables are required:\n  - tone: t"),
        "{text}"
    );
    assert!(ctx.session.is_none());
    let delegate = ctx.delegate.as_ref().unwrap();
    assert!(delegate.agent.shared_variables().is_empty());
    assert!(delegate.agent.variables().is_empty());
}
