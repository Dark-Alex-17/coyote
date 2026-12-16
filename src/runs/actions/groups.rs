//! Adding and removing groups and setting how many runs each starts at
//! once.

use super::{ActionReport, Outcome, OutcomeKind, ReportData, no_group_message};
use crate::runs::engine::Engine;
use crate::runs::model::RunsSnapshot;
use crate::runs::submit::DEFAULT_GROUP;
use anyhow::Result;

pub(super) async fn add(
    engine: &mut Engine,
    name: String,
    parallel: usize,
) -> Result<ActionReport> {
    if let Err(message) = valid_parallel(parallel) {
        return Ok(whole(OutcomeKind::Refused, message));
    }
    let snapshot = engine.snapshot().await?;
    if has_group(&snapshot, &name) {
        return Ok(whole(
            OutcomeKind::Refused,
            format!("group {name} already exists"),
        ));
    }
    engine.group_add(&name, parallel).await?;
    Ok(whole(
        OutcomeKind::Ok,
        format!("Added group {name} (parallel {parallel})"),
    ))
}

/// Removes an empty group other than the default one.
pub(super) async fn remove(engine: &mut Engine, name: String) -> Result<ActionReport> {
    let snapshot = engine.snapshot().await?;
    if let Err(message) = removable(&snapshot, &name) {
        return Ok(whole(OutcomeKind::Refused, message));
    }
    engine.group_remove(&name).await?;
    Ok(whole(OutcomeKind::Ok, format!("Removed group {name}")))
}

pub(super) async fn set_parallel(
    engine: &mut Engine,
    group: String,
    parallel: usize,
) -> Result<ActionReport> {
    if let Err(message) = valid_parallel(parallel) {
        return Ok(whole(OutcomeKind::Refused, message));
    }
    let snapshot = engine.snapshot().await?;
    if !has_group(&snapshot, &group) {
        return Ok(whole(OutcomeKind::Refused, no_group_message(&group)));
    }
    engine.set_parallel(&group, parallel).await?;
    let runs = if parallel == 1 { "run" } else { "runs" };
    Ok(whole(
        OutcomeKind::Ok,
        format!("Group {group} now starts up to {parallel} {runs} at once"),
    ))
}

/// The engine reads a limit of 0 as no limit at all, which no flag offers.
fn valid_parallel(parallel: usize) -> Result<(), String> {
    if parallel == 0 {
        Err("--run-parallel must be at least 1".to_string())
    } else {
        Ok(())
    }
}

/// Why group `name` cannot be removed, if it cannot.
fn removable(snapshot: &RunsSnapshot, name: &str) -> Result<(), String> {
    if name == DEFAULT_GROUP {
        return Err(format!("group {DEFAULT_GROUP} cannot be removed"));
    }
    if !has_group(snapshot, name) {
        return Err(no_group_message(name));
    }
    match snapshot.runs.iter().filter(|run| run.group == name).count() {
        0 => Ok(()),
        1 => Err(format!(
            "group {name} still holds 1 run; remove or clean it first"
        )),
        held => Err(format!(
            "group {name} still holds {held} runs; remove or clean them first"
        )),
    }
}

fn has_group(snapshot: &RunsSnapshot, name: &str) -> bool {
    snapshot.groups.iter().any(|group| group.name == name)
}

fn whole(kind: OutcomeKind, message: String) -> ActionReport {
    ActionReport {
        outcomes: vec![Outcome {
            id: None,
            kind,
            message,
        }],
        data: Some(ReportData::Outcomes),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runs::model::test_support::record;
    use crate::runs::model::{GroupStatus, RunGroup, RunStatus};

    fn group(name: &str) -> RunGroup {
        RunGroup {
            name: name.to_string(),
            status: GroupStatus::Running,
            parallel: 1,
        }
    }

    #[test]
    fn only_an_empty_group_other_than_the_default_can_be_removed() {
        let snapshot = RunsSnapshot {
            groups: vec![
                group("default"),
                group("reviews"),
                group("triage"),
                group("nightly"),
            ],
            runs: vec![
                record(1, "reviews", RunStatus::Success),
                record(2, "triage", RunStatus::Running),
                record(3, "triage", RunStatus::Queued),
            ],
        };

        assert_eq!(removable(&snapshot, "nightly"), Ok(()));
        assert_eq!(
            removable(&snapshot, "default"),
            Err("group default cannot be removed".to_string())
        );
        assert_eq!(
            removable(&snapshot, "reviews"),
            Err("group reviews still holds 1 run; remove or clean it first".to_string())
        );
        assert_eq!(
            removable(&snapshot, "triage"),
            Err("group triage still holds 2 runs; remove or clean them first".to_string())
        );
        assert_eq!(
            removable(&snapshot, "nosuch"),
            Err("no run group nosuch (create it with --run-group-add nosuch)".to_string())
        );
    }
}
