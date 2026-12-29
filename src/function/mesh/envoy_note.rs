//! The `mesh__envoy_note` tool declaration and handler.

use super::MESH_FUNCTION_PREFIX;
use crate::config::mesh_config::OMIT_OTHER_SESSIONS_RULE;
use crate::function::{FunctionDeclaration, JsonSchema};
use crate::mesh::MeshSlot;
use crate::mesh::brief::SESSION_NOTE_MAX_CHARS;
use crate::mesh::idle::IdleNotify;
use crate::mesh::notify::Source;

use indexmap::IndexMap;
use serde_json::{Value, json};

const NOTE_SET: &str = "Your envoy now answers other sessions with this note in its brief.";
const NOTE_CLEARED: &str = "The note is gone from your envoy's brief.";
const NO_NOTE: &str =
    "Pass `text` to set the note or `clear: true` to remove it, so nothing changed.";
const BOTH_GIVEN: &str = "Pass either `text` or `clear: true`, not both, so nothing changed.";

pub(crate) fn name() -> String {
    format!("{MESH_FUNCTION_PREFIX}envoy_note")
}

pub(crate) fn declaration() -> FunctionDeclaration {
    FunctionDeclaration {
        name: name(),
        description: format!(
            "Set or clear this session's note in your envoy's brief. Your envoy answers \
             other sessions that ask what this session is doing, what it decided or what the \
             plan is, and it answers from that brief, so keep the note current: update it \
             when your direction, a decision or a blocker changes. Write only what any \
             trusted session may be told. Never put a secret in it, and never quote the \
             transcript or a message from another session: the envoy relays the note to \
             every session it answers. {OMIT_OTHER_SESSIONS_RULE} The status card, the todo \
             list and the user's own note are in the brief already, and this note never \
             replaces the user's. \
             `text` replaces the note (the first {SESSION_NOTE_MAX_CHARS} characters are \
             served); `clear: true` removes it."
        ),
        parameters: JsonSchema {
            type_value: Some("object".to_string()),
            properties: Some(IndexMap::from([
                (
                    "text".to_string(),
                    JsonSchema {
                        type_value: Some("string".to_string()),
                        description: Some("The whole note, replacing the one before".to_string()),
                        ..Default::default()
                    },
                ),
                (
                    "clear".to_string(),
                    JsonSchema {
                        type_value: Some("boolean".to_string()),
                        description: Some("true removes the note".to_string()),
                        ..Default::default()
                    },
                ),
            ])),
            ..Default::default()
        },
        agent: false,
    }
}

pub(crate) fn handle(slot: &MeshSlot, args: &Value) -> Value {
    let clear = args.get("clear").and_then(Value::as_bool) == Some(true);
    let text = args
        .get("text")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty());
    match (text, clear) {
        (Some(_), true) => refusal(BOTH_GIVEN),
        (None, false) => refusal(NO_NOTE),
        (None, true) => {
            if slot.set_session_note(None) {
                tell_owner(slot, "envoy note cleared".to_string());
            }
            json!({"status": "ok", "message": NOTE_CLEARED})
        }
        (Some(text), false) => {
            let chars = text.chars().count();
            if slot.set_session_note(Some(text.to_string())) {
                tell_owner(slot, format!("envoy note updated ({chars} chars)"));
            }
            let mut result = json!({"status": "ok", "message": NOTE_SET});
            if chars > SESSION_NOTE_MAX_CHARS {
                result["warning"] = json!(format!(
                    "The note is {chars} characters long; only the first \
                     {SESSION_NOTE_MAX_CHARS} are served."
                ));
            }
            result
        }
    }
}

fn refusal(message: &str) -> Value {
    json!({"status": "error", "message": message})
}

/// The owner hears that the note changed but never its words, which the model wrote for
/// the peers the envoy answers.
fn tell_owner(slot: &MeshSlot, line: String) {
    slot.push_idle(IdleNotify::local(Source::Mesh, line.into()));
}

