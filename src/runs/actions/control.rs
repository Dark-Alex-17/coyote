//! Starting, pausing, killing, rerunning, removing, stashing, enqueueing
//! and cleaning runs.

use super::{
    ActionReport, Outcome, OutcomeKind, ReportData, no_group_message, no_run_message, queue_run,
};
use crate::runs::engine::{Engine, RunSignal};
use crate::runs::format::SEPARATOR;
use crate::runs::model::{RunId, RunRecord, RunStatus, RunsSnapshot};
use crate::runs::paths::RunsPaths;
use crate::runs::records;
use crate::runs::submit::SubmitRequest;
use anyhow::Result;
use std::collections::HashSet;
use std::time::Duration;
use tokio::time::Instant;

/// How often a kill checks whether its runs have ended.
const KILL_POLL: Duration = Duration::from_millis(150);
/// Added to the kill grace, so a run's wrapper, which waits that grace
/// before it kills its child outright, ends before the kill does it.
const KILL_SLACK: Duration = Duration::from_secs(2);

/// Starts queued and stashed runs and resumes paused ones. With no `ids`,
/// resumes `group`; with `ids`, the group is ignored.
pub(super) async fn start(
    engine: &mut Engine,
    paths: &RunsPaths,
    ids: Vec<RunId>,
    group: Option<String>,
) -> Result<ActionReport> {
    if ids.is_empty() {
        return start_group(engine, paths, group).await;
    }
    let snapshot = engine.snapshot().await?;
    let mut outcomes = Vec::new();
    for id in unique(ids) {
        let Some(run) = find(&snapshot, id) else {
            outcomes.push(not_found(id, &snapshot));
            continue;
        };
        let outcome = match run.status {
            RunStatus::Paused => {
                resume(engine, paths, id).await?;
                ok(id, format!("Resumed run {id}"))
            }
            RunStatus::Queued | RunStatus::Waiting | RunStatus::Stashed => {
                engine.start(&[id]).await?;
                ok(id, format!("Started run {id}"))
            }
            RunStatus::Running => refused(id, format!("run {id} is already running")),
            _ => ended(run),
        };
        outcomes.push(outcome);
    }
    Ok(report(outcomes))
}

/// Resumes the group. Runs paused one by one stay paused: the engine
/// resumes them with the group, so they are paused again.
async fn start_group(
    engine: &mut Engine,
    paths: &RunsPaths,
    group: Option<String>,
) -> Result<ActionReport> {
    let snapshot = engine.snapshot().await?;
    let name = match known_group(&snapshot, group, "--run-start") {
        Ok(name) => name,
        Err(message) => return Ok(whole(OutcomeKind::Refused, message)),
    };
    let paused: Vec<RunId> = snapshot
        .runs
        .iter()
        .filter(|run| run.group == name && run.status == RunStatus::Paused)
        .map(|run| run.id)
        .collect();
    engine.start_group(&name).await?;
    let resumed = engine.snapshot().await?;
    for id in paused {
        if find(&resumed, id).is_some_and(|run| run.status == RunStatus::Running) {
            freeze(engine, paths, id).await?;
        }
    }
    Ok(whole(OutcomeKind::Ok, format!("Resumed group {name}")))
}

/// Freezes running runs. With no `ids`, stops `group` starting new runs
/// and leaves its running runs going; with `ids`, the group is ignored.
pub(super) async fn pause(
    engine: &mut Engine,
    paths: &RunsPaths,
    ids: Vec<RunId>,
    group: Option<String>,
) -> Result<ActionReport> {
    if ids.is_empty() {
        return pause_group(engine, group).await;
    }
    let snapshot = engine.snapshot().await?;
    let mut outcomes = Vec::new();
    for id in unique(ids) {
        let Some(run) = find(&snapshot, id) else {
            outcomes.push(not_found(id, &snapshot));
            continue;
        };
        let outcome = match run.status {
            RunStatus::Running => {
                freeze(engine, paths, id).await?;
                ok(id, format!("Paused run {id}"))
            }
            RunStatus::Paused => refused(id, format!("run {id} is already paused")),
            RunStatus::Queued | RunStatus::Waiting | RunStatus::Stashed => refused(
                id,
                format!(
                    "run {id} is {}; only a running run can be paused",
                    run.status.as_str()
                ),
            ),
            _ => ended(run),
        };
        outcomes.push(outcome);
    }
    Ok(report(outcomes))
}

