//! Black-box usage tests for the todo tree pop-up: every case goes
//! through `handle_key`/`handle_msg`/`handle_input` and reads the drawn
//! frame, the way a user meets it.

use super::*;
use crate::config::todo::{Removal, TodoItem};
use crossterm::event::MouseEventKind;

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
            reason: "superseded by the probe".to_string(),
            removed_with,
        }),
        ..item
    }
}

/// Rows: 0 `alpha`, 1 `  beta`, 2 `    gamma`, 3 `  delta`,
/// 4 `[-] epsilon`, 5 `  [-] zeta`, 6 `eta`.
fn tree_items() -> Vec<TodoItem> {
    vec![
        todo(1, "alpha", None),
        TodoItem {
            done: true,
            ..todo(2, "beta", Some(1))
        },
        todo(3, "gamma", Some(2)),
        todo(4, "delta", Some(1)),
        removed(todo(5, "epsilon", None), None),
        removed(todo(6, "zeta", Some(5)), Some(5)),
        todo(7, "eta", None),
    ]
}

fn open_popup(width: u16, height: u16, list: TodoList) -> Harness {
    let mut harness = Harness::standalone(width, height);
    harness.app.set_theme(Theme::fallback(true));
    harness.app.handle_msg(UiMsg::TodoUpdated(list));
    harness.app.handle_key(alt(KeyCode::Char('x')));
    harness.draw();
    harness
}

fn tree_popup(width: u16, height: u16) -> Harness {
    open_popup(width, height, todo_list("probe the tree", tree_items()))
}

fn press_times(harness: &mut Harness, code: KeyCode, times: usize) {
    for _ in 0..times {
        harness.press(code);
    }
}

/// The text of the row the pop-up highlight (a reversed `[`) sits on.
fn highlighted_row(harness: &mut Harness) -> String {
    harness.draw();
    let buffer = harness.terminal.backend().buffer();
    (0..buffer.area.height)
        .find(|&y| {
            (0..buffer.area.width).any(|x| {
                let cell = &buffer[(x, y)];
                cell.symbol() == "[" && cell.modifier.contains(Modifier::REVERSED)
            })
        })
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect()
        })
        .unwrap_or_default()
}

fn popup_open(harness: &Harness) -> bool {
    matches!(harness.app.overlay, Some(Overlay::Todo(_)))
}

#[test]
fn arrows_move_and_fold_like_their_letters() {
    let mut harness = tree_popup(80, 24);
    harness.press(KeyCode::Down);
    assert!(highlighted_row(&mut harness).contains("beta"));
    harness.press(KeyCode::Up);
    assert!(highlighted_row(&mut harness).contains("alpha"));
    harness.press(KeyCode::Left);
    let frame = harness.draw();
    assert!(frame.contains("alpha (+3)"), "{frame}");
    assert!(!frame.contains("gamma"), "{frame}");
    harness.press(KeyCode::Right);
    let frame = harness.draw();
    assert!(frame.contains("gamma"), "{frame}");
    assert!(!frame.contains("(+3)"), "{frame}");
    harness.press(KeyCode::Right);
    assert!(highlighted_row(&mut harness).contains("beta"));
}

#[test]
fn l_unfolds_then_moves_to_the_first_child_and_h_goes_back_up() {
    let mut harness = tree_popup(80, 24);
    harness.press(KeyCode::Char('h'));
    assert!(harness.draw().contains("alpha (+3)"));
    harness.press(KeyCode::Char('l'));
    let frame = harness.draw();
    assert!(frame.contains("beta"), "{frame}");
    assert!(highlighted_row(&mut harness).contains("alpha"));
    harness.press(KeyCode::Char('l'));
    assert!(highlighted_row(&mut harness).contains("beta"));
    harness.press(KeyCode::Char('l'));
    assert!(highlighted_row(&mut harness).contains("gamma"));
    // gamma has no children: h goes straight to its parent.
    harness.press(KeyCode::Char('h'));
    assert!(highlighted_row(&mut harness).contains("beta"));
    // beta is open: h folds it, then h again goes to alpha.
    harness.press(KeyCode::Char('h'));
    let frame = harness.draw();
    assert!(frame.contains("beta (+1)"), "{frame}");
    assert!(!frame.contains("gamma"), "{frame}");
    harness.press(KeyCode::Char('h'));
    assert!(highlighted_row(&mut harness).contains("alpha"));
}

