//! The runs flags of the command line.

use super::actions::{self, OutcomeKind, RunsAction};
use super::paths::RunsPaths;
use crate::cli::Cli;
use crate::utils::NO_COLOR;
use is_terminal::IsTerminal;

/// Performs the runs action `cli` asks for and returns the exit code: 0 when
/// every run it named was found and acted on, 1 otherwise, including when the
/// action cannot be built or performed. `None` when `cli` asks for no runs
/// action, so main carries on.
pub(crate) async fn handle(cli: &Cli) -> Option<i32> {
    let action = match RunsAction::from_cli(cli) {
        Ok(Some(action)) => action,
        Ok(None) => return None,
        Err(err) => return Some(fail(&err)),
    };
    let report = match actions::perform(&RunsPaths::resolve(), action).await {
        Ok(report) => report,
        Err(err) => return Some(fail(&err)),
    };
    for outcome in &report.outcomes {
        match outcome.kind {
            OutcomeKind::Ok if !cli.json => println!("{}", outcome.message),
            OutcomeKind::Ok => {}
            OutcomeKind::Refused | OutcomeKind::NotFound => {
                eprintln!("error: {}", outcome.message);
            }
        }
    }
    let data = if cli.json {
        report.json()
    } else {
        let width = std::io::stdout()
            .is_terminal()
            .then(crossterm::terminal::size)
            .and_then(Result::ok)
            .map(|(columns, _)| usize::from(columns));
        report.text(!*NO_COLOR, width)
    };
    if let Some(data) = data {
        println!("{data}");
    }
    Some(report.exit_code())
}

fn fail(err: &anyhow::Error) -> i32 {
    eprintln!("error: {err:#}");
    1
}
