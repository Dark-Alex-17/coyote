//! One task's lifecycle on the worker, from admission to the tombstone that outlives its
//! terminal reply (spec section 7). `TaskRecord::apply` is the only way a state changes.

use super::constants::WORK_RETRY_AFTER_CAPACITY;
use super::fields::{FailureReason, FieldsRefusal, SessionFlag, is_expired};
use super::grant::UsdAmount;
use crate::mesh::hex_lower;
use crate::mesh::limits::{PeerRefusal, RefusalReason, RefusalWindow};
use crate::mesh::message::Disposition;

use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};
use std::time::Duration;

/// A task the worker holds. Times are Unix seconds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TaskRecord {
    pub id: String,
    /// The requester's identity hash, hex.
    pub requester: String,
    pub destination: String,
    pub thread: String,
    pub profile: String,
    pub admitted_at: u64,
    pub expires_at_secs: Option<u64>,
    state: TaskState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    usage: Option<TaskUsage>,
    /// When a sender last took the unsent terminal reply to send it, so two senders
    /// sharing the queue file do not both send it. A queue file written before this
    /// field existed has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reply_claimed_at: Option<u64>,
    /// The session the task was accepted into, kept past `Accepted` so the states after
    /// it can still name it. A queue file written before this field existed has none.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "opt_session_flag"
    )]
    session: Option<SessionFlag>,
    /// When the run started, kept past `Running` for the same reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    started_at: Option<u64>,
}

impl TaskRecord {
    pub(crate) fn admit(
        id: String,
        requester: String,
        destination: String,
        thread: String,
        profile: String,
        admitted_at: u64,
        expires_at_secs: Option<u64>,
    ) -> Self {
        Self {
            id,
            requester,
            destination,
            thread,
            profile,
            admitted_at,
            expires_at_secs,
            state: TaskState::Admitted {},
            usage: None,
            reply_claimed_at: None,
            session: None,
            started_at: None,
        }
    }

    pub(crate) fn state(&self) -> &TaskState {
        &self.state
    }

    /// Whether the task has not ended yet: queued, running or stopping.
    pub(crate) fn is_open(&self) -> bool {
        !matches!(
            self.state,
            TaskState::Terminal { .. } | TaskState::Tombstone { .. }
        )
    }

    pub(crate) fn session(&self) -> Option<SessionFlag> {
        self.session
    }

    pub(crate) fn started_at(&self) -> Option<u64> {
        self.started_at
    }

    /// The reply a restart still owes: `Some` only for `Terminal` with `sent: false`, under
    /// the reply id the task was first given, so the receiver dedups the resend.
    pub(crate) fn pending_reply(&self) -> Option<TerminalReply> {
        match &self.state {
            TaskState::Terminal { reply, sent: false } => {
                Some(TerminalReply::new(&self.id, reply.clone()))
            }
            _ => None,
        }
    }

    pub(crate) fn usage(&self) -> Option<TaskUsage> {
        self.usage
    }

    pub(crate) fn record_usage(&mut self, usage: TaskUsage) {
        self.usage = Some(usage);
    }

    /// The reply `pending_reply` gives, claimed at `now` for one sender. `None` when no
    /// reply is owed or another claim is less than `ttl` seconds from `now` either way,
    /// so a claim whose sender crashed or failed is taken again once it is that old, and
    /// a clock stepped back does not hold the reply for ever.
    pub(crate) fn claim_reply(&mut self, now: u64, ttl: u64) -> Option<TerminalReply> {
        let reply = self.pending_reply()?;
        if self
            .reply_claimed_at
            .is_some_and(|claimed| claimed.abs_diff(now) < ttl)
        {
            return None;
        }
        self.reply_claimed_at = Some(now);
        Some(reply)
    }

    /// Moves the task to the state `event` leads to, or refuses an event its state does
    /// not take and leaves the record as it was. Entering `Terminal` makes the one
    /// `TerminalReply` the task will ever have owed, for `pending_reply` to hand out.
    pub(crate) fn apply(&mut self, event: TaskEvent) -> Result<Transition, IllegalTransition> {
        use TaskEvent as E;
        use TaskState as S;
        let (mut session, mut run_started) = (self.session, self.started_at);
        let to = match (&self.state, event) {
            (
                S::Admitted {},
                E::Accept {
                    session: flag,
                    position,
                },
            ) => {
                session = Some(flag);
                S::Accepted {
                    session: flag,
                    position,
                }
            }
            (S::Admitted {} | S::Accepted { .. }, E::Cancel { reason, .. }) => S::Terminal {
                reply: reason.into(),
                sent: false,
            },
            (
                S::Admitted {}
                | S::Accepted { .. }
                | S::Submitted { .. }
                | S::Running { .. }
                | S::Cancelling { .. },
                E::Finish(reply),
            ) => S::Terminal { reply, sent: false },
            (S::Accepted { .. }, E::Submit { run_id }) => S::Submitted { run_id },
            (&S::Submitted { run_id }, E::Start { started_at }) => {
                run_started = Some(started_at);
                S::Running { run_id, started_at }
            }
            (
                &S::Submitted { run_id } | &S::Running { run_id, .. },
                E::Cancel { deadline, reason },
            ) => S::Cancelling {
                run_id,
                deadline,
                reason,
            },
            (S::Submitted { .. } | S::Running { .. }, E::Requeue) => S::Accepted {
                session: self.session.unwrap_or(SessionFlag::Resumed),
                position: None,
            },
            (S::Terminal { reply, sent: false }, E::MarkSent) => S::Terminal {
                reply: reply.clone(),
                sent: true,
            },
            (S::Terminal { sent: true, .. }, E::Tombstone { until }) => S::Tombstone { until },
            (from, event) => {
                return Err(IllegalTransition {
                    from: from.clone(),
                    event,
                });
            }
        };
        let from = std::mem::replace(&mut self.state, to.clone());
        self.session = session;
        self.started_at = run_started;
        Ok(Transition { from, to })
    }
}

/// How a task's run looks to a worker that has just restarted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunObserved {
    /// Queued, waiting or running in the runs queue.
    Alive,
    Finished,
    /// Killed on purpose, from the runs queue or by a worker.
    Killed,
    /// Gone from the runs queue, or the run of that id is another task's.
    Missing,
}

/// What restart reconcile does with a task: leave it to the ticks that follow, settle it
/// from the outcome its run left as a finished run is settled, or apply an event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Reconciled {
    Observe,
    Settle,
    Apply(TaskEvent),
}

