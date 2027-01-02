use super::*;
use crate::client::{MessageContent, MessageRole, Model, ModelType};
use crate::config::agent::AgentConfig;
use crate::config::input::TOOL_LOOP_CHECKPOINT_TEXT;
use crate::config::request_context::test_support::{
    HelperConfigDirGuard, checkpoint_ctx, complete_turn, create_test_ctx,
    ctx_seating_a_chat_agent_that_requires_tone, delegating_graph, exchange_counts,
    in_flight_input, in_flight_tokens, loaded_session_ctx, over_valve_ctx, run_async, tool_results,
    unique_name, windowed_model, write_chat_agent, write_graph_agent,
};
use crate::config::request_context::{
    Delegate, Parked, RequestContext, tool_loop_checkpoint_tokens,
};
use crate::config::session::Session;
use crate::config::skill::Skill;
use crate::config::tool_scope::McpRuntime;
use crate::config::{Agent, AgentVariables, AppConfig, AppState, Input, Role, RoleLike};
use crate::function::{Functions, ToolResult};
use crate::graph::{GraphRunResult, LastRun};
use crate::utils;
use serde_json::json;
use serial_test::serial;
use std::collections::HashMap;
use std::fs::read_to_string;
use std::sync::Arc;

#[test]
fn tool_loop_checkpoint_due_below_min_tokens() {
    // A quarter of a 4_000 window is 1_000 tokens; one ~1_150-token
    // round crosses that share but not the absolute floor.
    let ctx = checkpoint_ctx(Some(4_000), AppConfig::default());
    let input = in_flight_input(&ctx, 1, 400);
    let tokens = in_flight_tokens(&input);
    assert!((1_000..TOOL_LOOP_CHECKPOINT_MIN_TOKENS).contains(&tokens));

    assert_eq!(ctx.tool_loop_checkpoint_due(&input), None);
}

#[test]
fn tool_loop_checkpoint_due_at_window_quarter() {
    let tokens = in_flight_tokens(&in_flight_input(
        &checkpoint_ctx(None, AppConfig::default()),
        3,
        400,
    ));
    assert!(tokens >= TOOL_LOOP_CHECKPOINT_MIN_TOKENS);

    let ctx = checkpoint_ctx(Some(tokens * 4), AppConfig::default());
    assert_eq!(
        ctx.tool_loop_checkpoint_due(&in_flight_input(&ctx, 3, 400)),
        Some(CheckpointTrigger::InFlightShare)
    );

    let ctx = checkpoint_ctx(Some((tokens + 1) * 4), AppConfig::default());
    assert_eq!(
        ctx.tool_loop_checkpoint_due(&in_flight_input(&ctx, 3, 400)),
        None
    );
}

#[test]
fn tool_loop_checkpoint_due_uses_fallback_window_when_model_has_none() {
    let ctx = checkpoint_ctx(None, AppConfig::default());
    assert!(
        ctx.session
            .as_ref()
            .unwrap()
            .model()
            .max_input_tokens()
            .is_none()
    );
    // A quarter of the 200_000 fallback window is above the cap.
    assert_eq!(tool_loop_checkpoint_tokens(None), 40_000);

    let small = in_flight_input(&ctx, 3, 400);
    assert!(in_flight_tokens(&small) >= TOOL_LOOP_CHECKPOINT_MIN_TOKENS);
    assert_eq!(ctx.tool_loop_checkpoint_due(&small), None);

    let large = in_flight_input(&ctx, 5, 4_000);
    assert!(in_flight_tokens(&large) >= 40_000);
    assert_eq!(
        ctx.tool_loop_checkpoint_due(&large),
        Some(CheckpointTrigger::InFlightShare)
    );
}

