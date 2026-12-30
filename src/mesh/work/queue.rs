//! The worker's durable task queue: every task it holds, its run linkage and the
//! tombstones that dedup a task id after its reply went out. The file is the IPC between
//! processes, so every change re-reads it under `queue.lock` and writes it back before
//! the lock is released.

use crate::mesh::mesh_cache_dir;
use crate::mesh::schema::Remedy;
use crate::mesh::work::constants::{
    WORK_CANCEL_GRACE_SECS, WORK_HELD_MAX, WORK_HELD_MAX_PER_IDENTITY,
};
use crate::mesh::work::fields::FailureReason;
use crate::mesh::work::store::{Unreadable, UnreadableKind, VersionedDoc};
use crate::mesh::work::task::{
    IllegalTransition, TaskEvent, TaskRecord, TaskState, TaskUsage, TerminalOutcome, TerminalReply,
    Transition,
};
use crate::utils::fs::{EXCLUSIVE_LOCK_WAIT, ExclusiveLock, create_private_dir_all};

use anyhow::Context;
use log::{debug, warn};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};

const NOUN: &str = "work queue";

/// Seconds a tombstone keeps its task id from being admitted again.
pub(crate) const WORK_TOMBSTONE_KEEP_SECS: u64 = 7 * 86_400;

/// Seconds a claim on an unsent terminal reply keeps every other sender off it. A send
/// that failed or a sender that crashed leaves the claim behind, so this is also how long
/// the reply waits before it is tried again.
pub(crate) const WORK_REPLY_CLAIM_SECS: u64 = 300;

/// Tombstones accumulate for a week with no bound on admissions, so this is a ceiling
/// on a runaway or hostile file rather than a fit: at a few hundred bytes a task it holds
/// tens of thousands.
pub(crate) const WORK_QUEUE_MAX_BYTES: u64 = 16 * 1024 * 1024;

const QUEUE_DOC: VersionedDoc<QueueDoc> = VersionedDoc::new(
    NOUN,
    NOUN,
    Remedy::UserFile("holds the tasks this worker accepted and the replies it still owes"),
    WORK_QUEUE_MAX_BYTES,
);

#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct QueueDoc {
    pub tasks: Vec<TaskRecord>,
}

impl QueueDoc {
    fn task_mut(&mut self, id: &str) -> Result<&mut TaskRecord, QueueError> {
        self.tasks
            .iter_mut()
            .find(|task| task.id == id)
            .ok_or_else(|| QueueError::NoSuchTask(id.to_string()))
    }

    fn prune(&mut self, now: u64) {
        self.tasks.retain(
            |task| !matches!(task.state(), TaskState::Tombstone { until } if *until <= now),
        );
    }

    fn refuse_held_id(&self, task: &TaskRecord) -> Result<(), QueueError> {
        let Some(held) = self
            .tasks
            .iter()
            .find(|held| held.id.eq_ignore_ascii_case(&task.id))
        else {
            return Ok(());
        };
        Err(if held.id == task.id && held.requester == task.requester {
            QueueError::AlreadyAdmitted {
                task: task.id.clone(),
            }
        } else {
            QueueError::IdTaken {
                task: task.id.clone(),
                held: held.id.clone(),
            }
        })
    }

    /// Tombstones count: they are what a flood of short tasks leaves behind for a week.
    fn refuse_past_held_bounds(&self, requester: &str) -> Result<(), QueueError> {
        if self.tasks.len() >= WORK_HELD_MAX {
            return Err(QueueError::Full {
                limit: WORK_HELD_MAX,
            });
        }
        let own = self
            .tasks
            .iter()
            .filter(|task| task.requester == requester)
            .count();
        if own >= WORK_HELD_MAX_PER_IDENTITY {
            return Err(QueueError::RequesterFull {
                limit: WORK_HELD_MAX_PER_IDENTITY,
            });
        }
        Ok(())
    }
}

/// A queue file that exists but cannot be trusted. The worker refuses to start on it and
/// no mutation overwrites it.
#[derive(Debug)]
pub(crate) struct QueueUnreadable(Unreadable);

impl QueueUnreadable {
    pub(crate) fn kind(&self) -> &UnreadableKind {
        &self.0.kind
    }
}

impl std::fmt::Display for QueueUnreadable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for QueueUnreadable {}

#[derive(Debug)]
pub(crate) enum QueueError {
    Unreadable(QueueUnreadable),
    NoSuchTask(String),
    Illegal(IllegalTransition),
    /// A requester asked to cancel a task another identity sent.
    NotRequester {
        task: String,
    },
    /// The same requester sent the same task id again.
    AlreadyAdmitted {
        task: String,
    },
    /// The id differs from a held one only in ASCII case, which a case-insensitive
    /// filesystem maps to one directory, or it is held for another requester, whose reply
    /// id would collide since it derives from the task id alone.
    IdTaken {
        task: String,
        held: String,
    },
    /// Admitting the task would take the records held, tombstones included, past `limit`.
    Full {
        limit: usize,
    },
    /// Admitting the task would take the records its requester holds, tombstones
    /// included, past `limit`.
    RequesterFull {
        limit: usize,
    },
    /// A reply was settled that the task does not owe: it went out already, or the task
    /// has not ended.
    ReplyNotOwed {
        task: String,
    },
    /// The lock could not be taken or the file could not be written; nothing changed.
    Io(anyhow::Error),
}

impl std::fmt::Display for QueueError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreadable(unreadable) => std::fmt::Display::fmt(unreadable, f),
            Self::NoSuchTask(task) => write!(f, "the work queue holds no task `{task}`"),
            Self::Illegal(illegal) => std::fmt::Display::fmt(illegal, f),
            Self::NotRequester { task } => {
                write!(f, "only the requester of task `{task}` can cancel it")
            }
            Self::AlreadyAdmitted { task } => {
                write!(f, "task `{task}` is already in the work queue")
            }
            Self::IdTaken { task, held } => write!(
                f,
                "task id `{task}` clashes with task `{held}` already in the work queue"
            ),
            Self::Full { limit } => write!(
                f,
                "the work queue already holds {limit} records, as many as it keeps"
            ),
            Self::RequesterFull { limit } => write!(
                f,
                "this requester already holds {limit} records, as many as it keeps"
            ),
            Self::ReplyNotOwed { task } => {
                write!(f, "task `{task}` owes no such reply")
            }
            Self::Io(err) => write!(f, "{err:#}"),
        }
    }
}