async fn pause_group(engine: &mut Engine, group: Option<String>) -> Result<ActionReport> {
    let snapshot = engine.snapshot().await?;
    let name = match known_group(&snapshot, group, "--run-pause") {
        Ok(name) => name,
        Err(message) => return Ok(whole(OutcomeKind::Refused, message)),
    };
    engine.pause_group(&name).await?;
    let running: Vec<String> = snapshot
        .runs
        .iter()
        .filter(|run| run.group == name && run.status == RunStatus::Running)
        .map(|run| run.id.to_string())
        .collect();
    let message = match running.as_slice() {
        [] => format!("Paused group {name} (no new runs start)"),
        [id] => format!(
            "Paused group {name} (no new runs start; 1 running run keeps going, --run-pause {id} freezes it)"
        ),
        ids => format!(
            "Paused group {name} (no new runs start; {} running runs keep going, --run-pause {} freezes them)",
            ids.len(),
            ids.join(" ")
        ),
    };
    Ok(whole(OutcomeKind::Ok, message))
}

/// Stops running and paused runs and takes runs that have not started off
/// the queue. With no `ids`, does so for every unfinished run of `group`;
/// with `ids`, the group is ignored.
pub(super) async fn kill(
    engine: &mut Engine,
    paths: &RunsPaths,
    ids: Vec<RunId>,
    group: Option<String>,
) -> Result<ActionReport> {
    let snapshot = engine.snapshot().await?;
    let ids = if ids.is_empty() {
        let name = match known_group(&snapshot, group, "--run-kill") {
            Ok(name) => name,
            Err(message) => return Ok(whole(OutcomeKind::Refused, message)),
        };
        let live: Vec<RunId> = snapshot
            .runs
            .iter()
            .filter(|run| run.group == name && !run.status.is_finished())
            .map(|run| run.id)
            .collect();
        if live.is_empty() {
            return Ok(whole(
                OutcomeKind::Ok,
                format!("Group {name} has no unfinished runs"),
            ));
        }
        live
    } else {
        unique(ids)
    };

    let mut outcomes: Vec<Option<Outcome>> = vec![None; ids.len()];
    let mut unstarted = Vec::new();
    let mut started = Vec::new();
    for (slot, &id) in ids.iter().enumerate() {
        match find(&snapshot, id) {
            None => outcomes[slot] = Some(not_found(id, &snapshot)),
            Some(run) if run.status.is_finished() => outcomes[slot] = Some(ended(run)),
            Some(run) if matches!(run.status, RunStatus::Running | RunStatus::Paused) => {
                started.push((slot, run));
            }
            Some(run) => unstarted.push((slot, run)),
        }
    }

    // Taken off the queue first, so none of them starts in a slot a killed
    // run frees.
    let removable: Vec<RunId> = unstarted.iter().map(|(_, run)| run.id).collect();
    let removed = remove_from_engine(engine, paths, &removable).await?;
    for (slot, run) in unstarted {
        let id = run.id;
        outcomes[slot] = Some(if removed.contains(&id) {
            ok(
                id,
                format!(
                    "Removed from queue run {id} ({}, never started)",
                    run.status.as_str()
                ),
            )
        } else {
            not_removed(id)
        });
    }

    let runs: Vec<&RunRecord> = started.iter().map(|(_, run)| *run).collect();
    stop(engine, paths, &runs).await?;
    for (slot, run) in started {
        outcomes[slot] = Some(ok(run.id, killed_message(run)));
    }
    Ok(report(outcomes.into_iter().flatten().collect()))
}

/// Marks the runs killed and stops them: SIGTERM, which each run's wrapper
/// passes on to its child, then an outright kill of whichever outlives the
/// grace. A paused run is resumed first so it can act on the SIGTERM.
/// Windows has no SIGTERM, so the kill is outright at once.
async fn stop(engine: &mut Engine, paths: &RunsPaths, runs: &[&RunRecord]) -> Result<()> {
    if runs.is_empty() {
        return Ok(());
    }
    let ids: Vec<RunId> = runs.iter().map(|run| run.id).collect();
    for &id in &ids {
        records::mark_killed(paths, id)?;
    }
    if !cfg!(unix) {
        return engine.kill(&ids, None).await;
    }
    let paused: Vec<RunId> = runs
        .iter()
        .filter(|run| run.status == RunStatus::Paused)
        .map(|run| run.id)
        .collect();
    if !paused.is_empty() {
        for &id in &paused {
            signal_child(paths, id, ChildSignal::Continue)?;
        }
        engine.start(&paused).await?;
    }
    engine.kill(&ids, Some(RunSignal::Term)).await?;
    let deadline = Instant::now() + crate::tui::job_kill_grace() + KILL_SLACK;
    loop {
        let snapshot = engine.snapshot().await?;
        let going: Vec<RunId> = ids
            .iter()
            .copied()
            .filter(|&id| find(&snapshot, id).is_some_and(|run| !run.status.is_finished()))
            .collect();
        if going.is_empty() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return engine.kill(&going, None).await;
        }
        tokio::time::sleep(KILL_POLL).await;
    }
}

