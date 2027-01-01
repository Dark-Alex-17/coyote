//! The worker's scheduler: which queued task starts next, when a run is stopped and how a
//! run that ended ends its task. `plan` makes every one of those decisions from a queue
//! snapshot and what the runs queue reported, with no I/O. `Scheduler` gathers that state
//! each tick, carries the plan out and then sends every terminal reply the queue still
//! owes, whoever finished the task.

mod reconcile;

use super::boxes::{BoxRuntime, Boxes, SbxRuntime};
use super::fetch_inputs::{FetchedInput, fetch_inputs, has_references, write_inputs};
use super::grant_endings::GrantEndings;
use super::notices::TaskReports;
use super::publish::{FinishedRun, answered_with_artifacts, capped_answer};
use super::replies::{started_notice, terminal_reply};
use super::runs_bridge::{
    self, RunId, RunsPaths, RunsSnapshot, WorkerEnvDirs, WorkerRunChange, WorkerRunEvent,
    WorkerRunSpec,
};
use crate::config::mesh_config::{MeshFetch, WorkerConfig};
use crate::mesh::file_share::InputFetcher;
use crate::mesh::grants::GrantStore;
use crate::mesh::message::{OutboundPeer, Part, ReplySender};
use crate::mesh::redact_hashes;
use crate::mesh::request::short;
use crate::mesh::trust::{TrustStore, parse_hash};
use crate::mesh::wire_path::WirePath;
use crate::mesh::work::area::{TaskInputs, WorkArea};
use crate::mesh::work::artifacts::{ArtifactIndex, PublishGate};
use crate::mesh::work::constants::{SECS_PER_DAY, WORK_CANCEL_GRACE_SECS};
use crate::mesh::work::fields::{FailureReason, FieldsRefusal, is_expired, unix_secs};
use crate::mesh::work::grant::{UsdAmount, WorkGrant};
use crate::mesh::work::input::{TaskInput, held_inputs, remove_input};
use crate::mesh::work::isolation::{WorkSessionKey, WorkerBoxName};
use crate::mesh::work::profile::{Builtins, CompiledProfile, ProfileSet};
use crate::mesh::work::queue::{QueueSnapshot, QueueUnreadable, WorkQueue};
use crate::mesh::work::sessions::{Evicted, WorkSessions};
use crate::mesh::work::task::{TaskEvent, TaskRecord, TaskState, TaskUsage, TerminalOutcome};
use crate::utils::fs::create_private_dir_all;
use crate::worker_run::protocol::{RunOutcome, RunOutcomeStatus, RunUsage, WorkerTaskId};

use anyhow::{Context, Result, anyhow, bail};
use log::{debug, warn};
use rns_transport::hash::AddressHash;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;

const TICK_EVERY: Duration = Duration::from_secs(1);

/// How often the scheduler expires idle work sessions and removes the ones that went.
const SESSION_SWEEP_EVERY_SECS: u64 = 60;

/// How long one call to the runs queue may take before the tick gives up on it.
const RUNS_CALL_TIMEOUT: Duration = Duration::from_secs(30);

/// How long one reply send may take before the sweep stops waiting for it. The claim on
/// the reply stays, so it is tried again once the claim is old.
const REPLY_SEND_TIMEOUT: Duration = Duration::from_secs(60);

/// How long publishing a finished run's outputs may take before its reply goes out with
/// the answer alone.
pub(crate) const WORK_PUBLISH_TIMEOUT: Duration = Duration::from_secs(60);

/// What `plan` reads besides the queue: the runs queue's report and what the scheduler
/// remembers between ticks.
#[derive(Debug, Default)]
pub(crate) struct RunsView {
    /// What the worker's runs did since the last tick, from `runs_bridge::observe`.
    pub(crate) events: Vec<WorkerRunEvent>,
    /// Each requester's work grant now, by identity hash; a requester missing has none.
    pub(crate) grants: BTreeMap<String, WorkGrant>,
    /// The run timeout of each profile the worker has, by name.
    pub(crate) profile_timeouts: BTreeMap<String, Option<u64>>,
    pub(crate) worker_run_timeout_secs: u64,
    /// Tasks whose run this scheduler already killed, with the reason each ends with.
    pub(crate) stopping: BTreeMap<String, FailureReason>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum SchedulerAction {
    Submit {
        task: String,
    },
    Start {
        task: String,
        started_at: u64,
    },
    /// Tell the requester its task's run started. It follows the task's `Start`, and is
    /// sent only when that `Start` took effect.
    Notify {
        task: String,
    },
    /// Kill the run, then stop its box. A timeout also moves the task to `Cancelling`.
    Stop {
        task: String,
        run_id: u64,
        reason: FailureReason,
    },
    /// The run ended: stop its box, then finish the task. The sweep publishes an
    /// answer's outputs with its reply.
    Settle {
        task: String,
        outcome: TerminalOutcome,
        answer: String,
        usage: Option<TaskUsage>,
    },
    /// End a task that has no run to settle.
    Finish {
        task: String,
        outcome: TerminalOutcome,
    },
}

/// Every decision of one tick, in the order they are carried out: what the runs did,
/// then the stops, then each free thread's next task.
pub(crate) fn plan(queue: &QueueSnapshot, runs: &RunsView, now: u64) -> Vec<SchedulerAction> {
    let records = queue.records();
    let mut actions = Vec::new();
    let mut settled = BTreeSet::new();
    for event in &runs.events {
        let Some(record) = records
            .iter()
            .find(|record| record.id == event.task.as_str() && run_of(record) == Some(event.run.0))
        else {
            continue;
        };
        let task = record.id.clone();
        let stopped = runs
            .stopping
            .get(&task)
            .copied()
            .or_else(|| match *record.state() {
                TaskState::Cancelling { reason, .. } => Some(reason),
                _ => None,
            });
        match &event.change {
            WorkerRunChange::Started => {
                if matches!(record.state(), TaskState::Submitted { .. }) {
                    actions.push(SchedulerAction::Start {
                        task: task.clone(),
                        started_at: now,
                    });
                    actions.push(SchedulerAction::Notify { task });
                }
            }
            WorkerRunChange::Finished { status, outcome } => {
                if outcome.is_none() {
                    debug!(
                        "Work task {task} run ended {} with no outcome",
                        status.as_str()
                    );
                }
                let (outcome, answer, usage) = ended(&task, outcome.as_ref(), stopped, now);
                settled.insert(task.clone());
                actions.push(SchedulerAction::Settle {
                    task,
                    outcome,
                    answer,
                    usage,
                });
            }
            WorkerRunChange::Killed => {
                settled.insert(task.clone());
                actions.push(SchedulerAction::Settle {
                    task,
                    outcome: stopped.unwrap_or(FailureReason::Cancelled).into(),
                    answer: String::new(),
                    usage: None,
                });
            }
        }
    }

    for record in records
        .iter()
        .filter(|record| !settled.contains(&record.id))
    {
        let task = record.id.clone();
        let stopping = runs.stopping.get(&task).copied();
        match *record.state() {
            TaskState::Cancelling {
                run_id,
                deadline,
                reason,
            } => match stopping {
                None => actions.push(SchedulerAction::Stop {
                    task,
                    run_id,
                    reason,
                }),
                Some(reason) if now >= deadline => actions.push(SchedulerAction::Finish {
                    task,
                    outcome: reason.into(),
                }),
                Some(_) => {}
            },
            TaskState::Running { run_id, started_at } if stopping.is_none() => {
                let timeout = run_timeout_secs(
                    runs.profile_timeouts
                        .get(&record.profile)
                        .copied()
                        .flatten(),
                    runs.grants
                        .get(&record.requester)
                        .and_then(|grant| grant.overrides.run_timeout_secs),
                    runs.worker_run_timeout_secs,
                );
                if timeout.is_some_and(|secs| now.saturating_sub(started_at) > secs) {
                    actions.push(SchedulerAction::Stop {
                        task,
                        run_id,
                        reason: FailureReason::RunTimeout,
                    });
                }
            }
            _ => {}
        }
    }

    // A requester's runs group holds its runs to the group's limit, so a free thread's
    // front task is submitted whatever else that requester has in flight.
    let mut busy: BTreeSet<ThreadKey> = records
        .iter()
        .filter(|record| record.state().occupies_thread())
        .map(thread_key)
        .collect();
    for record in records {
        let waiting = match record.state() {
            TaskState::Admitted {} => false,
            TaskState::Accepted { .. } => true,
            _ => continue,
        };
        // The first waiting task of a thread is its front; the ones behind it wait.
        if !busy.insert(thread_key(record)) || !waiting {
            continue;
        }
        if is_expired(record.expires_at_secs, now) {
            actions.push(SchedulerAction::Finish {
                task: record.id.clone(),
                outcome: FailureReason::Expired.into(),
            });
            continue;
        }
        if !runs
            .grants
            .get(&record.requester)
            .is_some_and(|grant| grant.covers(&record.profile))
        {
            continue;
        }
        actions.push(SchedulerAction::Submit {
            task: record.id.clone(),
        });
    }
    actions
}

/// Tasks share a thread when one requester instance sent them on the same thread id.
type ThreadKey<'a> = (&'a str, &'a str, &'a str);

fn thread_key(record: &TaskRecord) -> ThreadKey<'_> {
    (&record.requester, &record.destination, &record.thread)
}

pub(super) fn run_of(record: &TaskRecord) -> Option<u64> {
    match *record.state() {
        TaskState::Submitted { run_id }
        | TaskState::Running { run_id, .. }
        | TaskState::Cancelling { run_id, .. } => Some(run_id),
        _ => None,
    }
}

/// The first of the profile's, the grant's and the worker's timeout that is set; `0`
/// is no limit.
fn run_timeout_secs(profile: Option<u64>, grant: Option<u64>, worker: u64) -> Option<u64> {
    match profile.or(grant).unwrap_or(worker) {
        0 => None,
        secs => Some(secs),
    }
}

/// How a run that finished ends its task. A run this scheduler stopped ends with the
/// stop's reason whatever it reported; what it spent still counts.
fn ended(
    task: &str,
    outcome: Option<&RunOutcome>,
    stopped: Option<FailureReason>,
    now: u64,
) -> (TerminalOutcome, String, Option<TaskUsage>) {
    let usage = outcome.map(|outcome| usage_of(task, &outcome.usage, now));
    let (ended, answer) = match (stopped, outcome) {
        (Some(reason), _) => (reason.into(), String::new()),
        (None, Some(outcome)) => match outcome.status {
            RunOutcomeStatus::Answered => (TerminalOutcome::Answered {}, outcome.content.clone()),
            RunOutcomeStatus::Failed => (FailureReason::Error.into(), String::new()),
            RunOutcomeStatus::Expired => (FailureReason::Expired.into(), String::new()),
        },
        (None, None) => (FailureReason::Error.into(), String::new()),
    };
    (ended, answer, usage)
}

/// What the run reported spending. The box wrote it, so it is advisory: a cost that is
/// not a dollar amount counts as none rather than being trusted.
fn usage_of(task: &str, usage: &RunUsage, at: u64) -> TaskUsage {
    let tokens = usage
        .input_tokens
        .unwrap_or(0)
        .saturating_add(usage.output_tokens.unwrap_or(0));
    let cost_usd = UsdAmount::new(usage.cost_usd.unwrap_or(0.0)).unwrap_or_else(|| {
        warn!("Work task {task} run reported a cost that is not a dollar amount; none is counted");
        UsdAmount::new(0.0).expect("zero is a dollar amount")
    });
    TaskUsage {
        tokens,
        cost_usd,
        at,
    }
}

/// What `Scheduler::new` needs from the worker.
pub(crate) struct SchedulerSetup<R: BoxRuntime = SbxRuntime> {
    pub(crate) cache_dir: PathBuf,
    pub(crate) work_root: PathBuf,
    /// The owner's config dir, which every run loads.
    pub(crate) config_dir: PathBuf,
    pub(crate) run_timeout_secs: u64,
    pub(crate) runs: RunsPaths,
    pub(crate) trust: Arc<TrustStore>,
    pub(crate) profiles: ProfileSet,
    pub(crate) boxes: Arc<Boxes<R>>,
    /// The lock intake holds around the sessions index, held here for the same reason.
    pub(crate) sessions_lock: Arc<Mutex<()>>,
    pub(crate) replies: Arc<dyn ReplySender>,
    /// Fetches the input files a task names by reference from its requester.
    pub(crate) inputs: Arc<dyn InputFetcher>,
    /// Where a finished run's outputs are recorded and granted to its requester.
    pub(crate) index: Arc<ArtifactIndex>,
    pub(crate) grants: Arc<GrantStore>,
    pub(crate) worker: WorkerConfig,
    pub(crate) fetch: MeshFetch,
    /// `WORK_PUBLISH_TIMEOUT` outside tests.
    pub(crate) publish_timeout: Duration,
    pub(crate) reports: TaskReports,
}

pub(crate) struct Scheduler<R: BoxRuntime = SbxRuntime> {
    pub(super) queue: WorkQueue,
    pub(super) setup: SchedulerSetup<R>,
    prev_runs: Option<RunsSnapshot>,
    /// The run events whose `Start` or `Settle` did not take effect, fed to the next tick
    /// again: `observe` reports each change once. `plan` ignores one whose task no longer
    /// holds its run, and such an event is not kept again.
    pub(super) replay: Vec<WorkerRunEvent>,
    pub(super) stopping: BTreeMap<String, FailureReason>,
    /// Each answered task whose reply has not gone out yet.
    pub(super) answers: BTreeMap<String, SettledAnswer>,
    /// Each task whose reference inputs are being fetched, by task id.
    pub(super) fetching: BTreeMap<String, InputsFetch>,
    /// Publishes cancelled when they ran past `publish_timeout`, still finishing on
    /// their threads; dropped once done.
    late_publishes: Vec<JoinHandle<Result<OutboundPeer>>>,
    pub(super) grant_endings: GrantEndings,
    /// Whether every task a previous worker process left in flight has been decided.
    reattached: bool,
    pub(super) next_session_sweep: u64,
}

pub(super) struct SettledAnswer {
    text: String,
    /// False when the box stop failed, so a process of the run may still change its
    /// outputs and the box is stopped again before any are published.
    box_stopped: bool,
}

pub(super) struct InputsFetch {
    requester: String,
    job: JoinHandle<Result<Vec<FetchedInput>>>,
}

/// A dropped `JoinHandle` detaches its job, so a fetch is aborted here instead: the
/// scheduler may be dropped mid-tick at the stop, past the point `run` can abort it.
impl Drop for InputsFetch {
    fn drop(&mut self) {
        self.job.abort();
    }
}

struct Placement {
    task: WorkerTaskId,
    identity: AddressHash,
    key: WorkSessionKey,
    area: WorkArea,
    box_name: WorkerBoxName,
}

/// Whether a submit may use its session now. A failed removal is retried on a later
/// tick like a sweep's; any other error reading or writing the index fails the task.
enum Purge {
    Ready,
    Deferred,
    RemovalFailed(anyhow::Error),
}