#[test]
fn tool_loop_checkpoint_due_at_cap_on_million_token_window() {
    let ctx = checkpoint_ctx(Some(1_000_000), AppConfig::default());
    let large = in_flight_input(&ctx, 5, 4_000);
    let tokens = in_flight_tokens(&large);
    assert!((40_000..250_000).contains(&tokens));
    assert_eq!(
        ctx.tool_loop_checkpoint_due(&large),
        Some(CheckpointTrigger::InFlightShare)
    );

    let below_cap = in_flight_input(&ctx, 3, 4_000);
    assert!(in_flight_tokens(&below_cap) < 40_000);
    assert_eq!(ctx.tool_loop_checkpoint_due(&below_cap), None);
}

#[test]
fn tool_loop_checkpoint_due_at_valve_level_prompt() {
    let config = AppConfig {
        compression_safety_valve: 0.8,
        ..AppConfig::default()
    };
    let mut ctx = checkpoint_ctx(Some(100_000), config);
    let input = in_flight_input(&ctx, 3, 400);
    let tokens = in_flight_tokens(&input);
    assert!((TOOL_LOOP_CHECKPOINT_MIN_TOKENS..25_000).contains(&tokens));
    assert_eq!(ctx.tool_loop_checkpoint_due(&input), None);

    ctx.last_prompt_token_usage = Some(79_999);
    assert_eq!(ctx.tool_loop_checkpoint_due(&input), None);

    ctx.last_prompt_token_usage = Some(80_000);
    assert_eq!(
        ctx.tool_loop_checkpoint_due(&input),
        Some(CheckpointTrigger::SafetyValve)
    );

    // The local estimate counts too: committed history plus the
    // in-flight rounds reaching the valve is enough on its own.
    ctx.last_prompt_token_usage = None;
    let filler = Input::from_str(&ctx, &"y".repeat(320_000), None).unwrap();
    ctx.session
        .as_mut()
        .unwrap()
        .add_message(&filler, "ok")
        .unwrap();
    assert!(ctx.session.as_ref().unwrap().tokens() + tokens >= 80_000);
    assert_eq!(
        ctx.tool_loop_checkpoint_due(&input),
        Some(CheckpointTrigger::SafetyValve)
    );
}

#[test]
fn tool_loop_checkpoint_due_noop_on_dry_run() {
    let config = AppConfig {
        dry_run: true,
        ..AppConfig::default()
    };
    let ctx = checkpoint_ctx(Some(8_000), config);
    let input = in_flight_input(&ctx, 3, 400);
    assert!(in_flight_tokens(&input) >= 2_000);

    assert_eq!(ctx.tool_loop_checkpoint_due(&input), None);
}

#[test]
fn tool_loop_checkpoint_due_noop_without_session() {
    let mut ctx = checkpoint_ctx(Some(8_000), AppConfig::default());
    let mut detached = Input::from_str(&ctx, "do things", Some(Role::new("", ""))).unwrap();
    for round in 0..3 {
        detached = detached.merge_tool_results(
            String::new(),
            tool_results(round * 10..(round + 1) * 10, 400),
        );
    }
    assert!(!detached.with_session());
    assert_eq!(ctx.tool_loop_checkpoint_due(&detached), None);

    let bound = in_flight_input(&ctx, 3, 400);
    ctx.session = None;
    assert_eq!(ctx.tool_loop_checkpoint_due(&bound), None);
}

#[test]
fn tool_loop_checkpoint_due_noop_on_regenerate_and_continue_output() {
    let ctx = checkpoint_ctx(Some(8_000), AppConfig::default());
    let input = in_flight_input(&ctx, 3, 400);
    assert!(ctx.tool_loop_checkpoint_due(&input).is_some());

    let mut regenerate = input.clone();
    regenerate.set_regenerate(input.role().clone());
    let regenerate = regenerate.merge_tool_results(String::new(), tool_results(0..30, 400));
    assert!(regenerate.tool_calls().is_some());
    assert_eq!(ctx.tool_loop_checkpoint_due(&regenerate), None);

    let mut continued = input;
    continued.set_continue_output("partial");
    assert_eq!(ctx.tool_loop_checkpoint_due(&continued), None);
}

