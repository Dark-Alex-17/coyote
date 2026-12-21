//! Real-process checks of the todo tools a scripted model calls: a sub-todo
//! under an open todo, a removal and the notice the user sees for it, and a
//! `todo__clear` without a reason being turned away. The binary runs on a
//! pseudo-terminal through the shared harness in `common`, so the file is
//! unix-only.
#![cfg(unix)]

mod common;

use std::time::Duration;

use common::fake_llm::{FakeLlm, Reply};
use common::pty::Pty;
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

/// Spawns the TUI on a wide pty (so a notice stays on one row), sends one
/// prompt, waits for `final_text`, and returns the pty and every tool result.
fn run_script(
    scenario: &str,
    script: Vec<Reply>,
    final_text: &str,
) -> (Pty, FakeLlm, TempDirGuard) {
    let dir = fresh_config_dir(scenario);
    let guard = TempDirGuard(dir.clone());
    let mut script = script;
    script.push(Reply::Text(final_text.to_string()));
    let fake = FakeLlm::start(script);
    write_fake_llm_config_with(&dir, &fake, "auto_continue: true\nmax_auto_continues: 0\n");
    let mut pty = spawn_tui(&dir, &[]);
    pty.wait_for("no session", PTY_DEADLINE).unwrap();
    let (rows, _) = pty.size().unwrap();
    repaint(&mut pty, rows, 220);
    pty.read_for(Duration::from_millis(300));
    pty.send(b"go\r").unwrap();
    (pty, fake, guard)
}

fn finish(mut pty: Pty) {
    pty.read_for(HOTKEY_GAP);
    pty.send(CTRL_D).unwrap();
    let transcript = pty.wait_for("tty-probe-done", PTY_DEADLINE).unwrap();
    assert_eq!(exit_code(&transcript), 0, "{transcript}");
    assert_tty_restored(&transcript);
}

