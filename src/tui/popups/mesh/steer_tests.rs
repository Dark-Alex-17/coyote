//! The Contacts tab drawn on a mesh where steering is in use: who may steer
//! and which sessions are kept out, as the tree tags them.

use super::fixtures::{self, user_id};
use super::test_support::{open_on, press, select, state_of};
use super::view::{MeshView, Standing};
use super::{RowKey, Tab};
use crate::tui::tests::Harness;
use crate::tui::tests::grid::{dark_truecolor_theme, token_grid};
use crossterm::event::KeyCode;
use ratatui::Terminal;
use ratatui::backend::TestBackend;

const WIDTH: u16 = 120;
const HEIGHT: u16 = 36;

fn on_contacts(view: MeshView) -> Harness {
    let mut harness = open_on(WIDTH, HEIGHT, view);
    press(&mut harness, KeyCode::Tab);
    press(&mut harness, KeyCode::Tab);
    harness.draw();
    assert_eq!(state_of(&mut harness).tab, Tab::Contacts);
    harness
}

/// The whole terminal as a grid of colour tokens, drawn in the theme whose
/// tokens are all told apart.
fn token_screen(harness: &mut Harness) -> String {
    let theme = dark_truecolor_theme();
    harness.app.set_no_color(false);
    harness.app.set_theme(dark_truecolor_theme());
    let mut terminal = Terminal::new(TestBackend::new(WIDTH, HEIGHT)).unwrap();
    terminal.draw(|frame| harness.app.render(frame)).unwrap();
    token_grid(terminal.backend().buffer(), &theme)
}

#[test]
fn the_contacts_tree_tags_who_may_steer_and_who_is_kept_out() {
    let mut harness = on_contacts(fixtures::steer_view());
    let maki = RowKey::User {
        standing: Standing::Trusted,
        id: user_id("Maki"),
    };
    select(state_of(&mut harness), &maki);
    let state = state_of(&mut harness);
    for group in [Standing::Known, Standing::Untrusted] {
        state.folds.insert(RowKey::Group(group));
    }
    let screen = harness.draw();
    assert!(screen.contains("steers"), "{screen}");
    assert!(screen.contains("no steering 3h"), "{screen}");
    insta::assert_snapshot!("contacts_steering_120x36", screen);
    insta::assert_snapshot!(
        "contacts_steering_tokens_120x36",
        token_screen(&mut harness)
    );
}