/// Queues each run again with its stored invocation, in its own group.
pub(super) async fn rerun(
    engine: &mut Engine,
    paths: &RunsPaths,
    ids: Vec<RunId>,
) -> Result<ActionReport> {
    let snapshot = engine.snapshot().await?;
    let mut outcomes = Vec::new();
    for id in unique(ids) {
        let Some(run) = find(&snapshot, id) else {
            outcomes.push(not_found(id, &snapshot));
            continue;
        };
        let Some(meta) = records::read_meta(paths, id)? else {
            outcomes.push(refused(id, format!("run {id} has no record to rerun")));
            continue;
        };
        let request = SubmitRequest {
            group: run.group.clone(),
            ..SubmitRequest::from_meta(&meta, records::read_stdin(paths, id)?)
        };
        match queue_run(paths, request, Some(id)).await? {
            Ok((record, _)) => outcomes.push(ok(
                id,
                format!(
                    "Queued run {} in group {} (rerun of {id})",
                    record.id, record.group
                ),
            )),
            Err(refusals) => outcomes.extend(refusals),
        }
    }
    Ok(report(outcomes))
}

/// Removes runs that are not running or paused, with their records and
/// logs.
pub(super) async fn remove(
    engine: &mut Engine,
    paths: &RunsPaths,
    ids: Vec<RunId>,
) -> Result<ActionReport> {
    let snapshot = engine.snapshot().await?;
    let ids = unique(ids);
    let removable: Vec<RunId> = ids
        .iter()
        .copied()
        .filter(|&id| {
            find(&snapshot, id)
                .is_some_and(|run| !matches!(run.status, RunStatus::Running | RunStatus::Paused))
        })
        .collect();
    let removed = remove_from_engine(engine, paths, &removable).await?;
    let outcomes = ids
        .into_iter()
        .map(|id| match find(&snapshot, id) {
            None => not_found(id, &snapshot),
            Some(run) if matches!(run.status, RunStatus::Running | RunStatus::Paused) => refused(
                id,
                format!(
                    "run {id} is {}; kill it first (--run-kill {id})",
                    run.status.as_str()
                ),
            ),
            Some(_) if removed.contains(&id) => ok(id, format!("Removed run {id}")),
            Some(_) => not_removed(id),
        })
        .collect();
    Ok(report(outcomes))
}

/// Removes `ids` from the engine, which deletes their logs, and deletes the
/// records of those it removed. The engine keeps a run that another run
/// waits on.
async fn remove_from_engine(
    engine: &mut Engine,
    paths: &RunsPaths,
    ids: &[RunId],
) -> Result<HashSet<RunId>> {
    if ids.is_empty() {
        return Ok(HashSet::new());
    }
    engine.remove(ids).await?;
    let snapshot = engine.snapshot().await?;
    let removed: HashSet<RunId> = ids
        .iter()
        .copied()
        .filter(|&id| find(&snapshot, id).is_none())
        .collect();
    for &id in &removed {
        records::remove(paths, id)?;
    }
    Ok(removed)
}

pub(super) async fn stash(engine: &mut Engine, ids: Vec<RunId>) -> Result<ActionReport> {
    let snapshot = engine.snapshot().await?;
    let mut outcomes = Vec::new();
    for id in unique(ids) {
        let outcome = match find(&snapshot, id) {
            None => not_found(id, &snapshot),
            Some(run) if run.status == RunStatus::Queued => {
                engine.stash(&[id]).await?;
                ok(id, format!("Stashed run {id}"))
            }
            Some(run) if run.status.is_finished() => ended(run),
            Some(run) => refused(
                id,
                format!(
                    "run {id} is {}; only a queued run can be stashed",
                    run.status.as_str()
                ),
            ),
        };
        outcomes.push(outcome);
    }
    Ok(report(outcomes))
}

