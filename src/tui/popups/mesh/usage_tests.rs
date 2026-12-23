//! Usage-pattern probes of the mesh area, written from the screen's
//! promises (its drawn layout and hint rows) and driven through the real
//! key path the way a user reaches the screen.

use super::super::{Popup, PopupData, PopupId};
use super::view::{MeshView, RequestKind};
use super::{Data, State, fixtures};
use crate::config::{CommandPrefix, LivePrefix, live_prefix_override};
use crate::tui::Command;
use crate::tui::cells::Cell;
use crate::tui::keys::{OverlayKind, PopupPane};
use crate::tui::tests::Harness;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serial_test::serial;

/// The status hint the main screen shows while the area is open.
const STATUS_HINT: &str = "Alt+M = close mesh  ? = keys  Alt+A = notifications";

/// Words that belong only to the entries a later phase restores.
const LATER: [&str; 6] = [
    "setup",
    "Setup",
    "public nodes",
    "Public nodes",
    "health check",
    "Health check",
];

fn open_on(width: u16, height: u16, view: MeshView) -> Harness {
    let mut harness = Harness::with_control(width, height);
    harness
        .app
        .transcript
        .push(Cell::user("make the parser tests deterministic"));
    harness.app.open_popup(PopupId::Mesh, None);
    let Some(popup @ Popup::Mesh(_)) = harness.app.open_popup_mut(PopupId::Mesh) else {
        panic!("the mesh area is not open");
    };
    popup.set_data(PopupData::Mesh(Data {
        view: Box::new(view),
        read_at: fixtures::now(),
    }));
    harness.draw();
    harness
}

fn key(harness: &mut Harness, code: KeyCode, modifiers: KeyModifiers) -> Option<Command> {
    let command = harness.app.handle_key(KeyEvent::new(code, modifiers));
    harness.draw();
    command
}

fn state_of(harness: &mut Harness) -> &mut State {
    match harness.app.open_popup_mut(PopupId::Mesh) {
        Some(Popup::Mesh(state)) => state,
        _ => panic!("the mesh area is not open"),
    }
}

/// The frame's bottom border row: where the area's own hints sit.
fn hint_border(screen: &str) -> String {
    screen
        .lines()
        .find(|row| row.contains('└')) // debris-exempt: the border is drawn
        .unwrap_or_else(|| panic!("no bottom border:\n{screen}"))
        .to_string()
}

/// On the off page only `j` joins: `k`, a capital `J`, and both arrows
/// leave the page open and run nothing; `j` then leaves to `.mesh on`.
#[test]
fn on_the_off_page_only_a_bare_j_joins() {
    for (width, height) in [(120, 36), (80, 24)] {
        let mut harness = open_on(width, height, fixtures::off());
        for (code, modifiers) in [
            (KeyCode::Char('k'), KeyModifiers::NONE),
            (KeyCode::Char('J'), KeyModifiers::SHIFT),
            (KeyCode::Up, KeyModifiers::NONE),
            (KeyCode::Down, KeyModifiers::NONE),
            (KeyCode::Char('S'), KeyModifiers::SHIFT),
            (KeyCode::Char('p'), KeyModifiers::NONE),
            (KeyCode::Char('h'), KeyModifiers::NONE),
        ] {
            let command = key(&mut harness, code, modifiers);
            assert_eq!(command, None, "{width}x{height} {code:?}");
            assert_eq!(
                harness.app.top_popup(),
                Some(PopupId::Mesh),
                "{width}x{height} {code:?}"
            );
            assert_eq!(state_of(&mut harness).pane(), PopupPane::Page);
        }
        let join = key(&mut harness, KeyCode::Char('j'), KeyModifiers::NONE);
        assert_eq!(
            join,
            Some(Command::RunLine(".mesh on".to_string())),
            "{width}x{height}"
        );
        assert_eq!(harness.app.top_popup(), None, "{width}x{height}");
    }
}

/// The off page offers `j join` and `Esc close` and no other action, at
/// 120x36 and at 80x24, with the main status hint shown
/// in full below the area.
#[test]
fn the_off_page_names_only_join_and_close_at_both_sizes() {
    for (width, height) in [(120, 36), (80, 24)] {
        let mut harness = open_on(width, height, fixtures::off());
        let screen = harness.draw();
        let border = hint_border(&screen);
        assert!(border.contains("j join"), "{border}");
        assert!(border.contains("Esc close"), "{border}");
        assert!(screen.contains("You're not on the mesh"), "{screen}");
        assert!(screen.contains(".mesh on"), "{screen}");
        assert!(screen.contains(STATUS_HINT), "{screen}");
        for word in LATER {
            assert!(!screen.contains(word), "{word}:\n{screen}");
        }
        key(&mut harness, KeyCode::Char(' '), KeyModifiers::NONE);
        let screen = harness.draw();
        for word in LATER {
            assert!(!screen.contains(word), "after Space, {word}:\n{screen}");
        }
    }
}