impl std::error::Error for QueueError {}

impl From<QueueUnreadable> for QueueError {
    fn from(unreadable: QueueUnreadable) -> Self {
        Self::Unreadable(unreadable)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CancelBy {
    /// The identity hash, hex, of whoever asks; only the task's requester may.
    Requester(String),
    /// The person running the worker, who may cancel any task.
    Owner,
}

/// One committed change as the observer is told it: the task and the queue as the file
/// now holds them, and the moment the commit was stamped with. The `Transition` comes by
/// value, so the `TerminalReply` inside is handed out once.
pub(crate) struct Committed<'a> {
    pub record: &'a TaskRecord,
    pub queue: &'a QueueSnapshot,
    pub transition: Transition,
    pub now: u64,
}

/// Told every committed transition, once each, after the file holds it and the lock is
/// released. A panic inside it is caught and logged, so the commit stands.
pub(crate) type TransitionObserver = Box<dyn for<'a> FnMut(Committed<'a>) + Send>;

pub(crate) fn work_queue_dir(cache_dir: &Path) -> PathBuf {
    mesh_cache_dir(cache_dir).join("work")
}

pub(crate) struct WorkQueue {
    dir: PathBuf,
    observer: Option<TransitionObserver>,
}

impl WorkQueue {
    pub(crate) fn open(cache_dir: &Path) -> Result<Self, QueueUnreadable> {
        Self::open_in(&work_queue_dir(cache_dir))
    }

    /// The queue whose `queue.json` is in `dir`, empty when no file is there.
    pub(crate) fn open_in(dir: &Path) -> Result<Self, QueueUnreadable> {
        let queue = Self {
            dir: dir.to_path_buf(),
            observer: None,
        };
        queue.load()?;
        Ok(queue)
    }

    pub(crate) fn with_observer(mut self, observer: TransitionObserver) -> Self {
        self.observer = Some(observer);
        self
    }

    pub(crate) fn path(&self) -> PathBuf {
        self.dir.join("queue.json")
    }

    /// The lock sits beside the file rather than on it: the file is replaced by rename,
    /// which would leave a lock on the old one.
    fn lock_path(&self) -> PathBuf {
        self.dir.join("queue.lock")
    }

    /// The queue as the file holds it now. Readers take no lock: the file is replaced by
    /// rename, so a read sees one whole version.
    pub(crate) fn snapshot(&self) -> Result<QueueSnapshot, QueueUnreadable> {
        Ok(QueueSnapshot::new(self.load()?.tasks))
    }

    #[cfg(test)]
    pub(crate) fn admit(&mut self, task: TaskRecord, now: u64) -> Result<(), QueueError> {
        self.commit(now, |doc| {
            doc.refuse_held_id(&task)?;
            doc.tasks.push(task);
            Ok(())
        })
    }

    /// Admits `task` and judges it in the same commit, so the verdict is durable before
    /// the task is acknowledged. A held id is refused first, then a task past the held
    /// bounds. `verdict` sees the queue without the new task; when it fails, the task is
    /// admitted already finished with that outcome, which is returned in place of what
    /// `verdict` passes with. When it passes, `stage` runs with the lock still held and
    /// before the file is written; when `stage` fails nothing is admitted and its error
    /// comes back as `Io`. The observer is told the admission, then the finish of a task
    /// admitted already finished.
    pub(crate) fn admit_checked<T>(
        &mut self,
        mut task: TaskRecord,
        now: u64,
        verdict: impl FnOnce(&QueueSnapshot) -> Result<T, TerminalOutcome>,
        stage: impl FnOnce(&T) -> anyhow::Result<()>,
    ) -> Result<Result<T, TerminalOutcome>, QueueError> {
        let observed = self.observer.is_some();
        let id = task.id.clone();
        let (verdict, transitions, queue) = self.commit(now, |doc| {
            doc.refuse_held_id(&task)?;
            doc.refuse_past_held_bounds(&task.requester)?;
            let verdict = verdict(&QueueSnapshot::new(doc.tasks.clone()));
            let mut transitions = vec![Transition::admitted()];
            match &verdict {
                Ok(passed) => {
                    stage(passed).map_err(QueueError::Io)?;
                }
                Err(outcome) => transitions.push(
                    task.apply(TaskEvent::Finish(outcome.clone()))
                        .map_err(QueueError::Illegal)?,
                ),
            }
            doc.tasks.push(task);
            let queue = observed.then(|| QueueSnapshot::new(doc.tasks.clone()));
            Ok((verdict, transitions, queue))
        })?;
        if let Some(queue) = queue {
            self.tell(&queue, &id, transitions, now);
        }
        Ok(verdict)
    }

    /// Writes `records` in one commit, past every bound, for a test that starts on a
    /// crowded queue.
    #[cfg(test)]
    pub(crate) fn seed(&mut self, records: Vec<TaskRecord>, now: u64) {
        self.commit(now, |doc| {
            doc.tasks.extend(records);
            Ok(())
        })
        .unwrap();
    }

    /// The one path a task's state changes by: applies `event`, writes the file, and only
    /// then tells the observer. An illegal event or a failed write changes nothing and
    /// tells nobody.
    pub(crate) fn transition(
        &mut self,
        task: &str,
        event: TaskEvent,
        now: u64,
    ) -> Result<(), QueueError> {
        self.commit_event(task, event, now, |_| Ok(()))
    }

    /// Cancels `task` from any process. A task not yet in the runs group ends
    /// `Failed(Cancelled)` at once; one already submitted goes to `Cancelling` with
    /// `WORK_CANCEL_GRACE_SECS` to stop.
    pub(crate) fn request_cancel(
        &mut self,
        task: &str,
        by: CancelBy,
        now: u64,
    ) -> Result<(), QueueError> {
        let event = TaskEvent::Cancel {
            deadline: now.saturating_add(WORK_CANCEL_GRACE_SECS),
            reason: FailureReason::Cancelled,
        };
        self.commit_event(task, event, now, |record| match &by {
            CancelBy::Requester(identity) if *identity != record.requester => {
                Err(QueueError::NotRequester {
                    task: record.id.clone(),
                })
            }
            CancelBy::Requester(_) | CancelBy::Owner => Ok(()),
        })
    }

