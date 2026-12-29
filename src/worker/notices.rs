//! What the worker tells about its tasks: a `mesh.task.*` hook and a `[mesh:work]` notice
//! for each change the work queue commits, and the same notices in a session that shares
//! the worker's config without running it. Only validated ids and hashes and the
//! owner's profile name leave here; the task's content, params and thread never do.

use crate::config::MeshConfig;
use crate::config::mesh_config::WORKER_PROFILE_NAME_MAX_CHARS;
use crate::mesh::events::{MeshEvent, MeshHooks};
use crate::mesh::idle::IdleNotify;
use crate::mesh::limits::RefusalReason;
use crate::mesh::message::is_wire_id;
use crate::mesh::notify::{
    Notification, work_worker_accepted, work_worker_arrived, work_worker_artifacts_evicted,
    work_worker_budget_hit, work_worker_finished, work_worker_refused, work_worker_started,
};
use crate::mesh::periodic::{FirstTick, run_periodic};
use crate::mesh::work::artifacts::{EarlyEviction, EvictionObserver};
use crate::mesh::work::budget::tokens_in_window;
use crate::mesh::work::fields::FailureReason;
use crate::mesh::work::queue::{Committed, QueueSnapshot, TransitionObserver, WorkQueue};
use crate::mesh::work::task::{TaskRecord, TaskState, TerminalOutcome, WorkEvent};
use crate::mesh::{MeshPaths, MeshSlot, canonical_hash, display_text, short};

use log::debug;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::ops::ControlFlow;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio_util::sync::CancellationToken;

const WORK_WATCH_EVERY: Duration = Duration::from_secs(2);

/// Where a committing process reports its task changes: the hooks, the notices, or both.
#[derive(Clone)]
pub(crate) struct TaskReports {
    hooks: Option<MeshHooks>,
    notices: Option<Arc<MeshSlot>>,
}

impl TaskReports {
    /// The worker's own reports: the slot's hooks and its notices.
    pub(crate) fn worker(slot: &Arc<MeshSlot>) -> Self {
        Self {
            hooks: Some(slot.hooks()),
            notices: Some(Arc::clone(slot)),
        }
    }

    /// Hooks without notices, for a session that changes the queue on the owner's behalf
    /// and shows the worker's notices through `WorkWatch` instead.
    pub(crate) fn hooks_only(hooks: MeshHooks) -> Self {
        Self {
            hooks: Some(hooks),
            notices: None,
        }
    }

    pub(crate) fn observer(&self) -> TransitionObserver {
        let hooks = self.hooks.clone();
        let notices = self.notices.clone();
        Box::new(move |committed: Committed<'_>| {
            let event = WorkEvent::from(&committed.transition);
            let record = committed.record;
            let Some(task) = facts(record) else {
                debug!(
                    "A work task change was not reported: its record holds an id or hash this node does not pass on"
                );
                return;
            };
            if let Some(hooks) = &hooks
                && let Some(fired) =
                    mesh_event(event, &task, record, committed.queue, committed.now)
            {
                hooks.fire(fired);
            }
            if let Some(slot) = &notices
                && let Some(note) = notice(event, &task, record, committed.queue, committed.now)
            {
                push_notice(slot, &task, note);
            }
        })
    }

    /// Shows one notice per requester whose artifacts went early for the byte cap, with
    /// the count and bytes only. Hooks are not fired.
    pub(crate) fn eviction_observer(&self) -> EvictionObserver {
        let notices = self.notices.clone();
        Box::new(move |evictions: &[EarlyEviction]| {
            let Some(slot) = &notices else {
                return;
            };
            for eviction in evictions {
                let Some(identity) = canonical_hash(&eviction.identity) else {
                    debug!(
                        "An early artifact eviction was not reported: its row names no identity this node passes on"
                    );
                    continue;
                };
                let peer = short(&identity);
                let note = work_worker_artifacts_evicted(peer, eviction.count, eviction.bytes);
                slot.push_idle(IdleNotify::from_peer(
                    note.source,
                    peer.to_string(),
                    note.text,
                ));
            }
        })
    }
}

/// The parts of a record that may leave the queue, each checked.
struct TaskFacts {
    id: String,
    identity: String,
    destination: String,
    /// `None` when the task matched no profile.
    profile: Option<String>,
}

/// `None` unless the id is a wire id and both hashes are canonical, so a record another
/// process wrote cannot put arbitrary text into a hook's env or a notice.
fn facts(record: &TaskRecord) -> Option<TaskFacts> {
    if !is_wire_id(&record.id) {
        return None;
    }
    Some(TaskFacts {
        id: record.id.clone(),
        identity: canonical_hash(&record.requester)?,
        destination: canonical_hash(&record.destination)?,
        profile: display_text(&record.profile, WORKER_PROFILE_NAME_MAX_CHARS),
    })
}

