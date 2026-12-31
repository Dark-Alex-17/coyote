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

/// The tree pane only: the columns left of the divider between the panes.
fn tree_pane(screen: &str) -> String {
    screen
        .lines()
        .map(|row| row.chars().take(58).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

fn on_tab(view: MeshView, tabs: usize) -> Harness {
    let mut harness = open_on(WIDTH, HEIGHT, view);
    for _ in 0..tabs {
        press(&mut harness, KeyCode::Tab);
    }
    harness.draw();
    harness
}

#[test]
fn only_the_contacts_tree_carries_the_steering_tags() {
    for (tabs, tab) in [(1, Tab::Requests), (3, Tab::Files), (4, Tab::Me)] {
        let mut harness = on_tab(fixtures::steer_view(), tabs);
        assert_eq!(state_of(&mut harness).tab, tab);
        let tree = tree_pane(&harness.draw());
        if tab == Tab::Requests {
            assert!(
                tree.contains("Maki "),
                "the grantee is in this tree\n{tree}"
            );
        }
        assert!(!tree.contains("steers"), "{tab:?}\n{tree}");
        assert!(!tree.contains("no steering"), "{tab:?}\n{tree}");
    }
}

#[test]
fn the_files_views_carry_no_steering_tags() {
    let mut harness = on_tab(fixtures::steer_view(), 3);
    for _ in 0..3 {
        press(&mut harness, KeyCode::Char('v'));
        let tree = tree_pane(&harness.draw());
        let tab = state_of(&mut harness).tab;
        assert!(!tree.contains("steers"), "{tab:?}\n{tree}");
        assert!(!tree.contains("no steering"), "{tab:?}\n{tree}");
    }
}

#[test]
fn without_a_grant_or_an_exclusion_the_contacts_tree_keeps_its_trust_tags() {
    let mut harness = on_contacts(fixtures::view());
    let tree = tree_pane(&harness.draw());
    assert!(!tree.contains("steers"), "{tree}");
    assert!(!tree.contains("no steering"), "{tree}");
    let maki = tree.lines().find(|row| row.contains("Maki ")).unwrap();
    assert!(maki.contains("every session"), "{tree}");
}

#[test]
fn the_steers_tag_replaces_the_trust_scope_tag_on_the_grantee_only() {
    let mut harness = on_contacts(fixtures::steer_view());
    let tree = tree_pane(&harness.draw());
    let maki = tree.lines().find(|row| row.contains("Maki ")).unwrap();
    assert!(
        maki.trim_end_matches([' ', '│']).ends_with("steers"),
        "{tree}"
    );
    assert!(!maki.contains("every session"), "{tree}");
    let bea = tree.lines().find(|row| row.contains("Bea ")).unwrap();
    assert!(!bea.contains("steers"), "{tree}");
    let review = tree.lines().find(|row| row.contains("review ")).unwrap();
    assert!(review.contains("no steering 3h"), "{tree}");
    let ephemeris = tree.lines().find(|row| row.contains("ephemeris ")).unwrap();
    assert!(!ephemeris.contains("no steering"), "{tree}");
    assert_eq!(tree.matches("no steering").count(), 1, "{tree}");
}

#[test]
fn v_steps_the_inbox_through_steers_and_the_strip_never_lands_there() {
    let mut harness = open_on(WIDTH, HEIGHT, fixtures::steer_view());
    assert_eq!(state_of(&mut harness).tab, Tab::Inbox);
    for tab in [Tab::Sent, Tab::Steers, Tab::Inbox] {
        press(&mut harness, KeyCode::Char('v'));
        assert_eq!(state_of(&mut harness).tab, tab);
    }
    for code in [KeyCode::Tab, KeyCode::BackTab] {
        for _ in 0..12 {
            press(&mut harness, code);
            assert_ne!(state_of(&mut harness).tab, Tab::Steers);
        }
    }
    harness.draw();
}
