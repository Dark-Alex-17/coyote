//! Starting, pausing, killing, rerunning, removing, stashing, enqueueing
//! and cleaning runs.

use super::{
    ActionReport, Outcome, OutcomeKind, ReportData, no_group_message, no_run_message, queue_run,
};
use crate::runs::engine::{Engine, RunSignal};
use crate::runs::format::SEPARATOR;
use crate::runs::model::{RunId, RunRecord, RunStatus, RunsSnapshot};
use crate::runs::paths::RunsPaths;
use crate::runs::records::{self, RunMeta};
use crate::runs::submit::{EnvBase, SubmitRequest};
use anyhow::Result;
use std::collections::HashSet;
use std::time::Duration;
use tokio::time::Instant;

/// How often a kill checks whether its runs have ended.
const KILL_POLL: Duration = Duration::from_millis(150);
/// Added to the kill grace, so a run's wrapper, which waits that grace
/// before it kills its child outright, ends before the kill does it.
const KILL_SLACK: Duration = Duration::from_secs(2);
/// How long a pause waits for the wrapper of a run that has just started
/// to record its child's process group.
#[cfg(unix)]
const CHILD_WAIT: Duration = Duration::from_secs(2);
#[cfg(unix)]
const CHILD_POLL: Duration = Duration::from_millis(50);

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
            RunStatus::Paused => settled(
                id,
                resume(engine, paths, id).await,
                format!("Resumed run {id}"),
            ),
            RunStatus::Queued | RunStatus::Waiting | RunStatus::Stashed => {
                settled(id, engine.start(&[id]).await, format!("Started run {id}"))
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
    let mut outcomes = vec![Outcome {
        id: None,
        kind: OutcomeKind::Ok,
        message: format!("Resumed group {name}"),
    }];
    for id in paused {
        if find(&resumed, id).is_some_and(|run| run.status == RunStatus::Running) {
            let outcome = freeze(engine, paths, id).await;
            if outcome.kind != OutcomeKind::Ok {
                outcomes.push(outcome);
            }
        }
    }
    Ok(report(outcomes))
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
            RunStatus::Running => freeze(engine, paths, id).await,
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
    let removals: Vec<(RunId, String)> = unstarted
        .iter()
        .map(|(_, run)| {
            let message = format!(
                "Removed from queue run {} ({}, never started)",
                run.id,
                run.status.as_str()
            );
            (run.id, message)
        })
        .collect();
    let removed = remove_runs(engine, paths, removals).await;
    for ((slot, _), outcome) in unstarted.into_iter().zip(removed) {
        outcomes[slot] = Some(outcome);
    }

    let runs: Vec<&RunRecord> = started.iter().map(|(_, run)| *run).collect();
    let stopped = match stop(engine, paths, &runs).await {
        Ok(stopped) => stopped,
        Err(err) => runs.iter().map(|run| failed(run.id, &err)).collect(),
    };
    for ((slot, _), outcome) in started.into_iter().zip(stopped) {
        outcomes[slot] = Some(outcome);
    }
    Ok(report(outcomes.into_iter().flatten().collect()))
}

/// Marks the runs killed and stops them: SIGTERM, which each run's wrapper
/// passes on to its child, then an outright kill of whichever outlives the
/// grace. A paused run is resumed first so it can act on the SIGTERM.
/// Windows has no SIGTERM, so the kill is outright at once. Returns one
/// outcome per run, in order; a run that ended since `runs` was read is
/// refused rather than marked killed, and so is one that could not be
/// resumed or marked. A failure once the kill is sent is reported after
/// the runs' outcomes, which stand.
async fn stop(engine: &mut Engine, paths: &RunsPaths, runs: &[&RunRecord]) -> Result<Vec<Outcome>> {
    if runs.is_empty() {
        return Ok(Vec::new());
    }
    let snapshot = engine.snapshot().await?;
    let mut outcomes = Vec::new();
    let mut live = Vec::new();
    for run in runs {
        match find(&snapshot, run.id) {
            Some(now) if now.status.is_finished() => outcomes.push(ended(now)),
            Some(now) => {
                live.push((outcomes.len(), now));
                outcomes.push(ok(run.id, killed_message(run)));
            }
            None => outcomes.push(not_found(run.id, &snapshot)),
        }
    }
    let mut resumed = Vec::new();
    for (slot, run) in live {
        if cfg!(unix)
            && run.status == RunStatus::Paused
            && let Err(err) = resume(engine, paths, run.id).await
        {
            outcomes[slot] = failed(run.id, &err);
            continue;
        }
        resumed.push((slot, run.id));
    }
    let mut marked = Vec::new();
    for (slot, id) in resumed {
        match records::mark_killed(paths, id) {
            Ok(()) => marked.push((slot, id)),
            Err(err) => outcomes[slot] = failed(id, &err),
        }
    }
    if marked.is_empty() {
        return Ok(outcomes);
    }
    let ids: Vec<RunId> = marked.iter().map(|&(_, id)| id).collect();
    let signal = cfg!(unix).then_some(RunSignal::Term);
    if let Err(err) = engine.kill(&ids, signal).await {
        for (slot, id) in marked {
            outcomes[slot] = failed(id, &err);
        }
        return Ok(outcomes);
    }
    if cfg!(unix)
        && let Err(err) = kill_stragglers(engine, &ids).await
    {
        outcomes.push(Outcome {
            id: None,
            kind: OutcomeKind::Refused,
            message: format!("the kill was sent, but its end could not be confirmed: {err:#}"),
        });
    }
    Ok(outcomes)
}