fn outcome(record: &TaskRecord) -> Option<&TerminalOutcome> {
    match record.state() {
        TaskState::Terminal { reply, .. } => Some(reply),
        _ => None,
    }
}

fn duration_ms(record: &TaskRecord, now: u64) -> Option<u64> {
    record
        .started_at()
        .map(|started| now.saturating_sub(started).saturating_mul(1_000))
}

fn mesh_event(
    event: WorkEvent,
    task: &TaskFacts,
    record: &TaskRecord,
    queue: &QueueSnapshot,
    now: u64,
) -> Option<MeshEvent> {
    let id = task.id.clone();
    let identity = task.identity.clone();
    let destination = task.destination.clone();
    let profile = task.profile.clone().unwrap_or_default();
    Some(match event {
        WorkEvent::Admitted => MeshEvent::TaskReceived {
            id,
            identity,
            destination,
            expires_at_secs: record.expires_at_secs,
            queue_depth: queue.depth(),
        },
        WorkEvent::Accepted => MeshEvent::TaskAccepted {
            id,
            identity,
            destination,
            profile,
            session: record.session()?,
            queue_depth: queue.depth(),
        },
        WorkEvent::Started => MeshEvent::TaskStarted {
            id,
            identity,
            destination,
            profile,
            session: record.session(),
        },
        WorkEvent::Finished(_) => match *outcome(record)? {
            TerminalOutcome::Failed(FailureReason::Cancelled) => MeshEvent::TaskCancelled {
                id,
                identity,
                destination,
                profile,
                duration_ms: duration_ms(record, now),
            },
            TerminalOutcome::Answered {} => MeshEvent::TaskFinished {
                id,
                identity,
                destination,
                profile,
                failure: None,
                duration_ms: duration_ms(record, now).unwrap_or(0),
                tokens: record.usage().map_or(0, |usage| usage.tokens),
            },
            TerminalOutcome::Failed(reason) => MeshEvent::TaskFinished {
                id,
                identity,
                destination,
                profile,
                failure: Some(reason),
                duration_ms: duration_ms(record, now).unwrap_or(0),
                tokens: record.usage().map_or(0, |usage| usage.tokens),
            },
            TerminalOutcome::Refused(reason) | TerminalOutcome::BudgetExhausted { reason, .. } => {
                MeshEvent::TaskRefused {
                    id,
                    identity,
                    destination,
                    profile: task.profile.clone(),
                    reason,
                }
            }
        },
        WorkEvent::Requeued
        | WorkEvent::Submitted
        | WorkEvent::CancelRequested
        | WorkEvent::ReplySent
        | WorkEvent::Tombstoned => return None,
    })
}

/// A cancel ends a task without a notice; there is no worker-side cancel notice.
fn notice(
    event: WorkEvent,
    task: &TaskFacts,
    record: &TaskRecord,
    queue: &QueueSnapshot,
    now: u64,
) -> Option<Notification> {
    let peer = short(&task.identity);
    let id = task.id.as_str();
    Some(match event {
        WorkEvent::Admitted => work_worker_arrived(peer, id),
        WorkEvent::Accepted => {
            let position = match record.state() {
                TaskState::Accepted { position, .. } => *position,
                _ => None,
            };
            work_worker_accepted(peer, id, record.session()?, position)
        }
        WorkEvent::Started => work_worker_started(peer, id, task.profile.as_deref()?),
        WorkEvent::Finished(_) => match *outcome(record)? {
            TerminalOutcome::Failed(FailureReason::Cancelled) => return None,
            TerminalOutcome::Answered {} | TerminalOutcome::Failed(_) => {
                work_worker_finished(peer, id)
            }
            TerminalOutcome::BudgetExhausted {
                reason: RefusalReason::TokenCeiling,
                ..
            } => work_worker_budget_hit(
                peer,
                id,
                tokens_in_window(queue.records(), &record.requester, now),
            ),
            TerminalOutcome::Refused(reason) | TerminalOutcome::BudgetExhausted { reason, .. } => {
                work_worker_refused(peer, id, reason)
            }
        },
        WorkEvent::Requeued
        | WorkEvent::Submitted
        | WorkEvent::CancelRequested
        | WorkEvent::ReplySent
        | WorkEvent::Tombstoned => return None,
    })
}

fn push_notice(slot: &MeshSlot, task: &TaskFacts, note: Notification) {
    slot.push_idle(IdleNotify::from_peer(
        note.source,
        short(&task.identity).to_string(),
        note.text,
    ));
}