    /// Retires a task whose reply went out, keeping its id for `WORK_TOMBSTONE_KEEP_SECS`.
    pub(crate) fn tombstone(&mut self, task: &str, now: u64) -> Result<(), QueueError> {
        let until = now.saturating_add(WORK_TOMBSTONE_KEEP_SECS);
        self.transition(task, TaskEvent::Tombstone { until }, now)
    }

    /// Settles the terminal reply `token` stands for once it went out. Only the reply the
    /// task still owes is settled; any other is refused with `ReplyNotOwed` and nothing
    /// changes. The reply is marked sent and then retired as its own commits, so a crash
    /// between the two leaves it sent and not yet tombstoned.
    pub(crate) fn settle_reply(
        &mut self,
        token: TerminalReply,
        now: u64,
    ) -> Result<(), QueueError> {
        let task = token.task_id();
        self.commit_event(task, TaskEvent::MarkSent, now, |record| {
            match record.pending_reply() {
                Some(owed) if owed.reply_id() == token.reply_id() => Ok(()),
                _ => Err(QueueError::ReplyNotOwed {
                    task: record.id.clone(),
                }),
            }
        })?;
        self.tombstone(task, now)
    }

    /// Drops every task `requester` sent, its tombstones aside, in one commit. No task
    /// moves through a transition, so the observer hears nothing and no reply is owed for
    /// any of them. Returns the tasks dropped.
    pub(crate) fn purge_requester(
        &mut self,
        requester: &str,
        now: u64,
    ) -> Result<Vec<TaskRecord>, QueueError> {
        self.commit(now, |doc| {
            Ok(doc
                .tasks
                .extract_if(.., |task| {
                    task.requester.eq_ignore_ascii_case(requester)
                        && !matches!(task.state(), TaskState::Tombstone { .. })
                })
                .collect())
        })
    }

    /// Ends `task` with `outcome`, writing `usage` onto it in the same commit, so the
    /// budget never counts a run the queue has not finished or misses one it has.
    pub(crate) fn finish(
        &mut self,
        task: &str,
        outcome: TerminalOutcome,
        usage: Option<TaskUsage>,
        now: u64,
    ) -> Result<(), QueueError> {
        self.commit_and_tell(task, now, |doc| {
            let record = doc.task_mut(task)?;
            if let Some(usage) = usage {
                record.record_usage(usage);
            }
            record
                .apply(TaskEvent::Finish(outcome))
                .map_err(QueueError::Illegal)
        })
    }

    /// The unsent terminal reply of `task`, claimed in one commit for the caller to send
    /// (see `TaskRecord::claim_reply`). Every process that sends replies claims through
    /// here, so one reply is not sent by two of them at once.
    pub(crate) fn claim_reply(
        &mut self,
        task: &str,
        now: u64,
    ) -> Result<Option<TerminalReply>, QueueError> {
        self.commit(now, |doc| {
            Ok(doc.task_mut(task)?.claim_reply(now, WORK_REPLY_CLAIM_SECS))
        })
    }

    /// Runs `read` on the queue as the file holds it, with the lock held, so no commit
    /// lands meanwhile. Nothing is written.
    pub(crate) fn read_locked<R>(
        &self,
        read: impl FnOnce(&QueueSnapshot) -> R,
    ) -> Result<R, QueueError> {
        let _lock = self.lock()?;
        Ok(read(&QueueSnapshot::new(self.load()?.tasks)))
    }

    fn commit_event(
        &mut self,
        task: &str,
        event: TaskEvent,
        now: u64,
        allowed: impl FnOnce(&TaskRecord) -> Result<(), QueueError>,
    ) -> Result<(), QueueError> {
        self.commit_and_tell(task, now, |doc| {
            let record = doc.task_mut(task)?;
            allowed(record)?;
            record.apply(event).map_err(QueueError::Illegal)
        })
    }

    /// `commit` for a change to one task, telling the observer once the file holds it.
    /// The queue is copied for the observer only when there is one.
    fn commit_and_tell(
        &mut self,
        task: &str,
        now: u64,
        change: impl FnOnce(&mut QueueDoc) -> Result<Transition, QueueError>,
    ) -> Result<(), QueueError> {
        let observed = self.observer.is_some();
        let (transition, queue) = self.commit(now, |doc| {
            let transition = change(doc)?;
            Ok((
                transition,
                observed.then(|| QueueSnapshot::new(doc.tasks.clone())),
            ))
        })?;
        if let Some(queue) = queue {
            self.tell(&queue, task, vec![transition], now);
        }
        Ok(())
    }

    fn tell(&mut self, queue: &QueueSnapshot, task: &str, transitions: Vec<Transition>, now: u64) {
        let Some(observer) = &mut self.observer else {
            return;
        };
        let Some(record) = queue.find(task) else {
            debug!("A committed task was missing from the queue the observer was handed");
            return;
        };
        for transition in transitions {
            let told = catch_unwind(AssertUnwindSafe(|| {
                observer(Committed {
                    record,
                    queue,
                    transition,
                    now,
                });
            }));
            if told.is_err() {
                warn!("A work queue observer panicked after a commit; the commit stands");
            }
        }
    }

    /// Re-reads the file under the lock, drops expired tombstones, applies `change` and
    /// writes the result. Nothing is written when the file cannot be read or `change`
    /// refuses.
    fn commit<R>(
        &self,
        now: u64,
        change: impl FnOnce(&mut QueueDoc) -> Result<R, QueueError>,
    ) -> Result<R, QueueError> {
        let _lock = self.lock()?;
        let mut doc = self.load()?;
        doc.prune(now);
        let changed = change(&mut doc)?;
        QUEUE_DOC.save(&self.path(), &doc).map_err(QueueError::Io)?;
        Ok(changed)
    }

    fn lock(&self) -> Result<ExclusiveLock, QueueError> {
        create_private_dir_all(&self.dir)
            .with_context(|| format!("Failed to create '{}'", self.dir.display()))
            .map_err(QueueError::Io)?;
        ExclusiveLock::acquire(&self.lock_path(), NOUN, EXCLUSIVE_LOCK_WAIT).map_err(QueueError::Io)
    }

    fn load(&self) -> Result<QueueDoc, QueueUnreadable> {
        Ok(QUEUE_DOC
            .load_fail_closed(&self.path())
            .map_err(QueueUnreadable)?
            .unwrap_or_default())
    }
}

/// The tasks the worker holds at one moment.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct QueueSnapshot {
    records: Vec<TaskRecord>,
}