impl<R: BoxRuntime + Send + Sync + 'static> Scheduler<R> {
    pub(crate) fn new(setup: SchedulerSetup<R>) -> Result<Self, QueueUnreadable> {
        Ok(Self {
            queue: WorkQueue::open(&setup.cache_dir)?.with_observer(setup.reports.observer()),
            setup,
            prev_runs: None,
            replay: Vec::new(),
            stopping: BTreeMap::new(),
            answers: BTreeMap::new(),
            fetching: BTreeMap::new(),
            late_publishes: Vec::new(),
            grant_endings: GrantEndings::default(),
            reattached: false,
            next_session_sweep: 0,
        })
    }

    /// Ticks every second until `stop` resolves. A tick runs to its end once started;
    /// the input fetches still running are aborted at the stop. Late publishes are not
    /// awaited there: their gate is cancelled, so they write nothing.
    pub(crate) async fn run(mut self, stop: impl Future<Output = ()>) {
        let mut ticks = tokio::time::interval(TICK_EVERY);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        tokio::pin!(stop);
        loop {
            tokio::select! {
                biased;
                () = &mut stop => return,
                _ = ticks.tick() => {}
            }
            if let Err(err) = self.tick(unix_secs(SystemTime::now())).await {
                warn!("Work scheduler tick failed: {err:#}");
            }
        }
    }

    /// One pass: reads the runs queue, decides the tasks a previous worker process left
    /// in flight until every one is decided, ends the work of every requester whose grant
    /// is gone, reads the work queue, carries out `plan` and then answers every task that
    /// still owes its terminal reply. A failure on one task is logged and leaves the rest
    /// of the tick running; only state the tick cannot read fails it.
    pub(crate) async fn tick(&mut self, now: u64) -> Result<()> {
        let next = bounded(
            "read the runs queue",
            runs_bridge::snapshot(&self.setup.runs),
        )
        .await?;
        // Reattach goes first: a purge drops its tasks, and reattach would then take
        // their runs, which the purge killed after `next` was read, for untracked ones
        // to kill again.
        if !self.reattached {
            let snapshot = self.queue.snapshot()?;
            self.reattached = self.reattach(&snapshot, &next, now).await;
        }
        self.end_removed_grants(&next, now).await?;
        // Read before the kept events are taken, so a queue that cannot be read keeps
        // them for the next tick.
        let snapshot = self.queue.snapshot()?;
        let mut events = std::mem::take(&mut self.replay);
        if let Some(prev) = &self.prev_runs {
            events.extend(runs_bridge::observe(&self.setup.runs, prev, &next));
        }
        let view = self.view(&snapshot, events);
        self.prev_runs = Some(next);

        let mut unapplied = BTreeSet::new();
        for action in plan(&snapshot, &view, now) {
            let task = match &action {
                SchedulerAction::Submit { task }
                | SchedulerAction::Start { task, .. }
                | SchedulerAction::Notify { task }
                | SchedulerAction::Stop { task, .. }
                | SchedulerAction::Settle { task, .. }
                | SchedulerAction::Finish { task, .. } => task.clone(),
            };
            let Some(record) = snapshot.records().iter().find(|record| record.id == task) else {
                continue;
            };
            // The replayed event plans the `Start` and its notice again next tick.
            if matches!(action, SchedulerAction::Notify { .. }) && unapplied.contains(&task) {
                continue;
            }
            let from_event = matches!(
                action,
                SchedulerAction::Start { .. } | SchedulerAction::Settle { .. }
            );
            if !self.apply(action, record, now).await && from_event {
                unapplied.insert(task);
            }
        }
        self.replay = view
            .events
            .into_iter()
            .filter(|event| unapplied.contains(event.task.as_str()))
            .collect();
        self.sweep(now).await?;
        self.sweep_sessions(now).await;
        Ok(())
    }

    fn view(&self, snapshot: &QueueSnapshot, events: Vec<WorkerRunEvent>) -> RunsView {
        let mut view = RunsView {
            events,
            worker_run_timeout_secs: self.setup.run_timeout_secs,
            stopping: self.stopping.clone(),
            ..RunsView::default()
        };
        for record in snapshot.records() {
            let requester = &record.requester;
            if !view.grants.contains_key(requester)
                && let Some(grant) = self.setup.trust.work_grant(requester)
            {
                view.grants.insert(requester.clone(), grant);
            }
            if let Some(profile) = self.setup.profiles.get(&record.profile) {
                view.profile_timeouts
                    .insert(profile.name().to_string(), profile.run_timeout_secs());
            }
        }
        view
    }

    /// False when a `Start`, `Settle` or `Finish` did not take effect. A submit or a stop
    /// that fails is planned again from the queue, so it reports true, and so does a
    /// notice, which is never sent again.
    async fn apply(&mut self, action: SchedulerAction, record: &TaskRecord, now: u64) -> bool {
        match action {
            SchedulerAction::Submit { .. } => {
                self.submit(record, now).await;
                true
            }
            SchedulerAction::Start { task, started_at } => {
                if let Err(err) = self
                    .queue
                    .transition(&task, TaskEvent::Start { started_at }, now)
                {
                    warn!("Work task {task} could not be marked running: {err}");
                    return false;
                }
                true
            }
            SchedulerAction::Notify { .. } => {
                self.notify_started(record).await;
                true
            }
            SchedulerAction::Stop { run_id, reason, .. } => {
                self.stop(record, run_id, reason, now).await;
                true
            }
            SchedulerAction::Settle {
                task,
                outcome,
                answer,
                usage,
            } => {
                let answered = outcome == (TerminalOutcome::Answered {});
                let box_stopped = self.stop_box_of(record).await;
                if !self.finish(record, outcome, usage, now) {
                    return false;
                }
                if answered {
                    self.answers.insert(
                        task,
                        SettledAnswer {
                            text: answer,
                            box_stopped,
                        },
                    );
                }
                true
            }
            SchedulerAction::Finish { outcome, .. } => self.finish(record, outcome, None, now),
        }
    }

    fn place(&self, record: &TaskRecord) -> Result<Placement> {
        let task = WorkerTaskId::parse(&record.id)?;
        let (Some(identity), Some(destination)) = (
            parse_hash(&record.requester),
            parse_hash(&record.destination),
        ) else {
            bail!(
                "Work task {} names a requester that is not a hash",
                record.id
            );
        };
        let key = WorkSessionKey::new(&identity, &destination, &record.thread);
        Ok(Placement {
            task,
            identity,
            area: WorkArea::new(&self.setup.work_root, &identity, &key),
            box_name: key.box_name(),
            key,
        })
    }

    /// The task's run is staged and queued in its requester's group; a failure on the
    /// way ends the task, since its input may already be gone. A grant taken back since
    /// the plan leaves the task waiting. A task with reference inputs waits for them on
    /// the ticks before.
    async fn submit(&mut self, record: &TaskRecord, now: u64) {
        let Some(grant) = self.setup.trust.work_grant(&record.requester) else {
            return;
        };
        let outcome = match self.queue_run(record, &grant, now).await {
            Ok(()) => return,
            Err(Ended(outcome, err)) => {
                warn!("Work task {} could not be started: {err:#}", record.id);
                outcome
            }
        };
        self.finish(record, outcome, None, now);
    }

    async fn queue_run(
        &mut self,
        record: &TaskRecord,
        grant: &WorkGrant,
        now: u64,
    ) -> Result<(), Ended> {
        let failed = |err: anyhow::Error| Ended(FailureReason::Error.into(), err);
        let profile = self.setup.profiles.get(&record.profile).ok_or_else(|| {
            Ended(
                FieldsRefusal::NoProfile.into(),
                anyhow!("the worker no longer has its profile"),
            )
        })?;
        let placement = self.place(record).map_err(failed)?;
        match self.purge_if_pending(&placement).await.map_err(failed)? {
            Purge::Ready => {}
            Purge::Deferred => return Ok(()),
            Purge::RemovalFailed(err) => {
                warn!(
                    "Work task {} waits for its old box {} to be removed on a later tick: {err:#}",
                    record.id,
                    placement.key.box_name().as_str()
                );
                return Ok(());
            }
        }
        let input = TaskInput::load(&self.setup.cache_dir, &placement.task)
            .map_err(|err| failed(err.into()))?
            .ok_or_else(|| failed(anyhow!("its input is missing")))?;
        let params = profile.validate(&input.params).map_err(|invalid| {
            Ended(
                invalid.into(),
                anyhow!("its params no longer pass its profile"),
            )
        })?;
        let fetched = match fetched_inputs(
            &mut self.fetching,
            &self.setup.inputs,
            record,
            &input.parts,
        )
        .await
        {
            Some(fetched) => fetched.map_err(failed)?,
            None => return Ok(()),
        };
        let state_dir = placement.key.state_dir(&self.setup.cache_dir);
        for dir in [placement.area.session_dir(), state_dir.as_path()] {
            create_private_dir_all(dir)
                .with_context(|| format!("Failed to create '{}'", dir.display()))
                .map_err(failed)?;
        }
        let workspace = self.ensure_box(&placement).await.map_err(failed)?;
        let inputs = placement
            .area
            .create_inputs_dir(&placement.task)
            .map_err(failed)?;
        stage_parts(&inputs, &input.parts).map_err(failed)?;
        write_inputs(&inputs, &fetched).map_err(failed)?;
        let work_dir = workspace
            .to_str()
            .context("The work session dir is not UTF-8")
            .map_err(failed)?;
        let builtins = Builtins {
            prompt: &input.content,
            work_dir,
            area: &placement.area,
            session: placement.key.session_name(),
            expires_at_secs: record.expires_at_secs,
        };
        let plan = profile.render(&params, &builtins).map_err(|invalid| {
            Ended(
                invalid.into(),
                anyhow!("a path param is outside its work area"),
            )
        })?;
        let runs = &self.setup.runs;
        let limit = runs_bridge::group_limit_for(grant.overrides.concurrency);
        bounded(
            "make the requester's runs group",
            runs_bridge::ensure_group(runs, &placement.identity, limit),
        )
        .await
        .map_err(failed)?;
        let env = runs_bridge::worker_env(
            &WorkerEnvDirs {
                state_dir,
                config_dir: self.setup.config_dir.clone(),
            },
            &[],
        )
        .map_err(failed)?;
        let spec = WorkerRunSpec {
            task: placement.task.clone(),
            identity: placement.identity,
            requester_label: grant
                .label
                .clone()
                .unwrap_or_else(|| short(&record.requester).to_string()),
            box_name: placement.box_name.clone(),
            plan,
            session_dir: workspace,
        };
        let run = bounded("queue the run", runs_bridge::submit(runs, &spec, env))
            .await
            .map_err(failed)?;
        if let Err(err) =
            self.queue
                .transition(&record.id, TaskEvent::Submit { run_id: run.0 }, now)
        {
            // A cancel landed while the run was queued; the run has no task to answer.
            warn!(
                "Work task {} could not be marked submitted, so its run {run} is killed: {err}",
                record.id
            );
            self.kill(run).await;
            self.remove_inputs(&placement);
            return Ok(());
        }
        // A restartable task keeps its input until it ends, so a run lost to a restart can
        // be queued again.
        if !profile.restartable() {
            self.forget_input(&placement.task);
        }
        debug!("Work task {} is run {run}", record.id);
        Ok(())
    }

    /// Box calls block on `sbx`, each under its own deadline in `worker_box`.
    async fn ensure_box(&self, placement: &Placement) -> Result<PathBuf> {
        let boxes = Arc::clone(&self.setup.boxes);
        let (name, area) = (placement.box_name.clone(), placement.area.clone());
        tokio::task::spawn_blocking(move || boxes.ensure(&name, &area))
            .await
            .context("The box setup did not finish")?
    }

    async fn stop_box(&self, placement: &Placement) -> Result<()> {
        let boxes = Arc::clone(&self.setup.boxes);
        let (name, area, task) = (
            placement.box_name.clone(),
            placement.area.clone(),
            placement.task.clone(),
        );
        tokio::task::spawn_blocking(move || boxes.stop(&name, &area, Some(&task)))
            .await
            .context("The box stop did not finish")?
    }

    async fn kill(&self, run: RunId) -> bool {
        match bounded("kill the run", runs_bridge::kill(&self.setup.runs, run)).await {
            Ok(()) => true,
            Err(err) => {
                warn!("Work run {run} could not be killed: {err:#}");
                false
            }
        }
    }

    /// The run is killed first, so the runs queue shows it killed, then the box is
    /// stopped through the in-box pidfile, so nothing relies on the `sbx exec` client
    /// dying. A kill that fails is tried again next tick.
    async fn stop(&mut self, record: &TaskRecord, run_id: u64, reason: FailureReason, now: u64) {
        if !self.kill(RunId(run_id)).await {
            return;
        }
        self.stopping.insert(record.id.clone(), reason);
        match self.placement_of(record) {
            Some(placement) => {
                if let Err(err) = self.stop_box(&placement).await {
                    warn!("Work task {} box could not be stopped: {err:#}", record.id);
                }
            }
            None => warn!(
                "Work task {} has no profile to find its box by, so no box is stopped",
                record.id
            ),
        }
        // The reason is stored on the task, so a restart before the run stops still ends it
        // with that reason; a task already stopping has it stored.
        if !matches!(record.state(), TaskState::Cancelling { .. }) {
            let deadline = now.saturating_add(WORK_CANCEL_GRACE_SECS);
            if let Err(err) =
                self.queue
                    .transition(&record.id, TaskEvent::Cancel { deadline, reason }, now)
            {
                warn!(
                    "Work task {} could not be marked stopping: {err}",
                    record.id
                );
            }
        }
    }

    /// A task whose profile left the config is not placed, so while it holds a run every
    /// session counts as in use (`session_in_use`).
    fn placement_of(&self, record: &TaskRecord) -> Option<Placement> {
        if !self.setup.profiles.contains(&record.profile) {
            return None;
        }
        self.place(record).ok()
    }

    /// False when the box may still be running.
    pub(super) async fn stop_box_of(&self, record: &TaskRecord) -> bool {
        let stopped = match self.placement_of(record) {
            Some(placement) => self.stop_box(&placement).await,
            None => Err(anyhow!("it has no profile to find its box by")),
        };
        if let Err(err) = &stopped {
            warn!("Work task {} box could not be stopped: {err:#}", record.id);
        }
        stopped.is_ok()
    }

    /// False when the queue did not take the outcome. The reason a stopped run ends with
    /// is kept until it does, so a settle tried again ends the task the same way. The
    /// inputs staged for its run go with it.
    fn finish(
        &mut self,
        record: &TaskRecord,
        outcome: TerminalOutcome,
        usage: Option<TaskUsage>,
        now: u64,
    ) -> bool {
        if let Err(err) = self.queue.finish(&record.id, outcome, usage, now) {
            warn!("Work task {} could not be finished: {err}", record.id);
            return false;
        }
        self.stopping.remove(&record.id);
        if let Ok(task) = WorkerTaskId::parse(&record.id) {
            self.forget_input(&task);
        }
        if let Some(placement) = self.placement_of(record) {
            self.remove_inputs(&placement);
        }
        true
    }

    pub(super) fn forget_input(&self, task: &WorkerTaskId) {
        if let Err(err) = remove_input(&self.setup.cache_dir, task) {
            warn!(
                "Work task {} input could not be removed: {err}",
                task.as_str()
            );
        }
    }

    fn remove_inputs(&self, placement: &Placement) {
        if let Err(err) = placement.area.remove_inputs_dir(&placement.task) {
            warn!(
                "Work task {} staged inputs could not be removed: {}",
                placement.task.as_str(),
                redact_hashes(&format!("{err:#}"))
            );
        }
    }

    /// Notices are optional, so one that fails is logged and never tried again.
    async fn notify_started(&self, record: &TaskRecord) {
        let task = &record.id;
        let sent = match started_notice(task, &record.thread) {
            Ok(notice) => self.send(&record.destination, notice).await,
            Err(err) => Err(err.into()),
        };
        if let Err(err) = sent {
            warn!("Work task {task} started notice was not sent: {err:#}");
        }
    }

    /// Sends `peer` within `REPLY_SEND_TIMEOUT`. The error names no peer hash, so it can
    /// be logged as it is.
    async fn send(&self, destination: &str, peer: OutboundPeer) -> Result<()> {
        let replies = Arc::clone(&self.setup.replies);
        let destination = destination.to_string();
        let sent = tokio::time::timeout(
            REPLY_SEND_TIMEOUT,
            tokio::task::spawn_blocking(move || replies.send(&destination, peer)),
        )
        .await;
        match sent {
            Ok(Ok(Ok(()))) => Ok(()),
            Ok(Ok(Err(err))) => Err(anyhow!(redact_hashes(&format!("{err:#}")))),
            Ok(Err(err)) => Err(anyhow!("the send did not finish: {err}")),
            Err(_) => Err(anyhow!("it was not sent within {REPLY_SEND_TIMEOUT:?}")),
        }
    }

    /// Answers every task whose terminal reply is still unsent, retires every task whose
    /// reply went out, and removes the input of every task no longer waiting to start.
    /// The input fetch of such a task, or of one whose requester lost its grant, is
    /// aborted and its bytes dropped.
    /// A requester whose tasks are being purged is never answered.
    async fn sweep(&mut self, now: u64) -> Result<()> {
        let snapshot = self.queue.snapshot()?;
        let records = snapshot.records();
        // Whoever settled a reply or ended a run, nothing of a task that moved on is kept.
        self.answers.retain(|task, _| {
            records.iter().any(|record| {
                record.id == *task
                    && matches!(record.state(), TaskState::Terminal { sent: false, .. })
            })
        });
        self.stopping.retain(|task, _| {
            records
                .iter()
                .any(|record| record.id == *task && run_of(record).is_some())
        });
        let trust = &self.setup.trust;
        self.fetching.retain(|task, fetch| {
            let waiting = records.iter().any(|record| {
                record.id == *task
                    && matches!(
                        record.state(),
                        TaskState::Admitted {} | TaskState::Accepted { .. }
                    )
            });
            waiting && trust.work_grant(&fetch.requester).is_some()
        });
        self.late_publishes.retain(|publish| !publish.is_finished());
        for record in records {
            match record.state() {
                TaskState::Terminal { sent: false, .. } => self.answer(record, records, now).await,
                TaskState::Terminal { sent: true, .. } => {
                    if let Err(err) = self.queue.tombstone(&record.id, now) {
                        warn!(
                            "Work task {} could not be retired after its reply: {err}",
                            record.id
                        );
                    }
                }
                _ => {}
            }
        }
        self.sweep_inputs();
        Ok(())
    }

    async fn answer(&mut self, record: &TaskRecord, records: &[TaskRecord], now: u64) {
        if self.grant_endings.is_purging(&record.requester) {
            return;
        }
        let task = &record.id;
        let token = match self.queue.claim_reply(task, now) {
            Ok(Some(token)) => token,
            Ok(None) => return,
            Err(err) => {
                warn!("Work task {task} reply could not be claimed: {err}");
                return;
            }
        };
        let built = match token.outcome() {
            TerminalOutcome::Answered {} => self.answered_reply(record, records, now).await,
            outcome => terminal_reply(task, &record.thread, outcome, "").map_err(Into::into),
        };
        let reply = match built {
            Ok(reply) => reply,
            Err(err) => {
                warn!("Work task {task} has no reply to send: {err:#}");
                return;
            }
        };
        if let Err(err) = self.send(&record.destination, reply).await {
            warn!("Work task {task} reply could not be sent: {err:#}");
            return;
        }
        self.answers.remove(task);
        if let Err(err) = self.queue.settle_reply(token, now) {
            warn!("Work task {task} reply could not be settled: {err}");
        }
    }

    /// The reply to an answered task, carrying the outputs its run left. A box not known
    /// to be stopped, as after a failed stop or a restart, is stopped first; a box that
    /// will not stop, a box a later task of the thread now runs in, or a task whose
    /// profile is gone, is answered with the text alone. Publishing is idempotent, so a
    /// resend after a failed send or a restart rebuilds the same reply and grants nothing
    /// new. A publish still waiting to commit at `publish_timeout` is cancelled, so it
    /// grants and records nothing when it ends late.
    async fn answered_reply(
        &mut self,
        record: &TaskRecord,
        records: &[TaskRecord],
        now: u64,
    ) -> Result<OutboundPeer> {
        let task = &record.id;
        let held = self.answers.get(task);
        let box_stopped = held.is_some_and(|answer| answer.box_stopped);
        let text = held
            .map(|answer| answer.text.clone())
            .or_else(|| self.answer_on_disk(record))
            .unwrap_or_else(|| {
                warn!("Work task {task} answer text was not found, so its reply is empty");
                String::new()
            });
        let text_only = || {
            terminal_reply(
                task,
                &record.thread,
                &TerminalOutcome::Answered {},
                &capped_answer(&text),
            )
        };
        let (Some(outputs), Some(placement)) = (
            self.setup
                .profiles
                .get(&record.profile)
                .map(|profile| profile.outputs().to_vec()),
            self.placement_of(record),
        ) else {
            return Ok(text_only()?);
        };
        if !box_stopped {
            // The box is the thread's, so stopping it would stop the later task's run.
            let successor = records.iter().any(|other| {
                other.id != *task
                    && other.state().occupies_thread()
                    && thread_key(other) == thread_key(record)
            });
            if successor {
                warn!(
                    "Work task {task} box now runs a later task of its thread, so its reply carries no outputs"
                );
                return Ok(text_only()?);
            }
            if let Err(err) = self.stop_box(&placement).await {
                warn!(
                    "Work task {task} box could not be stopped, so its reply carries no outputs: {err:#}"
                );
                return Ok(text_only()?);
            }
            self.answers.insert(
                task.clone(),
                SettledAnswer {
                    text: text.clone(),
                    box_stopped: true,
                },
            );
        }
        let setup = &self.setup;
        let (index, grants, worker, fetch) = (
            Arc::clone(&setup.index),
            Arc::clone(&setup.grants),
            setup.worker.clone(),
            setup.fetch.clone(),
        );
        let (finished, answer) = (record.clone(), text.clone());
        let at = UNIX_EPOCH + Duration::from_secs(now);
        let gate = Arc::new(PublishGate::default());
        let publish_gate = Arc::clone(&gate);
        let mut publishing = tokio::task::spawn_blocking(move || {
            let run = FinishedRun {
                task: &finished,
                area: &placement.area,
                outputs: &outputs,
                answer: &answer,
                gate: &publish_gate,
            };
            answered_with_artifacts(&run, &index, &grants, &worker, &fetch, at)
        });
        let limit = self.setup.publish_timeout;
        let timed = tokio::time::timeout(limit, &mut publishing).await;
        let joined = match timed {
            Ok(joined) => joined,
            Err(_) if gate.cancel() => {
                self.late_publishes.push(publishing);
                Ok(Err(anyhow!(
                    "Publishing the outputs took longer than {limit:?}"
                )))
            }
            // Past the gate only the index write and the reply's assembly are left.
            Err(_) => publishing.await,
        };
        let published = joined
            .context("Publishing the outputs did not finish")
            .and_then(|published| published);
        published.or_else(|err| {
            warn!(
                "Work task {task} outputs were not published, so its reply has none: {}",
                redact_hashes(&format!("{err:#}"))
            );
            Ok(text_only()?)
        })
    }

    /// The answer the run left in its outcome file, for a reply this scheduler no
    /// longer holds the text of.
    fn answer_on_disk(&self, record: &TaskRecord) -> Option<String> {
        let placement = self.placement_of(record)?;
        let outcome = RunOutcome::read_from(&placement.area.outcome_dir(&placement.task)).ok()?;
        Some(outcome.content)
    }

    /// Decided and done under the queue lock, so an input intake is writing for a task
    /// it is admitting right now is never taken for one whose task is gone.
    fn sweep_inputs(&self) {
        let held = match held_inputs(&self.setup.cache_dir) {
            Ok(held) if held.is_empty() => return,
            Ok(held) => held,
            Err(err) => {
                warn!("Work task inputs could not be listed: {err}");
                return;
            }
        };
        let cache_dir = &self.setup.cache_dir;
        let profiles = &self.setup.profiles;
        let swept = self.queue.read_locked(|snapshot| {
            for task in held {
                let needed = snapshot.records().iter().any(|record| {
                    record.id == task.as_str()
                        && match record.state() {
                            TaskState::Admitted {} | TaskState::Accepted { .. } => true,
                            _ => {
                                record.is_open()
                                    && profiles
                                        .get(&record.profile)
                                        .is_some_and(CompiledProfile::restartable)
                            }
                        }
                });
                if needed {
                    continue;
                }
                if let Err(err) = remove_input(cache_dir, &task) {
                    warn!(
                        "Work task {} input could not be removed: {err}",
                        task.as_str()
                    );
                }
            }
        });
        if let Err(err) = swept {
            warn!("Work task inputs were not swept: {err}");
        }
    }

    /// Removes the box and state dir of every session that went, at most once every
    /// `SESSION_SWEEP_EVERY_SECS`, expiring the idle sessions first. A session a task
    /// still runs in waits, and so does one a task reopened, which the submit that uses
    /// it purges. A removal that fails stays pending for the next sweep. The sessions
    /// lock is not held across an `sbx` call.
    async fn sweep_sessions(&mut self, now: u64) {
        if now < self.next_session_sweep {
            return;
        }
        self.next_session_sweep = now.saturating_add(SESSION_SWEEP_EVERY_SECS);
        let at = UNIX_EPOCH + Duration::from_secs(now);
        let pending = self.with_sessions(|sessions| {
            let expired = !sessions.evict_expired(at).is_empty();
            let pending: Vec<Evicted> = sessions
                .pending_removals()
                .into_iter()
                .filter(|gone| !sessions.holds(&gone.key))
                .collect();
            (pending, expired)
        });
        let read = pending.and_then(|pending| {
            if pending.is_empty() {
                return Ok(None);
            }
            Ok(Some((pending, self.queue.snapshot()?)))
        });
        let (pending, queue) = match read {
            Ok(Some(read)) => read,
            Ok(None) => return,
            Err(err) => {
                warn!("Work sessions were not swept: {err:#}");
                return;
            }
        };
        let mut removed = Vec::new();
        for gone in pending {
            if self.session_in_use(&queue, &gone.key) {
                continue;
            }
            match self.remove_session(&gone).await {
                Ok(()) => removed.push(gone.key),
                Err(err) => warn!(
                    "Work session {} was not removed and is tried again later: {err:#}",
                    gone.key.session_name()
                ),
            }
        }
        if let Err(err) = self.forget_sessions(&removed) {
            warn!("Removed work sessions are still listed for removal: {err:#}");
        }
    }

    /// A task reopening a session whose removal is still pending gets a fresh box and
    /// state dir, as intake told its requester. Deferred while another task still runs
    /// in that session, so the submit waits for a later tick.
    async fn purge_if_pending(&self, placement: &Placement) -> Result<Purge> {
        let pending = self.with_sessions(|sessions| {
            let pending = sessions.pending_removals();
            (
                pending.into_iter().find(|gone| gone.key == placement.key),
                false,
            )
        })?;
        let Some(gone) = pending else {
            return Ok(Purge::Ready);
        };
        if self.session_in_use(&self.queue.snapshot()?, &placement.key) {
            debug!(
                "Work task {} waits for the session another task still runs in",
                placement.task.as_str()
            );
            return Ok(Purge::Deferred);
        }
        if let Err(err) = self.remove_session(&gone).await {
            return Ok(Purge::RemovalFailed(err));
        }
        self.forget_sessions(&[gone.key])?;
        Ok(Purge::Ready)
    }

    /// A task holding a run that cannot be placed, its profile gone from the config,
    /// may be running in any session, so it counts as using every one.
    fn session_in_use(&self, queue: &QueueSnapshot, key: &WorkSessionKey) -> bool {
        queue.records().iter().any(|record| {
            run_of(record).is_some()
                && self
                    .placement_of(record)
                    .is_none_or(|placement| placement.key == *key)
        })
    }

    async fn remove_session(&self, gone: &Evicted) -> Result<()> {
        let boxes = Arc::clone(&self.setup.boxes);
        let name = gone.box_name.clone();
        tokio::task::spawn_blocking(move || boxes.remove(&name))
            .await
            .context("The box removal did not finish")??;
        let dir = gone.key.state_dir(&self.setup.cache_dir);
        remove_entry(&dir).with_context(|| format!("Failed to remove '{}'", dir.display()))
    }

    fn forget_sessions(&self, keys: &[WorkSessionKey]) -> Result<()> {
        if keys.is_empty() {
            return Ok(());
        }
        self.with_sessions(|sessions| {
            for key in keys {
                sessions.removed(key);
            }
            ((), true)
        })
    }

    /// Runs `change` on the sessions index under the lock intake shares, saving the index
    /// when `change` reports it changed.
    pub(super) fn with_sessions<T>(
        &self,
        change: impl FnOnce(&mut WorkSessions) -> (T, bool),
    ) -> Result<T> {
        // The index is read afresh under the lock and written by rename, so a poisoned
        // lock is still sound.
        let _held = self
            .setup
            .sessions_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let ttl = self
            .setup
            .worker
            .session_ttl_days
            .saturating_mul(SECS_PER_DAY);
        let mut sessions = WorkSessions::load(&self.setup.cache_dir, Duration::from_secs(ttl))?;
        let (value, changed) = change(&mut sessions);
        if changed {
            sessions.save()?;
        }
        Ok(value)
    }
}

/// Removes whatever is at `path` without following a link; nothing there counts as
/// removed.
fn remove_entry(path: &Path) -> io::Result<()> {
    let removed = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(err) => Err(err),
    };
    match removed {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        removed => removed,
    }
}

/// A task that cannot start, the outcome it ends with and why.
struct Ended(TerminalOutcome, anyhow::Error);

/// The reference inputs of `record`'s task, or `None` while they are on their way. Each
/// fetch runs as a job of its own, with at most one running per requester, so a slow
/// requester holds up only its own tasks. The plan submits the task again every tick
/// until its inputs are in.
async fn fetched_inputs(
    fetching: &mut BTreeMap<String, InputsFetch>,
    fetcher: &Arc<dyn InputFetcher>,
    record: &TaskRecord,
    parts: &[Part],
) -> Option<Result<Vec<FetchedInput>>> {
    if !has_references(parts) {
        return Some(Ok(Vec::new()));
    }
    if let Some(fetch) = fetching.get(&record.id) {
        if !fetch.job.is_finished() {
            return None;
        }
        let mut fetch = fetching.remove(&record.id)?;
        let joined = (&mut fetch.job)
            .await
            .context("The input fetch did not finish");
        return Some(joined.and_then(|fetched| fetched));
    }
    let busy = fetching
        .values()
        .any(|fetch| fetch.requester == record.requester && !fetch.job.is_finished());
    if busy {
        return None;
    }
    let (fetcher, destination, parts) = (
        Arc::clone(fetcher),
        record.destination.clone(),
        parts.to_vec(),
    );
    let job =
        tokio::spawn(async move { fetch_inputs(fetcher.as_ref(), &destination, &parts).await });
    fetching.insert(
        record.id.clone(),
        InputsFetch {
            requester: record.requester.clone(),
            job,
        },
    );
    None
}

/// Writes each part into `inputs`, which `WorkArea::create_inputs_dir` just made, as its
/// own new file: text as `NN.txt`, data as `NN.json` and a staged file as `NN-<name>`,
/// `NN` its place in the task. A name that is not one path segment, and a file the node
/// never staged, are left out.
fn stage_parts(inputs: &TaskInputs, parts: &[Part]) -> Result<()> {
    for (n, part) in parts.iter().enumerate() {
        let (name, mut source): (String, Box<dyn io::Read>) = match part {
            Part::Text { text } => (format!("{n:02}.txt"), Box::new(text.as_bytes())),
            Part::Data { data } => (
                format!("{n:02}.json"),
                Box::new(io::Cursor::new(serde_json::to_vec(data)?)),
            ),
            Part::File {
                name,
                staged: Some(staged),
                ..
            } => (
                format!("{n:02}-{name}"),
                Box::new(
                    fs::File::open(staged)
                        .with_context(|| format!("Staged part {n} could not be opened"))?,
                ),
            ),
            Part::File { staged: None, .. } => {
                debug!("Part {n} of a work task was not staged, so it is left out");
                continue;
            }
            Part::Artifact { .. } => {
                debug!("Part {n} of a work task is an artifact with no bytes, so it is left out");
                continue;
            }
        };
        if WirePath::parse_segment(&name).is_none() {
            debug!(
                "Part {n} of a work task has a name that is not a path segment, so it is left out"
            );
            continue;
        }
        let mut file = inputs
            .create_file(&name)
            .with_context(|| format!("Failed to create staged part {n}"))?;
        io::copy(&mut source, &mut file)
            .with_context(|| format!("Failed to write staged part {n}"))?;
    }
    Ok(())
}

pub(super) async fn bounded<T>(what: &str, call: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(RUNS_CALL_TIMEOUT, call)
        .await
        .map_err(|_| anyhow!("Timed out after {RUNS_CALL_TIMEOUT:?} trying to {what}"))?
}

#[cfg(test)]
mod tests {
    use super::super::boxes::fake::{Call, Fake};
    use super::super::fetch_inputs::fake::FakeFetcher;
    use super::super::intake::WorkIntake;
    use super::runs_bridge::RunStatus;
    use super::runs_bridge::test_support::{TestDaemon, pause_group, read_plan};
    #[cfg(unix)]
    use super::runs_bridge::test_support::{clear_run, start_tagged, wait_for};
    use super::*;
    use crate::config::mesh_config::DEFAULT_INLINE_MAX_BYTES;
    use crate::mesh::events::MeshHooks;
    use crate::mesh::file_share::FetchReply;
    use crate::mesh::hex_lower;
    use crate::mesh::message::{
        CoreRefusal, IntakeDecision, PEER_CONTENT_MAX_CHARS, PeerKind, PeerVia, RawPart, WorkInbox,
    };
    use crate::mesh::test_support::work::{
        BOXED_PROFILE, HOST_PROFILE, UNGRANTED_PROFILE, WORK_NOW, WorkPeer, WorkerFixture,
        served_on_grant, work_root_share_set,
    };
    use crate::mesh::test_support::{TestNode, t_epoch};
    use crate::mesh::work::constants::WORK_SESSION_TTL_SECS;
    use crate::mesh::work::fields::SessionFlag;
    use crate::mesh::work::grant::{BudgetOverrides, ProfileScope};
    use crate::mesh::work::input::work_inputs_dir;
    use crate::mesh::work::queue::{CancelBy, WORK_REPLY_CLAIM_SECS};
    use crate::mesh::work::sessions::{WorkSessions, work_sessions_path};
    use crate::mesh::work::task::terminal_reply_id;
    use crate::testing::TestConfigDirGuard;
    #[cfg(unix)]
    use crate::testing::{install_log_collector, warn_snapshot};
    use crate::utils::fs::{EXCLUSIVE_LOCK_WAIT, ExclusiveLock};
    use crate::worker_run::protocol::{PROTOCOL_VERSION, Step, outcome_rel_path};
    use serde_json::{Map, Value, json};
    use serial_test::serial;
    use sha2::{Digest, Sha256};
    use std::path::Path;
    use std::sync::Mutex;
    use std::sync::atomic::Ordering;
    use std::time::Instant;

    const ALICE: &str = "abababababababababababababababab";
    const BOB: &str = "efefefefefefefefefefefefefefefef";
    const DESTINATION: &str = "cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd";
    const NOW: u64 = WORK_NOW;

    fn accept() -> TaskEvent {
        TaskEvent::Accept {
            session: SessionFlag::Fresh,
            position: None,
        }
    }

    fn advanced(mut record: TaskRecord, events: Vec<TaskEvent>) -> TaskRecord {
        for event in events {
            record.apply(event).expect("a legal event");
        }
        record
    }

    fn admitted_on(requester: &str, id: &str, thread: &str) -> TaskRecord {
        TaskRecord::admit(
            id.to_string(),
            requester.to_string(),
            DESTINATION.to_string(),
            thread.to_string(),
            BOXED_PROFILE.to_string(),
            NOW,
            None,
        )
    }

    fn accepted_on(requester: &str, id: &str, thread: &str) -> TaskRecord {
        advanced(admitted_on(requester, id, thread), vec![accept()])
    }

    fn accepted(id: &str, thread: &str) -> TaskRecord {
        accepted_on(ALICE, id, thread)
    }

    fn submitted(id: &str, thread: &str, run_id: u64) -> TaskRecord {
        advanced(accepted(id, thread), vec![TaskEvent::Submit { run_id }])
    }

    fn running(id: &str, thread: &str, run_id: u64, started_at: u64) -> TaskRecord {
        advanced(
            submitted(id, thread, run_id),
            vec![TaskEvent::Start { started_at }],
        )
    }

    fn cancelling(id: &str, thread: &str, run_id: u64, deadline: u64) -> TaskRecord {
        advanced(
            running(id, thread, run_id, NOW),
            vec![TaskEvent::Cancel {
                deadline,
                reason: FailureReason::Cancelled,
            }],
        )
    }

    fn grant(overrides: BudgetOverrides) -> WorkGrant {
        let profiles =
            ProfileScope::Named(vec![BOXED_PROFILE.to_string(), HOST_PROFILE.to_string()]);
        WorkGrant::new(profiles, overrides, None, None, t_epoch(NOW))
    }

    fn concurrency(limit: u32) -> BudgetOverrides {
        BudgetOverrides {
            concurrency: Some(limit),
            ..BudgetOverrides::default()
        }
    }

