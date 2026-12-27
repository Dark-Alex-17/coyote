//! The action menu and the dialogs drawn over the mesh area: one bordered
//! box with nothing under it showing through, in the same place on every
//! tab, filled with the theme's raised surface.

use super::super::PopupOutcome;
use super::super::kit::actions::BoxedActionsView;
use super::super::kit::dialog::TypedConfirm;
use super::dialogs::{self, Body, Modal, OpenModal};
use super::test_support::{CX, open_on, press, select, state_of};
use super::view::MessageId;
use super::{DIALOG_HINTS, RowKey, State, Tab, fixtures};
use crate::repl::mesh::Confirm;
use crate::tui::tests::Harness;
use crate::tui::tests::grid::dark_truecolor_theme;
use crate::tui::theme::Theme;
use crossterm::event::KeyCode;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::Style;
use ratatui::widgets::Widget;
use std::sync::mpsc;

const SIZES: [(u16, u16); 2] = [(120, 36), (80, 24)];
const CORNERS: [&str; 4] = ["┌", "┐", "└", "┘"]; // debris-exempt: drawn glyphs

/// The whole screen, drawn in the theme whose surfaces are told apart.
fn screen(harness: &mut Harness, width: u16, height: u16) -> Buffer {
    harness.app.set_no_color(false);
    harness.app.set_theme(dark_truecolor_theme());
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(|frame| harness.app.render(frame)).unwrap();
    terminal.backend().buffer().clone()
}

/// The bordered box `after` draws over `before`: from the first top-left
/// corner new to `after` along its border to the other three.
fn new_box(before: &Buffer, after: &Buffer) -> Rect {
    let [top_left, top_right, bottom_left, bottom_right] = CORNERS;
    let area = after.area;
    let text = || {
        (area.top()..area.bottom())
            .map(|y| {
                (area.left()..area.right())
                    .map(|x| after[(x, y)].symbol())
                    .collect()
            })
            .collect::<Vec<String>>()
            .join("\n")
    };
    let Position { x, y } = area
        .positions()
        .find(|&at| after[at].symbol() == top_left && before[at] != after[at])
        .unwrap_or_else(|| panic!("no box is drawn over the area:\n{}", text()));
    let right = (x..area.right())
        .find(|&at| after[(at, y)].symbol() == top_right)
        .expect("the box's top border ends in a corner");
    let bottom = (y..area.bottom())
        .find(|&at| after[(x, at)].symbol() == bottom_left)
        .expect("the box's left border ends in a corner");
    assert_eq!(after[(right, bottom)].symbol(), bottom_right);
    Rect::new(x, y, right - x + 1, bottom - y + 1)
}

/// Every cell of `boxed` is on the raised surface, its border always and
/// its inside unless one of `marks` (a highlight, a field) is drawn there.
fn assert_raised(buf: &Buffer, boxed: Rect, marks: &[Style], theme: &Theme, what: &str) {
    let raised = theme.surface_raised.bg.expect("a raised surface");
    let inside = Rect::new(boxed.x + 1, boxed.y + 1, boxed.width - 2, boxed.height - 2);
    for at in boxed.positions() {
        let bg = buf[at].bg;
        if inside.contains(at) {
            let marked = marks.iter().any(|mark| mark.bg == Some(bg));
            assert!(bg == raised || marked, "{what}: {at:?} on {bg:?}");
        } else {
            assert_eq!(bg, raised, "{what}: border {at:?}");
        }
    }
}

/// The area at `width` by `height` on `tab`, `key` highlighted when given.
fn on_tab(width: u16, height: u16, tab: Tab, key: Option<&RowKey>) -> Harness {
    let mut harness = open_on(width, height, fixtures::view_with(fixtures::with_downloads));
    state_of(&mut harness).show_tab(tab, &CX);
    if let Some(key) = key {
        select(state_of(&mut harness), key);
    }
    harness.draw();
    harness
}

/// Inbox with a received message open in the reading pane.
fn reading(width: u16, height: u16) -> Harness {
    let message = RowKey::Received(MessageId::new("m-ci"));
    let mut harness = on_tab(width, height, Tab::Inbox, Some(&message));
    press(&mut harness, KeyCode::Enter);
    harness.draw();
    assert!(state_of(&mut harness).hub.get_mut().detail_open());
    harness
}

fn session(name: &str) -> RowKey {
    RowKey::Session(fixtures::session_id(name))
}

/// Opens the menu on `harness` and gives back where it is drawn, having
/// checked it is the menu alone, on the raised surface.
fn menu_box(harness: &mut Harness, width: u16, height: u16, what: &str) -> Rect {
    let before = screen(harness, width, height);
    press(harness, KeyCode::Char(' '));
    assert!(state_of(harness).menu, "{what}");
    let after = screen(harness, width, height);
    let boxed = new_box(&before, &after);
    let theme = dark_truecolor_theme();
    let state = state_of(harness);
    let mut alone = Buffer::empty(after.area);
    BoxedActionsView {
        actions: &state.actions,
        title: &state.menu_title(),
        theme: &theme,
    }
    .render(boxed, &mut alone);
    for at in boxed.positions() {
        assert_eq!(after[at], alone[at], "{what}: {at:?} is not the menu's");
    }
    assert_raised(&after, boxed, &[theme.selection], &theme, what);
    boxed
}

