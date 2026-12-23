//! Adding and removing groups and setting how many runs each starts at
//! once.

use super::{ActionReport, Outcome, OutcomeKind, ReportData, no_group_message};
use crate::runs::engine::Engine;
use crate::runs::model::RunsSnapshot;
use crate::runs::paths::RunsPaths;
use crate::runs::submit::DEFAULT_GROUP;
use anyhow::{Error, Result};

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

/// Creates the group with `initial_parallel` when it is missing. An existing
/// group keeps its limit, so a limit changed since creation is not undone.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "called by the worker's runs bridge")
)]
pub(crate) async fn ensure_group(
    paths: &RunsPaths,
    name: &str,
    initial_parallel: usize,
) -> Result<()> {
    valid_parallel(initial_parallel).map_err(Error::msg)?;
    let mut engine = Engine::connect_or_start(paths).await?;
    if has_group(&engine.snapshot().await?, name) {
        return Ok(());
    }
    match engine.group_add(name, initial_parallel).await {
        Ok(()) => Ok(()),
        Err(_) if has_group(&engine.snapshot().await?, name) => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "called by the worker's runs bridge")
)]
pub(crate) async fn set_group_parallel(
    paths: &RunsPaths,
    name: &str,
    parallel: usize,
) -> Result<()> {
    valid_parallel(parallel).map_err(Error::msg)?;
    Engine::connect_or_start(paths)
        .await?
        .set_parallel(name, parallel)
        .await
}

/// True when the group was removed. A group that is missing, the default
/// one, or holds runs is kept and gives false, including when a run lands
/// in it between the check and the removal.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "called by the worker's runs bridge")
)]
pub(crate) async fn remove_group_if_empty(paths: &RunsPaths, name: &str) -> Result<bool> {
    let mut engine = Engine::connect_or_start(paths).await?;
    if removable(&engine.snapshot().await?, name).is_err() {
        return Ok(false);
    }
    match engine.group_remove(name).await {
        Ok(()) => Ok(true),
        Err(error) => match removable(&engine.snapshot().await?, name) {
            Ok(()) => Err(error),
            Err(_) => Ok(false),
        },
    }
}

/// The engine reads a limit of 0 as no limit at all, which no flag offers.
fn valid_parallel(parallel: usize) -> Result<(), String> {
    if parallel == 0 {
        Err("--run-parallel must be at least 1".to_string())
    } else {
        Ok(())
    }
}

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
    use crate::runs::actions::tests::record_test_daemon_version;
    use crate::runs::engine::AddSpec;
    use crate::runs::engine::test_daemon::TestDaemon;
    use crate::runs::model::RunId;
    use crate::runs::model::test_support::record;
    use crate::runs::model::{GroupStatus, RunGroup, RunStatus};
    use std::collections::HashMap;

    fn group(name: &str) -> RunGroup {
        RunGroup {
            name: name.to_string(),
            status: GroupStatus::Running,
            parallel: 1,
        }
    }

    async fn test_daemon() -> TestDaemon {
        let daemon = TestDaemon::start().await;
        record_test_daemon_version(daemon.paths());
        daemon
    }

    async fn parallel_of(paths: &RunsPaths, name: &str) -> Option<usize> {
        let mut engine = Engine::connect(paths).await.unwrap();
        engine
            .snapshot()
            .await
            .unwrap()
            .groups
            .into_iter()
            .find(|group| group.name == name)
            .map(|group| group.parallel)
    }

    #[tokio::test]
    async fn ensure_group_creates_a_missing_group_with_the_initial_limit() {
        let daemon = test_daemon().await;
        let paths = daemon.paths();

        ensure_group(paths, "alice", 3).await.unwrap();

        assert_eq!(parallel_of(paths, "alice").await, Some(3));
    }

    #[tokio::test]
    async fn ensure_group_leaves_an_existing_groups_limit_alone() {
        let daemon = test_daemon().await;
        let paths = daemon.paths();
        ensure_group(paths, "alice", 3).await.unwrap();

        ensure_group(paths, "alice", 5).await.unwrap();

        assert_eq!(parallel_of(paths, "alice").await, Some(3));
    }

    #[tokio::test]
    async fn overlapping_ensure_group_calls_for_one_new_group_all_succeed() {
        let daemon = test_daemon().await;
        let paths = daemon.paths();

        let results = tokio::join!(
            ensure_group(paths, "alice", 2),
            ensure_group(paths, "alice", 2),
            ensure_group(paths, "alice", 2),
            ensure_group(paths, "alice", 2),
        );

        results.0.unwrap();
        results.1.unwrap();
        results.2.unwrap();
        results.3.unwrap();
        assert_eq!(parallel_of(paths, "alice").await, Some(2));
    }

    #[tokio::test]
    async fn a_zero_limit_is_refused_and_creates_nothing() {
        let daemon = test_daemon().await;
        let paths = daemon.paths();

        assert!(ensure_group(paths, "alice", 0).await.is_err());
        assert_eq!(parallel_of(paths, "alice").await, None);
        ensure_group(paths, "alice", 2).await.unwrap();
        assert!(set_group_parallel(paths, "alice", 0).await.is_err());
        assert_eq!(parallel_of(paths, "alice").await, Some(2));
    }

    #[tokio::test]
    async fn set_group_parallel_changes_the_limit_and_fails_for_a_missing_group() {
        let daemon = test_daemon().await;
        let paths = daemon.paths();
        ensure_group(paths, "alice", 1).await.unwrap();

        set_group_parallel(paths, "alice", 4).await.unwrap();

        assert_eq!(parallel_of(paths, "alice").await, Some(4));
        assert!(set_group_parallel(paths, "nosuch", 2).await.is_err());
    }

    #[tokio::test]
    async fn remove_group_if_empty_removes_only_an_empty_group() {
        let daemon = test_daemon().await;
        let paths = daemon.paths();
        ensure_group(paths, "alice", 1).await.unwrap();
        ensure_group(paths, "bob", 1).await.unwrap();
        let stashed = AddSpec {
            run_id: RunId(1),
            envs: HashMap::new(),
            group: "bob".to_string(),
            label: None,
            priority: None,
            enqueue_at: None,
            stashed: true,
            start_immediately: false,
            dependencies: Vec::new(),
            cwd: paths.dir().to_path_buf(),
        };
        let mut engine = Engine::connect(paths).await.unwrap();
        engine.add_with_command(stashed, "true").await.unwrap();

        assert!(remove_group_if_empty(paths, "alice").await.unwrap());
        assert_eq!(parallel_of(paths, "alice").await, None);
        assert!(!remove_group_if_empty(paths, "alice").await.unwrap());
        assert!(!remove_group_if_empty(paths, "bob").await.unwrap());
        assert_eq!(parallel_of(paths, "bob").await, Some(1));
        assert!(!remove_group_if_empty(paths, DEFAULT_GROUP).await.unwrap());
        assert!(parallel_of(paths, DEFAULT_GROUP).await.is_some());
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