/// Decides a task left in flight by a previous worker process. A run that is still alive
/// is watched as before. A run that ended with an outcome gets `Settle`: the settle path
/// reads the outcome and applies the stop-wins rule, so a task that was stopping ends with
/// its stop's reason and keeps the outcome's usage. One that ended without an outcome ends
/// the task with its stop's reason, or runs it again when its profile is `restartable` and
/// it has not expired, or else ends it interrupted.
pub(crate) fn reconcile(
    record: &TaskRecord,
    run: RunObserved,
    outcome_present: bool,
    restartable: bool,
    now: u64,
) -> Reconciled {
    use RunObserved as R;
    let stopped = match record.state() {
        TaskState::Submitted { .. } | TaskState::Running { .. } => None,
        TaskState::Cancelling { reason, .. } => Some(*reason),
        _ => return Reconciled::Observe,
    };
    let finish = |reason: FailureReason| Reconciled::Apply(TaskEvent::Finish(reason.into()));
    match (run, stopped) {
        (R::Alive, _) => Reconciled::Observe,
        (R::Finished | R::Missing, _) if outcome_present => Reconciled::Settle,
        (_, Some(reason)) => finish(reason),
        (R::Killed, None) => finish(FailureReason::Cancelled),
        (R::Finished | R::Missing, None)
            if restartable && !is_expired(record.expires_at_secs, now) =>
        {
            Reconciled::Apply(TaskEvent::Requeue)
        }
        (R::Finished | R::Missing, None) => finish(FailureReason::Interrupted),
    }
}

/// What a task's run cost, kept on the record so daily budgets can be summed from the
/// queue store alone. `at` is when the run finished, in Unix seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TaskUsage {
    pub tokens: u64,
    pub cost_usd: UsdAmount,
    pub at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum TaskState {
    /// A struct variant so that an unknown field beside its `kind` is refused, which a
    /// unit variant of an internally tagged enum would let through.
    Admitted {},
    Accepted {
        #[serde(with = "session_flag")]
        session: SessionFlag,
        position: Option<u64>,
    },
    /// Handed to the runs group, waiting for a slot.
    Submitted {
        run_id: u64,
    },
    Running {
        run_id: u64,
        started_at: u64,
    },
    Cancelling {
        run_id: u64,
        deadline: u64,
        /// What the task ends with once its run stops. A file written before this field
        /// existed, and a plain cancel, carry none and read as `cancelled`.
        #[serde(
            default = "cancelled_reason",
            skip_serializing_if = "is_cancelled_reason",
            with = "failure_reason"
        )]
        reason: FailureReason,
    },
    /// `sent` is persisted false before the reply goes out and true after, so a restart
    /// resends an unsent reply under the same id.
    Terminal {
        reply: TerminalOutcome,
        sent: bool,
    },
    Tombstone {
        until: u64,
    },
}

impl TaskState {
    /// The spelling under `kind` on disk.
    pub(crate) fn name(&self) -> &'static str {
        match self {
            Self::Admitted {} => "admitted",
            Self::Accepted { .. } => "accepted",
            Self::Submitted { .. } => "submitted",
            Self::Running { .. } => "running",
            Self::Cancelling { .. } => "cancelling",
            Self::Terminal { .. } => "terminal",
            Self::Tombstone { .. } => "tombstone",
        }
    }

    /// Whether the task holds its thread: tasks sharing a thread run one at a time.
    pub(crate) fn occupies_thread(&self) -> bool {
        match self {
            Self::Submitted { .. } | Self::Running { .. } | Self::Cancelling { .. } => true,
            Self::Admitted {}
            | Self::Accepted { .. }
            | Self::Terminal { .. }
            | Self::Tombstone { .. } => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TaskEvent {
    Accept {
        session: SessionFlag,
        position: Option<u64>,
    },
    Submit {
        run_id: u64,
    },
    Start {
        started_at: u64,
    },
    Cancel {
        deadline: u64,
        reason: FailureReason,
    },
    /// The run died with no outcome after a restart; the task waits for a run again.
    Requeue,
    Finish(TerminalOutcome),
    MarkSent,
    Tombstone {
        until: u64,
    },
}

impl TaskEvent {
    pub(crate) fn name(&self) -> &'static str {
        match self {
            Self::Accept { .. } => "accept",
            Self::Submit { .. } => "submit",
            Self::Start { .. } => "start",
            Self::Cancel { .. } => "cancel",
            Self::Requeue => "requeue",
            Self::Finish(_) => "finish",
            Self::MarkSent => "mark_sent",
            Self::Tombstone { .. } => "tombstone",
        }
    }
}

/// What `TaskRecord::apply` changed.
#[derive(Debug)]
pub(crate) struct Transition {
    pub from: TaskState,
    pub to: TaskState,
}

impl Transition {
    /// A task entering the queue. Admission is not an `apply`, so this is the one
    /// transition from and to `Admitted`.
    pub(crate) fn admitted() -> Self {
        Self {
            from: TaskState::Admitted {},
            to: TaskState::Admitted {},
        }
    }
}

/// An event the task's state does not take; the record is unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IllegalTransition {
    pub from: TaskState,
    pub event: TaskEvent,
}

impl std::fmt::Display for IllegalTransition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "a task in state `{}` cannot take `{}`",
            self.from.name(),
            self.event.name()
        )
    }
}

impl std::error::Error for IllegalTransition {}

/// What happened to a task, as observers are told it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkEvent {
    /// `TaskRecord::admit`, not `apply`, puts a task here.
    Admitted,
    Accepted,
    /// Back to `Accepted` from a run that died with no outcome.
    Requeued,
    Submitted,
    Started,
    CancelRequested,
    Finished(Disposition),
    ReplySent,
    Tombstoned,
}

impl From<&Transition> for WorkEvent {
    /// Read from the state entered: `Accepted` is entered from `Admitted` or, on a
    /// requeue, from a run state, and `sent` tells `Terminal`'s two ways in apart.
    fn from(transition: &Transition) -> Self {
        match &transition.to {
            TaskState::Admitted {} => Self::Admitted,
            TaskState::Accepted { .. }
                if matches!(
                    transition.from,
                    TaskState::Submitted { .. } | TaskState::Running { .. }
                ) =>
            {
                Self::Requeued
            }
            TaskState::Accepted { .. } => Self::Accepted,
            TaskState::Submitted { .. } => Self::Submitted,
            TaskState::Running { .. } => Self::Started,
            TaskState::Cancelling { .. } => Self::CancelRequested,
            TaskState::Terminal { reply, sent: false } => Self::Finished(reply.disposition()),
            TaskState::Terminal { sent: true, .. } => Self::ReplySent,
            TaskState::Tombstone { .. } => Self::Tombstoned,
        }
    }
}