impl QueueSnapshot {
    pub(crate) fn new(records: Vec<TaskRecord>) -> Self {
        Self { records }
    }

    pub(crate) fn records(&self) -> &[TaskRecord] {
        &self.records
    }

    pub(crate) fn find(&self, id: &str) -> Option<&TaskRecord> {
        self.records.iter().find(|record| record.id == id)
    }

    /// The tasks that have not ended yet, running ones included.
    pub(crate) fn depth(&self) -> usize {
        self.records
            .iter()
            .filter(|record| record.is_open())
            .count()
    }

    /// `(queued, running)` per requester identity hash. Queued is admitted or accepted and
    /// not yet handed to the runs group; running is every state that holds its thread,
    /// cancelling included. An identity with neither is absent.
    pub(crate) fn per_identity(&self) -> BTreeMap<&str, (usize, usize)> {
        let mut counts = BTreeMap::new();
        for record in &self.records {
            let state = record.state();
            let queued = matches!(state, TaskState::Admitted {} | TaskState::Accepted { .. });
            if !queued && !state.occupies_thread() {
                continue;
            }
            let (q, r) = counts.entry(record.requester.as_str()).or_insert((0, 0));
            if queued {
                *q += 1;
            } else {
                *r += 1;
            }
        }
        counts
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::limits::RefusalReason;
    use crate::mesh::message::Disposition;
    use crate::mesh::test_support::TempDir;
    use crate::mesh::work::fields::SessionFlag;
    use crate::mesh::work::task::{TerminalOutcome, WorkEvent, terminal_reply_id};
    use std::fs;
    use std::sync::{Arc, Mutex};

    const NOW: u64 = 1_700_000_000;

    fn alice() -> String {
        "ab".repeat(16)
    }

    fn bob() -> String {
        "ef".repeat(16)
    }

    fn task(id: &str, requester: &str) -> TaskRecord {
        TaskRecord::admit(
            id.to_string(),
            requester.to_string(),
            "cd".repeat(16),
            "thread-1".to_string(),
            "coding".to_string(),
            NOW,
            Some(NOW + 3_600),
        )
    }

    fn accept() -> TaskEvent {
        TaskEvent::Accept {
            session: SessionFlag::Fresh,
            position: Some(0),
        }
    }

    fn cancelled() -> TaskState {
        TaskState::Terminal {
            reply: FailureReason::Cancelled.into(),
            sent: false,
        }
    }

    fn state_of(queue: &WorkQueue, id: &str) -> TaskState {
        queue
            .snapshot()
            .unwrap()
            .records()
            .iter()
            .find(|task| task.id == id)
            .unwrap_or_else(|| panic!("no task {id}"))
            .state()
            .clone()
    }

    fn ids(queue: &WorkQueue) -> Vec<String> {
        let snapshot = queue.snapshot().unwrap();
        snapshot
            .records()
            .iter()
            .map(|task| task.id.clone())
            .collect()
    }

    fn recording(queue: WorkQueue) -> (WorkQueue, Arc<Mutex<Vec<Transition>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let queue = queue.with_observer(Box::new(move |committed: Committed<'_>| {
            sink.lock().unwrap().push(committed.transition);
        }));
        (queue, seen)
    }

    fn unreadable_open(dir: &Path) -> QueueUnreadable {
        match WorkQueue::open_in(dir) {
            Ok(_) => panic!("'{}' must be refused", dir.display()),
            Err(unreadable) => unreadable,
        }
    }