#[test]
fn maybe_checkpoint_tool_loop_commits_user_tool_assistant_and_returns_fresh_input() {
    let mut ctx = checkpoint_ctx(Some(8_000), AppConfig::default());
    let earlier = Input::from_str(&ctx, "earlier", None).unwrap();
    ctx.session
        .as_mut()
        .unwrap()
        .add_message(&earlier, "answer")
        .unwrap();
    let before = ctx.session.as_ref().unwrap().messages().len();
    let mut input = in_flight_input(&ctx, 3, 400);
    // A RAG patch is request-only; the session records what was typed.
    input.set_patched_text("patched: do things");
    let in_flight = input.tool_calls().clone().unwrap();
    assert!(ctx.last_message.is_none());

    let (next, checkpoint) = ctx.maybe_checkpoint_tool_loop(input).unwrap();

    let checkpoint = checkpoint.expect("a 3-round loop on an 8k window must checkpoint");
    assert_eq!(checkpoint.committed_results, 30);
    assert!(checkpoint.committed_tokens >= TOOL_LOOP_CHECKPOINT_MIN_TOKENS);

    let session = ctx.session.as_ref().unwrap();
    assert_eq!(session.messages().len(), before + 3);
    let messages = &session.messages()[before..];
    assert!(messages[0].role.is_user());
    assert_eq!(messages[0].content.to_text(), "do things");
    assert_eq!(messages[1].role, MessageRole::Tool);
    let MessageContent::ToolCalls(committed) = &messages[1].content else {
        panic!("the second message must hold the tool rounds");
    };
    assert_eq!(committed.tool_results.len(), in_flight.tool_results.len());
    assert_eq!(committed.round_starts, in_flight.round_starts);
    assert!(messages[2].role.is_assistant());
    assert_eq!(messages[2].content.to_text(), TOOL_LOOP_CHECKPOINT_TEXT);
    assert!(!session.has_interrupted_error_checkpoint());

    assert!(next.tool_calls().is_none());
    assert!(next.with_session());
    assert_eq!(
        next.build_messages().unwrap().len(),
        before + 4,
        "the continuation must build on the committed turn plus its own user message"
    );
    assert_eq!(
        ctx.last_message.as_ref().unwrap().input.text(),
        "do things",
        "last_message records the unpatched input"
    );

    let (unchanged, again) = ctx.maybe_checkpoint_tool_loop(next).unwrap();
    assert!(again.is_none(), "nothing in flight, nothing to checkpoint");
    assert!(unchanged.tool_calls().is_none());
}

#[test]
fn tool_loop_checkpoint_quarter_window_branch_ignores_latch() {
    let mut ctx = over_valve_ctx();
    let input = in_flight_input(&ctx, 3, 400);
    let (next, checkpoint) = ctx.maybe_checkpoint_tool_loop(input).unwrap();
    assert!(checkpoint.is_some());
    assert!(ctx.valve_checkpoint_floor.is_some());
    let committed = ctx.session.as_ref().unwrap().messages().len();

    // Rounds that alone reach a quarter of the 100k window are
    // committed regardless of the valve latch.
    let mut large = next;
    for round in 0..6 {
        large = large.merge_tool_results(
            String::new(),
            tool_results(100 + round * 10..110 + round * 10, 4_000),
        );
    }
    assert!(in_flight_tokens(&large) >= 25_000);
    assert_eq!(
        ctx.tool_loop_checkpoint_due(&large),
        Some(CheckpointTrigger::InFlightShare)
    );
    let (_, checkpoint) = ctx.maybe_checkpoint_tool_loop(large).unwrap();
    assert!(checkpoint.is_some());
    assert_eq!(
        ctx.session.as_ref().unwrap().messages().len(),
        committed + 3
    );
}

