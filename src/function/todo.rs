use super::{FunctionDeclaration, JsonSchema};
use crate::config::todo_state::TodoState;
use crate::config::{Agent, RequestContext};

use anyhow::{Result, bail};
use indexmap::IndexMap;
use serde_json::{Value, json};

pub const TODO_FUNCTION_PREFIX: &str = "todo__";

pub fn todo_function_declarations() -> Vec<FunctionDeclaration> {
    vec![
        FunctionDeclaration {
            name: format!("{TODO_FUNCTION_PREFIX}init"),
            description: "Initialize a new todo list with a goal. Clears any existing todos."
                .to_string(),
            parameters: JsonSchema {
                type_value: Some("object".to_string()),
                properties: Some(IndexMap::from([(
                    "goal".to_string(),
                    JsonSchema {
                        type_value: Some("string".to_string()),
                        description: Some(
                            "The overall goal to achieve when all todos are completed".into(),
                        ),
                        ..Default::default()
                    },
                )])),
                required: Some(vec!["goal".to_string()]),
                ..Default::default()
            },
            agent: false,
        },
        FunctionDeclaration {
            name: format!("{TODO_FUNCTION_PREFIX}add"),
            description: "Add a new todo item to the list.".to_string(),
            parameters: JsonSchema {
                type_value: Some("object".to_string()),
                properties: Some(IndexMap::from([(
                    "task".to_string(),
                    JsonSchema {
                        type_value: Some("string".to_string()),
                        description: Some("Description of the todo task".into()),
                        ..Default::default()
                    },
                )])),
                required: Some(vec!["task".to_string()]),
                ..Default::default()
            },
            agent: false,
        },
        FunctionDeclaration {
            name: format!("{TODO_FUNCTION_PREFIX}done"),
            description: "Mark a todo item as done by its id.".to_string(),
            parameters: JsonSchema {
                type_value: Some("object".to_string()),
                properties: Some(IndexMap::from([(
                    "id".to_string(),
                    JsonSchema {
                        type_value: Some("integer".to_string()),
                        description: Some("The id of the todo item to mark as done".into()),
                        ..Default::default()
                    },
                )])),
                required: Some(vec!["id".to_string()]),
                ..Default::default()
            },
            agent: false,
        },
        FunctionDeclaration {
            name: format!("{TODO_FUNCTION_PREFIX}list"),
            description: "Display the current todo list with status of each item.".to_string(),
            parameters: JsonSchema {
                type_value: Some("object".to_string()),
                properties: Some(IndexMap::new()),
                ..Default::default()
            },
            agent: false,
        },
        FunctionDeclaration {
            name: format!("{TODO_FUNCTION_PREFIX}clear"),
            description: "Clear the entire todo list and reset the goal. Use when the current task has been canceled or invalidated.".to_string(),
            parameters: JsonSchema {
                type_value: Some("object".to_string()),
                properties: Some(IndexMap::new()),
                ..Default::default()
            },
            agent: false,
        },
        FunctionDeclaration {
            name: format!("{TODO_FUNCTION_PREFIX}pause"),
            description: "Pause auto-continue and yield the turn back to the user while keeping \
                          incomplete todos intact. Use when you cannot proceed without user input \
                          or a user-side action. NEVER mark unfinished todos as done just to stop \
                          auto-continuation. Auto-continue resumes automatically on the user's \
                          next message. Requires an active session (the pause/resume cycle needs \
                          cross-turn history). Unavailable to subagents: they are driven to \
                          completion autonomously — a subagent needing input must use a user__* \
                          tool, which escalates to the root agent mid-turn and blocks until \
                          answered."
                .to_string(),
            parameters: JsonSchema {
                type_value: Some("object".to_string()),
                properties: Some(IndexMap::from([(
                    "reason".to_string(),
                    JsonSchema {
                        type_value: Some("string".to_string()),
                        description: Some(
                            "What you are waiting on from the user (shown to the user)".into(),
                        ),
                        ..Default::default()
                    },
                )])),
                required: Some(vec!["reason".to_string()]),
                ..Default::default()
            },
            agent: false,
        },
    ]
}