/// Waits out the kill grace for `ids` to end, then kills outright
/// whichever is still going.
async fn kill_stragglers(engine: &mut Engine, ids: &[RunId]) -> Result<()> {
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
        match find(&snapshot, id) {
            None => outcomes.push(not_found(id, &snapshot)),
            Some(run) => match requeue(paths, run).await {
                Ok(requeued) => outcomes.extend(requeued),
                Err(err) => outcomes.push(failed(id, &err)),
            },
        }
    }
    Ok(report(outcomes))
}

async fn requeue(paths: &RunsPaths, run: &RunRecord) -> Result<Vec<Outcome>> {
    let id = run.id;
    let Some(meta) = records::read_meta(paths, id)? else {
        return Ok(vec![refused(
            id,
            format!("run {id} has no record to rerun"),
        )]);
    };
    if let Some(refusal) = worker_run_refusal(id, &meta) {
        return Ok(vec![refusal]);
    }
    if let Some(refusal) = unstored_env_refusal(id, &meta) {
        return Ok(vec![refusal]);
    }
    let request = SubmitRequest {
        group: run.group.clone(),
        ..SubmitRequest::from_meta(&meta, records::read_stdin(paths, id)?)
    };
    Ok(match queue_run(paths, request, Some(id)).await? {
        Ok((record, _)) => vec![ok(
            id,
            format!(
                "Queued run {} in group {} (rerun of {id})",
                record.id, record.group
            ),
        )],
        Err(refusals) => refusals,
    })
}

fn worker_run_refusal(id: RunId, meta: &RunMeta) -> Option<Outcome> {
    let tag = meta.worker.as_ref()?;
    Some(refused(
        id,
        format!(
            "run {id} is a worker run (task {}); the worker owns its runs, so it cannot be rerun here",
            tag.task
        ),
    ))
}

/// A run that inherits nothing gets its `--run-env` values only from the submit;
/// the record keeps just their names, so a rerun would start without them.
fn unstored_env_refusal(id: RunId, meta: &RunMeta) -> Option<Outcome> {
    if meta.env_base != EnvBase::Empty || meta.env.literal_names.is_empty() {
        return None;
    }
    Some(refused(
        id,
        format!(
            "run {id} was queued with --run-env values that are not stored ({}); submit it again with them instead of rerunning",
            meta.env.literal_names.join(", ")
        ),
    ))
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
    let mut outcomes: Vec<Option<Outcome>> = vec![None; ids.len()];
    let mut removable = Vec::new();
    for (slot, &id) in ids.iter().enumerate() {
        match find(&snapshot, id) {
            None => outcomes[slot] = Some(not_found(id, &snapshot)),
            Some(run) if matches!(run.status, RunStatus::Running | RunStatus::Paused) => {
                outcomes[slot] = Some(refused(
                    id,
                    format!(
                        "run {id} is {}; kill it first (--run-kill {id})",
                        run.status.as_str()
                    ),
                ));
            }
            Some(_) => removable.push((slot, id)),
        }
    }
    let removals = removable
        .iter()
        .map(|&(_, id)| (id, format!("Removed run {id}")))
        .collect();
    let removed = remove_runs(engine, paths, removals).await;
    for ((slot, _), outcome) in removable.into_iter().zip(removed) {
        outcomes[slot] = Some(outcome);
    }
    Ok(report(outcomes.into_iter().flatten().collect()))
}