/// The off page's join line is spelled in the prefix the user set, and
/// `j` still runs the line the dispatcher parses.
#[test]
#[serial]
fn the_off_page_spells_the_join_line_in_the_live_prefix() {
    let live = LivePrefix::default();
    live.store(CommandPrefix::Slash);
    let _prefix = live_prefix_override::install(live);
    let mut harness = open_on(120, 36, fixtures::off());
    let screen = harness.draw();
    assert!(screen.contains("same as /mesh on"), "{screen}");
    assert!(!screen.contains(".mesh on"), "{screen}");
    let join = key(&mut harness, KeyCode::Char('j'), KeyModifiers::NONE);
    assert_eq!(join, Some(Command::RunLine(".mesh on".to_string())));
}

/// `?` opens the key help over the off page, and `q` closes the area.
#[test]
fn the_shared_keys_work_on_the_off_page() {
    let mut harness = open_on(120, 36, fixtures::off());
    key(&mut harness, KeyCode::Char('?'), KeyModifiers::NONE);
    assert!(matches!(
        harness.app.overlay_kind(),
        Some(OverlayKind::Help)
    ));
    let mut harness = open_on(120, 36, fixtures::off());
    key(&mut harness, KeyCode::Char('q'), KeyModifiers::NONE);
    assert_eq!(harness.app.top_popup(), None);
}

/// On the mesh a bare `j` moves the highlight like Down and never joins.
#[test]
fn on_the_mesh_j_moves_and_never_joins() {
    let mut harness = open_on(120, 36, fixtures::view());
    let first = state_of(&mut harness).hub.get_mut().selected().cloned();
    let command = key(&mut harness, KeyCode::Char('j'), KeyModifiers::NONE);
    assert_eq!(command, None);
    assert_eq!(harness.app.top_popup(), Some(PopupId::Mesh));
    let moved = state_of(&mut harness).hub.get_mut().selected().cloned();
    assert_ne!(moved, first);
    key(&mut harness, KeyCode::Char('k'), KeyModifiers::NONE);
    assert_eq!(
        state_of(&mut harness).hub.get_mut().selected().cloned(),
        first
    );
}

/// The narrow screen keeps the main status hint in full (screen 21).
#[test]
fn the_narrow_screen_shows_the_whole_status_hint() {
    let mut harness = open_on(80, 24, fixtures::view());
    let screen = harness.draw();
    assert!(screen.contains(STATUS_HINT), "{screen}");
}

const INJECTED: &str = "\u{1b}[2J\u{1b}]0;owned\u{7}x\u{9b}31m\u{8}\u{0}y";

/// Every peer-controlled string in `view` carries an escape sequence.
fn poisoned() -> MeshView {
    let mut view = fixtures::view();
    let bad = |text: &mut String| *text = format!("{text}{INJECTED}");
    for person in &mut view.people {
        bad(&mut person.name);
        for session in &mut person.sessions {
            bad(&mut session.name);
            if let Some(card) = &mut session.card {
                for field in [&mut card.objective, &mut card.about] {
                    if let Some(text) = field {
                        bad(text);
                    }
                }
                if let Some(repo) = &mut card.repo {
                    bad(&mut repo.name);
                }
                if let Some(goal) = card.todo.as_mut().and_then(|todo| todo.goal.as_mut()) {
                    bad(goal);
                }
            }
        }
    }
    for received in &mut view.received {
        bad(&mut received.text);
        if let Some(reply) = &mut received.envoy_reply {
            bad(reply);
        }
    }
    for request in &mut view.requests {
        match &mut request.kind {
            RequestKind::Question {
                text,
                envoy_question,
            } => {
                bad(text);
                bad(envoy_question);
            }
            RequestKind::Files { paths, reason } => {
                paths.iter_mut().for_each(bad);
                bad(reason);
            }
            RequestKind::Contact { intro } => {
                *intro = Some(format!("hello{INJECTED}"));
            }
        }
    }
    for sent in &mut view.sent {
        bad(&mut sent.text);
        if let Some(answer) = &mut sent.answer {
            bad(answer);
        }
    }
    view
}

fn assert_clean(screen: &str, at: &str) {
    for ch in screen.chars() {
        let control = ch.is_control() && ch != '\n';
        assert!(!control, "{at}: {ch:?} reached the screen:\n{screen:?}");
    }
}

/// No escape or control character from a peer reaches the terminal, on
/// any tab, on any highlighted row, wide or narrow, list or detail.
#[test]
fn peer_text_never_puts_a_control_character_on_any_tab() {
    for (width, height) in [(120, 36), (80, 24)] {
        let mut harness = open_on(width, height, poisoned());
        for tab in 0..8 {
            for row in 0..30 {
                let screen = harness.draw();
                assert_clean(&screen, &format!("{width}x{height} tab {tab} row {row}"));
                if width < 100 {
                    key(&mut harness, KeyCode::Enter, KeyModifiers::NONE);
                    let screen = harness.draw();
                    assert_clean(&screen, &format!("{width} detail tab {tab} row {row}"));
                    key(&mut harness, KeyCode::Esc, KeyModifiers::NONE);
                    if harness.app.top_popup() != Some(PopupId::Mesh) {
                        harness = open_on(width, height, poisoned());
                    }
                }
                key(&mut harness, KeyCode::Down, KeyModifiers::NONE);
            }
            key(&mut harness, KeyCode::Tab, KeyModifiers::NONE);
        }
    }
}