#[test]
fn space_toggles_the_fold_and_keeps_the_highlight() {
    let mut harness = tree_popup(80, 24);
    harness.press(KeyCode::Char(' '));
    assert!(harness.draw().contains("alpha (+3)"));
    assert!(highlighted_row(&mut harness).contains("alpha"));
    harness.press(KeyCode::Char(' '));
    let frame = harness.draw();
    assert!(
        frame.contains("gamma") && !frame.contains("(+3)"),
        "{frame}"
    );
    // j past a folded parent lands on the next visible row.
    harness.press(KeyCode::Char(' '));
    harness.press(KeyCode::Char('j'));
    assert!(highlighted_row(&mut harness).contains("epsilon"));
}

#[test]
fn folds_follow_updates_through_the_message_path() {
    let mut harness = tree_popup(80, 24);
    harness.press(KeyCode::Char('h'));
    assert!(harness.draw().contains("alpha (+3)"));

    harness.app.handle_msg(UiMsg::TodoUpdated(todo_list(
        "probe the tree",
        tree_items(),
    )));
    let frame = harness.draw();
    assert!(
        frame.contains("alpha (+3)"),
        "same goal lost the fold\n{frame}"
    );

    harness
        .app
        .handle_msg(UiMsg::TodoUpdated(todo_list("another goal", tree_items())));
    let frame = harness.draw();
    assert!(!frame.contains("(+3)"), "a new goal kept the fold\n{frame}");
    assert!(frame.contains("gamma"), "{frame}");

    harness.press(KeyCode::Char('h'));
    assert!(harness.draw().contains("alpha (+3)"));
    harness
        .app
        .handle_msg(UiMsg::TodoUpdated(todo_list("another goal", vec![])));
    harness.draw();
    harness
        .app
        .handle_msg(UiMsg::TodoUpdated(todo_list("another goal", tree_items())));
    let frame = harness.draw();
    assert!(
        !frame.contains("(+3)"),
        "an empty list kept the fold\n{frame}"
    );
}

#[test]
fn the_hint_row_follows_the_highlight_at_both_widths() {
    let mut harness = tree_popup(80, 24);
    let frame = harness.draw();
    assert!(
        frame.contains("j/k move  h/l fold  Space toggle  PgUp/Dn page  q/Esc close"),
        "{frame}"
    );
    assert!(!frame.contains("Enter why removed"), "{frame}");
    press_times(&mut harness, KeyCode::Char('j'), 4);
    let frame = harness.draw();
    assert!(
        frame.contains("j/k move  h/l fold  Enter why removed  q/Esc close"),
        "{frame}"
    );
    harness.press(KeyCode::Char('j'));
    harness.press(KeyCode::Char('j'));
    assert!(highlighted_row(&mut harness).contains("eta"));
    assert!(!harness.draw().contains("Enter why removed"));

    let mut narrow = tree_popup(40, 20);
    let frame = narrow.draw();
    assert!(frame.contains("j/k move  h/l fold  q/Esc close"), "{frame}");
}

#[test]
fn esc_closes_the_popup_once_the_box_is_shut() {
    let mut harness = tree_popup(80, 24);
    press_times(&mut harness, KeyCode::Char('j'), 4);
    harness.press(KeyCode::Enter);
    assert!(harness.draw().contains("superseded by the probe"));
    harness.press(KeyCode::Char('k'));
    assert!(highlighted_row(&mut harness).contains("epsilon"));
    harness.press(KeyCode::Esc);
    assert!(popup_open(&harness));
    harness.press(KeyCode::Esc);
    harness.draw();
    assert!(!popup_open(&harness), "Esc did not close the pop-up");
}

#[test]
fn the_key_help_lists_the_popup_move_fold_and_reason_keys() {
    let mut harness = Harness::standalone(120, 40);
    harness.app.set_theme(Theme::fallback(true));
    harness.draw();
    harness.press(KeyCode::Char('?'));
    assert!(harness.app.help_mut().is_some(), "? opened no help");
    let mut pages = vec![harness.draw()];
    for _ in 0..40 {
        harness.press(KeyCode::PageDown);
        pages.push(harness.draw());
    }
    let help = squeezed(&pages.join("\n"));
    for (keys, does) in [
        ("j / k / Up / Down", "Move the highlight"),
        ("l / Right", "Unfold, or go to the first sub-todo"),
        ("h / Left", "Fold, or go to the parent"),
        ("Space", "Fold or unfold"),
        ("Enter", "Show why the highlighted todo was removed"),
    ] {
        assert!(
            help.contains(&squeezed(&format!("{keys} {does}"))),
            "help lacks {keys}: {does}\n{help}"
        );
    }
}

