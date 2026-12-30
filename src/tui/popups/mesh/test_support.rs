//! What the mesh area's tests drive it with: the area loaded on a view,
//! alone or open over a screen, and the keys pressed on it.

use super::super::{OpenOpts, Popup, PopupCx, PopupData, PopupId, PopupKey};
use super::{Data, MeshView, RowKey, State, fixtures};
use crate::tui::cells::Cell;
use crate::tui::tests::Harness;
use crate::tui::theme::Theme;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;

pub(super) const CX: PopupCx = PopupCx {
    width: 120,
    turn_running: false,
    run_in_flight: false,
};

/// A reply the area is drawn over, as the screen would hold one.
const BEHIND: &str = "I'll pin the seed and the clock the parser tests read.\n\n\
    **Plan**\n\
    - Seed the fuzz inputs from a fixed value\n\
    - Read the time through the test clock\n\
    \x20 - in the parser helpers\n\
    \x20 - and in the lexer helpers\n\n\
    Running the suite now.";

pub(super) fn loaded(view: MeshView) -> State {
    let mut state = State::new(OpenOpts { filter: None });
    state.set_data(Data {
        view: Box::new(view),
        read_at: fixtures::now(),
        app: None,
    });
    state.on_context(&CX);
    state
}

/// The area open on `view` over a short exchange, drawn once.
pub(super) fn open_on(width: u16, height: u16, view: MeshView) -> Harness {
    let mut harness = Harness::with_control(width, height);
    harness
        .app
        .transcript
        .push(Cell::user("make the parser tests deterministic"));
    harness
        .app
        .transcript
        .push(Cell::assistant(BEHIND.to_string(), true));
    harness.app.open_popup(PopupId::Mesh, None);
    let Some(popup @ Popup::Mesh(_)) = harness.app.open_popup_mut(PopupId::Mesh) else {
        panic!("the mesh area is not open");
    };
    popup.set_data(PopupData::Mesh(Data {
        view: Box::new(view),
        read_at: fixtures::now(),
        app: None,
    }));
    harness.draw();
    harness
}

pub(super) fn state_of(harness: &mut Harness) -> &mut State {
    match harness.app.open_popup_mut(PopupId::Mesh) {
        Some(Popup::Mesh(state)) => state,
        _ => panic!("the mesh area is not open"),
    }
}

pub(super) fn press(harness: &mut Harness, code: KeyCode) {
    harness
        .app
        .handle_key(KeyEvent::new(code, KeyModifiers::NONE));
}

/// Draws `state` alone, which hands the hub the rows as they now stand.
pub(super) fn draw_state(state: &State) {
    let mut terminal = Terminal::new(TestBackend::new(120, 36)).unwrap();
    terminal
        .draw(|frame| state.render(frame, frame.area(), &Theme::fallback(true)))
        .unwrap();
}

/// Moves the highlight down to the row `key` names.
pub(super) fn select(state: &mut State, key: &RowKey) {
    for _ in 0..state.tree.visible(&state.folds).count() {
        draw_state(state);
        if state.hub.get_mut().selected() == Some(key) {
            return;
        }
        state.on_key(PopupKey::Down, &CX);
    }
    assert_eq!(state.hub.get_mut().selected(), Some(key));
}
