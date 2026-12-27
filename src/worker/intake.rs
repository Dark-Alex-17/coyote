//! The worker's task intake. A task from a granted peer is judged and admitted to the work
//! queue in one commit before it is acknowledged, so the one terminal reply a task gets is
//! durable by the time the requester hears the task arrived. A requester's cancel notice
//! comes through here too.

use super::boxes::{BoxRuntime, Boxes, SbxRuntime};
use super::notices::TaskReports;
use super::replies::{accepted_reply, terminal_reply};
use crate::config::mesh_config::WorkerConfig;
use crate::mesh::message::{
    CoreRefusal, Followup, IntakeDecision, Origin, PEER_CONTENT_MAX_CHARS, PeerKind, PeerMessage,
    WorkInbox, is_wire_id,
};
use crate::mesh::trust::{TrustStore, parse_hash};
use crate::mesh::work::area::WorkArea;
use crate::mesh::work::budget::WorkBudget;
use crate::mesh::work::fields::{
    AcceptedFields, CancelNotice, FailureReason, FieldsRefusal, TaskFields, is_expired,
};
use crate::mesh::work::grant::{Acceptance, WorkGrant, work_acceptance};
use crate::mesh::work::input::TaskInput;
use crate::mesh::work::isolation::{Isolation, IsolationKind, WorkSessionKey};
use crate::mesh::work::profile::{CompiledProfile, ProfileSet, ValidatedParams};
use crate::mesh::work::queue::{CancelBy, QueueError, WorkQueue};
use crate::mesh::work::sessions::{Evicted, OpenedSession, WorkSessions};
use crate::mesh::work::task::{
    TaskEvent, TaskRecord, TaskState, TerminalOutcome, TerminalReply, terminal_reply_id,
};
use crate::utils::fs::create_private_dir_all;
use crate::worker_run::protocol::WorkerTaskId;

use anyhow::Context;
use log::{debug, warn};
use rns_transport::hash::AddressHash;
use serde_json::{Map, Value};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// What either duplicate path logs. It names no id, so an id another requester holds never
/// reaches a log line.
const DUPLICATE_TASK: &str = "Work task id is already held; the task was not admitted again";

const SECS_PER_DAY: u64 = 86_400;

pub(crate) struct WorkIntake<R: BoxRuntime = SbxRuntime> {
    trust: Arc<TrustStore>,
    profiles: ProfileSet,
    budget: WorkBudget,
    enabled: bool,
    cache_dir: PathBuf,
    work_root: PathBuf,
    session_ttl: Duration,
    queue: Mutex<WorkQueue>,
    /// Held from loading the sessions index to saving it, so the index, which has no lock
    /// of its own, changes one task at a time. The queue lock is not held meanwhile: a box
    /// removal can take a minute, and a cancel must not wait on it. The scheduler shares
    /// it for the sessions it removes when a grant ends.
    sessions: Arc<Mutex<()>>,
    boxes: Arc<Boxes<R>>,
}

/// The parts of a task checked before it is acknowledged.
struct Envelope {
    identity: AddressHash,
    destination: AddressHash,
    thread: String,
}

impl Envelope {
    fn read(message: &PeerMessage) -> Result<Self, CoreRefusal> {
        // No refusal names the content and each one answers `InvalidData`; `IdMissing`
        // keeps a missing body apart from a bad id in the handler's log.
        if message.content.trim().is_empty()
            || message.content.chars().count() > PEER_CONTENT_MAX_CHARS
        {
            return Err(CoreRefusal::IdMissing);
        }
        let thread = message
            .thread
            .clone()
            .unwrap_or_else(|| message.message_id.clone());
        // The id alphabet has no zero byte, so a box session's key can never be the key a
        // host session derives from `<thread>\0local`.
        if !is_wire_id(&message.message_id) || !is_wire_id(&thread) {
            return Err(CoreRefusal::IdInvalid);
        }
        match (
            parse_hash(&message.source_identity),
            parse_hash(&message.source_destination),
        ) {
            (Some(identity), Some(destination)) => Ok(Self {
                identity,
                destination,
                thread,
            }),
            _ => Err(CoreRefusal::IdInvalid),
        }
    }
}

/// What the checks after the acknowledgement resolved, kept on the record whether or not
/// they passed.
struct Checked<'a> {
    profile: Option<&'a CompiledProfile>,
    expires_at_secs: Option<u64>,
    /// As received, empty when the fields did not read.
    params: Map<String, Value>,
    verdict: Result<(&'a CompiledProfile, ValidatedParams), TerminalOutcome>,
}

/// What follows the acknowledgement.
enum Answer {
    Accepted(AcceptedFields),
    Terminal(TerminalOutcome),
}

impl<R: BoxRuntime> WorkIntake<R> {
    pub(crate) fn new(
        config: &WorkerConfig,
        trust: Arc<TrustStore>,
        profiles: ProfileSet,
        queue: WorkQueue,
        cache_dir: PathBuf,
        boxes: Arc<Boxes<R>>,
        reports: TaskReports,
    ) -> Self {
        Self {
            trust,
            profiles,
            budget: WorkBudget::from(config),
            enabled: config.enabled,
            work_root: config.work_root_in(&cache_dir),
            cache_dir,
            session_ttl: Duration::from_secs(config.session_ttl_days.saturating_mul(SECS_PER_DAY)),
            queue: Mutex::new(queue.with_observer(reports.observer())),
            sessions: Arc::default(),
            boxes,
        }
    }

    pub(crate) fn with_sessions_lock(mut self, sessions: Arc<Mutex<()>>) -> Self {
        self.sessions = sessions;
        self
    }

    fn take_task(&self, message: PeerMessage, received_at: SystemTime) -> IntakeDecision {
        let grant = match work_acceptance(
            &self.trust,
            &message.source_identity,
            &message.source_destination,
            self.enabled,
        ) {
            Acceptance::Accept(grant) => grant,
            Acceptance::NotAccepting(_) => {
                return IntakeDecision::Refuse(CoreRefusal::unknown_kind());
            }
        };
        let envelope = match Envelope::read(&message) {
            Ok(envelope) => envelope,
            Err(refusal) => return IntakeDecision::Refuse(refusal),
        };
        let now = unix_secs(received_at);
        let checked = self.check(&message, &grant, now);
        let task = &message.message_id;
        let record = TaskRecord::admit(
            task.clone(),
            message.source_identity.clone(),
            message.source_destination.clone(),
            envelope.thread.clone(),
            checked
                .profile
                .map_or_else(String::new, |profile| profile.name().to_string()),
            now,
            checked.expires_at_secs,
        );

        // The input is written under the queue lock once the duplicate checks and the
        // verdict pass, so it never replaces a held task's, and before the queue file,
        // so a task is never admitted runnable without one.
        let admitted = self.queue().admit_checked(
            record,
            now,
            |held| {
                let passed = checked.verdict?;
                self.budget
                    .check(&message.source_identity, &grant.overrides, held, now)
                    .map_err(TerminalOutcome::from)?;
                Ok(passed)
            },
            |_| {
                let input = TaskInput {
                    content: message.content.clone(),
                    params: checked.params,
                    parts: message.parts.clone(),
                };
                input.save(&self.cache_dir, &WorkerTaskId::parse(task)?)
            },
        );
        let followup = match admitted {
            Ok(Ok((profile, params))) => {
                self.accept(task, &envelope, profile, &params, received_at, now)
            }
            Ok(Err(outcome)) => Some(Answer::Terminal(outcome)),
            Err(QueueError::AlreadyAdmitted { .. }) => {
                debug!("{DUPLICATE_TASK}");
                None
            }
            Err(QueueError::IdTaken { .. }) => {
                debug!("{DUPLICATE_TASK}");
                return IntakeDecision::Refuse(CoreRefusal::IdInvalid);
            }
            Err(err) => {
                warn!("Work task {task} was not admitted, so it is left unacknowledged: {err}");
                return IntakeDecision::Silent;
            }
        };
        IntakeDecision::Acked {
            ack_id: task.clone(),
            followup: followup
                .and_then(|answer| reply(task, &envelope.thread, answer))
                .map(Box::new),
        }
    }