/// How a task ended, the one terminal reply it gets (spec section 7).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum TerminalOutcome {
    Answered {},
    Failed(#[serde(with = "failure_reason")] FailureReason),
    Refused(#[serde(with = "refusal_reason")] RefusalReason),
    BudgetExhausted {
        #[serde(with = "refusal_reason")]
        reason: RefusalReason,
        /// Whole seconds; at least 1 on the wire.
        retry_after: u64,
    },
}

impl TerminalOutcome {
    pub(crate) fn disposition(&self) -> Disposition {
        match self {
            Self::Answered {} => Disposition::Answered,
            Self::Failed(_) => Disposition::Failed,
            Self::Refused(_) => Disposition::Refused,
            Self::BudgetExhausted { .. } => Disposition::BudgetExhausted,
        }
    }

    /// The refusal the reply tells the peer, `None` for an answer or a failure. A plain
    /// refusal has no wait that cures it: it carries the capacity wait for local callers,
    /// and `refusal_reply` leaves any wait off its reply.
    pub(crate) fn peer_refusal(&self) -> Option<PeerRefusal> {
        match *self {
            Self::Answered {} | Self::Failed(_) => None,
            Self::Refused(reason) => Some(PeerRefusal {
                reason,
                retry_after: Duration::from_secs(WORK_RETRY_AFTER_CAPACITY),
                window: window_for(reason),
            }),
            Self::BudgetExhausted {
                reason,
                retry_after,
            } => Some(PeerRefusal {
                reason,
                retry_after: Duration::from_secs(retry_after.max(1)),
                window: window_for(reason),
            }),
        }
    }
}

/// Token and cost ceilings count over the day-long work window; every other reason is
/// capacity, retried within the hour.
fn window_for(reason: RefusalReason) -> RefusalWindow {
    match reason {
        RefusalReason::TokenCeiling | RefusalReason::CostCeiling => RefusalWindow::Day,
        RefusalReason::RateLimited
        | RefusalReason::EnvoyBusy
        | RefusalReason::EnvoyStopping
        | RefusalReason::PeerConcurrency
        | RefusalReason::LoopGuard
        | RefusalReason::WorkQueueFull
        | RefusalReason::NoProfile
        | RefusalReason::InvalidParams => RefusalWindow::Hour,
    }
}

impl From<FailureReason> for TerminalOutcome {
    fn from(reason: FailureReason) -> Self {
        Self::Failed(reason)
    }
}

impl From<FieldsRefusal> for TerminalOutcome {
    fn from(refusal: FieldsRefusal) -> Self {
        Self::Refused(match refusal {
            FieldsRefusal::NoProfile => RefusalReason::NoProfile,
            FieldsRefusal::InvalidParams => RefusalReason::InvalidParams,
        })
    }
}

/// A task's terminal reply, given out once, when the task enters `Terminal`. It is not
/// `Clone`, so one token sends one reply; a resend after a crash reuses the same
/// `reply_id`, which the receiver dedups on.
#[derive(Debug)]
pub(crate) struct TerminalReply {
    task_id: String,
    reply_id: String,
    outcome: TerminalOutcome,
}

impl TerminalReply {
    fn new(task_id: &str, outcome: TerminalOutcome) -> Self {
        Self {
            task_id: task_id.to_string(),
            reply_id: terminal_reply_id(task_id),
            outcome,
        }
    }

    pub(crate) fn task_id(&self) -> &str {
        &self.task_id
    }

    pub(crate) fn reply_id(&self) -> &str {
        &self.reply_id
    }

    pub(crate) fn outcome(&self) -> &TerminalOutcome {
        &self.outcome
    }
}

const ACCEPTED_REPLY_TAG: &str = "accepted";
const TERMINAL_REPLY_TAG: &str = "terminal";
const STARTED_NOTICE_TAG: &str = "started";

pub(crate) fn accepted_reply_id(task_id: &str) -> String {
    reply_id(task_id, ACCEPTED_REPLY_TAG)
}

/// The id of the one reply that closes the task, whatever its outcome.
pub(crate) fn terminal_reply_id(task_id: &str) -> String {
    reply_id(task_id, TERMINAL_REPLY_TAG)
}

/// The id of the progress notice sent once the task's run starts.
pub(crate) fn started_notice_id(task_id: &str) -> String {
    reply_id(task_id, STARTED_NOTICE_TAG)
}

/// The first 16 bytes of SHA-256 over the task id then `tag`, as 32 lowercase hex
/// characters: the width of a message id. Each reply a task gets has its own tag, so a
/// resend of any of them carries the id the first send did.
fn reply_id(task_id: &str, tag: &str) -> String {
    let digest = Sha256::new()
        .chain_update(task_id.as_bytes())
        .chain_update(tag.as_bytes())
        .finalize();
    hex_lower(&digest[..16])
}

/// The value in `all` whose wire spelling is the string read; any other string is an
/// error, so a store holding one is refused rather than read as a default.
fn by_wire_name<'de, D, T>(
    deserializer: D,
    all: &[T],
    as_str: fn(T) -> &'static str,
    what: &str,
) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Copy,
{
    let text = String::deserialize(deserializer)?;
    all.iter()
        .copied()
        .find(|value| as_str(*value) == text)
        .ok_or_else(|| serde::de::Error::custom(format!("unknown {what} `{text}`")))
}

mod failure_reason {
    use super::*;
    use serde::Serializer;

    pub(super) fn serialize<S: Serializer>(
        reason: &FailureReason,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(reason.as_str())
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<FailureReason, D::Error> {
        by_wire_name(
            deserializer,
            &FailureReason::ALL,
            FailureReason::as_str,
            "failure reason",
        )
    }
}

fn cancelled_reason() -> FailureReason {
    FailureReason::Cancelled
}

fn is_cancelled_reason(reason: &FailureReason) -> bool {
    *reason == FailureReason::Cancelled
}

mod refusal_reason {
    use super::*;
    use serde::Serializer;