/// A REPL root context with a session, whose model calls functions, on a slot that
/// takes progress points with no node running and has published an auto brief: the
/// shape `envoy_note_open` admits. Auto-continue is on so the todo tools run.
#[cfg(test)]
pub(crate) fn note_taking_ctx() -> crate::config::RequestContext {
    use crate::client::{Model, ModelData};
    use crate::config::{
        AppConfig, AppState, RequestContext, Session, WorkingMode, publish_mesh_snapshot,
    };
    use crate::mesh::snapshot::TurnState;
    use std::sync::Arc;

    let app = AppState {
        config: Arc::new(AppConfig {
            auto_continue: true,
            ..AppConfig::default()
        }),
        mesh: Arc::new(MeshSlot::without_node_gate()),
        ..AppState::test_default()
    };
    let mut ctx = RequestContext::new(Arc::new(app), WorkingMode::Repl);
    ctx.ui = Arc::new(crate::turn::SilentSink);
    ctx.session = Some(Session::default());
    let mut data = ModelData::new("with-fc");
    data.supports_function_calling = true;
    ctx.role_like_mut()
        .unwrap()
        .set_model(Model::from_config("openai", &[data]).remove(0));
    ctx.tool_scope.functions.append_todo_functions();
    publish_mesh_snapshot(&ctx, TurnState::working_now());
    assert!(ctx.envoy_note_open());
    ctx
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::mesh_config::MeshBrief;
    use crate::config::{Input, RequestContext, Role, publish_mesh_snapshot};
    use crate::function::todo::{ENVOY_NOTE_HINT, todo_function_declarations};
    use crate::function::{ToolCall, eval_tool_calls};
    use crate::hooks::HookEvent;
    use crate::mesh::events::{RecordingHookSink, env_value, one_fire};
    use crate::mesh::notify::NotificationSink;
    use crate::mesh::snapshot::TurnState;
    use crate::mesh::test_support::RecordingSink;
    use std::sync::Arc;

    const NOTE: &str = "Chose the streaming parser; blocked on the schema review";

    fn note_call(args: Value) -> ToolCall {
        ToolCall::new(name(), args, Some("note-call".into()))
    }

    fn declared(ctx: &RequestContext) -> bool {
        let mut input = Input::attached_with_role(
            ctx,
            "hi",
            Role::new("r", ""),
            Some(todo_function_declarations()),
        )
        .unwrap();
        ctx.apply_envoy_note(&mut input);
        input.declared_function_names().contains(&name())
    }

    fn served(ctx: &RequestContext) -> String {
        ctx.app
            .mesh
            .brief()
            .map(|brief| brief.text.clone())
            .unwrap_or_default()
    }

    async fn assert_refused(ctx: &mut RequestContext, case: &str) {
        assert!(!declared(ctx), "{case}: declared");
        let err = note_call(json!({"text": NOTE}))
            .eval(ctx)
            .await
            .expect_err(case);
        assert!(
            format!("{err:#}").contains("Unexpected call"),
            "{case}: {err:#}"
        );
    }

    #[test]
    fn the_declaration_takes_a_text_or_a_clear_flag() {
        let declaration = declaration();
        assert_eq!(declaration.name, "mesh__envoy_note");
        let properties = declaration.parameters.properties.unwrap();
        assert_eq!(properties.keys().collect::<Vec<_>>(), ["text", "clear"],);
        assert!(
            declaration
                .description
                .contains("never quote the transcript")
        );
    }

    #[test]
    fn the_declaration_and_the_digest_prompt_carry_one_omission_rule() {
        use crate::config::mesh_config::MESH_DIGEST_PROMPT;

        let description = declaration().description;
        for phrase in [
            "steer proposals",
            "answers or replies given to other sessions",
            "steering grants",
            "anything proposed to this session that it has not adopted",
            "never presented as this session's own open question or undecided item",
        ] {
            assert!(OMIT_OTHER_SESSIONS_RULE.contains(phrase), "{phrase}");
        }
        assert!(
            description.contains(OMIT_OTHER_SESSIONS_RULE),
            "{description}"
        );
        assert!(MESH_DIGEST_PROMPT.contains(OMIT_OTHER_SESSIONS_RULE));
    }

    #[tokio::test]
    async fn a_call_through_dispatch_serves_the_note_and_fires_the_session_brief_hook() {
        let mut ctx = note_taking_ctx();
        assert!(declared(&ctx));
        assert!(!ctx.tool_scope.functions.contains(&name()));
        let hooks = RecordingHookSink::attach(&ctx.app.mesh.hooks());

        let result = note_call(json!({"text": NOTE}))
            .eval(&mut ctx)
            .await
            .unwrap();

        assert_eq!(result["status"], "ok", "{result}");
        assert!(
            served(&ctx).contains(&format!("## Notes from the session\n{NOTE}")),
            "{}",
            served(&ctx)
        );
        let envs = one_fire(&hooks, HookEvent::MeshBriefUpdated);
        assert_eq!(
            env_value(&envs, "COYOTE_MESH_BRIEF_SOURCE"),
            Some("session")
        );
        assert_eq!(
            env_value(&envs, "COYOTE_MESH_BRIEF_CHARS"),
            Some(served(&ctx).chars().count().to_string().as_str())
        );
        for (key, value) in &envs {
            assert!(
                !value.contains("streaming"),
                "{key}={value} carries the note"
            );
        }

        let cleared = note_call(json!({"clear": true}))
            .eval(&mut ctx)
            .await
            .unwrap();
        assert_eq!(cleared["status"], "ok", "{cleared}");
        assert!(!served(&ctx).contains("## Notes from the session"));
    }

    #[tokio::test]
    async fn the_owner_hears_one_line_per_change_and_never_the_note() {
        let mut ctx = note_taking_ctx();
        let sink = Arc::new(RecordingSink::default());
        ctx.app
            .mesh
            .set_notifier(Arc::clone(&sink) as Arc<dyn NotificationSink>);
        let changed = "Dropped the streaming parser; the schema review passed";
        let steps: [(Value, Option<String>); 7] = [
            (
                json!({"text": NOTE}),
                Some(format!(
                    "[mesh] envoy note updated ({} chars)",
                    NOTE.chars().count()
                )),
            ),
            (json!({"text": format!("  {NOTE}  ")}), None),
            (
                json!({"text": changed}),
                Some(format!(
                    "[mesh] envoy note updated ({} chars)",
                    changed.chars().count()
                )),
            ),
            (json!({"text": NOTE, "clear": true}), None),
            (json!({}), None),
            (
                json!({"clear": true}),
                Some("[mesh] envoy note cleared".to_string()),
            ),
            (json!({"clear": true}), None),
        ];
        for (args, expected) in steps {
            let case = args.to_string();
            note_call(args).eval(&mut ctx).await.unwrap();
            let lines: Vec<String> = sink
                .received()
                .drain(..)
                .flat_map(|rendered| rendered.lines())
                .filter(|line| line.contains("envoy note"))
                .collect();
            assert_eq!(lines, Vec::from_iter(expected), "{case}");
        }

        ctx.set_mesh_brief_for_session(MeshBrief::Manual);
        publish_mesh_snapshot(&ctx, TurnState::working_now());
        assert_refused(&mut ctx, "manual").await;
        let all: Vec<String> = sink
            .received()
            .iter()
            .flat_map(|rendered| rendered.lines())
            .collect();
        assert!(
            all.iter().all(|line| !line.contains("envoy note")),
            "{all:?}"
        );
    }

    #[tokio::test]
    async fn the_note_reaches_the_published_snapshot_at_the_next_progress_point() {
        let mut ctx = note_taking_ctx();
        let before = ctx.app.mesh.snapshot().unwrap().brief.text.clone();
        assert!(!before.unwrap_or_default().contains("streaming"));

        eval_tool_calls(&mut ctx, vec![note_call(json!({"text": NOTE}))])
            .await
            .unwrap();

        let published = ctx.app.mesh.snapshot().unwrap().brief.text.clone();
        assert!(
            published.unwrap_or_default().contains(NOTE),
            "the progress point after the batch published the note"
        );
    }

    /// Inside the progress deferral window the published snapshot still predates the
    /// note, yet the live brief, the one an envoy run reads when it answers a peer,
    /// already carries it.
    #[tokio::test]
    async fn an_envoy_answering_inside_the_deferral_window_reads_the_note() {
        let mut ctx = note_taking_ctx();
        eval_tool_calls(
            &mut ctx,
            vec![ToolCall::new(
                "todo__init".into(),
                json!({"goal": "ship the parser"}),
                Some("init".into()),
            )],
        )
        .await
        .unwrap();

        eval_tool_calls(&mut ctx, vec![note_call(json!({"text": NOTE}))])
            .await
            .unwrap();

        assert!(
            ctx.app.mesh.pending_progress_for_tests().is_some(),
            "the second batch fell inside the interval and was deferred"
        );
        let published = ctx.app.mesh.snapshot().unwrap().brief.text.clone();
        assert!(!published.unwrap_or_default().contains(NOTE));
        assert!(served(&ctx).contains(NOTE), "{}", served(&ctx));
    }

    #[tokio::test]
    async fn under_manual_or_off_the_tool_is_not_declared_and_a_call_is_refused() {
        for mode in [MeshBrief::Manual, MeshBrief::Off] {
            let mut ctx = note_taking_ctx();
            ctx.set_mesh_brief_for_session(mode);
            publish_mesh_snapshot(&ctx, TurnState::working_now());
            assert_refused(&mut ctx, &mode.to_string()).await;
            assert!(ctx.app.mesh.session_note().is_none(), "{mode}");
            assert!(!served(&ctx).contains("streaming"), "{mode}");
        }
    }

    #[tokio::test]
    async fn the_tool_is_not_declared_and_is_refused_for_anything_but_the_session_s_own_model() {
        type Change = fn(&mut RequestContext);
        let cases: [(&str, Change); 7] = [
            ("the envoy", |ctx| {
                ctx.current_depth = 1;
                ctx.self_agent_id = Some("envoy-1".into());
            }),
            ("a child agent", |ctx| {
                ctx.current_depth = 2;
                ctx.self_agent_id = Some("child-1".into());
            }),
            ("a graph node", |ctx| ctx.in_graph_llm_node = true),
            ("a forked branch", |ctx| ctx.forked_branch = true),
            ("an isolated macro", |ctx| ctx.macro_flag = true),
            ("function calling off", |ctx| {
                ctx.update_app_config(|app| app.function_calling_support = false)
            }),
            ("the mesh off", |ctx| {
                let mut app = (*ctx.app).clone();
                app.mesh = Arc::new(MeshSlot::default());
                ctx.app = Arc::new(app);
            }),
        ];
        for (case, change) in cases {
            let mut ctx = note_taking_ctx();
            let root_slot = Arc::clone(&ctx.app.mesh);
            change(&mut ctx);
            assert_refused(&mut ctx, case).await;
            assert!(root_slot.session_note().is_none(), "{case}");
        }

        let root = note_taking_ctx();
        let mut worker = RequestContext::new_for_child(
            crate::function::agents::child_app_state(&root.app),
            &root,
            1,
            Arc::new(crate::supervisor::mailbox::Inbox::new()),
            "worker-1".into(),
        );
        worker.tool_scope.functions.append_todo_functions();
        assert_refused(&mut worker, "a worker run").await;
        assert!(root.app.mesh.session_note().is_none());
    }

    async fn todo_call(ctx: &mut RequestContext, action: &str, args: Value) -> Value {
        ToolCall::new(format!("todo__{action}"), args, None)
            .eval(ctx)
            .await
            .unwrap()
    }

    /// The actions that reshape the plan carry the hint; `add` and `done` do not, since
    /// the brief's todo section already shows them.
    #[tokio::test]
    async fn the_plan_reshaping_todo_results_carry_the_envoy_note_hint() {
        let mut ctx = note_taking_ctx();
        let hint = |result: &Value| {
            result
                .get("hint")
                .and_then(Value::as_str)
                .map(str::to_string)
        };
        let expected = Some(ENVOY_NOTE_HINT.to_string());

        let init = todo_call(&mut ctx, "init", json!({"goal": "ship the parser"})).await;
        assert_eq!(hint(&init), expected, "init: {init}");
        let add = todo_call(&mut ctx, "add", json!({"task": "write it"})).await;
        assert_eq!(hint(&add), None, "add: {add}");
        todo_call(&mut ctx, "add", json!({"task": "test it"})).await;
        todo_call(&mut ctx, "add", json!({"task": "drop it"})).await;
        let done = todo_call(&mut ctx, "done", json!({"id": 1})).await;
        assert_eq!(hint(&done), None, "done: {done}");
        let remove = todo_call(&mut ctx, "remove", json!({"id": 3, "reason": "not needed"})).await;
        assert_eq!(hint(&remove), expected, "remove: {remove}");
        let pause = todo_call(&mut ctx, "pause", json!({"reason": "need the schema"})).await;
        assert_eq!(hint(&pause), expected, "pause: {pause}");
        let clear = todo_call(&mut ctx, "clear", json!({"reason": "starting over"})).await;
        assert_eq!(hint(&clear), expected, "clear: {clear}");
    }

    #[tokio::test]
    async fn no_todo_result_carries_the_hint_where_the_envoy_note_is_closed() {
        type Change = fn(&mut RequestContext);
        let cases: [(&str, Change); 5] = [
            ("manual", |ctx| {
                ctx.set_mesh_brief_for_session(MeshBrief::Manual)
            }),
            ("off", |ctx| ctx.set_mesh_brief_for_session(MeshBrief::Off)),
            ("the mesh off", |ctx| {
                let mut app = (*ctx.app).clone();
                app.mesh = Arc::new(MeshSlot::default());
                ctx.app = Arc::new(app);
            }),
            ("a child agent", |ctx| {
                ctx.current_depth = 1;
                ctx.self_agent_id = Some("child-1".into());
            }),
            ("a graph node", |ctx| ctx.in_graph_llm_node = true),
        ];
        for (case, change) in cases {
            let mut ctx = note_taking_ctx();
            change(&mut ctx);
            for (action, args) in [
                ("init", json!({"goal": "ship the parser"})),
                ("add", json!({"task": "write it"})),
                ("add", json!({"task": "drop it"})),
                ("remove", json!({"id": 2, "reason": "not needed"})),
                ("pause", json!({"reason": "need the schema"})),
                ("clear", json!({"reason": "starting over"})),
            ] {
                let result = todo_call(&mut ctx, action, args).await;
                assert!(result.get("hint").is_none(), "{case} {action}: {result}");
            }
        }
    }
}