#[test]
fn after_chat_completion_sweeps_auto_unload_skills_at_turn_end() {
    let mut ctx = create_test_ctx();
    ctx.app = Arc::new(AppState {
        config: Arc::new(AppConfig {
            dry_run: true,
            ..(*ctx.app.config).clone()
        }),
        ..(*ctx.app).clone()
    });

    let ephemeral = Skill::new("ephemeral", "---\nauto_unload: true\n---\nbody");
    let persistent = Skill::new("persistent", "---\nauto_unload: false\n---\nbody");
    ctx.skill_registry.insert(ephemeral).unwrap();
    ctx.skill_registry.insert(persistent).unwrap();

    let input = Input::from_str(&ctx, "hello", None).unwrap();
    let app = Arc::clone(&ctx.app.config);
    ctx.after_chat_completion(app.as_ref(), &input, "response", &[])
        .unwrap();

    assert!(!ctx.skill_registry.is_loaded("ephemeral"));
    assert!(ctx.skill_registry.is_loaded("persistent"));
}

#[test]
fn after_chat_completion_preserves_auto_unload_during_tool_loop() {
    let mut ctx = create_test_ctx();
    ctx.app = Arc::new(AppState {
        config: Arc::new(AppConfig {
            dry_run: true,
            ..(*ctx.app.config).clone()
        }),
        ..(*ctx.app).clone()
    });

    let ephemeral = Skill::new("ephemeral", "---\nauto_unload: true\n---\nbody");
    ctx.skill_registry.insert(ephemeral).unwrap();

    let input = Input::from_str(&ctx, "hello", None).unwrap();
    let app = Arc::clone(&ctx.app.config);
    let tool_result = ToolResult::new(crate::function::ToolCall::default(), json!({}));
    ctx.after_chat_completion(app.as_ref(), &input, "", &[tool_result])
        .unwrap();

    assert!(
        ctx.skill_registry.is_loaded("ephemeral"),
        "auto_unload skills must persist through tool-using rounds"
    );
}

fn graph_run(prompt: &str, output: &str) -> LastRun {
    let result = GraphRunResult {
        output: output.to_string(),
        final_state: HashMap::new(),
        trace: vec![],
    };
    LastRun::capture(&result, prompt, &[], &[])
}

/// The last user/assistant pair of `ctx`'s session as text.
fn last_exchange(ctx: &RequestContext) -> (String, String) {
    let messages = ctx.session.as_ref().unwrap().messages();
    let [.., user, assistant] = messages else {
        panic!("expected an exchange, got {messages:?}");
    };
    assert!(user.role.is_user());
    assert!(assistant.role.is_assistant());
    (user.content.to_text(), assistant.content.to_text())
}

#[test]
#[serial]
fn record_graph_run_stores_the_exchange_and_the_record_and_flushes_them_together() {
    let _config = HelperConfigDirGuard::new();
    let (mut ctx, path) = loaded_session_ctx("graph-run");
    ctx.session.as_mut().unwrap().set_save_session(Some(true));
    let app = Arc::clone(&ctx.app.config);
    let input = Input::from_str(&ctx, "hello", None).unwrap();

    ctx.record_graph_run(&app, &input, "out", Some(graph_run("hello", "out")))
        .unwrap();

    assert_eq!(
        last_exchange(&ctx),
        ("hello".to_string(), "out".to_string())
    );
    let session = ctx.session.as_ref().unwrap();
    let last_run = session.last_run().expect("the run is recorded");
    assert_eq!(last_run.prompt, "hello");
    assert_eq!(last_run.recorded_at_message_count, session.messages().len());
    assert!(!session.dirty());
    let on_disk: Session = serde_yaml::from_str(&read_to_string(&path).unwrap()).unwrap();
    assert_eq!(on_disk.last_run().unwrap().prompt, "hello");
    let seated = ctx.last_message.as_ref().expect("last_message is seated");
    assert_eq!(seated.input.bare_text(), "hello");
    assert_eq!(seated.output, "out");
}

