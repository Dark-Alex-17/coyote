//! What the worker does when a requester's work grant goes, whichever process took it
//! back. `GrantEndings::decide` works out, with no I/O, whose grant is gone and what is
//! left to do about each one; the scheduler methods below carry it out. An identity the
//! trust list still knows, as after a revoke or an untrust, has its tasks cancelled and
//! answered; a blocked or forgotten one has its runs killed and its tasks dropped with no
//! reply. Either way the grants of the files published to it are revoked at once, and
//! once none of its tasks is left, its sessions go through the scheduler's session
//! removal sweep, then its work dir and its runs group go.

use super::boxes::BoxRuntime;
use super::runs_bridge::{self, RunId, RunsSnapshot};
use super::scheduler::{Scheduler, bounded, run_of};
use crate::mesh::redact_hashes;
use crate::mesh::request::short;
use crate::mesh::trust::{TrustStore, parse_hash};
use crate::mesh::work::area::WorkArea;
use crate::mesh::work::constants::WORK_CANCEL_GRACE_SECS;
use crate::mesh::work::fields::FailureReason;
use crate::mesh::work::task::{TaskEvent, TaskRecord, TaskState};
use crate::worker_run::protocol::WorkerTaskId;

use anyhow::{Context, Result};
use log::{Level, debug, log, warn};
use rns_transport::hash::AddressHash;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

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

/// A step of ending an identity's work that can fail and is tried again next tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Step {
    Kill,
    DropTasks,
    Artifacts,
    Sessions,
    WorkDir,
    RunsGroup,
}

/// What the scheduler keeps between ticks about grants that ended.
#[derive(Debug, Default, Clone)]
pub(crate) struct GrantEndings {
    /// Who held a work grant at the last tick; `None` before the first.
    holders: Option<BTreeSet<String>>,
    /// Each identity whose grant ended and whose work is not all gone yet.
    ending: BTreeMap<String, EndingKind>,
    /// The steps that failed for an ending identity and have not succeeded since, so a
    /// step failing every tick warns once.
    failures: BTreeSet<(String, Step)>,
    /// The clean-up steps already done for an identity with no task left, so a clean-up
    /// held up by its runs group redoes nothing else each tick.
    done: BTreeSet<(String, Step)>,
    /// Whether the trust list was missing at the last tick.
    trust_list_missing: bool,
    /// Whether the work an earlier worker left behind was found and decided on, so it is
    /// not looked for again.
    leftovers_found: bool,
    /// Whether looking for that work failed at the last try.
    leftover_scan_failing: bool,
}

impl GrantEndings {
    /// `holders` is who holds a work grant now. A grant ended when its holder had one at
    /// the last tick, or when the queue holds a task of an identity with none, which
    /// covers a grant taken back while the worker was down. So does an identity in
    /// `leftovers`, one with a work dir or a session, with no grant, so what it left
    /// behind goes even with no task of it queued. A grant that only stopped covering a
    /// task's profile is still a grant, so its tasks wait. An identity granted again
    /// stops ending.
    pub(crate) fn decide(
        &mut self,
        holders: BTreeSet<String>,
        standing: impl Fn(&str) -> Standing,
        records: &[TaskRecord],
        leftovers: &BTreeSet<String>,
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
            .chain(leftovers)
            .filter(|identity| !holders.contains(*identity))
            .cloned()
            .collect();
        self.ending
            .retain(|identity, _| !holders.contains(identity));
        let ending = &self.ending;
        self.failures
            .retain(|(identity, _)| ending.contains_key(identity));
        // A task held again can come with new sessions and files, so its clean-up
        // starts over.
        self.done
            .retain(|(identity, _)| ending.contains_key(identity) && !held.contains_key(identity));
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
        self.failures.retain(|(failed, _)| failed != identity);
        self.done.retain(|(done, _)| done != identity);
    }

    fn ending_identities(&self) -> BTreeSet<String> {
        self.ending.keys().cloned().collect()
    }

    /// True while the identity's tasks are to be dropped unanswered, so no reply goes
    /// out for one of them even when the purge is held up.
    pub(crate) fn is_purging(&self, identity: &str) -> bool {
        self.ending.get(&identity.to_ascii_lowercase()) == Some(&EndingKind::Purge)
    }