    /// Alice and Bob both granted with `overrides`, every timeout at its default.
    fn view(overrides: BudgetOverrides) -> RunsView {
        RunsView {
            grants: BTreeMap::from([
                (ALICE.to_string(), grant(overrides.clone())),
                (BOB.to_string(), grant(overrides)),
            ]),
            worker_run_timeout_secs: 3_600,
            ..RunsView::default()
        }
    }

    fn planned(records: Vec<TaskRecord>, runs: &RunsView, now: u64) -> Vec<SchedulerAction> {
        plan(&QueueSnapshot::new(records), runs, now)
    }

    fn submits(actions: &[SchedulerAction]) -> Vec<&str> {
        actions
            .iter()
            .filter_map(|action| match action {
                SchedulerAction::Submit { task } => Some(task.as_str()),
                _ => None,
            })
            .collect()
    }

    fn event(run: u64, task: &str, change: WorkerRunChange) -> WorkerRunEvent {
        WorkerRunEvent {
            run: RunId(run),
            task: WorkerTaskId::parse(task).unwrap(),
            change,
        }
    }

    fn outcome(status: RunOutcomeStatus) -> RunOutcome {
        RunOutcome {
            v: PROTOCOL_VERSION,
            status,
            content: "Done.".to_string(),
            usage: RunUsage {
                input_tokens: Some(100),
                output_tokens: Some(20),
                cost_usd: Some(0.5),
                ..RunUsage::default()
            },
            interaction_question: None,
        }
    }

    fn dollars(amount: f64) -> UsdAmount {
        UsdAmount::new(amount).unwrap()
    }

    #[test]
    fn plan_starts_one_task_per_thread_in_arrival_order() {
        let rows: Vec<(&str, Vec<TaskRecord>, Vec<&str>)> = vec![
            (
                "two waiting on one thread",
                vec![accepted("t1", "th1"), accepted("t2", "th1")],
                vec!["t1"],
            ),
            (
                "submitted ahead",
                vec![submitted("t1", "th1", 1), accepted("t2", "th1")],
                vec![],
            ),
            (
                "running ahead",
                vec![running("t1", "th1", 1, NOW), accepted("t2", "th1")],
                vec![],
            ),
            (
                "cancelling ahead",
                vec![cancelling("t1", "th1", 1, NOW + 30), accepted("t2", "th1")],
                vec![],
            ),
            (
                "an admitted front holds its thread",
                vec![admitted_on(ALICE, "t1", "th1"), accepted("t2", "th1")],
                vec![],
            ),
            (
                "a later arrival on its own thread",
                vec![
                    running("t1", "th1", 1, NOW),
                    accepted("t2", "th1"),
                    accepted("t3", "th2"),
                ],
                vec!["t3"],
            ),
            (
                "the same thread id from another requester",
                vec![running("t1", "th1", 1, NOW), accepted_on(BOB, "t2", "th1")],
                vec!["t2"],
            ),
        ];
        let runs = view(concurrency(0));
        for (row, records, expected) in rows {
            assert_eq!(submits(&planned(records, &runs, NOW)), expected, "{row}");
        }
    }

    #[test]
    fn plan_answers_an_expired_front_task_and_never_submits_it() {
        let rows = [(Some(NOW - 1), true), (Some(NOW), false), (None, false)];
        for (expires_at_secs, expired) in rows {
            let mut record = admitted_on(ALICE, "t1", "th1");
            record.expires_at_secs = expires_at_secs;
            let actions = planned(
                vec![advanced(record, vec![accept()])],
                &view(concurrency(0)),
                NOW,
            );
            let expected = if expired {
                vec![SchedulerAction::Finish {
                    task: "t1".to_string(),
                    outcome: FailureReason::Expired.into(),
                }]
            } else {
                vec![SchedulerAction::Submit {
                    task: "t1".to_string(),
                }]
            };
            assert_eq!(actions, expected, "{expires_at_secs:?}");
        }
    }

    #[test]
    fn plan_leaves_a_task_whose_grant_is_gone_queued_and_unanswered() {
        let mut ungranted = admitted_on(ALICE, "t2", "th2");
        ungranted.profile = UNGRANTED_PROFILE.to_string();
        let records = vec![
            accepted("t1", "th1"),
            advanced(ungranted, vec![accept()]),
            accepted_on(BOB, "t3", "th1"),
        ];
        let mut runs = view(concurrency(0));
        runs.grants.remove(ALICE);
        assert_eq!(
            planned(records.clone(), &runs, NOW),
            [SchedulerAction::Submit {
                task: "t3".to_string()
            }]
        );

        let runs = view(concurrency(0));
        assert_eq!(submits(&planned(records, &runs, NOW)), ["t1", "t3"]);
    }

    #[test]
    fn two_threads_of_one_requester_both_submit_and_leave_concurrency_to_its_runs_group() {
        let rows: Vec<(&str, BudgetOverrides)> = vec![
            ("the default of one", BudgetOverrides::default()),
            ("a grant of two", concurrency(2)),
            ("a grant of no limit", concurrency(0)),
        ];
        for (row, overrides) in rows {
            let runs = view(overrides);
            let both_queued = vec![accepted("t1", "th1"), accepted("t2", "th2")];
            assert_eq!(
                submits(&planned(both_queued, &runs, NOW)),
                ["t1", "t2"],
                "{row}"
            );
            let one_running = vec![running("t1", "th1", 1, NOW), accepted("t2", "th2")];
            assert_eq!(submits(&planned(one_running, &runs, NOW)), ["t2"], "{row}");
        }
    }

    #[test]
    fn plan_stops_a_cancelling_run_once_and_finishes_it_past_its_deadline() {
        let records = || vec![cancelling("t1", "th1", 7, NOW + 30)];
        let mut runs = view(BudgetOverrides::default());
        assert_eq!(
            planned(records(), &runs, NOW),
            [SchedulerAction::Stop {
                task: "t1".to_string(),
                run_id: 7,
                reason: FailureReason::Cancelled,
            }]
        );

        runs.stopping
            .insert("t1".to_string(), FailureReason::RunTimeout);
        assert!(planned(records(), &runs, NOW + 29).is_empty());
        assert_eq!(
            planned(records(), &runs, NOW + 30),
            [SchedulerAction::Finish {
                task: "t1".to_string(),
                outcome: FailureReason::RunTimeout.into(),
            }]
        );
    }

    #[test]
    fn plan_settles_a_killed_run_cancelled_or_with_the_reason_it_was_stopped_for() {
        let killed = |run| event(run, "t1", WorkerRunChange::Killed);
        let settle = |reason: FailureReason| SchedulerAction::Settle {
            task: "t1".to_string(),
            outcome: reason.into(),
            answer: String::new(),
            usage: None,
        };
        let mut runs = view(BudgetOverrides::default());
        runs.events = vec![killed(7)];
        assert_eq!(
            planned(vec![running("t1", "th1", 7, NOW)], &runs, NOW),
            [settle(FailureReason::Cancelled)]
        );
        assert_eq!(
            planned(vec![submitted("t1", "th1", 7)], &runs, NOW),
            [settle(FailureReason::Cancelled)]
        );

        runs.stopping
            .insert("t1".to_string(), FailureReason::RunTimeout);
        assert_eq!(
            planned(vec![cancelling("t1", "th1", 7, NOW + 30)], &runs, NOW),
            [settle(FailureReason::RunTimeout)]
        );

        runs.events = vec![killed(8)];
        assert!(planned(vec![cancelling("t1", "th1", 7, NOW + 30)], &runs, NOW).is_empty());
    }

    #[test]
    fn the_run_timeout_is_the_profiles_then_the_grants_then_the_workers_and_zero_is_none() {
        let rows = [
            ((Some(10), Some(20), 30), Some(10)),
            ((None, Some(20), 30), Some(20)),
            ((None, None, 30), Some(30)),
            ((Some(0), Some(20), 30), None),
            ((None, Some(0), 30), None),
            ((None, None, 0), None),
        ];
        for ((profile, grant, worker), expected) in rows {
            assert_eq!(
                run_timeout_secs(profile, grant, worker),
                expected,
                "{profile:?} {grant:?} {worker}"
            );
        }
    }

    #[test]
    fn plan_stops_a_run_once_it_is_past_its_timeout() {
        let stop = SchedulerAction::Stop {
            task: "t1".to_string(),
            run_id: 7,
            reason: FailureReason::RunTimeout,
        };
        let records = || vec![running("t1", "th1", 7, NOW)];
        let mut runs = view(BudgetOverrides {
            run_timeout_secs: Some(60),
            ..BudgetOverrides::default()
        });
        assert!(planned(records(), &runs, NOW + 60).is_empty());
        assert_eq!(
            planned(records(), &runs, NOW + 61),
            std::slice::from_ref(&stop)
        );

        runs.profile_timeouts
            .insert(BOXED_PROFILE.to_string(), Some(10));
        assert_eq!(planned(records(), &runs, NOW + 11), [stop]);
        runs.profile_timeouts
            .insert(BOXED_PROFILE.to_string(), Some(0));
        assert!(planned(records(), &runs, NOW + 1_000_000).is_empty());

        runs.profile_timeouts.clear();
        runs.stopping
            .insert("t1".to_string(), FailureReason::RunTimeout);
        assert!(planned(records(), &runs, NOW + 61).is_empty());
    }

    #[test]
    fn plan_maps_how_a_run_finished_onto_how_its_task_ends() {
        let usage = Some(TaskUsage {
            tokens: 120,
            cost_usd: dollars(0.5),
            at: NOW,
        });
        let rows: Vec<(Option<RunOutcome>, TerminalOutcome, &str, Option<TaskUsage>)> = vec![
            (
                Some(outcome(RunOutcomeStatus::Answered)),
                TerminalOutcome::Answered {},
                "Done.",
                usage,
            ),
            (
                Some(outcome(RunOutcomeStatus::Failed)),
                FailureReason::Error.into(),
                "",
                usage,
            ),
            (
                Some(outcome(RunOutcomeStatus::Expired)),
                FailureReason::Expired.into(),
                "",
                usage,
            ),
            (None, FailureReason::Error.into(), "", None),
        ];
        for (reported, ended, answer, usage) in rows {
            let mut runs = view(BudgetOverrides::default());
            runs.events = vec![event(
                7,
                "t1",
                WorkerRunChange::Finished {
                    status: RunStatus::Success,
                    outcome: reported.clone(),
                },
            )];
            assert_eq!(
                planned(vec![running("t1", "th1", 7, NOW)], &runs, NOW),
                [SchedulerAction::Settle {
                    task: "t1".to_string(),
                    outcome: ended,
                    answer: answer.to_string(),
                    usage,
                }],
                "{reported:?}"
            );
        }

        let mut runs = view(BudgetOverrides::default());
        runs.events = vec![event(
            7,
            "t1",
            WorkerRunChange::Finished {
                status: RunStatus::Success,
                outcome: Some(outcome(RunOutcomeStatus::Answered)),
            },
        )];
        assert_eq!(
            planned(vec![cancelling("t1", "th1", 7, NOW + 30)], &runs, NOW),
            [SchedulerAction::Settle {
                task: "t1".to_string(),
                outcome: FailureReason::Cancelled.into(),
                answer: String::new(),
                usage,
            }]
        );
    }

    #[test]
    fn plan_marks_a_submitted_task_running_and_notifies_once_when_its_run_starts() {
        let mut runs = view(BudgetOverrides::default());
        runs.events = vec![event(7, "t1", WorkerRunChange::Started)];
        assert_eq!(
            planned(vec![submitted("t1", "th1", 7)], &runs, NOW + 5),
            [
                SchedulerAction::Start {
                    task: "t1".to_string(),
                    started_at: NOW + 5,
                },
                SchedulerAction::Notify {
                    task: "t1".to_string(),
                }
            ]
        );
        assert!(planned(vec![running("t1", "th1", 7, NOW)], &runs, NOW + 5).is_empty());
        assert!(
            planned(
                vec![submitted("t1", "th1", 7)],
                &view(BudgetOverrides::default()),
                NOW + 6
            )
            .is_empty()
        );
    }

    #[test]
    fn usage_counts_both_token_kinds_and_no_cost_that_is_not_a_dollar_amount() {
        let rows = [
            (Some(10), Some(5), Some(0.25), 15, 0.25),
            (None, Some(5), None, 5, 0.0),
            (Some(u64::MAX), Some(5), Some(-1.0), u64::MAX, 0.0),
            (Some(1), None, Some(f64::NAN), 1, 0.0),
            (Some(1), Some(1), Some(f64::INFINITY), 2, 0.0),
        ];
        for (input_tokens, output_tokens, cost_usd, tokens, cost) in rows {
            let reported = RunUsage {
                input_tokens,
                output_tokens,
                cost_usd,
                ..RunUsage::default()
            };
            assert_eq!(
                usage_of("t1", &reported, NOW),
                TaskUsage {
                    tokens,
                    cost_usd: dollars(cost),
                    at: NOW,
                },
                "{reported:?}"
            );
        }
    }

    /// Every reply it is handed, by destination. The first `failures` sends fail, and
    /// the replies they carried are kept apart in `failed`.
    #[derive(Default)]
    struct RecordingSender {
        sent: Mutex<Vec<(String, OutboundPeer)>>,
        failures: Mutex<usize>,
        failed: Mutex<Vec<OutboundPeer>>,
    }

    impl ReplySender for RecordingSender {
        fn send(&self, destination: &str, reply: OutboundPeer) -> Result<()> {
            let mut failures = self.failures.lock().unwrap();
            if *failures > 0 {
                *failures -= 1;
                self.failed.lock().unwrap().push(reply);
                bail!("the link is down");
            }
            self.sent
                .lock()
                .unwrap()
                .push((destination.to_string(), reply));
            Ok(())
        }
    }

    /// A worker with its runs daemon, a recording box runtime, a recording sender and a
    /// scripted fetcher.
    struct Driver {
        _config: TestConfigDirGuard,
        fixture: WorkerFixture,
        daemon: TestDaemon,
        boxes: Arc<Boxes<Fake>>,
        sender: Arc<RecordingSender>,
        fetcher: Arc<FakeFetcher>,
        grants: Arc<GrantStore>,
        sessions_lock: Arc<Mutex<()>>,
    }

    impl Driver {
        async fn new(tag: &str) -> Self {
            Self::with(tag, |_| {}).await
        }

        async fn with(tag: &str, edit: impl FnOnce(&mut WorkerConfig)) -> Self {
            let config = TestConfigDirGuard::new(tag);
            let fixture = WorkerFixture::new(TestNode::new(tag)).worker(edit);
            Self {
                _config: config,
                grants: Arc::new(GrantStore::new(&fixture.cache_dir(), "inst")),
                fixture,
                daemon: runs_bridge::test_daemon().await,
                boxes: Arc::new(Boxes::with_runtime(Fake::default())),
                sender: Arc::default(),
                fetcher: Arc::default(),
                sessions_lock: Arc::default(),
            }
        }

        fn scheduler(&self) -> Scheduler<Fake> {
            self.scheduler_over(Arc::clone(&self.boxes))
        }

        fn scheduler_over<B: BoxRuntime + Send + Sync + 'static>(
            &self,
            boxes: Arc<Boxes<B>>,
        ) -> Scheduler<B> {
            self.build(boxes).unwrap()
        }