#[test]
#[serial]
fn record_graph_run_with_no_record_clears_a_stale_one() {
    let _config = HelperConfigDirGuard::new();
    let (mut ctx, _path) = loaded_session_ctx("graph-run-clear");
    ctx.session
        .as_mut()
        .unwrap()
        .set_last_run(Some(graph_run("earlier", "stale")));
    let app = Arc::clone(&ctx.app.config);
    let input = Input::from_str(&ctx, "hello", None).unwrap();

    ctx.record_graph_run(&app, &input, "out", None).unwrap();

    let session = ctx.session.as_ref().unwrap();
    assert!(session.last_run().is_none());
    assert_eq!(
        last_exchange(&ctx),
        ("hello".to_string(), "out".to_string())
    );
}

#[test]
#[serial]
fn record_graph_run_on_a_dry_run_leaves_the_session_and_the_file_alone() {
    let _config = HelperConfigDirGuard::new();
    let (mut ctx, path) = loaded_session_ctx("graph-run-dry");
    ctx.session.as_mut().unwrap().set_save_session(Some(true));
    ctx.session
        .as_mut()
        .unwrap()
        .set_last_run(Some(graph_run("earlier", "stale")));
    ctx.update_app_config(|app| app.dry_run = true);
    let before = read_to_string(&path).unwrap();
    let messages_before = ctx.session.as_ref().unwrap().messages().len();
    let app = Arc::clone(&ctx.app.config);
    let input = Input::from_str(&ctx, "hello", None).unwrap();

    ctx.record_graph_run(&app, &input, "out", Some(graph_run("hello", "out")))
        .unwrap();

    let session = ctx.session.as_ref().unwrap();
    assert_eq!(session.messages().len(), messages_before);
    assert_eq!(session.last_run().unwrap().prompt, "earlier");
    assert_eq!(read_to_string(&path).unwrap(), before);
    assert_eq!(ctx.last_message.as_ref().unwrap().output, "out");
}

#[test]
#[serial]
fn record_graph_run_without_a_session_seats_only_the_last_message() {
    let _config = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    ctx.session = None;
    let app = Arc::clone(&ctx.app.config);
    let input = Input::from_str(&ctx, "hello", None).unwrap();

    ctx.record_graph_run(&app, &input, "out", Some(graph_run("hello", "out")))
        .unwrap();

    assert!(ctx.session.is_none());
    let seated = ctx.last_message.as_ref().expect("last_message is seated");
    assert_eq!(seated.input.bare_text(), "hello");
    assert_eq!(seated.output, "out");
}

/// A completion whose input is detached from the session (the route
/// classifier's one-shot, say) records nothing in it, so it must not
/// write whatever else the session happens to hold dirty.
#[test]
#[serial]
fn after_chat_completion_on_a_detached_input_does_not_checkpoint_the_session() {
    let _config = HelperConfigDirGuard::new();
    let (mut ctx, path) = loaded_session_ctx("per-turn-detached");
    ctx.session.as_mut().unwrap().set_save_session(Some(true));
    let before = read_to_string(&path).unwrap();
    let app = Arc::clone(&ctx.app.config);
    let input = Input::detached_text(&ctx, "classify this");
    assert!(input.session(&ctx.session).is_none());
    assert!(ctx.session.as_ref().unwrap().dirty());

    ctx.after_chat_completion(&app, &input, "reply", &[])
        .unwrap();

    assert_eq!(read_to_string(&path).unwrap(), before);
    assert!(ctx.session.as_ref().unwrap().dirty());
}

