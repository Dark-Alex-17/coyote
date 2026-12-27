//! Restart reconcile: what a scheduler does first with the runs and tasks a previous
//! worker process left in flight. `untracked` and `task::reconcile` decide, with no I/O;
//! `Scheduler::reattach` carries their decisions out.

use super::runs_bridge::{
    self, RunId, RunStatus, RunsSnapshot, WorkerRun, WorkerRunChange, WorkerRunEvent,
};
use super::{BoxRuntime, CompiledProfile, Scheduler, run_of};
use crate::mesh::CappedReadError;
use crate::mesh::trust::parse_hash;
use crate::mesh::work::input::TaskInput;
use crate::mesh::work::queue::QueueSnapshot;
use crate::mesh::work::task::{
    Reconciled, RunObserved, TaskEvent, TaskRecord, TaskState, reconcile,
};
use crate::worker_run::protocol::{ProtocolError, RunOutcome, WorkerTaskId};

use log::{debug, warn};

/// What becomes of an unfinished run in a worker group that no task holds.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Untracked {
    /// The run of a task still waiting for one: a submit whose answer was lost.
    Adopt {
        task: WorkerTaskId,
        run: RunId,
        started: bool,
    },
    Kill {
        run: RunId,
        /// The ended task in the run's requester group the run names, whose box the run
        /// may still hold a process in.
        ended: Option<WorkerTaskId>,
    },
}

/// Every unfinished run no task holds. A task still `Accepted` adopts the newest of its
/// runs in its requester's group; every other run is killed. The task id in a run's tag
/// is the requester's choice, so a run naming it from another requester's group is
/// never adopted, nor has that task's box stopped.
pub(super) fn untracked(records: &[TaskRecord], runs: &[WorkerRun]) -> Vec<Untracked> {
    let loose: Vec<&WorkerRun> = runs
        .iter()
        .filter(|run| {
            !run.status.is_finished()
                && !records.iter().any(|record| {
                    record.id == run.task.as_str() && run_of(record) == Some(run.run.0)
                })
        })
        .collect();
    loose
        .iter()
        .map(|run| {
            let named = records.iter().find(|record| {
                record.id == run.task.as_str()
                    && parse_hash(&record.requester).is_some_and(|identity| {
                        runs_bridge::requester_group(&identity) == run.group
                    })
            });
            let waiting =
                named.is_some_and(|record| matches!(record.state(), TaskState::Accepted { .. }));
            let newest = loose
                .iter()
                .filter(|other| other.task == run.task && other.group == run.group)
                .all(|other| other.run <= run.run);
            if waiting && newest {
                Untracked::Adopt {
                    task: run.task.clone(),
                    run: run.run,
                    started: has_started(run.status),
                }
            } else {
                Untracked::Kill {
                    run: run.run,
                    ended: named
                        .filter(|record| !record.is_open())
                        .map(|_| run.task.clone()),
                }
            }
        })
        .collect()
}

fn has_started(status: RunStatus) -> bool {
    matches!(status, RunStatus::Running | RunStatus::Paused)
}

