//! How the main screen points to the area: the idle hint row names its key,
//! and a `/mesh` command that ran ends with a tip naming it.

use crate::config::{AppConfig, CommandPrefix};
use crate::repl::mesh::VerbOutcome;
use crate::supervisor::{JobHandle, JobResult, JobState, JobStatus, Supervisor};
use crate::tui::command_hints::hint_for;
use crate::tui::control::TurnOutcome;
use crate::tui::tests::Harness;
use crate::tui::tests::grid::{dark_truecolor_theme, token_grid};
use crate::tui::{FooterInfo, IDLE_STATUS_WITH_HELP};
use crate::utils::create_abort_signal;
use parking_lot::{Mutex, RwLock};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use std::sync::Arc;
use std::time::Instant;

const LINE: &str = "/mesh people list";
/// What the command printed, standing in for a people listing.
const PRINTED: &str = "\nTrusted\n  Maki      ephemeris  online   review  quiet 3h\n  \
    Bea       laptop     left 2h\nKnown\n  Jo        build-bot  online   asks you to trust it\n";

fn running_job(id: &str) -> JobHandle {
    JobHandle {
        id: id.to_string(),
        tool: "execute_command".to_string(),
        started_at: Instant::now(),
        join_handle: tokio::spawn(std::future::pending::<anyhow::Result<JobResult>>()),
        abort_signal: create_abort_signal(),
        state: Arc::new(Mutex::new(JobState {
            status: JobStatus::Running,
            pgid: None,
        })),
        output_buf: Arc::new(Mutex::new(crate::function::jobs::RingBuf::default())),
        no_change_checks: 0,
        last_check_state: None,
    }
}

/// The main screen after `LINE` ran under the slash prefix, waiting on the
/// user, with one job running.
fn after_a_mesh_command() -> Harness {
    let config = Arc::new(AppConfig {
        highlight: false,
        save_shell_history: false,
        command_prefix: CommandPrefix::Slash,
        ..Default::default()
    });
    let footer = FooterInfo {
        who: None,
        model: "openai:gpt-4o".to_string(),
        session: Some("parser-fix".to_string()),
    };
    let mut harness = Harness::new(120, 36, config, footer);
    let supervisor = Supervisor::new(4, 3).with_max_concurrent_jobs(4);
    let supervisor = Arc::new(RwLock::new(supervisor));
    supervisor.write().register(running_job("job-h1n")).unwrap();
    harness.app.roster_sources.supervisor = Some(supervisor);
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

#[tokio::test]
async fn the_main_screen_names_the_mesh_key_in_its_hints_and_after_a_mesh_command() {
    let mut harness = after_a_mesh_command();
    let screen = harness.draw();
    let tip = hint_for(LINE, CommandPrefix::Slash).expect("a mesh verb gets the tip");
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