pub fn handle_todo_tool(ctx: &mut RequestContext, cmd_name: &str, args: &Value) -> Result<Value> {
    let action = cmd_name
        .strip_prefix(TODO_FUNCTION_PREFIX)
        .unwrap_or(cmd_name);

    if ctx.agent.as_ref().is_some_and(Agent::is_builtin) {
        return Ok(json!({
            "status": "error",
            "message": "Todo tools are never available to a built-in agent.",
        }));
    }

    if !ctx.app.config.function_calling_support {
        bail!("Cannot use todo tools: function calling is disabled.");
    }
    if ctx.in_graph_llm_node {
        return Ok(json!({
            "error": "todo tools are unavailable inside graph llm nodes: they drive chat turn \
                      loops (auto_continue), and llm nodes have no turn loop. Node \
                      continuation is owned by the node loop, max_iterations, and graph \
                      edges. For driven multi-step work, use an agent node whose agent sets \
                      auto_continue: true."
        }));
    }

    let auto_config = ctx.auto_continue_config();
    if !auto_config.enabled {
        bail!(
            "Auto-continue is not enabled. Set 'auto_continue: true' in your config to use todo tools."
        );
    }

    match action {
        "init" => {
            let goal = args.get("goal").and_then(Value::as_str).unwrap_or_default();
            ctx.edit_todos(|t| t.init(goal));
            Ok(json!({"status": "ok", "message": "Initialized new todo list"}))
        }
        "add" => {
            let task = args.get("task").and_then(Value::as_str).unwrap_or_default();
            if task.is_empty() {
                return Ok(json!({"error": "task description is required"}));
            }
            let id = ctx.edit_todos(|t| t.add(task));
            Ok(json!({"status": "ok", "id": id}))
        }
        "done" => {
            let id = args
                .get("id")
                .and_then(|v| {
                    v.as_u64()
                        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
                })
                .map(|v| v as usize);
            match id {
                Some(id) => {
                    if ctx.edit_todos(|t| t.mark_done(id)) {
                        Ok(json!({"status": "ok", "message": format!("Marked todo {id} as done")}))
                    } else {
                        Ok(json!({"error": format!("Todo {id} not found")}))
                    }
                }
                None => Ok(json!({"error": "id is required and must be a number"})),
            }
        }
        "list" => {
            let list = ctx.todo().list();
            if list.is_empty() {
                Ok(json!({"goal": "", "todos": []}))
            } else {
                Ok(serde_json::to_value(list).unwrap_or(json!({"error": "serialization failed"})))
            }
        }
        "clear" => {
            ctx.edit_todos(TodoState::clear);
            Ok(json!({"status": "ok", "message": "Todo list cleared"}))
        }
        "pause" => {
            if ctx.self_agent_id.is_some() {
                return Ok(json!({
                    "error": "todo__pause is unavailable to subagents: you are driven to \
                              completion autonomously and there is no interactive user at your \
                              turn boundary. If you need input, ask via a user__* tool — it \
                              escalates to the root agent mid-turn and blocks until answered, so \
                              you can keep working. If you are blocked on an action outside your \
                              scope, finish what you can and report the blocker in your final \
                              output."
                }));
            }

            if ctx.session.is_none() {
                return Ok(json!({
                    "error": "todo__pause requires an active session: without one there is no \
                              cross-turn history, so the user's answer would arrive with no \
                              context to resume from. Ask the user your question directly in \
                              your reply instead, then end your turn."
                }));
            }

            let reason = args
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_string();
            if reason.is_empty() {
                return Ok(json!({"error": "reason is required"}));
            }

            ctx.edit_todos(|t| t.pause(&reason));

            Ok(json!({
                "status": "ok",
                "message": "Auto-continue paused; incomplete todos are preserved. Tell the user \
                            what you need from them, then end your turn. Auto-continue resumes \
                            on their next message."
            }))
        }
        _ => bail!("Unknown todo action: {action}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::todo::TodoItem;
    use crate::config::{AppConfig, AppState, WorkingMode};
    use crate::events::Event;
    use serial_test::serial;
    use std::sync::Arc;

    #[test]
    fn pause_without_session_returns_teaching_error() {
        let mut app_state = AppState::test_default();
        app_state.config = Arc::new(AppConfig {
            auto_continue: true,
            ..AppConfig::default()
        });
        let mut ctx = RequestContext::new(Arc::new(app_state), WorkingMode::Cmd);

        let result =
            handle_todo_tool(&mut ctx, "todo__pause", &json!({"reason": "need input"})).unwrap();

        let error = result["error"].as_str().unwrap();
        assert!(error.contains("requires an active session"));
        assert!(ctx.todo().paused().is_none());
    }

    fn auto_continue_ctx() -> RequestContext {
        let mut app_state = AppState::test_default();
        app_state.config = Arc::new(AppConfig {
            auto_continue: true,
            ..AppConfig::default()
        });
        RequestContext::new(Arc::new(app_state), WorkingMode::Cmd)
    }

    fn todo_updates(recording: &crate::events::RecordingSink) -> Vec<Vec<TodoItem>> {
        recording
            .drain()
            .into_iter()
            .filter_map(|event| match event {
                Event::TodoUpdated { items } => Some(items),
                _ => None,
            })
            .collect()
    }

    fn bearing<'a>(updates: &'a [Vec<TodoItem>], desc: &str) -> Vec<&'a Vec<TodoItem>> {
        updates
            .iter()
            .filter(|items| items.iter().any(|item| item.desc == desc))
            .collect()
    }

    #[test]
    #[serial]
    fn mutating_actions_publish_todo_updated_and_list_does_not() {
        const PROBE: &str = "todo-probe-x7x";
        let mut ctx = auto_continue_ctx();
        let recording = crate::events::RecordingSink::install();

        handle_todo_tool(&mut ctx, "todo__init", &json!({"goal": "g"})).unwrap();
        handle_todo_tool(&mut ctx, "todo__add", &json!({"task": PROBE})).unwrap();

        let updates = todo_updates(&recording);
        let probe = bearing(&updates, PROBE);
        let last = probe.last().expect("todo__add publishes the new list");
        assert_eq!(
            **last,
            vec![TodoItem {
                id: 1,
                desc: PROBE.to_string(),
                done: false,
            }]
        );

        handle_todo_tool(&mut ctx, "todo__list", &json!({})).unwrap();
        assert!(bearing(&todo_updates(&recording), PROBE).is_empty());

        handle_todo_tool(&mut ctx, "todo__done", &json!({"id": 1})).unwrap();
        let updates = todo_updates(&recording);
        let probe = bearing(&updates, PROBE);
        let last = probe.last().expect("todo__done publishes the marked list");
        assert_eq!(last.len(), 1);
        assert!(last[0].done);

        handle_todo_tool(&mut ctx, "todo__done", &json!({"id": 99})).unwrap();
        handle_todo_tool(&mut ctx, "todo__add", &json!({"task": ""})).unwrap();
        assert!(bearing(&todo_updates(&recording), PROBE).is_empty());

        handle_todo_tool(&mut ctx, "todo__add", &json!({"task": "second"})).unwrap();
        handle_todo_tool(&mut ctx, "todo__clear", &json!({})).unwrap();
        let updates = todo_updates(&recording);
        let first_probe = updates
            .iter()
            .position(|items| items.iter().any(|item| item.desc == PROBE))
            .expect("the second add republishes the probe item");
        assert!(
            updates[first_probe + 1..]
                .iter()
                .any(|items| items.is_empty()),
            "todo__clear publishes an empty list after the probe-bearing one"
        );
    }

    #[test]
    #[serial]
    fn child_context_todo_mutations_publish_nothing() {
        const PROBE: &str = "todo-child-probe-x7x";
        let mut ctx = auto_continue_ctx();
        ctx.self_agent_id = Some("agent-todo-x7x".to_string());
        let recording = crate::events::RecordingSink::install();

        handle_todo_tool(&mut ctx, "todo__add", &json!({"task": PROBE})).unwrap();

        let updates = todo_updates(&recording);
        assert!(bearing(&updates, PROBE).is_empty());
        assert_eq!(ctx.todo().list().todos.len(), 1);
    }

    #[test]
    fn graph_llm_node_returns_teaching_error() {
        let mut app_state = AppState::test_default();
        app_state.config = Arc::new(AppConfig {
            auto_continue: true,
            ..AppConfig::default()
        });
        let mut ctx = RequestContext::new(Arc::new(app_state), WorkingMode::Cmd);
        ctx.in_graph_llm_node = true;

        let result = handle_todo_tool(&mut ctx, "todo__init", &json!({"goal": "g"})).unwrap();

        let error = result["error"].as_str().unwrap();
        assert!(error.contains("graph llm nodes"));
        assert!(
            ctx.todo().list().is_default(),
            "the guard must fire before any todo state mutation (goal included)"
        );

        ctx.in_graph_llm_node = false;
        let result = handle_todo_tool(&mut ctx, "todo__init", &json!({"goal": "g"})).unwrap();
        assert_eq!(result["status"], "ok");
    }

    #[test]
    fn handle_todo_tool_refuses_a_builtin_agent_before_dispatch() {
        use crate::config::AgentConfig;

        let mut app_state = AppState::test_default();
        app_state.config = Arc::new(AppConfig {
            auto_continue: true,
            ..AppConfig::default()
        });
        let mut ctx = RequestContext::new(Arc::new(app_state), WorkingMode::Cmd);
        ctx.agent = Some(Agent::test_new(AgentConfig {
            name: "envoy".into(),
            auto_continue: true,
            ..Default::default()
        }));
        assert!(ctx.agent.as_ref().unwrap().is_builtin());

        for action in ["init", "add", "pause", "nosuch"] {
            let result = handle_todo_tool(
                &mut ctx,
                &format!("{TODO_FUNCTION_PREFIX}{action}"),
                &json!({"goal": "g"}),
            )
            .unwrap();
            assert_eq!(result["status"], "error", "{action}: {result}");
            assert_eq!(
                result["message"], "Todo tools are never available to a built-in agent.",
                "{action}: {result}"
            );
        }
        assert!(ctx.todo().list().is_default());
    }
}
