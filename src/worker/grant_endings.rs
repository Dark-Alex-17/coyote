//! What the worker does when a requester's work grant goes, whichever process took it
//! back. `GrantEndings::decide` works out, with no I/O, whose grant is gone and what is
//! left to do about each one; the scheduler methods below carry it out. An identity the
//! trust list still knows, as after a revoke or an untrust, has its tasks cancelled and
//! answered; a blocked or forgotten one has its runs killed and its tasks dropped with no
//! reply. Either way its sessions with their boxes, its work dir and its runs group go
//! once none of its tasks is left.

use super::boxes::{BoxRuntime, Boxes};
use super::runs_bridge::{self, RunId, RunsSnapshot};
use super::scheduler::{Scheduler, bounded, run_of};
use crate::mesh::redact_hashes;
use crate::mesh::request::short;
use crate::mesh::trust::{TrustStore, parse_hash};
use crate::mesh::work::area::WorkArea;
use crate::mesh::work::constants::WORK_CANCEL_GRACE_SECS;
use crate::mesh::work::isolation::{Isolation, IsolationKind};
use crate::mesh::work::sessions::WorkSessions;
use crate::mesh::work::task::{TaskEvent, TaskRecord, TaskState};
use crate::worker_run::protocol::WorkerTaskId;

use anyhow::{Context, Result};
use log::{debug, warn};
use rns_transport::hash::AddressHash;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

const SECS_PER_DAY: u64 = 86_400;

/// How an identity's work ends once its grant is gone. A purge outranks a revoke, so an
/// identity blocked while its revoke is under way loses what is left with no reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum EndingKind {
    /// Its tasks end cancelled and are answered.
    Revoke,
    /// Its runs are killed and its tasks dropped unanswered.
    Purge,
}

/// Where an identity stands in the trust list once its grant is gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Standing {
    Known,
    Blocked,
    Forgotten,
}

