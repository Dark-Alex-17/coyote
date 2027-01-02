//! Installing and removing the login item that starts the runs daemon.

use super::{ActionReport, Outcome, OutcomeKind, ReportData};
use crate::runs::engine::Engine;
use crate::runs::login::{self, DaemonState, LoginItem, Platform};
use crate::runs::paths::RunsPaths;
use anyhow::Result;

/// Registers the login item and leaves a daemon serving: the one already
/// running, or one the item or this call starts.
pub(super) async fn install(paths: &RunsPaths) -> Result<ActionReport> {
    let state = DaemonState::of(paths).await;
    let item = LoginItem::current()?;
    let installed = login::install(login::runner().as_mut(), &Platform::current(), &item, state)?;
    if installed.start_daemon {
        Engine::connect_or_start(paths).await?;
    }
    Ok(report(installed.lines))
}

pub(super) async fn uninstall(paths: &RunsPaths) -> Result<ActionReport> {
    let state = DaemonState::of(paths).await;
    let lines = login::uninstall(
        login::runner().as_mut(),
        &Platform::current(),
        &login::home_dir()?,
        state,
    )?;
    Ok(report(lines))
}

fn report(lines: Vec<String>) -> ActionReport {
    ActionReport {
        outcomes: lines
            .into_iter()
            .map(|message| Outcome {
                id: None,
                kind: OutcomeKind::Ok,
                message,
            })
            .collect(),
        data: Some(ReportData::Outcomes),
    }
}