#[test]
fn the_highlight_scrolls_into_view_and_page_keys_leave_it() {
    let mut harness = open_popup(80, 24, todo_list("", numbered_todos(40)));
    press_times(&mut harness, KeyCode::Char('j'), 30);
    assert!(highlighted_row(&mut harness).contains("step 31"));
    press_times(&mut harness, KeyCode::Char('k'), 30);
    assert!(highlighted_row(&mut harness).contains("step 1"));

    harness.press(KeyCode::PageDown);
    let frame = harness.draw();
    assert!(!frame.contains("step 1 "), "PgDn did not scroll\n{frame}");
    // PgDn left the highlight on the first row, so j lands on the second.
    harness.press(KeyCode::Char('j'));
    assert!(highlighted_row(&mut harness).contains("step 2"));
}

#[test]
fn the_wheel_scrolls_without_moving_the_highlight() {
    let mut harness = open_popup(80, 24, todo_list("", numbered_todos(40)));
    let before = harness.draw();
    for _ in 0..10 {
        harness
            .app
            .handle_input(mouse_at(MouseEventKind::ScrollDown, 40, 12));
    }
    let after = harness.draw();
    assert_ne!(before, after, "the wheel did not scroll the pop-up");
    harness.press(KeyCode::Char('j'));
    assert!(highlighted_row(&mut harness).contains("step 2"));
}

#[test]
fn dropping_the_last_highlighted_row_clamps_the_highlight() {
    let mut harness = open_popup(80, 24, todo_list("", numbered_todos(3)));
    press_times(&mut harness, KeyCode::Char('j'), 2);
    assert!(highlighted_row(&mut harness).contains("step 3"));
    harness
        .app
        .handle_msg(UiMsg::TodoUpdated(todo_list("", numbered_todos(2))));
    assert!(highlighted_row(&mut harness).contains("step 2"));
}

#[test]
fn a_narrow_panel_with_five_levels_draws() {
    let items: Vec<TodoItem> = (1..=5)
        .map(|id| todo(id, "a long nested todo", (id > 1).then(|| id - 1)))
        .collect();
    for width in [20, 24, 30] {
        let mut harness = Harness::standalone(width, 20);
        harness.app.set_theme(Theme::fallback(true));
        harness
            .app
            .handle_msg(UiMsg::TodoUpdated(todo_list("deep", items.clone())));
        harness.app.handle_key(ctrl(KeyCode::Char('x')));
        harness.draw();
        harness.app.handle_key(ctrl(KeyCode::Char('x')));
        harness.app.handle_key(alt(KeyCode::Char('x')));
        harness.draw();
    }
}

/// Opens the reason box over `epsilon` (row 4, removed).
fn reason_box_open(width: u16, height: u16) -> Harness {
    let mut harness = tree_popup(width, height);
    press_times(&mut harness, KeyCode::Char('j'), 4);
    harness.press(KeyCode::Enter);
    assert!(harness.draw().contains("superseded by the probe"));
    harness
}