impl Standing {
    fn of(trust: &TrustStore, identity: &str) -> Self {
        if trust.is_blocked_identity(identity) {
            Self::Blocked
        } else if trust.knows_identity(identity) {
            Self::Known
        } else {
            Self::Forgotten
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EndingAction {
    /// A queued task ends cancelled at once; one with a run is stopped first.
    Cancel { task: String },
    /// Kill the identity's runs, stop their boxes and drop every task of it.
    Purge { identity: String },
    /// Remove the identity's sessions with their boxes, its work dir and its runs group.
    CleanUp { identity: String },
}

/// What the scheduler keeps between ticks about grants that ended.
#[derive(Debug, Default)]
pub(crate) struct GrantEndings {
    /// Who held a work grant at the last tick; `None` before the first.
    holders: Option<BTreeSet<String>>,
    /// Each identity whose grant ended and whose work is not all gone yet.
    ending: BTreeMap<String, EndingKind>,
}

impl GrantEndings {
    /// `holders` is who holds a work grant now. A grant ended when its holder had one at
    /// the last tick, or when the queue holds a task of an identity with none, which
    /// covers a grant taken back while the worker was down. A grant that only stopped
    /// covering a task's profile is still a grant, so its tasks wait. An identity granted
    /// again stops ending.
    pub(crate) fn decide(
        &mut self,
        holders: BTreeSet<String>,
        standing: impl Fn(&str) -> Standing,
        records: &[TaskRecord],
    ) -> Vec<EndingAction> {
        let mut held: BTreeMap<String, Vec<&TaskRecord>> = BTreeMap::new();
        for record in records
            .iter()
            .filter(|record| !matches!(record.state(), TaskState::Tombstone { .. }))
        {
            held.entry(record.requester.to_ascii_lowercase())
                .or_default()
                .push(record);
        }
        let ended: BTreeSet<String> = self
            .holders
            .iter()
            .flatten()
            .chain(held.keys())
            .filter(|identity| !holders.contains(*identity))
            .cloned()
            .collect();
        self.ending.retain(|identity, _| !holders.contains(identity));
        for identity in ended {
            let kind = match standing(&identity) {
                Standing::Known => EndingKind::Revoke,
                Standing::Blocked | Standing::Forgotten => EndingKind::Purge,
            };
            let ending = self.ending.entry(identity).or_insert(kind);
            *ending = (*ending).max(kind);
        }
        self.holders = Some(holders);

        let mut actions = Vec::new();
        for (identity, kind) in &self.ending {
            let Some(tasks) = held.get(identity) else {
                actions.push(EndingAction::CleanUp {
                    identity: identity.clone(),
                });
                continue;
            };
            match kind {
                EndingKind::Revoke => actions.extend(
                    tasks
                        .iter()
                        .filter(|record| {
                            matches!(
                                record.state(),
                                TaskState::Admitted {}
                                    | TaskState::Accepted { .. }
                                    | TaskState::Submitted { .. }
                                    | TaskState::Running { .. }
                            )
                        })
                        .map(|record| EndingAction::Cancel {
                            task: record.id.clone(),
                        }),
                ),
                EndingKind::Purge => actions.push(EndingAction::Purge {
                    identity: identity.clone(),
                }),
            }
        }
        actions
    }

    fn cleaned_up(&mut self, identity: &str) {
        self.ending.remove(identity);
    }
}

impl<R: BoxRuntime + Send + Sync + 'static> Scheduler<R> {
    /// Runs before the tick reads the queue for `plan`, so a cancelled task's run is
    /// stopped in the same tick and the reply sweep never sees a purged task. The trust
    /// list is re-read when another process wrote it; one that no longer parses keeps
    /// the list loaded last, so a broken file never reads as every grant gone.
    pub(super) async fn end_removed_grants(&mut self, runs: &RunsSnapshot, now: u64) -> Result<()> {
        let trust = Arc::clone(&self.setup.trust);
        // Snapshot first: every task in it was admitted under a grant check made before
        // the holders are read, so a grant given in between never reads as removed.
        let snapshot = self.queue.snapshot()?;
        let holders = trust
            .work_grants()
            .into_iter()
            .map(|held| held.identity)
            .collect();
        let actions = self.grant_endings.decide(
            holders,
            |identity| Standing::of(&trust, identity),
            snapshot.records(),
        );
        for action in actions {
            match action {
                EndingAction::Cancel { task } => self.cancel_ungranted(&task, now),
                EndingAction::Purge { identity } => {
                    self.purge(&identity, snapshot.records(), runs, now).await;
                }
                EndingAction::CleanUp { identity } => {
                    if self.clean_up(&identity, runs).await {
                        debug!("Work of {identity} is all removed now that its grant is gone");
                        self.grant_endings.cleaned_up(&identity);
                    }
                }
            }
        }
        Ok(())
    }

    fn cancel_ungranted(&mut self, task: &str, now: u64) {
        let deadline = now.saturating_add(WORK_CANCEL_GRACE_SECS);
        match self
            .queue
            .transition(task, TaskEvent::Cancel { deadline }, now)
        {
            Ok(()) => debug!("Work task {task} is cancelled: its requester's grant is gone"),
            Err(err) => warn!("Work task {task} could not be cancelled after its grant went: {err}"),
        }
    }

    /// Every live run is killed before any task is dropped; a kill that fails leaves the
    /// tasks held, so the purge is tried again next tick.
    async fn purge(
        &mut self,
        identity: &str,
        records: &[TaskRecord],
        runs: &RunsSnapshot,
        now: u64,
    ) {
        let own = records
            .iter()
            .filter(|record| record.requester.eq_ignore_ascii_case(identity));
        for record in own {
            let Some(run) = run_of(record) else {
                continue;
            };
            let live = runs
                .runs
                .iter()
                .any(|held| held.id == RunId(run) && !held.status.is_finished());
            if live && !self.kill(RunId(run)).await {
                return;
            }
            self.stop_box_of(record).await;
        }
        let purged = match self.queue.purge_requester(identity, now) {
            Ok(purged) => purged,
            Err(err) => {
                warn!(
                    "Work tasks of {} could not be dropped after its grant went: {err}",
                    short(identity)
                );
                return;
            }
        };
        for record in &purged {
            self.stopping.remove(&record.id);
            self.answers.remove(&record.id);
            self.fetching.remove(&record.id);
            if let Ok(task) = WorkerTaskId::parse(&record.id) {
                self.forget_input(&task);
            }
        }
        self.replay
            .retain(|event| purged.iter().all(|record| record.id != event.task.as_str()));
        debug!(
            "Work grant of {identity} is gone with its trust; {} tasks dropped with no reply",
            purged.len()
        );
    }

    /// True once the identity's sessions, work dir and runs group are all gone. The work
    /// dir goes only after the boxes that mount it.
    async fn clean_up(&self, identity: &str, runs: &RunsSnapshot) -> bool {
        let Some(hash) = parse_hash(identity) else {
            warn!(
                "Work requester {} is not an identity hash, so nothing of it is removed",
                short(identity)
            );
            return true;
        };
        if let Err(err) = self.remove_sessions(hash).await {
            warn!(
                "Work sessions of {} could not be removed: {}",
                short(identity),
                redact_hashes(&format!("{err:#}"))
            );
            return false;
        }
        if let Err(err) = WorkArea::remove_identity_dir(&self.setup.work_root, &hash) {
            warn!(
                "Work dir of {} could not be removed: {}",
                short(identity),
                redact_hashes(&format!("{err:#}"))
            );
            return false;
        }
        self.remove_group(&hash, runs).await
    }

    async fn remove_sessions(&self, identity: AddressHash) -> Result<()> {
        let lock = Arc::clone(&self.setup.sessions_lock);
        let boxes = Arc::clone(&self.setup.boxes);
        let cache_dir = self.setup.cache_dir.clone();
        let ttl = Duration::from_secs(
            self.setup
                .worker
                .session_ttl_days
                .saturating_mul(SECS_PER_DAY),
        );
        tokio::task::spawn_blocking(move || {
            remove_sessions_of(&lock, &boxes, &cache_dir, ttl, &identity)
        })
        .await
        .context("The work sessions removal did not finish")?
    }

    /// Asks the runs queue only once the tick's snapshot shows the group empty, so a
    /// group kept by runs nobody cleared costs nothing each tick.
    async fn remove_group(&self, identity: &AddressHash, runs: &RunsSnapshot) -> bool {
        let group = runs_bridge::requester_group(identity);
        if runs_bridge::group_limit_in(runs, identity).is_none() {
            return true;
        }
        if runs.runs.iter().any(|run| run.group == group) {
            return false;
        }
        let removed = bounded(
            "remove the requester's runs group",
            runs_bridge::remove_group_if_empty(&self.setup.runs, identity),
        )
        .await;
        match removed {
            Ok(removed) => removed,
            Err(err) => {
                warn!("Work runs group {group} could not be removed: {err:#}");
                false
            }
        }
    }
}

/// The boxes are removed with the sessions lock released, since `sbx rm` can take a
/// minute and an intake must not wait on it. The index is saved only after, so a failure
/// or a crash in between leaves it naming the sessions and the removal runs again.
fn remove_sessions_of<R: BoxRuntime>(
    lock: &Mutex<()>,
    boxes: &Boxes<R>,
    cache_dir: &Path,
    ttl: Duration,
    identity: &AddressHash,
) -> Result<()> {
    // The index is read afresh under the lock and written by rename, so a poisoned lock
    // is still sound.
    let gone = {
        let _sessions = lock.lock().unwrap_or_else(PoisonError::into_inner);
        WorkSessions::load(cache_dir, ttl)?.purge_identity(identity)
    };
    if gone.is_empty() {
        return Ok(());
    }
    // A host session has no box to remove.
    for evicted in gone
        .iter()
        .filter(|evicted| evicted.isolation == IsolationKind::Box)
    {
        boxes.remove(&Isolation::Box(evicted.box_name.clone()))?;
    }
    let _sessions = lock.lock().unwrap_or_else(PoisonError::into_inner);
    let mut sessions = WorkSessions::load(cache_dir, ttl)?;
    sessions.purge_identity(identity);
    sessions.save()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::work::fields::{FailureReason, SessionFlag};
    use crate::mesh::work::task::TerminalOutcome;

    const ALICE: &str = "abababababababababababababababab";
    const BOB: &str = "efefefefefefefefefefefefefefefef";
    const DESTINATION: &str = "cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd";

    fn record(requester: &str, id: &str, events: Vec<TaskEvent>) -> TaskRecord {
        let mut record = TaskRecord::admit(
            id.to_string(),
            requester.to_string(),
            DESTINATION.to_string(),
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

    fn accept() -> TaskEvent {
        TaskEvent::Accept {
            session: SessionFlag::Fresh,
            position: None,
        }
    }

    /// One task of `requester` in each state but the tombstone, `t-<state>` by id.
    fn every_open_and_owed(requester: &str) -> Vec<TaskRecord> {
        let cancel = || TaskEvent::Cancel { deadline: 10 };
        let submit = || TaskEvent::Submit { run_id: 1 };
        let start = || TaskEvent::Start { started_at: 1 };
        let owed = || TaskEvent::Finish(TerminalOutcome::from(FailureReason::Error));
        vec![
            record(requester, "t-admitted", vec![]),
            record(requester, "t-accepted", vec![accept()]),
            record(requester, "t-submitted", vec![accept(), submit()]),
            record(requester, "t-running", vec![accept(), submit(), start()]),
            record(
                requester,
                "t-cancelling",
                vec![accept(), submit(), start(), cancel()],
            ),
            record(requester, "t-owed", vec![owed()]),
        ]
    }

    fn tombstone(requester: &str, id: &str) -> TaskRecord {
        record(
            requester,
            id,
            vec![
                TaskEvent::Finish(TerminalOutcome::Answered {}),
                TaskEvent::MarkSent,
                TaskEvent::Tombstone { until: 99 },
            ],
        )
    }

    fn set(identities: &[&str]) -> BTreeSet<String> {
        identities.iter().map(|identity| identity.to_string()).collect()
    }

    fn cancels(ids: &[&str]) -> Vec<EndingAction> {
        ids.iter()
            .map(|id| EndingAction::Cancel {
                task: id.to_string(),
            })
            .collect()
    }

    fn purge(identity: &str) -> Vec<EndingAction> {
        vec![EndingAction::Purge {
            identity: identity.to_string(),
        }]
    }

    fn clean_up(identity: &str) -> Vec<EndingAction> {
        vec![EndingAction::CleanUp {
            identity: identity.to_string(),
        }]
    }

    const OPEN_CANCELLED: [&str; 4] = ["t-admitted", "t-accepted", "t-submitted", "t-running"];

    #[test]
    fn a_grant_that_ends_cancels_or_purges_by_where_its_holder_stands_and_cleans_up_once_its_tasks_are_gone()
     {
        struct Case {
            name: &'static str,
            prev: Option<&'static [&'static str]>,
            now: &'static [&'static str],
            standing: Standing,
            records: Vec<TaskRecord>,
            expected: Vec<EndingAction>,
        }
        let cases = [
            Case {
                name: "a revoked holder still known has its open tasks cancelled",
                prev: Some(&[ALICE, BOB]),
                now: &[BOB],
                standing: Standing::Known,
                records: [every_open_and_owed(ALICE), every_open_and_owed(BOB)].concat(),
                expected: cancels(&OPEN_CANCELLED),
            },
            Case {
                name: "a blocked holder is purged",
                prev: Some(&[ALICE, BOB]),
                now: &[BOB],
                standing: Standing::Blocked,
                records: every_open_and_owed(ALICE),
                expected: purge(ALICE),
            },
            Case {
                name: "a forgotten holder is purged",
                prev: Some(&[ALICE]),
                now: &[],
                standing: Standing::Forgotten,
                records: every_open_and_owed(ALICE),
                expected: purge(ALICE),
            },
            Case {
                name: "a holder with nothing but tombstones goes straight to clean up",
                prev: Some(&[ALICE]),
                now: &[],
                standing: Standing::Known,
                records: vec![tombstone(ALICE, "t-retired")],
                expected: clean_up(ALICE),
            },
            Case {
                name: "a task held with no grant behind it ends on the first tick",
                prev: None,
                now: &[BOB],
                standing: Standing::Known,
                records: [every_open_and_owed(ALICE), every_open_and_owed(BOB)].concat(),
                expected: cancels(&OPEN_CANCELLED),
            },
            Case {
                name: "a requester written in capitals is matched to its grant",
                prev: Some(&[ALICE]),
                now: &[ALICE],
                standing: Standing::Known,
                records: every_open_and_owed(&ALICE.to_ascii_uppercase()),
                expected: vec![],
            },
            Case {
                name: "a grant still held ends nothing",
                prev: Some(&[ALICE]),
                now: &[ALICE],
                standing: Standing::Forgotten,
                records: every_open_and_owed(ALICE),
                expected: vec![],
            },
            Case {
                name: "a holder whose grant is gone and who never had tasks is cleaned up",
                prev: Some(&[ALICE]),
                now: &[],
                standing: Standing::Blocked,
                records: vec![],
                expected: clean_up(ALICE),
            },
        ];
        for case in cases {
            let mut endings = GrantEndings {
                holders: case.prev.map(set),
                ending: BTreeMap::new(),
            };
            let actions = endings.decide(set(case.now), |_| case.standing, &case.records);
            assert_eq!(actions, case.expected, "{}", case.name);
        }
    }

    #[test]
    fn an_ending_lasts_until_cleaned_up_and_a_new_grant_or_a_block_changes_it() {
        let mut endings = GrantEndings::default();
        let records = every_open_and_owed(ALICE);
        let known = |_: &str| Standing::Known;
        endings.decide(set(&[ALICE]), known, &records);

        assert_eq!(
            endings.decide(set(&[]), known, &records),
            cancels(&OPEN_CANCELLED)
        );
        let owed = vec![record(ALICE, "t-owed", vec![TaskEvent::Cancel { deadline: 1 }])];
        assert_eq!(endings.decide(set(&[]), known, &owed), vec![]);
        assert_eq!(
            endings.decide(set(&[]), |_| Standing::Blocked, &owed),
            purge(ALICE)
        );
        assert_eq!(endings.decide(set(&[]), known, &owed), purge(ALICE));
        assert_eq!(endings.decide(set(&[]), known, &[]), clean_up(ALICE));
        assert_eq!(endings.decide(set(&[]), known, &[]), clean_up(ALICE));
        endings.cleaned_up(ALICE);
        assert_eq!(endings.decide(set(&[]), known, &[]), vec![]);

        endings.decide(set(&[ALICE]), known, &records);
        endings.decide(set(&[]), known, &[]);
        assert_eq!(endings.decide(set(&[ALICE]), known, &records), vec![]);
    }
}
