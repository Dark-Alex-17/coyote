//! Printing, following and waiting on a run's log.

use super::ActionReport;
use crate::runs::engine::Engine;
use crate::runs::model::RunId;
use anyhow::Result;

pub(super) async fn log(
    _engine: &mut Engine,
    _id: RunId,
    _lines: Option<usize>,
) -> Result<ActionReport> {
    todo!("printing a run's log") // replaced by printing a run's log; debris-exempt
}

pub(super) async fn follow(_engine: &mut Engine, _id: RunId) -> Result<ActionReport> {
    todo!("following a run's log") // replaced by following a run's log; debris-exempt
}

pub(super) async fn wait(
    _engine: &mut Engine,
    _ids: Vec<RunId>,
    _group: Option<String>,
) -> Result<ActionReport> {
    todo!("waiting on runs") // replaced by waiting on runs; debris-exempt
}