pub(super) async fn enqueue(engine: &mut Engine, ids: Vec<RunId>) -> Result<ActionReport> {
    let snapshot = engine.snapshot().await?;
    let mut outcomes = Vec::new();
    for id in unique(ids) {
        let outcome = match find(&snapshot, id) {
            None => not_found(id, &snapshot),
            Some(run) if run.status == RunStatus::Stashed => {
                engine.enqueue(&[id]).await?;
                ok(id, format!("Enqueued run {id}"))
            }
            Some(run) if run.status.is_finished() => ended(run),
            Some(run) => refused(
                id,
                format!(
                    "run {id} is {}; only a stashed run can be enqueued",
                    run.status.as_str()
                ),
            ),
        };
        outcomes.push(outcome);
    }
    Ok(report(outcomes))
}

/// Removes every finished run, of `group` only when given, with their
/// records and logs. The engine keeps a run that another run waits on.
pub(super) async fn clean(
    engine: &mut Engine,
    paths: &RunsPaths,
    group: Option<String>,
) -> Result<ActionReport> {
    let snapshot = engine.snapshot().await?;
    let groups: Vec<String> = match &group {
        Some(name) if !has_group(&snapshot, name) => {
            return Ok(whole(OutcomeKind::Refused, no_group_message(name)));
        }
        Some(name) => vec![name.clone()],
        None => snapshot
            .groups
            .iter()
            .map(|group| group.name.clone())
            .collect(),
    };
    let finished: Vec<RunId> = snapshot
        .runs
        .iter()
        .filter(|run| run.status.is_finished() && groups.contains(&run.group))
        .map(|run| run.id)
        .collect();
    for name in &groups {
        engine.clean(name).await?;
    }
    let cleaned = engine.snapshot().await?;
    let mut removed = 0;
    for id in finished {
        if find(&cleaned, id).is_none() {
            records::remove(paths, id)?;
            removed += 1;
        }
    }
    let runs = if removed == 1 { "run" } else { "runs" };
    let message = match group {
        Some(name) => format!("Removed {removed} finished {runs} in group {name}"),
        None => format!("Removed {removed} finished {runs}"),
    };
    Ok(whole(OutcomeKind::Ok, message))
}

async fn resume(engine: &mut Engine, paths: &RunsPaths, id: RunId) -> Result<()> {
    signal_child(paths, id, ChildSignal::Continue)?;
    engine.start(&[id]).await
}

async fn freeze(engine: &mut Engine, paths: &RunsPaths, id: RunId) -> Result<()> {
    engine.pause(&[id]).await?;
    signal_child(paths, id, ChildSignal::Stop)
}

#[derive(Clone, Copy)]
enum ChildSignal {
    Stop,
    Continue,
}

/// Signals the process group of the run's child, which the wrapper put in
/// a group of its own, out of reach of the engine's pause. A run with no
/// recorded group has no child to signal.
#[cfg(unix)]
fn signal_child(paths: &RunsPaths, id: RunId, signal: ChildSignal) -> Result<()> {
    use anyhow::Context;

    let Some(pgid) = records::read_child_pgid(paths, id)? else {
        return Ok(());
    };
    // SAFETY: getpgrp takes no arguments and always succeeds.
    let own = unsafe { libc::getpgrp() };
    let group = child_group(pgid, own).with_context(|| {
        format!("Run {id} records the process group {pgid}, which is not a run child's")
    })?;
    let signal = match signal {
        ChildSignal::Stop => libc::SIGSTOP,
        ChildSignal::Continue => libc::SIGCONT,
    };
    // SAFETY: killpg only sends a signal, and `child_group` refused the
    // groups that cannot be a run child's.
    if unsafe { libc::killpg(group, signal) } != 0 {
        let error = std::io::Error::last_os_error();
        // The child ended after the wrapper recorded its group.
        if error.raw_os_error() != Some(libc::ESRCH) {
            return Err(error).with_context(|| format!("Failed to signal the child of run {id}"));
        }
    }
    Ok(())
}

/// Windows has no process groups to signal: the engine's pause suspends
/// the whole process tree.
#[cfg(not(unix))]
fn signal_child(_paths: &RunsPaths, _id: RunId, _signal: ChildSignal) -> Result<()> {
    Ok(())
}

/// `pgid` as a group to signal, or `None` for one that is never a run
/// child's: 0 is the caller's own group, 1 is init's, and `own` is
/// Coyote's.
#[cfg(unix)]
fn child_group(pgid: u32, own: libc::pid_t) -> Option<libc::pid_t> {
    let group = libc::pid_t::try_from(pgid).ok()?;
    (group > 1 && group != own).then_some(group)
}

/// `ids` in order, each once.
fn unique(ids: Vec<RunId>) -> Vec<RunId> {
    let mut seen = HashSet::new();
    ids.into_iter().filter(|&id| seen.insert(id)).collect()
}