#[test]
#[serial]
fn tool_loop_checkpoint_flushes_an_autosaving_named_session() {
    let _config = HelperConfigDirGuard::new();
    let (mut ctx, path) = loaded_session_ctx("per-turn-checkpoint");
    let session = ctx.session.as_mut().unwrap();
    session.set_save_session(Some(true));
    session.set_model(windowed_model(8_000));
    let input = in_flight_input(&ctx, 3, 400);

    let (_, checkpoint) = ctx.maybe_checkpoint_tool_loop(input).unwrap();

    assert!(
        checkpoint.is_some(),
        "a 3-round loop on an 8k window must checkpoint"
    );
    assert!(
        read_to_string(&path)
            .unwrap()
            .contains(TOOL_LOOP_CHECKPOINT_TEXT)
    );
    assert!(!ctx.session.as_ref().unwrap().dirty());
}

#[test]
#[serial]
fn usage_probe_a_tool_round_never_flushes_the_session() {
    let _config = HelperConfigDirGuard::new();
    let (mut ctx, path) = loaded_session_ctx("per-turn-tool-round");
    ctx.session.as_mut().unwrap().set_save_session(Some(true));
    let before = read_to_string(&path).unwrap();
    let app = Arc::clone(&ctx.app.config);
    let input = Input::from_str(&ctx, "hello", None).unwrap();
    assert!(ctx.session.as_ref().unwrap().dirty());

    ctx.after_chat_completion(&app, &input, "", &tool_results(0..1, 4))
        .unwrap();

    assert_eq!(read_to_string(&path).unwrap(), before);
    assert!(ctx.session.as_ref().unwrap().dirty());
}

