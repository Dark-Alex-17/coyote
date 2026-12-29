use super::{FunctionDeclaration, JsonSchema};
use crate::config::todo::TodoList;
use crate::config::todo_state::TodoState;
use crate::config::{Agent, RequestContext};
use crate::events::{NoticeKind, Origin};
use crate::turn::emit_notice;

use anyhow::{Result, bail};
use indexmap::IndexMap;
use serde_json::{Value, json};

pub const TODO_FUNCTION_PREFIX: &str = "todo__";

/// How many incomplete items a dropped-list notice names before ", and N more".
const NAMED_DROPPED_TODOS: usize = 5;

pub(crate) struct TodoFacts {
    /// The context runs a built-in agent (envoy and the like): never any todo tool.
    pub builtin_agent: bool,
    pub function_calling: bool,
    pub auto_continue: bool,
    pub inject_instructions: bool,
    pub in_graph_llm_node: bool,
    pub subagent: bool,
    pub session: bool,
}

impl TodoFacts {
    pub fn of(ctx: &RequestContext) -> Self {
        let auto_continue = ctx.auto_continue_config();
        Self {
            builtin_agent: ctx.agent.as_ref().is_some_and(Agent::is_builtin),
            function_calling: ctx.app.config.function_calling_support,
            auto_continue: auto_continue.enabled,
            inject_instructions: auto_continue.inject_instructions,
            in_graph_llm_node: ctx.in_graph_llm_node,
            subagent: ctx.self_agent_id.is_some(),
            session: ctx.session.is_some(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TodoDenied {
    BuiltinAgent,
    FunctionCallingOff,
    GraphLlmNode,
    AutoContinueOff,
    Subagent,
    NoSession,
}

impl TodoDenied {
    /// The tool-call answer for a refused todo call. Configuration problems
    /// fail the call; the rest teach the model what to do instead.
    pub fn into_response(self) -> Result<Value> {
        match self {
            Self::BuiltinAgent => Ok(json!({
                "status": "error",
                "message": "Todo tools are never available to a built-in agent.",
            })),
            Self::FunctionCallingOff => {
                bail!("Cannot use todo tools: function calling is disabled.")
            }
            Self::GraphLlmNode => Ok(json!({
                "error": "todo tools are unavailable inside graph llm nodes: they drive chat turn \
                          loops (auto_continue), and llm nodes have no turn loop. Node \
                          continuation is owned by the node loop, max_iterations, and graph \
                          edges. For driven multi-step work, use an agent node whose agent sets \
                          auto_continue: true."
            })),
            Self::AutoContinueOff => bail!(
                "Auto-continue is not enabled. Set 'auto_continue: true' in your config to use todo tools."
            ),
            Self::Subagent => Ok(json!({
                "error": "todo__pause is unavailable to subagents: you are driven to \
                          completion autonomously and there is no interactive user at your \
                          turn boundary. If you need input, ask via a user__* tool \u{2014} it \
                          escalates to the root agent mid-turn and blocks until answered, so \
                          you can keep working. If you are blocked on an action outside your \
                          scope, finish what you can and report the blocker in your final \
                          output."
            })),
            Self::NoSession => Ok(json!({
                "error": "todo__pause requires an active session: without one there is no \
                          cross-turn history, so the user's answer would arrive with no \
                          context to resume from. Ask the user your question directly in \
                          your reply instead, then end your turn."
            })),
        }
    }
}

/// The one rule for whether the `todo__*` tools are offered and callable.
pub(crate) struct TodoAccess {
    pub tools: Result<(), TodoDenied>,
    pause: Result<(), TodoDenied>,
    pub instructions: bool,
}

impl TodoAccess {
    /// The first failing check wins, in the order written.
    pub fn from_facts(facts: TodoFacts) -> Self {
        let tools = if facts.builtin_agent {
            Err(TodoDenied::BuiltinAgent)
        } else if !facts.function_calling {
            Err(TodoDenied::FunctionCallingOff)
        } else if facts.in_graph_llm_node {
            Err(TodoDenied::GraphLlmNode)
        } else if !facts.auto_continue {
            Err(TodoDenied::AutoContinueOff)
        } else {
            Ok(())
        };
        let pause = tools.and(if facts.subagent {
            Err(TodoDenied::Subagent)
        } else if !facts.session {
            Err(TodoDenied::NoSession)
        } else {
            Ok(())
        });
        Self {
            tools,
            pause,
            instructions: tools.is_ok() && facts.inject_instructions,
        }
    }

    pub fn of(ctx: &RequestContext) -> Self {
        Self::from_facts(TodoFacts::of(ctx))
    }

    pub fn offers(&self, name: &str) -> bool {
        match name.strip_prefix(TODO_FUNCTION_PREFIX) {
            None => true,
            Some(action) => self.check_call(action).is_ok(),
        }
    }

    pub fn check_call(&self, action: &str) -> Result<(), TodoDenied> {
        self.tools?;
        if action == "pause" {
            self.pause?;
        }
        Ok(())
    }
}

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
            description: "Add a new todo item to the list. Pass `parent` (the id of an open todo) \
                          to make it a sub-todo; omit it for a top-level item. Nesting is limited \
                          to 5 levels."
                .to_string(),
            parameters: JsonSchema {
                type_value: Some("object".to_string()),
                properties: Some(IndexMap::from([
                    (
                        "task".to_string(),
                        JsonSchema {
                            type_value: Some("string".to_string()),
                            description: Some("Description of the todo task".into()),
                            ..Default::default()
                        },
                    ),
                    (
                        "parent".to_string(),
                        JsonSchema {
                            type_value: Some("integer".to_string()),
                            description: Some(
                                "Id of the open todo this item is a sub-task of. Omit for a \
                                 top-level todo."
                                    .into(),
                            ),
                            ..Default::default()
                        },
                    ),
                ])),
                required: Some(vec!["task".to_string()]),
                ..Default::default()
            },
            agent: false,
        },
        FunctionDeclaration {
            name: format!("{TODO_FUNCTION_PREFIX}done"),
            description: "Mark a todo item as done by its id. A todo with open sub-todos cannot \
                          be marked done; finish or remove them first."
                .to_string(),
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
            name: format!("{TODO_FUNCTION_PREFIX}remove"),
            description: "Remove a todo item, and all of its sub-todos, because the plan changed \
                          and the work is no longer needed. ONLY for plan changes. NEVER use it \
                          to mark work as done (use todo__done), to skip work, or to stop \
                          auto-continuation (use todo__pause when blocked on the user). Done \
                          items cannot be removed. The user sees every removed item and its \
                          reason."
                .to_string(),
            parameters: JsonSchema {
                type_value: Some("object".to_string()),
                properties: Some(IndexMap::from([
                    (
                        "id".to_string(),
                        JsonSchema {
                            type_value: Some("integer".to_string()),
                            description: Some("The id of the todo item to remove".into()),
                            ..Default::default()
                        },
                    ),
                    (
                        "reason".to_string(),
                        JsonSchema {
                            type_value: Some("string".to_string()),
                            description: Some(
                                "Why the work is no longer needed (shown to the user)".into(),
                            ),
                            ..Default::default()
                        },
                    ),
                ])),
                required: Some(vec!["id".to_string(), "reason".to_string()]),
                ..Default::default()
            },
            agent: false,
        },
        FunctionDeclaration {
            name: format!("{TODO_FUNCTION_PREFIX}list"),
            description: "Show the todo list: goal, progress, and every item with its id and \
                          status, sub-todos indented under their parent."
                .to_string(),
            parameters: JsonSchema {
                type_value: Some("object".to_string()),
                properties: Some(IndexMap::new()),
                ..Default::default()
            },
            agent: false,
        },
        FunctionDeclaration {
            name: format!("{TODO_FUNCTION_PREFIX}clear"),
            description: "Clear the entire todo list and reset the goal. Use only when the whole \
                          task has been canceled or invalidated; give the reason. If only part of \
                          the plan changed, use todo__remove instead. The user sees the reason \
                          and any incomplete items being dropped."
                .to_string(),
            parameters: JsonSchema {
                type_value: Some("object".to_string()),
                properties: Some(IndexMap::from([(
                    "reason".to_string(),
                    JsonSchema {
                        type_value: Some("string".to_string()),
                        description: Some(
                            "Why the whole task is being dropped (shown to the user)".into(),
                        ),
                        ..Default::default()
                    },
                )])),
                required: Some(vec!["reason".to_string()]),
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

    if let Err(denied) = TodoAccess::of(ctx).check_call(action) {
        return denied.into_response();
    }

    match action {
        "init" => {
            let goal = args.get("goal").and_then(Value::as_str).unwrap_or_default();
            let dropped = ctx.edit_todos(|t| t.init(goal));
            if let Some(text) = dropped_notice(&dropped, "replaced", None) {
                notify(ctx, text);
            }
            Ok(with_envoy_note_hint(
                ctx,
                json!({"status": "ok", "message": "Initialized new todo list"}),
            ))
        }
        "add" => {
            let task = args.get("task").and_then(Value::as_str).unwrap_or_default();
            if task.is_empty() {
                return Ok(json!({"error": "task description is required"}));
            }
            let parent = match args.get("parent").filter(|v| !v.is_null()) {
                None => None,
                Some(value) => match parse_id(value) {
                    Some(parent) => Some(parent),
                    None => return Ok(json!({"error": "parent must be the id of an open todo"})),
                },
            };
            match ctx.edit_todos(|t| t.add(task, parent)) {
                Ok(id) => Ok(json!({"status": "ok", "id": id})),
                Err(e) => Ok(json!({"error": e.to_string()})),
            }
        }
        "done" => match args.get("id").and_then(parse_id) {
            Some(id) => match ctx.edit_todos(|t| t.mark_done(id)) {
                Ok(()) => {
                    Ok(json!({"status": "ok", "message": format!("Marked todo {id} as done")}))
                }
                Err(e) => Ok(json!({"error": e.to_string()})),
            },
            None => Ok(json!({"error": "id is required and must be a number"})),
        },
        "remove" => {
            let Some(id) = args.get("id").and_then(parse_id) else {
                return Ok(json!({"error": "id is required and must be a number"}));
            };
            let Some(reason) = required_reason(args) else {
                return Ok(json!({"error": "reason is required"}));
            };
            match ctx.edit_todos(|t| t.remove(id, &reason)) {
                Ok(ids) => {
                    notify(ctx, removal_notice(&ids, &reason));
                    let message = match ids.len() - 1 {
                        0 => format!("Removed todo {id}"),
                        sub => format!("Removed todo {id} and {sub} sub-todos"),
                    };
                    let mut result = json!({"status": "ok", "removed": ids, "message": message});
                    if !ctx.todo().list().has_incomplete() {
                        result["warning"] = json!(
                            "No incomplete todos remain, so auto-continue will stop. If the goal \
                             is not met, add the remaining work with todo__add."
                        );
                    }
                    Ok(with_envoy_note_hint(ctx, result))
                }
                Err(e) => Ok(json!({"error": e.to_string()})),
            }
        }
        "list" => Ok(json!({"status": "ok", "list": ctx.todo().list().render_for_model()})),
        "clear" => {
            let Some(reason) = required_reason(args) else {
                return Ok(json!({"error": "reason is required"}));
            };
            let dropped = ctx.edit_todos(TodoState::clear);
            if let Some(text) = dropped_notice(&dropped, "cleared", Some(&reason)) {
                notify(ctx, text);
            }
            Ok(with_envoy_note_hint(
                ctx,
                json!({"status": "ok", "message": "Todo list cleared"}),
            ))
        }
        "pause" => {
            let Some(reason) = required_reason(args) else {
                return Ok(json!({"error": "reason is required"}));
            };

            ctx.edit_todos(|t| t.pause(&reason));

            Ok(with_envoy_note_hint(
                ctx,
                json!({
                    "status": "ok",
                    "message": "Auto-continue paused; incomplete todos are preserved. Tell the \
                                user what you need from them, then end your turn. Auto-continue \
                                resumes on their next message."
                }),
            ))
        }
        _ => bail!("Unknown todo action: {action}"),
    }
}

pub(crate) const ENVOY_NOTE_HINT: &str = "The todo list is already in your envoy's brief; if \
                                          your direction, decisions or blockers changed, update \
                                          them with mesh__envoy_note.";

/// Adds `ENVOY_NOTE_HINT` to a result of the todo actions that change the plan's shape
/// rather than tick it off, while the model may write the envoy note.
fn with_envoy_note_hint(ctx: &RequestContext, mut result: Value) -> Value {
    if ctx.envoy_note_open() {
        result["hint"] = json!(ENVOY_NOTE_HINT);
    }
    result
}

/// A todo id given as a JSON number or a numeric string.
fn parse_id(value: &Value) -> Option<usize> {
    value
        .as_u64()
        .or_else(|| value.as_str().and_then(|s| s.parse().ok()))
        .map(|v| v as usize)
}

/// The trimmed `reason` argument; None when it is missing or blank.
fn required_reason(args: &Value) -> Option<String> {
    let reason = args.get("reason").and_then(Value::as_str)?.trim();
    (!reason.is_empty()).then(|| reason.to_string())
}

/// "Removed todo 4: <reason>", or "Removed todo 4 (+2 sub-todos): <reason>".
/// `removed` is what TodoList::remove returned (target first).
fn removal_notice(removed: &[usize], reason: &str) -> String {
    let id = removed[0];
    match removed.len() - 1 {
        0 => format!("Removed todo {id}: {reason}"),
        sub => format!("Removed todo {id} (+{sub} sub-todos): {reason}"),
    }
}

/// None when `dropped` has no incomplete item. Otherwise
/// "Todo list <action> with 3 incomplete: 4. Wire into loop, 5. Tests, 6. Docs"
/// (open items in tree order; at most 5 named, then ", and N more"), followed
/// by ". Reason: <reason>" when a reason is given.
fn dropped_notice(dropped: &TodoList, action: &str, reason: Option<&str>) -> Option<String> {
    let open: Vec<String> = dropped
        .model_rows()
        .iter()
        .filter(|row| row.item.is_open())
        .map(|row| format!("{}. {}", row.item.id, row.item.desc))
        .collect();
    if open.is_empty() {
        return None;
    }
    let named = open.len().min(NAMED_DROPPED_TODOS);
    let mut text = format!(
        "Todo list {action} with {} incomplete: {}",
        open.len(),
        open[..named].join(", ")
    );
    if open.len() > named {
        text.push_str(&format!(", and {} more", open.len() - named));
    }
    if let Some(reason) = reason {
        text.push_str(&format!(". Reason: {reason}"));
    }
    Some(text)
}

fn notify(ctx: &RequestContext, text: String) {
    emit_notice(
        ctx.ui.as_ref(),
        NoticeKind::ToolWarning,
        text,
        Origin::from(ctx),
    );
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
        let mut ctx = RequestContext::new(Arc::new(app_state), WorkingMode::Cmd);
        ctx.ui = Arc::new(crate::turn::SilentSink);
        ctx
    }

    fn todo_updates(recording: &crate::events::RecordingSink) -> Vec<Vec<TodoItem>> {
        recording
            .drain()
            .into_iter()
            .filter_map(|event| match event {
                Event::TodoUpdated { list } => Some(list.todos),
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
                ..TodoItem::default()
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

        handle_todo_tool(&mut ctx, "todo__add", &json!({"task": "open parent"})).unwrap();
        handle_todo_tool(
            &mut ctx,
            "todo__add",
            &json!({"task": "open child", "parent": 2}),
        )
        .unwrap();
        todo_updates(&recording);

        let open_parent = handle_todo_tool(&mut ctx, "todo__done", &json!({"id": 2})).unwrap();
        assert!(open_parent.get("error").is_some(), "{open_parent}");
        handle_todo_tool(&mut ctx, "todo__done", &json!({"id": 99})).unwrap();
        handle_todo_tool(&mut ctx, "todo__add", &json!({"task": ""})).unwrap();
        handle_todo_tool(&mut ctx, "todo__add", &json!({"task": "x", "parent": 99})).unwrap();
        handle_todo_tool(
            &mut ctx,
            "todo__add",
            &json!({"task": "x", "parent": "one"}),
        )
        .unwrap();
        handle_todo_tool(&mut ctx, "todo__remove", &json!({"reason": "r"})).unwrap();
        handle_todo_tool(&mut ctx, "todo__remove", &json!({"id": 1})).unwrap();
        handle_todo_tool(&mut ctx, "todo__remove", &json!({"id": 1, "reason": "r"})).unwrap();
        handle_todo_tool(&mut ctx, "todo__remove", &json!({"id": 99, "reason": "r"})).unwrap();
        handle_todo_tool(&mut ctx, "todo__clear", &json!({})).unwrap();
        handle_todo_tool(&mut ctx, "todo__clear", &json!({"reason": " "})).unwrap();
        assert!(bearing(&todo_updates(&recording), PROBE).is_empty());

        handle_todo_tool(&mut ctx, "todo__add", &json!({"task": "second"})).unwrap();
        handle_todo_tool(&mut ctx, "todo__clear", &json!({"reason": "done with it"})).unwrap();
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

    fn call(ctx: &mut RequestContext, name: &str, args: Value) -> Value {
        handle_todo_tool(ctx, name, &args).unwrap()
    }

    fn tool_warnings(recording: &crate::events::RecordingSink, probe: &str) -> Vec<String> {
        recording
            .drain()
            .into_iter()
            .filter_map(|event| match event {
                Event::Notice {
                    kind: NoticeKind::ToolWarning,
                    text,
                    ..
                } if text.contains(probe) => Some(text),
                _ => None,
            })
            .collect()
    }

    #[test]
    #[serial]
    fn add_with_a_parent_creates_a_child_and_a_bad_parent_publishes_nothing() {
        const PROBE: &str = "todo-parent-probe-x7x";
        let mut ctx = auto_continue_ctx();
        call(&mut ctx, "todo__init", json!({"goal": "g"}));
        call(&mut ctx, "todo__add", json!({"task": PROBE}));

        assert_eq!(
            call(&mut ctx, "todo__add", json!({"task": "child", "parent": 1}))["id"],
            2
        );
        assert_eq!(
            call(
                &mut ctx,
                "todo__add",
                json!({"task": "grandchild", "parent": "2"})
            )["id"],
            3
        );
        let parents: Vec<Option<usize>> =
            ctx.todo().list().todos.iter().map(|t| t.parent).collect();
        assert_eq!(parents, vec![None, Some(1), Some(2)]);

        assert_eq!(
            call(
                &mut ctx,
                "todo__add",
                json!({"task": "top", "parent": null})
            )["id"],
            4
        );
        assert_eq!(ctx.todo().list().todos[3].parent, None);

        let recording = crate::events::RecordingSink::install();
        let missing = call(&mut ctx, "todo__add", json!({"task": "x", "parent": 99}));
        assert_eq!(missing["error"], "Parent todo 99 not found");
        let non_numeric = call(&mut ctx, "todo__add", json!({"task": "x", "parent": "one"}));
        assert_eq!(
            non_numeric["error"],
            "parent must be the id of an open todo"
        );

        assert!(bearing(&todo_updates(&recording), PROBE).is_empty());
        assert_eq!(ctx.todo().list().todos.len(), 4);
    }

    #[test]
    fn done_on_a_parent_names_every_open_descendant() {
        let mut ctx = auto_continue_ctx();
        call(&mut ctx, "todo__add", json!({"task": "parent"}));
        call(&mut ctx, "todo__add", json!({"task": "child", "parent": 1}));
        call(
            &mut ctx,
            "todo__add",
            json!({"task": "grandchild", "parent": 2}),
        );
        call(
            &mut ctx,
            "todo__add",
            json!({"task": "second child", "parent": 1}),
        );

        let result = call(&mut ctx, "todo__done", json!({"id": 1}));

        let error = result["error"].as_str().unwrap();
        assert!(error.contains("open sub-todos: 2, 3, 4."), "{error}");
        assert!(ctx.todo().list().todos.iter().all(|t| !t.done));
    }

    #[test]
    #[serial]
    fn remove_returns_the_subtree_publishes_once_and_list_drops_it() {
        const PROBE: &str = "todo-remove-probe-x7x";
        let mut ctx = auto_continue_ctx();
        call(&mut ctx, "todo__init", json!({"goal": "g"}));
        call(&mut ctx, "todo__add", json!({"task": PROBE}));
        call(
            &mut ctx,
            "todo__add",
            json!({"task": "child-x7x", "parent": 1}),
        );
        call(&mut ctx, "todo__add", json!({"task": "kept-x7x"}));
        let recording = crate::events::RecordingSink::install();

        let result = call(
            &mut ctx,
            "todo__remove",
            json!({"id": 1, "reason": "plan changed"}),
        );

        assert_eq!(
            result,
            json!({
                "status": "ok",
                "removed": [1, 2],
                "message": "Removed todo 1 and 1 sub-todos",
            })
        );
        assert_eq!(bearing(&todo_updates(&recording), PROBE).len(), 1);

        let list = call(&mut ctx, "todo__list", json!({}));
        let text = list["list"].as_str().unwrap();
        assert!(!text.contains(PROBE), "{text}");
        assert!(!text.contains("child-x7x"), "{text}");
        assert!(text.contains("3. kept-x7x"), "{text}");
        assert!(text.contains("Progress: 0/1 completed"), "{text}");
    }

    #[test]
    fn remove_rejects_a_bad_id_a_blank_reason_and_done_or_removed_items() {
        let mut ctx = auto_continue_ctx();
        call(&mut ctx, "todo__add", json!({"task": "a"}));
        call(&mut ctx, "todo__add", json!({"task": "b"}));

        for args in [json!({"reason": "r"}), json!({"id": "one", "reason": "r"})] {
            let result = call(&mut ctx, "todo__remove", args);
            assert_eq!(result["error"], "id is required and must be a number");
        }
        for args in [
            json!({"id": 1}),
            json!({"id": 1, "reason": ""}),
            json!({"id": 1, "reason": "  "}),
        ] {
            let result = call(&mut ctx, "todo__remove", args);
            assert_eq!(result["error"], "reason is required");
        }
        assert!(ctx.todo().list().todos.iter().all(|t| t.removed.is_none()));

        call(&mut ctx, "todo__done", json!({"id": 1}));
        let done = call(&mut ctx, "todo__remove", json!({"id": 1, "reason": "r"}));
        assert_eq!(done["error"], "Todo 1 is done and cannot be removed");

        let last = call(&mut ctx, "todo__remove", json!({"id": "2", "reason": "r"}));
        assert_eq!(last["message"], "Removed todo 2");
        assert_eq!(
            last["warning"],
            "No incomplete todos remain, so auto-continue will stop. If the goal is not met, \
             add the remaining work with todo__add."
        );

        let again = call(&mut ctx, "todo__remove", json!({"id": 2, "reason": "r"}));
        assert_eq!(again["error"], "Todo 2 was removed");
    }

    #[test]
    fn remove_with_incomplete_items_left_has_no_warning() {
        let mut ctx = auto_continue_ctx();
        call(&mut ctx, "todo__add", json!({"task": "a"}));
        call(&mut ctx, "todo__add", json!({"task": "b"}));

        let result = call(&mut ctx, "todo__remove", json!({"id": 1, "reason": "r"}));

        assert_eq!(result["status"], "ok");
        assert!(result.get("warning").is_none(), "{result}");
    }

    #[test]
    fn list_shows_the_goal_of_a_list_with_no_items() {
        let mut ctx = auto_continue_ctx();
        call(&mut ctx, "todo__init", json!({"goal": "G"}));

        let result = call(&mut ctx, "todo__list", json!({}));

        assert_eq!(result["status"], "ok");
        assert!(
            result["list"].as_str().unwrap().contains("Goal: G"),
            "{result}"
        );
    }

    #[test]
    #[serial]
    fn clear_without_a_reason_changes_nothing_and_publishes_nothing() {
        const PROBE: &str = "todo-clear-probe-x7x";
        let mut ctx = auto_continue_ctx();
        call(&mut ctx, "todo__init", json!({"goal": "g"}));
        call(&mut ctx, "todo__add", json!({"task": PROBE}));
        ctx.edit_todos(|t| t.pause("waiting"));
        ctx.edit_todos(|t| t.set_continues(2));
        let before = ctx.todo().list().clone();
        let recording = crate::events::RecordingSink::install();

        for args in [json!({}), json!({"reason": ""}), json!({"reason": "   "})] {
            let result = call(&mut ctx, "todo__clear", args);
            assert_eq!(result["error"], "reason is required");
        }

        assert_eq!(*ctx.todo().list(), before);
        assert_eq!(ctx.todo().paused(), Some("waiting"));
        assert_eq!(ctx.todo().continues(), 2);
        assert!(bearing(&todo_updates(&recording), PROBE).is_empty());

        let result = call(&mut ctx, "todo__clear", json!({"reason": "user canceled"}));
        assert_eq!(result["status"], "ok");
        assert!(ctx.todo().list().is_default());
        assert_eq!(ctx.todo().paused(), None);
        assert_eq!(ctx.todo().continues(), 0);
    }

    #[test]
    #[serial]
    fn remove_publishes_one_tool_warning_naming_the_reason() {
        let mut ctx = auto_continue_ctx();
        call(&mut ctx, "todo__add", json!({"task": "a"}));
        call(&mut ctx, "todo__add", json!({"task": "b", "parent": 1}));
        let recording = crate::events::RecordingSink::install();

        call(
            &mut ctx,
            "todo__remove",
            json!({"id": 1, "reason": "probe-remove-x7x"}),
        );

        assert_eq!(
            tool_warnings(&recording, "probe-remove-x7x"),
            vec!["Removed todo 1 (+1 sub-todos): probe-remove-x7x".to_string()]
        );
    }

    #[test]
    #[serial]
    fn removing_a_leaf_names_no_sub_todos_in_the_warning() {
        let mut ctx = auto_continue_ctx();
        call(&mut ctx, "todo__add", json!({"task": "a"}));
        let recording = crate::events::RecordingSink::install();

        call(
            &mut ctx,
            "todo__remove",
            json!({"id": 1, "reason": "probe-leaf-x7x"}),
        );

        assert_eq!(
            tool_warnings(&recording, "probe-leaf-x7x"),
            vec!["Removed todo 1: probe-leaf-x7x".to_string()]
        );
    }

    fn ctx_with_items(prefix: &str, count: usize) -> RequestContext {
        let mut ctx = auto_continue_ctx();
        call(&mut ctx, "todo__init", json!({"goal": "g"}));
        for n in 1..=count {
            call(
                &mut ctx,
                "todo__add",
                json!({"task": format!("{prefix}{n}")}),
            );
        }
        ctx
    }

    #[test]
    #[serial]
    fn clear_names_every_incomplete_item_and_the_reason() {
        let mut ctx = ctx_with_items("clear3-x7x-", 3);
        let recording = crate::events::RecordingSink::install();

        call(&mut ctx, "todo__clear", json!({"reason": "user canceled"}));

        assert_eq!(
            tool_warnings(&recording, "clear3-x7x-"),
            vec![
                "Todo list cleared with 3 incomplete: 1. clear3-x7x-1, 2. clear3-x7x-2, \
                 3. clear3-x7x-3. Reason: user canceled"
                    .to_string()
            ]
        );
    }

    #[test]
    #[serial]
    fn clear_names_five_incomplete_items_then_counts_the_rest() {
        let mut ctx = ctx_with_items("clear7-x7x-", 7);
        let recording = crate::events::RecordingSink::install();

        call(&mut ctx, "todo__clear", json!({"reason": "r"}));

        assert_eq!(
            tool_warnings(&recording, "clear7-x7x-"),
            vec![
                "Todo list cleared with 7 incomplete: 1. clear7-x7x-1, 2. clear7-x7x-2, \
                 3. clear7-x7x-3, 4. clear7-x7x-4, 5. clear7-x7x-5, and 2 more. Reason: r"
                    .to_string()
            ]
        );
    }

    #[test]
    #[serial]
    fn init_over_incomplete_items_publishes_the_replaced_notice() {
        let mut ctx = ctx_with_items("init-x7x-", 2);
        call(&mut ctx, "todo__done", json!({"id": 1}));
        let recording = crate::events::RecordingSink::install();

        call(&mut ctx, "todo__init", json!({"goal": "new"}));

        assert_eq!(
            tool_warnings(&recording, "init-x7x-"),
            vec!["Todo list replaced with 1 incomplete: 2. init-x7x-2".to_string()]
        );
    }

    #[test]
    #[serial]
    fn dropping_a_list_without_incomplete_items_publishes_no_notice() {
        let mut ctx = ctx_with_items("quiet-x7x-", 2);
        call(&mut ctx, "todo__done", json!({"id": 1}));
        call(&mut ctx, "todo__remove", json!({"id": 2, "reason": "r"}));
        let recording = crate::events::RecordingSink::install();

        call(&mut ctx, "todo__init", json!({"goal": "new"}));
        call(&mut ctx, "todo__add", json!({"task": "quiet-x7x-3"}));
        call(&mut ctx, "todo__done", json!({"id": 1}));
        call(&mut ctx, "todo__clear", json!({"reason": "r"}));

        assert!(tool_warnings(&recording, "Todo list").is_empty());
    }

    #[test]
    #[serial]
    fn the_users_clear_todo_path_publishes_no_notice() {
        let mut ctx = ctx_with_items("user-clear-x7x-", 2);
        let recording = crate::events::RecordingSink::install();

        ctx.edit_todos(TodoState::clear);

        assert!(tool_warnings(&recording, "user-clear-x7x-").is_empty());
        assert!(ctx.todo().list().is_default());
    }

    #[test]
    fn a_graph_llm_node_is_not_offered_todo_remove() {
        use crate::config::{AgentConfig, Role, RoleLike};

        let mut ctx = auto_continue_ctx();
        ctx.agent = Some(Agent::test_new(AgentConfig {
            auto_continue: true,
            ..AgentConfig::default()
        }));
        ctx.tool_scope.functions.append_todo_functions();
        ctx.tool_scope.functions.append_user_interaction_functions();
        let mut role = Role::new("r", "p");
        role.set_enabled_tools(Some(vec![
            "todo__remove".to_string(),
            "user__select".to_string(),
        ]));

        ctx.in_graph_llm_node = true;
        let fns = ctx.select_functions(&role).unwrap();
        let names: Vec<&str> = fns.iter().map(|f| f.name.as_str()).collect();
        assert!(!names.contains(&"todo__remove"), "{names:?}");
        assert!(names.contains(&"user__select"), "{names:?}");

        ctx.in_graph_llm_node = false;
        let fns = ctx.select_functions(&role).unwrap();
        let names: Vec<&str> = fns.iter().map(|f| f.name.as_str()).collect();
        assert!(names.contains(&"todo__remove"), "{names:?}");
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

    fn all_allowed() -> TodoFacts {
        TodoFacts {
            builtin_agent: false,
            function_calling: true,
            auto_continue: true,
            inject_instructions: true,
            in_graph_llm_node: false,
            subagent: false,
            session: true,
        }
    }

    #[test]
    fn from_facts_applies_each_denial_in_precedence_order() {
        use TodoDenied::*;
        type Outcome = Result<(), TodoDenied>;

        let cases: Vec<(&str, TodoFacts, Outcome, Outcome)> = vec![
            ("all allowed", all_allowed(), Ok(()), Ok(())),
            (
                "built-in agent beats function calling off",
                TodoFacts {
                    builtin_agent: true,
                    function_calling: false,
                    in_graph_llm_node: true,
                    auto_continue: false,
                    ..all_allowed()
                },
                Err(BuiltinAgent),
                Err(BuiltinAgent),
            ),
            (
                "function calling off beats graph node",
                TodoFacts {
                    function_calling: false,
                    in_graph_llm_node: true,
                    auto_continue: false,
                    ..all_allowed()
                },
                Err(FunctionCallingOff),
                Err(FunctionCallingOff),
            ),
            (
                "graph node beats auto_continue off",
                TodoFacts {
                    in_graph_llm_node: true,
                    auto_continue: false,
                    subagent: true,
                    ..all_allowed()
                },
                Err(GraphLlmNode),
                Err(GraphLlmNode),
            ),
            (
                "auto_continue off",
                TodoFacts {
                    auto_continue: false,
                    subagent: true,
                    session: false,
                    ..all_allowed()
                },
                Err(AutoContinueOff),
                Err(AutoContinueOff),
            ),
            (
                "subagent beats no session",
                TodoFacts {
                    subagent: true,
                    session: false,
                    ..all_allowed()
                },
                Ok(()),
                Err(Subagent),
            ),
            (
                "no session",
                TodoFacts {
                    session: false,
                    ..all_allowed()
                },
                Ok(()),
                Err(NoSession),
            ),
        ];

        for (label, facts, tools, pause) in cases {
            let access = TodoAccess::from_facts(facts);
            assert_eq!(access.tools, tools, "{label}: tools");
            assert_eq!(access.pause, pause, "{label}: pause");
            assert_eq!(access.instructions, tools.is_ok(), "{label}: instructions");
            assert_eq!(access.check_call("init"), tools, "{label}: init call");
            assert_eq!(access.check_call("pause"), pause, "{label}: pause call");
            assert_eq!(access.offers("todo__init"), tools.is_ok(), "{label}");
            assert_eq!(access.offers("todo__pause"), pause.is_ok(), "{label}");
            assert!(access.offers("user__select"), "{label}");
        }
    }

    #[test]
    fn from_facts_withholds_instructions_when_injection_is_off() {
        let access = TodoAccess::from_facts(TodoFacts {
            inject_instructions: false,
            ..all_allowed()
        });
        assert_eq!(access.tools, Ok(()));
        assert!(!access.instructions);
    }
}