    /// The checks between the acknowledgement and the budget, in the order a task is
    /// answered by: fields, expiry, the content flags, the profile, its params. They read
    /// nothing but the task, so they run before the one queue commit that records them.
    fn check(&self, message: &PeerMessage, grant: &WorkGrant, now: u64) -> Checked<'_> {
        let fields = match TaskFields::read(message.fields.as_ref().unwrap_or(&Value::Null)) {
            Ok(fields) => fields,
            Err(refusal) => {
                return Checked {
                    profile: None,
                    expires_at_secs: None,
                    params: Map::new(),
                    verdict: Err(refusal.into()),
                };
            }
        };
        let profile = match &fields.profile {
            Some(name) => self.profiles.get(name),
            None => self.profiles.default_profile(),
        }
        .filter(|profile| grant.covers(profile.name()));
        Checked {
            profile,
            expires_at_secs: fields.expires_at_secs,
            verdict: runnable(message, &fields, profile, now),
            params: fields.params,
        }
    }

    /// Opens the task's session and marks it accepted. A failure after the acknowledgement
    /// still owes the requester a reply, so it finishes the task failed instead; only a
    /// queue that cannot record even that leaves no reply to send. A path param the
    /// session's work area refuses ends the task refused, as the checks before it would. A
    /// cancel can land while the session opens, and then the task is answered as the cancel
    /// ended it.
    fn accept(
        &self,
        task: &str,
        envelope: &Envelope,
        profile: &CompiledProfile,
        params: &ValidatedParams,
        received_at: SystemTime,
        now: u64,
    ) -> Option<Answer> {
        let kind = profile.isolation_kind();
        let placed = self
            .open_session(envelope, kind, received_at)
            .and_then(|opened| {
                let isolation = self.place(&opened.key, kind)?;
                Ok((opened, isolation))
            });
        let confined = placed.as_ref().is_ok_and(|(opened, _)| {
            let area = WorkArea::new(&self.work_root, &envelope.identity, &opened.key);
            profile.confined_paths(params, &area).is_ok()
        });
        let mut queue = self.queue();
        let (opened, isolation) = match placed {
            Ok(placed) => placed,
            Err(err) => {
                warn!("Work task {task} could not open its session: {err:#}");
                return finish_failed(&mut queue, task, now);
            }
        };
        if !confined {
            return finish_with(&mut queue, task, FieldsRefusal::InvalidParams.into(), now);
        }
        let accept = TaskEvent::Accept {
            session: opened.flag,
            position: None,
        };
        match queue.transition(task, accept, now) {
            Ok(()) => {}
            Err(QueueError::Illegal(_)) => return finish_failed(&mut queue, task, now),
            Err(err) => {
                warn!("Work task {task} could not be accepted: {err}");
                return finish_failed(&mut queue, task, now);
            }
        }
        debug!(
            "Work task {task} accepted into {} session {} ({isolation:?})",
            opened.flag.as_str(),
            opened.key.session_name()
        );
        Some(Answer::Accepted(AcceptedFields {
            session: opened.flag,
            queue_position: None,
        }))
    }

    /// Every evicted box is removed before the index that names it is saved: a failure or
    /// a crash in between leaves the index naming the box, so the eviction runs again.
    fn open_session(
        &self,
        envelope: &Envelope,
        kind: IsolationKind,
        now: SystemTime,
    ) -> anyhow::Result<OpenedSession> {
        // The index is read afresh under the lock and written by rename, so a poisoned
        // lock is still sound.
        let _sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        let mut sessions = WorkSessions::load(&self.cache_dir, self.session_ttl)?;
        let expired = sessions.evict_expired(now);
        self.remove_boxes(&expired)?;
        let opened = sessions.resume_or_fresh(
            &envelope.identity,
            &envelope.destination,
            &envelope.thread,
            kind,
            now,
        );
        self.remove_boxes(&opened.evicted)?;
        sessions.save()?;
        Ok(opened)
    }

    /// A host session's local state dir is made here, before the task is accepted, so a
    /// run never starts without it.
    fn place(&self, key: &WorkSessionKey, kind: IsolationKind) -> anyhow::Result<Isolation> {
        match kind {
            IsolationKind::Box => Ok(Isolation::Box(key.box_name())),
            IsolationKind::Local => {
                let dir = key.state_dir(&self.cache_dir);
                create_private_dir_all(&dir).with_context(|| {
                    format!("session {} has no local state dir", key.session_name())
                })?;
                Ok(Isolation::Local(dir))
            }
        }
    }

    fn remove_boxes(&self, evicted: &[Evicted]) -> anyhow::Result<()> {
        for Evicted { box_name, .. } in evicted {
            if let Err(err) = self.boxes.remove(&Isolation::Box(box_name.clone())) {
                warn!(
                    "Work session box {} could not be removed, so the sessions index keeps it: {err:#}",
                    box_name.as_str()
                );
                return Err(err);
            }
        }
        Ok(())
    }

    /// No work grant is asked for: a requester whose grant was taken back may still stop
    /// its own task.
    fn take_cancel(
        &self,
        message: &PeerMessage,
        task: &str,
        received_at: SystemTime,
    ) -> IntakeDecision {
        let by = CancelBy::Requester(message.source_identity.clone());
        match self
            .queue()
            .request_cancel(task, by, unix_secs(received_at))
        {
            // A task that already ended or is already stopping has nothing left to cancel.
            Ok(()) | Err(QueueError::Illegal(_)) => IntakeDecision::Acked {
                ack_id: message.message_id.clone(),
                followup: None,
            },
            // One refusal for both, so a stranger cannot learn which task ids are held.
            Err(QueueError::NotRequester { .. } | QueueError::NoSuchTask(_)) => {
                IntakeDecision::Refuse(CoreRefusal::InReplyTo)
            }
            Err(err) => {
                warn!(
                    "Cancel notice {} was not recorded, so it is left unacknowledged: {err}",
                    message.message_id
                );
                IntakeDecision::Silent
            }
        }
    }

    /// A panic elsewhere leaves the queue file whole, since every change is written by
    /// rename, so a poisoned lock is still sound.
    fn queue(&self) -> MutexGuard<'_, WorkQueue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The terminal reply `task_id` still holds unsent, when the queue can be read.
fn pending_reply(queue: &WorkQueue, task_id: &str) -> Option<TerminalReply> {
    let snapshot = queue.snapshot().ok()?;
    snapshot
        .records()
        .iter()
        .find(|record| record.id == task_id)
        .and_then(TaskRecord::pending_reply)
}

impl<R: BoxRuntime + Send + Sync> WorkInbox for WorkIntake<R> {
    fn route(&self, message: PeerMessage, origin: Origin) -> IntakeDecision {
        let cancel = message.fields.as_ref().and_then(CancelNotice::read);
        match (message.kind, message.in_reply_to.clone(), cancel) {
            (PeerKind::Task, _, _) => self.take_task(message, origin.received_at),
            (PeerKind::Message, Some(task), Some(CancelNotice)) => {
                self.take_cancel(&message, &task, origin.received_at)
            }
            _ => IntakeDecision::Refuse(CoreRefusal::unknown_kind()),
        }
    }

    /// A terminal reply is claimed in the queue file before it is said to be owed, so the
    /// worker's scheduler, which sends the replies it owes from the same file, does not
    /// send it too.
    fn reply_owed(&self, task_id: &str, reply_id: &str) -> bool {
        if reply_id != terminal_reply_id(task_id) {
            return true;
        }
        let now = unix_secs(SystemTime::now());
        match self.queue().claim_reply(task_id, now) {
            Ok(claimed) => claimed.is_some_and(|token| token.reply_id() == reply_id),
            Err(QueueError::NoSuchTask(_)) => false,
            Err(err) => {
                warn!("Work task {task_id} reply could not be claimed: {err}");
                false
            }
        }
    }

    /// Only the terminal reply a task still owes is settled; the accepted reply, a reply
    /// already settled and a repeat call change nothing. The reply is marked sent and
    /// then retired as its own commits, so a crash between the two leaves it sent and
    /// not yet tombstoned.
    fn reply_settled(&self, task_id: &str, reply_id: &str) {
        let now = unix_secs(SystemTime::now());
        let mut queue = self.queue();
        let Some(token) =
            pending_reply(&queue, task_id).filter(|token| token.reply_id() == reply_id)
        else {
            return;
        };
        let task = token.task_id();
        if let Err(err) = queue.transition(task, TaskEvent::MarkSent, now) {
            warn!("Work task {task} reply could not be marked sent: {err}");
            return;
        }
        if let Err(err) = queue.tombstone(task, now) {
            warn!("Work task {task} could not be retired after its reply: {err}");
        }
    }
}

fn runnable<'a>(
    message: &PeerMessage,
    fields: &TaskFields,
    profile: Option<&'a CompiledProfile>,
    now: u64,
) -> Result<(&'a CompiledProfile, ValidatedParams), TerminalOutcome> {
    if is_expired(fields.expires_at_secs, now) {
        return Err(FailureReason::Expired.into());
    }
    if message.content_truncated {
        return Err(FailureReason::Truncated.into());
    }
    if message.content_lossy {
        return Err(FailureReason::Undecodable.into());
    }
    let profile = profile.ok_or(FieldsRefusal::NoProfile)?;
    let params = profile.validate(&fields.params)?;
    Ok((profile, params))
}

/// Every id and thread a reply names passed `is_wire_id`, so building one does not fail
/// in practice; if it does, the task's state still says what happened.
fn reply(task: &str, thread: &str, answer: Answer) -> Option<Followup> {
    let (built, refusal) = match &answer {
        Answer::Accepted(accepted) => (accepted_reply(task, thread, *accepted), None),
        Answer::Terminal(outcome) => (
            terminal_reply(task, thread, outcome, ""),
            outcome.peer_refusal(),
        ),
    };
    built
        .inspect_err(|err| warn!("Work task {task} has no reply to send: {err}"))
        .ok()
        .map(|reply| Followup { reply, refusal })
}

fn finish_failed(queue: &mut WorkQueue, task: &str, now: u64) -> Option<Answer> {
    finish_with(queue, task, FailureReason::Error.into(), now)
}

/// A task that already ended, as a cancel ends one, is answered with the outcome it
/// ended with rather than `outcome`.
fn finish_with(
    queue: &mut WorkQueue,
    task: &str,
    outcome: TerminalOutcome,
    now: u64,
) -> Option<Answer> {
    if let Some(outcome) = ended_with(queue, task) {
        debug!("Work task {task} ended before it could be accepted");
        return Some(Answer::Terminal(outcome));
    }
    match queue.transition(task, TaskEvent::Finish(outcome.clone()), now) {
        Ok(()) => Some(Answer::Terminal(outcome)),
        Err(err) => {
            warn!("Work task {task} could not be finished: {err}");
            None
        }
    }
}

