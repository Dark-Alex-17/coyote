//! Adding and removing groups and setting how many runs each starts at
//! once.

use super::ActionReport;
use crate::runs::engine::Engine;
use anyhow::Result;

pub(super) async fn add(
    _engine: &mut Engine,
    _name: String,
    _parallel: usize,
) -> Result<ActionReport> {
    todo!("adding a run group") // replaced by group control; debris-exempt
}

pub(super) async fn remove(_engine: &mut Engine, _name: String) -> Result<ActionReport> {
    todo!("removing a run group") // replaced by group control; debris-exempt
}

pub(super) async fn set_parallel(
    _engine: &mut Engine,
    _group: String,
    _parallel: usize,
) -> Result<ActionReport> {
    todo!("setting a group's parallel limit") // replaced by group control; debris-exempt
}
