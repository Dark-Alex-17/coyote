//! The area drawn as it is under `NO_COLOR`: the same layout, and not one
//! cell coloured.

use super::super::test_support::{open_on, press, select, state_of};
use super::super::view::{MessageId, RequestKind};
use super::super::{RowKey, Tab, fixtures};
use crate::tui::tests::Harness;
use crossterm::event::KeyCode;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Cell;

/// The screen's text with colour off, after checking no cell of the same
/// frame carries a foreground or background colour.
fn colourless(harness: &mut Harness, width: u16, height: u16) -> String {
    harness.app.set_no_color(true);
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(|frame| harness.app.render(frame)).unwrap();
    let buffer = terminal.backend().buffer();
    let blank = Cell::default();
    for y in 0..height {
        for x in 0..width {
            let cell = &buffer[(x, y)];
            assert_eq!(
                (cell.fg, cell.bg),
                (blank.fg, blank.bg),
                "row {y} column {x} ({:?}) is coloured",
                cell.symbol()
            );
        }
    }
    harness.draw()
}

#[test]
fn the_inbox_reading_an_envoy_reply_draws_without_colour() {
    let view = fixtures::view_with(|view| {
        let ci = view
            .received
            .iter_mut()
            .find(|row| row.id == MessageId::new("m-ci"))
            .expect("the fixture has the CI question");
        ci.text = "Heads up: CI is red on main since 13:40. Are you touching the parser \
                   tests? Don't want us both fixing it."
            .to_string();
        ci.envoy_reply = Some(
            "Yes. This session is working on the parser tests on fix/parser-ci. It has \
             not touched main's CI."
                .to_string(),
        );
    });
    let mut harness = open_on(120, 36, view);
    select(
        state_of(&mut harness),
        &RowKey::Received(MessageId::new("m-ci")),
    );
    insta::assert_snapshot!(
        "inbox_envoy_replied_no_color_120x36",
        colourless(&mut harness, 120, 36)
    );
}

#[test]
fn a_pinned_contact_card_draws_without_colour() {
    let ephemeris = fixtures::session_id("ephemeris");
    let view = fixtures::view_with(|view| {
        view.pinned = [ephemeris.clone()].into_iter().collect();
    });
    let mut harness = open_on(120, 36, view);
    press(&mut harness, KeyCode::Tab);
    press(&mut harness, KeyCode::Tab);
    harness.draw();
    assert_eq!(state_of(&mut harness).tab, Tab::Contacts);
    select(state_of(&mut harness), &RowKey::Session(ephemeris));
    insta::assert_snapshot!(
        "contacts_pinned_card_no_color_120x36",
        colourless(&mut harness, 120, 36)
    );
}

#[test]
fn the_narrow_inbox_list_draws_without_colour() {
    let view = fixtures::view();
    let question = view
        .requests
        .iter()
        .find(|request| matches!(request.kind, RequestKind::Question { .. }))
        .map(|request| RowKey::Request(request.key.clone()))
        .expect("the fixture asks a question");
    let mut harness = open_on(80, 24, view);
    harness.draw();
    select(state_of(&mut harness), &question);
    insta::assert_snapshot!(
        "narrow_inbox_list_no_color_80x24",
        colourless(&mut harness, 80, 24)
    );
}