fn ended_with(queue: &WorkQueue, task: &str) -> Option<TerminalOutcome> {
    let snapshot = queue.snapshot().ok()?;
    match snapshot
        .records()
        .iter()
        .find(|record| record.id == task)?
        .state()
    {
        TaskState::Terminal { reply, .. } => Some(reply.clone()),
        _ => None,
    }
}

fn unix_secs(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::events::MeshHooks;
    use crate::mesh::idle::IdleSink;
    use crate::mesh::limits::{RefusalReason, RefusalWindow};
    use crate::mesh::message::{
        OutboundPeer, Part, PeerSurface, PeerVia, ReplySender, WorkRequester,
    };
    use crate::mesh::MeshSlot;
    use crate::mesh::request::short;
    use crate::mesh::test_support::work::{
        BOXED_PROFILE, HOST_PROFILE, UNGRANTED_PROFILE, WORK_NOW, WorkerFixture,
    };
    use crate::mesh::test_support::{RecordingIdleSink, TestNode, t_epoch};
    use crate::mesh::work::constants::{
        WORK_HELD_MAX, WORK_HELD_MAX_PER_IDENTITY, WORK_RETRY_AFTER_CAPACITY,
        WORK_SESSION_MAX_PER_IDENTITY,
    };
    use crate::mesh::work::fields::SessionFlag;
    use crate::mesh::work::grant::BudgetOverrides;
    use crate::mesh::work::input::work_inputs_dir;
    use crate::mesh::work::isolation::WorkerBoxName;
    use crate::mesh::work::queue::work_queue_dir;
    use crate::mesh::work::sessions::work_sessions_path;
    use crate::mesh::work::task::{accepted_reply_id, terminal_reply_id};
    use crate::sandbox::worker_box::{KillOutcome, Prepared, ProbeOutcome};
    use crate::testing::{install_log_collector, warn_snapshot};

    use serde_json::json;
    use std::fs;
    use std::path::Path;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Instant;

    const TASK: &str = "t0001abc";
    const CANCEL: &str = "c0001abc";

    /// Each box removed, with whether the sessions index on disk still named it then.
    #[derive(Default)]
    struct Removals {
        seen: Mutex<Vec<(String, bool)>>,
        fail: bool,
        /// Runs inside each removal, before it returns.
        during: Option<Box<dyn Fn() + Send + Sync>>,
    }

    struct FakeRuntime {
        sessions: PathBuf,
        removals: Arc<Removals>,
    }

    impl BoxRuntime for FakeRuntime {
        fn prepare(&self, _: &WorkerBoxName, _: &Path) -> anyhow::Result<Prepared> {
            anyhow::bail!("intake prepares no box")
        }

        fn probe(&self, _: &WorkerBoxName, _: &Path) -> anyhow::Result<ProbeOutcome> {
            anyhow::bail!("intake probes no box")
        }

        fn kill_in_box(&self, _: &WorkerBoxName, _: &Path) -> anyhow::Result<KillOutcome> {
            anyhow::bail!("intake kills nothing")
        }

        fn stop(&self, _: &WorkerBoxName) -> anyhow::Result<()> {
            anyhow::bail!("intake stops no box")
        }

        fn remove(&self, name: &WorkerBoxName) -> anyhow::Result<()> {
            let listed =
                fs::read_to_string(&self.sessions).is_ok_and(|index| index.contains(name.as_str()));
            let removed = (name.as_str().to_string(), listed);
            self.removals.seen.lock().unwrap().push(removed);
            if let Some(during) = &self.removals.during {
                during();
            }
            if self.removals.fail {
                anyhow::bail!("sbx rm failed");
            }
            Ok(())
        }
    }

    fn fixture() -> WorkerFixture {
        WorkerFixture::new(TestNode::new("intake"))
    }

    fn intake_with(fixture: &WorkerFixture, removals: Arc<Removals>) -> WorkIntake<FakeRuntime> {
        let runtime = FakeRuntime {
            sessions: work_sessions_path(&fixture.cache_dir()),
            removals,
        };
        WorkIntake::new(
            fixture.config(),
            Arc::clone(&fixture.trust),
            fixture.profiles(),
            fixture.queue(),
            fixture.cache_dir(),
            Arc::new(Boxes::with_runtime(runtime)),
            TaskReports::hooks_only(MeshHooks::default()),
        )
    }

    fn intake(fixture: &WorkerFixture) -> WorkIntake<FakeRuntime> {
        intake_with(fixture, Arc::default())
    }

    fn route(
        fixture: &WorkerFixture,
        intake: &WorkIntake<FakeRuntime>,
        message: PeerMessage,
    ) -> IntakeDecision {
        intake.route(message, fixture.origin(PeerVia::Direct))
    }

    fn coding(fixture: &WorkerFixture, id: &str) -> PeerMessage {
        fixture.task(
            &fixture.requester,
            id,
            json!({"profile": BOXED_PROFILE, "params": {"repo": "coyote"}}),
        )
    }

    fn assert_refused_before_admission(
        fixture: &WorkerFixture,
        decision: IntakeDecision,
        refusal: CoreRefusal,
    ) {
        assert_eq!(decision, IntakeDecision::Refuse(refusal));
        assert_eq!(fixture.held_count(), 0);
    }

    /// The task was acknowledged with one reply, the terminal one for `outcome`, and the
    /// queue file already holds that outcome. Returns that reply.
    fn assert_finished(
        fixture: &WorkerFixture,
        decision: IntakeDecision,
        id: &str,
        outcome: TerminalOutcome,
    ) -> OutboundPeer {
        let reply = terminal_reply(id, id, &outcome, "").unwrap();
        assert_eq!(
            decision,
            IntakeDecision::Acked {
                ack_id: id.to_string(),
                followup: Some(Box::new(Followup {
                    reply: reply.clone(),
                    refusal: outcome.peer_refusal(),
                })),
            },
            "{outcome:?}"
        );
        assert_eq!(
            fixture.state(id),
            Some(TaskState::Terminal {
                reply: outcome,
                sent: false,
            })
        );
        reply
    }

    fn assert_accepted(
        fixture: &WorkerFixture,
        decision: IntakeDecision,
        id: &str,
        thread: &str,
        session: SessionFlag,
    ) {
        let accepted = AcceptedFields {
            session,
            queue_position: None,
        };
        let reply = accepted_reply(id, thread, accepted).unwrap();
        assert_eq!(
            decision,
            IntakeDecision::Acked {
                ack_id: id.to_string(),
                followup: Some(Box::new(Followup {
                    reply,
                    refusal: None,
                })),
            }
        );
        assert_eq!(
            fixture.state(id),
            Some(TaskState::Accepted {
                session,
                position: None,
            })
        );
    }

    /// A session on another thread of the requester, last used 31 days ago and so past
    /// the 30 day ttl. Returns its box name.
    fn expired_session(fixture: &WorkerFixture) -> String {
        seed_sessions(
            fixture,
            &[("th0old01".into(), WORK_NOW - 31 * SECS_PER_DAY)],
        )
        .pop()
        .unwrap()
    }

    /// The requester at its session bound, every session boxed, on a thread of its own and
    /// inside the ttl, the least recently used first. Returns their box names in that order.
    fn seed_full_identity(fixture: &WorkerFixture) -> Vec<String> {
        let threads: Vec<_> = (0..WORK_SESSION_MAX_PER_IDENTITY as u64)
            .map(|n| (format!("th{n:04}ful"), WORK_NOW - SECS_PER_DAY + n))
            .collect();
        seed_sessions(fixture, &threads)
    }

    fn seed_sessions(fixture: &WorkerFixture, threads: &[(String, u64)]) -> Vec<String> {
        let ttl = Duration::from_secs(fixture.config().session_ttl_days * SECS_PER_DAY);
        let mut sessions = WorkSessions::load(&fixture.cache_dir(), ttl).unwrap();
        let names = threads
            .iter()
            .map(|(thread, at)| {
                let opened = sessions.resume_or_fresh(
                    &parse_hash(&fixture.requester.identity).unwrap(),
                    &parse_hash(&fixture.requester.destination).unwrap(),
                    thread,
                    IsolationKind::Box,
                    t_epoch(*at),
                );
                assert!(opened.evicted.is_empty());
                opened.key.box_name().as_str().to_string()
            })
            .collect();
        sessions.save().unwrap();
        names
    }

    fn session_key(fixture: &WorkerFixture, thread: &str, kind: IsolationKind) -> WorkSessionKey {
        WorkSessionKey::new(
            &parse_hash(&fixture.requester.identity).unwrap(),
            &parse_hash(&fixture.requester.destination).unwrap(),
            thread,
            kind,
        )
    }

    fn sessions_index(fixture: &WorkerFixture) -> String {
        fs::read_to_string(work_sessions_path(&fixture.cache_dir())).unwrap()
    }

    fn indexed_sessions(fixture: &WorkerFixture) -> usize {
        let index: Value = serde_json::from_str(&sessions_index(fixture)).unwrap();
        index["sessions"].as_array().unwrap().len()
    }

    #[test]
    fn work_turned_off_refuses_a_task_as_an_unknown_kind() {
        let fixture = fixture().worker(|worker| worker.enabled = false);
        let decision = route(&fixture, &intake(&fixture), coding(&fixture, TASK));
        assert_refused_before_admission(&fixture, decision, CoreRefusal::unknown_kind());
    }

    #[test]
    fn the_scheduler_is_given_the_sessions_lock_intake_takes() {
        let shared = crate::worker::SessionsLock::default();
        let intake = shared.intake(intake(&fixture()));
        assert!(Arc::ptr_eq(&intake.sessions, &shared.scheduler()));
    }

    #[test]
    fn a_requester_without_a_work_grant_is_refused_and_opens_no_session() {
        let fixture = fixture();
        let task = fixture.task(&fixture.stranger, TASK, json!({"profile": HOST_PROFILE}));
        let decision = route(&fixture, &intake(&fixture), task);
        assert_refused_before_admission(&fixture, decision, CoreRefusal::unknown_kind());
        assert!(!work_sessions_path(&fixture.cache_dir()).exists());
    }

    #[test]
    fn an_empty_body_is_refused_before_admission() {
        let fixture = fixture();
        let mut task = coding(&fixture, TASK);
        task.content = " \n ".to_string();
        let decision = route(&fixture, &intake(&fixture), task);
        assert_refused_before_admission(&fixture, decision, CoreRefusal::IdMissing);
    }

    #[test]
    fn an_oversize_body_is_refused_before_admission() {
        let fixture = fixture();
        let mut task = coding(&fixture, TASK);
        task.content = "x".repeat(PEER_CONTENT_MAX_CHARS + 1);
        let decision = route(&fixture, &intake(&fixture), task);
        assert_refused_before_admission(&fixture, decision, CoreRefusal::IdMissing);
    }

    #[test]
    fn a_thread_that_is_not_a_wire_id_is_refused_before_admission() {
        let fixture = fixture();
        let mut task = coding(&fixture, TASK);
        task.thread = Some("th0001abc\0local".to_string());
        let decision = route(&fixture, &intake(&fixture), task);
        assert_refused_before_admission(&fixture, decision, CoreRefusal::IdInvalid);
        assert!(!work_sessions_path(&fixture.cache_dir()).exists());
    }

    #[test]
    fn a_task_id_that_is_not_a_wire_id_is_refused_before_admission() {
        let fixture = fixture();
        let decision = route(&fixture, &intake(&fixture), coding(&fixture, "t0001 abc"));
        assert_refused_before_admission(&fixture, decision, CoreRefusal::IdInvalid);
    }

    #[test]
    fn a_queue_that_cannot_be_written_leaves_the_task_unanswered() {
        let fixture = fixture();
        let intake = intake(&fixture);
        let dir = work_queue_dir(&fixture.cache_dir());
        fs::create_dir_all(dir.parent().unwrap()).unwrap();
        fs::write(&dir, "not a directory").unwrap();

        let decision = route(&fixture, &intake, coding(&fixture, TASK));
        assert_eq!(decision, IntakeDecision::Silent);
    }

    fn input_of(fixture: &WorkerFixture, id: &str) -> Option<TaskInput> {
        TaskInput::load(&fixture.cache_dir(), &WorkerTaskId::parse(id).unwrap()).unwrap()
    }

    #[test]
    fn an_admitted_runnable_task_has_its_text_params_and_parts_written_before_the_ack() {
        let fixture = fixture();
        let mut task = coding(&fixture, TASK);
        let part = Part::Text {
            text: "the failing test".to_string(),
        };
        task.parts = vec![part.clone()];

        let decision = route(&fixture, &intake(&fixture), task);

        assert_accepted(&fixture, decision, TASK, TASK, SessionFlag::Fresh);
        assert_eq!(
            input_of(&fixture, TASK),
            Some(TaskInput {
                content: "Fix the failing build".to_string(),
                params: json!({"repo": "coyote"}).as_object().unwrap().clone(),
                parts: vec![part],
            })
        );
    }

    #[test]
    fn a_task_refused_at_admission_has_no_input_written() {
        let fixture = fixture();
        let task = fixture.task(
            &fixture.requester,
            TASK,
            json!({"profile": UNGRANTED_PROFILE}),
        );
        route(&fixture, &intake(&fixture), task);
        assert_eq!(input_of(&fixture, TASK), None);
    }

    #[test]
    fn a_duplicate_task_does_not_replace_the_held_tasks_input() {
        let fixture = fixture();
        let intake = intake(&fixture);
        route(&fixture, &intake, coding(&fixture, TASK));
        let held = input_of(&fixture, TASK);

        let mut resent = coding(&fixture, TASK);
        resent.content = "Something else".to_string();
        route(&fixture, &intake, resent);
        let mut other = fixture.task(&fixture.other, TASK, json!({"profile": BOXED_PROFILE}));
        other.content = "Another requester's text".to_string();
        route(&fixture, &intake, other);

        assert_eq!(input_of(&fixture, TASK), held);
    }

    #[test]
    fn an_input_that_cannot_be_written_leaves_the_task_unanswered_and_unadmitted() {
        let fixture = fixture();
        let intake = intake(&fixture);
        let inputs = work_inputs_dir(&fixture.cache_dir());
        fs::create_dir_all(inputs.parent().unwrap()).unwrap();
        fs::write(&inputs, "not a directory").unwrap();

        let decision = route(&fixture, &intake, coding(&fixture, TASK));

        assert_eq!(decision, IntakeDecision::Silent);
        assert_eq!(fixture.held_count(), 0);
    }

    #[test]
    fn fields_that_do_not_read_are_answered_invalid_params() {
        let fixture = fixture();
        let task = fixture.task(
            &fixture.requester,
            TASK,
            json!({"profile": BOXED_PROFILE, "params": "coyote"}),
        );
        let decision = route(&fixture, &intake(&fixture), task);
        assert_finished(
            &fixture,
            decision,
            TASK,
            FieldsRefusal::InvalidParams.into(),
        );
    }

    #[test]
    fn an_expired_task_is_answered_failed() {
        let fixture = fixture();
        let task = fixture.task(
            &fixture.requester,
            TASK,
            json!({"profile": BOXED_PROFILE, "expires_at_secs": WORK_NOW - 1}),
        );
        let decision = route(&fixture, &intake(&fixture), task);
        assert_finished(&fixture, decision, TASK, FailureReason::Expired.into());
    }

    #[test]
    fn a_truncated_task_is_answered_failed() {
        let fixture = fixture();
        let mut task = coding(&fixture, TASK);
        task.content_truncated = true;
        let decision = route(&fixture, &intake(&fixture), task);
        assert_finished(&fixture, decision, TASK, FailureReason::Truncated.into());
    }

    #[test]
    fn a_lossy_task_is_answered_failed() {
        let fixture = fixture();
        let mut task = coding(&fixture, TASK);
        task.content_lossy = true;
        let decision = route(&fixture, &intake(&fixture), task);
        assert_finished(&fixture, decision, TASK, FailureReason::Undecodable.into());
    }

    #[test]
    fn an_unknown_profile_is_answered_no_profile() {
        let fixture = fixture();
        let task = fixture.task(&fixture.requester, TASK, json!({"profile": "nonesuch"}));
        let decision = route(&fixture, &intake(&fixture), task);
        assert_finished(&fixture, decision, TASK, FieldsRefusal::NoProfile.into());
    }

    #[test]
    fn a_profile_the_grant_does_not_cover_is_answered_no_profile() {
        let fixture = fixture();
        let task = fixture.task(
            &fixture.requester,
            TASK,
            json!({"profile": UNGRANTED_PROFILE, "params": {"topic": "rust"}}),
        );
        let decision = route(&fixture, &intake(&fixture), task);
        assert_finished(&fixture, decision, TASK, FieldsRefusal::NoProfile.into());
    }

    #[test]
    fn no_profile_named_and_no_default_is_answered_no_profile() {
        let fixture = fixture();
        let task = fixture.task(&fixture.requester, TASK, json!({}));
        let decision = route(&fixture, &intake(&fixture), task);
        assert_finished(&fixture, decision, TASK, FieldsRefusal::NoProfile.into());
    }

    #[test]
    fn no_profile_named_runs_the_default_profile_when_the_grant_covers_it() {
        let fixture = fixture().worker(|worker| worker.default_profile = Some(HOST_PROFILE.into()));
        let decision = route(
            &fixture,
            &intake(&fixture),
            fixture.task(&fixture.requester, TASK, json!({})),
        );
        assert_accepted(&fixture, decision, TASK, TASK, SessionFlag::Fresh);
    }

    #[test]
    fn a_default_profile_the_grant_does_not_cover_is_answered_no_profile() {
        let fixture =
            fixture().worker(|worker| worker.default_profile = Some(UNGRANTED_PROFILE.into()));
        let task = fixture.task(&fixture.requester, TASK, json!({}));
        let decision = route(&fixture, &intake(&fixture), task);
        assert_finished(&fixture, decision, TASK, FieldsRefusal::NoProfile.into());
    }

    #[test]
    fn a_param_its_schema_rejects_is_answered_invalid_params() {
        let fixture = fixture();
        let task = fixture.task(
            &fixture.requester,
            TASK,
            json!({"profile": BOXED_PROFILE, "params": {"repo": "x".repeat(33)}}),
        );
        let decision = route(&fixture, &intake(&fixture), task);
        assert_finished(
            &fixture,
            decision,
            TASK,
            FieldsRefusal::InvalidParams.into(),
        );
    }

    #[test]
    fn an_undeclared_param_is_answered_invalid_params() {
        let fixture = fixture();
        let task = fixture.task(
            &fixture.requester,
            TASK,
            json!({"profile": BOXED_PROFILE, "params": {"branch": "main"}}),
        );
        let decision = route(&fixture, &intake(&fixture), task);
        assert_finished(
            &fixture,
            decision,
            TASK,
            FieldsRefusal::InvalidParams.into(),
        );
    }

    fn with_path_param() -> WorkerFixture {
        fixture().worker(|worker| {
            let coding = worker
                .profiles
                .iter_mut()
                .find(|profile| profile.name == BOXED_PROFILE)
                .unwrap();
            coding.params.get_mut("repo").unwrap().path = true;
        })
    }

    fn with_repo(fixture: &WorkerFixture, id: &str, repo: &str) -> PeerMessage {
        fixture.task(
            &fixture.requester,
            id,
            json!({"profile": BOXED_PROFILE, "params": {"repo": repo}}),
        )
    }

    #[test]
    fn a_path_param_spelled_outside_the_work_area_is_answered_invalid_params() {
        let fixture = with_path_param();
        let intake = intake(&fixture);
        let reserved = "inputs/t0009abc";
        let raw = json!({"repo": reserved}).as_object().unwrap().clone();
        assert!(
            fixture
                .profiles()
                .get(BOXED_PROFILE)
                .unwrap()
                .validate(&raw)
                .is_ok()
        );
        for (id, repo) in [
            ("t0001abc", "../x"),
            ("t0002abc", "/etc/passwd"),
            ("t0003abc", reserved),
        ] {
            let decision = route(&fixture, &intake, with_repo(&fixture, id, repo));
            assert_finished(&fixture, decision, id, FieldsRefusal::InvalidParams.into());
        }
        let decision = route(&fixture, &intake, with_repo(&fixture, "t0004abc", "src/x"));
        assert_accepted(
            &fixture,
            decision,
            "t0004abc",
            "t0004abc",
            SessionFlag::Fresh,
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_path_param_through_a_symlink_in_the_session_is_answered_invalid_params() {
        let fixture = with_path_param();
        let key = session_key(&fixture, TASK, IsolationKind::Box);
        let work_root = fixture.config().work_root_in(&fixture.cache_dir());
        let area = WorkArea::new(
            &work_root,
            &parse_hash(&fixture.requester.identity).unwrap(),
            &key,
        );
        let outside = fixture.tmp.path.join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(area.session_dir()).unwrap();
        std::os::unix::fs::symlink(&outside, area.session_dir().join("escape")).unwrap();

        let decision = route(
            &fixture,
            &intake(&fixture),
            with_repo(&fixture, TASK, "escape/x"),
        );

        assert_finished(
            &fixture,
            decision,
            TASK,
            FieldsRefusal::InvalidParams.into(),
        );
    }

    #[test]
    fn a_spent_token_grant_is_answered_with_the_wait_until_the_day_is_up() {
        let fixture = fixture();
        let overrides = BudgetOverrides {
            max_tokens_per_day: Some(1_000),
            ..BudgetOverrides::default()
        };
        fixture.grant(&fixture.requester, overrides);
        fixture.seed(vec![WorkerFixture::spent(
            &fixture.requester.identity,
            "s0001abc",
            1_000,
            0.0,
            3_600,
        )]);
        let decision = route(&fixture, &intake(&fixture), coding(&fixture, TASK));
        let outcome = TerminalOutcome::BudgetExhausted {
            reason: RefusalReason::TokenCeiling,
            retry_after: SECS_PER_DAY - 3_600,
        };
        let reply = assert_finished(&fixture, decision, TASK, outcome);
        assert!(reply.content.contains("last 24 hours"), "{}", reply.content);
        assert_eq!(reply.retry_after, Some(82_800));
    }

    #[test]
    fn a_spent_cost_ceiling_is_answered_with_the_wait_until_the_day_is_up() {
        let fixture = fixture().worker(|worker| worker.max_cost_usd_per_day = 1.0);
        fixture.seed(vec![WorkerFixture::spent(
            &fixture.requester.identity,
            "s0001abc",
            0,
            1.0,
            7_200,
        )]);
        let decision = route(&fixture, &intake(&fixture), coding(&fixture, TASK));
        let outcome = TerminalOutcome::BudgetExhausted {
            reason: RefusalReason::CostCeiling,
            retry_after: SECS_PER_DAY - 7_200,
        };
        let reply = assert_finished(&fixture, decision, TASK, outcome);
        assert!(reply.content.contains("last 24 hours"), "{}", reply.content);
        assert_eq!(reply.retry_after, Some(79_200));
    }

    #[test]
    fn a_full_queue_is_answered_with_the_capacity_wait() {
        let fixture = fixture().worker(|worker| worker.queue_max = 1);
        fixture.seed(vec![WorkerFixture::admitted(
            &fixture.other.identity,
            "q0001abc",
        )]);
        let decision = route(&fixture, &intake(&fixture), coding(&fixture, TASK));
        let outcome = TerminalOutcome::BudgetExhausted {
            reason: RefusalReason::WorkQueueFull,
            retry_after: WORK_RETRY_AFTER_CAPACITY,
        };
        let reply = assert_finished(&fixture, decision, TASK, outcome);
        assert_eq!(reply.retry_after, Some(WORK_RETRY_AFTER_CAPACITY as u32));
    }

    #[test]
    fn a_task_failing_two_checks_is_answered_for_the_earlier_one() {
        let fixture = fixture();
        let overrides = BudgetOverrides {
            max_tokens_per_day: Some(1),
            ..BudgetOverrides::default()
        };
        fixture.grant(&fixture.requester, overrides);
        fixture.seed(vec![WorkerFixture::spent(
            &fixture.requester.identity,
            "s0001abc",
            1,
            0.0,
            60,
        )]);
        let intake = intake(&fixture);
        let expired = WORK_NOW - 1;
        let cases: [(Value, bool, bool, TerminalOutcome); 6] = [
            (
                json!({"params": "coyote", "expires_at_secs": expired}),
                false,
                false,
                FieldsRefusal::InvalidParams.into(),
            ),
            (
                json!({"profile": BOXED_PROFILE, "expires_at_secs": expired}),
                true,
                false,
                FailureReason::Expired.into(),
            ),
            (
                json!({"profile": BOXED_PROFILE}),
                true,
                true,
                FailureReason::Truncated.into(),
            ),
            (
                json!({"profile": "nonesuch"}),
                false,
                true,
                FailureReason::Undecodable.into(),
            ),
            (
                json!({"profile": UNGRANTED_PROFILE, "params": {"branch": "main"}}),
                false,
                false,
                FieldsRefusal::NoProfile.into(),
            ),
            (
                json!({"profile": BOXED_PROFILE, "params": {"branch": "main"}}),
                false,
                false,
                FieldsRefusal::InvalidParams.into(),
            ),
        ];
        for (index, (work, truncated, lossy, outcome)) in cases.into_iter().enumerate() {
            let id = format!("t{index:04}ord");
            let mut task = fixture.task(&fixture.requester, &id, work);
            task.content_truncated = truncated;
            task.content_lossy = lossy;
            let decision = route(&fixture, &intake, task);
            assert_finished(&fixture, decision, &id, outcome);
        }
    }

    #[test]
    fn a_task_passing_every_check_is_accepted_fresh_then_resumed_on_its_thread() {
        let fixture = fixture().worker(|worker| worker.max_queued_per_identity = 0);
        let intake = intake(&fixture);
        let decision = route(&fixture, &intake, coding(&fixture, TASK));
        assert_accepted(&fixture, decision, TASK, TASK, SessionFlag::Fresh);

        let mut next = coding(&fixture, "t0002abc");
        next.thread = Some(TASK.to_string());
        let decision = route(&fixture, &intake, next);
        assert_accepted(&fixture, decision, "t0002abc", TASK, SessionFlag::Resumed);
    }

    #[test]
    fn a_thread_switching_isolation_gets_a_fresh_session() {
        let fixture = fixture().worker(|worker| worker.max_queued_per_identity = 0);
        let intake = intake(&fixture);
        let decision = route(&fixture, &intake, coding(&fixture, TASK));
        assert_accepted(&fixture, decision, TASK, TASK, SessionFlag::Fresh);

        let mut host = fixture.task(
            &fixture.requester,
            "t0002abc",
            json!({"profile": HOST_PROFILE}),
        );
        host.thread = Some(TASK.to_string());
        let decision = route(&fixture, &intake, host);
        assert_accepted(&fixture, decision, "t0002abc", TASK, SessionFlag::Fresh);

        let mut boxed = coding(&fixture, "t0003abc");
        boxed.thread = Some(TASK.to_string());
        let decision = route(&fixture, &intake, boxed);
        assert_accepted(&fixture, decision, "t0003abc", TASK, SessionFlag::Resumed);
    }

    #[test]
    fn an_expired_session_box_is_removed_while_the_index_still_names_it() {
        let fixture = fixture();
        let old = expired_session(&fixture);
        let removals = Arc::new(Removals::default());
        let intake = intake_with(&fixture, Arc::clone(&removals));

        let decision = route(&fixture, &intake, coding(&fixture, TASK));
        assert_accepted(&fixture, decision, TASK, TASK, SessionFlag::Fresh);
        assert_eq!(*removals.seen.lock().unwrap(), vec![(old.clone(), true)]);
        assert!(!sessions_index(&fixture).contains(&old));
    }

    #[test]
    fn a_box_that_cannot_be_removed_fails_the_task_and_stays_in_the_index() {
        let fixture = fixture();
        let old = expired_session(&fixture);
        let removals = Arc::new(Removals {
            fail: true,
            ..Removals::default()
        });
        let intake = intake_with(&fixture, Arc::clone(&removals));

        let decision = route(&fixture, &intake, coding(&fixture, TASK));
        assert_finished(&fixture, decision, TASK, FailureReason::Error.into());
        assert_eq!(*removals.seen.lock().unwrap(), vec![(old.clone(), true)]);
        assert!(sessions_index(&fixture).contains(&old));
    }

    #[test]
    fn a_session_past_the_requester_bound_removes_the_least_recent_box_before_the_save() {
        let fixture = fixture();
        let held = seed_full_identity(&fixture);
        let removals = Arc::new(Removals::default());
        let intake = intake_with(&fixture, Arc::clone(&removals));

        let decision = route(&fixture, &intake, coding(&fixture, TASK));
        assert_accepted(&fixture, decision, TASK, TASK, SessionFlag::Fresh);
        assert_eq!(
            *removals.seen.lock().unwrap(),
            vec![(held[0].clone(), true)]
        );
        let index = sessions_index(&fixture);
        assert!(!index.contains(&held[0]));
        assert!(held[1..].iter().all(|name| index.contains(name)));
        assert_eq!(indexed_sessions(&fixture), WORK_SESSION_MAX_PER_IDENTITY);
    }

    #[test]
    fn a_least_recent_box_that_cannot_be_removed_fails_the_task_and_stays_in_the_index() {
        let fixture = fixture();
        let held = seed_full_identity(&fixture);
        let removals = Arc::new(Removals {
            fail: true,
            ..Removals::default()
        });
        let intake = intake_with(&fixture, Arc::clone(&removals));

        let decision = route(&fixture, &intake, coding(&fixture, TASK));
        assert_finished(&fixture, decision, TASK, FailureReason::Error.into());
        assert_eq!(
            *removals.seen.lock().unwrap(),
            vec![(held[0].clone(), true)]
        );
        assert!(sessions_index(&fixture).contains(&held[0]));
        assert_eq!(indexed_sessions(&fixture), WORK_SESSION_MAX_PER_IDENTITY);
    }

    #[test]
    fn a_host_task_is_accepted_with_its_local_state_dir_made() {
        let fixture = fixture();
        let task = fixture.task(&fixture.requester, TASK, json!({"profile": HOST_PROFILE}));
        let decision = route(&fixture, &intake(&fixture), task);
        assert_accepted(&fixture, decision, TASK, TASK, SessionFlag::Fresh);

        let key = session_key(&fixture, TASK, IsolationKind::Local);
        let dir = key.state_dir(&fixture.cache_dir());
        assert!(dir.is_dir(), "{}", dir.display());
        let leaf = dir.file_name().unwrap().to_str().unwrap();
        assert_eq!(key.session_name(), format!("w-{leaf}"));
    }

    #[test]
    fn a_boxed_task_makes_no_local_state_dir() {
        let fixture = fixture();
        let decision = route(&fixture, &intake(&fixture), coding(&fixture, TASK));
        assert_accepted(&fixture, decision, TASK, TASK, SessionFlag::Fresh);

        let state =
            session_key(&fixture, TASK, IsolationKind::Local).state_dir(&fixture.cache_dir());
        assert!(!state.parent().unwrap().exists());
    }

    #[test]
    fn a_local_state_dir_that_cannot_be_made_fails_the_task_before_it_is_accepted() {
        let fixture = fixture();
        let state =
            session_key(&fixture, TASK, IsolationKind::Local).state_dir(&fixture.cache_dir());
        let blocker = state.parent().unwrap();
        fs::create_dir_all(blocker.parent().unwrap()).unwrap();
        fs::write(blocker, "").unwrap();

        let task = fixture.task(&fixture.requester, TASK, json!({"profile": HOST_PROFILE}));
        let decision = route(&fixture, &intake(&fixture), task);
        assert_finished(&fixture, decision, TASK, FailureReason::Error.into());
        assert!(!state.exists());
    }

    #[test]
    fn a_cancel_from_the_requester_is_recorded_and_acked_on_either_path() {
        for via in [PeerVia::Direct, PeerVia::StoreAndForward] {
            let fixture = fixture();
            let intake = intake(&fixture);
            route(&fixture, &intake, coding(&fixture, TASK));

            let cancel = fixture.cancel(&fixture.requester, CANCEL, TASK);
            let decision = intake.route(cancel, fixture.origin(via));
            assert_eq!(
                decision,
                IntakeDecision::Acked {
                    ack_id: CANCEL.to_string(),
                    followup: None,
                },
                "{via:?}"
            );
            assert_eq!(
                fixture.state(TASK),
                Some(TaskState::Terminal {
                    reply: FailureReason::Cancelled.into(),
                    sent: false,
                })
            );
        }
    }

    #[test]
    fn a_cancel_from_anyone_else_is_refused_as_if_the_task_were_unknown() {
        for via in [PeerVia::Direct, PeerVia::StoreAndForward] {
            let fixture = fixture();
            let intake = intake(&fixture);
            route(&fixture, &intake, coding(&fixture, TASK));

            let stranger = fixture.cancel(&fixture.other, CANCEL, TASK);
            let unknown = fixture.cancel(&fixture.requester, "c0002abc", "t0009abc");
            for cancel in [stranger, unknown] {
                let decision = intake.route(cancel, fixture.origin(via));
                assert_eq!(
                    decision,
                    IntakeDecision::Refuse(CoreRefusal::InReplyTo),
                    "{via:?}"
                );
            }
            assert_eq!(
                fixture.state(TASK),
                Some(TaskState::Accepted {
                    session: SessionFlag::Fresh,
                    position: None,
                })
            );
        }
    }

    #[test]
    fn a_resent_task_is_acked_again_with_nothing_more() {
        let fixture = fixture();
        let intake = intake(&fixture);
        route(&fixture, &intake, coding(&fixture, TASK));

        let decision = route(&fixture, &intake, coding(&fixture, TASK));
        assert_eq!(
            decision,
            IntakeDecision::Acked {
                ack_id: TASK.to_string(),
                followup: None,
            }
        );
        assert_eq!(fixture.held_count(), 1);
    }

    #[test]
    fn an_id_another_task_holds_is_refused_without_naming_it() {
        let fixture = fixture();
        let intake = intake(&fixture);
        route(&fixture, &intake, coding(&fixture, TASK));

        let other = fixture.task(&fixture.other, TASK, json!({"profile": HOST_PROFILE}));
        let case_variant = coding(&fixture, &TASK.to_uppercase());
        for task in [other, case_variant] {
            let decision = route(&fixture, &intake, task);
            assert_eq!(decision, IntakeDecision::Refuse(CoreRefusal::IdInvalid));
        }
        assert_eq!(fixture.held_count(), 1);
        assert!(!DUPLICATE_TASK.to_lowercase().contains(TASK));
    }

    #[test]
    fn the_node_wide_held_bound_counts_tombstones() {
        let fixture = fixture();
        let held = (1..WORK_HELD_MAX)
            .map(|n| WorkerFixture::tombstoned(&fixture.other.identity, &format!("h{n:05}")))
            .collect();
        fixture.seed(held);
        let intake = intake(&fixture);
        let decision = route(&fixture, &intake, coding(&fixture, TASK));
        assert_accepted(&fixture, decision, TASK, TASK, SessionFlag::Fresh);

        let decision = route(&fixture, &intake, coding(&fixture, "t0002abc"));
        assert_eq!(decision, IntakeDecision::Silent);
        assert_eq!(fixture.held_count(), WORK_HELD_MAX);
        assert_eq!(
            held_bound_refusal(&fixture, "t0002abc"),
            format!("the work queue already holds {WORK_HELD_MAX} records, as many as it keeps")
        );
    }

    #[test]
    fn the_per_requester_held_bound_counts_tombstones() {
        let fixture = fixture();
        let held = (1..WORK_HELD_MAX_PER_IDENTITY)
            .map(|n| WorkerFixture::tombstoned(&fixture.requester.identity, &format!("h{n:05}")))
            .collect();
        fixture.seed(held);
        let intake = intake(&fixture);
        let decision = route(&fixture, &intake, coding(&fixture, TASK));
        assert_accepted(&fixture, decision, TASK, TASK, SessionFlag::Fresh);

        let decision = route(&fixture, &intake, coding(&fixture, "t0003abc"));
        assert_eq!(decision, IntakeDecision::Silent);
        assert_eq!(fixture.state("t0003abc"), None);
        let refusal = held_bound_refusal(&fixture, "t0003abc");
        assert_eq!(
            refusal,
            format!(
                "this requester already holds {WORK_HELD_MAX_PER_IDENTITY} records, as many as it keeps"
            )
        );
        assert!(!refusal.contains(&fixture.requester.identity));

        let other = fixture.task(&fixture.other, "t0002abc", json!({"profile": HOST_PROFILE}));
        let decision = route(&fixture, &intake, other);
        assert_accepted(
            &fixture,
            decision,
            "t0002abc",
            "t0002abc",
            SessionFlag::Fresh,
        );
    }

    /// The text intake's warn carries when the requester's task `id` is held back by a
    /// held bound.
    fn held_bound_refusal(fixture: &WorkerFixture, id: &str) -> String {
        let task = WorkerFixture::admitted(&fixture.requester.identity, id);
        fixture
            .queue()
            .admit_checked(task, WORK_NOW, |_| Ok(()), |_| Ok(()))
            .expect_err("the held bound refuses the task")
            .to_string()
    }

    #[test]
    fn racing_intakes_on_one_queue_accept_no_more_than_the_per_requester_bound() {
        let fixture = fixture().worker(|worker| worker.max_queued_per_identity = 1);
        let intakes = [intake(&fixture), intake(&fixture)];
        let ids: Vec<String> = (0..8).map(|n| format!("t{n:04}run")).collect();
        let origin = fixture.origin(PeerVia::Direct);
        let decisions: Vec<IntakeDecision> = thread::scope(|scope| {
            let routed: Vec<_> = ids
                .iter()
                .enumerate()
                .map(|(n, id)| {
                    let task =
                        fixture.task(&fixture.requester, id, json!({"profile": HOST_PROFILE}));
                    let intake = &intakes[n % 2];
                    scope.spawn(move || intake.route(task, origin))
                })
                .collect();
            routed
                .into_iter()
                .map(|task| task.join().unwrap())
                .collect()
        });
        for decision in &decisions {
            assert!(
                matches!(
                    decision,
                    IntakeDecision::Acked {
                        followup: Some(_),
                        ..
                    }
                ),
                "{decision:?}"
            );
        }

        let full = TaskState::Terminal {
            reply: TerminalOutcome::BudgetExhausted {
                reason: RefusalReason::WorkQueueFull,
                retry_after: WORK_RETRY_AFTER_CAPACITY,
            },
            sent: false,
        };
        let states: Vec<TaskState> = ids
            .iter()
            .map(|id| fixture.state(id).expect("every task is held"))
            .collect();
        let accepted = states
            .iter()
            .filter(|state| matches!(state, TaskState::Accepted { .. }))
            .count();
        let refused = states.iter().filter(|state| **state == full).count();
        assert_eq!((accepted, refused), (1, ids.len() - 1), "{states:?}");
        assert_eq!(fixture.held_count(), ids.len());
    }

    /// A requester granted 1000 tokens a day whose tombstoned task spent all of them `ago`
    /// seconds back, then routes a task.
    fn route_after_a_spent_tombstone(ago: u64) -> (WorkerFixture, IntakeDecision) {
        let fixture = fixture();
        let overrides = BudgetOverrides {
            max_tokens_per_day: Some(1_000),
            ..BudgetOverrides::default()
        };
        fixture.grant(&fixture.requester, overrides);
        fixture.seed(vec![WorkerFixture::tombstoned_spent(
            &fixture.requester.identity,
            "s0001abc",
            1_000,
            ago,
        )]);
        let decision = route(&fixture, &intake(&fixture), coding(&fixture, TASK));
        (fixture, decision)
    }

    fn is_tombstone(state: Option<TaskState>) -> bool {
        matches!(state, Some(TaskState::Tombstone { .. }))
    }

    #[test]
    fn a_tombstone_spent_23_hours_ago_is_kept_and_still_counts_against_the_tokens() {
        let (fixture, decision) = route_after_a_spent_tombstone(23 * 3_600);
        let outcome = TerminalOutcome::BudgetExhausted {
            reason: RefusalReason::TokenCeiling,
            retry_after: 3_600,
        };
        assert_finished(&fixture, decision, TASK, outcome);
        assert!(is_tombstone(fixture.state("s0001abc")));
    }

    #[test]
    fn a_tombstone_spent_25_hours_ago_is_kept_but_no_longer_counts() {
        let (fixture, decision) = route_after_a_spent_tombstone(25 * 3_600);
        assert_accepted(&fixture, decision, TASK, TASK, SessionFlag::Fresh);
        assert!(is_tombstone(fixture.state("s0001abc")));
    }

    #[test]
    fn a_cancel_landing_while_a_box_is_removed_is_what_the_task_is_answered_with() {
        for fail in [false, true] {
            let fixture = fixture();
            expired_session(&fixture);
            let cache_dir = fixture.cache_dir();
            let requester = fixture.requester.identity.clone();
            let removals = Arc::new(Removals {
                fail,
                during: Some(Box::new(move || {
                    let by = CancelBy::Requester(requester.clone());
                    WorkQueue::open(&cache_dir)
                        .unwrap()
                        .request_cancel(TASK, by, WORK_NOW)
                        .unwrap();
                })),
                ..Removals::default()
            });
            let intake = intake_with(&fixture, removals);

            let decision = route(&fixture, &intake, coding(&fixture, TASK));
            assert_finished(&fixture, decision, TASK, FailureReason::Cancelled.into());
        }
    }

    #[test]
    fn a_cancel_is_taken_while_a_box_removal_is_still_running() {
        let fixture = fixture();
        expired_session(&fixture);
        let (removing, removal_started) = mpsc::channel();
        let (cancelled, cancel_taken) = mpsc::channel();
        let cancel_taken = Mutex::new(cancel_taken);
        let removals = Arc::new(Removals {
            during: Some(Box::new(move || {
                removing.send(()).unwrap();
                cancel_taken
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(10))
                    .expect("the cancel is taken while the removal runs");
            })),
            ..Removals::default()
        });
        let intake = intake_with(&fixture, removals);

        let task = coding(&fixture, TASK);
        let origin = fixture.origin(PeerVia::Direct);
        thread::scope(|scope| {
            let intake = &intake;
            let task = scope.spawn(move || intake.route(task, origin));
            removal_started.recv().unwrap();
            let cancel = fixture.cancel(&fixture.requester, CANCEL, TASK);
            assert_eq!(
                route(&fixture, intake, cancel),
                IntakeDecision::Acked {
                    ack_id: CANCEL.to_string(),
                    followup: None,
                }
            );
            cancelled.send(()).unwrap();
            let decision = task.join().unwrap();
            assert_finished(&fixture, decision, TASK, FailureReason::Cancelled.into());
        });
    }

    /// A slot carrying `intake` as its work inbox, with every idle line kept.
    fn worker_slot(intake: Arc<WorkIntake<FakeRuntime>>) -> (Arc<MeshSlot>, Arc<RecordingIdleSink>) {
        let slot = Arc::new(MeshSlot::default());
        slot.set_work_inbox(intake);
        let idle = RecordingIdleSink::new(true);
        slot.set_idle(Arc::clone(&idle) as Arc<dyn IdleSink>);
        (slot, idle)
    }

    fn owed(decision: IntakeDecision) -> Followup {
        match decision {
            IntakeDecision::Acked {
                followup: Some(followup),
                ..
            } => *followup,
            other => panic!("no followup is owed: {other:?}"),
        }
    }

    /// Carries out each followup on `slot` at its instant and returns once every send it
    /// started has finished: dropping the runtime waits on its blocking threads.
    fn carry_out(slot: &Arc<MeshSlot>, followups: Vec<(WorkRequester, Followup, Instant)>) {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        {
            let _entered = runtime.enter();
            for (requester, followup, now) in followups {
                Arc::clone(slot).send_work_followup_at(requester, followup, now);
            }
        }
        drop(runtime);
    }

    /// Every reply id it is handed, each send succeeding.
    #[derive(Default)]
    struct RecordingSender {
        sent: Mutex<Vec<String>>,
    }

    impl ReplySender for RecordingSender {
        fn send(&self, _destination: &str, reply: OutboundPeer) -> anyhow::Result<()> {
            self.sent.lock().unwrap().push(reply.id);
            Ok(())
        }
    }

    /// `carry_out` with each reply sent through `sender`.
    fn carry_out_through(
        slot: &MeshSlot,
        sender: &Arc<RecordingSender>,
        followups: Vec<(WorkRequester, Followup)>,
    ) {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        {
            let _entered = runtime.enter();
            for (requester, followup) in followups {
                let sender = Arc::clone(sender) as Arc<dyn ReplySender>;
                slot.send_work_followup_via(requester, followup, Instant::now(), sender);
            }
        }
        drop(runtime);
    }

    /// The replies to `tasks` the slot tried to send, read from their warns: a slot with
    /// the mesh off fails every send, after the point where a reply is owed.
    fn reply_attempts(fixture: &WorkerFixture, tasks: &[&str]) -> Vec<String> {
        let ours: Vec<String> = tasks
            .iter()
            .flat_map(|task| [accepted_reply_id(task), terminal_reply_id(task)])
            .collect();
        let lead = "Mesh work reply ";
        let tail = format!(
            " to instance {} could not be sent: mesh is off",
            short(&fixture.requester.destination)
        );
        warn_snapshot()
            .iter()
            .filter_map(|line| line.strip_prefix(lead)?.strip_suffix(tail.as_str()))
            .filter(|id| ours.iter().any(|ours| ours == id))
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn a_slot_answers_an_accepted_task_with_one_accepted_reply_after_the_ack_on_either_route() {
        install_log_collector();
        for (via, id) in [
            (PeerVia::Direct, "t0001dir"),
            (PeerVia::StoreAndForward, "t0001saf"),
        ] {
            let fixture = fixture();
            let intake = Arc::new(intake(&fixture));
            let (slot, idle) = worker_slot(intake);
            let inbox = PeerSurface::work_inbox(&*slot).expect("the slot holds the work inbox");

            let decision = inbox.route(coding(&fixture, id), fixture.origin(via));
            let IntakeDecision::Acked { ack_id, .. } = &decision else {
                panic!("not acknowledged: {decision:?}");
            };
            assert_eq!(ack_id, id);
            let followup = owed(decision);
            assert_eq!(followup.reply.id, accepted_reply_id(id));
            assert_eq!(followup.refusal, None);
            carry_out(
                &slot,
                vec![(fixture.requester.requester(via), followup, Instant::now())],
            );

            assert_eq!(
                reply_attempts(&fixture, &[id]),
                [accepted_reply_id(id)],
                "{via:?}"
            );
            assert!(idle.texts().is_empty(), "{:?}", idle.texts());
            assert!(
                matches!(fixture.state(id), Some(TaskState::Accepted { .. })),
                "{via:?}"
            );
        }
    }

    #[test]
    fn a_flood_of_stored_tasks_refused_for_one_reason_earns_one_reply_and_one_owner_line() {
        install_log_collector();
        let fixture = fixture();
        let intake = Arc::new(intake(&fixture));
        let (slot, idle) = worker_slot(Arc::clone(&intake));
        let ids: Vec<String> = (0..5).map(|n| format!("f{n:04}abc")).collect();
        let now = Instant::now();
        let followups = ids
            .iter()
            .map(|id| {
                let task = fixture.task(
                    &fixture.requester,
                    id,
                    json!({"profile": UNGRANTED_PROFILE}),
                );
                let followup = owed(intake.route(task, fixture.origin(PeerVia::StoreAndForward)));
                assert_eq!(
                    followup.refusal.as_ref().map(|refusal| refusal.reason),
                    Some(RefusalReason::NoProfile)
                );
                (
                    fixture.requester.requester(PeerVia::StoreAndForward),
                    followup,
                    now,
                )
            })
            .collect();
        carry_out(&slot, followups);

        let tasks: Vec<&str> = ids.iter().map(String::as_str).collect();
        assert_eq!(
            reply_attempts(&fixture, &tasks),
            [terminal_reply_id(&ids[0])]
        );
        let lines = idle.texts();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].contains("a task named a profile it may not use"),
            "{}",
            lines[0]
        );
        assert!(
            matches!(
                fixture.state(&ids[0]),
                Some(TaskState::Terminal { sent: false, .. })
            ),
            "a reply that could not go stays owed"
        );
        for id in &ids[1..] {
            assert!(is_tombstone(fixture.state(id)), "{id} withheld but not settled");
        }
    }

    #[test]
    fn a_day_window_refusal_is_not_told_again_an_hour_later() {
        install_log_collector();
        let fixture = fixture();
        let overrides = BudgetOverrides {
            max_tokens_per_day: Some(1_000),
            ..BudgetOverrides::default()
        };
        fixture.grant(&fixture.requester, overrides);
        fixture.seed(vec![WorkerFixture::tombstoned_spent(
            &fixture.requester.identity,
            "s0001abc",
            1_000,
            3_600,
        )]);
        let intake = Arc::new(intake(&fixture));
        let (slot, _idle) = worker_slot(Arc::clone(&intake));
        let now = Instant::now();
        let followups = [("d0001abc", now), ("d0002abc", now + Duration::from_secs(3_601))]
            .into_iter()
            .map(|(id, at)| {
                let followup = owed(intake.route(
                    coding(&fixture, id),
                    fixture.origin(PeerVia::StoreAndForward),
                ));
                let refusal = followup.refusal.as_ref().expect("the task is refused");
                assert_eq!(
                    (refusal.reason, refusal.window),
                    (RefusalReason::TokenCeiling, RefusalWindow::Day)
                );
                (fixture.requester.requester(PeerVia::StoreAndForward), followup, at)
            })
            .collect();
        carry_out(&slot, followups);

        assert_eq!(
            reply_attempts(&fixture, &["d0001abc", "d0002abc"]),
            [terminal_reply_id("d0001abc")]
        );
        assert!(is_tombstone(fixture.state("d0002abc")));
    }

    #[test]
    fn a_terminal_reply_is_settled_once() {
        let fixture = fixture();
        let intake = intake(&fixture);
        let task = fixture.task(
            &fixture.requester,
            TASK,
            json!({"profile": UNGRANTED_PROFILE}),
        );
        route(&fixture, &intake, task);

        intake.reply_settled(TASK, &accepted_reply_id(TASK));
        assert!(matches!(
            fixture.state(TASK),
            Some(TaskState::Terminal { sent: false, .. })
        ));

        intake.reply_settled(TASK, &terminal_reply_id(TASK));
        let settled = fixture.state(TASK);
        assert!(is_tombstone(settled.clone()), "{settled:?}");
        let file = fs::read(fixture.queue().path()).unwrap();

        intake.reply_settled(TASK, &terminal_reply_id(TASK));
        assert_eq!(fixture.state(TASK), settled);
        assert_eq!(fs::read(fixture.queue().path()).unwrap(), file);
    }

    #[test]
    fn settling_an_accepted_task_changes_nothing() {
        let fixture = fixture();
        let intake = intake(&fixture);
        route(&fixture, &intake, coding(&fixture, TASK));
        let accepted = fixture.state(TASK);

        for reply in [accepted_reply_id(TASK), terminal_reply_id(TASK)] {
            intake.reply_settled(TASK, &reply);
            assert_eq!(fixture.state(TASK), accepted);
        }
    }

    #[test]
    fn a_terminal_reply_is_owed_to_one_claimant_only() {
        let fixture = fixture();
        let intake = intake(&fixture);
        for id in [TASK, "t0002abc"] {
            let task = fixture.task(
                &fixture.requester,
                id,
                json!({"profile": UNGRANTED_PROFILE}),
            );
            route(&fixture, &intake, task);
        }
        let now = unix_secs(SystemTime::now());

        assert!(intake.reply_owed(TASK, &accepted_reply_id(TASK)));
        assert!(intake.reply_owed(TASK, &terminal_reply_id(TASK)));
        assert!(!intake.reply_owed(TASK, &terminal_reply_id(TASK)));

        assert!(
            fixture
                .queue()
                .claim_reply("t0002abc", now)
                .unwrap()
                .is_some()
        );
        assert!(!intake.reply_owed("t0002abc", &terminal_reply_id("t0002abc")));
        assert!(!intake.reply_owed("t0009abc", &terminal_reply_id("t0009abc")));
    }

    #[test]
    fn a_terminal_followup_carried_out_twice_is_sent_once() {
        let fixture = fixture();
        let intake = Arc::new(intake(&fixture));
        let (slot, _idle) = worker_slot(Arc::clone(&intake));
        let task = fixture.task(
            &fixture.requester,
            TASK,
            json!({"profile": UNGRANTED_PROFILE}),
        );
        let followup = owed(intake.route(task, fixture.origin(PeerVia::Direct)));
        let requester = fixture.requester.requester(PeerVia::Direct);
        let sender = Arc::new(RecordingSender::default());

        carry_out_through(&slot, &sender, vec![(requester.clone(), followup.clone())]);
        let settled = fixture.state(TASK);
        assert!(is_tombstone(settled.clone()), "{settled:?}");
        let file = fs::read(fixture.queue().path()).unwrap();

        carry_out_through(&slot, &sender, vec![(requester, followup)]);
        assert_eq!(*sender.sent.lock().unwrap(), [terminal_reply_id(TASK)]);
        assert_eq!(fixture.state(TASK), settled);
        assert_eq!(fs::read(fixture.queue().path()).unwrap(), file);
    }

    #[test]
    fn a_stored_task_resent_after_its_terminal_reply_settled_is_not_answered_again() {
        let fixture = fixture();
        let intake = Arc::new(intake(&fixture));
        let (slot, _idle) = worker_slot(Arc::clone(&intake));
        let requester = fixture.requester.requester(PeerVia::StoreAndForward);
        let sender = Arc::new(RecordingSender::default());
        let refused = || {
            fixture.task(
                &fixture.requester,
                TASK,
                json!({"profile": UNGRANTED_PROFILE}),
            )
        };
        let followup = owed(intake.route(refused(), fixture.origin(PeerVia::StoreAndForward)));
        carry_out_through(&slot, &sender, vec![(requester.clone(), followup)]);
        assert!(is_tombstone(fixture.state(TASK)));

        let resent = intake.route(refused(), fixture.origin(PeerVia::StoreAndForward));
        let IntakeDecision::Acked { followup, .. } = resent else {
            panic!("the resend is not acknowledged: {resent:?}");
        };
        let again = followup.map(|followup| (requester, *followup));
        carry_out_through(&slot, &sender, again.into_iter().collect());
        assert_eq!(*sender.sent.lock().unwrap(), [terminal_reply_id(TASK)]);
        assert!(is_tombstone(fixture.state(TASK)));
    }
}