#[test]
fn the_action_menu_is_one_box_of_its_own_over_the_reading_pane_files_and_contacts() {
    for (width, height) in SIZES {
        let ephemeris = session("ephemeris");
        // Their files holds no actions, so the Files tab's menu is the
        // Downloaded view's.
        let cases = [
            ("inbox reading", reading(width, height)),
            ("files", on_tab(width, height, Tab::Downloaded, None)),
            (
                "contacts",
                on_tab(width, height, Tab::Contacts, Some(&ephemeris)),
            ),
        ];
        for (what, mut harness) in cases {
            let what = format!("{what} {width}x{height}");
            menu_box(&mut harness, width, height, &what);
        }
    }
}

#[test]
fn the_action_menu_sits_in_the_same_place_on_every_tab() {
    let (width, height) = SIZES[0];
    let ephemeris = session("ephemeris");
    let tabs = [
        Tab::Inbox,
        Tab::Sent,
        Tab::Requests,
        Tab::Contacts,
        Tab::Downloaded,
        Tab::Shares,
    ];
    let boxes: Vec<(Tab, Rect)> = tabs
        .into_iter()
        .map(|tab| {
            let key = (tab == Tab::Contacts).then_some(&ephemeris);
            let mut harness = on_tab(width, height, tab, key);
            (
                tab,
                menu_box(&mut harness, width, height, &format!("{tab:?}")),
            )
        })
        .collect();
    let (_, first) = boxes[0];
    for (tab, boxed) in &boxes {
        assert_eq!((boxed.x, boxed.width), (first.x, first.width), "{tab:?}");
        let middle = |rect: &Rect| i32::from(rect.y) * 2 + i32::from(rect.height);
        assert!(
            (middle(boxed) - middle(&first)).abs() <= 2,
            "{tab:?} {boxed:?} against {first:?}"
        );
    }
}

#[test]
fn the_reading_pane_menu_snapshots() {
    for (width, height) in SIZES {
        let mut harness = reading(width, height);
        press(&mut harness, KeyCode::Char(' '));
        insta::assert_snapshot!(
            format!("inbox_reading_actions_menu_{width}x{height}"),
            harness.draw()
        );
    }
}

type Opens<'a> = (&'a str, &'a dyn Fn(&mut State));

/// Each of `dialogs`, opened over `tab`, is a box on the raised surface
/// but for its highlight and its fields, at every size.
fn assert_dialogs_fill(tab: Tab, dialogs: &[Opens]) {
    let theme = dark_truecolor_theme();
    let marks = [theme.selection, theme.surface_base];
    for (width, height) in SIZES {
        for (what, open) in dialogs {
            let what = format!("{what} {width}x{height}");
            let mut harness = on_tab(width, height, tab, None);
            let before = screen(&mut harness, width, height);
            open(state_of(&mut harness));
            let after = screen(&mut harness, width, height);
            let boxed = new_box(&before, &after);
            assert_raised(&after, boxed, &marks, &theme, &what);
        }
    }
}

fn typed_modal(confirm: TypedConfirm) -> OpenModal {
    OpenModal {
        kind: Modal::Confirm,
        body: Body::Typed(Box::new(confirm)),
        on_yes: Some(PopupOutcome::None),
        row: None,
    }
}

fn forget() -> TypedConfirm {
    TypedConfirm::new(Modal::Confirm.title(), Vec::new(), "forget", DIALOG_HINTS)
}

#[test]
fn a_confirm_and_a_typed_confirm_over_the_area_fill_the_raised_surface() {
    let choice = |state: &mut State| {
        let open = dialogs::confirm::open(Some(".mesh off".to_string()), PopupOutcome::None);
        state.show_modal(open, &CX);
    };
    let typed = |state: &mut State| state.show_modal(typed_modal(forget()), &CX);
    assert_dialogs_fill(Tab::Inbox, &[("confirm", &choice), ("typed", &typed)]);
}

#[test]
fn the_message_form_over_the_area_fills_the_raised_surface() {
    let view = fixtures::view();
    let to = fixtures::session_id("ephemeris");
    let addressed = |state: &mut State| {
        let open = dialogs::compose::message_form(&view, Some(&to));
        state.show_modal(open, &CX);
    };
    let blank = |state: &mut State| {
        let open = dialogs::compose::message_form(&view, None);
        state.show_modal(open, &CX);
    };
    assert_dialogs_fill(
        Tab::Inbox,
        &[("addressed form", &addressed), ("blank form", &blank)],
    );
}

#[test]
fn a_preview_and_a_typed_preview_over_the_area_fill_the_raised_surface() {
    let asked = |state: &mut State| {
        let confirm = Confirm::Preview {
            token: "f".repeat(64),
            text: "`docs/*.md` matches 2 file(s).\nWould allow `docs/*.md`.".into(),
        };
        let (reply, _answer) = mpsc::channel();
        let request = Box::new(confirm.prompt_request());
        assert!(state.take_question(request, reply).is_ok());
    };
    let typed = |state: &mut State| {
        let lines = vec!["docs/a.md".to_string(), "docs/b.md".to_string()];
        state.show_modal(typed_modal(forget().preview("Matches", lines)), &CX);
    };
    assert_dialogs_fill(
        Tab::Shares,
        &[("asked preview", &asked), ("typed preview", &typed)],
    );
}
