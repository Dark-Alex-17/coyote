//! Starting, pausing, killing, rerunning, removing, stashing, enqueueing
//! and cleaning runs.

use super::ActionReport;
use crate::runs::engine::Engine;
use crate::runs::model::RunId;
use anyhow::Result;

pub(super) async fn start(
    _engine: &mut Engine,
    _ids: Vec<RunId>,
    _group: Option<String>,
) -> Result<ActionReport> {
    todo!("starting runs") // replaced by run control; debris-exempt
}

pub(super) async fn pause(
    _engine: &mut Engine,
    _ids: Vec<RunId>,
    _group: Option<String>,
) -> Result<ActionReport> {
    todo!("pausing runs") // replaced by run control; debris-exempt
}

pub(super) async fn kill(
    _engine: &mut Engine,
    _ids: Vec<RunId>,
    _group: Option<String>,
) -> Result<ActionReport> {
    todo!("killing runs") // replaced by run control; debris-exempt
}

pub(super) async fn rerun(_engine: &mut Engine, _ids: Vec<RunId>) -> Result<ActionReport> {
    todo!("rerunning runs") // replaced by run control; debris-exempt
}

pub(super) async fn remove(_engine: &mut Engine, _ids: Vec<RunId>) -> Result<ActionReport> {
    todo!("removing runs") // replaced by run control; debris-exempt
}

pub(super) async fn stash(_engine: &mut Engine, _ids: Vec<RunId>) -> Result<ActionReport> {
    todo!("stashing runs") // replaced by run control; debris-exempt
}

pub(super) async fn enqueue(_engine: &mut Engine, _ids: Vec<RunId>) -> Result<ActionReport> {
    todo!("enqueueing runs") // replaced by run control; debris-exempt
}

pub(super) async fn clean(_engine: &mut Engine, _group: Option<String>) -> Result<ActionReport> {
    todo!("cleaning finished runs") // replaced by run control; debris-exempt
}
