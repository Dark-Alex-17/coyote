//! Real-process checks of the todo tools a scripted model calls: a sub-todo
//! under an open todo, a removal and the notice the user sees for it, and a
//! `todo__clear` without a reason being turned away. The binary runs on a
//! pseudo-terminal through the shared harness in `common`, so the file is
//! unix-only.
#![cfg(unix)]

mod common;

use std::time::Duration;

use common::fake_llm::{FakeLlm, Reply};
use common::tui_harness::*;

fn tool_call(name: &str, arguments: &str) -> Reply {
    Reply::ToolCall {
        name: name.to_string(),
        arguments: arguments.to_string(),
    }
}

/// The tool results the model got back in the last request, squeezed.
fn tool_results(fake: &FakeLlm) -> Vec<String> {
    let bodies = fake.bodies();
    let last = bodies.last().expect("the model was asked at least once");
    messages(last)
        .into_iter()
        .filter(|(role, ..)| role == "tool")
        .map(|(_, text, ..)| squeezed(&text))
        .collect()
}

#[test]
fn sub_todo_add_remove_notice_and_clear_without_a_reason() {
    let dir = fresh_config_dir("sub-todos");
    let _guard = TempDirGuard(dir.clone());
    let fake = FakeLlm::start(vec![
        tool_call("todo__init", r#"{"goal": "ship sub todos q8z"}"#),
        tool_call("todo__add", r#"{"task": "a"}"#),
        tool_call("todo__add", r#"{"task": "b", "parent": 1}"#),
        tool_call("todo__remove", r#"{"id": 1, "reason": "plan changed q8z"}"#),
        tool_call("todo__clear", "{}"),
        Reply::Text("sub todos checked q8z".to_string()),
    ]);
    write_fake_llm_config_with(&dir, &fake, "auto_continue: true\nmax_auto_continues: 0\n");
    let mut pty = spawn_tui(&dir, &[]);
    pty.wait_for("no session", PTY_DEADLINE).unwrap();
    pty.read_for(Duration::from_millis(300));

    pty.send(b"plan the sub todos\r").unwrap();
    wait_for_squeezed_after(
        &mut pty,
        "Removed todo 1 (+1 sub-todos): plan changed q8z",
        0,
        "the notice for the removal",
    );
    wait_for_squeezed_after(
        &mut pty,
        "sub todos checked q8z",
        0,
        "the reply after the todo calls",
    );

    let results = tool_results(&fake);
    assert_eq!(results.len(), 5, "{results:?}");
    assert!(results[2].contains(r#""id":2"#), "{results:?}");
    assert!(results[3].contains(r#""removed":[1,2]"#), "{results:?}");
    assert!(results[4].contains("reasonisrequired"), "{results:?}");

    pty.read_for(HOTKEY_GAP);
    pty.send(CTRL_D).unwrap();
    let transcript = pty.wait_for("tty-probe-done", PTY_DEADLINE).unwrap();
    assert_eq!(exit_code(&transcript), 0, "{transcript}");
    assert_tty_restored(&transcript);
}