    /// The level to log a failed step at: warn the first time, debug while it keeps
    /// failing.
    fn note_failure(&mut self, identity: &str, step: Step) -> Level {
        if self.failures.insert((identity.to_string(), step)) {
            Level::Warn
        } else {
            Level::Debug
        }
    }

    fn step_ok(&mut self, identity: &str, step: Step) {
        self.failures.remove(&(identity.to_string(), step));
    }

    fn step_done(&mut self, identity: &str, step: Step) {
        self.step_ok(identity, step);
        self.done.insert((identity.to_string(), step));
    }

    fn is_done(&self, identity: &str, step: Step) -> bool {
        self.done.contains(&(identity.to_string(), step))
    }

    /// True only on the first tick the trust list is found missing.
    fn trust_list_gone(&mut self, on_disk: bool) -> bool {
        let first = !on_disk && !self.trust_list_missing;
        self.trust_list_missing = !on_disk;
        first
    }

    /// The level to log a failed look for leftover work at: warn the first time, debug
    /// while it keeps failing.
    fn leftover_scan_failed(&mut self) -> Level {
        if std::mem::replace(&mut self.leftover_scan_failing, true) {
            Level::Debug
        } else {
            Level::Warn
        }
    }
}

impl<R: BoxRuntime + Send + Sync + 'static> Scheduler<R> {
    /// Runs before the tick reads the queue for `plan`, so a cancelled task's run is
    /// stopped in the same tick and the reply sweep never sees a purged task. The trust
    /// list is re-read when another process wrote it; one that no longer parses keeps
    /// the list loaded last, so a broken file never reads as every grant gone. A missing
    /// file loads as an empty list, so while it is missing nothing is decided and the
    /// holders stay as they were, for the next good read to see what really went.
    /// What an earlier worker left behind is looked for until a look succeeds and its
    /// decision is made, so a sessions index that cannot be read holds up only that.
    pub(super) async fn end_removed_grants(&mut self, runs: &RunsSnapshot, now: u64) -> Result<()> {
        let trust = Arc::clone(&self.setup.trust);
        // Snapshot first: every task in it was admitted under a grant check made before
        // the holders are read, so a grant given in between never reads as removed.
        let snapshot = self.queue.snapshot()?;
        let leftovers = if self.grant_endings.leftovers_found {
            Some(BTreeSet::new())
        } else {
            match self.leftover_identities().await {
                Ok(found) => Some(found),
                Err(err) => {
                    log!(
                        self.grant_endings.leftover_scan_failed(),
                        "Work an earlier worker left behind was not looked for: {}",
                        redact_hashes(&format!("{err:#}"))
                    );
                    None
                }
            }
        };
        let was_on_disk = trust.list_loaded_from_disk();
        let holders = trust
            .work_grants()
            .into_iter()
            .map(|held| held.identity)
            .collect();
        let mut endings = self.grant_endings.clone();
        let actions = endings.decide(
            holders,
            |identity| Standing::of(&trust, identity),
            snapshot.records(),
            leftovers.as_ref().unwrap_or(&BTreeSet::new()),
        );
        // Checked on both sides of every read the decision made, so a file that went
        // missing in between is never taken for one that lists nobody.
        let on_disk = was_on_disk && trust.list_loaded_from_disk();
        if self.grant_endings.trust_list_gone(on_disk) {
            warn!(
                "Work grants are not checked while the mesh trust list is missing; no work is ended"
            );
        }
        if !on_disk {
            return Ok(());
        }
        endings.trust_list_missing = false;
        if leftovers.is_some() {
            endings.leftovers_found = true;
            endings.leftover_scan_failing = false;
        }
        self.grant_endings = endings;
        let artifacts_ended = self.end_artifact_grants().await;
        for action in actions {
            match action {
                EndingAction::Cancel { task } => self.cancel_ungranted(&task, now),
                EndingAction::Purge { identity } => {
                    self.purge(&identity, snapshot.records(), runs, now).await;
                }
                EndingAction::CleanUp { identity } => {
                    if self.clean_up(&identity, runs).await && artifacts_ended {
                        debug!("Work of {identity} is all removed now that its grant is gone");
                        self.grant_endings.cleaned_up(&identity);
                    }
                }
            }
        }
        Ok(())
    }

    /// Revokes the grants of the files published to every ending identity. Tried each
    /// tick while it is ending, so a reply published after the grant went loses its
    /// grants too. False when the revoking failed.
    async fn end_artifact_grants(&mut self) -> bool {
        let identities = self.grant_endings.ending_identities();
        if identities.is_empty() {
            return true;
        }
        let index = Arc::clone(&self.setup.index);
        let grants = Arc::clone(&self.setup.grants);
        let ended = identities.clone();
        let ending = async {
            tokio::task::spawn_blocking(move || index.end_grants_of(&ended, &grants))
                .await
                .context("The artifact grant removal did not finish")?
        };
        match bounded("end the artifact grants", ending).await {
            Ok(_) => {
                for identity in &identities {
                    self.grant_endings.step_ok(identity, Step::Artifacts);
                }
                true
            }
            Err(err) => {
                let level = identities
                    .iter()
                    .map(|identity| self.grant_endings.note_failure(identity, Step::Artifacts))
                    .min()
                    .unwrap_or(Level::Debug);
                log!(
                    level,
                    "Work artifact grants of {} requesters whose grant ended could not be revoked: {}",
                    identities.len(),
                    redact_hashes(&format!("{err:#}"))
                );
                false
            }
        }
    }

    fn cancel_ungranted(&mut self, task: &str, now: u64) {
        let deadline = now.saturating_add(WORK_CANCEL_GRACE_SECS);
        let cancel = TaskEvent::Cancel {
            deadline,
            reason: FailureReason::Cancelled,
        };
        match self.queue.transition(task, cancel, now) {
            Ok(()) => debug!("Work task {task} is cancelled: its requester's grant is gone"),
            Err(err) => {
                warn!("Work task {task} could not be cancelled after its grant went: {err}")
            }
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
            if live {
                let killed = bounded(
                    "kill the run",
                    runs_bridge::kill(&self.setup.runs, RunId(run)),
                )
                .await;
                if let Err(err) = killed {
                    log!(
                        self.grant_endings.note_failure(identity, Step::Kill),
                        "Work run {run} could not be killed: {err:#}"
                    );
                    return;
                }
            }
            self.stop_box_of(record).await;
        }
        self.grant_endings.step_ok(identity, Step::Kill);
        let purged = match self.queue.purge_requester(identity, now) {
            Ok(purged) => purged,
            Err(err) => {
                log!(
                    self.grant_endings.note_failure(identity, Step::DropTasks),
                    "Work tasks of {} could not be dropped after its grant went: {err}",
                    short(identity)
                );
                return;
            }
        };
        self.grant_endings.step_ok(identity, Step::DropTasks);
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
    async fn clean_up(&mut self, identity: &str, runs: &RunsSnapshot) -> bool {
        let Some(hash) = parse_hash(identity) else {
            warn!(
                "Work requester {} is not a user ID, so nothing of it is removed",
                short(identity)
            );
            return true;
        };
        if !self.grant_endings.is_done(identity, Step::Sessions) {
            match self.queue_sessions_removal(&hash) {
                Ok(false) => self.grant_endings.step_done(identity, Step::Sessions),
                Ok(true) => {
                    self.grant_endings.step_ok(identity, Step::Sessions);
                    return false;
                }
                Err(err) => {
                    log!(
                        self.grant_endings.note_failure(identity, Step::Sessions),
                        "Work sessions of {} could not be removed: {}",
                        short(identity),
                        redact_hashes(&format!("{err:#}"))
                    );
                    return false;
                }
            }
        }
        if !self.grant_endings.is_done(identity, Step::WorkDir) {
            if let Err(err) = self.remove_work_dir(hash).await {
                log!(
                    self.grant_endings.note_failure(identity, Step::WorkDir),
                    "Work dir of {} could not be removed: {}",
                    short(identity),
                    redact_hashes(&format!("{err:#}"))
                );
                return false;
            }
            self.grant_endings.step_done(identity, Step::WorkDir);
        }
        self.remove_group(identity, &hash, runs).await
    }

    /// Moves the identity's sessions onto the index's pending removals, for
    /// `sweep_sessions` to remove their boxes and state dirs with the sessions lock
    /// released. True while any of them is still pending. A session opened since the
    /// last pass is moved too, and the sweep is brought forward to this tick for it.
    fn queue_sessions_removal(&mut self, identity: &AddressHash) -> Result<bool> {
        let (moved, held) = self.with_sessions(|sessions| {
            let moved = !sessions.purge_identity(identity).is_empty();
            ((moved, sessions.holds_identity(identity)), moved)
        })?;
        if moved {
            self.next_session_sweep = 0;
        }
        Ok(held)
    }

    async fn remove_work_dir(&self, identity: AddressHash) -> Result<()> {
        let work_root = self.setup.work_root.clone();
        let removal = async {
            tokio::task::spawn_blocking(move || {
                WorkArea::remove_identity_dir(&work_root, &identity)
            })
            .await
            .context("The work dir removal did not finish")?
        };
        bounded("remove the work dir", removal).await
    }

    /// The identities a worker that stopped may have left work behind for: each with a
    /// work dir, each with a session, live or pending removal, and each with a published
    /// file.
    async fn leftover_identities(&self) -> Result<BTreeSet<String>> {
        let work_root = self.setup.work_root.clone();
        let index = Arc::clone(&self.setup.index);
        let listing = async {
            tokio::task::spawn_blocking(move || {
                Ok::<_, anyhow::Error>((WorkArea::identity_dirs(&work_root)?, index.identities()?))
            })
            .await
            .context("The work dir listing did not finish")?
        };
        let (dirs, published) = bounded("list the work dirs", listing).await?;
        let sessions = self.with_sessions(|sessions| (sessions.identities(), false))?;
        Ok(dirs
            .into_iter()
            .chain(sessions)
            .map(|identity| identity.to_hex_string())
            .chain(
                published
                    .iter()
                    .map(|identity| identity.to_ascii_lowercase()),
            )
            .collect())
    }

    /// Asks the runs queue only once the tick's snapshot shows the group empty, so a
    /// group kept by runs nobody cleared makes no runs queue call each tick.
    async fn remove_group(
        &mut self,
        identity: &str,
        hash: &AddressHash,
        runs: &RunsSnapshot,
    ) -> bool {
        let group = runs_bridge::requester_group(hash);
        if runs_bridge::group_limit_in(runs, hash).is_none() {
            return true;
        }
        if runs.runs.iter().any(|run| run.group == group) {
            return false;
        }
        let removed = bounded(
            "remove the requester's runs group",
            runs_bridge::remove_group_if_empty(&self.setup.runs, hash),
        )
        .await;
        match removed {
            Ok(removed) => {
                self.grant_endings.step_ok(identity, Step::RunsGroup);
                removed
            }
            Err(err) => {
                log!(
                    self.grant_endings.note_failure(identity, Step::RunsGroup),
                    "Work runs group {group} could not be removed: {err:#}"
                );
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::work::fields::SessionFlag;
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
        let cancel = || TaskEvent::Cancel {
            deadline: 10,
            reason: FailureReason::Cancelled,
        };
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
        identities
            .iter()
            .map(|identity| identity.to_string())
            .collect()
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
            leftovers: &'static [&'static str],
            standing: Standing,
            records: Vec<TaskRecord>,
            expected: Vec<EndingAction>,
        }
        let cases = [
            Case {
                name: "a revoked holder still known has its open tasks cancelled",
                prev: Some(&[ALICE, BOB]),
                now: &[BOB],
                leftovers: &[],
                standing: Standing::Known,
                records: [every_open_and_owed(ALICE), every_open_and_owed(BOB)].concat(),
                expected: cancels(&OPEN_CANCELLED),
            },
            Case {
                name: "a blocked holder is purged",
                prev: Some(&[ALICE, BOB]),
                now: &[BOB],
                leftovers: &[],
                standing: Standing::Blocked,
                records: every_open_and_owed(ALICE),
                expected: purge(ALICE),
            },
            Case {
                name: "a forgotten holder is purged",
                prev: Some(&[ALICE]),
                now: &[],
                leftovers: &[],
                standing: Standing::Forgotten,
                records: every_open_and_owed(ALICE),
                expected: purge(ALICE),
            },
            Case {
                name: "a holder with nothing but tombstones goes straight to clean up",
                prev: Some(&[ALICE]),
                now: &[],
                leftovers: &[],
                standing: Standing::Known,
                records: vec![tombstone(ALICE, "t-retired")],
                expected: clean_up(ALICE),
            },
            Case {
                name: "a task held with no grant behind it ends on the first tick",
                prev: None,
                now: &[BOB],
                leftovers: &[],
                standing: Standing::Known,
                records: [every_open_and_owed(ALICE), every_open_and_owed(BOB)].concat(),
                expected: cancels(&OPEN_CANCELLED),
            },
            Case {
                name: "a requester written in capitals is matched to its grant",
                prev: Some(&[ALICE]),
                now: &[ALICE],
                leftovers: &[],
                standing: Standing::Known,
                records: every_open_and_owed(&ALICE.to_ascii_uppercase()),
                expected: vec![],
            },
            Case {
                name: "a grant still held ends nothing",
                prev: Some(&[ALICE]),
                now: &[ALICE],
                leftovers: &[],
                standing: Standing::Forgotten,
                records: every_open_and_owed(ALICE),
                expected: vec![],
            },
            Case {
                name: "a holder whose grant is gone and who never had tasks is cleaned up",
                prev: Some(&[ALICE]),
                now: &[],
                leftovers: &[],
                standing: Standing::Blocked,
                records: vec![],
                expected: clean_up(ALICE),
            },
            Case {
                name: "an identity that left work behind with no grant is cleaned up on the first tick",
                prev: None,
                now: &[BOB],
                leftovers: &[ALICE, BOB],
                standing: Standing::Known,
                records: vec![],
                expected: clean_up(ALICE),
            },
            Case {
                name: "a blocked identity that left work behind is purged on the first tick",
                prev: None,
                now: &[],
                leftovers: &[ALICE],
                standing: Standing::Blocked,
                records: every_open_and_owed(ALICE),
                expected: purge(ALICE),
            },
            Case {
                name: "what a granted identity left behind ends nothing",
                prev: None,
                now: &[ALICE],
                leftovers: &[ALICE],
                standing: Standing::Forgotten,
                records: vec![],
                expected: vec![],
            },
            Case {
                name: "what was left behind ends an identity on a later tick too",
                prev: Some(&[ALICE]),
                now: &[ALICE],
                leftovers: &[BOB],
                standing: Standing::Forgotten,
                records: vec![],
                expected: clean_up(BOB),
            },
        ];
        for case in cases {
            let mut endings = GrantEndings {
                holders: case.prev.map(set),
                ..GrantEndings::default()
            };
            let actions = endings.decide(
                set(case.now),
                |_| case.standing,
                &case.records,
                &set(case.leftovers),
            );
            assert_eq!(actions, case.expected, "{}", case.name);
        }
    }

    #[test]
    fn an_ending_lasts_until_cleaned_up_and_a_new_grant_or_a_block_changes_it() {
        let mut endings = GrantEndings::default();
        let records = every_open_and_owed(ALICE);
        let known = |_: &str| Standing::Known;
        endings.decide(set(&[ALICE]), known, &records, &set(&[]));

        assert_eq!(
            endings.decide(set(&[]), known, &records, &set(&[])),
            cancels(&OPEN_CANCELLED)
        );
        let owed = vec![record(
            ALICE,
            "t-owed",
            vec![TaskEvent::Cancel {
                deadline: 1,
                reason: FailureReason::Cancelled,
            }],
        )];
        assert_eq!(endings.decide(set(&[]), known, &owed, &set(&[])), vec![]);
        assert_eq!(
            endings.decide(set(&[]), |_| Standing::Blocked, &owed, &set(&[])),
            purge(ALICE)
        );
        assert_eq!(
            endings.decide(set(&[]), known, &owed, &set(&[])),
            purge(ALICE)
        );
        assert_eq!(
            endings.decide(set(&[]), known, &[], &set(&[])),
            clean_up(ALICE)
        );
        assert_eq!(
            endings.decide(set(&[]), known, &[], &set(&[])),
            clean_up(ALICE)
        );
        endings.cleaned_up(ALICE);
        assert_eq!(endings.decide(set(&[]), known, &[], &set(&[])), vec![]);

        endings.decide(set(&[ALICE]), known, &records, &set(&[]));
        endings.decide(set(&[]), known, &[], &set(&[]));
        assert_eq!(
            endings.decide(set(&[ALICE]), known, &records, &set(&[])),
            vec![]
        );
    }

    #[test]
    fn an_ending_found_from_what_was_left_behind_lasts_until_cleaned_up() {
        let mut endings = GrantEndings::default();
        let known = |_: &str| Standing::Known;
        assert_eq!(
            endings.decide(set(&[]), known, &[], &set(&[ALICE])),
            clean_up(ALICE)
        );
        assert_eq!(
            endings.decide(set(&[]), known, &[], &set(&[])),
            clean_up(ALICE)
        );
        endings.cleaned_up(ALICE);
        assert_eq!(endings.decide(set(&[]), known, &[], &set(&[])), vec![]);
    }

    #[test]
    fn a_failing_step_warns_once_until_it_succeeds_or_the_ending_ends() {
        let mut endings = GrantEndings::default();
        endings.decide(set(&[ALICE, BOB]), |_| Standing::Known, &[], &set(&[]));
        endings.decide(set(&[]), |_| Standing::Known, &[], &set(&[]));

        assert_eq!(endings.note_failure(ALICE, Step::Kill), Level::Warn);
        assert_eq!(endings.note_failure(ALICE, Step::Kill), Level::Debug);
        assert_eq!(endings.note_failure(ALICE, Step::WorkDir), Level::Warn);
        assert_eq!(endings.note_failure(BOB, Step::Kill), Level::Warn);
        endings.step_ok(ALICE, Step::Kill);
        assert_eq!(endings.note_failure(ALICE, Step::Kill), Level::Warn);

        endings.cleaned_up(ALICE);
        assert_eq!(endings.note_failure(ALICE, Step::WorkDir), Level::Warn);
        assert_eq!(endings.note_failure(BOB, Step::Kill), Level::Debug);
        endings.decide(set(&[BOB]), |_| Standing::Known, &[], &set(&[]));
        assert_eq!(endings.note_failure(BOB, Step::Kill), Level::Warn);
    }

    #[test]
    fn a_done_clean_up_step_stays_done_until_a_task_is_held_again_or_the_ending_ends() {
        let mut endings = GrantEndings::default();
        let known = |_: &str| Standing::Known;
        endings.decide(set(&[ALICE, BOB]), known, &[], &set(&[]));
        endings.decide(set(&[]), known, &[], &set(&[]));

        endings.note_failure(ALICE, Step::Sessions);
        endings.step_done(ALICE, Step::Sessions);
        endings.step_done(BOB, Step::WorkDir);
        assert_eq!(endings.note_failure(ALICE, Step::Sessions), Level::Warn);
        endings.decide(set(&[]), known, &[], &set(&[]));
        assert!(endings.is_done(ALICE, Step::Sessions));
        assert!(!endings.is_done(ALICE, Step::WorkDir));

        endings.decide(set(&[]), known, &[record(ALICE, "t1", vec![])], &set(&[]));
        assert!(!endings.is_done(ALICE, Step::Sessions));
        assert!(endings.is_done(BOB, Step::WorkDir));
        endings.cleaned_up(BOB);
        assert!(!endings.is_done(BOB, Step::WorkDir));
    }

    #[test]
    fn only_a_purge_holds_back_replies() {
        let mut endings = GrantEndings::default();
        endings.decide(set(&[ALICE, BOB]), |_| Standing::Known, &[], &set(&[]));
        endings.decide(
            set(&[]),
            |identity| {
                if identity == ALICE {
                    Standing::Blocked
                } else {
                    Standing::Known
                }
            },
            &[],
            &set(&[]),
        );

        assert!(endings.is_purging(ALICE));
        assert!(endings.is_purging(&ALICE.to_ascii_uppercase()));
        assert!(!endings.is_purging(BOB));
        endings.decide(set(&[ALICE]), |_| Standing::Known, &[], &set(&[]));
        assert!(!endings.is_purging(ALICE));
    }

    #[test]
    fn a_missing_trust_list_is_warned_about_once_each_time_it_goes() {
        let mut endings = GrantEndings::default();
        assert!(!endings.trust_list_gone(true));
        assert!(endings.trust_list_gone(false));
        assert!(!endings.trust_list_gone(false));
        assert!(!endings.trust_list_gone(true));
        assert!(endings.trust_list_gone(false));
    }

    #[test]
    fn a_look_for_leftover_work_that_keeps_failing_warns_once() {
        let mut endings = GrantEndings::default();
        assert_eq!(endings.leftover_scan_failed(), Level::Warn);
        assert_eq!(endings.leftover_scan_failed(), Level::Debug);
    }
}