/// Shows the worker's task notices in a session that shares its config, by reading the
/// queue file every `WORK_WATCH_EVERY`. Hooks are not fired here: the process that
/// committed a change fired them. Dropping it stops the polling.
pub(crate) struct WorkWatch {
    cancel: CancellationToken,
}

impl WorkWatch {
    /// Watches the queue under the session's cache dir only when its config enables a
    /// worker; `None` otherwise.
    pub(crate) fn for_session(mesh: &MeshConfig, slot: Arc<MeshSlot>) -> Option<Self> {
        Self::for_session_every(mesh, slot, WORK_WATCH_EVERY)
    }

    fn for_session_every(mesh: &MeshConfig, slot: Arc<MeshSlot>, every: Duration) -> Option<Self> {
        mesh.worker
            .enabled
            .then(|| Self::start(slot, MeshPaths::from_env().cache_dir, every))
    }

    fn start(slot: Arc<MeshSlot>, cache_dir: PathBuf, every: Duration) -> Self {
        let cancel = CancellationToken::new();
        let watcher = Arc::new(Mutex::new(QueueWatcher::new(slot, cache_dir)));
        tokio::spawn(run_periodic(
            every,
            FirstTick::Run,
            cancel.clone(),
            move || {
                let watcher = Arc::clone(&watcher);
                async move {
                    let read = tokio::task::spawn_blocking(move || watcher.lock().tick(unix_now()));
                    if let Err(err) = read.await {
                        debug!("A work queue notice poll did not finish: {err}");
                    }
                    ControlFlow::Continue(())
                }
            },
        ));
        Self { cancel }
    }
}

impl Drop for WorkWatch {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// How far a task had got at the last poll.
#[derive(Clone, Copy, Default)]
struct Seen {
    accepted: bool,
    started: bool,
    ended: bool,
}

impl Seen {
    fn of(record: &TaskRecord) -> Self {
        Self {
            accepted: record.session().is_some(),
            started: record.started_at().is_some(),
            ended: !record.is_open(),
        }
    }
}

struct QueueWatcher {
    slot: Arc<MeshSlot>,
    cache_dir: PathBuf,
    /// `None` until the first poll, which only takes note of what the queue holds.
    seen: Option<HashMap<String, Seen>>,
}

impl QueueWatcher {
    fn new(slot: Arc<MeshSlot>, cache_dir: PathBuf) -> Self {
        Self {
            slot,
            cache_dir,
            seen: None,
        }
    }

    /// A queue that cannot be read is skipped and the last poll's view kept. Only the
    /// tasks the queue holds now are remembered, so the view is as bounded as the file.
    fn tick(&mut self, now: u64) {
        let snapshot = match WorkQueue::open(&self.cache_dir).and_then(|queue| queue.snapshot()) {
            Ok(snapshot) => snapshot,
            Err(err) => {
                debug!("The work queue could not be read for notices: {err}");
                return;
            }
        };
        let previous = self.seen.take();
        let mut seen = HashMap::with_capacity(snapshot.records().len());
        for record in snapshot.records() {
            if let Some(previous) = &previous {
                self.report(
                    crossed(previous.get(&record.id).copied(), record),
                    record,
                    &snapshot,
                    now,
                );
            }
            seen.insert(record.id.clone(), Seen::of(record));
        }
        self.seen = Some(seen);
    }