/// A detached completion defers rather than loses: nothing it does lands
/// in the session, and the next attached turn writes everything the
/// session held dirty along with its own exchange.
#[test]
#[serial]
fn usage_probe_a_detached_completion_defers_the_flush_to_the_next_attached_turn() {
    let _config = HelperConfigDirGuard::new();
    let (mut ctx, path) = loaded_session_ctx("per-turn-deferred");
    ctx.session.as_mut().unwrap().set_save_session(Some(true));
    let before = read_to_string(&path).unwrap();
    assert!(!before.contains("save_session: true"));
    let app = Arc::clone(&ctx.app.config);
    let detached = Input::detached_text(&ctx, "classify this");

    ctx.after_chat_completion(&app, &detached, r#"{"decision":"chat"}"#, &[])
        .unwrap();

    assert_eq!(read_to_string(&path).unwrap(), before);
    assert_eq!(exchange_counts(ctx.session.as_ref().unwrap()), (0, 0));
    assert!(ctx.session.as_ref().unwrap().dirty());

    complete_turn(&mut ctx, "hello", "reply");

    let on_disk = read_to_string(&path).unwrap();
    assert!(on_disk.contains("save_session: true"), "{on_disk}");
    assert!(on_disk.contains("reply"));
    let written: Session = serde_yaml::from_str(&on_disk).unwrap();
    assert_eq!(exchange_counts(&written), (1, 1));
    assert!(
        !written.messages().iter().any(|m| {
            let text = m.content.to_text();
            text == "classify this" || text.contains(r#""decision""#)
        }),
        "the detached exchange never reaches the file: {:?}",
        written.messages()
    );
    assert!(!ctx.session.as_ref().unwrap().dirty());
}

#[test]
fn chat_agent_is_the_engaged_delegate_until_it_is_swapped_in() {
    let mut ctx = create_test_ctx();
    ctx.agent = Some(Agent::test_new(AgentConfig {
        name: "graph-agent".to_string(),
        ..AgentConfig::default()
    }));
    ctx.delegate = Some(Delegate {
        name: "helper".to_string(),
        agent: Agent::test_new(AgentConfig {
            name: "helper".to_string(),
            ..AgentConfig::default()
        }),
        functions: Functions::default(),
        mcp_runtime: McpRuntime::default(),
        rag: None,
        rag_key: None,
        parked: None,
        interactive: true,
    });

    let delegate = ctx.delegate.as_ref().unwrap();
    assert_eq!(delegate.name, "helper");
    assert!(delegate.functions.declarations().is_empty());
    assert!(delegate.mcp_runtime.servers.is_empty());
    assert!(delegate.rag.is_none());
    assert!(delegate.rag_key.is_none());
    assert_eq!(ctx.chat_agent().unwrap().name(), "helper");
    assert!(std::ptr::eq(ctx.chat_agent().unwrap(), &delegate.agent));

    ctx.delegate.as_mut().unwrap().parked = Some(Parked {
        functions: Functions::default(),
        mcp_runtime: McpRuntime::default(),
        rag: None,
        rag_key: None,
    });

    let parked = ctx.delegate.as_ref().unwrap().parked.as_ref().unwrap();
    assert!(parked.functions.declarations().is_empty());
    assert!(parked.mcp_runtime.servers.is_empty());
    assert!(parked.rag.is_none());
    assert!(parked.rag_key.is_none());
    assert_eq!(ctx.chat_agent().unwrap().name(), "graph-agent");
    assert!(std::ptr::eq(
        ctx.chat_agent().unwrap(),
        ctx.agent.as_ref().unwrap()
    ));
}

#[test]
fn chat_agent_mismatch_warning_names_the_previous_prompt_source() {
    assert_eq!(
        chat_agent_mismatch_warning("s", None),
        "Warning: session 's' was born with inline chat instructions; its recorded system prompt stays as is"
    );
    assert_eq!(
        chat_agent_mismatch_warning("s", Some("old")),
        "Warning: session 's' was born with chat agent 'old'; its recorded system prompt stays as is"
    );
    // A recorded name is file content and a session name is user input;
    // control bytes in either never reach the terminal.
    assert_eq!(
        chat_agent_mismatch_warning("s", Some("\x1b[31mX")),
        "Warning: session 's' was born with chat agent 'X'; its recorded system prompt stays as is"
    );
    assert_eq!(
        chat_agent_mismatch_warning("\x1b[31ms", Some("old")),
        "Warning: session 's' was born with chat agent 'old'; its recorded system prompt stays as is"
    );
}

/// Engages a graph agent declaring `lang` over a chat agent declaring
/// `tone`, pre-set to `terse` through the block, in session `s`, then
/// swaps the chat agent in as a turn would. Returns the two names.
fn engage_and_swap_in_the_chat_agent(ctx: &mut RequestContext) -> (String, String) {
    let agent_name = unique_name("test_delegating_graph_agent");
    let chat_agent = unique_name("test_chat_agent");
    write_chat_agent(
        &chat_agent,
        "instructions: Be brief.\nvariables:\n  - name: tone\n    description: t\n",
    );
    write_graph_agent(
        &agent_name,
        &delegating_graph(
            "variables:\n  - name: lang\n    description: l\n    default: rust\n",
            &chat_agent,
            "    variables:\n      tone: terse\n",
        ),
    );
    ctx.model =
        Model::retrieve_model(&ctx.app.config, "test-seeded:chat", ModelType::Chat).unwrap();
    let app = ctx.app.config.clone();
    run_async(ctx.use_agent(&app, &agent_name, Some("s"), utils::create_abort_signal())).unwrap();
    assert!(ctx.enter_delegate_turn());
    assert_eq!(ctx.agent.as_ref().unwrap().name(), chat_agent);
    (agent_name, chat_agent)
}

/// Seating the delegate's variables with the delegate still swapped in
/// puts the graph agent back first: it is the delegate, not the graph
/// agent, that lands in the session's chat agent triple.
#[test]
#[serial]
fn init_delegate_session_variables_puts_the_graph_agent_back_before_seating() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    let (agent_name, chat_agent) = engage_and_swap_in_the_chat_agent(&mut ctx);

    ctx.init_delegate_session_variables(true).unwrap();

    assert_eq!(ctx.agent.as_ref().unwrap().name(), agent_name);
    let delegate = ctx.delegate.as_ref().unwrap();
    assert!(delegate.parked.is_none());
    assert_eq!(delegate.agent.name(), chat_agent);
    let session = ctx.session.as_ref().unwrap();
    assert_eq!(session.chat_agent(), Some(chat_agent.as_str()));
    assert_eq!(
        *session.chat_agent_variables(),
        AgentVariables::from_iter([("tone".to_string(), "terse".to_string())])
    );
    assert_eq!(*delegate.agent.variables(), *session.chat_agent_variables());
    assert!(session.chat_agent_instructions().starts_with("Be brief."));
}

/// Seating the graph agent's variables with the delegate still swapped
/// in puts the graph agent back before reading the agent slot: the
/// session's own triple is the graph agent's (no instructions, its
/// `lang`), with the delegate's `tone` on the chat agent triple only.
#[test]
#[serial]
fn init_agent_session_variables_puts_the_graph_agent_back_before_seating() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    let (agent_name, chat_agent) = engage_and_swap_in_the_chat_agent(&mut ctx);

    ctx.init_agent_session_variables(true).unwrap();

    assert_eq!(ctx.agent.as_ref().unwrap().name(), agent_name);
    let delegate = ctx.delegate.as_ref().unwrap();
    assert!(delegate.parked.is_none());
    assert_eq!(delegate.agent.name(), chat_agent);
    let session = ctx.session.as_ref().unwrap();
    assert!(session.agent_instructions().is_empty());
    assert_eq!(
        *session.agent_variables(),
        AgentVariables::from_iter([("lang".to_string(), "rust".to_string())])
    );
    assert_eq!(session.chat_agent(), Some(chat_agent.as_str()));
    assert_eq!(
        *session.chat_agent_variables(),
        AgentVariables::from_iter([("tone".to_string(), "terse".to_string())])
    );
    assert!(session.chat_agent_instructions().starts_with("Be brief."));
    assert!(session.to_role().prompt().starts_with("Be brief."));
}