impl<R: BoxRuntime + Send + Sync + 'static> Scheduler<R> {
    /// Decides every task a previous worker process left in flight: an untracked run is
    /// adopted or killed, the inputs a crash left staged for a task not yet submitted
    /// are removed, and each task holding a run is decided by `reconcile`. A run still
    /// alive, and one that ended with an outcome, go through the plan as run events.
    /// False when a step did not take effect; every step can be taken again, so the next
    /// tick does.
    pub(super) async fn reattach(
        &mut self,
        queue: &QueueSnapshot,
        runs: &RunsSnapshot,
        now: u64,
    ) -> bool {
        let worker_runs = runs_bridge::worker_runs(runs);
        let mut done = true;
        for loose in untracked(queue.records(), &worker_runs) {
            done &= self.take_untracked(queue, loose, now).await;
        }
        let queue = match self.queue.snapshot() {
            Ok(queue) => queue,
            Err(err) => {
                warn!("Work tasks left in flight were not reattached: {err}");
                return false;
            }
        };
        for record in queue.records() {
            if matches!(record.state(), TaskState::Accepted { .. }) {
                // A crash between staging and the submit leaves the dir, which the next
                // submit would refuse to make again.
                if let Some(placement) = self.placement_of(record) {
                    self.remove_inputs(&placement);
                }
            } else if let Some(run_id) = run_of(record) {
                done &= self
                    .reattach_run(record, RunId(run_id), &worker_runs, now)
                    .await;
            }
        }
        done
    }

    async fn take_untracked(&mut self, queue: &QueueSnapshot, loose: Untracked, now: u64) -> bool {
        match loose {
            Untracked::Kill { run, ended } => {
                // The box is stopped before the run is killed: a stop that fails leaves
                // the run alive and untracked, so the next tick finds it and stops again.
                // A box another task still runs in is left running.
                let placement = match ended {
                    None => None,
                    Some(task) => {
                        let placement = queue
                            .records()
                            .iter()
                            .find(|record| record.id == task.as_str())
                            .and_then(|record| self.placement_of(record));
                        if placement.is_none() {
                            warn!(
                                "Work task {} has no box to stop, so only its run is killed",
                                task.as_str()
                            );
                        }
                        placement
                    }
                }
                .filter(|placement| !self.session_in_use(queue, &placement.key));
                if let Some(placement) = placement
                    && let Err(err) = self.stop_box(&placement).await
                {
                    warn!(
                        "Work task {} box could not be stopped: {err:#}",
                        placement.task.as_str()
                    );
                    return false;
                }
                self.kill(run).await
            }
            Untracked::Adopt { task, run, started } => {
                let id = task.as_str();
                let submit = TaskEvent::Submit { run_id: run.0 };
                if let Err(err) = self.queue.transition(id, submit, now) {
                    warn!("Work task {id} could not take back its run {run}: {err}");
                    return false;
                }
                debug!("Work task {id} took back its run {run}");
                if started {
                    self.replay_once(WorkerRunEvent {
                        run,
                        task,
                        change: WorkerRunChange::Started,
                    });
                }
                true
            }
        }
    }

    async fn reattach_run(
        &mut self,
        record: &TaskRecord,
        run: RunId,
        runs: &[WorkerRun],
        now: u64,
    ) -> bool {
        let found = runs
            .iter()
            .find(|worker| worker.run == run && worker.task.as_str() == record.id);
        let observed = found.map_or(RunObserved::Missing, WorkerRun::observed);
        let placement = self.placement_of(record);
        let outcome = placement.as_ref().and_then(|placement| {
            match RunOutcome::read_from(&placement.area.outcome_dir(&placement.task)) {
                Ok(outcome) => Some(outcome),
                Err(ProtocolError::Unreadable {
                    source: CappedReadError::NotFound,
                    ..
                }) => None,
                // The run writes the file, so none of its text reaches the log.
                Err(_) => {
                    warn!(
                        "Work task {} left an outcome that could not be read and is decided as having none",
                        record.id
                    );
                    None
                }
            }
        });
        let restartable = placement.as_ref().is_some_and(|placement| {
            self.setup
                .profiles
                .get(&record.profile)
                .is_some_and(CompiledProfile::restartable)
                && matches!(
                    TaskInput::load(&self.setup.cache_dir, &placement.task),
                    Ok(Some(_))
                )
        });
        match reconcile(record, observed, outcome.is_some(), restartable, now) {
            Reconciled::Observe => {
                if let Some(worker) = found
                    && has_started(worker.status)
                    && matches!(record.state(), TaskState::Submitted { .. })
                {
                    self.replay_once(WorkerRunEvent {
                        run,
                        task: worker.task.clone(),
                        change: WorkerRunChange::Started,
                    });
                }
                true
            }
            Reconciled::Settle => {
                if let Some(placement) = placement {
                    let status = found.map_or(RunStatus::Success, |worker| worker.status);
                    self.replay_once(WorkerRunEvent {
                        run,
                        task: placement.task,
                        change: WorkerRunChange::Finished { status, outcome },
                    });
                }
                true
            }
            Reconciled::Apply(TaskEvent::Finish(ended)) => {
                self.box_stopped(record, placement.is_some()).await
                    && self.finish(record, ended, None, now)
            }
            Reconciled::Apply(event) => {
                if !self.box_stopped(record, placement.is_some()).await {
                    return false;
                }
                if let Some(placement) = &placement {
                    self.remove_inputs(placement);
                }
                let task = &record.id;
                if let Err(err) = self.queue.transition(task, event, now) {
                    warn!("Work task {task} could not be queued again: {err}");
                    return false;
                }
                debug!("Work task {task} lost its run {run} to a restart and is queued again");
                true
            }
        }
    }

    /// A box that may still run leaves the task as it is, for the next tick to stop
    /// again. A task with no placement has no box to find, so it does not wait on one.
    async fn box_stopped(&self, record: &TaskRecord, placed: bool) -> bool {
        !placed || self.stop_box_of(record).await
    }

    /// `observe` reports each change once, so a run decided again after a failed step
    /// must not be replayed twice.
    fn replay_once(&mut self, event: WorkerRunEvent) {
        if !self.replay.iter().any(|kept| kept.run == event.run) {
            self.replay.push(event);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::work::fields::SessionFlag;
    use crate::mesh::work::task::TerminalOutcome;

    const ACCEPTED_ID: &str = "t1";
    const OTHER_GROUP: &str = "work-cdcdcdcd";

    fn record(id: &str, events: Vec<TaskEvent>) -> TaskRecord {
        let mut record = TaskRecord::admit(
            id.to_string(),
            "ab".repeat(16),
            "cd".repeat(16),
            format!("th-{id}"),
            "coding".to_string(),
            1_700_000_000,
            None,
        );
        for event in events {
            record.apply(event).expect("a legal event");
        }
        record
    }

    fn accepted(id: &str) -> TaskRecord {
        record(
            id,
            vec![TaskEvent::Accept {
                session: SessionFlag::Fresh,
                position: None,
            }],
        )
    }

    fn requester_group() -> String {
        runs_bridge::requester_group(&parse_hash(&"ab".repeat(16)).unwrap())
    }

    fn worker_run(run: u64, task: &str, status: RunStatus) -> WorkerRun {
        in_group(run, task, status, &requester_group())
    }

    fn in_group(run: u64, task: &str, status: RunStatus, group: &str) -> WorkerRun {
        WorkerRun {
            run: RunId(run),
            task: WorkerTaskId::parse(task).unwrap(),
            status,
            group: group.to_string(),
        }
    }

    #[test]
    fn an_accepted_task_adopts_its_newest_untracked_run_and_every_other_is_killed() {
        let submitted = {
            let mut record = accepted("t2");
            record.apply(TaskEvent::Submit { run_id: 5 }).unwrap();
            record
        };
        let finished = record("t3", vec![TaskEvent::Finish(TerminalOutcome::Answered {})]);
        let records = vec![accepted(ACCEPTED_ID), submitted, finished, accepted("t4")];
        let runs = vec![
            worker_run(3, ACCEPTED_ID, RunStatus::Queued),
            worker_run(4, ACCEPTED_ID, RunStatus::Running),
            worker_run(5, "t2", RunStatus::Running),
            worker_run(6, "t2", RunStatus::Queued),
            worker_run(7, "t3", RunStatus::Running),
            worker_run(8, "gone", RunStatus::Waiting),
            worker_run(9, "t4", RunStatus::Failed),
            worker_run(10, "t4", RunStatus::Paused),
        ];

        assert_eq!(
            untracked(&records, &runs),
            [
                kill(3, None),
                Untracked::Adopt {
                    task: WorkerTaskId::parse(ACCEPTED_ID).unwrap(),
                    run: RunId(4),
                    started: true,
                },
                kill(6, None),
                kill(7, Some("t3")),
                kill(8, None),
                Untracked::Adopt {
                    task: WorkerTaskId::parse("t4").unwrap(),
                    run: RunId(10),
                    started: true,
                },
            ]
        );
    }

    #[test]
    fn a_queued_untracked_run_is_adopted_as_not_started_and_tracked_runs_are_left_alone() {
        let records = vec![accepted(ACCEPTED_ID)];
        assert_eq!(
            untracked(&records, &[worker_run(3, ACCEPTED_ID, RunStatus::Queued)]),
            [Untracked::Adopt {
                task: WorkerTaskId::parse(ACCEPTED_ID).unwrap(),
                run: RunId(3),
                started: false,
            }]
        );
        assert!(untracked(&records, &[]).is_empty());
    }

    #[test]
    fn a_run_naming_a_task_from_another_requesters_group_is_killed_and_never_stops_its_box() {
        let finished = record("t3", vec![TaskEvent::Finish(TerminalOutcome::Answered {})]);
        let records = vec![accepted(ACCEPTED_ID), accepted("t2"), finished];
        let runs = vec![
            worker_run(3, ACCEPTED_ID, RunStatus::Queued),
            in_group(4, ACCEPTED_ID, RunStatus::Running, OTHER_GROUP),
            in_group(5, "t2", RunStatus::Running, OTHER_GROUP),
            in_group(6, "t3", RunStatus::Running, OTHER_GROUP),
        ];

        assert_eq!(
            untracked(&records, &runs),
            [
                Untracked::Adopt {
                    task: WorkerTaskId::parse(ACCEPTED_ID).unwrap(),
                    run: RunId(3),
                    started: false,
                },
                kill(4, None),
                kill(5, None),
                kill(6, None),
            ]
        );
    }

    fn kill(run: u64, ended: Option<&str>) -> Untracked {
        Untracked::Kill {
            run: RunId(run),
            ended: ended.map(|task| WorkerTaskId::parse(task).unwrap()),
        }
    }
}