    fn report(&self, events: Vec<WorkEvent>, record: &TaskRecord, queue: &QueueSnapshot, now: u64) {
        if events.is_empty() {
            return;
        }
        let Some(task) = facts(record) else {
            debug!(
                "A work task change was not shown: its record holds an id or hash this node does not pass on"
            );
            return;
        };
        for event in events {
            if let Some(note) = notice(event, &task, record, queue, now) {
                push_notice(&self.slot, &task, note);
            }
        }
    }
}

/// The changes a task went through since it was last `prev`, in the order they happen.
/// A task already retired when first seen is not news.
fn crossed(prev: Option<Seen>, record: &TaskRecord) -> Vec<WorkEvent> {
    let mut events = Vec::new();
    let prev = match prev {
        Some(prev) => prev,
        None if matches!(record.state(), TaskState::Tombstone { .. }) => return events,
        None => {
            events.push(WorkEvent::Admitted);
            Seen::default()
        }
    };
    if !prev.accepted && record.session().is_some() {
        events.push(WorkEvent::Accepted);
    }
    if !prev.started && record.started_at().is_some() {
        events.push(WorkEvent::Started);
    }
    if !prev.ended
        && let Some(reply) = outcome(record)
    {
        events.push(WorkEvent::Finished(reply.disposition()));
    }
    events
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hooks::HookEvent;
    use crate::mesh::events::{MESH_HOOK_ENVS, RecordingHookSink, env_value, one_fire};
    use crate::mesh::events::{MeshHookSink, RecordedFire};
    use crate::mesh::notify::NotificationSink;
    use crate::mesh::test_support::{RecordingSink, TempDir};
    use crate::mesh::work::fields::SessionFlag;
    use crate::mesh::work::grant::UsdAmount;
    use crate::mesh::work::input::TaskInput;
    use crate::mesh::work::queue::{CancelBy, QueueError, work_queue_dir};
    use crate::mesh::work::task::{TaskEvent, TaskUsage};
    use crate::testing::CacheDirGuard;
    use crate::worker::owner;
    use crate::worker_run::protocol::WorkerTaskId;
    use serde_json::{Map, json};
    use serial_test::serial;
    use std::collections::BTreeSet;
    use std::fs;

    const NOW: u64 = 1_700_000_000;
    const TASK: &str = "t0001abc";

    fn requester() -> String {
        "ab".repeat(16)
    }

    fn destination() -> String {
        "cd".repeat(16)
    }

    fn record(id: &str) -> TaskRecord {
        TaskRecord::admit(
            id.to_string(),
            requester(),
            destination(),
            "secret-thread-words".to_string(),
            "coding".to_string(),
            NOW,
            Some(NOW + 3_600),
        )
    }

    struct Worker {
        tmp: TempDir,
        slot: Arc<MeshSlot>,
        hooks: Arc<RecordingHookSink>,
        notices: Arc<RecordingSink>,
        queue: WorkQueue,
    }

    impl Worker {
        fn new() -> Self {
            let tmp = TempDir::new("worker-notices");
            let slot = Arc::new(MeshSlot::default());
            let hooks = RecordingHookSink::attach(&slot.hooks());
            let notices = Arc::new(RecordingSink::default());
            slot.set_notifier(Arc::clone(&notices) as Arc<dyn NotificationSink>);
            let queue = WorkQueue::open(&tmp.path)
                .unwrap()
                .with_observer(TaskReports::worker(&slot).observer());
            Self {
                tmp,
                slot,
                hooks,
                notices,
                queue,
            }
        }

        fn admit(&mut self, record: TaskRecord, verdict: Result<(), TerminalOutcome>) {
            self.queue
                .admit_checked(record, NOW, |_| verdict, |_| Ok(()))
                .unwrap()
                .ok();
        }

        fn step(&mut self, event: TaskEvent, now: u64) {
            self.queue.transition(TASK, event, now).unwrap();
        }

        fn lines(&self) -> Vec<String> {
            drained_lines(&self.notices)
        }
    }

    fn drained_lines(sink: &RecordingSink) -> Vec<String> {
        sink.received()
            .drain(..)
            .flat_map(|rendered| rendered.lines())
            .collect()
    }

    fn accept() -> TaskEvent {
        TaskEvent::Accept {
            session: SessionFlag::Resumed,
            position: None,
        }
    }

    fn allowed(event: HookEvent) -> BTreeSet<&'static str> {
        MESH_HOOK_ENVS
            .iter()
            .find(|(known, _)| *known == event)
            .map(|(_, keys)| keys.iter().copied().collect())
            .unwrap()
    }

    /// Drains the sink, asserting it holds exactly `events` in order, each setting only
    /// keys its allow-list row names, and returns their envs.
    fn allowed_fires(worker: &Worker, events: &[HookEvent]) -> Vec<Vec<(&'static str, String)>> {
        let fired = worker.hooks.drain();
        let order: Vec<HookEvent> = fired.iter().map(|(event, _)| *event).collect();
        assert_eq!(order, events, "{fired:?}");
        fired
            .into_iter()
            .map(|(event, envs)| {
                let keys: BTreeSet<&str> = envs.iter().map(|(key, _)| *key).collect();
                assert!(keys.is_subset(&allowed(event)), "{event:?}: {keys:?}");
                envs
            })
            .collect()
    }

    fn one_allowed_fire(worker: &Worker, event: HookEvent) -> Vec<(&'static str, String)> {
        let envs = allowed_fires(worker, &[event]).remove(0);
        assert_eq!(env_value(&envs, "COYOTE_MESH_TASK_ID"), Some(TASK));
        envs
    }