/// `clear` with a reason names the open items and ends with
/// ". Reason: <reason>"; at most 5 are named, then
/// ", and N more"; `init` over a list with open items emits the `replaced`
/// notice; a whitespace reason is rejected before any edit.
#[test]
fn clear_and_init_notices_name_the_open_items_and_a_blank_reason_is_rejected() {
    let mut script = vec![tool_call("todo__init", r#"{"goal": "g1"}"#)];
    for task in ["ta", "tb", "tc"] {
        script.push(tool_call("todo__add", &format!(r#"{{"task": "{task}"}}"#)));
    }
    script.push(tool_call("todo__clear", r#"{"reason": "   "}"#));
    script.push(tool_call("todo__list", "{}"));
    script.push(tool_call("todo__clear", r#"{"reason": "dropped k7w"}"#));
    script.push(tool_call("todo__init", r#"{"goal": "g2"}"#));
    for task in ["u1", "u2", "u3", "u4", "u5", "u6", "u7"] {
        script.push(tool_call("todo__add", &format!(r#"{{"task": "{task}"}}"#)));
    }
    script.push(tool_call("todo__clear", r#"{"reason": "seven m3p"}"#));
    script.push(tool_call("todo__init", r#"{"goal": "g3"}"#));
    script.push(tool_call("todo__add", r#"{"task": "solo"}"#));
    script.push(tool_call("todo__init", r#"{"goal": "g4"}"#));
    let (mut pty, fake, _guard) = run_script("sub-todos-notices", script, "notices checked q8z");

    wait_for_squeezed_after(
        &mut pty,
        "Todo list cleared with 3 incomplete: 1. ta, 2. tb, 3. tc. Reason: dropped k7w",
        0,
        "the clear notice naming all three open items",
    );
    wait_for_squeezed_after(
        &mut pty,
        "Todo list cleared with 7 incomplete: 1. u1, 2. u2, 3. u3, 4. u4, 5. u5, and 2 more. Reason: seven m3p",
        0,
        "the clear notice capped at five names",
    );
    wait_for_squeezed_after(
        &mut pty,
        "Todo list replaced with 1 incomplete: 1. solo",
        0,
        "the init-over-open-items notice",
    );
    wait_for_squeezed_after(&mut pty, "notices checked q8z", 0, "the final reply");

    let results = tool_results(&fake);
    assert_eq!(results.len(), 19, "{results:?}");
    // The blank-reason clear is rejected and the list is untouched.
    assert!(results[4].contains("reasonisrequired"), "{results:?}");
    assert!(results[5].contains("g1"), "{results:?}");
    for task in ["ta", "tb", "tc"] {
        assert!(
            results[5].contains(task),
            "list after a rejected clear: {results:?}"
        );
    }
    // The inits over an empty or cleared list emit no notice.
    let screen = squeezed(&stripped(pty.raw()));
    assert!(!screen.contains("Todolistreplacedwith0"), "{screen}");
    assert!(!screen.contains("Todolistclearedwith0"), "{screen}");
    finish(pty);
}

/// `todo__list` returns `{"status":"ok","list": ...}` with the goal
/// even when there are no items; `parent` accepts a numeric string; a bad
/// parent is an error; `done` on a todo with an open sub-todo is refused;
/// `remove` rejects a non-numeric id, a blank reason, a done item and an
/// already removed item; removing the last open item carries the warning.
#[test]
fn list_text_parent_forms_and_every_rejected_remove() {
    let script = vec![
        tool_call("todo__init", r#"{"goal": "goal g5v"}"#),
        tool_call("todo__list", "{}"),
        tool_call("todo__add", r#"{"task": "parentp"}"#),
        tool_call("todo__add", r#"{"task": "childc", "parent": "1"}"#),
        tool_call("todo__add", r#"{"task": "bad", "parent": "abc"}"#),
        tool_call("todo__add", r#"{"task": "orphan", "parent": 99}"#),
        tool_call("todo__done", r#"{"id": 1}"#),
        tool_call("todo__remove", r#"{"id": "x", "reason": "r"}"#),
        tool_call("todo__remove", r#"{"reason": "r"}"#),
        tool_call("todo__remove", r#"{"id": 2, "reason": "  "}"#),
        tool_call("todo__done", r#"{"id": 2}"#),
        tool_call("todo__remove", r#"{"id": 2, "reason": "r"}"#),
        tool_call("todo__add", r#"{"task": "extraq"}"#),
        tool_call("todo__remove", r#"{"id": 3, "reason": "leaf gone w4t"}"#),
        tool_call("todo__remove", r#"{"id": 3, "reason": "again"}"#),
        tool_call("todo__list", "{}"),
        tool_call("todo__done", r#"{"id": 1}"#),
        tool_call("todo__add", r#"{"task": "lastz"}"#),
        tool_call("todo__remove", r#"{"id": 4, "reason": "last one"}"#),
    ];
    let (mut pty, fake, _guard) =
        run_script("sub-todos-rejections", script, "rejections checked q8z");
    wait_for_squeezed_after(
        &mut pty,
        "Removed todo 3: leaf gone w4t",
        0,
        "the leaf removal notice",
    );
    wait_for_squeezed_after(&mut pty, "rejections checked q8z", 0, "the final reply");

    let r = tool_results(&fake);
    assert_eq!(r.len(), 19, "{r:?}");
    // todo__list on an item-less list still shows the goal.
    assert!(
        r[1].contains(r#""status":"ok""#) && r[1].contains(r#""list":"#),
        "{r:?}"
    );
    assert!(r[1].contains("Goal:goalg5v"), "{r:?}");
    // parent as a numeric string makes a child.
    assert!(
        r[3].contains(r#""id":2"#) && !r[3].contains("error"),
        "{r:?}"
    );
    // Non-numeric and unknown parents are errors.
    assert!(r[4].contains("error"), "{r:?}");
    assert!(r[5].contains("error"), "{r:?}");
    // done on a parent with an open child names the child.
    assert!(r[6].contains("Todo1hasopensub-todos:2."), "{r:?}");
    // remove id errors.
    assert!(r[7].contains("idisrequiredandmustbeanumber"), "{r:?}");
    assert!(r[8].contains("idisrequiredandmustbeanumber"), "{r:?}");
    // blank reason.
    assert!(r[9].contains("reasonisrequired"), "{r:?}");
    // done child, then removing it is refused.
    assert!(!r[10].contains("error"), "{r:?}");
    assert!(r[11].contains("error"), "{r:?}");
    // leaf remove ok, a second remove of it is refused.
    assert!(r[13].contains(r#""removed":[3]"#), "{r:?}");
    assert!(
        !r[13].contains("warning"),
        "an open item (1) remains: {r:?}"
    );
    assert!(r[14].contains("error"), "{r:?}");
    // The list no longer shows the removed item, and progress excludes it.
    assert!(!r[15].contains("extraq"), "{r:?}");
    assert!(
        r[15].contains("parentp") && r[15].contains("childc"),
        "{r:?}"
    );
    assert!(
        r[15].contains("1/2"),
        "progress over the two live items: {r:?}"
    );
    // parent done now that its child is done.
    assert!(!r[16].contains("error"), "{r:?}");
    // Removing the last open item warns that auto-continue stops.
    assert!(r[18].contains(r#""removed":[4]"#), "{r:?}");
    assert!(
        r[18].contains("Noincompletetodosremain,soauto-continuewillstop"),
        "{r:?}"
    );
    finish(pty);
}

/// The tool declarations the model is offered: `todo__remove` takes a
/// required `id` and `reason`, `todo__clear` a required `reason`, and
/// `todo__add` an optional `parent`.
#[test]
fn the_model_is_offered_remove_and_the_new_arguments() {
    let (mut pty, fake, _guard) = run_script("sub-todos-decls", vec![], "declarations checked q8z");
    wait_for_squeezed_after(&mut pty, "declarations checked q8z", 0, "the reply");
    let bodies = fake.bodies();
    let body: serde_json::Value = serde_json::from_str(&bodies[0]).expect("a JSON body");
    let tools = body["tools"].as_array().expect("a tools array");
    let decl = |name: &str| -> serde_json::Value {
        tools
            .iter()
            .map(|t| t["function"].clone())
            .find(|f| f["name"] == name)
            .unwrap_or_else(|| panic!("{name} is offered: {body}"))
    };
    let required = |f: &serde_json::Value| -> Vec<String> {
        f["parameters"]["required"]
            .as_array()
            .map(|r| {
                r.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default()
    };
    let remove = decl("todo__remove");
    let mut req = required(&remove);
    req.sort();
    assert_eq!(req, ["id", "reason"], "{remove}");
    let clear = decl("todo__clear");
    assert!(required(&clear).contains(&"reason".to_string()), "{clear}");
    let add = decl("todo__add");
    assert!(
        add["parameters"]["properties"]["parent"].is_object(),
        "{add}"
    );
    assert!(!required(&add).contains(&"parent".to_string()), "{add}");
    finish(pty);
}

/// `done` on a todo names every open descendant in tree order; nesting stops
/// at 5 levels; nothing can be added under a done or removed parent;
/// removing a parent takes its done child with it; the remove message
/// counts the sub-todos.
#[test]
fn deep_trees_done_refusal_depth_limit_and_removed_parents() {
    let script = vec![
        tool_call("todo__init", r#"{"goal": "deep d2k"}"#),
        tool_call("todo__add", r#"{"task": "l1"}"#), // 1
        tool_call("todo__add", r#"{"task": "l2", "parent": 1}"#), // 2
        tool_call("todo__add", r#"{"task": "l3", "parent": 2}"#), // 3
        tool_call("todo__add", r#"{"task": "l4", "parent": 3}"#), // 4
        tool_call("todo__add", r#"{"task": "l5", "parent": 4}"#), // 5
        tool_call("todo__add", r#"{"task": "l6", "parent": 5}"#), // rejected
        tool_call("todo__add", r#"{"task": "side", "parent": 1}"#), // 6
        tool_call("todo__done", r#"{"id": 1}"#),
        tool_call("todo__add", r#"{"task": "other"}"#), // 7
        tool_call("todo__add", r#"{"task": "kid", "parent": 7}"#), // 8
        tool_call("todo__done", r#"{"id": 8}"#),
        tool_call("todo__add", r#"{"task": "under done", "parent": 8}"#), // rejected
        tool_call("todo__remove", r#"{"id": 7, "reason": "gone p4r"}"#),
        tool_call("todo__add", r#"{"task": "under removed", "parent": 7}"#), // rejected
        tool_call("todo__done", r#"{"id": 7}"#),                             // rejected: removed
        tool_call("todo__list", "{}"),
    ];
    let (mut pty, fake, _guard) = run_script("sub-todos-deep", script, "deep checked q8z");
    wait_for_squeezed_after(
        &mut pty,
        "Removed todo 7 (+1 sub-todos): gone p4r",
        0,
        "the removal notice",
    );
    wait_for_squeezed_after(&mut pty, "deep checked q8z", 0, "the final reply");

    let r = tool_results(&fake);
    assert_eq!(r.len(), 17, "{r:?}");
    for i in 1..=5 {
        assert!(!r[i].contains("error"), "level {i} add: {r:?}");
    }
    assert!(
        r[6].contains("Todo5isatthedeepestlevel"),
        "a 6th level is refused: {r:?}"
    );
    assert!(r[7].contains(r#""id":6"#), "{r:?}");
    // Every open descendant, by id, in tree order: 2, 3, 4, 5, then 6.
    let done = &r[8];
    assert!(
        done.contains("Todo1hasopensub-todos:2,3,4,5,6."),
        "tree order: {done}"
    );
    assert!(
        r[12].contains("Todo8isdone;addsub-todosonlyunderanopentodo"),
        "add under a done parent: {r:?}"
    );
    assert!(r[13].contains(r#""removed":[7,8]"#), "{r:?}");
    assert!(
        r[13].contains("Removedtodo7and1sub-todos"),
        "remove message: {r:?}"
    );
    assert!(
        r[14].contains("Todo7wasremoved;addsub-todosonlyunderanopentodo"),
        "add under a removed parent: {r:?}"
    );
    assert!(
        r[15].contains(r#""error":"Todo7wasremoved""#),
        "done on a removed item: {r:?}"
    );
    assert!(!r[16].contains("other") && !r[16].contains("kid"), "{r:?}");
    assert!(r[16].contains("0/6"), "progress over six live items: {r:?}");
    finish(pty);
}

/// Repaints until every marker shows and returns that frame.
fn frame_showing(pty: &mut Pty, markers: &[&str], what: &str) -> String {
    let (rows, cols) = pty.size().unwrap();
    let at = repaint_showing(pty, rows, cols, markers);
    let frame = since(pty, at);
    let flat = squeezed(&frame);
    for marker in markers {
        assert!(
            flat.contains(&squeezed(marker)),
            "{what}: no {marker:?} in\n{frame}"
        );
    }
    frame
}

/// `.list todo` prints removed rows struck through with their reason, the
/// Alt+X pop-up shows them as `[-]` rows, and Enter on the removed parent
/// opens the box with the reason the model gave.
#[test]
fn list_todo_and_the_popup_show_removed_rows_with_their_reason() {
    let script = vec![
        tool_call("todo__init", r#"{"goal": "list removed q8z"}"#),
        tool_call("todo__add", r#"{"task": "a"}"#),
        tool_call("todo__add", r#"{"task": "b", "parent": 1}"#),
        tool_call("todo__remove", r#"{"id": 1, "reason": "plan changed q8z"}"#),
    ];
    let (mut pty, _fake, _guard) = run_script("sub-todos-list", script, "list checked q8z");
    wait_for_squeezed_after(&mut pty, "list checked q8z", 0, "the final reply");
    pty.read_for(HOTKEY_GAP);

    pty.send(b".list todo\r").unwrap();
    pty.read_for(Duration::from_millis(500));
    frame_showing(
        &mut pty,
        &[
            "**Goal:** list removed q8z",
            "Progress: 0/0 completed",
            "- ~~1. a~~ (removed: plan changed q8z)",
            "- ~~2. b~~ (removed with todo 1)",
        ],
        "the .list todo output",
    );

    pty.send(b"\x1bx").unwrap();
    pty.read_for(HOTKEY_GAP);
    frame_showing(
        &mut pty,
        &["\u{250c}Todo", "[-] a", "[-] b", "Enter why removed"],
        "the todo pop-up highlighting the removed parent",
    );

    pty.send(b"\r").unwrap();
    pty.read_for(HOTKEY_GAP);
    frame_showing(
        &mut pty,
        &["\u{250c}Removed\u{2500}", "\u{2502}plan changed q8z"],
        "the reason box for the removed parent",
    );

    pty.send(ESC).unwrap();
    pty.read_for(HOTKEY_GAP);
    pty.send(ESC).unwrap();
    finish(pty);
}

/// The screen rows a full repaint showing every marker leaves behind.
fn screen_showing(pty: &mut Pty, markers: &[&str]) -> Vec<String> {
    let (rows, cols) = pty.size().unwrap();
    let at = repaint_showing(pty, rows, cols, markers);
    screen_after(pty.raw(), at, rows, cols)
}

/// The one screen row that contains `needle`, trailing blanks trimmed.
fn row_with<'a>(screen: &'a [String], needle: &str) -> &'a str {
    let hits: Vec<&String> = screen.iter().filter(|r| r.contains(needle)).collect();
    assert!(
        !hits.is_empty(),
        "no row with {needle:?} in\n{}",
        screen.join("\n")
    );
    hits.last().unwrap().trim_end()
}

/// `.list todo` on a mixed tree: open and done rows keep their `[ ]`/`[x]`
/// marks, removed rows are struck through, every row is indented 2 spaces
/// per depth, a removed grandchild names the todo it went with, and the
/// progress counts only live items. `.info todo` hides the removed subtree.
/// In the pop-up, Enter on a removed descendant opens `Removed with todo N`.
#[test]
fn list_todo_renders_a_mixed_tree_with_indentation_and_info_hides_removed() {
    let script = vec![
        tool_call("todo__init", r#"{"goal": "mixed m5t"}"#),
        tool_call("todo__add", r#"{"task": "alpha"}"#), // 1
        tool_call("todo__add", r#"{"task": "beta", "parent": 1}"#), // 2
        tool_call("todo__done", r#"{"id": 2}"#),
        tool_call("todo__add", r#"{"task": "gamma"}"#), // 3
        tool_call("todo__add", r#"{"task": "delta", "parent": 3}"#), // 4
        tool_call("todo__add", r#"{"task": "eps", "parent": 4}"#), // 5
        tool_call("todo__remove", r#"{"id": 3, "reason": "dropped r9w"}"#),
    ];
    let (mut pty, _fake, _guard) = run_script("sub-todos-mixed", script, "mixed checked q8z");
    wait_for_squeezed_after(&mut pty, "mixed checked q8z", 0, "the final reply");
    pty.read_for(HOTKEY_GAP);

    pty.send(b".list todo\r").unwrap();
    pty.read_for(Duration::from_millis(500));
    let screen = screen_showing(
        &mut pty,
        &[
            "**Goal:** mixed m5t",
            "Progress: 1/2 completed",
            "- [ ] 1. alpha",
            "- [x] 2. beta",
            "- ~~3. gamma~~ (removed: dropped r9w)",
            "- ~~4. delta~~ (removed with todo 3)",
            "- ~~5. eps~~ (removed with todo 3)",
        ],
    );
    let indent = |needle: &str| {
        let row = row_with(&screen, needle);
        let at = row.find(needle).unwrap();
        let dash = row[..at].rfind("- ").unwrap_or(at);
        row[..dash].chars().rev().take_while(|c| *c == ' ').count()
    };
    let base = indent("1. alpha");
    assert_eq!(indent("3. gamma"), base, "{}", screen.join("\n"));
    assert_eq!(indent("2. beta"), base + 2, "{}", screen.join("\n"));
    assert_eq!(indent("4. delta"), base + 2, "{}", screen.join("\n"));
    assert_eq!(indent("5. eps"), base + 4, "{}", screen.join("\n"));

    pty.send(b".info todo\r").unwrap();
    pty.read_for(Duration::from_millis(500));
    let (rows, cols) = pty.size().unwrap();
    let at = repaint_showing(&mut pty, rows, cols, &["Goal: mixed m5t", "1/2"]);
    let info = squeezed(&since(&pty, at));
    // The .list output is still on screen above; .info's own block starts
    // at its goal line and must not name the removed items.
    let block = &info[info.rfind(&squeezed("Goal: mixed m5t")).unwrap()..];
    assert!(block.contains(&squeezed("1. alpha")), "{block}");
    assert!(block.contains(&squeezed("2. beta")), "{block}");
    assert!(
        !block.contains("gamma") && !block.contains("delta"),
        "{block}"
    );

    pty.send(b"\x1bx").unwrap();
    pty.read_for(HOTKEY_GAP);
    frame_showing(
        &mut pty,
        &[
            "\u{250c}Todo",
            "[ ] alpha",
            "[x] beta",
            "[-] gamma",
            "[-] delta",
        ],
        "the pop-up over the mixed tree",
    );
    // Three rows down from alpha is delta, which went with gamma's removal.
    for _ in 0..3 {
        pty.send(b"j").unwrap();
        pty.read_for(Duration::from_millis(150));
    }
    pty.send(b"\r").unwrap();
    pty.read_for(HOTKEY_GAP);
    frame_showing(
        &mut pty,
        &["Removed with todo 3", "dropped r9w"],
        "the reason box for a removed descendant",
    );
    pty.send(ESC).unwrap();
    pty.read_for(HOTKEY_GAP);
    pty.send(ESC).unwrap();
    finish(pty);
}

/// Cold start: `.list todo` before any todo exists prints the empty
/// message; `.list` with no argument names `todo` in its usage; with
/// auto-continue off, `.list todo` fails with the same text as `.info todo`.
#[test]
fn list_todo_empty_usage_and_auto_continue_off() {
    let dir = fresh_config_dir("sub-todos-list-empty");
    let _guard = TempDirGuard(dir.clone());
    let fake = FakeLlm::start(vec![Reply::Text("unused".to_string())]);
    write_fake_llm_config_with(&dir, &fake, "auto_continue: true\nmax_auto_continues: 0\n");
    let mut pty = spawn_tui(&dir, &[]);
    pty.wait_for("no session", PTY_DEADLINE).unwrap();
    let (rows, _) = pty.size().unwrap();
    repaint(&mut pty, rows, 220);
    pty.read_for(Duration::from_millis(300));

    pty.send(b".list todo\r").unwrap();
    wait_for_squeezed_after(
        &mut pty,
        "No todos in the running list.",
        0,
        "the empty list",
    );

    let from = pty.raw().len();
    pty.send(b".list\r").unwrap();
    pty.read_for(Duration::from_millis(500));
    let usage = wait_for_squeezed_after(&mut pty, "Usage", from, "the .list usage");
    let usage_line = usage
        .lines()
        .find(|l| l.contains("Usage"))
        .unwrap_or_default()
        .to_string();
    assert!(usage_line.contains("todo"), "{usage}");
    finish(pty);

    let dir = fresh_config_dir("sub-todos-list-off");
    let _guard = TempDirGuard(dir.clone());
    let fake = FakeLlm::start(vec![Reply::Text("unused".to_string())]);
    write_fake_llm_config_with(&dir, &fake, "auto_continue: false\n");
    let mut pty = spawn_tui(&dir, &[]);
    pty.wait_for("no session", PTY_DEADLINE).unwrap();
    let (rows, _) = pty.size().unwrap();
    repaint(&mut pty, rows, 220);
    pty.read_for(Duration::from_millis(300));

    let wanted = "Auto-continuation is disabled.";
    // Wait for the end of the message so the whole text is on screen.
    let end = "auto_continue true";
    let from = pty.raw().len();
    pty.send(b".info todo\r").unwrap();
    wait_for_squeezed_after(&mut pty, end, from, "the .info todo error");
    pty.read_for(Duration::from_millis(300));
    let info = since(&pty, from);
    let from = pty.raw().len();
    pty.send(b".list todo\r").unwrap();
    wait_for_squeezed_after(&mut pty, end, from, "the .list todo error");
    pty.read_for(Duration::from_millis(300));
    let list = since(&pty, from);
    let tail = |s: &str| {
        let flat = squeezed(s);
        let at = flat.rfind(&squeezed(wanted)).unwrap();
        let rest = &flat[at..];
        let stop = rest.find(&squeezed(end)).unwrap() + squeezed(end).len();
        rest[..stop].to_string()
    };
    assert_eq!(tail(&list), tail(&info), "\n.info:\n{info}\n.list:\n{list}");
    assert!(!squeezed(&list).contains("Notodos"), "{list}");
    finish(pty);
}