/// The mechanism behind the seating-failure test above, pinned without
/// a terminal in the picture: `Agent::init_agent_variables` consults the
/// prompt only when `interactive` is true, so a non-interactive delegate
/// with a required, defaultless, unseeded variable bails outright. The
/// decision is the delegate's own flag, not the context's child identity,
/// which `use_agent` has already reset by the time seating runs.
#[test]
fn seating_a_non_interactive_chat_agents_variables_bails_before_any_prompt() {
    let mut ctx = ctx_seating_a_chat_agent_that_requires_tone(&[], false);
    assert!(ctx.self_agent_id.is_none());

    let err = ctx.init_delegate_session_variables(true).unwrap_err();

    let text = format!("{err:#}");
    assert!(
        text.contains("The following agent variables are required:\n  - tone: t"),
        "{text}"
    );
    let delegate = ctx.delegate.as_ref().unwrap();
    assert!(delegate.agent.shared_variables().is_empty());
    assert!(delegate.agent.variables().is_empty());
    assert!(ctx.session.as_ref().unwrap().chat_agent().is_none());
}

/// The flag gates the prompt, not the seeding: a value the block provides
/// is seated without consulting anyone, interactive or not.
#[test]
fn seating_seeds_the_chat_agents_variables_from_the_block_without_a_prompt() {
    for interactive in [false, true] {
        let mut ctx =
            ctx_seating_a_chat_agent_that_requires_tone(&[("tone", "terse")], interactive);

        ctx.init_delegate_session_variables(true).unwrap();

        let delegate = ctx.delegate.as_ref().unwrap();
        assert_eq!(delegate.agent.shared_variables()["tone"], "terse");
        assert_eq!(delegate.agent.variables()["tone"], "terse");
        let session = ctx.session.as_ref().unwrap();
        assert_eq!(session.chat_agent(), Some("helper"));
        assert_eq!(session.chat_agent_variables()["tone"], "terse");
        assert!(
            session
                .chat_agent_instructions()
                .starts_with("Speak terse."),
            "{}",
            session.chat_agent_instructions()
        );
    }
}