    /// Asserts `envs` is exactly task `id`'s id and hashes plus `rest`, in any order.
    fn assert_task_env(envs: &[(&'static str, String)], id: &str, rest: &[(&str, &str)]) {
        let requester = requester();
        let destination = destination();
        let mut expected = vec![
            ("COYOTE_MESH_TASK_ID", id),
            ("COYOTE_MESH_PEER_IDENTITY", requester.as_str()),
            ("COYOTE_MESH_PEER_DESTINATION", destination.as_str()),
        ];
        expected.extend_from_slice(rest);
        expected.sort_unstable();
        let mut actual: Vec<(&str, &str)> = envs
            .iter()
            .map(|(key, value)| (*key, value.as_str()))
            .collect();
        actual.sort_unstable();
        assert_eq!(actual, expected);
    }

    #[test]
    fn each_transition_fires_exactly_one_matching_hook_and_bookkeeping_fires_none() {
        let mut worker = Worker::new();
        worker.admit(record(TASK), Ok(()));
        let received = one_allowed_fire(&worker, HookEvent::MeshTaskReceived);
        assert_task_env(
            &received,
            TASK,
            &[
                ("COYOTE_MESH_TASK_EXPIRES_AT_SECS", "1700003600"),
                ("COYOTE_MESH_QUEUE_DEPTH", "1"),
            ],
        );

        worker.step(accept(), NOW);
        let accepted = one_allowed_fire(&worker, HookEvent::MeshTaskAccepted);
        assert_task_env(
            &accepted,
            TASK,
            &[
                ("COYOTE_MESH_TASK_PROFILE", "coding"),
                ("COYOTE_MESH_TASK_SESSION", "resumed"),
                ("COYOTE_MESH_QUEUE_DEPTH", "1"),
            ],
        );

        worker.step(TaskEvent::Submit { run_id: 4 }, NOW);
        assert!(worker.hooks.drain().is_empty());

        worker.step(
            TaskEvent::Start {
                started_at: NOW + 1,
            },
            NOW + 1,
        );
        let started = one_allowed_fire(&worker, HookEvent::MeshTaskStarted);
        assert_task_env(
            &started,
            TASK,
            &[
                ("COYOTE_MESH_TASK_PROFILE", "coding"),
                ("COYOTE_MESH_TASK_SESSION", "resumed"),
            ],
        );

        let usage = TaskUsage {
            tokens: 1_200,
            cost_usd: UsdAmount::new(0.1).unwrap(),
            at: NOW + 6,
        };
        worker
            .queue
            .finish(TASK, TerminalOutcome::Answered {}, Some(usage), NOW + 6)
            .unwrap();
        let finished = one_allowed_fire(&worker, HookEvent::MeshTaskFinished);
        assert_task_env(
            &finished,
            TASK,
            &[
                ("COYOTE_MESH_TASK_PROFILE", "coding"),
                ("COYOTE_MESH_TASK_OUTCOME", "answered"),
                ("COYOTE_MESH_TASK_DURATION_MS", "5000"),
                ("COYOTE_MESH_TASK_TOKENS", "1200"),
            ],
        );

        worker.step(TaskEvent::MarkSent, NOW + 7);
        worker.queue.tombstone(TASK, NOW + 7).unwrap();
        assert!(worker.hooks.drain().is_empty());

        let peer = &requester()[..8];
        assert_eq!(
            worker.lines(),
            [
                format!("[mesh:work] {peer} sent task {TASK}"),
                format!("[mesh:work] accepted task {TASK} from {peer} (resumed session)"),
                format!("[mesh:work] started task {TASK} from {peer} with profile \"coding\""),
                format!("[mesh:work] finished task {TASK} from {peer}"),
            ]
        );
    }

    #[test]
    fn a_refused_admission_fires_received_then_refused() {
        let mut worker = Worker::new();
        let mut unmatched = record(TASK);
        unmatched.profile = String::new();
        worker.admit(
            unmatched,
            Err(TerminalOutcome::Refused(RefusalReason::NoProfile)),
        );

        let fired = allowed_fires(
            &worker,
            &[HookEvent::MeshTaskReceived, HookEvent::MeshTaskRefused],
        );
        assert_task_env(
            &fired[0],
            TASK,
            &[
                ("COYOTE_MESH_TASK_EXPIRES_AT_SECS", "1700003600"),
                ("COYOTE_MESH_QUEUE_DEPTH", "0"),
            ],
        );
        assert_task_env(
            &fired[1],
            TASK,
            &[("COYOTE_MESH_TASK_REFUSAL", "no_profile")],
        );
        let peer = &requester()[..8];
        assert_eq!(
            worker.lines(),
            [
                format!("[mesh:work] {peer} sent task {TASK}"),
                format!("[mesh:work] refused task {TASK} from {peer}: no_profile"),
            ]
        );
    }

    #[test]
    fn a_cancel_fires_cancelled_once_and_never_finished() {
        let mut worker = Worker::new();
        worker.admit(record(TASK), Ok(()));
        worker.hooks.drain();
        worker
            .queue
            .request_cancel(TASK, CancelBy::Owner, NOW)
            .unwrap();
        let queued = one_allowed_fire(&worker, HookEvent::MeshTaskCancelled);
        assert_eq!(env_value(&queued, "COYOTE_MESH_TASK_DURATION_MS"), None);

        let mut worker = Worker::new();
        worker.admit(record(TASK), Ok(()));
        worker.step(accept(), NOW);
        worker.step(TaskEvent::Submit { run_id: 2 }, NOW);
        worker.step(TaskEvent::Start { started_at: NOW }, NOW);
        worker.hooks.drain();
        worker.lines();
        worker
            .queue
            .request_cancel(TASK, CancelBy::Owner, NOW + 1)
            .unwrap();
        assert!(worker.hooks.drain().is_empty());
        worker
            .queue
            .finish(TASK, FailureReason::Cancelled.into(), None, NOW + 2)
            .unwrap();
        let running = one_allowed_fire(&worker, HookEvent::MeshTaskCancelled);
        assert_eq!(
            env_value(&running, "COYOTE_MESH_TASK_DURATION_MS"),
            Some("2000")
        );
        assert!(worker.lines().is_empty());
    }

    #[test]
    fn a_run_timeout_fires_finished_with_the_failure() {
        let mut worker = Worker::new();
        worker.admit(record(TASK), Ok(()));
        worker.step(accept(), NOW);
        worker.step(TaskEvent::Submit { run_id: 2 }, NOW);
        worker.step(TaskEvent::Start { started_at: NOW }, NOW);
        worker.hooks.drain();
        worker.lines();

        worker
            .queue
            .finish(TASK, FailureReason::RunTimeout.into(), None, NOW + 3)
            .unwrap();

        let finished = one_allowed_fire(&worker, HookEvent::MeshTaskFinished);
        assert_eq!(
            env_value(&finished, "COYOTE_MESH_TASK_OUTCOME"),
            Some("failed")
        );
        assert_eq!(
            env_value(&finished, "COYOTE_MESH_TASK_FAILURE"),
            Some("run_timeout")
        );
        assert_eq!(env_value(&finished, "COYOTE_MESH_TASK_TOKENS"), Some("0"));
        assert_eq!(
            worker.lines(),
            [format!(
                "[mesh:work] finished task {TASK} from {}",
                &requester()[..8]
            )]
        );
    }

    fn exhausted(reason: RefusalReason) -> TerminalOutcome {
        TerminalOutcome::BudgetExhausted {
            reason,
            retry_after: 600,
        }
    }

    #[test]
    fn a_spent_token_budget_shows_the_budget_notice_and_a_full_queue_the_refusal() {
        let mut worker = Worker::new();
        let mut spent = record("t0000abc");
        spent.record_usage(TaskUsage {
            tokens: 12_000,
            cost_usd: UsdAmount::new(0.0).unwrap(),
            at: NOW - 60,
        });
        worker.queue.seed(vec![spent], NOW);

        worker.admit(record(TASK), Err(exhausted(RefusalReason::TokenCeiling)));
        let fired = allowed_fires(
            &worker,
            &[HookEvent::MeshTaskReceived, HookEvent::MeshTaskRefused],
        );
        assert_task_env(
            &fired[0],
            TASK,
            &[
                ("COYOTE_MESH_TASK_EXPIRES_AT_SECS", "1700003600"),
                ("COYOTE_MESH_QUEUE_DEPTH", "1"),
            ],
        );
        assert_task_env(
            &fired[1],
            TASK,
            &[
                ("COYOTE_MESH_TASK_PROFILE", "coding"),
                ("COYOTE_MESH_TASK_REFUSAL", "token_ceiling"),
            ],
        );
        let peer = &requester()[..8];
        assert_eq!(
            worker.lines()[1],
            format!("[mesh:work] task {TASK} from {peer} hit its token budget after 12000 tokens")
        );

        worker.admit(
            record("t0002abc"),
            Err(exhausted(RefusalReason::WorkQueueFull)),
        );
        let fired = allowed_fires(
            &worker,
            &[HookEvent::MeshTaskReceived, HookEvent::MeshTaskRefused],
        );
        assert_task_env(
            &fired[1],
            "t0002abc",
            &[
                ("COYOTE_MESH_TASK_PROFILE", "coding"),
                ("COYOTE_MESH_TASK_REFUSAL", "work_queue_full"),
            ],
        );
        assert_eq!(
            worker.lines()[1],
            format!("[mesh:work] refused task t0002abc from {peer}: work_queue_full")
        );
    }

    fn assert_silent(worker: &Worker) {
        assert!(worker.hooks.drain().is_empty());
        assert!(worker.lines().is_empty());
    }

    #[test]
    fn early_artifact_evictions_show_one_notice_per_requester_with_only_counts() {
        let worker = Worker::new();
        let observer = TaskReports::worker(&worker.slot).eviction_observer();
        let early = |identity: String, count, bytes| EarlyEviction {
            identity,
            count,
            bytes,
        };

        observer(&[
            early(requester().to_uppercase(), 2, 12),
            early("not-a-hash/../secret.txt".to_string(), 1, 5),
            early(destination(), 1, 8),
        ]);

        let (first, second) = (&requester()[..8], &destination()[..8]);
        assert_eq!(
            worker.lines(),
            [
                format!(
                    "[mesh:work] removed 2 artifact files (12 bytes) of {first} early to keep that user within the artifact byte cap"
                ),
                format!(
                    "[mesh:work] removed 1 artifact file (8 bytes) of {second} early to keep that user within the artifact byte cap"
                ),
            ]
        );
        assert!(worker.hooks.drain().is_empty());
        observer(&[]);
        assert_silent(&worker);
    }

    #[test]
    fn a_failed_commit_fires_nothing() {
        let mut worker = Worker::new();
        worker.admit(record(TASK), Ok(()));
        worker.hooks.drain();
        worker.lines();

        let illegal = worker.queue.transition(TASK, TaskEvent::MarkSent, NOW);
        assert!(
            matches!(illegal, Err(QueueError::Illegal(_))),
            "{illegal:?}"
        );
        assert_silent(&worker);

        let stranger = worker
            .queue
            .request_cancel(TASK, CancelBy::Requester("ef".repeat(16)), NOW);
        assert!(
            matches!(stranger, Err(QueueError::NotRequester { .. })),
            "{stranger:?}"
        );
        assert_silent(&worker);

        let dir = work_queue_dir(&worker.tmp.path);
        fs::remove_dir_all(&dir).unwrap();
        fs::write(&dir, b"").unwrap();
        let unwritable = worker.queue.transition(TASK, accept(), NOW);
        assert!(
            matches!(unwritable, Err(QueueError::Io(_))),
            "{unwritable:?}"
        );
        assert_silent(&worker);
    }

    struct PanickingSink;

    impl MeshHookSink for PanickingSink {
        fn fire(&self, _: HookEvent, _: Vec<(&'static str, String)>, _: Option<String>) {
            panic!("a hook sink failed");
        }
    }

    #[test]
    fn a_panicking_hook_is_caught_and_the_commit_stands() {
        let mut worker = Worker::new();
        worker.slot.hooks().set(Arc::new(PanickingSink));

        worker.admit(record(TASK), Ok(()));
        worker.step(accept(), NOW);

        let snapshot = worker.queue.snapshot().unwrap();
        assert!(matches!(
            snapshot.find(TASK).unwrap().state(),
            TaskState::Accepted { .. }
        ));
    }

    #[test]
    fn a_hostile_task_id_or_requester_fires_nothing_and_shows_nothing() {
        let mut worker = Worker::new();
        let mut non_hex = record("t0009abc");
        non_hex.requester = "zz".repeat(16);
        for hostile in [
            record("t1;rm -rf ~"),
            record("t2\nCOYOTE_MESH_TASK_ID=forged"),
            record(&"x".repeat(10_000)),
            non_hex,
        ] {
            worker.admit(hostile, Ok(()));
        }
        assert_eq!(worker.queue.snapshot().unwrap().records().len(), 4);
        assert_silent(&worker);
    }

    #[test]
    fn no_hook_env_or_notice_carries_the_thread_the_content_or_the_params() {
        let mut worker = Worker::new();
        TaskInput {
            content: "secret-content-words".to_string(),
            params: Map::from_iter([("repo".to_string(), json!("secret-param-words"))]),
            parts: Vec::new(),
        }
        .save(&worker.tmp.path, &WorkerTaskId::parse(TASK).unwrap())
        .unwrap();
        worker.admit(record(TASK), Ok(()));
        worker.step(accept(), NOW);
        worker.step(TaskEvent::Submit { run_id: 1 }, NOW);
        worker.step(TaskEvent::Start { started_at: NOW }, NOW);
        worker.step(TaskEvent::Finish(TerminalOutcome::Answered {}), NOW);

        let fired: Vec<RecordedFire> = worker.hooks.drain();
        assert_eq!(fired.len(), 4);
        let values = fired
            .iter()
            .flat_map(|(_, envs)| envs.iter().map(|(_, v)| v.clone()));
        for text in values.chain(worker.lines()) {
            for secret in ["secret-thread", "secret-content", "secret-param"] {
                assert!(!text.contains(secret), "{text}");
            }
        }
    }

    #[test]
    fn another_session_shows_the_same_notices_and_none_on_its_first_poll() {
        let mut worker = Worker::new();
        worker.admit(record("t0000abc"), Ok(()));
        let watching = Arc::new(MeshSlot::default());
        let shown = Arc::new(RecordingSink::default());
        watching.set_notifier(Arc::clone(&shown) as Arc<dyn NotificationSink>);
        let hooks = RecordingHookSink::attach(&watching.hooks());
        let mut watcher = QueueWatcher::new(Arc::clone(&watching), worker.tmp.path.clone());

        watcher.tick(NOW);
        assert!(drained_lines(&shown).is_empty());
        worker.lines();

        worker.admit(record(TASK), Ok(()));
        worker.step(accept(), NOW);
        worker.step(TaskEvent::Submit { run_id: 1 }, NOW);
        worker.step(TaskEvent::Start { started_at: NOW }, NOW);
        worker.step(TaskEvent::Finish(TerminalOutcome::Answered {}), NOW + 1);
        watcher.tick(NOW + 1);

        let own = worker.lines();
        assert_eq!(own.len(), 4);
        assert_eq!(drained_lines(&shown), own);
        watcher.tick(NOW + 2);
        assert!(drained_lines(&shown).is_empty());
        assert!(hooks.drain().is_empty());
    }

    const TEST_WATCH_EVERY: Duration = Duration::from_millis(10);

    /// Long enough for several polls, so a notice that was going to show has shown.
    async fn quiet_window() {
        tokio::time::sleep(TEST_WATCH_EVERY * 20).await;
    }

    async fn wait_for_lines(sink: &RecordingSink, count: usize) -> Vec<String> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut lines = Vec::new();
        while lines.len() < count {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for {count} notice lines, saw {lines:?}"
            );
            tokio::time::sleep(TEST_WATCH_EVERY).await;
            lines.extend(drained_lines(sink));
        }
        lines
    }

    fn worker_config(enabled: bool) -> MeshConfig {
        let mut mesh = MeshConfig::default();
        mesh.worker.enabled = enabled;
        mesh
    }

    fn admit_into(queue: &mut WorkQueue, record: TaskRecord) {
        queue
            .admit_checked(record, NOW, |_| Ok::<_, TerminalOutcome>(()), |_| Ok(()))
            .unwrap()
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn a_session_watch_shows_the_queue_under_its_cache_dir_until_dropped() {
        let cache = CacheDirGuard::new("worker-notices-watch");
        let mut queue = WorkQueue::open(&cache.root).unwrap();
        admit_into(&mut queue, record("t0000abc"));
        let watching = Arc::new(MeshSlot::default());
        let shown = Arc::new(RecordingSink::default());
        watching.set_notifier(Arc::clone(&shown) as Arc<dyn NotificationSink>);

        let watch =
            WorkWatch::for_session_every(&worker_config(true), watching, TEST_WATCH_EVERY).unwrap();
        quiet_window().await;
        assert!(drained_lines(&shown).is_empty());

        admit_into(&mut queue, record(TASK));
        queue.transition(TASK, accept(), NOW).unwrap();
        let peer = &requester()[..8];
        assert_eq!(
            wait_for_lines(&shown, 2).await,
            [
                format!("[mesh:work] {peer} sent task {TASK}"),
                format!("[mesh:work] accepted task {TASK} from {peer} (resumed session)"),
            ]
        );

        drop(watch);
        quiet_window().await;
        drained_lines(&shown);
        queue
            .transition(TASK, TaskEvent::Submit { run_id: 1 }, NOW)
            .unwrap();
        queue
            .transition(TASK, TaskEvent::Start { started_at: NOW }, NOW)
            .unwrap();
        quiet_window().await;
        assert!(drained_lines(&shown).is_empty());
    }

    #[tokio::test]
    #[serial]
    async fn a_session_watches_only_when_its_config_enables_a_worker() {
        let _cache = CacheDirGuard::new("worker-notices-gate");
        let slot = Arc::new(MeshSlot::default());

        assert!(WorkWatch::for_session(&worker_config(false), Arc::clone(&slot)).is_none());
        assert!(WorkWatch::for_session(&worker_config(true), slot).is_some());
    }

    #[test]
    fn the_owner_cancel_fires_the_cancelled_hook_in_the_committing_process() {
        let worker = Worker::new();
        let mut queue = WorkQueue::open(&worker.tmp.path).unwrap();
        admit_into(&mut queue, record(TASK));
        let session = MeshHooks::default();
        let fired = RecordingHookSink::attach(&session);

        owner::cancel(&worker.tmp.path, TASK, NOW, session).unwrap();

        let envs = one_fire(&fired, HookEvent::MeshTaskCancelled);
        assert_eq!(env_value(&envs, "COYOTE_MESH_TASK_ID"), Some(TASK));
        assert!(worker.hooks.drain().is_empty());
    }
}