        /// A scheduler as a worker starting on this cache dir builds it.
        fn build<B: BoxRuntime + Send + Sync + 'static>(
            &self,
            boxes: Arc<Boxes<B>>,
        ) -> Result<Scheduler<B>, QueueUnreadable> {
            let cache_dir = self.fixture.cache_dir();
            let work_root = self.fixture.config().work_root_in(&cache_dir);
            Scheduler::new(SchedulerSetup {
                index: Arc::new(ArtifactIndex::new(&cache_dir, &work_root)),
                work_root,
                cache_dir,
                config_dir: self.fixture.tmp.path.join("owner-config"),
                run_timeout_secs: self.fixture.config().run_timeout_secs,
                runs: self.daemon.paths().clone(),
                trust: Arc::clone(&self.fixture.trust),
                profiles: self.fixture.profiles(),
                boxes,
                sessions_lock: Arc::clone(&self.sessions_lock),
                replies: Arc::clone(&self.sender) as Arc<dyn ReplySender>,
                inputs: Arc::clone(&self.fetcher) as Arc<dyn InputFetcher>,
                grants: Arc::clone(&self.grants),
                worker: self.fixture.config().clone(),
                fetch: MeshFetch::default(),
                publish_timeout: WORK_PUBLISH_TIMEOUT,
                reports: TaskReports::hooks_only(MeshHooks::default()),
            })
        }

        /// The intake a worker on this cache dir admits tasks through.
        fn intake(&self) -> WorkIntake {
            WorkIntake::new(
                self.fixture.config(),
                Arc::clone(&self.fixture.trust),
                self.fixture.profiles(),
                self.fixture.queue(),
                self.fixture.cache_dir(),
                TaskReports::hooks_only(MeshHooks::default()),
            )
            .with_sessions_lock(Arc::clone(&self.sessions_lock))
        }

        fn paths(&self) -> &RunsPaths {
            self.daemon.paths()
        }

        fn identity(&self, peer: &WorkPeer) -> AddressHash {
            parse_hash(&peer.identity).unwrap()
        }

        /// A task of `peer` on its own thread, admitted at `WORK_NOW`.
        fn task(&self, peer: &WorkPeer, id: &str, profile: &str) -> TaskRecord {
            TaskRecord::admit(
                id.to_string(),
                peer.identity.clone(),
                peer.destination.clone(),
                format!("th-{id}"),
                profile.to_string(),
                WORK_NOW,
                None,
            )
        }

        fn accepted(&self, id: &str, profile: &str) -> TaskRecord {
            advanced(
                self.task(&self.fixture.requester, id, profile),
                vec![accept()],
            )
        }

        /// `id` running as run `run` since `WORK_NOW`.
        fn running(&self, id: &str, profile: &str, run: u64) -> TaskRecord {
            advanced(
                self.accepted(id, profile),
                vec![
                    TaskEvent::Submit { run_id: run },
                    TaskEvent::Start {
                        started_at: WORK_NOW,
                    },
                ],
            )
        }

        fn seed(&self, records: Vec<TaskRecord>) {
            self.fixture.seed(records);
        }

        fn save_input(&self, id: &str, parts: Vec<Part>) {
            let input = TaskInput {
                content: "Fix the failing build".to_string(),
                params: Map::new(),
                parts,
            };
            input.save(&self.fixture.cache_dir(), &task_id(id)).unwrap();
        }

        fn input(&self, id: &str) -> Option<TaskInput> {
            TaskInput::load(&self.fixture.cache_dir(), &task_id(id)).unwrap()
        }

        fn record(&self, id: &str) -> TaskRecord {
            self.fixture
                .queue()
                .snapshot()
                .unwrap()
                .records()
                .iter()
                .find(|record| record.id == id)
                .unwrap_or_else(|| panic!("no task {id}"))
                .clone()
        }

        fn placement(&self, scheduler: &Scheduler<Fake>, record: &TaskRecord) -> Placement {
            scheduler
                .placement_of(record)
                .expect("the task has a placement")
        }

        /// The session dir of `record`, made.
        fn session_dir(&self, scheduler: &Scheduler<Fake>, record: &TaskRecord) -> PathBuf {
            let dir = self
                .placement(scheduler, record)
                .area
                .session_dir()
                .to_path_buf();
            fs::create_dir_all(&dir).unwrap();
            dir
        }

        /// An answered `id` whose reply is still owed, with the outcome file its run left
        /// carrying `answer`. Returns its record and session dir.
        fn owed_answer(
            &self,
            scheduler: &Scheduler<Fake>,
            id: &str,
            answer: &str,
        ) -> (TaskRecord, PathBuf) {
            let record = advanced(
                self.task(&self.fixture.requester, id, BOXED_PROFILE),
                vec![TaskEvent::Finish(TerminalOutcome::Answered {})],
            );
            let session = self.session_dir(scheduler, &record);
            let written = session.join(outcome_rel_path(&task_id(id)));
            fs::create_dir_all(written.parent().unwrap()).unwrap();
            let mut reported = outcome(RunOutcomeStatus::Answered);
            reported.content = answer.to_string();
            fs::write(&written, reported.to_json().unwrap()).unwrap();
            (record, session)
        }

        fn calls(&self) -> Vec<Call> {
            self.boxes.runtime().take_calls()
        }

        /// Every reply sent so far, notices left out.
        fn replies(&self) -> Vec<OutboundPeer> {
            self.sent_of(PeerKind::Reply)
        }

        fn notices(&self) -> Vec<OutboundPeer> {
            self.sent_of(PeerKind::Message)
        }

        fn sent_of(&self, kind: PeerKind) -> Vec<OutboundPeer> {
            let sent = self.sender.sent.lock().unwrap();
            for (destination, _) in sent.iter() {
                assert_eq!(destination, &self.fixture.requester.destination);
            }
            sent.iter()
                .map(|(_, peer)| peer.clone())
                .filter(|peer| peer.kind == kind)
                .collect()
        }

        async fn runs(&self) -> RunsSnapshot {
            runs_bridge::snapshot(self.paths()).await.unwrap()
        }

        /// A session of the requester's thread `thread` last used at the epoch, long past
        /// its TTL by `WORK_NOW`, with its state dir made.
        fn expired_session(&self, thread: &str) -> WorkSessionKey {
            let cache_dir = self.fixture.cache_dir();
            let mut sessions = self.sessions();
            let key = sessions
                .resume_or_fresh(
                    &self.identity(&self.fixture.requester),
                    &parse_hash(&self.fixture.requester.destination).unwrap(),
                    thread,
                    t_epoch(0),
                )
                .key;
            sessions.save().unwrap();
            fs::create_dir_all(key.state_dir(&cache_dir)).unwrap();
            key
        }

        fn sessions(&self) -> WorkSessions {
            WorkSessions::load(&self.fixture.cache_dir(), Duration::from_secs(SECS_PER_DAY))
                .unwrap()
        }
    }

    fn task_id(id: &str) -> WorkerTaskId {
        WorkerTaskId::parse(id).unwrap()
    }

    fn restartable_host(worker: &mut WorkerConfig) {
        let host = worker
            .profiles
            .iter_mut()
            .find(|profile| profile.name == HOST_PROFILE)
            .unwrap();
        host.restartable = true;
    }

    /// Leaves the answered outcome `outcome` describes where the run of `id` writes it.
    fn write_outcome(session: &Path, id: &str) {
        let written = session.join(outcome_rel_path(&task_id(id)));
        fs::create_dir_all(written.parent().unwrap()).unwrap();
        let reported = outcome(RunOutcomeStatus::Answered);
        fs::write(&written, reported.to_json().unwrap()).unwrap();
    }

    /// A file part the requester shares at `path` rather than sending inline.
    fn reference_part(name: &str, path: &str, bytes: &[u8]) -> Part {
        Part::File {
            name: name.to_string(),
            size: bytes.len() as u64,
            sha256: hex_lower(&Sha256::digest(bytes)),
            staged: None,
            reference: Some(path.to_string()),
        }
    }

    /// The names in `dir`, sorted; none when it does not exist.
    fn names_in(dir: &Path) -> Vec<String> {
        let Ok(entries) = fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut names: Vec<String> = entries
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    async fn fetches_done(scheduler: &Scheduler<Fake>) {
        while scheduler
            .fetching
            .values()
            .any(|fetch| !fetch.job.is_finished())
        {
            tokio::task::yield_now().await;
        }
    }

    async fn fetch_done(scheduler: &Scheduler<Fake>, task: &str) {
        while !scheduler.fetching[task].job.is_finished() {
            tokio::task::yield_now().await;
        }
    }

    fn closing(id: &str, outcome: TerminalOutcome, answer: &str) -> OutboundPeer {
        terminal_reply(id, &format!("th-{id}"), &outcome, answer).unwrap()
    }

    fn is_tombstone(record: &TaskRecord) -> bool {
        matches!(record.state(), TaskState::Tombstone { .. })
    }

    /// Each file part of `reply` as its name, whether it is inline, and its reference.
    fn files(reply: &OutboundPeer) -> Vec<(&str, bool, Option<&str>)> {
        reply
            .parts
            .iter()
            .map(|part| match part {
                RawPart::File {
                    name,
                    bytes,
                    reference,
                    ..
                } => (name.as_str(), bytes.is_some(), reference.as_deref()),
                other => panic!("{other:?}"),
            })
            .collect()
    }

    /// The in-box pidfile and the box stop that end a run of `record`.
    #[cfg(unix)]
    fn box_stop(scheduler: &Scheduler<Fake>, record: &TaskRecord) -> [Call; 2] {
        let placement = scheduler.placement_of(record).unwrap();
        let name = &placement.box_name;
        let pidfile = fs::canonicalize(placement.area.session_dir())
            .unwrap()
            .join(outcome_rel_path(&placement.task))
            .with_file_name("pid");
        [
            Call::Kill(name.as_str().to_string(), pidfile),
            Call::Stop(name.as_str().to_string()),
        ]
    }

    #[tokio::test]
    #[serial]
    async fn a_submitted_task_has_its_parts_staged_and_its_run_queued_in_a_group_that_keeps_its_limit()
     {
        let driver = Driver::new("scheduler-submit").await;
        let identity = driver.identity(&driver.fixture.requester);
        runs_bridge::ensure_group(driver.paths(), &identity, 3)
            .await
            .unwrap();
        pause_group(driver.paths(), &identity).await;
        let staged = driver.fixture.tmp.path.join("staged-log.txt");
        fs::write(&staged, "log").unwrap();
        let file = |name: &str, staged: Option<PathBuf>| Part::File {
            name: name.to_string(),
            size: 3,
            sha256: "00".repeat(32),
            staged,
            reference: None,
        };
        driver.seed(vec![driver.accepted("t1", BOXED_PROFILE)]);
        driver.save_input(
            "t1",
            vec![
                Part::Text {
                    text: "notes".to_string(),
                },
                Part::Data {
                    data: json!({"k": 1}),
                },
                file("log.txt", Some(staged.clone())),
                file("../escape", Some(staged)),
                file("unstaged.bin", None),
                reference_part("remote.bin", "shared/remote.bin", b"remote"),
            ],
        );
        driver.fetcher.serve("shared/remote.bin", b"remote");
        let mut scheduler = driver.scheduler();

        scheduler.tick(WORK_NOW).await.unwrap();
        fetches_done(&scheduler).await;
        scheduler.tick(WORK_NOW).await.unwrap();

        let record = driver.record("t1");
        let TaskState::Submitted { run_id } = *record.state() else {
            panic!("not submitted: {:?}", record.state());
        };
        let runs = driver.runs().await;
        let run = runs
            .runs
            .iter()
            .find(|run| run.id == RunId(run_id))
            .expect("the run is queued");
        assert_eq!(run.group, runs_bridge::requester_group(&identity));
        assert_eq!(runs_bridge::group_limit_in(&runs, &identity), Some(3));
        assert_eq!(driver.input("t1"), None);
        let placement = driver.placement(&scheduler, &record);
        let inputs = placement.area.inputs_dir(&placement.task);
        let mut staged: Vec<String> = fs::read_dir(&inputs)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        staged.sort();
        assert_eq!(staged, ["00.txt", "01.json", "02-log.txt", "05-remote.bin"]);
        assert_eq!(fs::read_to_string(inputs.join("00.txt")).unwrap(), "notes");
        let data: Value =
            serde_json::from_slice(&fs::read(inputs.join("01.json")).unwrap()).unwrap();
        assert_eq!(data, json!({"k": 1}));
        assert_eq!(
            fs::read_to_string(inputs.join("02-log.txt")).unwrap(),
            "log"
        );
        assert_eq!(fs::read(inputs.join("05-remote.bin")).unwrap(), b"remote");
        assert_eq!(
            driver.fetcher.calls(),
            [(
                driver.fixture.requester.destination.clone(),
                "shared/remote.bin".to_string()
            )]
        );
        let calls = driver.calls();
        assert!(
            matches!(calls.as_slice(), [Call::Prepare(..), Call::Probe(..)]),
            "{calls:?}"
        );
        assert!(driver.replies().is_empty());
    }

    #[test]
    fn an_artifact_part_is_left_out_of_the_staged_inputs() {
        let tmp = crate::mesh::test_support::TempDir::new("scheduler-stage-artifact");
        let work_root = WorkerConfig::default().work_root_in(&tmp.path);
        let session = WorkSessionKey::new(
            &parse_hash(ALICE).unwrap(),
            &parse_hash(DESTINATION).unwrap(),
            "thread-one",
        );
        let area = WorkArea::new(&work_root, &parse_hash(ALICE).unwrap(), &session);
        fs::create_dir_all(area.session_dir()).unwrap();
        let task = WorkerTaskId::parse("t1").unwrap();
        let inputs = area.create_inputs_dir(&task).unwrap();
        let parts = [
            Part::Text {
                text: "notes".to_string(),
            },
            Part::Artifact {
                id: crate::artifacts::ArtifactId::parse("0123456789abcdef").unwrap(),
                title: "Release notes".to_string(),
                kind: crate::artifacts::Kind::Html,
                version: 3,
            },
        ];

        stage_parts(&inputs, &parts).unwrap();

        let dir = area.inputs_dir(&task);
        let staged: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(staged, ["00.txt"]);
        assert_eq!(fs::read_to_string(dir.join("00.txt")).unwrap(), "notes");
    }

    #[tokio::test]
    #[serial]
    async fn a_reference_input_is_fetched_into_the_inputs_dir_before_its_run_is_queued() {
        let driver = Driver::new("scheduler-fetch-input").await;
        driver.seed(vec![driver.accepted("t1", HOST_PROFILE)]);
        driver.save_input(
            "t1",
            vec![reference_part("data.csv", "shared/data.csv", b"a,b\n1,2\n")],
        );
        driver.fetcher.serve("shared/data.csv", b"a,b\n1,2\n");
        let mut scheduler = driver.scheduler();

        scheduler.tick(WORK_NOW).await.unwrap();
        assert!(matches!(
            driver.record("t1").state(),
            TaskState::Accepted { .. }
        ));
        fetches_done(&scheduler).await;
        assert!(driver.runs().await.runs.is_empty());
        scheduler.tick(WORK_NOW + 1).await.unwrap();

        let record = driver.record("t1");
        let TaskState::Submitted { run_id } = *record.state() else {
            panic!("not submitted: {:?}", record.state());
        };
        let runs = driver.runs().await;
        assert!(runs.runs.iter().any(|run| run.id == RunId(run_id)));
        let placement = driver.placement(&scheduler, &record);
        let inputs = placement.area.inputs_dir(&placement.task);
        assert_eq!(names_in(&inputs), ["00-data.csv"]);
        assert_eq!(fs::read(inputs.join("00-data.csv")).unwrap(), b"a,b\n1,2\n");
        assert!(driver.replies().is_empty());
    }

    /// Runs `t1`, whose one input is the reference `shared/in.txt` holding `in`, with the
    /// fetcher scripted by `script`, and checks it ends failed with `error`, answered once,
    /// with no run and nothing in its inputs dir.
    async fn assert_fetch_fails(tag: &str, script: impl FnOnce(&FakeFetcher)) {
        let driver = Driver::new(tag).await;
        driver.seed(vec![driver.accepted("t1", HOST_PROFILE)]);
        driver.save_input("t1", vec![reference_part("in.txt", "shared/in.txt", b"in")]);
        script(&driver.fetcher);
        let mut scheduler = driver.scheduler();

        scheduler.tick(WORK_NOW).await.unwrap();
        fetches_done(&scheduler).await;
        scheduler.tick(WORK_NOW + 1).await.unwrap();

        assert_eq!(
            driver.replies(),
            [closing("t1", FailureReason::Error.into(), "")],
            "{tag}"
        );
        assert!(driver.runs().await.runs.is_empty(), "{tag}");
        let placement = driver.placement(&scheduler, &driver.record("t1"));
        assert!(
            names_in(&placement.area.inputs_dir(&placement.task)).is_empty(),
            "{tag}"
        );
    }

    #[tokio::test]
    #[serial]
    async fn an_unreachable_requester_fails_the_task_with_no_run() {
        assert_fetch_fails("scheduler-fetch-unreachable", |_| {}).await;
    }

    #[tokio::test]
    #[serial]
    async fn an_input_the_requester_does_not_share_fails_the_task_with_no_run() {
        assert_fetch_fails("scheduler-fetch-not-shared", |fetcher| {
            fetcher.answer("shared/in.txt", Ok(FetchReply::NotShared));
        })
        .await;
    }

    #[tokio::test]
    #[serial]
    async fn an_input_whose_hash_does_not_match_fails_the_task_and_is_not_kept() {
        assert_fetch_fails("scheduler-fetch-hash", |fetcher| {
            fetcher.serve("shared/in.txt", b"IN");
        })
        .await;
    }

    #[tokio::test]
    #[serial]
    async fn every_other_failed_fetch_fails_the_task_with_no_run() {
        let answers: [(&str, Result<FetchReply, String>); 6] = [
            ("refused", Err("refused".to_string())),
            ("mesh-off", Err("mesh is off".to_string())),
            ("too-large", Ok(FetchReply::TooLarge { limit: 1 })),
            (
                "invalid-path",
                Ok(FetchReply::InvalidPath {
                    rule: "dot_segment".to_string(),
                }),
            ),
            (
                "not-modified",
                Ok(FetchReply::NotModified {
                    sha256: Sha256::digest(b"in").into(),
                }),
            ),
            (
                "size",
                Ok(FetchReply::Ok {
                    bytes: b"in\n".to_vec(),
                    size: 3,
                    sha256: Sha256::digest(b"in\n").into(),
                }),
            ),
        ];
        for (case, answer) in answers {
            assert_fetch_fails(&format!("scheduler-fetch-{case}"), |fetcher| {
                fetcher.answer("shared/in.txt", answer);
            })
            .await;
        }
    }

    #[tokio::test]
    #[serial]
    async fn a_task_that_expires_while_its_inputs_are_fetched_is_answered_expired_with_no_run() {
        let driver = Driver::new("scheduler-fetch-expired").await;
        let mut record = driver.task(&driver.fixture.requester, "t1", BOXED_PROFILE);
        record.expires_at_secs = Some(WORK_NOW + 5);
        driver.seed(vec![advanced(record, vec![accept()])]);
        driver.save_input("t1", vec![reference_part("in.txt", "shared/in.txt", b"in")]);
        driver.fetcher.serve("shared/in.txt", b"in");
        *driver.fetcher.delay.lock().unwrap() = Some(Duration::from_secs(10));
        let mut scheduler = driver.scheduler();

        scheduler.tick(WORK_NOW).await.unwrap();
        fetches_done(&scheduler).await;
        scheduler.tick(WORK_NOW + 10).await.unwrap();

        assert_eq!(driver.fetcher.calls().len(), 1);
        assert_eq!(
            driver.replies(),
            [closing("t1", FailureReason::Expired.into(), "")]
        );
        assert!(driver.runs().await.runs.is_empty());
        assert!(driver.calls().is_empty());
        assert!(scheduler.fetching.is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial]
    async fn a_fetched_input_under_a_linked_inputs_dir_fails_the_task_with_no_run() {
        let driver = Driver::new("scheduler-fetch-linked-inputs").await;
        driver.seed(vec![driver.accepted("t1", HOST_PROFILE)]);
        driver.save_input("t1", vec![reference_part("in.txt", "shared/in.txt", b"in")]);
        driver.fetcher.serve("shared/in.txt", b"in");
        let mut scheduler = driver.scheduler();
        let session = driver.session_dir(&scheduler, &driver.record("t1"));
        let outside = driver.fixture.tmp.path.join("outside");
        fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, session.join("inputs")).unwrap();

        scheduler.tick(WORK_NOW).await.unwrap();
        fetches_done(&scheduler).await;
        scheduler.tick(WORK_NOW + 1).await.unwrap();

        assert_eq!(driver.fetcher.calls().len(), 1);
        assert_eq!(
            driver.replies(),
            [closing("t1", FailureReason::Error.into(), "")]
        );
        assert!(driver.runs().await.runs.is_empty());
        assert!(names_in(&outside.join("t1")).is_empty());
    }

    #[tokio::test]
    #[serial]
    async fn a_requester_whose_fetch_stalls_holds_up_no_other_requesters_task() {
        let driver = Driver::new("scheduler-fetch-stalled").await;
        let theirs = advanced(
            driver.task(&driver.fixture.other, "t2", HOST_PROFILE),
            vec![accept()],
        );
        driver.seed(vec![driver.accepted("t1", HOST_PROFILE), theirs]);
        driver.save_input("t1", vec![reference_part("a.txt", "shared/slow.txt", b"a")]);
        driver.save_input("t2", vec![reference_part("b.txt", "shared/fast.txt", b"b")]);
        driver
            .fetcher
            .stalled
            .lock()
            .unwrap()
            .push("shared/slow.txt".to_string());
        driver.fetcher.serve("shared/fast.txt", b"b");
        let mut scheduler = driver.scheduler();

        scheduler.tick(WORK_NOW).await.unwrap();
        fetch_done(&scheduler, "t2").await;
        scheduler.tick(WORK_NOW + 1).await.unwrap();

        assert!(matches!(
            driver.record("t2").state(),
            TaskState::Submitted { .. }
        ));
        assert!(matches!(
            driver.record("t1").state(),
            TaskState::Accepted { .. }
        ));
        assert_eq!(driver.runs().await.runs.len(), 1);
        let mut paths: Vec<String> = driver
            .fetcher
            .calls()
            .into_iter()
            .map(|(_, path)| path)
            .collect();
        paths.sort();
        assert_eq!(paths, ["shared/fast.txt", "shared/slow.txt"]);
    }

    #[tokio::test]
    #[serial]
    async fn one_requester_has_one_input_fetch_running_at_a_time() {
        let driver = Driver::new("scheduler-fetch-one-each").await;
        driver.seed(vec![
            driver.accepted("t1", HOST_PROFILE),
            driver.accepted("t2", HOST_PROFILE),
        ]);
        for (task, path) in [("t1", "shared/one.txt"), ("t2", "shared/two.txt")] {
            driver.save_input(task, vec![reference_part("in.txt", path, b"in")]);
            driver
                .fetcher
                .stalled
                .lock()
                .unwrap()
                .push(path.to_string());
        }
        let mut scheduler = driver.scheduler();

        for now in WORK_NOW..WORK_NOW + 3 {
            scheduler.tick(now).await.unwrap();
            tokio::task::yield_now().await;
        }

        assert_eq!(driver.fetcher.calls().len(), 1);
        assert_eq!(scheduler.fetching.len(), 1);
        assert!(driver.runs().await.runs.is_empty());
    }

    #[tokio::test]
    #[serial]
    async fn a_grant_taken_back_while_inputs_are_fetched_starts_no_run_stages_nothing_and_ends_the_task_cancelled()
     {
        let driver = Driver::new("scheduler-fetch-revoked").await;
        driver.seed(vec![driver.accepted("t1", HOST_PROFILE)]);
        driver.save_input("t1", vec![reference_part("in.txt", "shared/in.txt", b"in")]);
        driver.fetcher.serve("shared/in.txt", b"in");
        let mut scheduler = driver.scheduler();

        scheduler.tick(WORK_NOW).await.unwrap();
        fetches_done(&scheduler).await;
        driver
            .fixture
            .trust
            .remove_work_grant(&driver.fixture.requester.identity)
            .unwrap();
        scheduler.tick(WORK_NOW + 1).await.unwrap();

        let record = driver.record("t1");
        assert!(scheduler.fetching.is_empty());
        assert!(driver.runs().await.runs.is_empty());
        assert_eq!(
            driver.replies(),
            [closing(
                "t1",
                TerminalOutcome::from(FailureReason::Cancelled),
                ""
            )]
        );
        assert!(is_tombstone(&record));
        let placement = driver.placement(&scheduler, &record);
        assert!(!placement.area.inputs_dir(&placement.task).exists());
        assert!(driver.calls().is_empty());
    }

    #[tokio::test]
    #[serial]
    async fn a_task_cancelled_while_its_inputs_are_fetched_starts_no_run() {
        let driver = Driver::new("scheduler-fetch-cancelled").await;
        driver.seed(vec![driver.accepted("t1", HOST_PROFILE)]);
        driver.save_input("t1", vec![reference_part("in.txt", "shared/in.txt", b"in")]);
        driver
            .fetcher
            .stalled
            .lock()
            .unwrap()
            .push("shared/in.txt".to_string());
        let mut scheduler = driver.scheduler();

        scheduler.tick(WORK_NOW).await.unwrap();
        driver
            .fixture
            .queue()
            .request_cancel("t1", CancelBy::Owner, WORK_NOW)
            .unwrap();
        scheduler.tick(WORK_NOW + 1).await.unwrap();

        assert!(scheduler.fetching.is_empty());
        assert!(driver.runs().await.runs.is_empty());
        assert_eq!(
            driver.replies(),
            [closing("t1", FailureReason::Cancelled.into(), "")]
        );
    }

    /// A driver whose one accepted task's input fetch never answers.
    async fn stalled_fetch(tag: &str) -> Driver {
        let driver = Driver::new(tag).await;
        driver.seed(vec![driver.accepted("t1", HOST_PROFILE)]);
        driver.save_input("t1", vec![reference_part("in.txt", "shared/in.txt", b"in")]);
        driver
            .fetcher
            .stalled
            .lock()
            .unwrap()
            .push("shared/in.txt".to_string());
        driver
    }

    async fn fetch_started(driver: &Driver) {
        while driver.fetcher.calls().is_empty() {
            tokio::task::yield_now().await;
        }
    }

    async fn assert_stall_dropped(driver: &Driver) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while driver.fetcher.stalls_dropped.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the stalled fetch's job was aborted");
    }

    #[tokio::test]
    #[serial]
    async fn a_stopped_run_aborts_the_input_fetch_in_flight() {
        let driver = stalled_fetch("scheduler-fetch-stop").await;

        driver.scheduler().run(fetch_started(&driver)).await;

        assert_stall_dropped(&driver).await;
    }

    #[tokio::test]
    #[serial]
    async fn a_dropped_scheduler_aborts_the_input_fetch_in_flight() {
        let driver = stalled_fetch("scheduler-fetch-drop").await;
        let mut scheduler = driver.scheduler();
        scheduler.tick(WORK_NOW).await.unwrap();
        fetch_started(&driver).await;

        drop(scheduler);

        assert_stall_dropped(&driver).await;
    }

    #[tokio::test]
    #[serial]
    async fn a_task_whose_inputs_dir_already_exists_ends_failed_and_the_dir_is_removed() {
        let driver = Driver::new("scheduler-restage").await;
        let mut scheduler = driver.scheduler();
        scheduler.tick(WORK_NOW).await.unwrap();
        driver.seed(vec![driver.accepted("t1", HOST_PROFILE)]);
        driver.save_input(
            "t1",
            vec![Part::Text {
                text: "notes".to_string(),
            }],
        );
        let placement = driver.placement(&scheduler, &driver.record("t1"));
        let inputs = placement.area.inputs_dir(&placement.task);
        fs::create_dir_all(&inputs).unwrap();
        fs::write(inputs.join("00.txt"), "stale").unwrap();

        scheduler.tick(WORK_NOW).await.unwrap();

        assert_eq!(
            driver.replies(),
            [closing("t1", FailureReason::Error.into(), "")]
        );
        assert!(driver.runs().await.runs.is_empty());
        assert!(!inputs.exists());
        assert!(driver.notices().is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial]
    async fn a_symlinked_inputs_dir_or_task_dir_ends_the_task_failed_with_nothing_written_through_it()
     {
        use std::os::unix::fs::symlink;

        for task_link in [false, true] {
            let driver = Driver::new("scheduler-inputs-symlink").await;
            let mut scheduler = driver.scheduler();
            scheduler.tick(WORK_NOW).await.unwrap();
            driver.seed(vec![driver.accepted("t1", HOST_PROFILE)]);
            driver.save_input(
                "t1",
                vec![Part::Text {
                    text: "notes".to_string(),
                }],
            );
            let record = driver.record("t1");
            let session = driver.session_dir(&scheduler, &record);
            let outside = driver.fixture.tmp.path.join("outside");
            fs::create_dir_all(&outside).unwrap();
            if task_link {
                fs::create_dir(session.join("inputs")).unwrap();
                symlink(&outside, session.join("inputs").join("t1")).unwrap();
            } else {
                symlink(&outside, session.join("inputs")).unwrap();
            }

            scheduler.tick(WORK_NOW).await.unwrap();

            assert_eq!(
                driver.replies(),
                [closing("t1", FailureReason::Error.into(), "")],
                "task link: {task_link}"
            );
            assert!(driver.runs().await.runs.is_empty());
            assert_eq!(
                fs::read_dir(&outside).unwrap().count(),
                0,
                "task link: {task_link}"
            );
            assert!(outside.is_dir());
            if task_link {
                assert!(fs::symlink_metadata(session.join("inputs").join("t1")).is_err());
            }
        }
    }

    #[tokio::test]
    #[serial]
    async fn a_submitted_runs_plan_carries_the_tasks_text_and_its_validated_params() {
        let driver = Driver::with("scheduler-submit-plan", |worker| {
            let coding = worker
                .profiles
                .iter_mut()
                .find(|profile| profile.name == BOXED_PROFILE)
                .unwrap();
            coding.macro_lines.insert(0, "{{prompt}}".to_string());
        })
        .await;
        let identity = driver.identity(&driver.fixture.requester);
        runs_bridge::ensure_group(driver.paths(), &identity, 1)
            .await
            .unwrap();
        pause_group(driver.paths(), &identity).await;
        driver.seed(vec![driver.accepted("t1", BOXED_PROFILE)]);
        let input = TaskInput {
            content: "Fix the failing build".to_string(),
            params: json!({"repo": "coyote"}).as_object().unwrap().clone(),
            parts: Vec::new(),
        };
        input
            .save(&driver.fixture.cache_dir(), &task_id("t1"))
            .unwrap();

        driver.scheduler().tick(WORK_NOW).await.unwrap();

        let TaskState::Submitted { run_id } = *driver.record("t1").state() else {
            panic!("not submitted: {:?}", driver.record("t1").state());
        };
        let plan = read_plan(driver.paths(), RunId(run_id));
        assert_eq!(plan.profile, BOXED_PROFILE);
        assert_eq!(
            plan.steps,
            [
                Step::Prompt {
                    text: "Fix the failing build".to_string()
                },
                Step::Prompt {
                    text: "Code coyote".to_string()
                },
            ]
        );
    }

    #[tokio::test]
    #[serial]
    async fn the_first_submit_makes_the_requesters_group_with_its_grant_concurrency_or_one() {
        let driver = Driver::new("scheduler-first-group").await;
        driver.fixture.grant(&driver.fixture.other, concurrency(3));
        let theirs = advanced(
            driver.task(&driver.fixture.other, "t2", HOST_PROFILE),
            vec![accept()],
        );
        driver.seed(vec![driver.accepted("t1", HOST_PROFILE), theirs]);
        driver.save_input("t1", Vec::new());
        driver.save_input("t2", Vec::new());

        driver.scheduler().tick(WORK_NOW).await.unwrap();

        let runs = driver.runs().await;
        let limit = |peer: &WorkPeer| runs_bridge::group_limit_in(&runs, &driver.identity(peer));
        assert_eq!(limit(&driver.fixture.requester), Some(1));
        assert_eq!(limit(&driver.fixture.other), Some(3));
    }

    #[tokio::test]
    #[serial]
    async fn a_queued_task_cancelled_by_its_requester_or_the_owner_is_answered_cancelled_once_with_no_run()
     {
        let driver = Driver::new("scheduler-queued-cancel").await;
        driver.seed(vec![
            driver.accepted("t1", BOXED_PROFILE),
            driver.accepted("t2", BOXED_PROFILE),
        ]);
        driver.save_input("t1", Vec::new());
        driver.save_input("t2", Vec::new());
        let mut queue = driver.fixture.queue();
        let requester = CancelBy::Requester(driver.fixture.requester.identity.clone());
        queue.request_cancel("t1", requester, WORK_NOW).unwrap();
        queue
            .request_cancel("t2", CancelBy::Owner, WORK_NOW)
            .unwrap();
        let mut scheduler = driver.scheduler();

        scheduler.tick(WORK_NOW).await.unwrap();
        scheduler.tick(WORK_NOW + 1).await.unwrap();

        let cancelled = || TerminalOutcome::from(FailureReason::Cancelled);
        assert_eq!(
            driver.replies(),
            [
                closing("t1", cancelled(), ""),
                closing("t2", cancelled(), "")
            ]
        );
        assert!(driver.runs().await.runs.is_empty());
        for id in ["t1", "t2"] {
            assert!(is_tombstone(&driver.record(id)), "{id}");
            assert_eq!(driver.input(id), None, "{id}");
        }
        assert!(driver.calls().is_empty());
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn a_running_task_cancelled_has_its_run_killed_and_box_stopped_and_is_answered_once() {
        for by_owner in [true, false] {
            let driver = Driver::new("scheduler-running-cancel").await;
            let record = driver.running("t1", BOXED_PROFILE, 1);
            driver.seed(vec![record.clone()]);
            let mut scheduler = driver.scheduler();
            let session = driver.session_dir(&scheduler, &record);
            let identity = driver.identity(&driver.fixture.requester);
            start_tagged(
                driver.paths(),
                RunId(1),
                "t1",
                &identity,
                &session,
                "sleep 30",
            )
            .await;
            wait_for(driver.paths(), RunId(1), RunStatus::Running).await;
            scheduler.tick(WORK_NOW).await.unwrap();
            let by = if by_owner {
                CancelBy::Owner
            } else {
                CancelBy::Requester(driver.fixture.requester.identity.clone())
            };
            driver
                .fixture
                .queue()
                .request_cancel("t1", by, WORK_NOW + 1)
                .unwrap();

            scheduler.tick(WORK_NOW + 1).await.unwrap();

            assert_eq!(driver.calls(), box_stop(&scheduler, &record));
            assert!(matches!(
                driver.record("t1").state(),
                TaskState::Cancelling { .. }
            ));
            wait_for(driver.paths(), RunId(1), RunStatus::Killed).await;
            scheduler.tick(WORK_NOW + 2).await.unwrap();
            scheduler.tick(WORK_NOW + 3).await.unwrap();

            assert_eq!(
                driver.replies(),
                [closing("t1", FailureReason::Cancelled.into(), "")]
            );
            assert!(is_tombstone(&driver.record("t1")), "owner: {by_owner}");
        }
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn a_run_killed_from_the_runs_queue_ends_its_task_cancelled_with_one_reply() {
        let driver = Driver::new("scheduler-ui-kill").await;
        let record = driver.running("t1", BOXED_PROFILE, 1);
        driver.seed(vec![record.clone()]);
        let mut scheduler = driver.scheduler();
        let session = driver.session_dir(&scheduler, &record);
        let identity = driver.identity(&driver.fixture.requester);
        start_tagged(
            driver.paths(),
            RunId(1),
            "t1",
            &identity,
            &session,
            "sleep 30",
        )
        .await;
        wait_for(driver.paths(), RunId(1), RunStatus::Running).await;
        scheduler.tick(WORK_NOW).await.unwrap();

        runs_bridge::kill(driver.paths(), RunId(1)).await.unwrap();
        wait_for(driver.paths(), RunId(1), RunStatus::Killed).await;
        scheduler.tick(WORK_NOW + 1).await.unwrap();
        scheduler.tick(WORK_NOW + 2).await.unwrap();

        assert_eq!(
            driver.replies(),
            [closing("t1", FailureReason::Cancelled.into(), "")]
        );
        assert_eq!(driver.calls(), box_stop(&scheduler, &record));
        assert!(is_tombstone(&driver.record("t1")));
    }

    /// How another process on the worker's config dir takes a requester's grant away.
    #[derive(Debug, Clone, Copy)]
    enum GrantRemoval {
        Revoke,
        Untrust,
        Block,
        Forget,
    }

    impl GrantRemoval {
        fn apply(self, driver: &Driver) {
            let trust = driver.fixture.other_process_trust();
            let mesh = driver.fixture.live_mesh();
            let identity = driver.fixture.requester.identity.as_str();
            match self {
                Self::Revoke => trust.remove_work_grant(identity).unwrap(),
                Self::Untrust => {
                    trust.untrust_identity(&mesh, identity, false).unwrap();
                }
                Self::Block => {
                    trust
                        .block_identity(&mesh, identity, None, SystemTime::now())
                        .unwrap();
                }
                Self::Forget => {
                    trust.forget_identity(&mesh, identity, false).unwrap();
                }
            }
        }
    }

    /// A task of `peer` answered with a file too big to go inline, so its reply grants it.
    fn answered_with_a_granted_file(
        driver: &Driver,
        scheduler: &Scheduler<Fake>,
        peer: &WorkPeer,
        id: &str,
    ) -> TaskRecord {
        let record = advanced(
            driver.task(peer, id, BOXED_PROFILE),
            vec![TaskEvent::Finish(TerminalOutcome::Answered {})],
        );
        let session = driver.session_dir(scheduler, &record);
        let written = session.join(outcome_rel_path(&task_id(id)));
        fs::create_dir_all(written.parent().unwrap()).unwrap();
        let reported = outcome(RunOutcomeStatus::Answered);
        fs::write(&written, reported.to_json().unwrap()).unwrap();
        fs::create_dir_all(session.join("out")).unwrap();
        let too_big_to_inline = vec![b'l'; DEFAULT_INLINE_MAX_BYTES as usize + 1];
        fs::write(session.join("out/build.log"), too_big_to_inline).unwrap();
        record
    }

    fn granted_paths(driver: &Driver, peer: &WorkPeer) -> Vec<String> {
        driver
            .grants
            .list()
            .unwrap()
            .into_iter()
            .filter(|record| record.peer == peer.destination)
            .flat_map(|record| record.paths)
            .map(|granted| granted.path)
            .collect()
    }

    /// Whether a fetch of `path` by `peer` is served on a grant rather than refused
    /// `not_shared`; serving spends one of the grant's uses.
    fn fetch_served(driver: &Driver, peer: &WorkPeer, path: &str) -> bool {
        let set = work_root_share_set(
            &driver.fixture.tmp.path.join("config"),
            &driver.fixture.cache_dir(),
        );
        served_on_grant(
            &set,
            &driver.grants,
            &peer.identity,
            &peer.destination,
            path,
            t_epoch(WORK_NOW + 1),
        )
    }

    /// Two answered tasks of the requester and one of the other requester, each reply
    /// granting a file, then the requester's grant taken away by `removal` and a tick.
    /// Returns the scheduler and the paths granted to the requester and to the other.
    async fn artifacts_granted_then(
        driver: &Driver,
        removal: GrantRemoval,
    ) -> (Scheduler<Fake>, Vec<String>, Vec<String>) {
        let mut scheduler = driver.scheduler();
        let (requester, other) = (&driver.fixture.requester, &driver.fixture.other);
        driver.seed(vec![
            answered_with_a_granted_file(driver, &scheduler, requester, "t1"),
            answered_with_a_granted_file(driver, &scheduler, requester, "t2"),
            answered_with_a_granted_file(driver, &scheduler, other, "t3"),
        ]);
        driver.fixture.settle_trust_file();
        scheduler.tick(WORK_NOW).await.unwrap();
        let (theirs, others) = (
            granted_paths(driver, requester),
            granted_paths(driver, other),
        );
        assert_eq!((theirs.len(), others.len()), (2, 1), "{removal:?}");
        for path in &theirs {
            assert!(fetch_served(driver, requester, path), "{removal:?} {path}");
        }
        removal.apply(driver);
        scheduler.tick(WORK_NOW + 1).await.unwrap();
        (scheduler, theirs, others)
    }

    async fn assert_artifact_grants_end(tag: &str, removal: GrantRemoval) {
        let driver = Driver::new(tag).await;
        let (scheduler, theirs, others) = artifacts_granted_then(&driver, removal).await;

        for path in &theirs {
            assert!(
                !fetch_served(&driver, &driver.fixture.requester, path),
                "{removal:?} {path}"
            );
        }
        assert!(
            granted_paths(&driver, &driver.fixture.requester).is_empty(),
            "{removal:?}"
        );
        for path in &others {
            assert!(
                fetch_served(&driver, &driver.fixture.other, path),
                "{removal:?} {path}"
            );
        }
        assert_eq!(
            scheduler.setup.index.identities().unwrap(),
            BTreeSet::from([driver.fixture.other.identity.clone()]),
            "{removal:?}"
        );
    }

    #[tokio::test]
    #[serial]
    async fn a_work_grant_revoked_in_another_process_ends_the_artifact_grants_of_earlier_tasks() {
        assert_artifact_grants_end("scheduler-artifacts-revoke", GrantRemoval::Revoke).await;
    }

    #[tokio::test]
    #[serial]
    async fn a_requester_untrusted_in_another_process_loses_the_artifact_grants_of_earlier_tasks() {
        assert_artifact_grants_end("scheduler-artifacts-untrust", GrantRemoval::Untrust).await;
    }

    #[tokio::test]
    #[serial]
    async fn a_requester_blocked_in_another_process_loses_the_artifact_grants_of_earlier_tasks() {
        assert_artifact_grants_end("scheduler-artifacts-block", GrantRemoval::Block).await;
    }

    #[tokio::test]
    #[serial]
    async fn a_requester_forgotten_in_another_process_loses_the_artifact_grants_of_earlier_tasks() {
        assert_artifact_grants_end("scheduler-artifacts-forget", GrantRemoval::Forget).await;
    }

    #[tokio::test]
    #[serial]
    async fn another_requesters_artifact_grants_outlast_a_revoke_over_later_ticks() {
        let driver = Driver::new("scheduler-artifacts-other").await;
        let (mut scheduler, _, others) =
            artifacts_granted_then(&driver, GrantRemoval::Revoke).await;
        let granted = driver.grants.list().unwrap();

        for later in 2..5 {
            scheduler.tick(WORK_NOW + later).await.unwrap();
        }

        assert_eq!(driver.grants.list().unwrap(), granted);
        assert_eq!(
            scheduler.setup.index.identities().unwrap(),
            BTreeSet::from([driver.fixture.other.identity.clone()])
        );
        for path in &others {
            assert!(fetch_served(&driver, &driver.fixture.other, path), "{path}");
        }
    }

    #[tokio::test]
    #[serial]
    async fn a_fresh_scheduler_ends_the_artifact_grants_of_a_requester_revoked_while_none_ran() {
        let driver = Driver::new("scheduler-artifacts-restart").await;
        let requester = &driver.fixture.requester;
        let identity = driver.identity(requester);
        let mut first = driver.scheduler();
        driver.seed(vec![answered_with_a_granted_file(
            &driver, &first, requester, "t1",
        )]);
        driver.fixture.settle_trust_file();
        first.tick(WORK_NOW).await.unwrap();
        let granted = granted_paths(&driver, requester);
        assert_eq!(granted.len(), 1);
        assert!(fetch_served(&driver, requester, &granted[0]));
        drop(first);
        let work_dir = WorkArea::identity_dir(
            &driver
                .fixture
                .config()
                .work_root_in(&driver.fixture.cache_dir()),
            &identity,
        );
        fs::remove_dir_all(work_dir).unwrap();
        let mut sessions = driver.sessions();
        sessions.purge_identity(&identity);
        sessions.save().unwrap();
        GrantRemoval::Revoke.apply(&driver);
        let mut fresh = driver.scheduler();

        fresh.tick(WORK_NOW + 1).await.unwrap();

        assert!(!fetch_served(&driver, requester, &granted[0]));
        assert!(granted_paths(&driver, requester).is_empty());
        assert!(fresh.setup.index.identities().unwrap().is_empty());
    }

    /// `t2` running in its box as run 1 and seen by a tick, then `t1` queued, then the
    /// grant taken away by another process. Returns the scheduler, `t2` and its session
    /// dir.
    #[cfg(unix)]
    async fn queued_and_running_then(
        driver: &Driver,
        removal: GrantRemoval,
    ) -> (Scheduler<Fake>, TaskRecord, PathBuf) {
        let running = driver.running("t2", BOXED_PROFILE, 1);
        driver.seed(vec![running.clone()]);
        let mut scheduler = driver.scheduler();
        let session = driver.session_dir(&scheduler, &running);
        let identity = driver.identity(&driver.fixture.requester);
        start_tagged(
            driver.paths(),
            RunId(1),
            "t2",
            &identity,
            &session,
            "sleep 30",
        )
        .await;
        wait_for(driver.paths(), RunId(1), RunStatus::Running).await;
        driver.fixture.settle_trust_file();
        scheduler.tick(WORK_NOW).await.unwrap();
        driver.seed(vec![driver.accepted("t1", BOXED_PROFILE)]);
        driver.save_input("t1", Vec::new());
        removal.apply(driver);
        (scheduler, running, session)
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn a_grant_revoked_or_untrusted_in_another_process_ends_queued_and_running_tasks_cancelled_with_replies()
     {
        for removal in [GrantRemoval::Revoke, GrantRemoval::Untrust] {
            let driver = Driver::new("scheduler-grant-revoked").await;
            let (mut scheduler, running, session) = queued_and_running_then(&driver, removal).await;

            scheduler.tick(WORK_NOW + 1).await.unwrap();

            assert_eq!(
                driver.calls(),
                box_stop(&scheduler, &running),
                "{removal:?}"
            );
            assert!(
                matches!(driver.record("t2").state(), TaskState::Cancelling { .. }),
                "{removal:?}"
            );
            assert_eq!(driver.input("t1"), None, "{removal:?}");
            wait_for(driver.paths(), RunId(1), RunStatus::Killed).await;
            scheduler.tick(WORK_NOW + 2).await.unwrap();
            scheduler.tick(WORK_NOW + 3).await.unwrap();

            let cancelled = || TerminalOutcome::from(FailureReason::Cancelled);
            assert_eq!(
                driver.replies(),
                [
                    closing("t1", cancelled(), ""),
                    closing("t2", cancelled(), "")
                ],
                "{removal:?}"
            );
            for id in ["t1", "t2"] {
                assert!(is_tombstone(&driver.record(id)), "{removal:?} {id}");
            }
            assert!(!session.parent().unwrap().exists(), "{removal:?}");
            let identity = driver.identity(&driver.fixture.requester);
            assert!(
                runs_bridge::group_limit_in(&driver.runs().await, &identity).is_some(),
                "the killed run keeps its group: {removal:?}"
            );
            clear_run(driver.paths(), RunId(1)).await;
            scheduler.tick(WORK_NOW + 4).await.unwrap();
            assert_eq!(
                runs_bridge::group_limit_in(&driver.runs().await, &identity),
                None,
                "{removal:?}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn a_requester_blocked_or_forgotten_in_another_process_has_its_runs_killed_and_tasks_purged_with_no_reply()
     {
        for removal in [GrantRemoval::Block, GrantRemoval::Forget] {
            let driver = Driver::new("scheduler-grant-purged").await;
            let (mut scheduler, running, session) = queued_and_running_then(&driver, removal).await;

            scheduler.tick(WORK_NOW + 1).await.unwrap();

            assert_eq!(
                driver.calls(),
                box_stop(&scheduler, &running),
                "{removal:?}"
            );
            assert_eq!(driver.fixture.held_count(), 0, "{removal:?}");
            assert_eq!(driver.input("t1"), None, "{removal:?}");
            wait_for(driver.paths(), RunId(1), RunStatus::Killed).await;
            scheduler.tick(WORK_NOW + 2).await.unwrap();
            scheduler.tick(WORK_NOW + 3).await.unwrap();

            assert!(driver.sender.sent.lock().unwrap().is_empty(), "{removal:?}");
            assert!(!session.parent().unwrap().exists(), "{removal:?}");
            let identity = driver.identity(&driver.fixture.requester);
            assert!(
                runs_bridge::group_limit_in(&driver.runs().await, &identity).is_some(),
                "the killed run keeps its group: {removal:?}"
            );
            clear_run(driver.paths(), RunId(1)).await;
            scheduler.tick(WORK_NOW + 4).await.unwrap();
            assert_eq!(
                runs_bridge::group_limit_in(&driver.runs().await, &identity),
                None,
                "{removal:?}"
            );
        }
    }

    /// A boxed session of the requester with its session dir and runs group, as a worker
    /// that stopped leaves them. Returns its identity dir and box name.
    #[cfg(unix)]
    async fn work_left_behind(driver: &Driver) -> (PathBuf, String) {
        let identity = driver.identity(&driver.fixture.requester);
        let destination = parse_hash(&driver.fixture.requester.destination).unwrap();
        runs_bridge::ensure_group(driver.paths(), &identity, 1)
            .await
            .unwrap();
        let cache_dir = driver.fixture.cache_dir();
        let work_dir =
            WorkArea::identity_dir(&driver.fixture.config().work_root_in(&cache_dir), &identity);
        let ttl = Duration::from_secs(WORK_SESSION_TTL_SECS);
        let at = UNIX_EPOCH + Duration::from_secs(WORK_NOW);
        let mut sessions = WorkSessions::load(&cache_dir, ttl).unwrap();
        let session = sessions.resume_or_fresh(&identity, &destination, "th-a", at);
        sessions.save().unwrap();
        fs::create_dir_all(work_dir.join(session.key.as_str())).unwrap();
        (work_dir, session.key.box_name().as_str().to_string())
    }

    #[cfg(unix)]
    fn indexed_identities(driver: &Driver) -> BTreeSet<AddressHash> {
        let ttl = Duration::from_secs(WORK_SESSION_TTL_SECS);
        WorkSessions::load(&driver.fixture.cache_dir(), ttl)
            .unwrap()
            .identities()
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial]
    async fn a_fresh_scheduler_removes_what_an_identity_left_behind_when_its_grant_went_while_none_ran()
     {
        for removal in [GrantRemoval::Revoke, GrantRemoval::Block] {
            let driver = Driver::new("scheduler-grant-restart").await;
            let identity = driver.identity(&driver.fixture.requester);
            let (work_dir, box_name) = work_left_behind(&driver).await;
            removal.apply(&driver);
            let mut scheduler = driver.scheduler();

            scheduler.tick(WORK_NOW).await.unwrap();
            assert_eq!(driver.calls(), [Call::Remove(box_name)], "{removal:?}");
            assert!(work_dir.exists(), "{removal:?}");
            scheduler.tick(WORK_NOW + 1).await.unwrap();

            assert!(driver.calls().is_empty(), "{removal:?}");
            assert!(indexed_identities(&driver).is_empty(), "{removal:?}");
            assert!(!work_dir.exists(), "{removal:?}");
            assert_eq!(
                runs_bridge::group_limit_in(&driver.runs().await, &identity),
                None,
                "{removal:?}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial]
    async fn a_fresh_scheduler_keeps_what_a_granted_identity_left_behind_and_all_of_it_while_the_trust_list_is_missing()
     {
        for trust_list_missing in [false, true] {
            let driver = Driver::new("scheduler-grant-restart-kept").await;
            let identity = driver.identity(&driver.fixture.requester);
            let (work_dir, _) = work_left_behind(&driver).await;
            if trust_list_missing {
                fs::remove_file(driver.fixture.trust.path()).unwrap();
            }
            let mut scheduler = driver.scheduler();

            scheduler.tick(WORK_NOW).await.unwrap();
            scheduler.tick(WORK_NOW + 1).await.unwrap();

            let missing = format!("trust list missing: {trust_list_missing}");
            assert!(driver.calls().is_empty(), "{missing}");
            assert_eq!(
                indexed_identities(&driver),
                BTreeSet::from([identity]),
                "{missing}"
            );
            assert!(work_dir.exists(), "{missing}");
            assert!(
                runs_bridge::group_limit_in(&driver.runs().await, &identity).is_some(),
                "{missing}"
            );
        }
    }

    /// The lines warned so far that hold `needle`.
    #[cfg(unix)]
    fn warned(needle: &str) -> usize {
        warn_snapshot()
            .iter()
            .filter(|line| line.contains(needle))
            .count()
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn a_trust_file_that_vanished_ends_no_work_and_none_once_it_is_back() {
        install_log_collector();
        let driver = Driver::new("scheduler-trust-vanished").await;
        let trust_path = driver.fixture.trust.path().to_path_buf();
        let trust_bytes = fs::read(&trust_path).unwrap();
        let running = driver.running("t2", BOXED_PROFILE, 1);
        driver.seed(vec![running.clone()]);
        let mut scheduler = driver.scheduler();
        let session = driver.session_dir(&scheduler, &running);
        let identity = driver.identity(&driver.fixture.requester);
        start_tagged(
            driver.paths(),
            RunId(1),
            "t2",
            &identity,
            &session,
            "sleep 30",
        )
        .await;
        wait_for(driver.paths(), RunId(1), RunStatus::Running).await;
        scheduler.tick(WORK_NOW).await.unwrap();
        driver.seed(vec![driver.accepted("t1", UNGRANTED_PROFILE)]);
        driver.save_input("t1", Vec::new());
        let missing = "mesh trust list is missing";
        let warned_before = warned(missing);

        fs::remove_file(&trust_path).unwrap();
        scheduler.tick(WORK_NOW + 1).await.unwrap();
        scheduler.tick(WORK_NOW + 2).await.unwrap();
        assert_eq!(warned(missing) - warned_before, 1, "{:#?}", warn_snapshot());
        fs::write(&trust_path, &trust_bytes).unwrap();
        scheduler.tick(WORK_NOW + 3).await.unwrap();

        assert!(matches!(
            driver.record("t2").state(),
            TaskState::Running { .. }
        ));
        assert!(matches!(
            driver.record("t1").state(),
            TaskState::Accepted { .. }
        ));
        assert!(driver.input("t1").is_some());
        assert!(driver.sender.sent.lock().unwrap().is_empty());
        assert!(driver.calls().is_empty());
        assert!(session.exists());
        let runs = driver.runs().await;
        let run = runs.runs.iter().find(|run| run.id == RunId(1)).unwrap();
        assert_eq!(run.status, RunStatus::Running);
        runs_bridge::kill(driver.paths(), RunId(1)).await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn a_purge_whose_kill_fails_answers_nothing_and_completes_once_the_kill_is_no_longer_needed()
     {
        install_log_collector();
        let driver = Driver::new("scheduler-purge-kill-fails").await;
        let running = driver.running("t2", BOXED_PROFILE, 1);
        driver.seed(vec![running.clone()]);
        let mut scheduler = driver.scheduler();
        let session = driver.session_dir(&scheduler, &running);
        let identity = driver.identity(&driver.fixture.requester);
        start_tagged(
            driver.paths(),
            RunId(1),
            "t2",
            &identity,
            &session,
            "sleep 30",
        )
        .await;
        wait_for(driver.paths(), RunId(1), RunStatus::Running).await;
        driver.fixture.settle_trust_file();
        scheduler.tick(WORK_NOW).await.unwrap();
        // Shows run 1 live after it ended, so the purge's kill of it is refused.
        let stale = driver.runs().await;
        runs_bridge::kill(driver.paths(), RunId(1)).await.unwrap();
        wait_for(driver.paths(), RunId(1), RunStatus::Killed).await;
        let owed = advanced(
            driver.task(&driver.fixture.requester, "t3", BOXED_PROFILE),
            vec![TaskEvent::Finish(FailureReason::Error.into())],
        );
        driver.seed(vec![owed]);
        GrantRemoval::Block.apply(&driver);
        let not_killed = "Work run 1 could not be killed";
        let warned_before = warned(not_killed);

        for now in [WORK_NOW + 1, WORK_NOW + 2] {
            scheduler.end_removed_grants(&stale, now).await.unwrap();
            scheduler.sweep(now).await.unwrap();

            assert!(driver.sender.sent.lock().unwrap().is_empty());
            assert_eq!(driver.fixture.held_count(), 2);
        }
        assert_eq!(
            warned(not_killed) - warned_before,
            1,
            "{:#?}",
            warn_snapshot()
        );

        scheduler.tick(WORK_NOW + 3).await.unwrap();

        assert_eq!(driver.fixture.held_count(), 0);
        assert!(driver.sender.sent.lock().unwrap().is_empty());
    }

    #[tokio::test]
    #[serial]
    async fn a_forgotten_requester_loses_its_sessions_boxes_work_dir_and_empty_group_retrying_a_box_that_will_not_go()
     {
        let driver = Driver::new("scheduler-grant-cleanup").await;
        let queued = driver.accepted("t1", BOXED_PROFILE);
        driver.seed(vec![queued.clone()]);
        driver.save_input("t1", Vec::new());
        let mut scheduler = driver.scheduler();
        let session = driver.session_dir(&scheduler, &queued);
        let identity = driver.identity(&driver.fixture.requester);
        runs_bridge::ensure_group(driver.paths(), &identity, 1)
            .await
            .unwrap();
        let boxed = driver.placement(&scheduler, &queued).box_name;
        let cache_dir = driver.fixture.cache_dir();
        let ttl = Duration::from_secs(WORK_SESSION_TTL_SECS);
        let at = UNIX_EPOCH + Duration::from_secs(WORK_NOW);
        let mut sessions = WorkSessions::load(&cache_dir, ttl).unwrap();
        let destination = parse_hash(&driver.fixture.requester.destination).unwrap();
        let state = sessions
            .resume_or_fresh(&identity, &destination, "th-t1", at)
            .key
            .state_dir(&cache_dir);
        fs::create_dir_all(&state).unwrap();
        let other = &driver.fixture.other;
        let kept = sessions.resume_or_fresh(
            &driver.identity(other),
            &parse_hash(&other.destination).unwrap(),
            "th-x",
            at,
        );
        sessions.save().unwrap();
        let listed = |list: &str| -> Vec<String> {
            let index: Value =
                serde_json::from_str(&fs::read_to_string(work_sessions_path(&cache_dir)).unwrap())
                    .unwrap();
            index[list]
                .as_array()
                .into_iter()
                .flatten()
                .map(|session| session["box_name"].as_str().unwrap().to_string())
                .collect()
        };
        driver
            .fixture
            .other_process_trust()
            .forget_identity(
                &driver.fixture.live_mesh(),
                &driver.fixture.requester.identity,
                false,
            )
            .unwrap();
        *driver.boxes.runtime().fail_remove.lock().unwrap() = true;
        *driver.boxes.runtime().lock_probed_on_remove.lock().unwrap() =
            Some(Arc::clone(&driver.sessions_lock));

        scheduler.tick(WORK_NOW).await.unwrap();
        assert_eq!(driver.fixture.held_count(), 0);
        assert_eq!(driver.input("t1"), None);
        assert!(driver.calls().is_empty());
        scheduler.tick(WORK_NOW + 1).await.unwrap();
        assert_eq!(driver.calls(), [Call::Remove(boxed.as_str().to_string())]);
        assert_eq!(listed("sessions"), [kept.key.box_name().as_str()]);
        assert_eq!(
            listed("removing"),
            [boxed.as_str()],
            "a box that is not removed stays pending"
        );
        assert!(state.exists(), "a state dir outlasts its box");
        assert!(session.exists());
        scheduler.tick(WORK_NOW + 2).await.unwrap();
        assert!(
            driver.calls().is_empty(),
            "the retry waits for the next sweep"
        );
        assert!(session.exists());

        scheduler
            .tick(WORK_NOW + 1 + SESSION_SWEEP_EVERY_SECS)
            .await
            .unwrap();
        assert_eq!(driver.calls(), [Call::Remove(boxed.as_str().to_string())]);
        assert!(listed("removing").is_empty());
        assert!(!state.exists());
        assert!(
            session.exists(),
            "the work dir outlasts the boxes that mount it"
        );
        scheduler
            .tick(WORK_NOW + 2 + SESSION_SWEEP_EVERY_SECS)
            .await
            .unwrap();

        assert!(driver.calls().is_empty());
        assert_eq!(listed("sessions"), [kept.key.box_name().as_str()]);
        assert!(!session.parent().unwrap().exists());
        assert_eq!(
            runs_bridge::group_limit_in(&driver.runs().await, &identity),
            None
        );
        assert!(driver.sender.sent.lock().unwrap().is_empty());
        assert_eq!(
            *driver.boxes.runtime().lock_free_on_remove.lock().unwrap(),
            [true, true],
            "a box is removed with the sessions lock free"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial]
    async fn a_clean_up_held_up_by_its_runs_group_does_not_redo_the_sessions_or_the_work_dir() {
        let driver = Driver::new("scheduler-grant-cleanup-held").await;
        let mut scheduler = driver.scheduler();
        let identity = driver.identity(&driver.fixture.requester);
        let destination = parse_hash(&driver.fixture.requester.destination).unwrap();
        start_tagged(
            driver.paths(),
            RunId(1),
            "t9",
            &identity,
            &driver.fixture.tmp.path,
            "true",
        )
        .await;
        wait_for(driver.paths(), RunId(1), RunStatus::Success).await;
        let cache_dir = driver.fixture.cache_dir();
        let work_dir =
            WorkArea::identity_dir(&driver.fixture.config().work_root_in(&cache_dir), &identity);
        let ttl = Duration::from_secs(WORK_SESSION_TTL_SECS);
        let at = UNIX_EPOCH + Duration::from_secs(WORK_NOW);
        let leave_work = |thread: &str| {
            let mut sessions = WorkSessions::load(&cache_dir, ttl).unwrap();
            let session = sessions.resume_or_fresh(&identity, &destination, thread, at);
            sessions.save().unwrap();
            fs::create_dir_all(work_dir.join(session.key.as_str())).unwrap();
            session.key.box_name().as_str().to_string()
        };
        let first = leave_work("th-a");
        scheduler.tick(WORK_NOW).await.unwrap();
        driver
            .fixture
            .other_process_trust()
            .forget_identity(
                &driver.fixture.live_mesh(),
                &driver.fixture.requester.identity,
                false,
            )
            .unwrap();

        scheduler.tick(WORK_NOW + 1).await.unwrap();
        assert_eq!(driver.calls(), [Call::Remove(first)]);
        assert!(work_dir.exists());
        scheduler.tick(WORK_NOW + 2).await.unwrap();
        assert!(driver.calls().is_empty());
        assert!(!work_dir.exists());
        let second = leave_work("th-b");

        scheduler.tick(WORK_NOW + 3).await.unwrap();

        assert!(driver.calls().is_empty());
        assert_eq!(
            WorkSessions::load(&cache_dir, ttl)
                .unwrap()
                .purge_identity(&identity)
                .into_iter()
                .map(|evicted| evicted.box_name.as_str().to_string())
                .collect::<Vec<_>>(),
            [second]
        );
        assert!(work_dir.exists());
        assert!(runs_bridge::group_limit_in(&driver.runs().await, &identity).is_some());
    }

    #[tokio::test]
    #[serial]
    async fn a_session_opened_while_its_identitys_boxes_are_removed_stays_indexed_until_its_box_goes()
     {
        let driver = Driver::new("scheduler-grant-cleanup-reopened").await;
        driver.seed(vec![driver.accepted("t1", BOXED_PROFILE)]);
        let mut scheduler = driver.scheduler();
        let identity = driver.identity(&driver.fixture.requester);
        let destination = parse_hash(&driver.fixture.requester.destination).unwrap();
        runs_bridge::ensure_group(driver.paths(), &identity, 1)
            .await
            .unwrap();
        let cache_dir = driver.fixture.cache_dir();
        let work_dir =
            WorkArea::identity_dir(&driver.fixture.config().work_root_in(&cache_dir), &identity);
        fs::create_dir_all(&work_dir).unwrap();
        let ttl = Duration::from_secs(WORK_SESSION_TTL_SECS);
        let at = UNIX_EPOCH + Duration::from_secs(WORK_NOW);
        let mut sessions = WorkSessions::load(&cache_dir, ttl).unwrap();
        let first = sessions.resume_or_fresh(&identity, &destination, "th-a", at);
        sessions.save().unwrap();
        let second = WorkSessionKey::new(&identity, &destination, "th-b");
        let indexed = || -> Vec<String> {
            let mut sessions = WorkSessions::load(&cache_dir, ttl).unwrap();
            let mut held = sessions.pending_removals();
            held.extend(sessions.purge_identity(&identity));
            held.into_iter()
                .map(|evicted| evicted.box_name.as_str().to_string())
                .collect()
        };
        let lock = Arc::clone(&driver.sessions_lock);
        let hook_cache_dir = cache_dir.clone();
        *driver.boxes.runtime().on_remove.lock().unwrap() = Some(Box::new(move || {
            let _sessions = lock.lock().unwrap();
            let mut sessions = WorkSessions::load(&hook_cache_dir, ttl).unwrap();
            sessions.resume_or_fresh(&identity, &destination, "th-b", at);
            sessions.save().unwrap();
        }));
        driver
            .fixture
            .other_process_trust()
            .forget_identity(
                &driver.fixture.live_mesh(),
                &driver.fixture.requester.identity,
                false,
            )
            .unwrap();
        scheduler.tick(WORK_NOW).await.unwrap();
        assert!(driver.calls().is_empty());

        scheduler.tick(WORK_NOW + 1).await.unwrap();

        assert_eq!(
            driver.calls(),
            [Call::Remove(first.key.box_name().as_str().to_string())]
        );
        assert_eq!(indexed(), [second.box_name().as_str()]);
        assert!(work_dir.exists());

        scheduler.tick(WORK_NOW + 2).await.unwrap();

        assert_eq!(
            driver.calls(),
            [Call::Remove(second.box_name().as_str().to_string())]
        );
        assert!(indexed().is_empty());
        assert!(work_dir.exists());
        scheduler.tick(WORK_NOW + 3).await.unwrap();

        assert!(driver.calls().is_empty());
        assert!(!work_dir.exists());
        assert_eq!(
            runs_bridge::group_limit_in(&driver.runs().await, &identity),
            None
        );
    }

    #[tokio::test]
    #[serial]
    async fn a_trust_file_another_process_broke_ends_no_work_nor_does_a_grant_that_skips_the_profile()
     {
        let driver = Driver::new("scheduler-trust-broken").await;
        driver.seed(vec![driver.accepted("t1", UNGRANTED_PROFILE)]);
        driver.save_input("t1", Vec::new());
        let mut scheduler = driver.scheduler();
        driver.fixture.settle_trust_file();
        scheduler.tick(WORK_NOW).await.unwrap();
        fs::write(driver.fixture.trust.path(), "version: [").unwrap();

        scheduler.tick(WORK_NOW + 1).await.unwrap();

        assert!(matches!(
            driver.record("t1").state(),
            TaskState::Accepted { .. }
        ));
        assert!(driver.input("t1").is_some());
        assert!(driver.sender.sent.lock().unwrap().is_empty());
        assert!(
            driver
                .fixture
                .trust
                .work_grant(&driver.fixture.requester.identity)
                .is_some()
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn a_sandboxed_run_past_its_timeout_is_killed_and_stopped_in_its_box() {
        let driver = Driver::new("scheduler-box-timeout").await;
        let timeout = BudgetOverrides {
            run_timeout_secs: Some(5),
            ..BudgetOverrides::default()
        };
        driver.fixture.grant(&driver.fixture.requester, timeout);
        let record = driver.running("t1", BOXED_PROFILE, 1);
        driver.seed(vec![record.clone()]);
        let mut scheduler = driver.scheduler();
        let session = driver.session_dir(&scheduler, &record);
        let identity = driver.identity(&driver.fixture.requester);
        start_tagged(
            driver.paths(),
            RunId(1),
            "t1",
            &identity,
            &session,
            "sleep 30",
        )
        .await;
        wait_for(driver.paths(), RunId(1), RunStatus::Running).await;
        scheduler.tick(WORK_NOW + 5).await.unwrap();
        assert!(driver.calls().is_empty(), "a run at its timeout runs on");

        scheduler.tick(WORK_NOW + 10).await.unwrap();

        assert_eq!(driver.calls(), box_stop(&scheduler, &record));
        assert_eq!(
            *driver.record("t1").state(),
            TaskState::Cancelling {
                run_id: 1,
                deadline: WORK_NOW + 10 + WORK_CANCEL_GRACE_SECS,
                reason: FailureReason::RunTimeout,
            }
        );
        wait_for(driver.paths(), RunId(1), RunStatus::Killed).await;
        scheduler.tick(WORK_NOW + 11).await.unwrap();
        scheduler.tick(WORK_NOW + 12).await.unwrap();
        assert_eq!(
            driver.replies(),
            [closing("t1", FailureReason::RunTimeout.into(), "")]
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn a_run_past_the_workers_timeout_is_killed_and_stopped_in_its_box() {
        let driver = Driver::with("scheduler-worker-timeout", |worker| {
            worker.run_timeout_secs = 5;
        })
        .await;
        let record = driver.running("t1", HOST_PROFILE, 1);
        driver.seed(vec![record.clone()]);
        let mut scheduler = driver.scheduler();
        let session = driver.session_dir(&scheduler, &record);
        let identity = driver.identity(&driver.fixture.requester);
        start_tagged(
            driver.paths(),
            RunId(1),
            "t1",
            &identity,
            &session,
            "sleep 30",
        )
        .await;
        wait_for(driver.paths(), RunId(1), RunStatus::Running).await;
        scheduler.tick(WORK_NOW).await.unwrap();

        scheduler.tick(WORK_NOW + 6).await.unwrap();
        assert_eq!(driver.calls(), box_stop(&scheduler, &record));
        wait_for(driver.paths(), RunId(1), RunStatus::Killed).await;
        scheduler.tick(WORK_NOW + 7).await.unwrap();

        assert_eq!(
            driver.replies(),
            [closing("t1", FailureReason::RunTimeout.into(), "")]
        );
    }

    /// `t1` submitted as run 1 and that run started, on a scheduler that has already
    /// seen the runs queue without it.
    #[cfg(unix)]
    async fn started_run(driver: &Driver, command: &str) -> (Scheduler<Fake>, TaskRecord) {
        let mut scheduler = driver.scheduler();
        scheduler.tick(WORK_NOW).await.unwrap();
        let record = advanced(
            driver.accepted("t1", HOST_PROFILE),
            vec![TaskEvent::Submit { run_id: 1 }],
        );
        driver.seed(vec![record.clone()]);
        let session = driver.session_dir(&scheduler, &record);
        let identity = driver.identity(&driver.fixture.requester);
        start_tagged(driver.paths(), RunId(1), "t1", &identity, &session, command).await;
        (scheduler, record)
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn a_started_run_sends_one_started_notice_and_none_while_its_start_is_unrecorded() {
        let driver = Driver::new("scheduler-started-notice").await;
        let (mut scheduler, _) = started_run(&driver, "sleep 30").await;
        wait_for(driver.paths(), RunId(1), RunStatus::Running).await;
        // A directory where the queue lock file was fails every queue write, root or not.
        let lock = crate::mesh::work::queue::work_queue_dir(&driver.fixture.cache_dir())
            .join("queue.lock");
        fs::remove_file(&lock).unwrap();
        fs::create_dir(&lock).unwrap();

        scheduler.tick(WORK_NOW + 1).await.unwrap();

        assert!(matches!(
            driver.record("t1").state(),
            TaskState::Submitted { .. }
        ));
        assert!(driver.notices().is_empty());

        fs::remove_dir(&lock).unwrap();
        scheduler.tick(WORK_NOW + 2).await.unwrap();
        scheduler.tick(WORK_NOW + 3).await.unwrap();

        assert!(matches!(
            driver.record("t1").state(),
            TaskState::Running { .. }
        ));
        assert_eq!(driver.notices(), [started_notice("t1", "th-t1").unwrap()]);
        assert!(driver.replies().is_empty());
        runs_bridge::kill(driver.paths(), RunId(1)).await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn the_inputs_staged_for_a_run_are_removed_when_its_task_ends() {
        let driver = Driver::new("scheduler-inputs-removed").await;
        let (mut scheduler, record) = started_run(&driver, "true").await;
        let placement = driver.placement(&scheduler, &record);
        let inputs = placement.area.inputs_dir(&placement.task);
        fs::create_dir_all(&inputs).unwrap();
        fs::write(inputs.join("00.txt"), "notes").unwrap();
        wait_for(driver.paths(), RunId(1), RunStatus::Success).await;

        scheduler.tick(WORK_NOW + 5).await.unwrap();

        assert!(is_tombstone(&driver.record("t1")));
        assert!(!inputs.exists());
        assert!(placement.area.session_dir().join("inputs").is_dir());
        assert_eq!(driver.notices(), [started_notice("t1", "th-t1").unwrap()]);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn outputs_are_published_after_the_run_finished_and_its_box_stopped() {
        let driver = Driver::new("scheduler-collect").await;
        let mut scheduler = driver.scheduler();
        scheduler.tick(WORK_NOW).await.unwrap();
        let record = advanced(
            driver.accepted("t1", BOXED_PROFILE),
            vec![TaskEvent::Submit { run_id: 1 }],
        );
        driver.seed(vec![record.clone()]);
        let session = driver.session_dir(&scheduler, &record);
        let written = session.join(outcome_rel_path(&task_id("t1")));
        fs::create_dir_all(written.parent().unwrap()).unwrap();
        let reported = outcome(RunOutcomeStatus::Answered);
        fs::write(&written, reported.to_json().unwrap()).unwrap();
        let out = session.join("out");
        *driver.boxes.runtime().on_stop.lock().unwrap() = Some(Box::new(move || {
            fs::create_dir_all(&out).unwrap();
            fs::write(out.join("after-stop.txt"), "late").unwrap();
        }));
        let identity = driver.identity(&driver.fixture.requester);
        start_tagged(driver.paths(), RunId(1), "t1", &identity, &session, "true").await;
        wait_for(driver.paths(), RunId(1), RunStatus::Success).await;

        scheduler.tick(WORK_NOW + 5).await.unwrap();

        assert_eq!(driver.calls(), box_stop(&scheduler, &record));
        assert_eq!(
            driver.record("t1").usage(),
            Some(TaskUsage {
                tokens: 120,
                cost_usd: dollars(0.5),
                at: WORK_NOW + 5,
            })
        );
        let replies = driver.replies();
        let [reply] = replies.as_slice() else {
            panic!("{replies:?}");
        };
        assert_eq!(reply.content, "Done.");
        assert_eq!(files(reply), [("out/after-stop.txt", true, None)]);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn a_run_whose_box_will_not_stop_is_answered_with_its_text_alone_and_no_grant() {
        let driver = Driver::new("scheduler-stop-fails").await;
        let mut scheduler = driver.scheduler();
        scheduler.tick(WORK_NOW).await.unwrap();
        let record = advanced(
            driver.accepted("t1", BOXED_PROFILE),
            vec![TaskEvent::Submit { run_id: 1 }],
        );
        driver.seed(vec![record.clone()]);
        let session = driver.session_dir(&scheduler, &record);
        let written = session.join(outcome_rel_path(&task_id("t1")));
        fs::create_dir_all(written.parent().unwrap()).unwrap();
        let reported = outcome(RunOutcomeStatus::Answered);
        fs::write(&written, reported.to_json().unwrap()).unwrap();
        fs::create_dir_all(session.join("out")).unwrap();
        let too_big_to_inline = vec![b'l'; DEFAULT_INLINE_MAX_BYTES as usize + 1];
        fs::write(session.join("out/build.log"), too_big_to_inline).unwrap();
        *driver.boxes.runtime().fail_stop.lock().unwrap() = 2;
        let identity = driver.identity(&driver.fixture.requester);
        start_tagged(driver.paths(), RunId(1), "t1", &identity, &session, "true").await;
        wait_for(driver.paths(), RunId(1), RunStatus::Success).await;

        scheduler.tick(WORK_NOW + 5).await.unwrap();

        let stop = box_stop(&scheduler, &record);
        assert_eq!(driver.calls(), [stop.clone(), stop].concat());
        assert_eq!(
            driver.replies(),
            [closing("t1", TerminalOutcome::Answered {}, "Done.")]
        );
        assert!(driver.grants.list().unwrap().is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial]
    async fn after_a_restart_an_owed_reply_stops_the_box_before_publishing_its_outputs() {
        let driver = Driver::new("scheduler-restart-stop").await;
        let record = advanced(
            driver.task(&driver.fixture.requester, "t1", BOXED_PROFILE),
            vec![TaskEvent::Finish(TerminalOutcome::Answered {})],
        );
        driver.seed(vec![record.clone()]);
        let mut scheduler = driver.scheduler();
        let session = driver.session_dir(&scheduler, &record);
        let written = session.join(outcome_rel_path(&task_id("t1")));
        fs::create_dir_all(written.parent().unwrap()).unwrap();
        let reported = outcome(RunOutcomeStatus::Answered);
        fs::write(&written, reported.to_json().unwrap()).unwrap();
        let out = session.join("out");
        fs::create_dir_all(&out).unwrap();
        fs::write(out.join("before-stop.txt"), "early").unwrap();
        *driver.boxes.runtime().on_stop.lock().unwrap() = Some(Box::new(move || {
            fs::write(out.join("during-stop.txt"), "late").unwrap();
        }));

        scheduler.tick(WORK_NOW).await.unwrap();

        assert_eq!(driver.calls(), box_stop(&scheduler, &record));
        let replies = driver.replies();
        let [reply] = replies.as_slice() else {
            panic!("{replies:?}");
        };
        assert_eq!(reply.content, "Done.");
        let mut published = files(reply);
        published.sort();
        assert_eq!(
            published,
            [
                ("out/before-stop.txt", true, None),
                ("out/during-stop.txt", true, None)
            ]
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn a_finished_run_whose_task_could_not_be_finished_is_settled_on_the_next_tick() {
        let driver = Driver::new("scheduler-settle-again").await;
        let mut scheduler = driver.scheduler();
        scheduler.tick(WORK_NOW).await.unwrap();
        let record = advanced(
            driver.accepted("t1", BOXED_PROFILE),
            vec![TaskEvent::Submit { run_id: 1 }],
        );
        driver.seed(vec![record.clone()]);
        let session = driver.session_dir(&scheduler, &record);
        let written = session.join(outcome_rel_path(&task_id("t1")));
        fs::create_dir_all(written.parent().unwrap()).unwrap();
        let reported = outcome(RunOutcomeStatus::Answered);
        fs::write(&written, reported.to_json().unwrap()).unwrap();
        // A directory where the queue lock file was fails every queue write, root or not.
        let lock = crate::mesh::work::queue::work_queue_dir(&driver.fixture.cache_dir())
            .join("queue.lock");
        let blocked = lock.clone();
        *driver.boxes.runtime().on_stop.lock().unwrap() = Some(Box::new(move || {
            fs::remove_file(&blocked).unwrap();
            fs::create_dir(&blocked).unwrap();
        }));
        let identity = driver.identity(&driver.fixture.requester);
        start_tagged(driver.paths(), RunId(1), "t1", &identity, &session, "true").await;
        wait_for(driver.paths(), RunId(1), RunStatus::Success).await;

        scheduler.tick(WORK_NOW + 5).await.unwrap();

        assert_eq!(run_of(&driver.record("t1")), Some(1));
        assert!(driver.replies().is_empty());

        // A tick that cannot read the queue at all keeps the finished run for later.
        let queue_file = lock.with_file_name("queue.json");
        let aside = lock.with_file_name("queue.json.aside");
        fs::rename(&queue_file, &aside).unwrap();
        fs::create_dir(&queue_file).unwrap();
        assert!(scheduler.tick(WORK_NOW + 5).await.is_err());
        fs::remove_dir(&queue_file).unwrap();
        fs::rename(&aside, &queue_file).unwrap();

        fs::remove_dir(&lock).unwrap();
        scheduler.tick(WORK_NOW + 6).await.unwrap();

        assert_eq!(
            driver.replies(),
            [closing("t1", TerminalOutcome::Answered {}, "Done.")]
        );
        assert!(is_tombstone(&driver.record("t1")));
    }

    #[tokio::test]
    #[serial]
    async fn a_task_whose_input_is_missing_or_corrupt_ends_failed_with_no_run() {
        let driver = Driver::new("scheduler-bad-input").await;
        driver
            .fixture
            .grant(&driver.fixture.requester, concurrency(0));
        driver.seed(vec![
            driver.accepted("t1", HOST_PROFILE),
            driver.accepted("t2", HOST_PROFILE),
        ]);
        let inputs = work_inputs_dir(&driver.fixture.cache_dir());
        fs::create_dir_all(&inputs).unwrap();
        fs::write(inputs.join("t2.json"), "{").unwrap();

        driver.scheduler().tick(WORK_NOW).await.unwrap();

        let failed = || TerminalOutcome::from(FailureReason::Error);
        assert_eq!(
            driver.replies(),
            [closing("t1", failed(), ""), closing("t2", failed(), "")]
        );
        assert!(driver.runs().await.runs.is_empty());
        assert!(!inputs.join("t2.json").exists());
    }

    #[tokio::test]
    #[serial]
    async fn an_expired_task_at_the_front_is_answered_expired_and_its_input_removed() {
        let driver = Driver::new("scheduler-expired").await;
        let mut record = driver.task(&driver.fixture.requester, "t1", BOXED_PROFILE);
        record.expires_at_secs = Some(WORK_NOW - 1);
        driver.seed(vec![advanced(record, vec![accept()])]);
        driver.save_input("t1", Vec::new());

        driver.scheduler().tick(WORK_NOW).await.unwrap();

        assert_eq!(
            driver.replies(),
            [closing("t1", FailureReason::Expired.into(), "")]
        );
        assert_eq!(driver.input("t1"), None);
        assert!(driver.runs().await.runs.is_empty());
        assert!(driver.calls().is_empty());
    }

    #[tokio::test]
    #[serial]
    async fn a_task_from_a_trusted_identity_without_a_work_grant_reaches_no_model_and_creates_no_record()
     {
        let driver = Driver::new("scheduler-ungranted").await;
        let intake = driver.intake();
        let queue_file = driver.fixture.queue().path();
        let before = fs::read(&queue_file).ok();
        let task = driver.fixture.task(
            &driver.fixture.stranger,
            "t1",
            json!({"profile": HOST_PROFILE}),
        );

        let decision = intake.route(task, driver.fixture.origin(PeerVia::Direct));

        assert_eq!(
            decision,
            IntakeDecision::Refuse(CoreRefusal::unknown_kind())
        );
        assert_eq!(fs::read(&queue_file).ok(), before);
        assert_eq!(driver.input("t1"), None);
        assert!(!work_sessions_path(&driver.fixture.cache_dir()).exists());

        driver.scheduler().tick(WORK_NOW).await.unwrap();

        assert!(driver.runs().await.runs.is_empty());
        assert!(driver.calls().is_empty());
        assert!(driver.sender.sent.lock().unwrap().is_empty());
    }

    #[tokio::test]
    #[serial]
    async fn no_run_starts_for_a_task_that_arrived_expired_or_expired_while_queued() {
        let driver = Driver::new("scheduler-expired-either-way").await;
        let intake = driver.intake();
        let origin = driver.fixture.origin(PeerVia::Direct);
        for (id, expires_at_secs) in [("t1", WORK_NOW - 1), ("t2", WORK_NOW + 5)] {
            let work = json!({"profile": HOST_PROFILE, "expires_at_secs": expires_at_secs});
            intake.route(
                driver.fixture.task(&driver.fixture.requester, id, work),
                origin,
            );
        }
        assert!(matches!(
            driver.record("t2").state(),
            TaskState::Accepted { .. }
        ));

        driver.scheduler().tick(WORK_NOW + 6).await.unwrap();

        let expired = TerminalOutcome::from(FailureReason::Expired);
        let mut replies = driver.replies();
        replies.sort_by(|a, b| a.id.cmp(&b.id));
        let mut expected: Vec<OutboundPeer> = ["t1", "t2"]
            .map(|id| terminal_reply(id, id, &expired, "").unwrap())
            .into();
        expected.sort_by(|a, b| a.id.cmp(&b.id));
        assert_eq!(replies, expected);
        assert!(driver.runs().await.runs.is_empty());
        assert!(driver.calls().is_empty());
    }

    /// The expiry of a task waiting behind its thread's run is judged when the task reaches
    /// the front, immediately before its own run would start.
    #[tokio::test]
    #[serial]
    async fn a_task_that_expires_waiting_behind_its_threads_run_is_answered_expired_with_no_run() {
        let driver = Driver::new("scheduler-expired-behind").await;
        let identity = driver.identity(&driver.fixture.requester);
        runs_bridge::ensure_group(driver.paths(), &identity, 3)
            .await
            .unwrap();
        pause_group(driver.paths(), &identity).await;
        let intake = driver.intake();
        let origin = driver.fixture.origin(PeerVia::Direct);
        for (id, work) in [
            ("t1", json!({"profile": HOST_PROFILE})),
            (
                "t2",
                json!({"profile": HOST_PROFILE, "expires_at_secs": WORK_NOW + 5}),
            ),
        ] {
            let mut task = driver.fixture.task(&driver.fixture.requester, id, work);
            task.thread = Some("t1".to_string());
            intake.route(task, origin);
        }
        let mut scheduler = driver.scheduler();

        scheduler.tick(WORK_NOW + 1).await.unwrap();
        assert!(matches!(
            driver.record("t1").state(),
            TaskState::Submitted { .. }
        ));
        assert!(driver.replies().is_empty());
        scheduler.tick(WORK_NOW + 6).await.unwrap();
        assert!(driver.replies().is_empty());
        assert!(matches!(
            driver.record("t2").state(),
            TaskState::Accepted { .. }
        ));

        driver
            .fixture
            .queue()
            .request_cancel("t1", CancelBy::Owner, WORK_NOW + 7)
            .unwrap();
        scheduler.tick(WORK_NOW + 7).await.unwrap();
        scheduler.tick(WORK_NOW + 8).await.unwrap();
        scheduler.tick(WORK_NOW + 9).await.unwrap();

        let expired = TerminalOutcome::from(FailureReason::Expired);
        let cancelled = TerminalOutcome::from(FailureReason::Cancelled);
        assert_eq!(
            driver.replies(),
            [
                terminal_reply("t1", "t1", &cancelled, "").unwrap(),
                terminal_reply("t2", "t1", &expired, "").unwrap()
            ]
        );
        assert!(driver.runs().await.runs.is_empty());
        assert_eq!(driver.input("t2"), None);
    }

    #[tokio::test]
    #[serial]
    async fn after_a_restart_a_queued_task_that_expired_meanwhile_is_answered_expired_and_its_thread_goes_on()
     {
        let driver = Driver::new("scheduler-restart-expired-queued").await;
        let on_thread = |id: &str, expires_at_secs: Option<u64>| {
            advanced(
                TaskRecord::admit(
                    id.to_string(),
                    driver.fixture.requester.identity.clone(),
                    driver.fixture.requester.destination.clone(),
                    "th-ta".to_string(),
                    HOST_PROFILE.to_string(),
                    WORK_NOW,
                    expires_at_secs,
                ),
                vec![accept()],
            )
        };
        driver.seed(vec![
            on_thread("ta", Some(WORK_NOW + 1)),
            on_thread("tb", None),
        ]);
        driver.save_input("ta", Vec::new());
        driver.save_input("tb", Vec::new());
        let mut scheduler = driver.scheduler();

        scheduler.tick(WORK_NOW + 10).await.unwrap();
        scheduler.tick(WORK_NOW + 11).await.unwrap();

        assert_eq!(
            driver.replies(),
            [closing("ta", FailureReason::Expired.into(), "")]
        );
        assert_eq!(driver.input("ta"), None);
        let TaskState::Submitted { run_id } = *driver.record("tb").state() else {
            panic!("tb did not run: {:?}", driver.record("tb").state());
        };
        let runs = driver.runs().await;
        let ids: Vec<u64> = runs.runs.iter().map(|run| run.id.0).collect();
        assert_eq!(ids, [run_id]);
    }

    /// A cancel recorded on a queued task that has already passed its expiry, before any
    /// tick saw it expire, ends it cancelled: the cancel is the change that applied first.
    #[tokio::test]
    #[serial]
    async fn a_cancel_recorded_before_a_tick_applies_the_expiry_ends_the_task_cancelled_once() {
        let driver = Driver::new("scheduler-cancel-then-expiry").await;
        let mut record = driver.task(&driver.fixture.requester, "t1", HOST_PROFILE);
        record.expires_at_secs = Some(WORK_NOW + 1);
        driver.seed(vec![advanced(record, vec![accept()])]);
        driver.save_input("t1", Vec::new());
        let requester = CancelBy::Requester(driver.fixture.requester.identity.clone());
        driver
            .fixture
            .queue()
            .request_cancel("t1", requester, WORK_NOW + 2)
            .unwrap();
        let mut scheduler = driver.scheduler();

        scheduler.tick(WORK_NOW + 3).await.unwrap();
        scheduler.tick(WORK_NOW + 4).await.unwrap();

        assert_eq!(
            driver.replies(),
            [closing("t1", FailureReason::Cancelled.into(), "")]
        );
        assert!(driver.runs().await.runs.is_empty());
    }

    /// Once a tick has answered a task expired, a cancel for it finds nothing left to
    /// cancel: it is acknowledged and earns no second reply.
    #[tokio::test]
    #[serial]
    async fn a_cancel_after_a_tick_answered_the_task_expired_is_acked_with_no_second_reply() {
        let driver = Driver::new("scheduler-expiry-then-cancel").await;
        let mut record = driver.task(&driver.fixture.requester, "t1", HOST_PROFILE);
        record.expires_at_secs = Some(WORK_NOW + 1);
        driver.seed(vec![advanced(record, vec![accept()])]);
        driver.save_input("t1", Vec::new());
        let mut scheduler = driver.scheduler();
        scheduler.tick(WORK_NOW + 3).await.unwrap();
        let expired = [closing("t1", FailureReason::Expired.into(), "")];
        assert_eq!(driver.replies(), expired);

        let cancel = driver.fixture.cancel(&driver.fixture.requester, "c1", "t1");
        let decision = driver
            .intake()
            .route(cancel, driver.fixture.origin(PeerVia::Direct));
        scheduler.tick(WORK_NOW + 4).await.unwrap();

        assert_eq!(
            decision,
            IntakeDecision::Acked {
                ack_id: "c1".to_string(),
                followup: None,
            }
        );
        assert_eq!(driver.replies(), expired);
        assert!(driver.runs().await.runs.is_empty());
    }

    #[tokio::test]
    #[serial]
    async fn the_sweep_sends_each_owed_reply_once_and_retires_one_already_sent() {
        let driver = Driver::new("scheduler-sweep").await;
        let finished = |id: &str, events: Vec<TaskEvent>| {
            let mut events = events;
            events.insert(0, TaskEvent::Finish(TerminalOutcome::Answered {}));
            advanced(
                driver.task(&driver.fixture.requester, id, BOXED_PROFILE),
                events,
            )
        };
        let owed = finished("owed", Vec::new());
        let mut ungranted = driver.task(&driver.fixture.requester, "held", UNGRANTED_PROFILE);
        ungranted.apply(accept()).unwrap();
        driver.seed(vec![
            owed.clone(),
            finished("crashed", vec![TaskEvent::MarkSent]),
            finished("claimed", Vec::new()),
            ungranted,
        ]);
        assert!(
            driver
                .fixture
                .queue()
                .claim_reply("claimed", WORK_NOW)
                .unwrap()
                .is_some()
        );
        driver.save_input("held", Vec::new());
        driver.save_input("gone", Vec::new());
        let mut scheduler = driver.scheduler();
        let written = driver
            .session_dir(&scheduler, &owed)
            .join(outcome_rel_path(&task_id("owed")));
        fs::create_dir_all(written.parent().unwrap()).unwrap();
        let mut on_disk = outcome(RunOutcomeStatus::Answered);
        on_disk.content = "From disk.".to_string();
        fs::write(&written, on_disk.to_json().unwrap()).unwrap();

        scheduler.tick(WORK_NOW).await.unwrap();
        scheduler.tick(WORK_NOW + 1).await.unwrap();

        assert_eq!(
            driver.replies(),
            [closing("owed", TerminalOutcome::Answered {}, "From disk.")]
        );
        assert!(is_tombstone(&driver.record("owed")));
        assert!(is_tombstone(&driver.record("crashed")));
        assert!(matches!(
            driver.record("claimed").state(),
            TaskState::Terminal { sent: false, .. }
        ));
        assert!(driver.input("held").is_some());
        assert_eq!(driver.input("gone"), None);

        scheduler
            .tick(WORK_NOW + WORK_REPLY_CLAIM_SECS)
            .await
            .unwrap();
        assert_eq!(driver.replies().len(), 2);
        assert!(is_tombstone(&driver.record("claimed")));
    }

    #[tokio::test]
    #[serial]
    async fn a_reply_whose_send_failed_is_resent_the_same_with_no_new_grant() {
        let driver = Driver::new("scheduler-resend").await;
        let record = advanced(
            driver.task(&driver.fixture.requester, "t1", BOXED_PROFILE),
            vec![TaskEvent::Finish(TerminalOutcome::Answered {})],
        );
        driver.seed(vec![record.clone()]);
        let mut scheduler = driver.scheduler();
        let session = driver.session_dir(&scheduler, &record);
        let written = session.join(outcome_rel_path(&task_id("t1")));
        fs::create_dir_all(written.parent().unwrap()).unwrap();
        let reported = outcome(RunOutcomeStatus::Answered);
        fs::write(&written, reported.to_json().unwrap()).unwrap();
        fs::create_dir_all(session.join("out")).unwrap();
        let too_big_to_inline = vec![b'l'; DEFAULT_INLINE_MAX_BYTES as usize + 1];
        fs::write(session.join("out/build.log"), too_big_to_inline).unwrap();
        *driver.sender.failures.lock().unwrap() = 1;

        scheduler.tick(WORK_NOW).await.unwrap();

        let granted = driver.grants.list().unwrap();
        assert_eq!(granted.len(), 1);
        assert!(driver.replies().is_empty());
        assert!(matches!(
            driver.record("t1").state(),
            TaskState::Terminal { sent: false, .. }
        ));

        scheduler
            .tick(WORK_NOW + WORK_REPLY_CLAIM_SECS)
            .await
            .unwrap();

        assert_eq!(driver.grants.list().unwrap(), granted);
        let failed = driver.sender.failed.lock().unwrap().clone();
        assert_eq!(driver.replies(), failed);
        let log = driver
            .placement(&scheduler, &record)
            .area
            .share_path(&WirePath::parse("out/build.log").unwrap())
            .unwrap();
        assert_eq!(
            files(&failed[0]),
            [("out/build.log", false, Some(log.as_str()))]
        );
        assert!(is_tombstone(&driver.record("t1")));
    }

    #[tokio::test]
    #[serial]
    async fn an_answer_too_long_for_a_reply_with_no_outputs_is_sent_cut_and_closes_its_task() {
        let driver = Driver::new("scheduler-long-text-only").await;
        let mut scheduler = driver.scheduler();
        let answer = "x".repeat(PEER_CONTENT_MAX_CHARS + 1_000);
        let (record, _) = driver.owed_answer(&scheduler, "t1", &answer);
        driver.seed(vec![record]);
        *driver.boxes.runtime().fail_stop.lock().unwrap() = 1;

        scheduler.tick(WORK_NOW).await.unwrap();

        let head: String = answer.chars().take(PEER_CONTENT_MAX_CHARS).collect();
        assert_eq!(
            driver.replies(),
            [closing("t1", TerminalOutcome::Answered {}, &head)]
        );
        assert!(is_tombstone(&driver.record("t1")));
        assert!(driver.grants.list().unwrap().is_empty());
    }

    #[tokio::test]
    #[serial]
    async fn an_answer_too_long_for_a_reply_goes_out_cut_with_the_whole_as_summary_md() {
        let driver = Driver::new("scheduler-long-summary").await;
        let mut scheduler = driver.scheduler();
        let answer = "x".repeat(PEER_CONTENT_MAX_CHARS + 1_000);
        let (record, _) = driver.owed_answer(&scheduler, "t1", &answer);
        driver.seed(vec![record]);

        scheduler.tick(WORK_NOW).await.unwrap();

        let replies = driver.replies();
        let [reply] = replies.as_slice() else {
            panic!("{replies:?}");
        };
        let head: String = answer.chars().take(PEER_CONTENT_MAX_CHARS).collect();
        assert_eq!(reply.content, head);
        assert_eq!(files(reply), [("summary.md", true, None)]);
        assert!(is_tombstone(&driver.record("t1")));
    }

    #[tokio::test]
    #[serial]
    async fn an_owed_reply_whose_box_a_later_task_of_its_thread_runs_in_leaves_the_box_alone() {
        let driver = Driver::new("scheduler-successor").await;
        let mut scheduler = driver.scheduler();
        scheduler.tick(WORK_NOW).await.unwrap();
        let (record, session) = driver.owed_answer(&scheduler, "t1", "Done.");
        fs::create_dir_all(session.join("out")).unwrap();
        fs::write(session.join("out/report.txt"), "all green").unwrap();
        let mut successor = driver.task(&driver.fixture.requester, "t2", BOXED_PROFILE);
        successor.thread = record.thread.clone();
        let successor = advanced(
            successor,
            vec![
                accept(),
                TaskEvent::Submit { run_id: 7 },
                TaskEvent::Start {
                    started_at: WORK_NOW,
                },
            ],
        );
        driver.seed(vec![record, successor.clone()]);

        scheduler.tick(WORK_NOW).await.unwrap();

        assert!(driver.calls().is_empty());
        assert_eq!(
            driver.replies(),
            [closing("t1", TerminalOutcome::Answered {}, "Done.")]
        );
        assert!(driver.grants.list().unwrap().is_empty());
        assert!(is_tombstone(&driver.record("t1")));
        assert_eq!(driver.record("t2").state(), successor.state());
    }

    #[tokio::test]
    #[serial]
    async fn a_publish_that_hangs_past_its_bound_sends_the_answer_alone() {
        let driver = Driver::new("scheduler-publish-hangs").await;
        let mut scheduler = driver.scheduler();
        scheduler.setup.publish_timeout = Duration::from_millis(50);
        let (record, session) = driver.owed_answer(&scheduler, "t1", "Done.");
        fs::create_dir_all(session.join("out")).unwrap();
        fs::write(session.join("out/report.txt"), "all green").unwrap();
        driver.seed(vec![record]);
        let index_lock = scheduler
            .setup
            .index
            .path()
            .with_file_name("artifacts.lock");
        fs::create_dir_all(index_lock.parent().unwrap()).unwrap();
        let held = ExclusiveLock::acquire(&index_lock, "artifact index", Duration::ZERO).unwrap();

        let started = Instant::now();
        scheduler.tick(WORK_NOW).await.unwrap();
        let took = started.elapsed();
        drop(held);

        assert!(took < EXCLUSIVE_LOCK_WAIT, "{took:?}");
        assert_eq!(
            driver.replies(),
            [closing("t1", TerminalOutcome::Answered {}, "Done.")]
        );
        assert!(is_tombstone(&driver.record("t1")));
        let [late] = std::mem::take(&mut scheduler.late_publishes)
            .try_into()
            .unwrap();
        assert!(late.await.unwrap().is_err());
        assert!(driver.grants.list().unwrap().is_empty());
        assert!(!scheduler.setup.index.holds("t1").unwrap());
    }

    #[tokio::test]
    #[serial]
    async fn a_path_param_outside_the_work_area_is_refused_invalid_params_with_no_run() {
        let driver = Driver::with("scheduler-path-param", |worker| {
            let coding = worker
                .profiles
                .iter_mut()
                .find(|profile| profile.name == BOXED_PROFILE)
                .unwrap();
            coding.params.get_mut("repo").unwrap().path = true;
        })
        .await;
        driver.seed(vec![driver.accepted("t1", BOXED_PROFILE)]);
        // A reserved dir passes the spelling check and is refused only when rendering.
        let params = json!({"repo": "inputs/escape"})
            .as_object()
            .unwrap()
            .clone();
        let profiles = driver.fixture.profiles();
        assert!(
            profiles
                .get(BOXED_PROFILE)
                .unwrap()
                .validate(&params)
                .is_ok()
        );
        let input = TaskInput {
            content: "Fix the failing build".to_string(),
            params,
            parts: Vec::new(),
        };
        input
            .save(&driver.fixture.cache_dir(), &task_id("t1"))
            .unwrap();

        driver.scheduler().tick(WORK_NOW).await.unwrap();

        assert_eq!(
            driver.replies(),
            [closing("t1", FieldsRefusal::InvalidParams.into(), "")]
        );
        assert!(driver.runs().await.runs.is_empty());
        assert_eq!(driver.input("t1"), None);
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial]
    async fn a_symlink_planted_after_intake_under_a_path_param_is_refused_invalid_params_at_render()
    {
        let driver = Driver::with("scheduler-path-param-symlink", |worker| {
            let coding = worker
                .profiles
                .iter_mut()
                .find(|profile| profile.name == BOXED_PROFILE)
                .unwrap();
            coding.params.get_mut("repo").unwrap().path = true;
        })
        .await;
        driver.seed(vec![driver.accepted("t1", BOXED_PROFILE)]);
        let params = json!({"repo": "escape/x"}).as_object().unwrap().clone();
        TaskInput {
            content: "Fix the failing build".to_string(),
            params,
            parts: Vec::new(),
        }
        .save(&driver.fixture.cache_dir(), &task_id("t1"))
        .unwrap();
        let mut scheduler = driver.scheduler();
        let record = driver.record("t1");
        let session = driver.session_dir(&scheduler, &record);
        let outside = driver.fixture.tmp.path.join("outside");
        fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, session.join("escape")).unwrap();

        scheduler.tick(WORK_NOW).await.unwrap();

        assert_eq!(
            driver.replies(),
            [closing("t1", FieldsRefusal::InvalidParams.into(), "")]
        );
        assert!(driver.runs().await.runs.is_empty());
        let placement = driver.placement(&scheduler, &record);
        assert!(!placement.area.inputs_dir(&placement.task).exists());
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
    }

    #[tokio::test]
    #[serial]
    async fn run_returns_at_once_when_stopped_and_ticks_until_it_is() {
        let driver = Driver::new("scheduler-run").await;
        driver.seed(vec![driver.accepted("t1", BOXED_PROFILE)]);
        driver
            .fixture
            .queue()
            .request_cancel("t1", CancelBy::Owner, WORK_NOW)
            .unwrap();

        driver.scheduler().run(std::future::ready(())).await;
        assert!(driver.replies().is_empty());

        tokio::time::timeout(
            Duration::from_secs(10),
            driver
                .scheduler()
                .run(tokio::time::sleep(Duration::from_millis(500))),
        )
        .await
        .expect("the stop ends the loop");
        assert_eq!(
            driver.replies(),
            [closing("t1", FailureReason::Cancelled.into(), "")]
        );
    }

    #[tokio::test]
    #[serial]
    async fn a_queue_gone_unreadable_fails_the_tick_and_starts_no_run() {
        let driver = Driver::new("scheduler-queue-unreadable").await;
        driver.seed(vec![driver.accepted("t1", BOXED_PROFILE)]);
        driver.save_input("t1", Vec::new());
        let mut scheduler = driver.scheduler();
        let path = driver.fixture.queue().path();
        fs::write(&path, "{\"v\": 1, \"tasks\": [").unwrap();

        assert!(scheduler.tick(WORK_NOW).await.is_err());

        assert!(driver.runs().await.runs.is_empty());
        assert!(driver.calls().is_empty());
        assert!(driver.replies().is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial]
    async fn a_queue_gone_unreadable_while_the_worker_runs_warns_the_owner_and_starts_no_run() {
        install_log_collector();
        let driver = Driver::new("scheduler-queue-unreadable-warns").await;
        driver.seed(vec![driver.accepted("t1", HOST_PROFILE)]);
        driver.save_input("t1", Vec::new());
        let scheduler = driver.scheduler();
        fs::write(driver.fixture.queue().path(), "{\"v\": 1, \"tasks\": [").unwrap();
        let failed = "Work scheduler tick failed";
        let warned_before = warned(failed);

        scheduler
            .run(tokio::time::sleep(Duration::from_millis(500)))
            .await;

        assert!(warned(failed) > warned_before, "{:#?}", warn_snapshot());
        assert!(driver.runs().await.runs.is_empty());
        assert!(driver.replies().is_empty());
    }

    #[tokio::test]
    #[serial]
    async fn after_a_restart_an_unreadable_queue_builds_no_scheduler_and_tells_the_owner_why() {
        let driver = Driver::new("scheduler-restart-unreadable").await;
        driver.seed(vec![driver.accepted("t1", HOST_PROFILE)]);
        driver.save_input("t1", Vec::new());
        let path = driver.fixture.queue().path();
        let broken = "{\"v\": 1, \"tasks\": [";
        fs::write(&path, broken).unwrap();

        let Err(unreadable) = driver.build(Arc::clone(&driver.boxes)) else {
            panic!("a scheduler was built on an unreadable queue");
        };

        let told = super::super::queue_refusal(unreadable).to_string();
        assert!(
            told.starts_with("The worker does not start on a work queue it cannot parse. "),
            "{told}"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), broken);
        assert!(driver.input("t1").is_some());
        assert!(driver.runs().await.runs.is_empty());
        assert!(driver.sender.sent.lock().unwrap().is_empty());
    }

    #[tokio::test]
    #[serial]
    async fn after_a_restart_queued_tasks_keep_their_order_one_per_thread() {
        let driver = Driver::new("scheduler-restart-order").await;
        let identity = driver.identity(&driver.fixture.requester);
        runs_bridge::ensure_group(driver.paths(), &identity, 3)
            .await
            .unwrap();
        pause_group(driver.paths(), &identity).await;
        let behind_tc = advanced(
            TaskRecord::admit(
                "td".to_string(),
                driver.fixture.requester.identity.clone(),
                driver.fixture.requester.destination.clone(),
                "th-tc".to_string(),
                HOST_PROFILE.to_string(),
                WORK_NOW,
                None,
            ),
            vec![accept()],
        );
        driver.seed(vec![
            driver.accepted("tc", HOST_PROFILE),
            driver.accepted("ta", HOST_PROFILE),
            behind_tc,
            driver.accepted("tb", HOST_PROFILE),
        ]);
        for id in ["tc", "ta", "td", "tb"] {
            driver.save_input(id, Vec::new());
        }

        driver.scheduler().tick(WORK_NOW + 1).await.unwrap();

        let held: Vec<String> = driver
            .fixture
            .queue()
            .snapshot()
            .unwrap()
            .records()
            .iter()
            .map(|record| record.id.clone())
            .collect();
        assert_eq!(held, ["tc", "ta", "td", "tb"]);
        let run_ids = ["tc", "ta", "tb"].map(|id| match *driver.record(id).state() {
            TaskState::Submitted { run_id } => run_id,
            ref other => panic!("{id}: {other:?}"),
        });
        assert!(run_ids.is_sorted_by(|a, b| a < b), "{run_ids:?}");
        assert!(matches!(
            driver.record("td").state(),
            TaskState::Accepted { .. }
        ));
        assert_eq!(driver.runs().await.runs.len(), 3);
        assert!(driver.replies().is_empty());
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn after_a_restart_a_run_still_alive_is_answered_once_when_it_finishes() {
        let driver = Driver::new("scheduler-restart-alive").await;
        let record = driver.running("t1", HOST_PROFILE, 1);
        driver.seed(vec![record.clone()]);
        let mut scheduler = driver.scheduler();
        let session = driver.session_dir(&scheduler, &record);
        let identity = driver.identity(&driver.fixture.requester);
        let command = "while [ ! -e go ]; do sleep 0.05; done";
        start_tagged(driver.paths(), RunId(1), "t1", &identity, &session, command).await;
        wait_for(driver.paths(), RunId(1), RunStatus::Running).await;

        scheduler.tick(WORK_NOW + 1).await.unwrap();
        assert_eq!(driver.record("t1").state(), record.state());
        assert!(driver.replies().is_empty());

        write_outcome(&session, "t1");
        fs::write(session.join("go"), "").unwrap();
        wait_for(driver.paths(), RunId(1), RunStatus::Success).await;
        scheduler.tick(WORK_NOW + 2).await.unwrap();
        scheduler.tick(WORK_NOW + 3).await.unwrap();

        assert_eq!(
            driver.replies(),
            [closing("t1", TerminalOutcome::Answered {}, "Done.")]
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn after_a_restart_a_run_that_finished_with_an_outcome_is_answered_from_it() {
        let driver = Driver::new("scheduler-restart-finished").await;
        let record = driver.running("t1", HOST_PROFILE, 1);
        driver.seed(vec![record.clone()]);
        let mut scheduler = driver.scheduler();
        let session = driver.session_dir(&scheduler, &record);
        write_outcome(&session, "t1");
        let identity = driver.identity(&driver.fixture.requester);
        start_tagged(driver.paths(), RunId(1), "t1", &identity, &session, "true").await;
        wait_for(driver.paths(), RunId(1), RunStatus::Success).await;

        scheduler.tick(WORK_NOW + 5).await.unwrap();
        scheduler.tick(WORK_NOW + 6).await.unwrap();

        assert_eq!(
            driver.replies(),
            [closing("t1", TerminalOutcome::Answered {}, "Done.")]
        );
        assert_eq!(
            driver.record("t1").usage(),
            Some(TaskUsage {
                tokens: 120,
                cost_usd: dollars(0.5),
                at: WORK_NOW + 5,
            })
        );
    }

    #[tokio::test]
    #[serial]
    async fn after_a_restart_a_run_gone_from_the_runs_queue_is_answered_from_its_outcome() {
        let driver = Driver::new("scheduler-restart-gone").await;
        let record = driver.running("t1", HOST_PROFILE, 1);
        driver.seed(vec![record.clone()]);
        let mut scheduler = driver.scheduler();
        write_outcome(&driver.session_dir(&scheduler, &record), "t1");

        scheduler.tick(WORK_NOW + 5).await.unwrap();

        assert_eq!(
            driver.replies(),
            [closing("t1", TerminalOutcome::Answered {}, "Done.")]
        );
        assert!(driver.runs().await.runs.is_empty());
    }

    #[tokio::test]
    #[serial]
    async fn after_a_restart_a_restartable_task_whose_run_died_runs_again_first_in_its_thread() {
        let driver = Driver::with("scheduler-restart-requeue", restartable_host).await;
        let identity = driver.identity(&driver.fixture.requester);
        runs_bridge::ensure_group(driver.paths(), &identity, 3)
            .await
            .unwrap();
        pause_group(driver.paths(), &identity).await;
        let next = advanced(
            TaskRecord::admit(
                "t2".to_string(),
                driver.fixture.requester.identity.clone(),
                driver.fixture.requester.destination.clone(),
                "th-t1".to_string(),
                HOST_PROFILE.to_string(),
                WORK_NOW,
                None,
            ),
            vec![accept()],
        );
        driver.seed(vec![driver.running("t1", HOST_PROFILE, 7), next]);
        driver.save_input("t1", Vec::new());
        driver.save_input("t2", Vec::new());
        let mut scheduler = driver.scheduler();

        scheduler.tick(WORK_NOW + 5).await.unwrap();

        let record = driver.record("t1");
        let TaskState::Submitted { run_id } = *record.state() else {
            panic!("{:?}", record.state());
        };
        assert_eq!(record.started_at(), Some(WORK_NOW));
        assert!(matches!(
            driver.record("t2").state(),
            TaskState::Accepted { .. }
        ));
        let runs = driver.runs().await;
        let ids: Vec<u64> = runs.runs.iter().map(|run| run.id.0).collect();
        assert_eq!(ids, [run_id]);
        assert!(driver.input("t1").is_some());
        assert!(driver.replies().is_empty());
    }

    #[tokio::test]
    #[serial]
    async fn after_a_restart_a_task_whose_run_died_is_answered_interrupted_after_its_box_stops() {
        let driver = Driver::new("scheduler-restart-interrupted").await;
        let record = driver.running("t1", BOXED_PROFILE, 1);
        driver.seed(vec![record.clone()]);
        driver.save_input("t1", Vec::new());
        let cache_dir = driver.fixture.cache_dir();
        let at_stop = Arc::new(Mutex::new(None));
        let seen = Arc::clone(&at_stop);
        *driver.boxes.runtime().on_stop.lock().unwrap() = Some(Box::new(move || {
            let snapshot = WorkQueue::open(&cache_dir).unwrap().snapshot().unwrap();
            *seen.lock().unwrap() = Some(snapshot.records()[0].state().clone());
        }));
        let mut scheduler = driver.scheduler();
        let name = driver.placement(&scheduler, &record).box_name;

        scheduler.tick(WORK_NOW + 5).await.unwrap();

        assert_eq!(at_stop.lock().unwrap().as_ref(), Some(record.state()));
        assert!(
            driver
                .calls()
                .contains(&Call::Stop(name.as_str().to_string()))
        );
        assert_eq!(
            driver.replies(),
            [closing("t1", FailureReason::Interrupted.into(), "")]
        );
        assert!(driver.runs().await.runs.is_empty());
    }

    #[tokio::test]
    #[serial]
    async fn after_a_restart_an_expired_restartable_task_whose_run_died_is_answered_interrupted() {
        let driver = Driver::with("scheduler-restart-expired", restartable_host).await;
        let expiring = TaskRecord::admit(
            "t1".to_string(),
            driver.fixture.requester.identity.clone(),
            driver.fixture.requester.destination.clone(),
            "th-t1".to_string(),
            HOST_PROFILE.to_string(),
            WORK_NOW,
            Some(WORK_NOW + 5),
        );
        let record = advanced(
            expiring,
            vec![
                accept(),
                TaskEvent::Submit { run_id: 1 },
                TaskEvent::Start {
                    started_at: WORK_NOW,
                },
            ],
        );
        driver.seed(vec![record]);
        driver.save_input("t1", Vec::new());

        driver.scheduler().tick(WORK_NOW + 10).await.unwrap();

        assert_eq!(
            driver.replies(),
            [closing("t1", FailureReason::Interrupted.into(), "")]
        );
        assert!(driver.runs().await.runs.is_empty());
        assert!(driver.input("t1").is_none());
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn after_a_restart_a_run_killed_meanwhile_is_answered_cancelled() {
        let driver = Driver::new("scheduler-restart-killed").await;
        let record = driver.running("t1", HOST_PROFILE, 1);
        driver.seed(vec![record.clone()]);
        let mut scheduler = driver.scheduler();
        let session = driver.session_dir(&scheduler, &record);
        let identity = driver.identity(&driver.fixture.requester);
        start_tagged(
            driver.paths(),
            RunId(1),
            "t1",
            &identity,
            &session,
            "sleep 30",
        )
        .await;
        wait_for(driver.paths(), RunId(1), RunStatus::Running).await;
        runs_bridge::kill(driver.paths(), RunId(1)).await.unwrap();
        wait_for(driver.paths(), RunId(1), RunStatus::Killed).await;

        scheduler.tick(WORK_NOW + 5).await.unwrap();

        assert_eq!(
            driver.replies(),
            [closing("t1", FailureReason::Cancelled.into(), "")]
        );
    }

    #[tokio::test]
    #[serial]
    async fn after_a_restart_a_task_stopped_for_its_run_timeout_ends_with_that_reason() {
        let driver = Driver::new("scheduler-restart-timeout").await;
        let record = advanced(
            driver.running("t1", HOST_PROFILE, 1),
            vec![TaskEvent::Cancel {
                deadline: WORK_NOW + WORK_CANCEL_GRACE_SECS,
                reason: FailureReason::RunTimeout,
            }],
        );
        driver.seed(vec![record]);

        driver.scheduler().tick(WORK_NOW + 1).await.unwrap();

        assert_eq!(
            driver.replies(),
            [closing("t1", FailureReason::RunTimeout.into(), "")]
        );
    }

    #[tokio::test]
    #[serial]
    async fn after_a_restart_a_run_timeout_stop_wins_over_an_outcome_whose_usage_is_kept() {
        let driver = Driver::new("scheduler-restart-timeout-outcome").await;
        let record = advanced(
            driver.running("t1", HOST_PROFILE, 1),
            vec![TaskEvent::Cancel {
                deadline: WORK_NOW + WORK_CANCEL_GRACE_SECS,
                reason: FailureReason::RunTimeout,
            }],
        );
        driver.seed(vec![record.clone()]);
        let mut scheduler = driver.scheduler();
        write_outcome(&driver.session_dir(&scheduler, &record), "t1");

        scheduler.tick(WORK_NOW + 1).await.unwrap();

        assert_eq!(
            driver.replies(),
            [closing("t1", FailureReason::RunTimeout.into(), "")]
        );
        assert_eq!(
            driver.record("t1").usage(),
            Some(TaskUsage {
                tokens: 120,
                cost_usd: dollars(0.5),
                at: WORK_NOW + 1,
            })
        );
    }

    #[tokio::test]
    #[serial]
    async fn after_a_restart_a_task_whose_box_will_not_stop_is_decided_once_it_does() {
        for restartable in [false, true] {
            let driver = Driver::with("scheduler-restart-stop-fails", |worker| {
                let boxed = worker
                    .profiles
                    .iter_mut()
                    .find(|profile| profile.name == BOXED_PROFILE)
                    .unwrap();
                boxed.restartable = restartable;
            })
            .await;
            let identity = driver.identity(&driver.fixture.requester);
            runs_bridge::ensure_group(driver.paths(), &identity, 3)
                .await
                .unwrap();
            pause_group(driver.paths(), &identity).await;
            let record = driver.running("t1", BOXED_PROFILE, 1);
            driver.seed(vec![record.clone()]);
            driver.save_input("t1", Vec::new());
            *driver.boxes.runtime().fail_stop.lock().unwrap() = 1;
            let mut scheduler = driver.scheduler();

            scheduler.tick(WORK_NOW + 5).await.unwrap();

            assert_eq!(driver.record("t1").state(), record.state(), "{restartable}");
            assert!(driver.replies().is_empty(), "{restartable}");

            scheduler.tick(WORK_NOW + 6).await.unwrap();

            if restartable {
                assert!(matches!(
                    driver.record("t1").state(),
                    TaskState::Submitted { .. }
                ));
                assert!(driver.replies().is_empty());
            } else {
                assert_eq!(
                    driver.replies(),
                    [closing("t1", FailureReason::Interrupted.into(), "")]
                );
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn a_stopped_run_stores_its_reason_on_its_task_whatever_the_reason() {
        let driver = Driver::new("scheduler-stop-reason").await;
        let record = driver.running("t1", HOST_PROFILE, 1);
        driver.seed(vec![record.clone()]);
        let mut scheduler = driver.scheduler();
        let session = driver.session_dir(&scheduler, &record);
        let identity = driver.identity(&driver.fixture.requester);
        start_tagged(
            driver.paths(),
            RunId(1),
            "t1",
            &identity,
            &session,
            "sleep 30",
        )
        .await;
        wait_for(driver.paths(), RunId(1), RunStatus::Running).await;

        scheduler
            .stop(&record, 1, FailureReason::Error, WORK_NOW)
            .await;

        assert_eq!(
            *driver.record("t1").state(),
            TaskState::Cancelling {
                run_id: 1,
                deadline: WORK_NOW + WORK_CANCEL_GRACE_SECS,
                reason: FailureReason::Error,
            }
        );
        wait_for(driver.paths(), RunId(1), RunStatus::Killed).await;
    }

    #[tokio::test]
    #[serial]
    async fn after_a_restart_an_unsent_reply_is_sent_once_under_its_id_and_nothing_runs_again() {
        let driver = Driver::new("scheduler-restart-unsent").await;
        let mut scheduler = driver.scheduler();
        let (record, _) = driver.owed_answer(&scheduler, "t1", "Done.");
        driver.seed(vec![record]);

        scheduler.tick(WORK_NOW).await.unwrap();
        scheduler.tick(WORK_NOW + 1).await.unwrap();

        let replies = driver.replies();
        assert_eq!(
            replies,
            [closing("t1", TerminalOutcome::Answered {}, "Done.")]
        );
        assert_eq!(replies[0].id, terminal_reply_id("t1"));
        assert!(driver.runs().await.runs.is_empty());
        assert!(
            driver
                .calls()
                .iter()
                .all(|call| !matches!(call, Call::Prepare(..) | Call::Probe(..)))
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn after_a_restart_an_untracked_run_of_a_waiting_task_is_adopted() {
        let driver = Driver::new("scheduler-restart-adopt").await;
        let record = driver.accepted("t1", HOST_PROFILE);
        driver.seed(vec![record.clone()]);
        let mut scheduler = driver.scheduler();
        let session = driver.session_dir(&scheduler, &record);
        let identity = driver.identity(&driver.fixture.requester);
        start_tagged(
            driver.paths(),
            RunId(1),
            "t1",
            &identity,
            &session,
            "sleep 30",
        )
        .await;
        wait_for(driver.paths(), RunId(1), RunStatus::Running).await;

        scheduler.tick(WORK_NOW + 1).await.unwrap();

        assert!(matches!(
            driver.record("t1").state(),
            TaskState::Running { run_id: 1, .. }
        ));
        let runs = driver.runs().await;
        assert_eq!(runs.runs.len(), 1);
        assert_eq!(driver.notices(), [started_notice("t1", "th-t1").unwrap()]);
        runs_bridge::kill(driver.paths(), RunId(1)).await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn after_a_restart_an_untracked_run_of_an_ended_task_is_killed() {
        let driver = Driver::new("scheduler-restart-kill-untracked").await;
        let record = advanced(
            driver.task(&driver.fixture.requester, "t1", HOST_PROFILE),
            vec![TaskEvent::Finish(FailureReason::Cancelled.into())],
        );
        driver.seed(vec![record.clone()]);
        let mut scheduler = driver.scheduler();
        let session = driver.session_dir(&scheduler, &record);
        let identity = driver.identity(&driver.fixture.requester);
        start_tagged(
            driver.paths(),
            RunId(1),
            "t1",
            &identity,
            &session,
            "sleep 30",
        )
        .await;
        wait_for(driver.paths(), RunId(1), RunStatus::Running).await;

        scheduler.tick(WORK_NOW + 1).await.unwrap();

        wait_for(driver.paths(), RunId(1), RunStatus::Killed).await;
        assert_eq!(
            driver.replies(),
            [closing("t1", FailureReason::Cancelled.into(), "")]
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn after_a_restart_an_untracked_run_of_an_ended_task_has_its_box_stopped_until_it_stops()
    {
        let driver = Driver::new("scheduler-restart-kill-untracked-box").await;
        let record = advanced(
            driver.task(&driver.fixture.requester, "t1", BOXED_PROFILE),
            vec![
                TaskEvent::Finish(FailureReason::Cancelled.into()),
                TaskEvent::MarkSent,
            ],
        );
        driver.seed(vec![record.clone()]);
        let mut scheduler = driver.scheduler();
        let session = driver.session_dir(&scheduler, &record);
        let identity = driver.identity(&driver.fixture.requester);
        start_tagged(
            driver.paths(),
            RunId(1),
            "t1",
            &identity,
            &session,
            "sleep 30",
        )
        .await;
        wait_for(driver.paths(), RunId(1), RunStatus::Running).await;
        *driver.boxes.runtime().fail_stop.lock().unwrap() = 1;

        scheduler.tick(WORK_NOW + 1).await.unwrap();

        assert_eq!(driver.calls(), box_stop(&scheduler, &record));
        let runs = driver.runs().await;
        assert_eq!(runs.runs[0].status, RunStatus::Running);
        assert!(!scheduler.reattached);

        scheduler.tick(WORK_NOW + 2).await.unwrap();

        assert_eq!(driver.calls(), box_stop(&scheduler, &record));
        wait_for(driver.paths(), RunId(1), RunStatus::Killed).await;
        assert!(scheduler.reattached);
    }

    #[tokio::test]
    #[serial]
    async fn a_task_holding_a_run_with_no_profile_keeps_every_session_from_being_removed() {
        let driver = Driver::new("scheduler-session-unplaceable").await;
        let identity = driver.identity(&driver.fixture.requester);
        runs_bridge::ensure_group(driver.paths(), &identity, 3)
            .await
            .unwrap();
        pause_group(driver.paths(), &identity).await;
        let key = driver.expired_session("th-t1");
        let mut sessions = driver.sessions();
        sessions.evict_expired(t_epoch(WORK_NOW));
        sessions.save().unwrap();
        let next = driver.accepted("t1", BOXED_PROFILE);
        driver.seed(vec![driver.running("t0", "gone", 1), next.clone()]);
        driver.save_input("t1", Vec::new());
        let mut scheduler = driver.scheduler();

        scheduler.sweep_sessions(WORK_NOW).await;

        assert!(driver.calls().is_empty());
        assert!(key.state_dir(&driver.fixture.cache_dir()).exists());
        assert_eq!(driver.sessions().pending_removals().len(), 1);

        scheduler.submit(&next, WORK_NOW).await;

        assert!(driver.calls().is_empty());
        assert!(matches!(
            driver.record("t1").state(),
            TaskState::Accepted { .. }
        ));
        assert_eq!(driver.sessions().pending_removals().len(), 1);
        assert!(driver.replies().is_empty());
    }

    #[tokio::test]
    #[serial]
    async fn after_a_restart_inputs_a_crash_left_staged_are_removed_and_the_task_is_submitted() {
        let driver = Driver::new("scheduler-restart-orphan-inputs").await;
        let identity = driver.identity(&driver.fixture.requester);
        runs_bridge::ensure_group(driver.paths(), &identity, 3)
            .await
            .unwrap();
        pause_group(driver.paths(), &identity).await;
        driver.seed(vec![driver.accepted("t1", HOST_PROFILE)]);
        driver.save_input(
            "t1",
            vec![Part::Text {
                text: "notes".to_string(),
            }],
        );
        let mut scheduler = driver.scheduler();
        let placement = driver.placement(&scheduler, &driver.record("t1"));
        let inputs = placement.area.inputs_dir(&placement.task);
        fs::create_dir_all(&inputs).unwrap();
        fs::write(inputs.join("stale.txt"), "stale").unwrap();

        scheduler.tick(WORK_NOW).await.unwrap();

        assert!(matches!(
            driver.record("t1").state(),
            TaskState::Submitted { .. }
        ));
        assert!(!inputs.join("stale.txt").exists());
        assert!(driver.replies().is_empty());
    }

    #[tokio::test]
    #[serial]
    async fn an_expired_session_has_its_box_and_state_dir_removed() {
        let driver = Driver::new("scheduler-session-expiry").await;
        let key = driver.expired_session("th-old");
        let state_dir = key.state_dir(&driver.fixture.cache_dir());

        driver.scheduler().tick(WORK_NOW).await.unwrap();

        assert_eq!(
            driver.calls(),
            [Call::Remove(key.box_name().as_str().to_string())]
        );
        assert!(!state_dir.exists());
        let sessions = driver.sessions();
        assert!(sessions.pending_removals().is_empty());
        assert!(
            !fs::read_to_string(work_sessions_path(&driver.fixture.cache_dir()))
                .unwrap()
                .contains(key.as_str())
        );
    }

    #[tokio::test]
    #[serial]
    async fn a_box_that_cannot_be_removed_stays_pending_and_is_removed_on_a_later_sweep() {
        let driver = Driver::new("scheduler-session-remove-fails").await;
        let key = driver.expired_session("th-old");
        let state_dir = key.state_dir(&driver.fixture.cache_dir());
        *driver.boxes.runtime().fail_remove.lock().unwrap() = true;
        let mut scheduler = driver.scheduler();

        scheduler.tick(WORK_NOW).await.unwrap();
        assert!(state_dir.exists());
        assert_eq!(driver.sessions().pending_removals().len(), 1);

        scheduler.tick(WORK_NOW + 1).await.unwrap();
        assert_eq!(driver.sessions().pending_removals().len(), 1);

        scheduler
            .tick(WORK_NOW + SESSION_SWEEP_EVERY_SECS)
            .await
            .unwrap();
        let removed = Call::Remove(key.box_name().as_str().to_string());
        assert_eq!(driver.calls(), [removed.clone(), removed]);
        assert!(!state_dir.exists());
        assert!(driver.sessions().pending_removals().is_empty());
    }

    #[tokio::test]
    #[serial]
    async fn a_session_a_running_task_holds_is_removed_only_once_the_task_ends() {
        let driver = Driver::new("scheduler-session-in-use").await;
        let mut scheduler = driver.scheduler();
        scheduler.tick(WORK_NOW).await.unwrap();
        let key = driver.expired_session("th-t1");
        let state_dir = key.state_dir(&driver.fixture.cache_dir());
        let mut sessions = driver.sessions();
        sessions.evict_expired(t_epoch(WORK_NOW));
        sessions.save().unwrap();
        driver.seed(vec![driver.running("t1", HOST_PROFILE, 1)]);
        scheduler
            .tick(WORK_NOW + SESSION_SWEEP_EVERY_SECS)
            .await
            .unwrap();
        assert!(state_dir.exists());

        driver
            .fixture
            .queue()
            .finish(
                "t1",
                FailureReason::Cancelled.into(),
                None,
                WORK_NOW + SESSION_SWEEP_EVERY_SECS,
            )
            .unwrap();
        scheduler
            .tick(WORK_NOW + 2 * SESSION_SWEEP_EVERY_SECS)
            .await
            .unwrap();

        assert!(!state_dir.exists());
        assert!(driver.sessions().pending_removals().is_empty());
    }

    #[tokio::test]
    #[serial]
    async fn a_task_reopening_a_session_still_pending_removal_gets_a_fresh_box() {
        let driver = Driver::new("scheduler-session-reopened").await;
        let identity = driver.identity(&driver.fixture.requester);
        runs_bridge::ensure_group(driver.paths(), &identity, 3)
            .await
            .unwrap();
        pause_group(driver.paths(), &identity).await;
        let key = driver.expired_session("th-t1");
        let mut sessions = driver.sessions();
        sessions.evict_expired(t_epoch(WORK_NOW));
        sessions.resume_or_fresh(
            &identity,
            &parse_hash(&driver.fixture.requester.destination).unwrap(),
            "th-t1",
            t_epoch(WORK_NOW),
        );
        sessions.save().unwrap();
        driver.seed(vec![driver.accepted("t1", BOXED_PROFILE)]);
        driver.save_input("t1", Vec::new());
        let lock_free = lock_free_at_remove(&driver);

        driver.scheduler().tick(WORK_NOW).await.unwrap();

        let name = key.box_name().as_str().to_string();
        let calls = driver.calls();
        assert!(
            matches!(calls.as_slice(), [Call::Remove(removed), Call::Prepare(prepared, _), ..] if *removed == name && *prepared == name),
            "{calls:?}"
        );
        assert_eq!(*lock_free.lock().unwrap(), Some(true));
        assert!(matches!(
            driver.record("t1").state(),
            TaskState::Submitted { .. }
        ));
        assert!(driver.sessions().pending_removals().is_empty());
    }

    #[tokio::test]
    #[serial]
    async fn a_task_whose_old_box_cannot_be_removed_stays_accepted_until_it_is() {
        let driver = Driver::new("scheduler-session-reopened-remove-fails").await;
        let identity = driver.identity(&driver.fixture.requester);
        runs_bridge::ensure_group(driver.paths(), &identity, 3)
            .await
            .unwrap();
        pause_group(driver.paths(), &identity).await;
        let key = driver.expired_session("th-t1");
        let mut sessions = driver.sessions();
        sessions.evict_expired(t_epoch(WORK_NOW));
        sessions.resume_or_fresh(
            &identity,
            &parse_hash(&driver.fixture.requester.destination).unwrap(),
            "th-t1",
            t_epoch(WORK_NOW),
        );
        sessions.save().unwrap();
        let task = driver.accepted("t1", BOXED_PROFILE);
        driver.seed(vec![task.clone()]);
        driver.save_input("t1", Vec::new());
        *driver.boxes.runtime().fail_remove.lock().unwrap() = true;
        let mut scheduler = driver.scheduler();

        scheduler.submit(&task, WORK_NOW).await;

        let name = key.box_name().as_str().to_string();
        assert_eq!(driver.calls(), [Call::Remove(name.clone())]);
        assert!(matches!(
            driver.record("t1").state(),
            TaskState::Accepted { .. }
        ));
        assert!(driver.replies().is_empty());
        assert_eq!(driver.sessions().pending_removals().len(), 1);

        scheduler.submit(&task, WORK_NOW).await;

        let calls = driver.calls();
        assert!(
            matches!(calls.as_slice(), [Call::Remove(removed), Call::Prepare(prepared, _), ..] if *removed == name && *prepared == name),
            "{calls:?}"
        );
        assert!(matches!(
            driver.record("t1").state(),
            TaskState::Submitted { .. }
        ));
        assert!(driver.sessions().pending_removals().is_empty());
    }

    #[tokio::test]
    #[serial]
    async fn a_task_whose_sessions_index_cannot_be_read_fails_and_is_not_retried() {
        let driver = Driver::new("scheduler-session-index-unreadable").await;
        driver.expired_session("th-t1");
        let mut sessions = driver.sessions();
        sessions.evict_expired(t_epoch(WORK_NOW));
        sessions.save().unwrap();
        fs::write(
            work_sessions_path(&driver.fixture.cache_dir()),
            b"{not json",
        )
        .unwrap();
        let task = driver.accepted("t1", BOXED_PROFILE);
        driver.seed(vec![task.clone()]);
        driver.save_input("t1", Vec::new());
        let mut scheduler = driver.scheduler();

        scheduler.submit(&task, WORK_NOW).await;

        assert!(matches!(
            driver.record("t1").state(),
            TaskState::Terminal { .. }
        ));
        let failed = [closing("t1", FailureReason::Error.into(), "")];
        for now in [WORK_NOW + 1, WORK_NOW + 2] {
            scheduler.tick(now).await.unwrap();
            assert_eq!(driver.replies(), failed);
            assert!(driver.calls().is_empty());
        }
    }

    /// Records, inside the next box removal, whether the sessions lock was free.
    fn lock_free_at_remove(driver: &Driver) -> Arc<Mutex<Option<bool>>> {
        let seen = Arc::new(Mutex::new(None));
        let (lock, at_remove) = (Arc::clone(&driver.sessions_lock), Arc::clone(&seen));
        *driver.boxes.runtime().on_remove.lock().unwrap() = Some(Box::new(move || {
            *at_remove.lock().unwrap() = Some(lock.try_lock().is_ok());
        }));
        seen
    }

    #[tokio::test]
    #[serial]
    async fn the_sessions_lock_is_free_while_a_swept_box_is_removed() {
        let driver = Driver::new("scheduler-session-lock").await;
        driver.expired_session("th-old");
        let lock_free = lock_free_at_remove(&driver);

        driver.scheduler().tick(WORK_NOW).await.unwrap();

        assert_eq!(*lock_free.lock().unwrap(), Some(true));
        assert!(driver.sessions().pending_removals().is_empty());
    }

    #[tokio::test]
    #[serial]
    async fn a_session_reopened_before_its_task_starts_is_left_to_that_tasks_submit() {
        let driver = Driver::new("scheduler-session-reopened-sweep").await;
        let key = driver.expired_session("th-t1");
        let mut sessions = driver.sessions();
        sessions.evict_expired(t_epoch(WORK_NOW));
        sessions.resume_or_fresh(
            &driver.identity(&driver.fixture.requester),
            &parse_hash(&driver.fixture.requester.destination).unwrap(),
            "th-t1",
            t_epoch(WORK_NOW),
        );
        sessions.save().unwrap();
        driver.seed(vec![driver.task(
            &driver.fixture.requester,
            "t1",
            BOXED_PROFILE,
        )]);

        driver.scheduler().tick(WORK_NOW).await.unwrap();

        assert!(driver.calls().is_empty());
        assert!(key.state_dir(&driver.fixture.cache_dir()).exists());
        assert_eq!(driver.sessions().pending_removals().len(), 1);
    }

    #[tokio::test]
    #[serial]
    async fn a_task_reopening_a_session_another_task_still_runs_in_waits_for_that_task_to_end() {
        let driver = Driver::new("scheduler-session-reopened-busy").await;
        let identity = driver.identity(&driver.fixture.requester);
        runs_bridge::ensure_group(driver.paths(), &identity, 3)
            .await
            .unwrap();
        pause_group(driver.paths(), &identity).await;
        let key = driver.expired_session("th-t1");
        let mut sessions = driver.sessions();
        sessions.evict_expired(t_epoch(WORK_NOW));
        sessions.save().unwrap();
        let next = advanced(
            TaskRecord::admit(
                "t2".to_string(),
                driver.fixture.requester.identity.clone(),
                driver.fixture.requester.destination.clone(),
                "th-t1".to_string(),
                BOXED_PROFILE.to_string(),
                WORK_NOW,
                None,
            ),
            vec![accept()],
        );
        driver.seed(vec![driver.running("t1", BOXED_PROFILE, 1), next.clone()]);
        driver.save_input("t2", Vec::new());
        let mut scheduler = driver.scheduler();

        scheduler.submit(&next, WORK_NOW).await;

        assert!(driver.calls().is_empty());
        assert!(matches!(
            driver.record("t2").state(),
            TaskState::Accepted { .. }
        ));
        assert_eq!(driver.sessions().pending_removals().len(), 1);
        assert!(driver.replies().is_empty());

        driver
            .fixture
            .queue()
            .finish("t1", FailureReason::Cancelled.into(), None, WORK_NOW)
            .unwrap();
        scheduler.submit(&next, WORK_NOW).await;

        let name = key.box_name().as_str().to_string();
        let calls = driver.calls();
        assert!(
            matches!(calls.as_slice(), [Call::Remove(removed), Call::Prepare(prepared, _), ..] if *removed == name && *prepared == name),
            "{calls:?}"
        );
        assert!(matches!(
            driver.record("t2").state(),
            TaskState::Submitted { .. }
        ));
        assert!(driver.sessions().pending_removals().is_empty());
    }

    /// An `sbx` that keeps its boxes in `boxes` beside it and logs each call to `calls`.
    #[cfg(unix)]
    const SBX_STUB: &str = r#"
echo "$*" >> "$dir/calls"
case "$1" in
ls)
    echo 'SANDBOX STATUS'
    [ -f "$dir/boxes" ] && cat "$dir/boxes"
    exit 0 ;;
rm)
    grep -v "^$3 " "$dir/boxes" > "$dir/boxes.next"
    mv "$dir/boxes.next" "$dir/boxes" ;;
*)
    exit 64 ;;
esac
"#;

    #[cfg(unix)]
    #[tokio::test]
    #[serial]
    async fn an_expired_session_box_is_removed_through_sbx() {
        use crate::testing::EnvVarGuard;
        use std::os::unix::fs::PermissionsExt;

        let driver = Driver::new("scheduler-session-sbx").await;
        let key = driver.expired_session("th-old");
        let name = key.box_name().as_str().to_string();
        let bin = driver.fixture.tmp.path.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let dir = bin.to_str().unwrap();
        let sbx = bin.join("sbx");
        fs::write(
            &sbx,
            format!("#!/bin/sh\ndir={}\n{SBX_STUB}", shell_words::quote(dir)),
        )
        .unwrap();
        fs::set_permissions(&sbx, fs::Permissions::from_mode(0o755)).unwrap();
        // A thread forking while the stub was written can leave a child holding its
        // write fd, so exec fails with ETXTBSY until that child execs; the scheduler's
        // own exec is not retried, so one call here waits that out first.
        let mut attempts = 0;
        loop {
            match std::process::Command::new(&sbx).arg("ls").output() {
                Err(err)
                    if err.kind() == std::io::ErrorKind::ExecutableFileBusy && attempts < 20 =>
                {
                    attempts += 1;
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                done => {
                    done.unwrap();
                    break;
                }
            }
        }
        fs::write(
            bin.join("boxes"),
            format!("{name} stopped\nother running\n"),
        )
        .unwrap();
        let path = std::env::var_os("PATH").unwrap_or_default();
        let mut dirs = vec![bin.clone()];
        dirs.extend(std::env::split_paths(&path));
        let _path = EnvVarGuard::set("PATH", std::env::join_paths(dirs).unwrap());

        driver
            .scheduler_over(Arc::new(Boxes::<SbxRuntime>::default()))
            .tick(WORK_NOW)
            .await
            .unwrap();

        assert_eq!(
            fs::read_to_string(bin.join("boxes")).unwrap(),
            "other running\n"
        );
        let calls = fs::read_to_string(bin.join("calls")).unwrap();
        assert!(
            calls.lines().any(|call| call == format!("rm -f {name}")),
            "{calls}"
        );
        assert!(!key.state_dir(&driver.fixture.cache_dir()).exists());
        assert!(driver.sessions().pending_removals().is_empty());
    }
}
