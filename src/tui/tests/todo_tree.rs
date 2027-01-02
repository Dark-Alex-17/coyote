use super::*;
use crate::config::todo::{Removal, TodoItem};

fn todo(id: usize, desc: &str, parent: Option<usize>) -> TodoItem {
    TodoItem {
        id,
        desc: desc.to_string(),
        parent,
        ..Default::default()
    }
}

fn removed(item: TodoItem, removed_with: Option<usize>) -> TodoItem {
    TodoItem {
        done: true,
        removed: Some(Removal {
            reason: "the shared row builder replaces it, so there is nothing left to port"
                .to_string(),
            removed_with,
        }),
        ..item
    }
}

/// Three levels under the first todo, a removed todo with the sub-todo
/// it took with it, and a last open one.
fn tree() -> TodoList {
    todo_list(
        "ship the todo tree",
        vec![
            todo(1, "plan the tree", None),
            TodoItem {
                done: true,
                ..todo(2, "write the rows", Some(1))
            },
            todo(3, "indent each level", Some(2)),
            todo(4, "draw the fold arrows", Some(1)),
            removed(todo(5, "port the old renderer", None), None),
            removed(todo(6, "keep its wrap rule", Some(5)), Some(5)),
            todo(7, "snapshot it", None),
        ],
    )
}

fn harness_with_tree(width: u16, height: u16) -> Harness {
    let mut harness = Harness::standalone(width, height);
    harness.app.set_theme(Theme::fallback(true));
    exchange(&mut harness);
    harness.app.todo.set(tree());
    harness
}

fn press_times(harness: &mut Harness, code: KeyCode, times: usize) {
    for _ in 0..times {
        harness.press(code);
    }
}

/// The text of the screen row the pop-up's highlight is drawn on.
fn highlighted_row(harness: &Harness) -> String {
    let buffer = harness.terminal.backend().buffer();
    let row = |y: u16| -> String {
        (0..buffer.area.width)
            .map(|x| buffer[(x, y)].symbol())
            .collect()
    };
    (0..buffer.area.height)
        .find(|&y| {
            (0..buffer.area.width).any(|x| {
                let cell = &buffer[(x, y)];
                cell.symbol() == "[" && cell.modifier.contains(Modifier::REVERSED)
            })
        })
        .map(row)
        .unwrap_or_default()
}

#[test]
fn the_todo_tree_snapshots_in_the_panel_and_the_popup() {
    for (width, height) in [(80, 24), (40, 20)] {
        let mut harness = harness_with_tree(width, height);
        harness.app.handle_key(ctrl(KeyCode::Char('x')));
        let frame = harness.draw();
        insta::assert_snapshot!(format!("todo_tree_panel_{width}x{height}"), &frame);
        assert!(frame.contains("[-] port"), "{frame}");
        harness.app.handle_key(ctrl(KeyCode::Char('x')));

        harness.app.handle_key(alt(KeyCode::Char('x')));
        let frame = harness.draw();
        insta::assert_snapshot!(format!("todo_tree_popup_{width}x{height}"), &frame);
        assert!(frame.contains("[-] keep its wrap rule"), "{frame}");
        assert!(highlighted_row(&harness).contains("plan the tree"));
    }
}

/// h on the open first todo folds it: its sub-todos go and the count of
/// what it hides follows its text.
#[test]
fn the_todo_popup_with_a_folded_parent_snapshot() {
    let mut harness = harness_with_tree(80, 24);
    harness.app.handle_key(alt(KeyCode::Char('x')));
    harness.draw();
    harness.press(KeyCode::Char('h'));
    let frame = harness.draw();
    insta::assert_snapshot!("todo_tree_popup_folded_80x24", &frame);
    assert!(frame.contains("plan the tree (+3)"), "{frame}");
    assert!(!frame.contains("write the rows"), "{frame}");
}

/// Enter on a removed todo opens the box with its reason; j does not
/// move the highlight under it, and Esc closes only the box.
#[test]
fn the_reason_box_on_a_removed_todo() {
    let mut harness = harness_with_tree(80, 24);
    harness.app.handle_key(alt(KeyCode::Char('x')));
    harness.draw();
    press_times(&mut harness, KeyCode::Char('j'), 4);
    harness.draw();
    assert!(highlighted_row(&harness).contains("port the old renderer"));
    harness.press(KeyCode::Enter);
    let frame = harness.draw();
    insta::assert_snapshot!("todo_tree_reason_80x24", &frame);
    assert!(frame.contains("Removed"), "{frame}");
    assert!(!frame.contains("Removed with"), "{frame}");
    assert!(frame.contains("nothing left to port"), "{frame}");

    harness.press(KeyCode::Char('j'));
    harness.press(KeyCode::Esc);
    let frame = harness.draw();
    assert!(
        matches!(harness.app.overlay, Some(Overlay::Todo(_))),
        "Esc closed the pop-up"
    );
    assert!(!frame.contains("nothing left to port"), "{frame}");
    assert!(highlighted_row(&harness).contains("port the old renderer"));
}

/// The sub-todo a removal took with it names the todo it went with.
#[test]
fn the_reason_box_on_a_removed_descendant() {
    let mut harness = harness_with_tree(80, 24);
    harness.app.handle_key(alt(KeyCode::Char('x')));
    harness.draw();
    press_times(&mut harness, KeyCode::Char('j'), 5);
    harness.press(KeyCode::Enter);
    let frame = harness.draw();
    insta::assert_snapshot!("todo_tree_reason_descendant_80x24", &frame);
    assert!(frame.contains("Removed with todo 5"), "{frame}");
}

/// Enter on an open or a done todo opens nothing.
#[test]
fn enter_on_an_open_or_done_todo_opens_no_box() {
    let mut harness = harness_with_tree(80, 24);
    harness.app.handle_key(alt(KeyCode::Char('x')));
    let opened = harness.draw();
    harness.press(KeyCode::Enter);
    assert_eq!(harness.draw(), opened);
    harness.press(KeyCode::Char('j'));
    let done = harness.draw();
    harness.press(KeyCode::Enter);
    assert_eq!(harness.draw(), done);
}

/// At 40 columns the hint with a removed todo highlighted still fits
/// whole.
#[test]
fn the_narrow_todo_popup_on_a_removed_row_snapshot() {
    let mut harness = harness_with_tree(40, 20);
    harness.app.handle_key(alt(KeyCode::Char('x')));
    harness.draw();
    press_times(&mut harness, KeyCode::Char('j'), 4);
    let frame = harness.draw();
    insta::assert_snapshot!("todo_tree_popup_removed_40x20", &frame);
    assert!(frame.contains("Enter why removed  q/Esc close"), "{frame}");
}

/// An update that drops the highlighted todo moves the highlight to the
/// row now in its place when the next frame is drawn.
#[test]
fn an_update_dropping_the_highlighted_todo_moves_the_highlight() {
    let mut harness = Harness::standalone(80, 24);
    harness
        .app
        .handle_msg(UiMsg::TodoUpdated(todo_list("", numbered_todos(3))));
    harness.app.handle_key(alt(KeyCode::Char('x')));
    harness.draw();
    harness.press(KeyCode::Char('j'));
    harness.draw();
    assert!(highlighted_row(&harness).contains("step 2"));
    let mut fewer = numbered_todos(3);
    fewer.remove(1);
    harness
        .app
        .handle_msg(UiMsg::TodoUpdated(todo_list("", fewer)));
    harness.draw();
    assert!(highlighted_row(&harness).contains("step 3"));
}
