use super::{FunctionDeclaration, JsonSchema};
use crate::config::todo_state::TodoState;
use crate::config::{Agent, RequestContext};

use anyhow::{Result, bail};
use indexmap::IndexMap;
use serde_json::{Value, json};

pub const TODO_FUNCTION_PREFIX: &str = "todo__";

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

    if let Err(denied) = TodoAccess::of(ctx).check_call(action) {
        return denied.into_response();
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
            match ctx.edit_todos(|t| t.add(task, None)) {
                Ok(id) => Ok(json!({"status": "ok", "id": id})),
                Err(e) => Ok(json!({"error": e.to_string()})),
            }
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
                Some(id) => match ctx.edit_todos(|t| t.mark_done(id)) {
                    Ok(()) => {
                        Ok(json!({"status": "ok", "message": format!("Marked todo {id} as done")}))
                    }
                    Err(e) => Ok(json!({"error": e.to_string()})),
                },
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
