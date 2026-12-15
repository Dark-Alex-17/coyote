//! The runs flags of the command line.

use super::engine::Engine;
use super::format;
use super::paths::RunsPaths;
use crate::cli::Cli;
use crate::utils::NO_COLOR;
use anyhow::Result;

/// True when `cli` asks for a runs flag. None of them reads a prompt, so
/// main handles them before stdin and lets them through the `--json`
/// prompt check.
pub(crate) fn is_runs_invocation(cli: &Cli) -> bool {
    cli.list_run_groups
}

/// False when `cli` asks for no runs flag, so main carries on.
pub(crate) async fn handle(cli: &Cli) -> Result<bool> {
    if !is_runs_invocation(cli) {
        return Ok(false);
    }
    let mut engine = Engine::connect_or_start(&RunsPaths::resolve()).await?;
    let groups = engine.groups().await?;
    if cli.json {
        println!("{}", format::groups_json(&groups));
    } else {
        println!("{}", format::groups_table(&groups, !*NO_COLOR));
    }
    Ok(true)
}
