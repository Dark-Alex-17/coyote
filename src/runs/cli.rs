//! The runs flags of the command line.

use super::actions::{self, RunsAction};
use super::format::{Line, report_lines};
use super::paths::RunsPaths;
use crate::cli::Cli;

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
    for line in report_lines(&report, cli.json) {
        match line {
            Line::Out(text) => println!("{text}"),
            Line::Err(text) => eprintln!("{text}"),
        }
    }
    Some(report.exit_code())
}

fn fail(err: &anyhow::Error) -> i32 {
    eprintln!("error: {err:#}");
    1
}
