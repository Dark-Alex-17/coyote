//! How the main screen points to the area: the idle hint row names its key,
//! and a `.mesh` command that ran ends with a tip naming it.

use crate::config::{AppConfig, CommandPrefix};
use crate::repl::mesh::VerbOutcome;
use crate::tui::command_hints::hint_for;
use crate::tui::control::TurnOutcome;
use crate::tui::tests::Harness;
use crate::tui::tests::grid::{dark_truecolor_theme, token_grid};
use crate::tui::{FooterInfo, IDLE_STATUS_WITH_HELP};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use std::sync::Arc;

const LINE: &str = ".mesh people list";
/// What the command printed, standing in for a people listing.
const PRINTED: &str = "Trusted\n  Maki      ephemeris  online   review  quiet 3h\n  \
    Bea       laptop     left 2h\nKnown\n  Jo        build-bot  online   asks you to trust it\n";

/// The main screen after `LINE` ran, waiting on the user.
fn after_a_mesh_command() -> Harness {
    let config = Arc::new(AppConfig {
        highlight: false,
        save_shell_history: false,
        ..Default::default()
    });
    let footer = FooterInfo {
        who: None,
        model: "openai:gpt-4o".to_string(),
        session: Some("parser-fix".to_string()),
    };
    let mut harness = Harness::new(120, 36, config, footer);
    harness.app.begin_turn(LINE, true);
    harness.app.end_turn(
        true,
        &TurnOutcome {
            captured: PRINTED.to_string(),
            verb_outcome: Some(VerbOutcome::Ran),
            ..TurnOutcome::default()
        },
    );
    harness
}

fn row_of(screen: &str, text: &str) -> usize {
    screen
        .lines()
        .position(|row| row.contains(text))
        .unwrap_or_else(|| panic!("no row holds {text:?}:\n{screen}"))
}

#[test]
fn the_main_screen_names_the_mesh_key_in_its_hints_and_after_a_mesh_command() {
    let mut harness = after_a_mesh_command();
    let screen = harness.draw();
    let tip = hint_for(LINE, CommandPrefix::Dot).expect("a mesh verb gets the tip");
    let command = row_of(&screen, LINE);
    let tip_row = row_of(&screen, &tip);
    let hints = row_of(&screen, IDLE_STATUS_WITH_HELP);
    assert!(command < tip_row && tip_row < hints, "{screen}");
    insta::assert_snapshot!("main_screen_hints_120x36", screen);

    let theme = dark_truecolor_theme();
    harness.app.set_no_color(false);
    harness.app.set_theme(dark_truecolor_theme());
    let mut terminal = Terminal::new(TestBackend::new(120, 36)).unwrap();
    terminal.draw(|frame| harness.app.render(frame)).unwrap();
    insta::assert_snapshot!(
        "main_screen_hints_tokens_120x36",
        token_grid(terminal.backend().buffer(), &theme)
    );
}