    pub(super) fn serialize<S: Serializer>(
        reason: &RefusalReason,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(reason.as_str())
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<RefusalReason, D::Error> {
        by_wire_name(
            deserializer,
            &RefusalReason::ALL,
            RefusalReason::as_str,
            "refusal reason",
        )
    }
}

mod session_flag {
    use super::*;
    use serde::Serializer;

    pub(super) fn serialize<S: Serializer>(
        session: &SessionFlag,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(session.as_str())
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<SessionFlag, D::Error> {
        by_wire_name(
            deserializer,
            &[SessionFlag::Fresh, SessionFlag::Resumed],
            SessionFlag::as_str,
            "session",
        )
    }
}

mod opt_session_flag {
    use super::*;
    use serde::Serializer;

    pub(super) fn serialize<S: Serializer>(
        session: &Option<SessionFlag>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match session {
            Some(session) => session_flag::serialize(session, serializer),
            None => serializer.serialize_none(),
        }
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<SessionFlag>, D::Error> {
        session_flag::deserialize(deserializer).map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::marker::PhantomData;

    const TASK_ID: &str = "0123456789abcdef0123456789abcdef";

    fn record() -> TaskRecord {
        TaskRecord::admit(
            TASK_ID.to_string(),
            "ab".repeat(16),
            "cd".repeat(16),
            "thread-1".to_string(),
            "coding".to_string(),
            1_700_000_000,
            Some(1_700_003_600),
        )
    }

    fn in_state(state: TaskState) -> TaskRecord {
        TaskRecord { state, ..record() }
    }

    fn answered() -> TerminalOutcome {
        TerminalOutcome::Answered {}
    }

    fn cancelled() -> TerminalOutcome {
        TerminalOutcome::Failed(FailureReason::Cancelled)
    }

    /// One state of each kind, `Terminal` both before and after its reply is sent.
    fn states() -> Vec<TaskState> {
        vec![
            TaskState::Admitted {},
            TaskState::Accepted {
                session: SessionFlag::Resumed,
                position: Some(2),
            },
            TaskState::Submitted { run_id: 7 },
            TaskState::Running {
                run_id: 7,
                started_at: 100,
            },
            TaskState::Cancelling {
                run_id: 7,
                deadline: 130,
                reason: FailureReason::RunTimeout,
            },
            TaskState::Terminal {
                reply: answered(),
                sent: false,
            },
            TaskState::Terminal {
                reply: answered(),
                sent: true,
            },
            TaskState::Tombstone { until: 900 },
        ]
    }

    fn events() -> Vec<TaskEvent> {
        vec![
            TaskEvent::Accept {
                session: SessionFlag::Fresh,
                position: None,
            },
            TaskEvent::Submit { run_id: 9 },
            TaskEvent::Start { started_at: 200 },
            TaskEvent::Cancel {
                deadline: 230,
                reason: FailureReason::Cancelled,
            },
            TaskEvent::Finish(answered()),
            TaskEvent::MarkSent,
            TaskEvent::Tombstone { until: 1_000 },
            TaskEvent::Requeue,
        ]
    }

    /// The legal transitions, by index into `states()` and `events()`, with the state and
    /// work event each leads to.
    fn legal() -> Vec<(usize, usize, TaskState, WorkEvent)> {
        let states = states();
        let finished = |reply| TaskState::Terminal { reply, sent: false };
        vec![
            (
                0,
                0,
                TaskState::Accepted {
                    session: SessionFlag::Fresh,
                    position: None,
                },
                WorkEvent::Accepted,
            ),
            (
                0,
                3,
                finished(cancelled()),
                WorkEvent::Finished(Disposition::Failed),
            ),
            (
                0,
                4,
                finished(answered()),
                WorkEvent::Finished(Disposition::Answered),
            ),
            (
                1,
                1,
                TaskState::Submitted { run_id: 9 },
                WorkEvent::Submitted,
            ),
            (
                1,
                3,
                finished(cancelled()),
                WorkEvent::Finished(Disposition::Failed),
            ),
            (
                1,
                4,
                finished(answered()),
                WorkEvent::Finished(Disposition::Answered),
            ),
            (
                2,
                2,
                TaskState::Running {
                    run_id: 7,
                    started_at: 200,
                },
                WorkEvent::Started,
            ),
            (
                2,
                3,
                TaskState::Cancelling {
                    run_id: 7,
                    deadline: 230,
                    reason: FailureReason::Cancelled,
                },
                WorkEvent::CancelRequested,
            ),
            (
                2,
                4,
                finished(answered()),
                WorkEvent::Finished(Disposition::Answered),
            ),
            (
                2,
                7,
                TaskState::Accepted {
                    session: SessionFlag::Resumed,
                    position: None,
                },
                WorkEvent::Requeued,
            ),
            (
                3,
                3,
                TaskState::Cancelling {
                    run_id: 7,
                    deadline: 230,
                    reason: FailureReason::Cancelled,
                },
                WorkEvent::CancelRequested,
            ),
            (
                3,
                4,
                finished(answered()),
                WorkEvent::Finished(Disposition::Answered),
            ),
            (
                3,
                7,
                TaskState::Accepted {
                    session: SessionFlag::Resumed,
                    position: None,
                },
                WorkEvent::Requeued,
            ),
            (
                4,
                4,
                finished(answered()),
                WorkEvent::Finished(Disposition::Answered),
            ),
            (5, 5, states[6].clone(), WorkEvent::ReplySent),
            (
                6,
                6,
                TaskState::Tombstone { until: 1_000 },
                WorkEvent::Tombstoned,
            ),
        ]
    }

    #[test]
    fn apply_takes_exactly_the_legal_transitions_and_refuses_the_rest_unchanged() {
        let (states, events, legal) = (states(), events(), legal());
        for (s, state) in states.iter().enumerate() {
            for (e, event) in events.iter().enumerate() {
                let mut task = in_state(state.clone());
                let before = task.clone();
                let result = task.apply(event.clone());
                let case = format!("{state:?} + {event:?}");
                match legal.iter().find(|(ls, le, _, _)| (*ls, *le) == (s, e)) {
                    Some((_, _, to, work_event)) => {
                        let transition = result.unwrap_or_else(|err| panic!("{case}: {err}"));
                        assert_eq!(&transition.from, state, "{case}");
                        assert_eq!(&transition.to, to, "{case}");
                        assert_eq!(task.state(), to, "{case}");
                        assert_eq!(WorkEvent::from(&transition), *work_event, "{case}");
                    }
                    None => {
                        assert_eq!(
                            result.unwrap_err(),
                            IllegalTransition {
                                from: state.clone(),
                                event: event.clone(),
                            },
                            "{case}"
                        );
                        assert_eq!(task, before, "{case}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_reply_is_owed_from_entering_terminal_until_it_is_sent() {
        let (states, events) = (states(), events());
        for (s, e, to, _) in legal() {
            let mut after = in_state(states[s].clone());
            after.apply(events[e].clone()).unwrap();
            let owed = matches!(to, TaskState::Terminal { sent: false, .. });
            assert_eq!(
                after.pending_reply().is_some(),
                owed,
                "{:?} + {:?}",
                states[s],
                events[e]
            );
        }
    }

    #[test]
    fn a_late_cancel_can_still_end_answered() {
        let mut task = in_state(TaskState::Cancelling {
            run_id: 7,
            deadline: 130,
            reason: FailureReason::Cancelled,
        });
        let transition = task.apply(TaskEvent::Finish(answered())).unwrap();
        assert_eq!(
            WorkEvent::from(&transition),
            WorkEvent::Finished(Disposition::Answered)
        );
    }

    #[test]
    fn a_full_lifecycle_yields_one_reply_with_the_pinned_id() {
        let mut task = record();
        let mut replies = Vec::new();
        for event in [
            TaskEvent::Accept {
                session: SessionFlag::Fresh,
                position: Some(0),
            },
            TaskEvent::Submit { run_id: 3 },
            TaskEvent::Start { started_at: 10 },
            TaskEvent::Finish(answered()),
            TaskEvent::MarkSent,
            TaskEvent::Tombstone { until: 99 },
        ] {
            let owed = task.pending_reply().is_some();
            task.apply(event).unwrap();
            if !owed {
                replies.extend(task.pending_reply());
            }
        }
        assert_eq!(task.state(), &TaskState::Tombstone { until: 99 });
        let [reply] = replies.as_slice() else {
            panic!("one reply per task, got {replies:?}");
        };
        assert_eq!(reply.task_id(), TASK_ID);
        assert_eq!(reply.reply_id(), "f7926c400dbce934ea4f9735b2af8898");
        assert_eq!(reply.outcome(), &answered());
    }

    #[test]
    fn the_reply_id_depends_only_on_the_task_id() {
        assert_eq!(terminal_reply_id(TASK_ID), terminal_reply_id(TASK_ID));
        assert_ne!(terminal_reply_id(TASK_ID), terminal_reply_id("other"));
        assert_eq!(terminal_reply_id("other").len(), 32);
    }

    #[test]
    fn the_started_notice_id_is_stable_and_apart_from_every_reply_id() {
        assert_eq!(started_notice_id(TASK_ID), started_notice_id(TASK_ID));
        assert_ne!(started_notice_id(TASK_ID), started_notice_id("other"));
        assert_ne!(started_notice_id(TASK_ID), terminal_reply_id(TASK_ID));
        assert_ne!(started_notice_id(TASK_ID), accepted_reply_id(TASK_ID));
        assert_eq!(started_notice_id(TASK_ID).len(), 32);
    }

    trait NotClone {
        const IS_CLONE: bool = false;
    }

    struct CloneProbe<T>(PhantomData<T>);

    impl<T> NotClone for CloneProbe<T> {}

    // An inherent const wins over the trait's only when its bound holds.
    impl<T: Clone> CloneProbe<T> {
        const IS_CLONE: bool = true;
    }

    #[test]
    fn a_terminal_reply_cannot_be_cloned() {
        let clone_flags = [
            CloneProbe::<TerminalOutcome>::IS_CLONE,
            CloneProbe::<TerminalReply>::IS_CLONE,
            CloneProbe::<Transition>::IS_CLONE,
        ];
        assert_eq!(clone_flags, [true, false, false]);
    }

    #[test]
    fn only_a_task_in_the_runs_group_occupies_its_thread() {
        for state in states() {
            let expected = matches!(
                state,
                TaskState::Submitted { .. }
                    | TaskState::Running { .. }
                    | TaskState::Cancelling { .. }
            );
            assert_eq!(state.occupies_thread(), expected, "{state:?}");
        }
    }

    #[test]
    fn each_outcome_has_its_spec_disposition() {
        for (outcome, wire) in [
            (answered(), "answered"),
            (cancelled(), "failed"),
            (
                TerminalOutcome::Refused(RefusalReason::NoProfile),
                "refused",
            ),
            (
                TerminalOutcome::BudgetExhausted {
                    reason: RefusalReason::WorkQueueFull,
                    retry_after: 600,
                },
                "budget_exhausted",
            ),
        ] {
            assert_eq!(outcome.disposition().wire_name(), wire, "{outcome:?}");
        }
    }

    #[test]
    fn ceilings_are_refused_for_the_day_and_capacity_for_the_hour() {
        for reason in RefusalReason::ALL {
            let expected = match reason {
                RefusalReason::TokenCeiling | RefusalReason::CostCeiling => RefusalWindow::Day,
                _ => RefusalWindow::Hour,
            };
            let refusal = TerminalOutcome::BudgetExhausted {
                reason,
                retry_after: 3_600,
            }
            .peer_refusal()
            .unwrap();
            assert_eq!(
                refusal,
                PeerRefusal {
                    reason,
                    retry_after: Duration::from_secs(3_600),
                    window: expected,
                },
                "{reason:?}"
            );
        }
        for reason in [RefusalReason::WorkQueueFull, RefusalReason::PeerConcurrency] {
            assert_eq!(window_for(reason), RefusalWindow::Hour, "{reason:?}");
        }
        for reason in [RefusalReason::TokenCeiling, RefusalReason::CostCeiling] {
            assert_eq!(window_for(reason), RefusalWindow::Day, "{reason:?}");
        }
    }

    #[test]
    fn a_zero_retry_after_is_told_as_one_second() {
        let refusal = TerminalOutcome::BudgetExhausted {
            reason: RefusalReason::TokenCeiling,
            retry_after: 0,
        }
        .peer_refusal()
        .unwrap();
        assert_eq!(refusal.retry_after, Duration::from_secs(1));
    }

    #[test]
    fn a_plain_refusal_waits_the_capacity_retry_and_answers_and_failures_refuse_nothing() {
        assert_eq!(
            TerminalOutcome::Refused(RefusalReason::InvalidParams).peer_refusal(),
            Some(PeerRefusal {
                reason: RefusalReason::InvalidParams,
                retry_after: Duration::from_secs(WORK_RETRY_AFTER_CAPACITY),
                window: RefusalWindow::Hour,
            })
        );
        assert_eq!(answered().peer_refusal(), None);
        for reason in FailureReason::ALL {
            assert_eq!(TerminalOutcome::Failed(reason).peer_refusal(), None);
        }
    }

    #[test]
    fn check_errors_convert_to_outcomes() {
        assert_eq!(
            TerminalOutcome::from(FieldsRefusal::NoProfile),
            TerminalOutcome::Refused(RefusalReason::NoProfile)
        );
        assert_eq!(
            TerminalOutcome::from(FieldsRefusal::InvalidParams),
            TerminalOutcome::Refused(RefusalReason::InvalidParams)
        );
        assert_eq!(
            TerminalOutcome::from(FailureReason::Expired),
            TerminalOutcome::Failed(FailureReason::Expired)
        );
    }

    fn outcomes() -> Vec<TerminalOutcome> {
        let mut outcomes = vec![answered()];
        outcomes.extend(FailureReason::ALL.map(TerminalOutcome::Failed));
        outcomes.extend(RefusalReason::ALL.map(TerminalOutcome::Refused));
        outcomes.extend(
            RefusalReason::ALL.map(|reason| TerminalOutcome::BudgetExhausted {
                reason,
                retry_after: 600,
            }),
        );
        outcomes
    }

    #[test]
    fn a_record_in_every_state_round_trips() {
        let terminal = outcomes()
            .into_iter()
            .map(|reply| TaskState::Terminal { reply, sent: false });
        for state in states().into_iter().chain(terminal) {
            let task = in_state(state.clone());
            let value = serde_json::to_value(&task).unwrap();
            assert_eq!(value["state"]["kind"], state.name(), "{value}");
            assert_eq!(serde_json::from_value::<TaskRecord>(value).unwrap(), task);
        }
    }

    #[test]
    fn a_record_is_written_in_its_pinned_layout() {
        let task = in_state(TaskState::Terminal {
            reply: TerminalOutcome::BudgetExhausted {
                reason: RefusalReason::TokenCeiling,
                retry_after: 3_600,
            },
            sent: false,
        });
        assert_eq!(
            serde_json::to_value(&task).unwrap(),
            json!({
                "id": TASK_ID,
                "requester": "ab".repeat(16),
                "destination": "cd".repeat(16),
                "thread": "thread-1",
                "profile": "coding",
                "admitted_at": 1_700_000_000,
                "expires_at_secs": 1_700_003_600,
                "state": {
                    "kind": "terminal",
                    "reply": {"budget_exhausted": {"reason": "token_ceiling", "retry_after": 3_600}},
                    "sent": false
                }
            })
        );
        let accepted = in_state(TaskState::Accepted {
            session: SessionFlag::Resumed,
            position: None,
        });
        assert_eq!(
            serde_json::to_value(&accepted).unwrap()["state"],
            json!({"kind": "accepted", "session": "resumed", "position": null})
        );
        let failed = in_state(TaskState::Terminal {
            reply: cancelled(),
            sent: true,
        });
        assert_eq!(
            serde_json::to_value(&failed).unwrap()["state"]["reply"],
            json!({"failed": "cancelled"})
        );
    }

    fn rejected(edit: impl FnOnce(&mut Value)) -> String {
        let mut value = serde_json::to_value(in_state(TaskState::Terminal {
            reply: answered(),
            sent: false,
        }))
        .unwrap();
        edit(&mut value);
        match serde_json::from_value::<TaskRecord>(value.clone()) {
            Ok(task) => panic!("{value} must be refused, read {task:?}"),
            Err(err) => err.to_string(),
        }
    }

    #[test]
    fn unknown_fields_are_refused_at_every_level() {
        rejected(|v| v["extra"] = json!(1));
        rejected(|v| v["v"] = json!(1));
        rejected(|v| v["state"]["extra"] = json!(1));
        rejected(|v| v["state"] = json!({"kind": "admitted", "extra": 1}));
        rejected(|v| v["state"] = json!({"kind": "submitted", "run_id": 1, "extra": 1}));
        rejected(|v| v["state"]["reply"] = json!({"answered": {"extra": 1}}));
        rejected(|v| {
            v["state"]["reply"] = json!({"budget_exhausted": {"reason": "token_ceiling", "retry_after": 1, "extra": 1}})
        });
    }

    #[test]
    fn unknown_names_are_refused_not_defaulted() {
        let err = rejected(|v| v["state"]["reply"] = json!({"failed": "timeout"}));
        assert!(err.contains("unknown failure reason `timeout`"), "{err}");
        let err = rejected(|v| v["state"]["reply"] = json!({"refused": "Busy"}));
        assert!(err.contains("unknown refusal reason `Busy`"), "{err}");
        let err = rejected(|v| {
            v["state"]["reply"] =
                json!({"budget_exhausted": {"reason": "ceiling", "retry_after": 1}})
        });
        assert!(err.contains("unknown refusal reason `ceiling`"), "{err}");
        let err = rejected(|v| {
            v["state"] = json!({"kind": "accepted", "session": "stale", "position": null})
        });
        assert!(err.contains("unknown session `stale`"), "{err}");
        rejected(|v| v["state"]["kind"] = json!("queued"));
        rejected(|v| v["state"]["reply"] = json!({"escalated": {}}));
        rejected(|v| v["state"]["reply"] = json!({"failed": 3}));
    }

    #[test]
    fn an_illegal_transition_names_the_state_and_event() {
        let err = in_state(TaskState::Tombstone { until: 1 })
            .apply(TaskEvent::MarkSent)
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "a task in state `tombstone` cannot take `mark_sent`"
        );
    }

    #[test]
    fn usage_round_trips_and_a_record_without_it_still_reads() {
        let bare = record();
        let value = serde_json::to_value(&bare).unwrap();
        assert!(value.get("usage").is_none(), "{value}");
        let read: TaskRecord = serde_json::from_value(value).unwrap();
        assert_eq!(read, bare);
        assert_eq!(read.usage(), None);

        let usage = TaskUsage {
            tokens: 1_200,
            cost_usd: UsdAmount::new(0.25).unwrap(),
            at: 1_700_000_500,
        };
        let mut used = record();
        used.record_usage(usage);
        let value = serde_json::to_value(&used).unwrap();
        assert_eq!(
            value["usage"],
            json!({"tokens": 1_200, "cost_usd": 0.25, "at": 1_700_000_500})
        );
        let read: TaskRecord = serde_json::from_value(value).unwrap();
        assert_eq!(read.usage(), Some(usage));

        let mut value = serde_json::to_value(&used).unwrap();
        value["usage"]["extra"] = json!(1);
        assert!(serde_json::from_value::<TaskRecord>(value).is_err());
        let mut value = serde_json::to_value(&used).unwrap();
        value["usage"]["cost_usd"] = json!(-1.0);
        assert!(serde_json::from_value::<TaskRecord>(value).is_err());
    }

    #[test]
    fn a_reply_claim_is_given_once_until_it_is_old_and_survives_a_reload() {
        const NOW: u64 = 1_700_000_000;
        const TTL: u64 = 300;
        let mut waiting = record();
        assert!(waiting.claim_reply(NOW, TTL).is_none());

        let mut finished = in_state(TaskState::Terminal {
            reply: TerminalOutcome::Answered {},
            sent: false,
        });
        let claimed = finished
            .claim_reply(NOW, TTL)
            .expect("an unsent reply is claimed");
        assert_eq!(claimed.task_id(), TASK_ID);
        assert_eq!(claimed.reply_id(), terminal_reply_id(TASK_ID));
        assert!(finished.claim_reply(NOW + TTL - 1, TTL).is_none());
        assert!(finished.claim_reply(NOW - TTL + 1, TTL).is_none());

        let value = serde_json::to_value(&finished).unwrap();
        assert_eq!(value["reply_claimed_at"], json!(NOW));
        let mut reloaded: TaskRecord = serde_json::from_value(value).unwrap();
        assert!(reloaded.claim_reply(NOW + 1, TTL).is_none());
        assert!(reloaded.claim_reply(NOW + TTL, TTL).is_some());
        assert!(reloaded.claim_reply(NOW + TTL, TTL).is_none());

        reloaded.apply(TaskEvent::MarkSent).unwrap();
        assert!(reloaded.claim_reply(NOW + 10 * TTL, TTL).is_none());
        assert!(
            serde_json::to_value(record())
                .unwrap()
                .get("reply_claimed_at")
                .is_none(),
            "a record never claimed is written as before"
        );
    }

    #[test]
    fn the_session_and_start_survive_cancelling_and_terminal_and_reload() {
        let mut task = record();
        for event in [
            TaskEvent::Accept {
                session: SessionFlag::Resumed,
                position: None,
            },
            TaskEvent::Submit { run_id: 3 },
            TaskEvent::Start { started_at: 10 },
            TaskEvent::Cancel {
                deadline: 40,
                reason: FailureReason::Cancelled,
            },
        ] {
            task.apply(event).unwrap();
        }
        assert_eq!(task.session(), Some(SessionFlag::Resumed));
        assert_eq!(task.started_at(), Some(10));

        task.apply(TaskEvent::Finish(cancelled())).unwrap();
        assert!(!task.is_open());
        let value = serde_json::to_value(&task).unwrap();
        assert_eq!(value["session"], json!("resumed"));
        assert_eq!(value["started_at"], json!(10));
        let read: TaskRecord = serde_json::from_value(value).unwrap();
        assert_eq!(read.session(), Some(SessionFlag::Resumed));
        assert_eq!(read.started_at(), Some(10));
    }

    #[test]
    fn a_record_without_session_or_start_still_reads() {
        let value = serde_json::to_value(record()).unwrap();
        assert!(value.get("session").is_none(), "{value}");
        assert!(value.get("started_at").is_none(), "{value}");
        let read: TaskRecord = serde_json::from_value(value).unwrap();
        assert_eq!(read.session(), None);
        assert_eq!(read.started_at(), None);
        assert!(read.is_open());
    }

    #[test]
    fn a_cancel_carries_its_reason_into_cancelling_or_straight_into_the_failure() {
        let cancel = TaskEvent::Cancel {
            deadline: 40,
            reason: FailureReason::RunTimeout,
        };
        let mut queued = in_state(TaskState::Admitted {});
        queued.apply(cancel.clone()).unwrap();
        assert_eq!(
            queued.state(),
            &TaskState::Terminal {
                reply: FailureReason::RunTimeout.into(),
                sent: false,
            }
        );
        let mut running = in_state(TaskState::Running {
            run_id: 7,
            started_at: 10,
        });
        running.apply(cancel).unwrap();
        assert_eq!(
            running.state(),
            &TaskState::Cancelling {
                run_id: 7,
                deadline: 40,
                reason: FailureReason::RunTimeout,
            }
        );
    }

    #[test]
    fn a_plain_cancel_is_written_as_before_and_a_cancelling_without_a_reason_reads_cancelled() {
        let plain = in_state(TaskState::Cancelling {
            run_id: 7,
            deadline: 40,
            reason: FailureReason::Cancelled,
        });
        let value = serde_json::to_value(&plain).unwrap();
        assert_eq!(
            value["state"],
            json!({"kind": "cancelling", "run_id": 7, "deadline": 40})
        );
        assert_eq!(serde_json::from_value::<TaskRecord>(value).unwrap(), plain);

        let timed_out = in_state(TaskState::Cancelling {
            run_id: 7,
            deadline: 40,
            reason: FailureReason::RunTimeout,
        });
        let value = serde_json::to_value(&timed_out).unwrap();
        assert_eq!(value["state"]["reason"], json!("run_timeout"));
        assert_eq!(
            serde_json::from_value::<TaskRecord>(value).unwrap(),
            timed_out
        );

        let err = rejected(|v| {
            v["state"] =
                json!({"kind": "cancelling", "run_id": 7, "deadline": 40, "reason": "late"})
        });
        assert!(err.contains("unknown failure reason `late`"), "{err}");
    }

    #[test]
    fn a_requeue_keeps_the_session_and_the_start_and_is_told_as_requeued() {
        let mut task = record();
        for event in [
            TaskEvent::Accept {
                session: SessionFlag::Fresh,
                position: Some(1),
            },
            TaskEvent::Submit { run_id: 3 },
            TaskEvent::Start { started_at: 10 },
        ] {
            task.apply(event).unwrap();
        }
        let transition = task.apply(TaskEvent::Requeue).unwrap();
        assert_eq!(WorkEvent::from(&transition), WorkEvent::Requeued);
        assert_eq!(
            task.state(),
            &TaskState::Accepted {
                session: SessionFlag::Fresh,
                position: None,
            }
        );
        assert_eq!(task.session(), Some(SessionFlag::Fresh));
        assert_eq!(task.started_at(), Some(10));
    }

    const EXPIRES_AT: u64 = 1_700_003_600;

    /// The run states reconcile decides for, by name.
    fn run_states() -> Vec<(&'static str, TaskState)> {
        let cancelling = |reason| TaskState::Cancelling {
            run_id: 7,
            deadline: 130,
            reason,
        };
        vec![
            ("submitted", TaskState::Submitted { run_id: 7 }),
            (
                "running",
                TaskState::Running {
                    run_id: 7,
                    started_at: 100,
                },
            ),
            ("cancelled", cancelling(FailureReason::Cancelled)),
            ("timed_out", cancelling(FailureReason::RunTimeout)),
        ]
    }

    const OBSERVED: [RunObserved; 4] = [
        RunObserved::Alive,
        RunObserved::Finished,
        RunObserved::Killed,
        RunObserved::Missing,
    ];

    /// `record()` in `state`, expiring at `EXPIRES_AT` or never.
    fn reconciled(
        state: &TaskState,
        run: RunObserved,
        outcome: bool,
        restartable: bool,
        expiring: bool,
    ) -> (TaskRecord, Reconciled) {
        let task = TaskRecord {
            expires_at_secs: expiring.then_some(EXPIRES_AT),
            ..in_state(state.clone())
        };
        let decided = reconcile(&task, run, outcome, restartable, EXPIRES_AT + 1);
        (task, decided)
    }

    fn failed_with(reason: FailureReason) -> Reconciled {
        Reconciled::Apply(TaskEvent::Finish(reason.into()))
    }

    #[test]
    fn reconcile_decides_every_run_state_by_the_table() {
        use RunObserved::{Alive, Finished, Killed, Missing};
        type Row = (
            &'static [&'static str],
            &'static [RunObserved],
            Option<bool>,
            Option<bool>,
            Option<bool>,
            Reconciled,
        );
        const RUN: &[&str] = &["submitted", "running"];
        const ALL: &[&str] = &["submitted", "running", "cancelled", "timed_out"];
        const ENDED: &[RunObserved] = &[Finished, Missing];
        // (states, runs, outcome, restartable, expiring, decision); the first row that
        // matches decides, and `None` matches either value.
        let rows: Vec<Row> = vec![
            (ALL, &[Alive], None, None, None, Reconciled::Observe),
            (ALL, ENDED, Some(true), None, None, Reconciled::Settle),
            (
                &["cancelled"],
                &[Finished, Killed, Missing],
                None,
                None,
                None,
                failed_with(FailureReason::Cancelled),
            ),
            (
                &["timed_out"],
                &[Finished, Killed, Missing],
                None,
                None,
                None,
                failed_with(FailureReason::RunTimeout),
            ),
            (
                RUN,
                &[Killed],
                None,
                None,
                None,
                failed_with(FailureReason::Cancelled),
            ),
            (
                RUN,
                ENDED,
                Some(false),
                Some(true),
                Some(false),
                Reconciled::Apply(TaskEvent::Requeue),
            ),
            (
                RUN,
                ENDED,
                Some(false),
                None,
                None,
                failed_with(FailureReason::Interrupted),
            ),
        ];
        let fits = |want: Option<bool>, got: bool| want.is_none_or(|want| want == got);
        for (name, state) in run_states() {
            for run in OBSERVED {
                for (outcome, restartable, expiring) in flags() {
                    let (_, decided) = reconciled(&state, run, outcome, restartable, expiring);
                    let case = format!(
                        "{name} {run:?} outcome={outcome} restartable={restartable} expiring={expiring}"
                    );
                    let row = rows
                        .iter()
                        .find(|(states, runs, o, r, e, _)| {
                            states.contains(&name)
                                && runs.contains(&run)
                                && fits(*o, outcome)
                                && fits(*r, restartable)
                                && fits(*e, expiring)
                        })
                        .unwrap_or_else(|| panic!("no row for {case}"));
                    assert_eq!(decided, row.5, "{case}");
                }
            }
        }
    }

    fn flags() -> Vec<(bool, bool, bool)> {
        let both = [false, true];
        both.iter()
            .flat_map(|&o| both.iter().flat_map(move |&r| both.map(|e| (o, r, e))))
            .collect()
    }

    #[test]
    fn a_restartable_task_is_requeued_at_its_expiry_second_and_ends_after_it() {
        let task = TaskRecord {
            expires_at_secs: Some(EXPIRES_AT),
            ..in_state(TaskState::Submitted { run_id: 7 })
        };
        for run in [RunObserved::Finished, RunObserved::Missing] {
            assert_eq!(
                reconcile(&task, run, false, true, EXPIRES_AT),
                Reconciled::Apply(TaskEvent::Requeue)
            );
            assert_eq!(
                reconcile(&task, run, false, true, EXPIRES_AT + 1),
                failed_with(FailureReason::Interrupted)
            );
        }
    }

    #[test]
    fn reconcile_leaves_every_state_without_a_run_to_the_ticks_that_follow() {
        for state in states() {
            if run_of_state(&state) {
                continue;
            }
            for run in OBSERVED {
                for (outcome, restartable, expiring) in flags() {
                    let (_, decided) = reconciled(&state, run, outcome, restartable, expiring);
                    assert_eq!(decided, Reconciled::Observe, "{state:?} {run:?}");
                }
            }
        }
    }

    fn run_of_state(state: &TaskState) -> bool {
        matches!(
            state,
            TaskState::Submitted { .. } | TaskState::Running { .. } | TaskState::Cancelling { .. }
        )
    }

    #[test]
    fn every_event_reconcile_applies_is_one_the_task_takes() {
        let mut states = states();
        states.extend(run_states().into_iter().map(|(_, state)| state));
        for state in states {
            for run in OBSERVED {
                for (outcome, restartable, expiring) in flags() {
                    let (task, decided) = reconciled(&state, run, outcome, restartable, expiring);
                    if let Reconciled::Apply(event) = decided {
                        let taken = task.clone().apply(event.clone());
                        assert!(taken.is_ok(), "{state:?} + {event:?}: {taken:?}");
                    }
                }
            }
        }
    }
}