    #[test]
    fn a_queue_reopened_by_another_handle_reads_the_same_snapshot() {
        let tmp = TempDir::new("work-queue-round-trip");
        let mut queue = WorkQueue::open_in(&tmp.path).unwrap();
        queue.admit(task("t1", &alice()), NOW).unwrap();
        queue.admit(task("t2", &bob()), NOW).unwrap();
        queue.transition("t1", accept(), NOW).unwrap();
        queue
            .transition("t1", TaskEvent::Submit { run_id: 4 }, NOW)
            .unwrap();

        let reopened = WorkQueue::open_in(&tmp.path).unwrap();

        assert_eq!(reopened.snapshot().unwrap(), queue.snapshot().unwrap());
        assert_eq!(
            state_of(&reopened, "t1"),
            TaskState::Submitted { run_id: 4 }
        );
        let written: serde_json::Value =
            serde_json::from_slice(&fs::read(queue.path()).unwrap()).unwrap();
        assert_eq!(written["v"], 1);
        assert_eq!(written["tasks"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn an_absent_file_opens_empty_and_open_writes_nothing() {
        let tmp = TempDir::new("work-queue-absent");
        let queue = WorkQueue::open(&tmp.path).unwrap();
        assert_eq!(
            queue.path(),
            tmp.path.join("mesh").join("work").join("queue.json")
        );
        assert!(queue.snapshot().unwrap().records().is_empty());
        assert!(!tmp.path.join("mesh").exists());
    }

    #[test]
    fn purging_a_requester_drops_its_tasks_but_tombstones_and_tells_the_observer_nothing() {
        let tmp = TempDir::new("work-queue-purge");
        let mut queue = WorkQueue::open_in(&tmp.path).unwrap();
        let retired = |id: &str| {
            let mut record = task(id, &alice());
            for event in [
                TaskEvent::Finish(TerminalOutcome::Answered {}),
                TaskEvent::MarkSent,
                TaskEvent::Tombstone { until: NOW + 60 },
            ] {
                record.apply(event).unwrap();
            }
            record
        };
        let mut owed = task("t2", &alice());
        owed.apply(TaskEvent::Finish(TerminalOutcome::Answered {}))
            .unwrap();
        queue.seed(
            vec![
                task("t1", &alice()),
                owed,
                retired("t3"),
                task("t4", &bob()),
            ],
            NOW,
        );
        let (mut queue, seen) = recording(queue);

        let purged = queue
            .purge_requester(&alice().to_ascii_uppercase(), NOW)
            .unwrap();

        let purged: Vec<&str> = purged.iter().map(|task| task.id.as_str()).collect();
        assert_eq!(purged, ["t1", "t2"]);
        assert_eq!(ids(&queue), ["t3", "t4"]);
        assert!(seen.lock().unwrap().is_empty());
        assert!(queue.purge_requester(&alice(), NOW).unwrap().is_empty());
    }

    #[test]
    fn a_corrupt_or_newer_file_is_refused_and_left_byte_identical() {
        for (content, expect_version) in [
            (&b"{\"v\": 1, \"tasks\": ["[..], false),
            (br#"{"v": 1, "tasks": [], "extra": 1}"#, false),
            (br#"{"v": 2, "tasks": []}"#, true),
        ] {
            let tmp = TempDir::new("work-queue-corrupt");
            let path = tmp.path.join("queue.json");
            fs::write(&path, content).unwrap();

            let unreadable = unreadable_open(&tmp.path);

            assert_eq!(
                matches!(unreadable.kind(), UnreadableKind::Version(2)),
                expect_version,
                "{unreadable:?}"
            );
            assert!(
                unreadable.to_string().contains("Fix the file"),
                "{unreadable}"
            );
            assert_eq!(fs::read(&path).unwrap(), content);
        }
    }

    #[test]
    fn a_mutation_on_a_file_gone_bad_refuses_and_leaves_it_whole() {
        let tmp = TempDir::new("work-queue-gone-bad");
        let mut queue = WorkQueue::open_in(&tmp.path).unwrap();
        queue.admit(task("t1", &alice()), NOW).unwrap();
        fs::write(queue.path(), b"not json").unwrap();

        let admitted = queue.admit(task("t2", &alice()), NOW);
        let moved = queue.transition("t1", accept(), NOW);
        let cancel = queue.request_cancel("t1", CancelBy::Owner, NOW);

        for result in [admitted, moved, cancel] {
            assert!(
                matches!(
                    result,
                    Err(QueueError::Unreadable(ref u)) if matches!(u.kind(), UnreadableKind::Unversioned(_))
                ),
                "{result:?}"
            );
        }
        assert_eq!(fs::read(queue.path()).unwrap(), b"not json");
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_queue_file_is_refused_and_kept() {
        use crate::mesh::fsio::CappedReadError;
        let tmp = TempDir::new("work-queue-symlink");
        let target = tmp.path.join("elsewhere.json");
        fs::write(&target, br#"{"v": 1, "tasks": []}"#).unwrap();
        std::os::unix::fs::symlink(&target, tmp.path.join("queue.json")).unwrap();

        let unreadable = unreadable_open(&tmp.path);

        assert!(
            matches!(
                unreadable.kind(),
                UnreadableKind::Read(CappedReadError::Symlink)
            ),
            "{unreadable:?}"
        );
        assert!(
            fs::symlink_metadata(tmp.path.join("queue.json"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read(&target).unwrap(), br#"{"v": 1, "tasks": []}"#);
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial(umask)]
    fn the_queue_file_is_0600_under_any_umask() {
        use std::os::unix::fs::PermissionsExt;
        let _umask = crate::testing::UmaskGuard::zero();
        let tmp = TempDir::new("work-queue-owner-only");
        let mut queue = WorkQueue::open_in(&tmp.path).unwrap();

        queue.admit(task("t1", &alice()), NOW).unwrap();

        let mode = fs::metadata(queue.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn an_illegal_transition_persists_nothing_and_tells_nobody() {
        let tmp = TempDir::new("work-queue-illegal");
        let (mut queue, seen) = recording(WorkQueue::open_in(&tmp.path).unwrap());
        queue.admit(task("t1", &alice()), NOW).unwrap();
        let before = fs::read(queue.path()).unwrap();

        let result = queue.transition("t1", TaskEvent::MarkSent, NOW);

        assert!(matches!(result, Err(QueueError::Illegal(_))), "{result:?}");
        assert_eq!(fs::read(queue.path()).unwrap(), before);
        assert!(seen.lock().unwrap().is_empty());
        let unknown = queue.transition("t9", accept(), NOW);
        assert!(
            matches!(unknown, Err(QueueError::NoSuchTask(ref id)) if id == "t9"),
            "{unknown:?}"
        );
    }

    #[test]
    fn the_observer_is_told_only_after_the_file_holds_the_transition() {
        let tmp = TempDir::new("work-queue-emit-after-commit");
        let dir = tmp.path.clone();
        let persisted = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&persisted);
        let mut queue = WorkQueue::open_in(&tmp.path)
            .unwrap()
            .with_observer(Box::new(move |committed: Committed<'_>| {
                let on_disk = WorkQueue::open_in(&dir).unwrap().snapshot().unwrap();
                sink.lock().unwrap().push((
                    committed.transition.to.clone(),
                    on_disk.records()[0].state().clone(),
                    &on_disk == committed.queue,
                ));
            }));
        queue.admit(task("t1", &alice()), NOW).unwrap();

        queue.transition("t1", accept(), NOW).unwrap();
        queue
            .transition("t1", TaskEvent::Finish(TerminalOutcome::Answered {}), NOW)
            .unwrap();

        let persisted = persisted.lock().unwrap();
        assert_eq!(persisted.len(), 2);
        for (told, on_disk, same_queue) in persisted.iter() {
            assert_eq!(told, on_disk);
            assert!(same_queue);
        }
    }

    #[test]
    fn a_failed_write_persists_nothing_and_tells_nobody() {
        let probe = TempDir::new("work-queue-size-probe");
        let mut sized = WorkQueue::open_in(&probe.path).unwrap();
        let mut small = task("t1", &alice());
        small.thread = String::new();
        sized.admit(small, NOW).unwrap();
        let empty_thread_len = fs::metadata(sized.path()).unwrap().len();

        // A thread padded to just under the cap leaves no room for the longer state a
        // finish writes, so the save is refused after the transition applied.
        let tmp = TempDir::new("work-queue-failed-write");
        let (mut queue, seen) = recording(WorkQueue::open_in(&tmp.path).unwrap());
        let mut padded = task("t1", &alice());
        padded.thread = "x".repeat((WORK_QUEUE_MAX_BYTES - empty_thread_len - 10) as usize);
        queue.admit(padded, NOW).unwrap();
        let before = fs::read(queue.path()).unwrap();

        let result = queue.transition(
            "t1",
            TaskEvent::Finish(TerminalOutcome::BudgetExhausted {
                reason: RefusalReason::TokenCeiling,
                retry_after: 3_600,
            }),
            NOW,
        );

        assert!(matches!(result, Err(QueueError::Io(_))), "{result:?}");
        assert!(seen.lock().unwrap().is_empty());
        assert_eq!(fs::read(queue.path()).unwrap(), before);
        assert_eq!(state_of(&queue, "t1"), TaskState::Admitted {});
    }

    #[test]
    fn a_requester_cannot_cancel_another_identitys_task() {
        let tmp = TempDir::new("work-queue-cancel-refused");
        let (mut queue, seen) = recording(WorkQueue::open_in(&tmp.path).unwrap());
        queue.admit(task("t1", &alice()), NOW).unwrap();
        let before = fs::read(queue.path()).unwrap();

        let result = queue.request_cancel("t1", CancelBy::Requester(bob()), NOW);

        assert!(
            matches!(result, Err(QueueError::NotRequester { ref task }) if task == "t1"),
            "{result:?}"
        );
        assert_eq!(fs::read(queue.path()).unwrap(), before);
        assert!(seen.lock().unwrap().is_empty());
    }

    #[test]
    fn the_requester_and_the_owner_cancel_to_failed_cancelled() {
        let tmp = TempDir::new("work-queue-cancel");
        let (mut queue, seen) = recording(WorkQueue::open_in(&tmp.path).unwrap());
        queue.admit(task("queued", &alice()), NOW).unwrap();
        queue.admit(task("running", &alice()), NOW).unwrap();
        queue.transition("running", accept(), NOW).unwrap();
        queue
            .transition("running", TaskEvent::Submit { run_id: 2 }, NOW)
            .unwrap();
        queue
            .transition("running", TaskEvent::Start { started_at: NOW }, NOW)
            .unwrap();
        seen.lock().unwrap().clear();

        queue
            .request_cancel("queued", CancelBy::Requester(alice()), NOW)
            .unwrap();
        queue
            .request_cancel("running", CancelBy::Owner, NOW)
            .unwrap();

        assert_eq!(state_of(&queue, "queued"), cancelled());
        assert_eq!(
            state_of(&queue, "running"),
            TaskState::Cancelling {
                run_id: 2,
                deadline: NOW + WORK_CANCEL_GRACE_SECS,
                reason: FailureReason::Cancelled,
            }
        );
        queue
            .transition(
                "running",
                TaskEvent::Finish(FailureReason::Cancelled.into()),
                NOW,
            )
            .unwrap();
        assert_eq!(state_of(&queue, "running"), cancelled());
        let seen = seen.lock().unwrap();
        let finished = seen
            .iter()
            .filter(|transition| transition.to == cancelled())
            .count();
        assert_eq!(seen.len(), 3);
        assert_eq!(finished, 2);
    }

    #[test]
    fn two_handles_changing_the_queue_at_once_lose_no_update() {
        const EACH: usize = 10;
        let tmp = TempDir::new("work-queue-contention");
        let mut seed = WorkQueue::open_in(&tmp.path).unwrap();
        for n in 0..EACH {
            seed.admit(task(&format!("c{n}"), &alice()), NOW).unwrap();
            seed.admit(task(&format!("m{n}"), &alice()), NOW).unwrap();
        }

        std::thread::scope(|scope| {
            scope.spawn(|| {
                let mut queue = WorkQueue::open_in(&tmp.path).unwrap();
                for n in 0..EACH {
                    queue
                        .request_cancel(&format!("c{n}"), CancelBy::Requester(alice()), NOW)
                        .unwrap();
                }
            });
            scope.spawn(|| {
                let mut queue = WorkQueue::open_in(&tmp.path).unwrap();
                for n in 0..EACH {
                    queue.transition(&format!("m{n}"), accept(), NOW).unwrap();
                }
            });
        });

        for n in 0..EACH {
            assert_eq!(state_of(&seed, &format!("c{n}")), cancelled());
            assert!(matches!(
                state_of(&seed, &format!("m{n}")),
                TaskState::Accepted { .. }
            ));
        }
    }

    fn sent_and_tombstoned(queue: &mut WorkQueue, id: &str, at: u64) {
        queue.admit(task(id, &alice()), at).unwrap();
        queue
            .transition(id, TaskEvent::Finish(TerminalOutcome::Answered {}), at)
            .unwrap();
        queue.transition(id, TaskEvent::MarkSent, at).unwrap();
        queue.tombstone(id, at).unwrap();
    }

    #[test]
    fn a_tombstone_is_pruned_on_the_first_commit_seven_days_on() {
        let tmp = TempDir::new("work-queue-tombstones");
        let mut queue = WorkQueue::open_in(&tmp.path).unwrap();
        sent_and_tombstoned(&mut queue, "old", NOW);
        sent_and_tombstoned(&mut queue, "new", NOW + 60);
        assert_eq!(
            state_of(&queue, "old"),
            TaskState::Tombstone {
                until: NOW + WORK_TOMBSTONE_KEEP_SECS
            }
        );

        queue
            .admit(task("probe1", &alice()), NOW + WORK_TOMBSTONE_KEEP_SECS - 1)
            .unwrap();
        assert_eq!(ids(&queue), ["old", "new", "probe1"]);

        queue
            .admit(task("probe2", &alice()), NOW + WORK_TOMBSTONE_KEEP_SECS)
            .unwrap();
        assert_eq!(ids(&queue), ["new", "probe1", "probe2"]);
    }

    #[test]
    fn a_held_id_is_refused_by_case_requester_and_tombstone() {
        let tmp = TempDir::new("work-queue-dedup");
        let mut queue = WorkQueue::open_in(&tmp.path).unwrap();
        queue.admit(task("T1", &alice()), NOW).unwrap();
        sent_and_tombstoned(&mut queue, "gone", NOW);

        let same = queue.admit(task("T1", &alice()), NOW);
        assert!(
            matches!(same, Err(QueueError::AlreadyAdmitted { ref task }) if task == "T1"),
            "{same:?}"
        );
        for (id, requester) in [("t1", alice()), ("T1", bob()), ("GONE", bob())] {
            let result = queue.admit(task(id, &requester), NOW);
            assert!(
                matches!(result, Err(QueueError::IdTaken { ref task, .. }) if task == id),
                "{id}: {result:?}"
            );
        }
        let tombstoned = queue.admit(task("gone", &alice()), NOW);
        assert!(
            matches!(tombstoned, Err(QueueError::AlreadyAdmitted { .. })),
            "{tombstoned:?}"
        );
        assert_eq!(ids(&queue), ["T1", "gone"]);
    }

    #[test]
    fn an_unsent_reply_is_handed_out_again_after_a_reopen_under_the_same_id() {
        let tmp = TempDir::new("work-queue-resend");
        let (mut queue, seen) = recording(WorkQueue::open_in(&tmp.path).unwrap());
        queue.admit(task("t1", &alice()), NOW).unwrap();
        queue
            .transition("t1", TaskEvent::Finish(TerminalOutcome::Answered {}), NOW)
            .unwrap();
        assert_eq!(seen.lock().unwrap().len(), 1);
        drop(queue);

        let reopened = WorkQueue::open_in(&tmp.path).unwrap();
        let snapshot = reopened.snapshot().unwrap();
        let resend = snapshot.records()[0].pending_reply().unwrap();

        assert_eq!(resend.reply_id(), terminal_reply_id("t1"));
        assert_eq!(resend.task_id(), "t1");
        assert_eq!(resend.outcome(), &TerminalOutcome::Answered {});

        let mut reopened = reopened;
        reopened.transition("t1", TaskEvent::MarkSent, NOW).unwrap();
        assert!(
            reopened.snapshot().unwrap().records()[0]
                .pending_reply()
                .is_none()
        );
    }

    #[test]
    fn per_identity_counts_queued_and_running_tasks() {
        let tmp = TempDir::new("work-queue-per-identity");
        let mut queue = WorkQueue::open_in(&tmp.path).unwrap();
        for id in ["a1", "a2", "a3", "a4"] {
            queue.admit(task(id, &alice()), NOW).unwrap();
        }
        queue.admit(task("b1", &bob()), NOW).unwrap();
        queue.admit(task("b2", &bob()), NOW).unwrap();
        queue.transition("a2", accept(), NOW).unwrap();
        queue.transition("a3", accept(), NOW).unwrap();
        queue
            .transition("a3", TaskEvent::Submit { run_id: 1 }, NOW)
            .unwrap();
        queue.transition("a4", accept(), NOW).unwrap();
        queue
            .transition("a4", TaskEvent::Submit { run_id: 2 }, NOW)
            .unwrap();
        queue
            .transition("a4", TaskEvent::Start { started_at: NOW }, NOW)
            .unwrap();
        queue.request_cancel("a4", CancelBy::Owner, NOW).unwrap();
        queue.request_cancel("b1", CancelBy::Owner, NOW).unwrap();
        queue.request_cancel("b2", CancelBy::Owner, NOW).unwrap();

        let snapshot = queue.snapshot().unwrap();
        let counts = snapshot.per_identity();

        assert_eq!(
            counts.into_iter().collect::<Vec<_>>(),
            [(alice().as_str(), (2, 2))]
        );
    }

    #[test]
    fn a_snapshot_holds_the_records_it_was_given() {
        let records = vec![task("t1", &alice()), task("t2", &bob())];
        assert_eq!(
            QueueSnapshot::new(records.clone()).records(),
            records.as_slice()
        );
    }

    fn usage() -> TaskUsage {
        TaskUsage {
            tokens: 1_500,
            cost_usd: crate::mesh::work::grant::UsdAmount::new(0.5).unwrap(),
            at: NOW + 60,
        }
    }

    fn record_of(queue: &WorkQueue, id: &str) -> TaskRecord {
        queue
            .snapshot()
            .unwrap()
            .records()
            .iter()
            .find(|task| task.id == id)
            .unwrap()
            .clone()
    }

    #[test]
    fn finish_writes_the_usage_and_the_terminal_state_in_one_commit() {
        let tmp = TempDir::new("work-queue-finish");
        let (mut queue, seen) = recording(WorkQueue::open_in(&tmp.path).unwrap());
        queue.admit(task("t1", &alice()), NOW).unwrap();
        queue.transition("t1", accept(), NOW).unwrap();
        queue
            .transition("t1", TaskEvent::Submit { run_id: 3 }, NOW)
            .unwrap();
        seen.lock().unwrap().clear();

        queue
            .finish("t1", TerminalOutcome::Answered {}, Some(usage()), NOW + 60)
            .unwrap();

        let reopened = WorkQueue::open_in(&tmp.path).unwrap();
        let finished = record_of(&reopened, "t1");
        assert_eq!(finished.usage(), Some(usage()));
        assert_eq!(
            finished.state(),
            &TaskState::Terminal {
                reply: TerminalOutcome::Answered {},
                sent: false,
            }
        );
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(
            seen[0].to,
            TaskState::Terminal {
                reply: TerminalOutcome::Answered {},
                sent: false,
            }
        );
    }

    #[test]
    fn an_illegal_finish_writes_neither_the_usage_nor_the_state() {
        let tmp = TempDir::new("work-queue-finish-illegal");
        let mut queue = WorkQueue::open_in(&tmp.path).unwrap();
        queue.admit(task("t1", &alice()), NOW).unwrap();
        queue
            .transition("t1", TaskEvent::Finish(TerminalOutcome::Answered {}), NOW)
            .unwrap();
        let before = fs::read(queue.path()).unwrap();

        let result = queue.finish("t1", TerminalOutcome::Answered {}, Some(usage()), NOW);

        assert!(matches!(result, Err(QueueError::Illegal(_))), "{result:?}");
        assert_eq!(fs::read(queue.path()).unwrap(), before);
        assert_eq!(record_of(&queue, "t1").usage(), None);
    }

    #[test]
    fn two_handles_claiming_one_reply_get_it_once_until_the_claim_is_old() {
        let tmp = TempDir::new("work-queue-claim");
        let mut first = WorkQueue::open_in(&tmp.path).unwrap();
        let mut second = WorkQueue::open_in(&tmp.path).unwrap();
        first.admit(task("t1", &alice()), NOW).unwrap();
        assert!(first.claim_reply("t1", NOW).unwrap().is_none());
        first
            .transition("t1", TaskEvent::Finish(TerminalOutcome::Answered {}), NOW)
            .unwrap();

        let claimed = first
            .claim_reply("t1", NOW)
            .unwrap()
            .expect("the reply is owed");
        assert_eq!(claimed.outcome(), &TerminalOutcome::Answered {});
        assert!(second.claim_reply("t1", NOW + 1).unwrap().is_none());
        assert!(
            second
                .claim_reply("t1", NOW + WORK_REPLY_CLAIM_SECS)
                .unwrap()
                .is_some()
        );

        second.transition("t1", TaskEvent::MarkSent, NOW).unwrap();
        let much_later = NOW + 10 * WORK_REPLY_CLAIM_SECS;
        assert!(first.claim_reply("t1", much_later).unwrap().is_none());
        assert!(matches!(
            first.claim_reply("t9", NOW),
            Err(QueueError::NoSuchTask(_))
        ));
    }

    fn answered(queue: &mut WorkQueue, id: &str) {
        queue.admit(task(id, &alice()), NOW).unwrap();
        queue
            .transition(id, TaskEvent::Finish(TerminalOutcome::Answered {}), NOW)
            .unwrap();
    }

    #[test]
    fn settling_a_claimed_reply_marks_it_sent_then_tombstones_the_task() {
        let tmp = TempDir::new("work-queue-settle");
        let (mut queue, seen) = recording(WorkQueue::open_in(&tmp.path).unwrap());
        answered(&mut queue, "t1");
        let token = queue.claim_reply("t1", NOW).unwrap().unwrap();
        seen.lock().unwrap().clear();

        queue.settle_reply(token, NOW + 5).unwrap();

        let until = NOW + 5 + WORK_TOMBSTONE_KEEP_SECS;
        assert_eq!(state_of(&queue, "t1"), TaskState::Tombstone { until });
        let seen = seen.lock().unwrap();
        let states: Vec<&TaskState> = seen.iter().map(|transition| &transition.to).collect();
        assert_eq!(
            states,
            [
                &TaskState::Terminal {
                    reply: TerminalOutcome::Answered {},
                    sent: true,
                },
                &TaskState::Tombstone { until },
            ]
        );
    }

    #[test]
    fn a_reply_already_settled_is_refused_and_nothing_changes() {
        let tmp = TempDir::new("work-queue-settle-stale");
        let mut queue = WorkQueue::open_in(&tmp.path).unwrap();
        answered(&mut queue, "t1");
        let first = record_of(&queue, "t1").pending_reply().unwrap();
        let second = record_of(&queue, "t1").pending_reply().unwrap();
        queue.settle_reply(first, NOW).unwrap();
        let before = fs::read(queue.path()).unwrap();

        let again = queue.settle_reply(second, NOW + 1);

        assert!(
            matches!(again, Err(QueueError::ReplyNotOwed { ref task }) if task == "t1"),
            "{again:?}"
        );
        assert_eq!(fs::read(queue.path()).unwrap(), before);
    }

    #[test]
    fn a_reply_this_queue_does_not_owe_is_refused() {
        let other_dir = TempDir::new("work-queue-settle-other");
        let mut other = WorkQueue::open_in(&other_dir.path).unwrap();
        answered(&mut other, "t1");
        answered(&mut other, "t9");
        let tmp = TempDir::new("work-queue-settle-foreign");
        let mut queue = WorkQueue::open_in(&tmp.path).unwrap();
        queue.admit(task("t1", &alice()), NOW).unwrap();
        let before = fs::read(queue.path()).unwrap();

        let unheld = queue.settle_reply(other.claim_reply("t9", NOW).unwrap().unwrap(), NOW);
        let unfinished = queue.settle_reply(other.claim_reply("t1", NOW).unwrap().unwrap(), NOW);

        assert!(
            matches!(unheld, Err(QueueError::NoSuchTask(ref id)) if id == "t9"),
            "{unheld:?}"
        );
        assert!(
            matches!(unfinished, Err(QueueError::ReplyNotOwed { ref task }) if task == "t1"),
            "{unfinished:?}"
        );
        assert_eq!(fs::read(queue.path()).unwrap(), before);
        assert_eq!(state_of(&queue, "t1"), TaskState::Admitted {});
    }

    #[test]
    fn a_failed_stage_admits_nothing_and_a_refused_verdict_skips_the_stage() {
        let tmp = TempDir::new("work-queue-stage");
        let mut queue = WorkQueue::open_in(&tmp.path).unwrap();

        let failed = queue.admit_checked(
            task("t1", &alice()),
            NOW,
            |_| Ok(()),
            |_| anyhow::bail!("disk full"),
        );
        assert!(matches!(failed, Err(QueueError::Io(_))), "{failed:?}");
        assert!(queue.snapshot().unwrap().records().is_empty());

        let refused = queue
            .admit_checked(
                task("t2", &alice()),
                NOW,
                |_| Err::<(), _>(FailureReason::Expired.into()),
                |_| panic!("a refused task is not staged"),
            )
            .unwrap();
        assert_eq!(refused, Err(FailureReason::Expired.into()));
        assert_eq!(ids(&queue), ["t2"]);
    }

    #[test]
    fn an_admission_is_told_once_and_a_refused_one_then_its_finish() {
        let tmp = TempDir::new("work-queue-admit-told");
        let (mut queue, seen) = recording(WorkQueue::open_in(&tmp.path).unwrap());
        queue
            .admit_checked(task("t1", &alice()), NOW, |_| Ok(()), |_| Ok(()))
            .unwrap()
            .unwrap();
        queue
            .admit_checked(
                task("t2", &alice()),
                NOW,
                |_| Err::<(), _>(FailureReason::Expired.into()),
                |_| Ok(()),
            )
            .unwrap()
            .unwrap_err();

        let events: Vec<WorkEvent> = seen.lock().unwrap().iter().map(WorkEvent::from).collect();
        assert_eq!(
            events,
            [
                WorkEvent::Admitted,
                WorkEvent::Admitted,
                WorkEvent::Finished(Disposition::Failed),
            ]
        );
    }

    #[test]
    fn a_panicking_observer_leaves_the_commit_standing_and_hears_the_next() {
        let tmp = TempDir::new("work-queue-observer-panic");
        let calls = Arc::new(Mutex::new(0));
        let counted = Arc::clone(&calls);
        let mut queue = WorkQueue::open_in(&tmp.path)
            .unwrap()
            .with_observer(Box::new(move |_: Committed<'_>| {
                *counted.lock().unwrap() += 1;
                panic!("observer failure");
            }));
        queue.admit(task("t1", &alice()), NOW).unwrap();

        queue.transition("t1", accept(), NOW).unwrap();
        queue
            .request_cancel("t1", CancelBy::Owner, NOW)
            .expect("a commit stands after its observer panicked");

        assert_eq!(state_of(&queue, "t1"), cancelled());
        assert_eq!(*calls.lock().unwrap(), 2);
    }
}
