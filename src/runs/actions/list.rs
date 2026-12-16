//! Listing runs and showing one.

use super::ActionReport;
use crate::runs::engine::Engine;
use crate::runs::model::RunId;
use anyhow::Result;

pub(super) async fn list(
    _engine: &mut Engine,
    _group: Option<String>,
    _all: bool,
) -> Result<ActionReport> {
    todo!("run listing") // replaced by the run listing; debris-exempt
}

pub(super) async fn show(_engine: &mut Engine, _id: RunId) -> Result<ActionReport> {
    todo!("showing a run") // replaced by showing a run; debris-exempt
}
