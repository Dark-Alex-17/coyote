//! The worker's task intake. A task from a granted peer is judged and admitted to the work
//! queue in one commit before it is acknowledged, so the one terminal reply a task gets is
//! durable by the time the requester hears the task arrived. A requester's cancel notice
//! comes through here too.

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
use crate::mesh::work::sessions::{OpenedSession, WorkSessions};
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

pub(crate) struct WorkIntake {
    trust: Arc<TrustStore>,
    profiles: ProfileSet,
    budget: WorkBudget,
    enabled: bool,
    cache_dir: PathBuf,
    work_root: PathBuf,
    session_ttl: Duration,
    queue: Mutex<WorkQueue>,
    /// Held from loading the sessions index to saving it, so the index, which has no lock
    /// of its own, changes one writer at a time; the scheduler holds it too.
    sessions: Arc<Mutex<()>>,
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

impl WorkIntake {
    pub(crate) fn new(
        config: &WorkerConfig,
        trust: Arc<TrustStore>,
        profiles: ProfileSet,
        queue: WorkQueue,
        cache_dir: PathBuf,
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
        }
    }

    /// Shares the sessions lock with the scheduler, which removes evicted sessions.
    pub(crate) fn with_sessions_lock(mut self, lock: Arc<Mutex<()>>) -> Self {
        self.sessions = lock;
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

    /// The sessions this pushes out are saved as pending removals, which the scheduler
    /// carries out, so no `sbx` call runs here.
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
        sessions.evict_expired(now);
        let opened = sessions.resume_or_fresh(
            &envelope.identity,
            &envelope.destination,
            &envelope.thread,
            kind,
            now,
        );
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

impl WorkInbox for WorkIntake {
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
    use crate::mesh::MeshSlot;
    use crate::mesh::events::MeshHooks;
    use crate::mesh::idle::IdleSink;
    use crate::mesh::limits::{RefusalReason, RefusalWindow};
    use crate::mesh::message::{
        OutboundPeer, Part, PeerSurface, PeerVia, ReplySender, WorkRequester,
    };
    use crate::mesh::request::short;
    use crate::mesh::test_support::work::{
        BOXED_PROFILE, HOST_PROFILE, UNGRANTED_PROFILE, WORK_NOW, WorkPeer, WorkerFixture,
    };
    use crate::mesh::test_support::{RecordingIdleSink, TestNode, t_epoch};
    use crate::mesh::trust::TrustOptions;
    use crate::mesh::work::constants::{
        WORK_HELD_MAX, WORK_HELD_MAX_PER_IDENTITY, WORK_RETRY_AFTER_CAPACITY,
        WORK_SESSION_MAX_PER_IDENTITY,
    };
    use crate::mesh::work::fields::SessionFlag;
    use crate::mesh::work::grant::{BudgetOverrides, UsdAmount};
    use crate::mesh::work::input::work_inputs_dir;
    use crate::mesh::work::queue::work_queue_dir;
    use crate::mesh::work::sessions::work_sessions_path;
    use crate::mesh::work::task::{accepted_reply_id, terminal_reply_id};
    use crate::testing::{debug_snapshot, info_snapshot, install_log_collector, warn_snapshot};

    use serde_json::json;
    use std::fs;
    use std::thread;
    use std::time::Instant;

    const TASK: &str = "t0001abc";
    const CANCEL: &str = "c0001abc";

    fn fixture() -> WorkerFixture {
        WorkerFixture::new(TestNode::new("intake"))
    }

    fn intake(fixture: &WorkerFixture) -> WorkIntake {
        WorkIntake::new(
            fixture.config(),
            Arc::clone(&fixture.trust),
            fixture.profiles(),
            fixture.queue(),
            fixture.cache_dir(),
            TaskReports::hooks_only(MeshHooks::default()),
        )
    }

    fn route(fixture: &WorkerFixture, intake: &WorkIntake, message: PeerMessage) -> IntakeDecision {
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
                sessions
                    .resume_or_fresh(
                        &parse_hash(&fixture.requester.identity).unwrap(),
                        &parse_hash(&fixture.requester.destination).unwrap(),
                        thread,
                        IsolationKind::Box,
                        t_epoch(*at),
                    )
                    .key
                    .box_name()
                    .as_str()
                    .to_string()
            })
            .collect();
        assert!(sessions.pending_removals().is_empty());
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

    /// The box names of the sessions waiting for the scheduler to remove them.
    fn pending_removals(fixture: &WorkerFixture) -> Vec<String> {
        let index: Value = serde_json::from_str(&sessions_index(fixture)).unwrap();
        index["removing"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|session| session["box_name"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn work_turned_off_refuses_a_task_as_an_unknown_kind() {
        let fixture = fixture().worker(|worker| worker.enabled = false);
        let decision = route(&fixture, &intake(&fixture), coding(&fixture, TASK));
        assert_refused_before_admission(&fixture, decision, CoreRefusal::unknown_kind());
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

    #[test]
    fn a_queue_gone_unreadable_answers_a_new_task_with_silence_and_keeps_the_file() {
        let fixture = fixture();
        let intake = intake(&fixture);
        let path = fixture.queue().path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "{\"v\": 1, \"tasks\": [").unwrap();

        let decision = route(&fixture, &intake, coding(&fixture, TASK));
        assert_eq!(decision, IntakeDecision::Silent);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "{\"v\": 1, \"tasks\": ["
        );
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
    fn an_expiry_of_zero_is_valid_and_always_expired() {
        let fixture = fixture();
        let task = fixture.task(
            &fixture.requester,
            TASK,
            json!({"profile": BOXED_PROFILE, "expires_at_secs": 0}),
        );
        let decision = route(&fixture, &intake(&fixture), task);
        assert_finished(&fixture, decision, TASK, FailureReason::Expired.into());
    }

    #[test]
    fn an_expiry_of_the_largest_uint_never_expires() {
        let fixture = fixture();
        let task = fixture.task(
            &fixture.requester,
            TASK,
            json!({"profile": BOXED_PROFILE, "expires_at_secs": u64::MAX}),
        );
        let decision = route(&fixture, &intake(&fixture), task);
        assert_accepted(&fixture, decision, TASK, TASK, SessionFlag::Fresh);
    }

    #[test]
    fn an_expiry_that_is_not_a_uint_is_answered_invalid_params() {
        for (n, expires) in [json!("soon"), json!(-1), json!(1.5), json!(true)]
            .into_iter()
            .enumerate()
        {
            let fixture = fixture();
            let id = format!("t{n:04}exp");
            let task = fixture.task(
                &fixture.requester,
                &id,
                json!({"profile": BOXED_PROFILE, "expires_at_secs": expires}),
            );
            let decision = route(&fixture, &intake(&fixture), task);
            assert_finished(&fixture, decision, &id, FieldsRefusal::InvalidParams.into());
        }
    }

    #[test]
    fn a_task_is_not_answered_expired_while_the_clock_in_whole_seconds_reads_its_deadline() {
        let fixture = fixture();
        let intake = intake(&fixture);
        let arriving = |id: &str, after_deadline: Duration| {
            let task = fixture.task(
                &fixture.requester,
                id,
                json!({"profile": BOXED_PROFILE, "expires_at_secs": WORK_NOW}),
            );
            let origin = Origin {
                via: PeerVia::Direct,
                received_at: t_epoch(WORK_NOW) + after_deadline,
            };
            intake.route(task, origin)
        };

        for (id, after_deadline) in [
            ("t0001abc", Duration::ZERO),
            ("t0002abc", Duration::from_millis(999)),
        ] {
            let decision = arriving(id, after_deadline);
            assert_accepted(&fixture, decision, id, id, SessionFlag::Fresh);
        }
        let decision = arriving("t0003abc", Duration::from_secs(1));
        assert_finished(
            &fixture,
            decision,
            "t0003abc",
            FailureReason::Expired.into(),
        );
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
    fn a_stored_task_that_arrived_truncated_or_lossy_is_answered_failed_and_never_run() {
        let fixture = fixture();
        let intake = intake(&fixture);
        for (id, truncated, lossy, reason) in [
            ("t0001saf", true, false, FailureReason::Truncated),
            ("t0002saf", false, true, FailureReason::Undecodable),
        ] {
            let mut task = coding(&fixture, id);
            task.content_truncated = truncated;
            task.content_lossy = lossy;
            let decision = intake.route(task, fixture.origin(PeerVia::StoreAndForward));
            assert_finished(&fixture, decision, id, reason.into());
            assert_eq!(input_of(&fixture, id), None, "{id} has nothing to run");
        }
    }

    #[test]
    fn an_unknown_profile_is_answered_no_profile() {
        let fixture = fixture();
        let task = fixture.task(&fixture.requester, TASK, json!({"profile": "nonesuch"}));
        let decision = route(&fixture, &intake(&fixture), task);
        assert_finished(&fixture, decision, TASK, FieldsRefusal::NoProfile.into());
    }

    #[test]
    fn a_profile_differing_from_an_offered_name_in_case_or_by_a_look_alike_is_answered_no_profile()
    {
        let fixture = fixture();
        let intake = intake(&fixture);
        for (n, near_miss) in ["Coding", "CODING", "c\u{43e}ding", "cod\u{131}ng"]
            .into_iter()
            .enumerate()
        {
            let id = format!("t{n:04}nea");
            let task = fixture.task(&fixture.requester, &id, json!({"profile": near_miss}));
            let decision = route(&fixture, &intake, task);
            assert_finished(&fixture, decision, &id, FieldsRefusal::NoProfile.into());
        }
    }

    #[test]
    fn a_task_naming_budgets_or_profiles_leaves_the_stored_grant_unchanged() {
        let fixture = fixture();
        let intake = intake(&fixture);
        let trust_file = fs::read(fixture.trust.path()).unwrap();
        let grant = fixture.trust.work_grant(&fixture.requester.identity);
        let widening = json!({
            "max_tokens_per_day": 9_000_000_000u64,
            "max_cost_usd_per_day": 1_000_000.0,
            "profiles": "all",
            "overrides": {"max_tokens_per_day": 9_000_000_000u64},
        });
        let mut in_work = json!({"profile": HOST_PROFILE});
        in_work
            .as_object_mut()
            .unwrap()
            .extend(widening.as_object().unwrap().clone());
        let mut beside_work = fixture.task(
            &fixture.requester,
            "t0002wid",
            json!({"profile": HOST_PROFILE}),
        );
        let mut fields = widening.clone();
        fields["work"] = json!({"profile": HOST_PROFILE});
        beside_work.fields = Some(fields);
        let mut in_params = json!({"profile": BOXED_PROFILE, "params": {"repo": "coyote"}});
        in_params["params"]
            .as_object_mut()
            .unwrap()
            .extend(widening.as_object().unwrap().clone());

        for task in [
            fixture.task(&fixture.requester, "t0001wid", in_work),
            beside_work,
            fixture.task(&fixture.requester, "t0003wid", in_params),
        ] {
            let id = task.message_id.clone();
            let decision = route(&fixture, &intake, task);
            assert!(
                matches!(decision, IntakeDecision::Acked { .. }),
                "{id}: {decision:?}"
            );
        }

        assert_eq!(fs::read(fixture.trust.path()).unwrap(), trust_file);
        assert_eq!(fixture.trust.work_grant(&fixture.requester.identity), grant);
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
    fn a_task_on_the_thread_from_another_destination_of_the_identity_gets_a_fresh_session() {
        let fixture = fixture().worker(|worker| worker.max_queued_per_identity = 0);
        fixture
            .trust
            .trust_identity(
                &fixture.live_mesh(),
                &fixture.requester.identity,
                TrustOptions::default(),
                t_epoch(WORK_NOW),
            )
            .unwrap();
        let intake = intake(&fixture);
        let decision = route(&fixture, &intake, coding(&fixture, TASK));
        assert_accepted(&fixture, decision, TASK, TASK, SessionFlag::Fresh);

        let sibling = WorkPeer {
            identity: fixture.requester.identity.clone(),
            destination: "12".repeat(16),
        };
        let mut from_sibling = fixture.task(
            &sibling,
            "t0002abc",
            json!({"profile": BOXED_PROFILE, "params": {"repo": "coyote"}}),
        );
        from_sibling.thread = Some(TASK.to_string());
        let decision = route(&fixture, &intake, from_sibling);
        assert_accepted(&fixture, decision, "t0002abc", TASK, SessionFlag::Fresh);
    }

    #[test]
    fn the_sessions_lock_given_to_the_intake_is_the_one_it_holds() {
        let fixture = fixture();
        let lock = Arc::new(Mutex::new(()));

        let shared = intake(&fixture).with_sessions_lock(Arc::clone(&lock));
        assert!(Arc::ptr_eq(&shared.sessions, &lock));
        assert!(!Arc::ptr_eq(&intake(&fixture).sessions, &lock));
    }

    #[test]
    fn an_expired_session_is_left_pending_removal_for_the_scheduler() {
        let fixture = fixture();
        let old = expired_session(&fixture);

        let decision = route(&fixture, &intake(&fixture), coding(&fixture, TASK));
        assert_accepted(&fixture, decision, TASK, TASK, SessionFlag::Fresh);
        assert_eq!(pending_removals(&fixture), [old]);
        assert_eq!(indexed_sessions(&fixture), 1);
    }

    #[test]
    fn a_session_past_the_requester_bound_leaves_the_least_recent_pending_removal() {
        let fixture = fixture();
        let held = seed_full_identity(&fixture);

        let decision = route(&fixture, &intake(&fixture), coding(&fixture, TASK));
        assert_accepted(&fixture, decision, TASK, TASK, SessionFlag::Fresh);
        assert_eq!(pending_removals(&fixture), held[..1].to_vec());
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

    /// A slot carrying `intake` as its work inbox, with every idle line kept.
    fn worker_slot(intake: Arc<WorkIntake>) -> (Arc<MeshSlot>, Arc<RecordingIdleSink>) {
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
        reply_attempts_to(&fixture.requester, tasks)
    }

    /// `reply_attempts` for the replies addressed to `peer`.
    fn reply_attempts_to(peer: &WorkPeer, tasks: &[&str]) -> Vec<String> {
        let ours: Vec<String> = tasks
            .iter()
            .flat_map(|task| [accepted_reply_id(task), terminal_reply_id(task)])
            .collect();
        let lead = "Mesh work reply ";
        let tail = format!(
            " to instance {} could not be sent: mesh is off",
            short(&peer.destination)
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
            assert!(
                is_tombstone(fixture.state(id)),
                "{id} withheld but not settled"
            );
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
        let followups = [
            ("d0001abc", now),
            ("d0002abc", now + Duration::from_secs(3_601)),
        ]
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
            (
                fixture.requester.requester(PeerVia::StoreAndForward),
                followup,
                at,
            )
        })
        .collect();
        carry_out(&slot, followups);

        assert_eq!(
            reply_attempts(&fixture, &["d0001abc", "d0002abc"]),
            [terminal_reply_id("d0001abc")]
        );
        assert!(is_tombstone(fixture.state("d0002abc")));
    }

    /// A worker on which the next task of both granted requesters is refused for `reason`.
    fn over_budget_for(reason: RefusalReason) -> WorkerFixture {
        let fixture = match reason {
            RefusalReason::WorkQueueFull => fixture().worker(|worker| worker.queue_max = 1),
            _ => fixture(),
        };
        let mut held = Vec::new();
        for (n, peer) in [&fixture.requester, &fixture.other].into_iter().enumerate() {
            let id = format!("s{n:04}abc");
            let (overrides, record) = match reason {
                RefusalReason::WorkQueueFull => (
                    BudgetOverrides::default(),
                    WorkerFixture::admitted(&peer.identity, &id),
                ),
                RefusalReason::TokenCeiling => (
                    BudgetOverrides {
                        max_tokens_per_day: Some(1_000),
                        ..BudgetOverrides::default()
                    },
                    WorkerFixture::tombstoned_spent(&peer.identity, &id, 1_000, 3_600),
                ),
                RefusalReason::CostCeiling => (
                    BudgetOverrides {
                        max_cost_usd_per_day: UsdAmount::new(1.0),
                        ..BudgetOverrides::default()
                    },
                    WorkerFixture::spent(&peer.identity, &id, 0, 1.0, 3_600),
                ),
                other => panic!("{other:?} is not a work budget"),
            };
            fixture.grant(peer, overrides);
            held.push(record);
        }
        fixture.seed(held);
        fixture
    }

    #[test]
    fn stored_tasks_over_a_work_budget_earn_one_reply_per_identity_reason_and_window() {
        install_log_collector();
        let budgets = [
            (RefusalReason::WorkQueueFull, RefusalWindow::Hour),
            (RefusalReason::TokenCeiling, RefusalWindow::Day),
            (RefusalReason::CostCeiling, RefusalWindow::Day),
        ];
        for (case, (reason, window)) in budgets.into_iter().enumerate() {
            let fixture = over_budget_for(reason);
            let intake = Arc::new(intake(&fixture));
            let (slot, _idle) = worker_slot(Arc::clone(&intake));
            let now = Instant::now();
            let mut followups = Vec::new();
            let mut routed = Vec::new();
            for (tag, peer) in [('r', &fixture.requester), ('o', &fixture.other)] {
                let ids: Vec<String> = (0..3).map(|n| format!("{tag}{case}{n:03}ab")).collect();
                for id in &ids {
                    let task = fixture.task(peer, id, json!({"profile": HOST_PROFILE}));
                    let followup =
                        owed(intake.route(task, fixture.origin(PeerVia::StoreAndForward)));
                    let refusal = followup.refusal.as_ref().expect("the task is refused");
                    assert_eq!((refusal.reason, refusal.window), (reason, window), "{id}");
                    followups.push((peer.requester(PeerVia::StoreAndForward), followup, now));
                }
                routed.push((peer, ids));
            }
            carry_out(&slot, followups);

            for (peer, ids) in routed {
                let tasks: Vec<&str> = ids.iter().map(String::as_str).collect();
                assert_eq!(
                    reply_attempts_to(peer, &tasks),
                    [terminal_reply_id(&ids[0])],
                    "{reason:?}"
                );
                for id in &ids[1..] {
                    assert!(is_tombstone(fixture.state(id)), "{reason:?} {id}");
                }
            }
        }
    }

    /// A task over a work budget is never dropped silently: on either route the requester
    /// is sent the typed refusal and the worker's queue tells the owner once, with the
    /// budget notice for a spent token budget and the refusal notice otherwise.
    #[test]
    fn a_task_over_a_work_budget_earns_its_reply_and_one_owner_notice_on_either_route() {
        install_log_collector();
        let budgets = [
            RefusalReason::TokenCeiling,
            RefusalReason::CostCeiling,
            RefusalReason::WorkQueueFull,
        ];
        for (case, reason) in budgets.into_iter().enumerate() {
            for (via, tag) in [(PeerVia::Direct, "dir"), (PeerVia::StoreAndForward, "saf")] {
                let fixture = over_budget_for(reason);
                let slot = Arc::new(MeshSlot::default());
                let idle = RecordingIdleSink::new(true);
                slot.set_idle(Arc::clone(&idle) as Arc<dyn IdleSink>);
                let intake = Arc::new(WorkIntake::new(
                    fixture.config(),
                    Arc::clone(&fixture.trust),
                    fixture.profiles(),
                    fixture.queue(),
                    fixture.cache_dir(),
                    TaskReports::worker(&slot),
                ));
                let inbox = Arc::clone(&intake);
                slot.set_work_inbox(inbox);
                let id = format!("b{case}{tag}abc");
                let task = fixture.task(&fixture.requester, &id, json!({"profile": HOST_PROFILE}));

                let followup = owed(intake.route(task, fixture.origin(via)));
                assert_eq!(
                    followup.refusal.as_ref().map(|refusal| refusal.reason),
                    Some(reason)
                );
                carry_out(
                    &slot,
                    vec![(fixture.requester.requester(via), followup, Instant::now())],
                );

                assert_eq!(
                    reply_attempts(&fixture, &[id.as_str()]),
                    [terminal_reply_id(&id)],
                    "{reason:?} {via:?}"
                );
                let peer = short(&fixture.requester.identity);
                let notice = match reason {
                    RefusalReason::TokenCeiling => {
                        format!("task {id} from {peer} hit its token budget after 1000 tokens")
                    }
                    _ => format!("refused task {id} from {peer}: {}", reason.as_str()),
                };
                let lines = idle.texts();
                let told: Vec<&String> =
                    lines.iter().filter(|line| line.contains(&notice)).collect();
                assert_eq!(told.len(), 1, "{reason:?} {via:?}: {lines:?}");
            }
        }
    }

    /// Nothing the peer wrote reaches a log line: not the task's text, its params or the
    /// profile it named, whether the task is accepted, refused or failed at intake.
    #[test]
    fn no_log_line_carries_a_tasks_text_params_or_profile() {
        const MARKER: &str = "zq81";
        const TEXT: &str = "zq81 is in the task text";
        const PARAM: &str = "zq81param";
        const PROFILE: &str = "zq81-profile";
        install_log_collector();
        let fixture = fixture();
        let intake = Arc::new(intake(&fixture));
        let (slot, _idle) = worker_slot(Arc::clone(&intake));
        let tasks = [
            (
                "z0001acc",
                json!({"profile": BOXED_PROFILE, "params": {"repo": PARAM}}),
            ),
            (
                "z0002inv",
                json!({"profile": BOXED_PROFILE, "params": {"repo": PARAM, "branch": PARAM}}),
            ),
            (
                "z0003pro",
                json!({"profile": PROFILE, "params": {"repo": PARAM}}),
            ),
            (
                "z0004exp",
                json!({"profile": BOXED_PROFILE, "params": {"repo": PARAM}, "expires_at_secs": 1}),
            ),
        ];
        let mut followups = Vec::new();
        for (via, (id, work)) in [PeerVia::Direct, PeerVia::StoreAndForward]
            .into_iter()
            .cycle()
            .zip(tasks)
        {
            let mut task = fixture.task(&fixture.requester, id, work);
            task.content = TEXT.to_string();
            let followup = owed(intake.route(task, fixture.origin(via)));
            followups.push((fixture.requester.requester(via), followup, Instant::now()));
        }
        carry_out(&slot, followups);

        assert!(
            matches!(fixture.state("z0001acc"), Some(TaskState::Accepted { .. })),
            "{:?}",
            fixture.state("z0001acc")
        );
        let logged: Vec<String> = [warn_snapshot(), debug_snapshot(), info_snapshot()].concat();
        let leaked: Vec<&String> = logged.iter().filter(|line| line.contains(MARKER)).collect();
        assert!(leaked.is_empty(), "{leaked:?}");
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