/// Removes the runs from the engine, which deletes their logs, then
/// deletes the records of those it removed, and returns one outcome per
/// run, in order: its message when removed. The runs go in one request
/// because the engine keeps a run that another run waits on unless that
/// run is removed with it.
async fn remove_runs(
    engine: &mut Engine,
    paths: &RunsPaths,
    runs: Vec<(RunId, String)>,
) -> Vec<Outcome> {
    if runs.is_empty() {
        return Vec::new();
    }
    let ids: Vec<RunId> = runs.iter().map(|(id, _)| *id).collect();
    let request = engine.remove(&ids).await;
    let snapshot = match engine.snapshot().await {
        Ok(snapshot) => snapshot,
        Err(err) => return ids.iter().map(|&id| failed(id, &err)).collect(),
    };
    runs.into_iter()
        .map(|(id, done)| {
            if find(&snapshot, id).is_some() {
                return match &request {
                    Err(err) => failed(id, err),
                    Ok(()) => refused(
                        id,
                        format!("run {id} was not removed; remove the runs that wait on it first"),
                    ),
                };
            }
            settled(id, records::remove(paths, id), done)
        })
        .collect()
}

pub(super) async fn stash(engine: &mut Engine, ids: Vec<RunId>) -> Result<ActionReport> {
    let snapshot = engine.snapshot().await?;
    let mut outcomes = Vec::new();
    for id in unique(ids) {
        let outcome = match find(&snapshot, id) {
            None => not_found(id, &snapshot),
            Some(run) if run.status == RunStatus::Queued => {
                settled(id, engine.stash(&[id]).await, format!("Stashed run {id}"))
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
            Some(run) if run.status == RunStatus::Stashed => settled(
                id,
                engine.enqueue(&[id]).await,
                format!("Enqueued run {id}"),
            ),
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
    for name in &groups {
        engine.clean(name).await?;
    }
    let cleaned = engine.snapshot().await?;
    let mut failures = Vec::new();
    let mut removed = 0;
    for id in cleaned_runs(&snapshot, &cleaned, &groups) {
        match records::remove(paths, id) {
            Ok(()) => removed += 1,
            Err(err) => failures.push(failed(id, &err)),
        }
    }
    let runs = if removed == 1 { "run" } else { "runs" };
    let message = match group {
        Some(name) => format!("Removed {removed} finished {runs} in group {name}"),
        None => format!("Removed {removed} finished {runs}"),
    };
    let mut outcomes = vec![Outcome {
        id: None,
        kind: OutcomeKind::Ok,
        message,
    }];
    outcomes.extend(failures);
    Ok(report(outcomes))
}

/// The runs of `groups` in `before` that are gone from `after`, including
/// one that finished between the two and was cleaned with the rest.
fn cleaned_runs(before: &RunsSnapshot, after: &RunsSnapshot, groups: &[String]) -> Vec<RunId> {
    before
        .runs
        .iter()
        .filter(|run| groups.contains(&run.group) && find(after, run.id).is_none())
        .map(|run| run.id)
        .collect()
}

async fn resume(engine: &mut Engine, paths: &RunsPaths, id: RunId) -> Result<()> {
    signal_child(paths, id, ChildSignal::Continue)?;
    engine.start(&[id]).await
}

/// Pauses a running run. The engine's pause stops only the run's wrapper,
/// so on Unix a run whose child cannot be signalled is refused before the
/// engine pause rather than left with its child still going, and a failed
/// SIGSTOP resumes the wrapper again.
async fn freeze(engine: &mut Engine, paths: &RunsPaths, id: RunId) -> Outcome {
    if let Err(refusal) = signalable_child(paths, id).await {
        return refusal;
    }
    if let Err(err) = engine.pause(&[id]).await {
        return failed(id, &err);
    }
    let Err(err) = signal_child(paths, id, ChildSignal::Stop) else {
        return ok(id, format!("Paused run {id}"));
    };
    let rollback = match engine.start(&[id]).await {
        Ok(()) => "the run was resumed and keeps going".to_string(),
        Err(undo) => format!("resuming the run again also failed: {undo:#}"),
    };
    refused(id, format!("run {id}: {err:#}; {rollback}"))
}

/// Waits for the run's child group to be recorded and checks that it can
/// be signalled, or the refusal for the run.
#[cfg(unix)]
async fn signalable_child(paths: &RunsPaths, id: RunId) -> Result<(), Outcome> {
    let pgid = match recorded_child_group(paths, id, CHILD_WAIT).await {
        Ok(Some(pgid)) => pgid,
        Ok(None) => {
            return Err(refused(
                id,
                format!("run {id} has not started its child yet; try again"),
            ));
        }
        Err(err) => return Err(failed(id, &err)),
    };
    // SAFETY: getpgrp takes no arguments and always succeeds.
    let own = unsafe { libc::getpgrp() };
    match signalable_group(id, pgid, own) {
        Ok(_) => Ok(()),
        Err(message) => Err(refused(id, message)),
    }
}

#[cfg(not(unix))]
async fn signalable_child(_paths: &RunsPaths, _id: RunId) -> Result<(), Outcome> {
    Ok(())
}

/// The run child's process group, waiting up to `limit` for the wrapper
/// to record it.
#[cfg(unix)]
async fn recorded_child_group(
    paths: &RunsPaths,
    id: RunId,
    limit: Duration,
) -> Result<Option<u32>> {
    let deadline = Instant::now() + limit;
    loop {
        let pgid = records::read_child_pgid(paths, id)?;
        if pgid.is_some() || Instant::now() >= deadline {
            return Ok(pgid);
        }
        tokio::time::sleep(CHILD_POLL).await;
    }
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
    let group = signalable_group(id, pgid, own).map_err(anyhow::Error::msg)?;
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

#[cfg(unix)]
fn signalable_group(id: RunId, pgid: u32, own: libc::pid_t) -> Result<libc::pid_t, String> {
    child_group(pgid, own).ok_or_else(|| {
        format!("run {id} records the process group {pgid}, which is not a run child's")
    })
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

/// An error acting on one run of a batch, which the rest of the batch
/// outlives.
fn failed(id: RunId, err: &anyhow::Error) -> Outcome {
    refused(id, format!("run {id}: {err:#}"))
}

fn settled(id: RunId, result: Result<()>, message: String) -> Outcome {
    match result {
        Ok(()) => ok(id, message),
        Err(err) => failed(id, &err),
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

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::mesh::test_support::TempDir;
    use crate::runs::actions::tests::record_test_daemon_version;
    use crate::runs::engine::test_daemon::TestDaemon;
    use crate::runs::model::test_support::record;
    use crate::runs::model::{GroupStatus, RunEnv, RunGroup};
    use crate::runs::records::WorkerRunTag;
    use crate::testing::TestConfigDirGuard;
    use serial_test::serial;

    fn worker_meta(task: &str) -> RunMeta {
        RunMeta {
            worker: Some(WorkerRunTag {
                task: task.to_string(),
                requester_label: "alice".to_string(),
            }),
            ..RunMeta::default()
        }
    }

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

    #[cfg(unix)]
    #[test]
    fn a_recorded_group_that_is_not_a_run_childs_is_refused_before_any_signal() {
        let own = 4242;
        let refusal = |pgid: u32| {
            format!("run 7 records the process group {pgid}, which is not a run child's")
        };

        for pgid in [0, 1, 4242, u32::MAX] {
            assert_eq!(signalable_group(RunId(7), pgid, own), Err(refusal(pgid)));
        }
        assert_eq!(signalable_group(RunId(7), 31337, own), Ok(31337));
    }

    #[test]
    fn a_clean_removes_the_records_of_the_cleaned_groups_runs_that_are_gone() {
        let before = RunsSnapshot {
            groups: Vec::new(),
            runs: vec![
                record(1, "reviews", RunStatus::Success),
                record(2, "reviews", RunStatus::Running),
                record(3, "reviews", RunStatus::Queued),
                record(4, "nightly", RunStatus::Success),
            ],
        };
        let after = RunsSnapshot {
            groups: Vec::new(),
            runs: vec![record(3, "reviews", RunStatus::Running)],
        };

        assert_eq!(
            cleaned_runs(&before, &after, &["reviews".to_string()]),
            vec![RunId(1), RunId(2)]
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_child_group_never_recorded_is_none_once_the_wait_is_over() {
        let dir = TempDir::new("runs-control-no-pgid");
        let paths = RunsPaths::under(&dir.path);
        let limit = Duration::from_millis(200);
        let started = Instant::now();

        let pgid = recorded_child_group(&paths, RunId(7), limit).await.unwrap();

        assert_eq!(pgid, None);
        assert!(started.elapsed() >= limit);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_child_group_recorded_during_the_wait_is_returned() {
        let dir = TempDir::new("runs-control-late-pgid");
        let paths = RunsPaths::under(&dir.path);
        let writer = paths.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            records::write_child_pgid(&writer, RunId(7), 31337).unwrap();
        });

        let pgid = recorded_child_group(&paths, RunId(7), Duration::from_secs(5))
            .await
            .unwrap();

        assert_eq!(pgid, Some(31337));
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
    fn a_worker_run_is_refused_a_rerun_and_names_its_task_but_not_its_requester() {
        let refusal = worker_run_refusal(RunId(7), &worker_meta("task-9")).unwrap();

        assert_eq!(
            refusal,
            refused(
                RunId(7),
                "run 7 is a worker run (task task-9); the worker owns its runs, so it cannot be rerun here"
                    .to_string()
            )
        );
        assert!(!refusal.message.contains("alice"), "{}", refusal.message);
        assert_eq!(worker_run_refusal(RunId(7), &RunMeta::default()), None);
    }

    #[test]
    fn an_empty_env_run_with_unstored_values_is_refused_a_rerun_and_names_them() {
        let meta = RunMeta {
            env_base: EnvBase::Empty,
            env: RunEnv {
                literal_names: vec!["API_KEY".to_string(), "REGION".to_string()],
                ..RunEnv::default()
            },
            ..RunMeta::default()
        };

        assert_eq!(
            unstored_env_refusal(RunId(7), &meta),
            Some(refused(
                RunId(7),
                "run 7 was queued with --run-env values that are not stored (API_KEY, REGION); submit it again with them instead of rerunning"
                    .to_string()
            ))
        );
        let no_names = RunMeta {
            env_base: EnvBase::Empty,
            ..RunMeta::default()
        };
        assert_eq!(unstored_env_refusal(RunId(7), &no_names), None);
        let inherits = RunMeta {
            env_base: EnvBase::Submitter,
            ..meta
        };
        assert_eq!(unstored_env_refusal(RunId(7), &inherits), None);
    }

    /// The default group is paused so the rerun stays queued rather than
    /// starting the test binary as a run.
    #[tokio::test]
    #[serial]
    async fn a_rerun_refuses_the_worker_run_and_queues_the_other() {
        let _config = TestConfigDirGuard::new("runs-rerun-worker");
        let daemon = TestDaemon::start().await;
        let paths = daemon.paths();
        let tagged = records::allocate_id(paths).unwrap();
        let untagged = records::allocate_id(paths).unwrap();
        for (id, meta) in [
            (tagged, worker_meta("task-9")),
            (untagged, RunMeta::default()),
        ] {
            records::write_meta(
                paths,
                id,
                &RunMeta {
                    prompt: Some("hi".to_string()),
                    cwd: paths.dir().to_path_buf(),
                    ..meta
                },
            )
            .unwrap();
            daemon
                .add_stashed(&[("COYOTE_RUN_ID", &id.to_string())])
                .await;
        }
        let mut engine = Engine::connect(paths).await.unwrap();
        engine.pause_group("default").await.unwrap();
        record_test_daemon_version(paths);

        let report = rerun(&mut engine, paths, vec![tagged, untagged])
            .await
            .unwrap();

        assert_eq!(report.outcomes.len(), 2, "{report:?}");
        assert_eq!(report.outcomes[0].id, Some(tagged));
        assert_eq!(report.outcomes[0].kind, OutcomeKind::Refused);
        assert_eq!(report.outcomes[1].id, Some(untagged));
        assert_eq!(report.outcomes[1].kind, OutcomeKind::Ok, "{report:?}");
        let snapshot = engine.snapshot().await.unwrap();
        let reruns: Vec<Option<RunId>> = snapshot
            .runs
            .iter()
            .filter(|run| run.id != tagged && run.id != untagged)
            .map(|run| records::read_meta(paths, run.id).unwrap().unwrap().rerun_of)
            .collect();
        assert_eq!(reruns, vec![Some(untagged)]);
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
