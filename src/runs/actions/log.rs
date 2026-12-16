//! Printing, following and waiting on a run's log.

use super::{ActionReport, Outcome, OutcomeKind, no_run_message};
use crate::runs::engine::Engine;
use crate::runs::log::{self as run_log, POLL_INTERVAL};
use crate::runs::model::{RunId, RunRecord, RunStatus, RunsSnapshot};
use crate::utils::NO_COLOR;
use anyhow::{Context, Result};
use std::io;

pub(super) async fn log(
    engine: &mut Engine,
    id: RunId,
    lines: Option<usize>,
) -> Result<ActionReport> {
    let snapshot = engine.snapshot().await?;
    let Some(record) = snapshot.runs.iter().find(|run| run.id == id) else {
        return Ok(not_found(id, &snapshot));
    };
    run_log::write_log(record, lines, !*NO_COLOR, &mut io::stdout())?;
    Ok(written())
}

/// Ctrl+C detaches: the run goes on.
pub(super) async fn follow(engine: &mut Engine, id: RunId) -> Result<ActionReport> {
    let snapshot = engine.snapshot().await?;
    if !snapshot.runs.iter().any(|run| run.id == id) {
        return Ok(not_found(id, &snapshot));
    }
    let log_path = engine.follow_log_path(id).await?;
    run_log::follow(
        &log_path,
        async || current_record(engine, id).await,
        interrupted(),
        !*NO_COLOR,
        &mut io::stdout(),
    )
    .await?;
    Ok(written())
}

/// Waits for `ids`, or with none for every unfinished run of `group`, and
/// reports how each ended. A run that did not succeed, a missing one and,
/// after Ctrl+C, one still going each fail the report.
pub(super) async fn wait(
    engine: &mut Engine,
    ids: Vec<RunId>,
    group: Option<String>,
) -> Result<ActionReport> {
    let mut snapshot = engine.snapshot().await?;
    let ids = if !ids.is_empty() {
        ids
    } else {
        match group {
            Some(group) if snapshot.groups.iter().any(|known| known.name == group) => snapshot
                .runs
                .iter()
                .filter(|run| run.group == group && !run.status.is_finished())
                .map(|run| run.id)
                .collect(),
            Some(group) => {
                return Ok(ActionReport::failed(
                    None,
                    OutcomeKind::Refused,
                    format!("no run group {group}"),
                ));
            }
            None => {
                return Ok(ActionReport::failed(
                    None,
                    OutcomeKind::Refused,
                    "--run-wait needs run ids or --run-group".to_string(),
                ));
            }
        }
    };

    let mut outcomes: Vec<Option<Outcome>> = vec![None; ids.len()];
    let mut abort = std::pin::pin!(interrupted());
    loop {
        for (outcome, &id) in outcomes.iter_mut().zip(&ids) {
            if outcome.is_none() {
                *outcome = match snapshot.runs.iter().find(|run| run.id == id) {
                    Some(run) => ended(run),
                    None => Some(not_found_outcome(id, &snapshot)),
                };
            }
        }
        if outcomes.iter().all(Option::is_some) {
            break;
        }
        tokio::select! {
            () = &mut abort => {
                for (outcome, &id) in outcomes.iter_mut().zip(&ids) {
                    outcome.get_or_insert_with(|| Outcome {
                        id: Some(id),
                        kind: OutcomeKind::Refused,
                        message: format!("stopped waiting for run {id}"),
                    });
                }
                break;
            }
            next = async {
                tokio::time::sleep(POLL_INTERVAL).await;
                engine.snapshot().await
            } => snapshot = next?,
        }
    }
    Ok(ActionReport {
        outcomes: outcomes.into_iter().flatten().collect(),
        data: None,
    })
}

fn ended(run: &RunRecord) -> Option<Outcome> {
    let message = run_log::ended_text(run)?;
    let kind = if run.status == RunStatus::Success {
        OutcomeKind::Ok
    } else {
        OutcomeKind::Refused
    };
    Some(Outcome {
        id: Some(run.id),
        kind,
        message,
    })
}

async fn current_record(engine: &mut Engine, id: RunId) -> Result<RunRecord> {
    engine
        .snapshot()
        .await?
        .runs
        .into_iter()
        .find(|run| run.id == id)
        .with_context(|| format!("Run {id} was removed while its log was followed"))
}

/// Completes on Ctrl+C, or never when the listener cannot be installed.
async fn interrupted() {
    if tokio::signal::ctrl_c().await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// What was printed is the whole result.
fn written() -> ActionReport {
    ActionReport {
        outcomes: Vec::new(),
        data: None,
    }
}

fn not_found_outcome(id: RunId, snapshot: &RunsSnapshot) -> Outcome {
    Outcome {
        id: Some(id),
        kind: OutcomeKind::NotFound,
        message: no_run_message(id, snapshot),
    }
}

fn not_found(id: RunId, snapshot: &RunsSnapshot) -> ActionReport {
    ActionReport {
        outcomes: vec![not_found_outcome(id, snapshot)],
        data: None,
    }
}