fn find(snapshot: &RunsSnapshot, id: RunId) -> Option<&RunRecord> {
    snapshot.runs.iter().find(|run| run.id == id)
}

fn has_group(snapshot: &RunsSnapshot, name: &str) -> bool {
    snapshot.groups.iter().any(|group| group.name == name)
}

/// The name of `group` when it exists, or why `flag` is refused.
fn known_group(
    snapshot: &RunsSnapshot,
    group: Option<String>,
    flag: &str,
) -> Result<String, String> {
    match group {
        Some(name) if has_group(snapshot, &name) => Ok(name),
        Some(name) => Err(no_group_message(&name)),
        None => Err(format!("{flag} needs run ids or --run-group")),
    }
}

/// `Killed run 51 (<group><SEPARATOR><label>)`, or `(<group>)` when the run
/// has no label.
fn killed_message(run: &RunRecord) -> String {
    match &run.label {
        Some(label) => format!("Killed run {} ({}{SEPARATOR}{label})", run.id, run.group),
        None => format!("Killed run {} ({})", run.id, run.group),
    }
}

fn report(outcomes: Vec<Outcome>) -> ActionReport {
    ActionReport {
        outcomes,
        data: Some(ReportData::Outcomes),
    }
}

fn whole(kind: OutcomeKind, message: String) -> ActionReport {
    report(vec![Outcome {
        id: None,
        kind,
        message,
    }])
}

fn ok(id: RunId, message: String) -> Outcome {
    Outcome {
        id: Some(id),
        kind: OutcomeKind::Ok,
        message,
    }
}

fn refused(id: RunId, message: String) -> Outcome {
    Outcome {
        id: Some(id),
        kind: OutcomeKind::Refused,
        message,
    }
}

fn not_found(id: RunId, snapshot: &RunsSnapshot) -> Outcome {
    Outcome {
        id: Some(id),
        kind: OutcomeKind::NotFound,
        message: no_run_message(id, snapshot),
    }
}

fn ended(run: &RunRecord) -> Outcome {
    refused(
        run.id,
        format!("run {} already ended ({})", run.id, run.status.as_str()),
    )
}

fn not_removed(id: RunId) -> Outcome {
    refused(
        id,
        format!("run {id} was not removed; remove the runs that wait on it first"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runs::model::test_support::record;
    use crate::runs::model::{GroupStatus, RunGroup};

    #[cfg(unix)]
    #[test]
    fn only_a_group_that_can_be_a_run_childs_is_signalled() {
        let own = 4242;

        assert_eq!(child_group(0, own), None);
        assert_eq!(child_group(1, own), None);
        assert_eq!(child_group(4242, own), None);
        assert_eq!(child_group(u32::MAX, own), None);
        assert_eq!(child_group(2, own), Some(2));
        assert_eq!(child_group(31337, own), Some(31337));
    }

    #[test]
    fn the_killed_line_names_the_group_and_the_label_when_there_is_one() {
        let plain = record(51, "reviews", RunStatus::Running);
        let labelled = RunRecord {
            label: Some("example-api/pr:1690#alicedev@9c1e2a7b".to_string()),
            ..plain.clone()
        };

        assert_eq!(killed_message(&plain), "Killed run 51 (reviews)");
        assert_eq!(
            killed_message(&labelled),
            "Killed run 51 (reviews \u{b7} example-api/pr:1690#alicedev@9c1e2a7b)"
        );
    }

    #[test]
    fn repeated_ids_count_once_in_their_first_place() {
        assert_eq!(
            unique(vec![RunId(3), RunId(1), RunId(3), RunId(2), RunId(1)]),
            vec![RunId(3), RunId(1), RunId(2)]
        );
    }

    #[test]
    fn a_group_action_needs_ids_or_a_group_that_exists() {
        let snapshot = RunsSnapshot {
            groups: vec![RunGroup {
                name: "reviews".to_string(),
                status: GroupStatus::Running,
                parallel: 1,
            }],
            runs: Vec::new(),
        };

        assert_eq!(
            known_group(&snapshot, Some("reviews".to_string()), "--run-kill"),
            Ok("reviews".to_string())
        );
        assert_eq!(
            known_group(&snapshot, Some("nightly".to_string()), "--run-kill"),
            Err("no run group nightly (create it with --run-group-add nightly)".to_string())
        );
        assert_eq!(
            known_group(&snapshot, None, "--run-pause"),
            Err("--run-pause needs run ids or --run-group".to_string())
        );
    }
}