#[test]
fn every_close_key_shuts_only_the_reason_box() {
    let closers = [
        ("Enter", KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        ("Esc", KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        ("q", KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE)),
        ("Ctrl+C", ctrl(KeyCode::Char('c'))),
        ("Alt+X", alt(KeyCode::Char('x'))),
        ("Alt+Q", alt(KeyCode::Char('q'))),
    ];
    for (name, key) in closers {
        let mut harness = reason_box_open(80, 24);
        harness.press_event(key);
        let frame = harness.draw();
        assert!(popup_open(&harness), "{name} closed the pop-up");
        assert!(
            !frame.contains("superseded by the probe"),
            "{name} left the box open\n{frame}"
        );
        assert!(highlighted_row(&mut harness).contains("epsilon"), "{name}");
    }
}

#[test]
fn other_keys_under_the_reason_box_change_nothing() {
    let mut harness = reason_box_open(80, 24);
    let before = harness.draw();
    for code in [
        KeyCode::Char('j'),
        KeyCode::Char('k'),
        KeyCode::Char('h'),
        KeyCode::Char('l'),
        KeyCode::Char(' '),
        KeyCode::Down,
        KeyCode::Left,
        KeyCode::PageDown,
        KeyCode::End,
        KeyCode::Home,
    ] {
        harness.press(code);
        assert_eq!(harness.draw(), before, "{code:?} changed the screen");
    }
}

#[test]
fn an_update_that_restores_the_removed_todo_closes_its_box() {
    let mut harness = reason_box_open(80, 24);
    let mut items = tree_items();
    items[4] = todo(5, "epsilon", None);
    harness
        .app
        .handle_msg(UiMsg::TodoUpdated(todo_list("probe the tree", items)));
    let frame = harness.draw();
    assert!(!frame.contains("superseded by the probe"), "{frame}");
    assert!(highlighted_row(&mut harness).contains("epsilon"));
    harness.press(KeyCode::Esc);
    assert!(!popup_open(&harness), "Esc met a box no longer drawn");
}

#[test]
fn an_update_dropping_the_removed_todo_closes_its_box_and_moves_on() {
    let mut harness = reason_box_open(80, 24);
    let items: Vec<TodoItem> = tree_items()
        .into_iter()
        .filter(|item| item.id != 5 && item.id != 6)
        .collect();
    harness
        .app
        .handle_msg(UiMsg::TodoUpdated(todo_list("probe the tree", items)));
    let frame = harness.draw();
    assert!(!frame.contains("superseded by the probe"), "{frame}");
    assert!(highlighted_row(&mut harness).contains("eta"), "{frame}");
    harness.press(KeyCode::Esc);
    assert!(!popup_open(&harness), "Esc met a box no longer drawn");
}

/// Keys follow the box still on screen until the next frame.
#[test]
fn esc_before_the_next_frame_closes_the_box_still_on_screen() {
    let mut harness = reason_box_open(80, 24);
    harness
        .app
        .handle_msg(UiMsg::TodoUpdated(todo_list("probe the tree", vec![])));
    harness.press(KeyCode::Esc);
    assert!(popup_open(&harness), "Esc closed the pop-up under the box");
    let frame = harness.draw();
    assert!(!frame.contains("superseded by the probe"), "{frame}");
}

#[test]
fn an_empty_list_popup_takes_every_key_then_highlights_the_first_todo() {
    let mut harness = open_popup(80, 24, todo_list("nothing yet", vec![]));
    for code in [
        KeyCode::Char('j'),
        KeyCode::Char('k'),
        KeyCode::Char('h'),
        KeyCode::Char('l'),
        KeyCode::Char(' '),
        KeyCode::Enter,
        KeyCode::PageDown,
        KeyCode::End,
        KeyCode::Home,
    ] {
        harness.press(code);
        harness.draw();
        assert!(popup_open(&harness), "{code:?} closed the empty pop-up");
    }
    assert_eq!(highlighted_row(&mut harness), "");
    harness.app.handle_msg(UiMsg::TodoUpdated(todo_list(
        "probe the tree",
        tree_items(),
    )));
    assert!(highlighted_row(&mut harness).contains("alpha"));
}

#[test]
fn reopening_the_popup_starts_on_the_first_row_again() {
    let mut harness = tree_popup(80, 24);
    press_times(&mut harness, KeyCode::Char('j'), 3);
    assert!(highlighted_row(&mut harness).contains("delta"));
    harness.press(KeyCode::Esc);
    harness.draw();
    assert!(!popup_open(&harness));
    harness.app.handle_key(alt(KeyCode::Char('x')));
    assert!(highlighted_row(&mut harness).contains("alpha"));
}

#[test]
fn fold_keys_on_a_top_level_leaf_change_nothing() {
    let mut harness = tree_popup(80, 24);
    press_times(&mut harness, KeyCode::Char('j'), 6);
    assert!(highlighted_row(&mut harness).contains("eta"));
    let before = harness.draw();
    for code in [KeyCode::Char('h'), KeyCode::Char('l'), KeyCode::Char(' ')] {
        harness.press(code);
        assert_eq!(harness.draw(), before, "{code:?} changed the screen");
    }
    // j past the last row stays on it.
    harness.press(KeyCode::Char('j'));
    assert_eq!(harness.draw(), before);
}

#[test]
fn the_reason_box_draws_on_small_screens() {
    for (width, height) in [(40, 20), (30, 12), (20, 8), (80, 6), (12, 5)] {
        let mut harness = tree_popup(width, height);
        press_times(&mut harness, KeyCode::Char('j'), 5);
        harness.press(KeyCode::Enter);
        let frame = harness.draw();
        if (width, height) == (40, 20) {
            assert!(frame.contains("Removed with todo 5"), "{frame}");
            assert!(frame.contains("superseded"), "{frame}");
        }
        harness.press(KeyCode::Esc);
        harness.draw();
        assert!(popup_open(&harness), "{width}x{height}");
    }
}
