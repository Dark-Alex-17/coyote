//! The runs flags of the command line.

use super::actions::{self, OutcomeKind, RunsAction};
use super::paths::RunsPaths;
use crate::cli::Cli;
use crate::utils::NO_COLOR;
use anyhow::Result;

/// True when `cli` asks for a runs action. Main handles those before stdin
/// and lets them through the `--json` prompt check. `--run` is tested
/// first, so this never reads the piped input `--run` keeps.
pub(crate) fn is_runs_invocation(cli: &Cli) -> bool {
    cli.run || matches!(RunsAction::from_cli(cli), Ok(Some(_)))
}

/// Performs the runs action `cli` asks for and returns the exit code: 0 when
/// every run it named was found and acted on, 1 otherwise. `None` when `cli`
/// asks for no runs action, so main carries on.
pub(crate) async fn handle(cli: &Cli) -> Result<Option<i32>> {
    let Some(action) = RunsAction::from_cli(cli)? else {
        return Ok(None);
    };
    let report = actions::perform(&RunsPaths::resolve(), action).await?;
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
        report.text(!*NO_COLOR)
    };
    if let Some(data) = data {
        println!("{data}");
    }
    Ok(Some(report.exit_code()))
}
