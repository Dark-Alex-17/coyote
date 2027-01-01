//! Questions this node has asked peers and is still waiting on. A `PendingRecord` is the
//! on-disk half, so a question asked in one Coyote process can be answered in the next;
//! `Correlations` is the in-memory half that matches a reply to its question and wakes
//! whoever is waiting for it. `InboundStore` is the mirror image: questions peers asked
//! this node that the envoy escalated to the person at the keyboard, kept apart so a
//! peer's reply can never be matched against one.

use crate::mesh::access::{ACCESS_MAX_PATHS, ACCESS_REASON_MAX_CHARS};
use crate::mesh::jsonl::{JsonlStore, KeyedRecord, LockWait, StoreOptions, StoreRecord};
use crate::mesh::message::{
    Disposition, MAX_PARTS, PEER_CONTENT_MAX_CHARS, PEER_FIELDS_MAX_BYTES, PEER_ID_MAX_CHARS,
    PEER_TITLE_MAX_CHARS, PeerMessage, emitted_fields_len,
};
use crate::mesh::notify::{NoticeText, QuotingError};
use crate::mesh::propagation_fetch::MAX_FETCHED_MESSAGE_BYTES;
use crate::mesh::request::{redact_hashes, short};
use crate::mesh::schema::{Remedy, Store};
use crate::mesh::sent_threads::instances_holding_thread;
use crate::mesh::steering::SteerHandle;
use crate::mesh::wire_path::WirePath;
use crate::mesh::{Rfc3339, canonical_hash, mesh_cache_dir};

use anyhow::{Context, Result, bail};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};
use tokio::sync::Notify;

pub(crate) const PENDING_RECORD_VERSION: u64 = 2;
/// Past this many live records the oldest go, answered ones before open ones: an answer
/// nobody collected is worth less than a question still waiting on one.
pub(crate) const PENDING_MAX_ENTRIES: usize = 256;
/// A question unanswered for this long is forgotten; a reply after that reads as an
/// ordinary message.
pub(crate) const PENDING_TTL: Duration = Duration::from_secs(7 * 24 * 3600);
/// The store keeps the question's first words only, enough to recognise it in a list.
pub(crate) const PENDING_QUESTION_MAX_CHARS: usize = 280;
pub(crate) const DEFAULT_COLLECT_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const INBOUND_RECORD_VERSION: u64 = 2;
/// Past this many escalated questions the oldest go; expiry reuses `PENDING_TTL`.
pub(crate) const INBOUND_MAX_ENTRIES: usize = 256;
/// What the envoy asked the human is kept whole, so a late `.mesh answer` still shows
/// the question as it was put.
pub(crate) const INBOUND_ENVOY_QUESTION_MAX_CHARS: usize = 1_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PendingState {
    Open,
    /// The peer's human has been asked; still waiting, like `Open`, for the answer.
    Escalated,
    Answered,
    /// The peer took the task on and is still running it; waiting, like `Open`, for its
    /// result.
    Accepted,
}

impl PendingState {
    pub(crate) fn awaits_reply(self) -> bool {
        matches!(self, Self::Open | Self::Escalated | Self::Accepted)
    }

    /// Escalation is one-shot: a second `escalated` reply to a question already
    /// `Escalated` is a message, not an answer. Acceptance is one-shot the same way.
    /// A task never moves between the two: an `escalated` reply to an `Accepted` task,
    /// or an `accepted` one to an `Escalated` task, is a message too, since a worker
    /// sends at most one `accepted` per task. A question that was escalated is still
    /// closed by an `accepted` reply, as an open one is.
    fn accepts(self, kind: CorrelationKind, disposition: Disposition) -> bool {
        match self {
            Self::Open => true,
            Self::Escalated => {
                disposition != Disposition::Escalated
                    && !(kind == CorrelationKind::Task && disposition == Disposition::Accepted)
            }
            Self::Accepted => {
                !matches!(disposition, Disposition::Accepted | Disposition::Escalated)
            }
            Self::Answered => false,
        }
    }
}

/// What a correlation was opened for. A question's answer waits to be collected; a
/// message's reply closes it, since nobody collects one. A task stays open through an
/// `accepted` reply and its result waits to be collected like an answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CorrelationKind {
    #[default]
    Ask,
    Message,
    Task,
}

impl CorrelationKind {
    pub(crate) fn is_ask(&self) -> bool {
        *self == Self::Ask
    }

    /// How logs name a record of this kind.
    fn noun(self) -> &'static str {
        match self {
            Self::Ask => "question",
            Self::Message => "message",
            Self::Task => "task",
        }
    }
}

/// Who asked for a send: the person at the prompt or the model through a tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SentBy {
    #[default]
    Human,
    Model,
}

impl SentBy {
    pub(crate) fn is_human(&self) -> bool {
        *self == Self::Human
    }
}

/// One line of `pending-<instance_id>.jsonl`. Unknown fields are rejected, so any layout
/// change bumps `PENDING_RECORD_VERSION` and a reader refuses the whole file on a version
/// it does not write. The one exception is a field added with `#[serde(default)]`, which
/// keeps the version because a line written without it still loads: `reply` is such a
/// field, skipped when `None`, and a line without one loads as a question not yet
/// answered; `kind` is another, skipped for a question, so a line without one loads as
/// a question; `profile` is a third, skipped when `None`, so a line without one loads as
/// a task that named no profile; `sent_by` is a fourth, skipped for a human send, so a
/// line without one loads as sent by the human.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PendingRecord {
    pub version: u64,
    /// The message id of the question, which the reply names in `in_reply_to`.
    pub id: String,
    /// Lower-hex, the instance the question went to.
    pub peer_destination: String,
    /// Lower-hex, the identity behind that instance when the question was sent.
    pub peer_identity: String,
    /// The conversation the question continues; its own id when it opened one.
    pub thread: String,
    /// The question's first words, at most `PENDING_QUESTION_MAX_CHARS`.
    pub question: String,
    /// RFC 3339 UTC seconds.
    pub sent_at: Rfc3339,
    /// RFC 3339 UTC seconds: when the asker stopped waiting for the first answer.
    pub timeout_at: Rfc3339,
    pub state: PendingState,
    /// The answer, once it has come and until it is collected, so a reply nobody read
    /// before the process ended is still there for the next one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply: Option<PeerMessage>,
    /// A root message's correlation, closed by its reply, or a question's, whose
    /// answer waits to be collected.
    #[serde(default, skip_serializing_if = "CorrelationKind::is_ask")]
    pub kind: CorrelationKind,
    /// The profile a task was sent with, when the sender named one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// Who asked for the send this record tracks; a line without it loads as the human's.
    /// `Human` is never written, so a human send's line is the same bytes as one from
    /// before the field and an older reader still loads it. An older reader refuses a
    /// `Model` line, since unknown fields are rejected, so a downgrade refuses that record
    /// rather than misreading it; that is why the field stays inside `PENDING_RECORD_VERSION`.
    #[serde(default, skip_serializing_if = "SentBy::is_human")]
    pub sent_by: SentBy,
}

pub(crate) const PENDING_STORE: Store = Store {
    store: "pending store",
    record: "pending question",
    version: PENDING_RECORD_VERSION,
    remedy: Remedy::Cache,
};

/// Both stores hold what other sessions asked and sent; like every mesh store, the data
/// file and its lock are owner-only. A write waits on another process's lock for as long
/// as it is held.
const STORE_OPTIONS: StoreOptions = StoreOptions {
    lock_wait: LockWait::Blocking,
};

impl PendingRecord {
    /// A task this node sent that is still open or accepted: the only task a cancel may
    /// name.
    pub(crate) fn is_open_task(&self) -> bool {
        self.kind == CorrelationKind::Task
            && matches!(self.state, PendingState::Open | PendingState::Accepted)
    }
}

impl StoreRecord for PendingRecord {
    // Spelled with its path because the schema scan takes every `: Store =` for a
    // literal; this one names the literal above, which the scan does read.
    const NAMES: crate::mesh::schema::Store = PENDING_STORE;

    fn stamp(&self) -> (&'static str, &str) {
        ("sent_at", self.sent_at.raw())
    }

    fn stamp_time(&self) -> Option<SystemTime> {
        self.sent_at.time()
    }

    /// Refuses anything the reader would refuse on the way back.
    fn validate(&self) -> Result<()> {
        if self.version != PENDING_RECORD_VERSION {
            bail!(
                "A pending question is version {} but this Coyote writes version {PENDING_RECORD_VERSION}; refusing to store it.",
                self.version
            );
        }
        if self.id.is_empty() || self.id.chars().count() > PEER_ID_MAX_CHARS {
            bail!(
                "A pending question's id is empty or longer than {PEER_ID_MAX_CHARS} characters; refusing to store it."
            );
        }
        for (field, stamp) in [("sent_at", &self.sent_at), ("timeout_at", &self.timeout_at)] {
            if stamp.time().is_none() {
                bail!(
                    "A pending question's `{field}` is not an RFC 3339 timestamp; refusing to store it."
                );
            }
        }
        for (field, hash) in [
            ("peer_destination", &self.peer_destination),
            ("peer_identity", &self.peer_identity),
        ] {
            if canonical_hash(hash).as_deref() != Some(hash.as_str()) {
                bail!(
                    "A pending question's {field} is not 32 lowercase hex characters; refusing to store it."
                );
            }
        }
        if self.question.chars().count() > PENDING_QUESTION_MAX_CHARS {
            bail!(
                "A pending question is longer than {PENDING_QUESTION_MAX_CHARS} characters; refusing to store it."
            );
        }
        Ok(())
    }
}

impl KeyedRecord for PendingRecord {
    fn id(&self) -> &str {
        &self.id
    }
}

/// Open questions, newest first, in `<cache_dir>/mesh/pending-<instance_id>.jsonl`. Keyed
/// by instance because a fork asks its own questions and must not collect the original's.
/// Every read parses the whole file and refuses it on the first bad line: a partial list
/// would drop a question silently, and the file is cache, so the remedy is to move it aside.
pub(crate) struct PendingStore {
    file: JsonlStore<PendingRecord>,
}

impl PendingStore {
    pub(crate) fn new(cache_dir: &Path, instance_id: &str) -> Self {
        Self {
            file: JsonlStore::new(
                mesh_cache_dir(cache_dir).join(format!("pending-{instance_id}.jsonl")),
                STORE_OPTIONS,
            ),
        }
    }

    #[cfg(test)]
    pub(crate) fn path(&self) -> &Path {
        self.file.path()
    }

    /// Newest first, with expired questions left out; the file is not touched.
    pub(crate) fn list(&self, now: SystemTime) -> Result<Vec<PendingRecord>> {
        let mut records = self.file.list()?;
        records.retain(|record| !is_expired(record, now));
        Ok(records)
    }

    /// Refuses, with the file untouched, anything the reader would refuse on the way back.
    pub(crate) fn upsert(&self, record: PendingRecord, now: SystemTime) -> Result<()> {
        self.file.upsert_with(record, |records| {
            evict(records, now);
        })
    }

    /// `true` when a record with `id` was there to remove.
    pub(crate) fn remove(&self, id: &str) -> Result<bool> {
        self.file.remove(id)
    }

    #[cfg(test)]
    pub(crate) fn prune(&self, now: SystemTime) -> Result<usize> {
        let removed = self.file.with_locked_if_exists(|mut records| {
            let removed = evict(&mut records, now);
            if removed > 0 {
                self.file.write_all(&records)?;
            }
            Ok(removed)
        })?;
        Ok(removed.unwrap_or(0))
    }

    /// The questions this store still has something to do with, newest first, after
    /// pruning: the ones still awaiting a reply and the answered ones whose reply is on
    /// the line, waiting to be collected. An answered record without a reply has nothing
    /// to show, so it is dropped from the file in the same pass. The file is left as it
    /// was when anything fails.
    pub(crate) fn load_pending(&self, now: SystemTime) -> Result<Vec<PendingRecord>> {
        let pending = self.file.with_locked_if_exists(|mut records| {
            let before = records.len();
            evict(&mut records, now);
            records
                .retain(|record| record.state != PendingState::Answered || record.reply.is_some());
            if records.len() != before {
                self.file.write_all(&records)?;
            }
            Ok(records)
        })?;
        Ok(pending.unwrap_or_default())
    }
}

/// A question or message another session on this cache dir sent, with the instance it
/// was sent from.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct OtherSessionAsk {
    pub instance_id: String,
    pub record: PendingRecord,
}

/// The questions and messages every session on `cache_dir` other than `own_instance_id`
/// sent and still has something to do with (awaiting a reply, or answered with the reply
/// waiting to be collected), newest first. Each `pending-<instance_id>.jsonl` is read as
/// it stands and never written: only the session that asked collects or prunes its own.
/// A store that cannot be read contributes nothing; its own session reports it.
pub(crate) fn other_sessions_asked(
    cache_dir: &Path,
    own_instance_id: &str,
    now: SystemTime,
) -> Vec<OtherSessionAsk> {
    let mut asks: Vec<OtherSessionAsk> = Vec::new();
    for instance_id in pending_instances(cache_dir) {
        if instance_id == own_instance_id {
            continue;
        }
        match PendingStore::new(cache_dir, &instance_id).list(now) {
            Ok(records) => asks.extend(
                records
                    .into_iter()
                    .filter(|record| {
                        record.state != PendingState::Answered || record.reply.is_some()
                    })
                    .map(|record| OtherSessionAsk {
                        instance_id: instance_id.clone(),
                        record,
                    }),
            ),
            Err(err) => log::debug!(
                "Correlations opened from instance {} are left out of `.mesh messaging sent`: {}",
                short(&instance_id),
                redact_hashes(&format!("{err:#}"))
            ),
        }
    }
    asks.sort_by(|a, b| {
        b.record
            .sent_at
            .raw()
            .cmp(a.record.sent_at.raw())
            .then_with(|| a.record.id.cmp(&b.record.id))
    });
    asks
}

/// The instances with a `pending-<instance_id>.jsonl` on `cache_dir`, sorted.
fn pending_instances(cache_dir: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(mesh_cache_dir(cache_dir)) else {
        return Vec::new();
    };
    let mut instances: Vec<String> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let instance_id = name
                .to_str()?
                .strip_prefix("pending-")?
                .strip_suffix(".jsonl")?;
            (!instance_id.is_empty()).then(|| instance_id.to_string())
        })
        .collect();
    instances.sort();
    instances
}

/// The other session of this identity on `cache_dir` a propagated reply belongs to, when
/// it is not this one's. The reply names question `in_reply_to` in `thread` and was
/// signed by `identity`.
///
/// A session owns the reply when its pending store lists the question, in any state,
/// asked of `identity` (the identity test `Correlations::answer` makes), or else when
/// its sent-threads list holds `thread`, which still names the session once the question
/// has aged out. The question is tried first, in every session, because it is checked
/// against the signer; a thread id is minted by whoever opened the conversation and two
/// peers can mint the same one, so a thread match alone can name the wrong session.
/// This session owning it by either test returns `None`, as does no session owning it:
/// the reply is then delivered here as any message is.
///
/// Every file is read as it stands and never written, so a running session's stores are
/// left alone; a file that cannot be read counts as not naming the reply.
pub(crate) fn sibling_owner(
    cache_dir: &Path,
    own_instance_id: &str,
    in_reply_to: &str,
    thread: Option<&str>,
    identity: &str,
    now: SystemTime,
) -> Option<String> {
    let askers = instances_listing(cache_dir, now, |record| {
        record.id == in_reply_to && record.peer_identity.eq_ignore_ascii_case(identity)
    });
    let holders = if askers.is_empty() {
        thread.map_or_else(Vec::new, |thread| {
            instances_holding_thread(cache_dir, thread)
        })
    } else {
        askers
    };
    other_than_own(holders, own_instance_id)
}

/// The other session of this identity on `cache_dir` whose task `task_id`, sent to
/// `identity`, is still awaiting its result, when it is not this one's. Unlike
/// `sibling_owner` there is no thread fallback: only a task record names the owner of a
/// progress notice, so a message that names nothing else is delivered here as before.
pub(crate) fn sibling_task_owner(
    cache_dir: &Path,
    own_instance_id: &str,
    task_id: &str,
    identity: &str,
    now: SystemTime,
) -> Option<String> {
    let senders = instances_listing(cache_dir, now, |record| {
        record.kind == CorrelationKind::Task
            && record.state.awaits_reply()
            && record.id == task_id
            && record.peer_identity.eq_ignore_ascii_case(identity)
    });
    other_than_own(senders, own_instance_id)
}

/// The instances whose pending store lists a record `names` accepts, sorted; a store that
/// cannot be read lists nothing.
fn instances_listing(
    cache_dir: &Path,
    now: SystemTime,
    names: impl Fn(&PendingRecord) -> bool,
) -> Vec<String> {
    pending_instances(cache_dir)
        .into_iter()
        .filter(|instance_id| {
            PendingStore::new(cache_dir, instance_id)
                .list(now)
                .is_ok_and(|records| records.iter().any(&names))
        })
        .collect()
}

fn other_than_own(holders: Vec<String>, own_instance_id: &str) -> Option<String> {
    if holders
        .iter()
        .any(|instance_id| instance_id == own_instance_id)
    {
        return None;
    }
    holders.into_iter().next()
}

/// Holds the correlations in memory to what the store keeps: `evict` applied to their
/// records, newest first, and every entry it drops let go.
fn evict_entries(entries: &mut HashMap<String, Correlation>, now: SystemTime) {
    let mut records: Vec<PendingRecord> =
        entries.values().map(|entry| entry.record.clone()).collect();
    records.sort_by(|a, b| {
        b.sent_at
            .time()
            .cmp(&a.sent_at.time())
            .then_with(|| b.id.cmp(&a.id))
    });
    if evict(&mut records, now) == 0 {
        return;
    }
    let kept: HashSet<String> = records.into_iter().map(|record| record.id).collect();
    entries.retain(|id, _| kept.contains(id));
}

fn is_expired(record: &PendingRecord, now: SystemTime) -> bool {
    is_stale(&record.sent_at, now)
}

/// Expired first, then past `PENDING_MAX_ENTRIES` the oldest answered records, then the
/// oldest messages still awaiting a reply, then the oldest questions; `records` is newest
/// first. A message's reply is filed like any other once its correlation is gone, so
/// losing one costs less than losing a question's.
fn evict(records: &mut Vec<PendingRecord>, now: SystemTime) -> usize {
    let before = records.len();
    records.retain(|record| !is_expired(record, now));
    let mut over = records.len().saturating_sub(PENDING_MAX_ENTRIES);
    let first_to_go: [fn(&PendingRecord) -> bool; 2] = [
        |record: &PendingRecord| record.state == PendingState::Answered,
        |record: &PendingRecord| record.kind == CorrelationKind::Message,
    ];
    for goes in first_to_go {
        let mut index = records.len();
        while over > 0 && index > 0 {
            index -= 1;
            if goes(&records[index]) {
                records.remove(index);
                over -= 1;
            }
        }
    }
    records.truncate(records.len() - over);
    before - records.len()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub(crate) enum InboundKind {
    #[default]
    Question,
    Access,
}

impl InboundKind {
    fn with_article(self) -> &'static str {
        match self {
            Self::Question => "a question",
            Self::Access => "an access request",
        }
    }
}

/// The id is quoted as typed, since a peer may have chosen one that reads as a command.
pub(crate) fn access_not_a_question(id: &str) -> anyhow::Error {
    QuotingError::wrap(NoticeText::from_template(
        "`{id}` is an access request, not a question; decide it with `.mesh files grant {id}` or `.mesh files refuse {id}`",
        &[],
        &[("id", id)],
    ))
}

/// The id is quoted as typed, since a peer may have chosen one that reads as a command.
pub(crate) fn question_not_an_access_request(id: &str) -> anyhow::Error {
    QuotingError::wrap(NoticeText::from_template(
        "`{id}` is a question, not an access request; answer it with `.mesh envoy answer {id}`",
        &[],
        &[("id", id)],
    ))
}

/// One line of `inbound-<instance_id>.jsonl`. Same on-disk discipline as
/// `PendingRecord`: unknown fields are rejected and any layout change bumps
/// `INBOUND_RECORD_VERSION`, except a field added with `#[serde(default)]`, which keeps
/// the version. `kind`, `paths`, `reason`, `session_thread`, `class` and `steer` are
/// such fields: a version 2 line without them loads as an unclassified question with
/// no paths, no reason, no envoy session and no steer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct InboundRecord {
    pub version: u64,
    /// The peer's message id, which the answer names in `in_reply_to`.
    pub id: String,
    /// Lower-hex, the instance that asked.
    pub peer_destination: String,
    /// Lower-hex, the identity behind that instance when it asked.
    pub peer_identity: String,
    pub thread: String,
    /// The question's first words, at most `PENDING_QUESTION_MAX_CHARS`.
    pub question: String,
    /// What the envoy asked the human about the peer's question, empty when it asked
    /// nothing of its own.
    pub envoy_question: String,
    /// RFC 3339 UTC seconds.
    pub received_at: Rfc3339,
    #[serde(default)]
    pub kind: InboundKind,
    /// The paths an access request names; empty for a question.
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub reason: String,
    /// The envoy memory session the run that escalated this question wrote to, so a
    /// late answer lands there. Empty when memory was off or the record predates it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub session_thread: String,
    #[serde(default, skip_serializing_if = "EscalationClass::is_unclassified")]
    pub class: EscalationClass,
    /// Only on a question filed as a `Proposal`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steer: Option<SteerMark>,
}

impl InboundRecord {
    /// Whether the record is `PENDING_TTL` or more old at `now`.
    pub(crate) fn is_expired(&self, now: SystemTime) -> bool {
        is_stale(&self.received_at, now)
    }

    /// `self` as it overwrites `stored`, the row already filed under its id: steer
    /// state this filing leaves unset is kept from `stored`, and a turn already begun
    /// or a delivery made for the same handle stays so, so a re-filing never hands a
    /// steer a second turn or hands it to the model again.
    fn carrying_steer_of(mut self, stored: &InboundRecord) -> Self {
        if self.class.is_unclassified() {
            self.class = stored.class;
        }
        match (&mut self.steer, &stored.steer) {
            (Some(mark), Some(kept)) if mark.handle == kept.handle => mark.absorb(kept),
            (None, kept) => self.steer = kept.clone(),
            _ => {}
        }
        self
    }
}

/// How the envoy filed an escalation. Only a `Proposal` may carry a steer; anything
/// else, a record from before the field included, never steers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum EscalationClass {
    #[default]
    Unclassified,
    Proposal,
}

impl EscalationClass {
    fn is_unclassified(&self) -> bool {
        *self == Self::Unclassified
    }
}

/// A filed steer, kept on disk so a restart neither loses it nor gives it a second turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SteerMark {
    /// Repeats the record's `peer_identity`, `peer_destination` and `id`.
    pub handle: SteerHandle,
    pub proposal: SteerProposal,
    /// Set once, by `InboundStore::advance_steer` with `SteerStep::ClaimTurn`.
    pub turn_begun: bool,
    /// Set once, by `InboundStore::advance_steer` with `SteerStep::Delivered`, when a
    /// request carrying the steer was accepted by the model's provider.
    #[serde(default)]
    pub delivered: bool,
    /// The `mesh_instance_id` of the session the steer was delivered to, set with
    /// `delivered` by `SteerStep::DeliveredTo`. A steer delivered before the field
    /// existed, or to a session with no instance id, names none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_to: Option<String>,
    /// Set once, by `InboundStore::advance_steer` with `SteerStep::OpeningFailed`, when
    /// the steer's own turn was let go without its request being accepted; the claim
    /// then no longer keeps it from a user turn.
    #[serde(default)]
    pub opening_failed: bool,
}

/// One step of a filed steer's progress, each taken at most once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SteerStep<'a> {
    ClaimTurn,
    Delivered,
    /// `Delivered`, naming the session it was delivered to; taken at most once
    /// together with `Delivered`.
    DeliveredTo(&'a str),
    /// Taken only after `ClaimTurn`: only a claimed turn has an opening to fail.
    OpeningFailed,
}

/// What became of one attempt to take a `SteerStep`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StepOutcome {
    /// This attempt took the step and saved it.
    Taken,
    /// The step was taken already, or may not be taken yet.
    Refused,
    /// Nothing was saved: no steer is filed under the id, or the write failed.
    Unsaved,
}

impl SteerMark {
    /// A steer just filed, with no step taken.
    pub(crate) fn new(handle: SteerHandle, proposal: SteerProposal) -> Self {
        Self {
            handle,
            proposal,
            turn_begun: false,
            delivered: false,
            delivered_to: None,
            opening_failed: false,
        }
    }

    /// Whether some route already has the steer: it was delivered, or claimed for an
    /// autonomous turn whose opening may still be in flight in another session.
    pub(crate) fn taken_elsewhere(&self) -> bool {
        self.delivered || (self.turn_begun && !self.opening_failed)
    }

    /// Whether an autonomous turn may still be begun for the steer.
    pub(crate) fn turn_claimable(&self) -> bool {
        !self.turn_begun
    }

    /// Whether the steer was saved delivered to the session whose `mesh_instance_id`
    /// is `session`.
    pub(crate) fn delivered_to_session(&self, session: &str) -> bool {
        self.delivered && self.delivered_to.as_deref() == Some(session)
    }

    fn absorb(&mut self, kept: &SteerMark) {
        self.turn_begun |= kept.turn_begun;
        self.delivered |= kept.delivered;
        if self.delivered_to.is_none() {
            self.delivered_to = kept.delivered_to.clone();
        }
        self.opening_failed |= kept.opening_failed;
    }

    /// Takes `step`; `true` only when it was not taken already and may be taken now.
    fn advance(&mut self, step: SteerStep<'_>) -> bool {
        let taken = match step {
            SteerStep::ClaimTurn => &mut self.turn_begun,
            SteerStep::Delivered => &mut self.delivered,
            SteerStep::DeliveredTo(_) if self.delivered => return false,
            SteerStep::DeliveredTo(session) => {
                self.delivered_to = Some(session.to_string());
                &mut self.delivered
            }
            SteerStep::OpeningFailed if !self.turn_begun => return false,
            SteerStep::OpeningFailed => &mut self.opening_failed,
        };
        !std::mem::replace(taken, true)
    }
}

/// The peer message a steer proposes, capped as a peer message is. Files are never
/// kept, only counted.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SteerProposal {
    pub title: Option<String>,
    pub content: String,
    pub fields: Option<serde_json::Value>,
    pub parts: Vec<SteerPart>,
    /// The file parts the peer's message carried and the proposal left out.
    #[serde(default)]
    pub files_withheld: u32,
}

/// `message::Part` without `File`, so a stored proposal cannot hold one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum SteerPart {
    Text { text: String },
    Data { data: serde_json::Value },
}

#[cfg(test)]
impl InboundRecord {
    /// A question record with stable values, for tests to override field by field.
    pub(crate) fn fixture() -> InboundRecord {
        InboundRecord {
            version: INBOUND_RECORD_VERSION,
            id: "m-1".to_string(),
            peer_destination: "aa".repeat(16),
            peer_identity: "bb".repeat(16),
            thread: "t-1".to_string(),
            question: "may I?".to_string(),
            envoy_question: String::new(),
            received_at: "2026-11-02T00:00:00Z".into(),
            kind: InboundKind::Question,
            paths: Vec::new(),
            reason: String::new(),
            session_thread: String::new(),
            class: EscalationClass::Unclassified,
            steer: None,
        }
    }

    pub(crate) fn steer_fixture(identity: &str, destination: &str, id: &str) -> InboundRecord {
        let proposal = SteerProposal {
            title: None,
            content: format!("tidy the docs for {id}\nand the rest"),
            fields: None,
            parts: Vec::new(),
            files_withheld: 0,
        };
        InboundRecord {
            id: id.to_string(),
            peer_identity: identity.to_string(),
            peer_destination: destination.to_string(),
            class: EscalationClass::Proposal,
            steer: Some(SteerMark::new(
                SteerHandle::mint(identity, destination, id).unwrap(),
                proposal,
            )),
            ..InboundRecord::fixture()
        }
    }

    /// The record with its steer proposing `proposal`; it must carry a steer.
    pub(crate) fn with_proposal(mut self, proposal: SteerProposal) -> InboundRecord {
        self.steer
            .as_mut()
            .expect("the record carries no steer")
            .proposal = proposal;
        self
    }
}

#[cfg(test)]
mod session_thread_serde_tests {
    use super::*;

    fn record(session_thread: &str) -> InboundRecord {
        InboundRecord {
            version: 3,
            id: "m-1".to_string(),
            peer_destination: "aa".repeat(16),
            peer_identity: "bb".repeat(16),
            thread: "t-1".to_string(),
            question: "may I?".to_string(),
            envoy_question: String::new(),
            received_at: "2026-11-02T00:00:00Z".into(),
            kind: InboundKind::default(),
            paths: Vec::new(),
            reason: String::new(),
            session_thread: session_thread.to_string(),
            class: EscalationClass::Unclassified,
            steer: None,
        }
    }

    /// A record with no envoy session writes no `session_thread` key, so its line reads
    /// as it did before the field existed, and both shapes load back unchanged.
    #[test]
    fn an_empty_session_thread_is_left_out_of_the_line() {
        let without = record("");
        let line = serde_json::to_string(&without).unwrap();
        assert!(!line.contains("session_thread"), "{line}");
        assert_eq!(
            serde_json::from_str::<InboundRecord>(&line).unwrap(),
            without
        );

        let with = record("envoy-session-1");
        let line = serde_json::to_string(&with).unwrap();
        assert!(
            line.contains(r#""session_thread":"envoy-session-1""#),
            "{line}"
        );
        assert_eq!(serde_json::from_str::<InboundRecord>(&line).unwrap(), with);
    }
}

pub(crate) const INBOUND_STORE: Store = Store {
    store: "inbound store",
    record: "inbound question",
    version: INBOUND_RECORD_VERSION,
    remedy: Remedy::Cache,
};

impl StoreRecord for InboundRecord {
    const NAMES: crate::mesh::schema::Store = INBOUND_STORE;

    fn stamp(&self) -> (&'static str, &str) {
        ("received_at", self.received_at.raw())
    }

    fn stamp_time(&self) -> Option<SystemTime> {
        self.received_at.time()
    }

    fn validate(&self) -> Result<()> {
        if self.version != INBOUND_RECORD_VERSION {
            bail!(
                "An inbound question is version {} but this Coyote writes version {INBOUND_RECORD_VERSION}; refusing to store it.",
                self.version
            );
        }
        if self.id.is_empty() || self.id.chars().count() > PEER_ID_MAX_CHARS {
            bail!(
                "An inbound question's id is empty or longer than {PEER_ID_MAX_CHARS} characters; refusing to store it."
            );
        }
        if self.received_at.time().is_none() {
            bail!(
                "An inbound question's `received_at` is not an RFC 3339 timestamp; refusing to store it."
            );
        }
        for (field, hash) in [
            ("peer_destination", &self.peer_destination),
            ("peer_identity", &self.peer_identity),
        ] {
            if canonical_hash(hash).as_deref() != Some(hash.as_str()) {
                bail!(
                    "An inbound question's {field} is not 32 lowercase hex characters; refusing to store it."
                );
            }
        }
        if self.question.chars().count() > PENDING_QUESTION_MAX_CHARS {
            bail!(
                "An inbound question is longer than {PENDING_QUESTION_MAX_CHARS} characters; refusing to store it."
            );
        }
        if self.envoy_question.chars().count() > INBOUND_ENVOY_QUESTION_MAX_CHARS {
            bail!(
                "An inbound question's envoy question is longer than {INBOUND_ENVOY_QUESTION_MAX_CHARS} characters; refusing to store it."
            );
        }
        validate_steer(self)?;
        validate_kind_shape(self)
    }
}

impl KeyedRecord for InboundRecord {
    fn id(&self) -> &str {
        &self.id
    }
}

/// What one `adopt_from` merge did: how many rows came over, and this store's expired
/// rows whose ids they took, handed back so the caller can announce them.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Adopted {
    pub(crate) count: usize,
    pub(crate) displaced: Vec<InboundRecord>,
}

/// Escalated inbound questions, newest first, in
/// `<cache_dir>/mesh/inbound-<instance_id>.jsonl`. Kept apart from `PendingStore` so
/// `Correlations` never sees these ids: a peer reply naming one must not read as the
/// answer to a question of ours. Same file discipline as `PendingStore`.
pub(crate) struct InboundStore {
    file: JsonlStore<InboundRecord>,
    /// Moves with every record this store files, re-files, removes or prunes, so a
    /// reader of the open steers can tell its last look is stale. `advance_steer`
    /// does not move it: no step changes the open set. In memory only: a write made
    /// by another process does not move it.
    epoch: AtomicU64,
}

impl InboundStore {
    pub(crate) fn new(cache_dir: &Path, instance_id: &str) -> Self {
        Self {
            file: JsonlStore::new(
                mesh_cache_dir(cache_dir).join(format!("inbound-{instance_id}.jsonl")),
                STORE_OPTIONS,
            ),
            epoch: AtomicU64::new(0),
        }
    }

    pub(crate) fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    pub(crate) fn bump_epoch(&self) {
        self.epoch.fetch_add(1, Ordering::AcqRel);
    }

    #[cfg(test)]
    pub(crate) fn path(&self) -> &Path {
        self.file.path()
    }

    /// Refuses, with the file untouched, anything the reader would refuse on the way
    /// back, a record whose id another peer's open question already carries (an answer
    /// is routed by id, so the human's answer could otherwise go to the second peer), a
    /// record that would change the kind filed under its id, and any rewrite of an
    /// access request: the human grants the paths they read, so those are never swapped.
    /// Hands back the expired row whose id the filing took, so the caller can say it went.
    pub(crate) fn upsert(
        &self,
        record: InboundRecord,
        now: SystemTime,
    ) -> Result<Option<InboundRecord>> {
        match self.file_unless(record, now, |_| None::<Infallible>)? {
            Ok(displaced) => Ok(displaced),
            Err(never) => match never {},
        }
    }

    /// `upsert` behind a rule judged on the store's live contents: `refused_by` sees the
    /// unexpired records under the same lock the insert takes, so what it counts cannot
    /// change between its answer and the write. `Ok(Err(refusal))` is its answer when it
    /// refuses; nothing is written then. Expired rows stay in the file for
    /// `prune_expired`, so the sweep that calls it can say what went; the one exception
    /// is a store already holding `INBOUND_MAX_ENTRIES`, which lets its oldest rows go.
    pub(crate) fn file_unless<E>(
        &self,
        record: InboundRecord,
        now: SystemTime,
        refused_by: impl FnOnce(&[InboundRecord]) -> Option<E>,
    ) -> Result<Result<Option<InboundRecord>, E>> {
        self.file.with_locked(|mut records| {
            let live: Vec<InboundRecord> = records
                .iter()
                .filter(|record| !record.is_expired(now))
                .cloned()
                .collect();
            if let Some(refusal) = refused_by(&live) {
                return Ok(Err(refusal));
            }
            self.insert_under_lock(&mut records, record, now).map(Ok)
        })
    }

    /// The expired row whose id `record` took, if any, is handed back rather than
    /// dropped: it still has an expiry line owed to it.
    fn insert_under_lock(
        &self,
        records: &mut Vec<InboundRecord>,
        record: InboundRecord,
        now: SystemTime,
    ) -> Result<Option<InboundRecord>> {
        record.validate()?;
        let displaced = match records.iter().position(|existing| existing.id == record.id) {
            // An expired row's id is free again; the fresh filing goes to the head so
            // the file stays newest first.
            Some(pos) if records[pos].is_expired(now) => {
                let expired = records.remove(pos);
                records.insert(0, record);
                Some(expired)
            }
            Some(pos) if records[pos].peer_destination != record.peer_destination => bail!(
                "An open question with id {} belongs to another session; refusing to store it.",
                record.id
            ),
            Some(pos) if records[pos].kind != record.kind => bail!(
                "`{}` is already filed as {}; refusing to rewrite it as {}.",
                record.id,
                records[pos].kind.with_article(),
                record.kind.with_article()
            ),
            Some(_) if record.kind == InboundKind::Access => bail!(
                "An access request is decided, never rewritten; refusing to replace `{}`.",
                record.id
            ),
            Some(pos) => {
                // The merge can pair a stored handle with this filing's sender, so the
                // record written is judged again.
                let merged = record.carrying_steer_of(&records[pos]);
                merged.validate()?;
                records[pos] = merged;
                None
            }
            None => {
                records.insert(0, record);
                None
            }
        };
        records.truncate(INBOUND_MAX_ENTRIES);
        self.file.write_all(records)?;
        self.bump_epoch();
        Ok(displaced)
    }

    /// The record with `id`, expired or not; the file is not touched.
    pub(crate) fn get(&self, id: &str) -> Result<Option<InboundRecord>> {
        self.file.get(id)
    }

    /// Takes `step` for the steer filed under `id`, under the store's lock; `true` only
    /// for the call that did, so one steer gets at most one turn and each step is
    /// saved once. `false` when the step was already taken or may not be taken yet,
    /// the record carries no steer, or it is gone.
    pub(crate) fn advance_steer(&self, id: &str, step: SteerStep<'_>) -> Result<bool> {
        Ok(self.take_steer_step(id, step)? == StepOutcome::Taken)
    }

    /// `advance_steer`, telling a step taken before apart from a steer that is gone.
    pub(crate) fn take_steer_step(&self, id: &str, step: SteerStep<'_>) -> Result<StepOutcome> {
        let outcome = self.file.with_locked_if_exists(|mut records| {
            let Some(mark) = records
                .iter_mut()
                .find(|record| record.id == id)
                .and_then(|record| record.steer.as_mut())
            else {
                return Ok(StepOutcome::Unsaved);
            };
            if !mark.advance(step) {
                return Ok(StepOutcome::Refused);
            }
            self.file.write_all(&records)?;
            Ok(StepOutcome::Taken)
        })?;
        Ok(outcome.unwrap_or(StepOutcome::Unsaved))
    }

    /// `true` when a record with `id` was there to remove.
    pub(crate) fn remove(&self, id: &str) -> Result<bool> {
        let removed = self.file.remove(id)?;
        if removed {
            self.bump_epoch();
        }
        Ok(removed)
    }

    /// Newest first, with expired questions left out; the file is not touched.
    pub(crate) fn list(&self, now: SystemTime) -> Result<Vec<InboundRecord>> {
        let mut records = self.file.list()?;
        records.retain(|record| !record.is_expired(now));
        Ok(records)
    }

    /// Takes every expired record out of the file under the store's lock and hands
    /// them back, newest first, so the caller can say what went; the file is rewritten
    /// only when something did. A store with no file yet has nothing to expire.
    pub(crate) fn prune_expired(&self, now: SystemTime) -> Result<Vec<InboundRecord>> {
        let expired = self.file.with_locked_if_exists(|records| {
            let (kept, expired): (Vec<InboundRecord>, Vec<InboundRecord>) = records
                .into_iter()
                .partition(|record| !record.is_expired(now));
            if !expired.is_empty() {
                self.file.write_all(&kept)?;
                self.bump_epoch();
            }
            Ok(expired)
        })?;
        Ok(expired.unwrap_or_default())
    }

    /// Copies `other`'s unexpired questions into this store under one lock and one write;
    /// ids an unexpired row here already carries are left as they are, and `other` is
    /// not touched. An expired row here whose id an incoming row carries gives way to
    /// it, as under `upsert`, and is handed back in `displaced`; the other expired rows
    /// stay for `prune_expired`.
    pub(crate) fn adopt_from(&self, other: &InboundStore, now: SystemTime) -> Result<Adopted> {
        let incoming = other.list(now)?;
        if incoming.is_empty() {
            return Ok(Adopted::default());
        }
        self.file.with_locked(|records| {
            let adopted: Vec<InboundRecord> = incoming
                .into_iter()
                .filter(|record| {
                    !records
                        .iter()
                        .any(|existing| existing.id == record.id && !existing.is_expired(now))
                })
                .collect();
            let count = adopted.len();
            if count == 0 {
                return Ok(Adopted::default());
            }
            // Only an expired row can share an id with an adopted one: live twins were
            // filtered out above.
            let (displaced, mut records): (Vec<InboundRecord>, Vec<InboundRecord>) = records
                .into_iter()
                .partition(|existing| adopted.iter().any(|record| record.id == existing.id));
            records.extend(adopted);
            records.sort_by(|a, b| b.received_at.raw().cmp(a.received_at.raw()));
            records.truncate(INBOUND_MAX_ENTRIES);
            self.file.write_all(&records)?;
            self.bump_epoch();
            Ok(Adopted { count, displaced })
        })
    }
}

/// A steer rides only on a question filed as a proposal, under the handle its own
/// sender and id mint, and carries no more than a peer message may.
pub(crate) fn validate_steer(record: &InboundRecord) -> Result<()> {
    let Some(steer) = &record.steer else {
        return Ok(());
    };
    if record.kind == InboundKind::Access {
        bail!(
            "An inbound access request carries a steer, which only a question may; refusing to store it."
        );
    }
    if record.class != EscalationClass::Proposal {
        bail!(
            "An inbound question carries a steer but was not filed as a proposal; refusing to store it."
        );
    }
    // The record's hashes are already checked canonical, so comparing the handle's
    // fields is comparing it with the handle `SteerHandle::mint` makes of them.
    let handle = &steer.handle;
    if handle.identity() != record.peer_identity
        || handle.destination() != record.peer_destination
        || handle.correlation_id() != record.id
    {
        bail!(
            "An inbound question's steer handle names another sender or message; refusing to store it."
        );
    }
    let proposal = &steer.proposal;
    if proposal
        .title
        .as_ref()
        .is_some_and(|title| title.chars().count() > PEER_TITLE_MAX_CHARS)
    {
        bail!(
            "An inbound steer's title is longer than {PEER_TITLE_MAX_CHARS} characters; refusing to store it."
        );
    }
    if proposal.content.chars().count() > PEER_CONTENT_MAX_CHARS {
        bail!(
            "An inbound steer is longer than {PEER_CONTENT_MAX_CHARS} characters; refusing to store it."
        );
    }
    if proposal
        .fields
        .as_ref()
        .is_some_and(|fields| emitted_fields_len(fields) > PEER_FIELDS_MAX_BYTES)
    {
        bail!(
            "An inbound steer's fields take more than {PEER_FIELDS_MAX_BYTES} bytes; refusing to store it."
        );
    }
    if proposal.parts.len() > MAX_PARTS {
        bail!(
            "An inbound steer has {} parts, more than {MAX_PARTS}; refusing to store it.",
            proposal.parts.len()
        );
    }
    for (index, part) in proposal.parts.iter().enumerate() {
        let oversize = match part {
            SteerPart::Text { text } => text.chars().count() > PEER_CONTENT_MAX_CHARS,
            SteerPart::Data { data } => emitted_fields_len(data) > PEER_FIELDS_MAX_BYTES,
        };
        if oversize {
            bail!(
                "Part {} of an inbound steer is larger than a message part may be; refusing to store it.",
                index + 1
            );
        }
    }
    if steer_proposal_bytes(proposal) > MAX_FETCHED_MESSAGE_BYTES {
        bail!(
            "An inbound steer takes more than {MAX_FETCHED_MESSAGE_BYTES} bytes in all; refusing to store it."
        );
    }
    Ok(())
}

fn steer_proposal_bytes(proposal: &SteerProposal) -> usize {
    let parts: usize = proposal
        .parts
        .iter()
        .map(|part| match part {
            SteerPart::Text { text } => text.len(),
            SteerPart::Data { data } => emitted_fields_len(data),
        })
        .sum();
    proposal.title.as_ref().map_or(0, String::len)
        + proposal.content.len()
        + proposal.fields.as_ref().map_or(0, emitted_fields_len)
        + parts
}

/// The kind-specific fields have to agree with `kind`: a question carries no paths or
/// reason, an access request carries no question text and the paths and reason the
/// wire handler accepted, so a stored record can be granted without being validated
/// again.
fn validate_kind_shape(record: &InboundRecord) -> Result<()> {
    match record.kind {
        InboundKind::Question => {
            if !record.paths.is_empty() || !record.reason.is_empty() {
                bail!(
                    "An inbound question carries paths or a reason, which only an access request may; refusing to store it."
                );
            }
        }
        InboundKind::Access => {
            if !record.question.is_empty() || !record.envoy_question.is_empty() {
                bail!(
                    "An inbound access request carries a question, which only a question may; refusing to store it."
                );
            }
            if record.paths.is_empty() || record.paths.len() > ACCESS_MAX_PATHS {
                bail!(
                    "An inbound access request names between 1 and {ACCESS_MAX_PATHS} paths, not {}; refusing to store it.",
                    record.paths.len()
                );
            }
            for (index, path) in record.paths.iter().enumerate() {
                WirePath::parse(path).with_context(|| {
                    format!(
                        "Requested path {} of {} is not a wire path",
                        index + 1,
                        record.paths.len()
                    )
                })?;
            }
            if record.reason.chars().count() > ACCESS_REASON_MAX_CHARS {
                bail!(
                    "An inbound access request's reason is longer than {ACCESS_REASON_MAX_CHARS} characters; refusing to store it."
                );
            }
        }
    }
    Ok(())
}

/// Whether `stamp`, an RFC 3339 time the reader has already accepted, is `PENDING_TTL`
/// or more before `now`. A stamp in the future (clock stepped back) reads as just made.
fn is_stale(stamp: &Rfc3339, now: SystemTime) -> bool {
    stamp
        .time()
        .is_some_and(|at| now.duration_since(at).unwrap_or_default() >= PENDING_TTL)
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Correlation {
    pub record: PendingRecord,
    pub reply: Option<PeerMessage>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum WaitOutcome {
    Replied(Box<PeerMessage>),
    /// The question is known and still unanswered when the wait ran out.
    Pending,
    /// Still unanswered when the wait ran out, and the peer's human has been asked.
    Escalated,
    /// A task the peer accepted, its result not in when the wait ran out.
    Accepted,
    /// No question with that id is open or awaiting collection.
    Unknown,
}

/// Where one watched correlation stands for `Correlations::wait_any`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Readiness {
    /// Open, the peer's human not asked.
    Waiting,
    /// A reply is filed for collection, whatever its disposition.
    Answered,
    /// Unanswered, and the peer's human has been asked.
    Escalated,
    /// No longer held: collected, abandoned or forgotten since the wait began.
    Gone,
}

/// Whether a `wait_any` over `readiness` is over: one id can be collected or has been
/// escalated, or none is left waiting. A gone id alone does not end it while others
/// still wait.
pub(crate) fn wait_any_settled(readiness: &[(String, Readiness)]) -> bool {
    readiness
        .iter()
        .any(|(_, readiness)| matches!(readiness, Readiness::Answered | Readiness::Escalated))
        || readiness
            .iter()
            .all(|(_, readiness)| *readiness == Readiness::Gone)
}

/// What an accepted reply did to the correlation it named.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Answered {
    /// A question's answer, filed until `take_answer` collects it.
    Collectable,
    /// A task's result, filed until `take_answer` collects it like an answer.
    TaskResult,
    /// A message's reply: nothing collects one, so the correlation is gone.
    ClosedMessage,
    /// The peer's human has been asked; the correlation still waits.
    Escalated,
    /// The peer took the task on; the correlation still waits for its result.
    Accepted,
}

#[derive(Default)]
struct CorrelationState {
    store: Option<Arc<PendingStore>>,
    entries: HashMap<String, Correlation>,
}

#[cfg(test)]
type WaitHook = Box<dyn FnOnce(&Correlations) + Send>;

/// The questions and messages in flight, matched to replies by `in_reply_to`. Writes go
/// through to the attached store on the caller's thread; the request path hands its
/// delivery to a blocking thread first, so the file write never sits on the server's
/// request loop. The file is a few lines and the write is the only way the question
/// survives the process. A store write that fails is logged and the in-memory state
/// still moves on, so a full disk never loses a reply that has already arrived. The
/// write may wait on a file lock another process holds, so it runs with `state` let go
/// and readers never wait on it.
#[derive(Default)]
pub(crate) struct Correlations {
    state: Mutex<CorrelationState>,
    /// Held across each change and its store write, taken before `state`, so the writes
    /// reach the disk in the order the changes were made.
    store_order: Mutex<()>,
    /// Signalled on every change to an entry, so `wait` re-reads rather than polls.
    changed: Notify,
    /// Runs once inside `wait` or `wait_any`, between its state read and its await: the one place a
    /// wakeup could be lost, which no scheduling from outside can reach on purpose.
    #[cfg(test)]
    between_read_and_await: Mutex<Option<WaitHook>>,
}

impl Correlations {
    #[cfg(test)]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// `PendingStore::load_pending` then `adopt`, in one call.
    #[cfg(test)]
    pub(crate) fn attach_store(&self, store: PendingStore, now: SystemTime) -> Result<usize> {
        let pending = store.load_pending(now)?;
        let loaded = pending.len();
        self.adopt(store, pending);
        Ok(loaded)
    }

    /// Makes `pending` the questions in flight, answered ones with their reply ready for
    /// `take_answer`, and `store` the file every later write goes to, in one step under
    /// the lock; whatever the previous store left in memory goes, since those questions
    /// belong to its instance. `pending` is what `store.load_pending` returned, or
    /// nothing when the file could not be read: the node then serves with no questions
    /// pending and a late reply lands as an ordinary message.
    pub(crate) fn adopt(&self, store: PendingStore, pending: Vec<PendingRecord>) {
        let _order = self.store_order.lock();
        let mut state = self.state.lock();
        state.entries = pending
            .into_iter()
            .map(|record| {
                let reply = record.reply.clone();
                (record.id.clone(), Correlation { record, reply })
            })
            .collect();
        state.store = Some(Arc::new(store));
        drop(state);
        self.changed.notify_waiters();
    }

    /// Forgets the store and every question with it, for a node that has stopped: the
    /// records stay on disk for the next install of that instance to reopen.
    pub(crate) fn detach_store(&self) {
        let _order = self.store_order.lock();
        let mut state = self.state.lock();
        state.store = None;
        state.entries.clear();
        drop(state);
        self.changed.notify_waiters();
    }

    /// Files a correlation. The record is written to the store first so a failure there
    /// leaves nothing waiting in memory for a reply the next process would not know.
    pub(crate) fn open(&self, record: PendingRecord) -> Result<()> {
        let _order = self.store_order.lock();
        let store = self.state.lock().store.clone();
        if let Some(store) = store {
            store.upsert(record.clone(), SystemTime::now())?;
        }
        let mut state = self.state.lock();
        state.entries.insert(
            record.id.clone(),
            Correlation {
                record,
                reply: None,
            },
        );
        evict_entries(&mut state.entries, SystemTime::now());
        drop(state);
        self.changed.notify_waiters();
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn is_open(&self, id: &str) -> bool {
        self.state
            .lock()
            .entries
            .get(id)
            .is_some_and(|entry| entry.record.state.awaits_reply())
    }

    /// Whether a reply naming `id` from `identity` with `disposition` is the answer this
    /// node is still waiting for: the same test `answer` applies, so admission and
    /// correlation agree.
    pub(crate) fn accepts_reply_from(
        &self,
        id: &str,
        identity: &str,
        disposition: Disposition,
    ) -> bool {
        self.state.lock().entries.get(id).is_some_and(|entry| {
            entry.record.state.accepts(entry.record.kind, disposition)
                && entry.record.peer_identity.eq_ignore_ascii_case(identity)
        })
    }

    /// `Some` when `in_reply_to` named a correlation still awaiting a reply, opened with
    /// `reply`'s identity. An `Escalated` reply moves an `Open` one to `Escalated` and
    /// keeps waiting, and an `Accepted` reply to a task moves it to `Accepted` the same
    /// way; any other closes it. A question or task keeps `reply` as its answer, on
    /// disk too so it survives to the next process uncollected; a message is forgotten,
    /// in memory and on disk, since its reply is filed in the inbox and nothing
    /// collects it. A reply from any other identity, one to a correlation already
    /// answered, or a second `Escalated` or `Accepted` reply to one already in that
    /// state, or one that would move a task between the two, does not match: it is an
    /// ordinary message. A `Refused` reply to a task is kept without its `retry_after`,
    /// since waiting does not change how the same task is answered.
    pub(crate) fn answer(&self, in_reply_to: &str, mut reply: PeerMessage) -> Option<Answered> {
        let _order = self.store_order.lock();
        let mut state = self.state.lock();
        let CorrelationState { store, entries } = &mut *state;
        let entry = entries.get_mut(in_reply_to)?;
        if !entry
            .record
            .state
            .accepts(entry.record.kind, reply.disposition())
        {
            debug!(
                "Mesh reply {} from {} names {} {in_reply_to}, which is already {}; treating it as a message",
                reply.message_id,
                short(&reply.source_identity),
                entry.record.kind.noun(),
                match entry.record.state {
                    PendingState::Escalated => "escalated",
                    PendingState::Accepted => "accepted",
                    _ => "answered",
                }
            );
            return None;
        }
        if !entry
            .record
            .peer_identity
            .eq_ignore_ascii_case(&reply.source_identity)
        {
            debug!(
                "Mesh reply {} from {} names {} {in_reply_to}, which was sent to {}; treating it as a message",
                reply.message_id,
                short(&reply.source_identity),
                entry.record.kind.noun(),
                short(&entry.record.peer_identity)
            );
            return None;
        }
        let answered = if reply.disposition() == Disposition::Escalated {
            entry.record.state = PendingState::Escalated;
            Answered::Escalated
        } else if entry.record.kind == CorrelationKind::Task
            && reply.disposition() == Disposition::Accepted
        {
            entry.record.state = PendingState::Accepted;
            Answered::Accepted
        } else if entry.record.kind == CorrelationKind::Message {
            Answered::ClosedMessage
        } else {
            if entry.record.kind == CorrelationKind::Task
                && reply.disposition() == Disposition::Refused
            {
                reply.retry_after = None;
            }
            entry.record.state = PendingState::Answered;
            entry.record.reply = Some(reply.clone());
            entry.reply = Some(reply);
            if entry.record.kind == CorrelationKind::Task {
                Answered::TaskResult
            } else {
                Answered::Collectable
            }
        };
        let kept = (answered != Answered::ClosedMessage).then(|| entry.record.clone());
        if kept.is_none() {
            entries.remove(in_reply_to);
        }
        let store = store.clone();
        drop(state);
        self.changed.notify_waiters();
        match (store, kept) {
            (None, _) => {}
            (Some(store), None) => {
                if let Err(err) = store.remove(in_reply_to) {
                    warn!(
                        "Mesh message {in_reply_to} was replied to but could not be removed from disk: {}",
                        redact_hashes(&format!("{err:#}"))
                    );
                }
            }
            (Some(store), Some(record)) => {
                let noun = record.kind.noun();
                if let Err(err) = store.upsert(record, SystemTime::now()) {
                    warn!(
                        "Mesh {noun} {in_reply_to} was answered but the answer could not be recorded on disk: {}",
                        redact_hashes(&format!("{err:#}"))
                    );
                }
            }
        }
        Some(answered)
    }

    /// Waits up to `timeout` for the reply to `id`. Nothing is removed: the reply is
    /// collected with `take_answer`, so a wait that is cancelled or times out loses
    /// nothing. A timeout says whether the peer's human has been asked meanwhile, or the
    /// peer accepted the task.
    pub(crate) async fn wait(&self, id: &str, timeout: Duration) -> WaitOutcome {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            // Enabled before the state is read, so an answer landing between the read and
            // the await is a wakeup rather than a full timeout whichever way `Notify` is
            // signalled.
            let mut changed = std::pin::pin!(self.changed.notified());
            changed.as_mut().enable();
            match self.get(id) {
                None => return WaitOutcome::Unknown,
                Some(Correlation {
                    reply: Some(reply), ..
                }) => return WaitOutcome::Replied(Box::new(reply)),
                Some(_) =>
                {
                    #[cfg(test)]
                    if let Some(hook) = self.between_read_and_await.lock().take() {
                        hook(self);
                    }
                }
            }
            if tokio::time::timeout_at(deadline, changed).await.is_err() {
                return match self.get(id) {
                    Some(correlation) if correlation.record.state == PendingState::Escalated => {
                        WaitOutcome::Escalated
                    }
                    Some(correlation) if correlation.record.state == PendingState::Accepted => {
                        WaitOutcome::Accepted
                    }
                    _ => WaitOutcome::Pending,
                };
            }
        }
    }

    /// Waits up to `timeout` until `wait_any_settled` holds for `ids`, then returns where
    /// each one stands, in the order given. Nothing is removed, so a reply found here is
    /// still there for `take_answer`.
    pub(crate) async fn wait_any(
        &self,
        ids: &[String],
        timeout: Duration,
    ) -> Vec<(String, Readiness)> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            // Enabled before the state is read, as in `wait`.
            let mut changed = std::pin::pin!(self.changed.notified());
            changed.as_mut().enable();
            let readiness = self.readiness(ids);
            if wait_any_settled(&readiness) {
                return readiness;
            }
            #[cfg(test)]
            if let Some(hook) = self.between_read_and_await.lock().take() {
                hook(self);
            }
            if tokio::time::timeout_at(deadline, changed).await.is_err() {
                return self.readiness(ids);
            }
        }
    }

    fn readiness(&self, ids: &[String]) -> Vec<(String, Readiness)> {
        let state = self.state.lock();
        ids.iter()
            .map(|id| {
                let readiness = match state.entries.get(id) {
                    None => Readiness::Gone,
                    Some(entry) if entry.reply.is_some() => Readiness::Answered,
                    Some(entry) if entry.record.state == PendingState::Escalated => {
                        Readiness::Escalated
                    }
                    Some(_) => Readiness::Waiting,
                };
                (id.clone(), readiness)
            })
            .collect()
    }

    /// Removes an answered question and returns its reply; `None` leaves an unanswered
    /// question in place.
    pub(crate) fn take_answer(&self, id: &str) -> Option<PeerMessage> {
        let _order = self.store_order.lock();
        let mut state = self.state.lock();
        let CorrelationState { store, entries } = &mut *state;
        let reply = entries.get(id)?.reply.as_ref()?.clone();
        entries.remove(id);
        let store = store.clone();
        drop(state);
        self.changed.notify_waiters();
        if let Some(store) = store
            && let Err(err) = store.remove(id)
        {
            warn!(
                "Mesh question {id} was collected but could not be removed from disk: {}",
                redact_hashes(&format!("{err:#}"))
            );
        }
        Some(reply)
    }

    /// Forgets a correlation still awaiting a reply, as after a send that failed, so nothing
    /// waits on a reply that was never asked for. `true` when such a record with `id` was
    /// there to remove; an answered one stays for `take_answer`.
    pub(crate) fn abandon(&self, id: &str) -> bool {
        let _order = self.store_order.lock();
        let mut state = self.state.lock();
        let CorrelationState { store, entries } = &mut *state;
        let Some(kind) = entries
            .get(id)
            .filter(|entry| entry.record.state.awaits_reply())
            .map(|entry| entry.record.kind)
        else {
            return false;
        };
        entries.remove(id);
        let store = store.clone();
        drop(state);
        self.changed.notify_waiters();
        if let Some(store) = store
            && let Err(err) = store.remove(id)
        {
            warn!(
                "Mesh {} {id} was abandoned but could not be removed from disk: {}",
                kind.noun(),
                redact_hashes(&format!("{err:#}"))
            );
        }
        true
    }

    pub(crate) fn get(&self, id: &str) -> Option<Correlation> {
        self.state.lock().entries.get(id).cloned()
    }

    /// The thread of correlation `id`, for the reply that answers it to inherit.
    pub(crate) fn thread_of(&self, id: &str) -> Option<String> {
        self.state
            .lock()
            .entries
            .get(id)
            .map(|entry| entry.record.thread.clone())
    }

    /// Whether `id` is a task sent to `identity` and still running, open or accepted, so
    /// a message from that identity naming it is a progress notice. Nothing changes.
    pub(crate) fn awaits_task_progress_from(&self, id: &str, identity: &str) -> bool {
        self.state.lock().entries.get(id).is_some_and(|entry| {
            entry.record.kind == CorrelationKind::Task
                && matches!(
                    entry.record.state,
                    PendingState::Open | PendingState::Accepted
                )
                && entry.record.peer_identity.eq_ignore_ascii_case(identity)
        })
    }

    /// Correlation `id` when it is a task this node sent that is still open or accepted:
    /// the only task a cancel may name, sent only to its `peer_destination`.
    pub(crate) fn open_task(&self, id: &str) -> Option<Correlation> {
        self.get(id)
            .filter(|correlation| correlation.record.is_open_task())
    }

    /// Whether any correlation in flight was opened in `thread`, which makes it a thread
    /// this node may continue.
    pub(crate) fn knows_thread(&self, thread: &str) -> bool {
        self.state
            .lock()
            .entries
            .values()
            .any(|entry| entry.record.thread == thread)
    }

    /// Every correlation in flight, newest first by `sent_at`.
    pub(crate) fn list(&self) -> Vec<Correlation> {
        let mut entries: Vec<Correlation> = self.state.lock().entries.values().cloned().collect();
        entries.sort_by(|a, b| b.record.sent_at.raw().cmp(a.record.sent_at.raw()));
        entries
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::hex_lower;
    use crate::mesh::jsonl::lock_waits;
    use crate::mesh::message::PeerKind;
    use crate::mesh::test_support::{TempDir, t_epoch};
    use std::path::PathBuf;

    fn record(id: &str, sent_at: SystemTime, state: PendingState) -> PendingRecord {
        PendingRecord {
            version: PENDING_RECORD_VERSION,
            id: id.to_string(),
            peer_destination: hex_lower(&[0xab; 16]),
            peer_identity: hex_lower(&[0xcd; 16]),
            thread: id.to_string(),
            question: format!("question {id}"),
            sent_at: Rfc3339::at(sent_at),
            timeout_at: Rfc3339::at(sent_at + DEFAULT_COLLECT_TIMEOUT),
            state,
            reply: None,
            kind: CorrelationKind::Ask,
            profile: None,
            sent_by: SentBy::Human,
        }
    }

    /// The correlations held in memory are held to the store's rules as each one opens:
    /// one past its time-to-live goes, and past the cap the oldest go, as on disk.
    #[test]
    fn opening_a_correlation_holds_the_ones_in_memory_to_the_stores_ttl_and_cap() {
        let correlations = Correlations::new();
        let now = SystemTime::now();
        correlations
            .open(record(
                "old",
                now - PENDING_TTL - Duration::from_secs(60),
                PendingState::Open,
            ))
            .unwrap();
        for index in 0..PENDING_MAX_ENTRIES + 1 {
            correlations
                .open(record(
                    &format!("q{index:04}"),
                    now - Duration::from_secs((PENDING_MAX_ENTRIES + 1 - index) as u64),
                    PendingState::Open,
                ))
                .unwrap();
        }

        let open: Vec<String> = correlations
            .list()
            .into_iter()
            .map(|correlation| correlation.record.id)
            .collect();
        assert_eq!(open.len(), PENDING_MAX_ENTRIES);
        assert!(!open.contains(&"old".to_string()), "the expired one went");
        assert!(
            !open.contains(&"q0000".to_string()),
            "the oldest went past the cap"
        );
        assert!(open.contains(&format!("q{PENDING_MAX_ENTRIES:04}")));
    }

    /// `list` orders by the `sent_at` text, not the time it names; across offsets the
    /// two disagree. `adopt` files the records without evicting against the wall clock.
    #[test]
    fn correlations_list_orders_offset_stamps_by_their_text() {
        let tmp = TempDir::new("pending-list-offset-order");
        let now = Rfc3339::from("2026-01-01T07:00:00Z").time().unwrap();
        let later_in_time = PendingRecord {
            sent_at: "2026-01-01T06:00:00Z".into(),
            ..record("q-utc", now, PendingState::Open)
        };
        let later_in_text = PendingRecord {
            sent_at: "2026-01-01T10:00:00+05:00".into(),
            ..record("q-offset", now, PendingState::Open)
        };
        let correlations = Correlations::new();
        correlations.adopt(
            PendingStore::new(&tmp.path, "own"),
            vec![later_in_time, later_in_text],
        );

        let listed: Vec<String> = correlations
            .list()
            .into_iter()
            .map(|correlation| correlation.record.id)
            .collect();
        assert_eq!(listed, ["q-offset", "q-utc"]);
    }

    fn reply_to(id: &str) -> PeerMessage {
        PeerMessage::fixture()
            .with_content(format!("answer to {id}"))
            .with_message_id(format!("reply-{id}"))
            .with_in_reply_to(Some(id.to_string()))
            .with_kind(PeerKind::Reply)
    }

    /// A store write waits on the file lock another process may hold, and none of it
    /// waits under the correlations' own lock: while each kind of write is stuck on the
    /// file lock, a reader on another thread still gets its answer at once, and the
    /// write lands once the lock is let go.
    #[test]
    fn a_store_write_stuck_on_the_file_lock_keeps_no_reader_waiting() {
        type Step = fn(&Correlations);
        let tmp = TempDir::new("pending-store-write-unlocked");
        fn open_q1(correlations: &Correlations) {
            correlations
                .open(record("q1", SystemTime::now(), PendingState::Open))
                .unwrap();
        }
        let open: Step = open_q1;
        let answered: Step = |correlations| {
            open_q1(correlations);
            assert!(correlations.answer("q1", reply_to("q1")).is_some());
        };
        let cases: [(&str, Step, Step); 4] = [
            ("open", |_| {}, open),
            ("answer", open, |correlations| {
                assert!(correlations.answer("q1", reply_to("q1")).is_some());
            }),
            ("take_answer", answered, |correlations| {
                assert!(correlations.take_answer("q1").is_some());
            }),
            ("abandon", open, |correlations| {
                assert!(correlations.abandon("q1"));
            }),
        ];
        for (write, setup, step) in cases {
            let store = PendingStore::new(&tmp.path, write);
            let store_path = store.path().to_path_buf();
            let lock_path = store_path.with_added_extension("lock");
            let correlations = Arc::new(Correlations::new());
            correlations.attach_store(store, SystemTime::now()).unwrap();
            setup(&correlations);
            let since = lock_waits::arrivals_on(&lock_path);
            let held = lock_waits::hold_file_lock(&store_path);

            let writer = std::thread::spawn({
                let correlations = Arc::clone(&correlations);
                move || step(&correlations)
            });
            lock_waits::wait_for_a_writer_on(&lock_path, since, Duration::from_secs(10));
            let (read, answered) = std::sync::mpsc::channel();
            let reader = std::thread::spawn({
                let correlations = Arc::clone(&correlations);
                move || {
                    let _ = correlations.get("q1");
                    let _ = correlations.is_open("q1");
                    read.send(()).unwrap();
                }
            });
            let read_at_once = answered.recv_timeout(Duration::from_secs(5)).is_ok();
            held.unlock().unwrap();
            writer.join().unwrap();
            reader.join().unwrap();

            assert!(read_at_once, "a reader waited on the stuck `{write}`");
        }
    }

    fn reply_with(id: &str, disposition: Disposition, retry_after: Option<u32>) -> PeerMessage {
        PeerMessage {
            disposition: Some(disposition),
            retry_after,
            ..reply_to(id)
        }
    }

    fn ids(records: &[PendingRecord]) -> Vec<&str> {
        records.iter().map(|record| record.id.as_str()).collect()
    }

    /// The other sessions' questions come from every other `pending-<id>.jsonl`, newest
    /// first across the files: this session's own file, expired questions and answered
    /// ones whose reply is gone are left out, an answered one still holding its reply is
    /// kept, a store that cannot be read is skipped without hiding the rest, and nothing
    /// is written.
    #[test]
    fn other_sessions_asked_lists_every_other_store_newest_first() {
        let tmp = TempDir::new("pending-other-sessions");
        let base = 2_000_000;
        let now = t_epoch(base);
        PendingStore::new(&tmp.path, "own")
            .upsert(record("own-q", t_epoch(base - 5), PendingState::Open), now)
            .unwrap();
        let temp = PendingStore::new(&tmp.path, "temp");
        temp.upsert(
            record("temp-old", t_epoch(base - 30), PendingState::Open),
            now,
        )
        .unwrap();
        temp.upsert(
            record("temp-new", t_epoch(base - 1), PendingState::Escalated),
            now,
        )
        .unwrap();
        temp.upsert(
            record("temp-spent", t_epoch(base - 2), PendingState::Answered),
            now,
        )
        .unwrap();
        let old = PendingStore::new(&tmp.path, "old");
        old.upsert(
            PendingRecord {
                reply: Some(reply_to("old-answered")),
                ..record("old-answered", t_epoch(base - 10), PendingState::Answered)
            },
            now,
        )
        .unwrap();
        let expired_at = t_epoch(base - PENDING_TTL.as_secs() - 60);
        old.upsert(
            record("old-expired", expired_at, PendingState::Open),
            expired_at,
        )
        .unwrap();
        assert_eq!(
            ids(&old.file.list().unwrap()),
            ["old-expired", "old-answered"]
        );
        let broken = mesh_cache_dir(&tmp.path).join("pending-broken.jsonl");
        fs::write(&broken, b"{not json\n").unwrap();
        let before: Vec<(PathBuf, Vec<u8>)> = fs::read_dir(mesh_cache_dir(&tmp.path))
            .unwrap()
            .flatten()
            .map(|entry| (entry.path(), fs::read(entry.path()).unwrap_or_default()))
            .collect();

        let asks = other_sessions_asked(&tmp.path, "own", now);

        let listed: Vec<(&str, &str)> = asks
            .iter()
            .map(|ask| (ask.instance_id.as_str(), ask.record.id.as_str()))
            .collect();
        assert_eq!(
            listed,
            [
                ("temp", "temp-new"),
                ("old", "old-answered"),
                ("temp", "temp-old"),
            ]
        );
        for (path, bytes) in before {
            assert_eq!(
                fs::read(&path).unwrap_or_default(),
                bytes,
                "{} changed",
                path.display()
            );
        }
        assert!(other_sessions_asked(&tmp.path.join("nowhere"), "own", now).is_empty());
    }

    /// The other sessions' questions are ordered by the `sent_at` text, not the time it
    /// names; across offsets the two disagree.
    #[test]
    fn other_sessions_asked_orders_offset_stamps_by_their_text() {
        let tmp = TempDir::new("pending-other-sessions-offset-order");
        let now = Rfc3339::from("2026-01-01T07:00:00Z").time().unwrap();
        PendingStore::new(&tmp.path, "a")
            .upsert(
                PendingRecord {
                    sent_at: "2026-01-01T06:00:00Z".into(),
                    ..record("a-utc", now, PendingState::Open)
                },
                now,
            )
            .unwrap();
        PendingStore::new(&tmp.path, "b")
            .upsert(
                PendingRecord {
                    sent_at: "2026-01-01T10:00:00+05:00".into(),
                    ..record("b-offset", now, PendingState::Open)
                },
                now,
            )
            .unwrap();

        let asks = other_sessions_asked(&tmp.path, "own", now);

        let listed: Vec<&str> = asks.iter().map(|ask| ask.record.id.as_str()).collect();
        assert_eq!(listed, ["b-offset", "a-utc"]);
    }

    /// A reply belongs to the session whose store lists its question asked of the signer,
    /// in any state; else to the session whose sent-threads list holds its thread. This
    /// session owning it, or nobody, is `None`. The question test runs in every session
    /// before any thread test, a question asked of another identity names nobody, an
    /// expired one falls back to the thread, and nothing on disk is written.
    #[test]
    fn sibling_owner_names_the_session_that_asked_or_holds_the_thread() {
        use crate::mesh::sent_threads::SentThreads;

        let tmp = TempDir::new("pending-sibling-owner");
        let base = 3_000_000;
        let now = t_epoch(base);
        let signer = hex_lower(&[0xcd; 16]);
        let stranger = hex_lower(&[0xee; 16]);
        let a = PendingStore::new(&tmp.path, "inst-a");
        a.upsert(record("q-open", t_epoch(base - 5), PendingState::Open), now)
            .unwrap();
        a.upsert(
            record("q-answered", t_epoch(base - 6), PendingState::Answered),
            now,
        )
        .unwrap();
        let expired_at = t_epoch(base - PENDING_TTL.as_secs() - 60);
        a.upsert(
            record("q-expired", expired_at, PendingState::Open),
            expired_at,
        )
        .unwrap();
        PendingStore::new(&tmp.path, "inst-c")
            .upsert(record("q-own", t_epoch(base - 7), PendingState::Open), now)
            .unwrap();
        let a_threads = SentThreads::open(&tmp.path, "inst-a").unwrap();
        a_threads.record_sent("t-a").unwrap();
        a_threads.record_sent("t-both").unwrap();
        let c_threads = SentThreads::open(&tmp.path, "inst-c").unwrap();
        c_threads.record_received("t-both").unwrap();
        fs::write(
            mesh_cache_dir(&tmp.path).join("pending-broken.jsonl"),
            b"{not json\n",
        )
        .unwrap();
        let before: Vec<(PathBuf, Vec<u8>)> = fs::read_dir(mesh_cache_dir(&tmp.path))
            .unwrap()
            .flatten()
            .map(|entry| (entry.path(), fs::read(entry.path()).unwrap_or_default()))
            .collect();
        let owner = |id: &str, thread: Option<&str>, identity: &str| {
            sibling_owner(&tmp.path, "inst-c", id, thread, identity, now)
        };

        assert_eq!(owner("q-open", None, &signer).as_deref(), Some("inst-a"));
        assert_eq!(
            owner("q-answered", Some("t-unknown"), &signer).as_deref(),
            Some("inst-a"),
            "a question already answered still names the session that asked it"
        );
        assert_eq!(
            owner("q-open", Some("t-both"), &signer).as_deref(),
            Some("inst-a"),
            "the question is tried before this session's thread"
        );
        assert_eq!(
            owner("q-open", None, &signer.to_uppercase()).as_deref(),
            Some("inst-a")
        );
        assert_eq!(owner("q-open", None, &stranger), None);
        assert_eq!(
            owner("q-expired", Some("t-a"), &signer).as_deref(),
            Some("inst-a"),
            "an expired question falls back to the thread"
        );
        assert_eq!(owner("q-expired", None, &signer), None);
        assert_eq!(
            owner("q-unknown", Some("t-a"), &stranger).as_deref(),
            Some("inst-a")
        );
        assert_eq!(
            owner("q-own", Some("t-a"), &signer),
            None,
            "this session asked it"
        );
        assert_eq!(
            owner("q-unknown", Some("t-both"), &signer),
            None,
            "this session holds the thread too"
        );
        assert_eq!(owner("q-unknown", Some("t-none"), &signer), None);
        assert_eq!(
            sibling_owner(&tmp.path, "inst-a", "q-open", None, &signer, now),
            None,
            "the session that asked is never left out of its own replies"
        );
        assert_eq!(
            sibling_owner(
                &tmp.path.join("nowhere"),
                "inst-c",
                "q-open",
                Some("t-a"),
                &signer,
                now
            ),
            None
        );
        for (path, bytes) in before {
            assert_eq!(
                fs::read(&path).unwrap_or_default(),
                bytes,
                "{} changed",
                path.display()
            );
        }
    }

    /// A cache dir where sibling `inst-a` sent tasks `t-open`, `t-accepted` and
    /// `t-answered`, asked question `q-ask`, and sent task `t-other` in thread `t-shared`,
    /// which its sent-threads list also holds; this session, `inst-c`, sent task `t-own`.
    /// Every record is addressed to the 0xcd identity.
    fn task_owner_fixture(name: &str) -> (TempDir, SystemTime) {
        use crate::mesh::sent_threads::SentThreads;

        let tmp = TempDir::new(name);
        let now = t_epoch(3_000_000);
        let a = PendingStore::new(&tmp.path, "inst-a");
        for (id, state) in [
            ("t-open", PendingState::Open),
            ("t-accepted", PendingState::Accepted),
            ("t-answered", PendingState::Answered),
        ] {
            a.upsert(
                PendingRecord {
                    state,
                    ..task(id, now)
                },
                now,
            )
            .unwrap();
        }
        a.upsert(record("q-ask", now, PendingState::Open), now)
            .unwrap();
        a.upsert(
            PendingRecord {
                thread: "t-shared".to_string(),
                ..task("t-other", now)
            },
            now,
        )
        .unwrap();
        SentThreads::open(&tmp.path, "inst-a")
            .unwrap()
            .record_sent("t-shared")
            .unwrap();
        PendingStore::new(&tmp.path, "inst-c")
            .upsert(task("t-own", now), now)
            .unwrap();
        (tmp, now)
    }

    fn task_owner(tmp: &TempDir, task_id: &str, identity: &str, now: SystemTime) -> Option<String> {
        sibling_task_owner(&tmp.path, "inst-c", task_id, identity, now)
    }

    #[test]
    fn sibling_task_owner_names_the_sibling_whose_task_awaits_its_result() {
        let (tmp, now) = task_owner_fixture("pending-task-owner-awaiting");
        let signer = hex_lower(&[0xcd; 16]);
        for id in ["t-open", "t-accepted"] {
            assert_eq!(
                task_owner(&tmp, id, &signer, now).as_deref(),
                Some("inst-a"),
                "{id}"
            );
        }
    }

    #[test]
    fn sibling_task_owner_names_nobody_for_an_answered_task() {
        let (tmp, now) = task_owner_fixture("pending-task-owner-answered");
        assert_eq!(
            task_owner(&tmp, "t-answered", &hex_lower(&[0xcd; 16]), now),
            None
        );
    }

    #[test]
    fn sibling_task_owner_names_nobody_for_a_task_sent_to_another_identity() {
        let (tmp, now) = task_owner_fixture("pending-task-owner-stranger");
        assert_eq!(
            task_owner(&tmp, "t-open", &hex_lower(&[0xee; 16]), now),
            None
        );
    }

    #[test]
    fn sibling_task_owner_names_nobody_for_a_task_this_session_sent() {
        let (tmp, now) = task_owner_fixture("pending-task-owner-own");
        assert_eq!(
            task_owner(&tmp, "t-own", &hex_lower(&[0xcd; 16]), now),
            None
        );
    }

    #[test]
    fn sibling_task_owner_names_nobody_for_a_question_with_that_id() {
        let (tmp, now) = task_owner_fixture("pending-task-owner-ask");
        assert_eq!(
            task_owner(&tmp, "q-ask", &hex_lower(&[0xcd; 16]), now),
            None
        );
    }

    #[test]
    fn sibling_task_owner_names_nobody_when_only_a_thread_matches() {
        let (tmp, now) = task_owner_fixture("pending-task-owner-thread");
        assert_eq!(
            task_owner(&tmp, "t-shared", &hex_lower(&[0xcd; 16]), now),
            None
        );
    }

    #[test]
    fn pending_store_survives_reopen_and_prunes_by_ttl_and_cap() {
        let tmp = TempDir::new("pending-reopen");
        let base = 1_000_000;
        {
            let store = PendingStore::new(&tmp.path, "inst-a");
            assert!(store.list(t_epoch(base)).unwrap().is_empty());
            assert!(!tmp.path.join("mesh").exists(), "listing creates nothing");
            store
                .upsert(
                    record("old", t_epoch(base - 10), PendingState::Open),
                    t_epoch(base),
                )
                .unwrap();
            store
                .upsert(
                    record("new", t_epoch(base), PendingState::Open),
                    t_epoch(base),
                )
                .unwrap();
            let mut answered = record("old", t_epoch(base - 10), PendingState::Open);
            answered.state = PendingState::Answered;
            store.upsert(answered, t_epoch(base)).unwrap();
        }

        let store = PendingStore::new(&tmp.path, "inst-a");
        assert_eq!(
            store.path(),
            tmp.path.join("mesh").join("pending-inst-a.jsonl")
        );
        let listed = store.list(t_epoch(base)).unwrap();
        assert_eq!(
            ids(&listed),
            vec!["new", "old"],
            "an upsert keeps its place"
        );
        assert_eq!(listed[1].state, PendingState::Answered);
        assert!(
            PendingStore::new(&tmp.path, "inst-b")
                .list(t_epoch(base))
                .unwrap()
                .is_empty(),
            "another instance has its own file"
        );

        let expiry = t_epoch(base - 10) + PENDING_TTL;
        assert_eq!(ids(&store.list(expiry).unwrap()), vec!["new"]);
        assert_eq!(store.prune(expiry).unwrap(), 1);
        assert_eq!(store.prune(expiry).unwrap(), 0);
        assert_eq!(ids(&store.list(expiry).unwrap()), vec!["new"]);
        assert!(store.remove("new").unwrap());
        assert!(!store.remove("new").unwrap());
        assert!(store.list(t_epoch(base)).unwrap().is_empty());

        let mut records: Vec<PendingRecord> = (0..PENDING_MAX_ENTRIES + 2)
            .rev()
            .map(|n| {
                let state = if n % 2 == 0 {
                    PendingState::Answered
                } else {
                    PendingState::Open
                };
                record(&format!("q{n}"), t_epoch(base + n as u64), state)
            })
            .collect();
        records.push(record(
            "stale",
            t_epoch(base - 3_600 * 24 * 8),
            PendingState::Open,
        ));
        store.file.write_all(&records).unwrap();

        assert_eq!(store.prune(t_epoch(base + 10_000)).unwrap(), 3);
        let listed = store.list(t_epoch(base + 10_000)).unwrap();
        assert_eq!(listed.len(), PENDING_MAX_ENTRIES);
        assert!(!ids(&listed).contains(&"stale"), "expired goes first");
        assert!(!ids(&listed).contains(&"q0"), "then the oldest answered");
        assert!(!ids(&listed).contains(&"q2"));
        assert!(ids(&listed).contains(&"q1"), "the oldest open one survives");
        assert_eq!(listed[0].id, format!("q{}", PENDING_MAX_ENTRIES + 1));
    }

    #[test]
    fn upsert_refuses_records_the_reader_would_refuse() {
        let tmp = TempDir::new("pending-refuse");
        let store = PendingStore::new(&tmp.path, "inst");
        let base = record("fine", t_epoch(1_000), PendingState::Open);
        for (what, broken, needle) in [
            (
                "version",
                PendingRecord {
                    version: PENDING_RECORD_VERSION + 1,
                    ..base.clone()
                },
                "version",
            ),
            (
                "empty id",
                PendingRecord {
                    id: String::new(),
                    ..base.clone()
                },
                "id",
            ),
            (
                "bad sent_at",
                PendingRecord {
                    sent_at: "yesterday".into(),
                    ..base.clone()
                },
                "RFC 3339",
            ),
            (
                "bad destination",
                PendingRecord {
                    peer_destination: "AB".repeat(16),
                    ..base.clone()
                },
                "peer_destination",
            ),
            (
                "long question",
                PendingRecord {
                    question: "q".repeat(PENDING_QUESTION_MAX_CHARS + 1),
                    ..base.clone()
                },
                "characters",
            ),
        ] {
            let err = store
                .upsert(broken, t_epoch(1_000))
                .unwrap_err()
                .to_string();
            assert!(err.contains("refusing"), "{what}: {err}");
            assert!(err.contains(needle), "{what}: {err}");
        }
        assert!(!store.path().exists());
    }

    #[test]
    fn a_newer_pending_line_refuses_the_whole_store_and_surfaces_no_record() {
        let tmp = TempDir::new("pending-newer-whole-store");
        let store = PendingStore::new(&tmp.path, "inst");
        store
            .upsert(
                record("fine", t_epoch(1_000), PendingState::Open),
                t_epoch(1_000),
            )
            .unwrap();
        let mut newer =
            serde_json::to_value(record("future", t_epoch(2_000), PendingState::Open)).unwrap();
        newer["version"] = serde_json::json!(PENDING_RECORD_VERSION + 1);
        newer["future_field"] = serde_json::json!(1);
        let existing = fs::read_to_string(store.path()).unwrap();
        fs::write(store.path(), format!("{existing}{newer}\n")).unwrap();

        let err = store.list(t_epoch(2_000)).unwrap_err().to_string();

        assert!(err.contains(&store.path().display().to_string()), "{err}");
        assert!(err.contains("pending store"), "{err}");
        assert!(err.contains("line 2"), "{err}");
        assert!(
            err.contains(&format!("version {}", PENDING_RECORD_VERSION + 1)),
            "{err}"
        );
        assert!(
            err.contains(&format!("version {PENDING_RECORD_VERSION}")),
            "{err}"
        );
        assert!(err.contains("upgrade Coyote"), "{err}");
        assert!(err.contains("move the file aside"), "{err}");
        assert!(store.load_pending(t_epoch(2_000)).is_err());
        assert!(
            store
                .upsert(
                    record("more", t_epoch(3_000), PendingState::Open),
                    t_epoch(3_000)
                )
                .is_err()
        );
        assert!(
            fs::read_to_string(store.path())
                .unwrap()
                .contains("future_field"),
            "a refused file is left where it is"
        );
    }

    #[test]
    fn a_pre_baseline_pending_line_refuses_as_having_no_migration() {
        let tmp = TempDir::new("pending-older");
        let store = PendingStore::new(&tmp.path, "inst");
        let mut older =
            serde_json::to_value(record("q1", t_epoch(1_000), PendingState::Open)).unwrap();
        older["version"] = serde_json::json!(0);
        fs::create_dir_all(store.path().parent().unwrap()).unwrap();
        fs::write(store.path(), format!("{older}\n")).unwrap();

        let err = store.list(t_epoch(1_000)).unwrap_err().to_string();

        assert!(err.contains("line 1"), "{err}");
        assert!(err.contains("version 0"), "{err}");
        assert!(err.contains("no migration"), "{err}");
        assert!(err.contains("move the file aside"), "{err}");
        assert!(!err.contains("upgrade Coyote"), "{err}");
    }

    #[test]
    fn a_pending_line_without_a_version_refuses_the_whole_store() {
        let tmp = TempDir::new("pending-unversioned");
        let store = PendingStore::new(&tmp.path, "inst");
        let mut bare =
            serde_json::to_value(record("q1", t_epoch(1_000), PendingState::Open)).unwrap();
        bare.as_object_mut().unwrap().remove("version");
        fs::create_dir_all(store.path().parent().unwrap()).unwrap();
        fs::write(store.path(), format!("{bare}\n")).unwrap();

        let err = format!("{:#}", store.list(t_epoch(1_000)).unwrap_err());

        assert!(err.contains(&store.path().display().to_string()), "{err}");
        assert!(err.contains("line 1"), "{err}");
        assert!(err.contains("no readable `version` field"), "{err}");
        assert!(err.contains("move the file aside"), "{err}");
    }

    #[test]
    fn a_version_1_pending_line_from_before_the_parts_bump_is_refused() {
        // A version-1 `pending-<id>.jsonl` line (no `thread`, no escalated state) is
        // spelled with a literal `"version":1` here, not the constant: there is no
        // migration, so the line is refused whole rather than loaded with a guessed
        // thread.
        let tmp = TempDir::new("pending-v1-before-bump");
        let store = PendingStore::new(&tmp.path, "inst");
        let line = concat!(
            r#"{"version":1,"id":"q-before-bump","#,
            r#""peer_destination":"abababababababababababababababab","#,
            r#""peer_identity":"cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd","#,
            r#""question":"still pending?","#,
            r#""sent_at":"1970-01-01T00:16:40Z","timeout_at":"1970-01-01T00:17:10Z","#,
            r#""state":"open"}"#,
            "\n"
        );
        fs::create_dir_all(store.path().parent().unwrap()).unwrap();
        fs::write(store.path(), line).unwrap();

        let err = format!("{:#}", store.list(t_epoch(1_100)).unwrap_err());

        assert!(err.contains("pending store"), "{err}");
        assert!(err.contains("line 1"), "{err}");
        assert!(err.contains("is version 1"), "{err}");
        assert!(
            err.contains(&format!("writes version {PENDING_RECORD_VERSION}")),
            "{err}"
        );
        assert!(err.contains("no migration exists"), "{err}");
        assert!(err.contains("move the file aside"), "{err}");
        assert!(store.load_pending(t_epoch(1_100)).is_err());
        let path = store.path().to_path_buf();
        let correlations = Correlations::new();
        assert!(correlations.attach_store(store, t_epoch(1_100)).is_err());
        assert!(correlations.list().is_empty(), "no record is surfaced");
        assert!(
            fs::read_to_string(path).unwrap().contains("q-before-bump"),
            "a refused file is left where it is"
        );
    }

    #[test]
    fn a_version_1_inbound_line_from_before_the_parts_bump_is_refused() {
        // Same as the pending store: a version-1 inbound line (no `thread`) is refused,
        // not migrated. `kind`, `paths` and `reason` are optional within version 2, under
        // a `#[serde(default)]`.
        let tmp = TempDir::new("inbound-v1-before-bump");
        let store = InboundStore::new(&tmp.path, "inst");
        let line = concat!(
            r#"{"version":1,"id":"peer-q-before-bump","#,
            r#""peer_destination":"abababababababababababababababab","#,
            r#""peer_identity":"cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd","#,
            r#""question":"what does the envoy think?","#,
            r#""envoy_question":"","#,
            r#""received_at":"1970-01-01T00:16:40Z"}"#,
            "\n"
        );
        fs::create_dir_all(store.path().parent().unwrap()).unwrap();
        fs::write(store.path(), line).unwrap();

        let err = format!("{:#}", store.list(t_epoch(1_100)).unwrap_err());

        assert!(err.contains("inbound store"), "{err}");
        assert!(err.contains("line 1"), "{err}");
        assert!(err.contains("is version 1"), "{err}");
        assert!(
            err.contains(&format!("writes version {INBOUND_RECORD_VERSION}")),
            "{err}"
        );
        assert!(err.contains("no migration exists"), "{err}");
        assert!(err.contains("move the file aside"), "{err}");
        assert!(
            store.get("peer-q-before-bump").is_err(),
            "no record of a refused store is readable"
        );
        assert!(
            fs::read_to_string(store.path())
                .unwrap()
                .contains("peer-q-before-bump"),
            "a refused file is left where it is"
        );
    }

    #[test]
    fn a_record_with_a_field_this_coyote_does_not_know_is_refused() {
        let tmp = TempDir::new("pending-unknown-field");
        let store = PendingStore::new(&tmp.path, "inst");
        let mut newer =
            serde_json::to_value(record("q1", t_epoch(1_000), PendingState::Open)).unwrap();
        newer["added_later"] = serde_json::json!({"nested": true});
        fs::create_dir_all(store.path().parent().unwrap()).unwrap();
        fs::write(store.path(), format!("{newer}\n")).unwrap();

        let err = format!("{:#}", store.list(t_epoch(1_000)).unwrap_err());
        assert!(err.contains("line 1"), "{err}");
        assert!(err.contains("not a pending question"), "{err}");
        assert!(err.contains("added_later"), "{err}");
    }

    #[test]
    fn a_reply_with_a_field_this_coyote_does_not_know_refuses_the_store() {
        let tmp = TempDir::new("pending-unknown-reply-field");
        let store = PendingStore::new(&tmp.path, "inst");
        let answered = PendingRecord {
            reply: Some(reply_to("q1")),
            ..record("q1", t_epoch(1_000), PendingState::Answered)
        };
        let mut newer = serde_json::to_value(answered).unwrap();
        newer["reply"]["later"] = serde_json::json!(1);
        fs::create_dir_all(store.path().parent().unwrap()).unwrap();
        fs::write(store.path(), format!("{newer}\n")).unwrap();

        let err = format!("{:#}", store.list(t_epoch(1_000)).unwrap_err());
        assert!(err.contains("line 1"), "{err}");
        assert!(err.contains("later"), "{err}");
    }

    fn inbound(id: &str, received_at: SystemTime) -> InboundRecord {
        InboundRecord {
            version: INBOUND_RECORD_VERSION,
            id: id.to_string(),
            peer_destination: hex_lower(&[0xab; 16]),
            peer_identity: hex_lower(&[0xcd; 16]),
            thread: id.to_string(),
            question: format!("question {id}"),
            envoy_question: format!("proposal {id}"),
            received_at: Rfc3339::at(received_at),
            kind: InboundKind::Question,
            paths: Vec::new(),
            reason: String::new(),
            session_thread: String::new(),
            class: EscalationClass::Unclassified,
            steer: None,
        }
    }

    fn inbound_ids(records: &[InboundRecord]) -> Vec<&str> {
        records.iter().map(|record| record.id.as_str()).collect()
    }

    fn steered(id: &str, received_at: SystemTime) -> InboundRecord {
        let record = inbound(id, received_at);
        let handle =
            SteerHandle::mint(&record.peer_identity, &record.peer_destination, id).unwrap();
        InboundRecord {
            class: EscalationClass::Proposal,
            steer: Some(SteerMark::new(
                handle,
                SteerProposal {
                    title: Some("tidy up".to_string()),
                    content: format!("steer {id}"),
                    fields: Some(serde_json::json!({"priority": 1})),
                    parts: vec![
                        SteerPart::Text {
                            text: "the detail".to_string(),
                        },
                        SteerPart::Data {
                            data: serde_json::json!(["a", "b"]),
                        },
                    ],
                    files_withheld: 1,
                },
            )),
            ..record
        }
    }

    fn proposal_of(record: &mut InboundRecord) -> &mut SteerProposal {
        &mut record.steer.as_mut().unwrap().proposal
    }

    /// A record with no steer state writes neither key, so its line is the one the
    /// binary before them wrote, and such a line loads unclassified with no steer.
    #[test]
    fn a_line_without_steer_state_loads_unclassified_with_no_steer() {
        let line = serde_json::to_string(&inbound("p1", t_epoch(1_000))).unwrap();
        assert!(!line.contains("\"class\""), "{line}");
        assert!(!line.contains("\"steer\""), "{line}");

        let tmp = TempDir::new("inbound-no-steer-state");
        let store = InboundStore::new(&tmp.path, "inst");
        fs::create_dir_all(store.path().parent().unwrap()).unwrap();
        let old = r#"{"version":2,"id":"p1","peer_destination":"abababababababababababababababab","peer_identity":"cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd","thread":"p1","question":"question p1","envoy_question":"proposal p1","received_at":"1970-01-01T00:16:40Z"}"#;
        fs::write(store.path(), format!("{old}\n")).unwrap();
        let loaded = store.get("p1").unwrap().unwrap();
        assert_eq!(loaded.class, EscalationClass::Unclassified);
        assert_eq!(loaded.steer, None);
    }

    #[test]
    fn a_steer_survives_a_restart() {
        let tmp = TempDir::new("inbound-steer-restart");
        let now = t_epoch(1_000);
        InboundStore::new(&tmp.path, "inst")
            .upsert(steered("s1", now), now)
            .unwrap();

        let reopened = InboundStore::new(&tmp.path, "inst");
        assert_eq!(reopened.get("s1").unwrap(), Some(steered("s1", now)));
        let line = fs::read_to_string(reopened.path()).unwrap();
        assert!(line.contains(r#""class":"proposal""#), "{line}");
    }

    #[test]
    fn files_withheld_defaults_to_zero_and_a_file_part_does_not_load() {
        let proposal: SteerProposal =
            serde_json::from_str(r#"{"title":null,"content":"c","fields":null,"parts":[]}"#)
                .unwrap();
        assert_eq!(proposal.files_withheld, 0);

        let file = r#"{"type":"file","name":"a.txt","size":1,"sha256":"00"}"#;
        assert!(serde_json::from_str::<SteerPart>(file).is_err());
        let with_file = format!(r#"{{"title":null,"content":"c","fields":null,"parts":[{file}]}}"#);
        assert!(serde_json::from_str::<SteerProposal>(&with_file).is_err());
    }

    #[test]
    fn an_upsert_carries_the_stored_steer_state_forward() {
        let tmp = TempDir::new("inbound-steer-carry");
        let now = t_epoch(1_000);
        let store = InboundStore::new(&tmp.path, "inst");
        store.upsert(steered("s1", now), now).unwrap();
        assert!(store.advance_steer("s1", SteerStep::ClaimTurn).unwrap());

        let plain = InboundRecord {
            envoy_question: "again".to_string(),
            ..inbound("s1", now)
        };
        store.upsert(plain, now).unwrap();
        let kept = store.get("s1").unwrap().unwrap();
        assert_eq!(kept.envoy_question, "again");
        assert_eq!(kept.class, EscalationClass::Proposal);
        let mut begun = steered("s1", now).steer.unwrap();
        begun.turn_begun = true;
        assert_eq!(kept.steer, Some(begun.clone()));

        let mut refiled = steered("s1", now);
        proposal_of(&mut refiled).content = "a revised steer".to_string();
        store.upsert(refiled, now).unwrap();
        let mark = store.get("s1").unwrap().unwrap().steer.unwrap();
        assert!(mark.turn_begun);
        assert_eq!(mark.proposal.content, "a revised steer");
    }

    /// A steer the model was handed is never handed again because its sender re-sent it.
    #[test]
    fn an_upsert_carries_the_delivered_mark_forward() {
        let tmp = TempDir::new("inbound-steer-carry-delivered");
        let now = t_epoch(1_000);
        let store = InboundStore::new(&tmp.path, "inst");
        store.upsert(steered("s1", now), now).unwrap();
        assert!(store.advance_steer("s1", SteerStep::Delivered).unwrap());

        let mut refiled = steered("s1", now);
        proposal_of(&mut refiled).content = "a revised steer".to_string();
        store.upsert(refiled, now).unwrap();
        let mark = store.get("s1").unwrap().unwrap().steer.unwrap();
        assert!(mark.delivered);
        assert!(!mark.turn_begun);
        assert_eq!(mark.proposal.content, "a revised steer");
    }

    #[test]
    fn delivered_marks_a_steer_once_and_survives_a_restart() {
        let tmp = TempDir::new("inbound-mark-delivered");
        let now = t_epoch(1_000);
        let store = InboundStore::new(&tmp.path, "inst");
        let deliver = |id: &str| store.advance_steer(id, SteerStep::Delivered).unwrap();
        assert!(!deliver("s1"), "no file yet");
        store.upsert(steered("s1", now), now).unwrap();
        store.upsert(inbound("q1", now), now).unwrap();
        let epoch = store.epoch();

        assert!(deliver("s1"));
        assert!(!deliver("s1"));
        assert!(!deliver("q1"), "no steer to mark");
        assert!(!deliver("gone"));
        assert_eq!(store.epoch(), epoch);
        let mark = InboundStore::new(&tmp.path, "inst")
            .get("s1")
            .unwrap()
            .unwrap()
            .steer
            .unwrap();
        assert!(mark.delivered);
        assert!(!mark.turn_begun, "a delivery claims no turn");
    }

    #[test]
    fn a_steer_line_without_the_delivered_mark_loads_undelivered() {
        let mut line = serde_json::to_value(steered("s1", t_epoch(1_000))).unwrap();
        line["steer"].as_object_mut().unwrap().remove("delivered");

        let record: InboundRecord = serde_json::from_value(line).unwrap();
        assert!(!record.steer.unwrap().delivered);
    }

    /// The session a steer was delivered to is saved with the delivery, kept by a
    /// re-filing, and never replaced by a second delivery.
    #[test]
    fn a_delivery_names_its_session_once_and_survives_a_restart_and_a_refiling() {
        let tmp = TempDir::new("inbound-mark-delivered-to");
        let now = t_epoch(1_000);
        let store = InboundStore::new(&tmp.path, "inst");
        store.upsert(steered("s1", now), now).unwrap();
        store.upsert(steered("s2", now), now).unwrap();

        assert!(
            store
                .advance_steer("s1", SteerStep::DeliveredTo("one"))
                .unwrap()
        );
        assert!(
            !store
                .advance_steer("s1", SteerStep::DeliveredTo("two"))
                .unwrap()
        );
        assert!(!store.advance_steer("s1", SteerStep::Delivered).unwrap());
        assert!(store.advance_steer("s2", SteerStep::Delivered).unwrap());
        assert!(
            !store
                .advance_steer("s2", SteerStep::DeliveredTo("one"))
                .unwrap()
        );
        store.upsert(steered("s1", now), now).unwrap();

        let reopened = InboundStore::new(&tmp.path, "inst");
        let mark = |id: &str| reopened.get(id).unwrap().unwrap().steer.unwrap();
        assert_eq!(mark("s1").delivered_to.as_deref(), Some("one"));
        assert!(mark("s1").delivered_to_session("one"));
        assert!(!mark("s1").delivered_to_session("two"));
        assert!(mark("s2").delivered);
        assert!(
            !mark("s2").delivered_to_session("one"),
            "a delivery naming no session"
        );
    }

    /// The mark is written through the locked file, so another store on the same
    /// directory sees it, and a re-filing under the same handle keeps it.
    #[test]
    fn opening_failed_marks_a_steer_once_and_is_carried_forward() {
        let tmp = TempDir::new("inbound-mark-opening-failed");
        let now = t_epoch(1_000);
        let store = InboundStore::new(&tmp.path, "inst");
        let fail = |store: &InboundStore, id: &str| {
            store.advance_steer(id, SteerStep::OpeningFailed).unwrap()
        };
        assert!(!fail(&store, "s1"), "no file yet");
        store.upsert(steered("s1", now), now).unwrap();
        store.upsert(inbound("q1", now), now).unwrap();
        assert!(store.advance_steer("s1", SteerStep::ClaimTurn).unwrap());
        let epoch = store.epoch();

        let other = InboundStore::new(&tmp.path, "inst");
        assert!(fail(&other, "s1"));
        assert!(!fail(&store, "s1"));
        assert!(!fail(&store, "q1"), "no steer to mark");
        assert!(!fail(&store, "gone"));
        assert_eq!(store.epoch(), epoch);

        let mut refiled = steered("s1", now);
        proposal_of(&mut refiled).content = "a revised steer".to_string();
        store.upsert(refiled, now).unwrap();
        let mark = InboundStore::new(&tmp.path, "inst")
            .get("s1")
            .unwrap()
            .unwrap()
            .steer
            .unwrap();
        assert!(mark.opening_failed);
        assert!(mark.turn_begun);
        assert!(!mark.delivered);
        assert_eq!(mark.proposal.content, "a revised steer");
    }

    #[test]
    fn a_steer_line_without_the_opening_failed_mark_loads_unfailed() {
        let mut line = serde_json::to_value(steered("s1", t_epoch(1_000))).unwrap();
        line["steer"]
            .as_object_mut()
            .unwrap()
            .remove("opening_failed");

        let record: InboundRecord = serde_json::from_value(line).unwrap();
        assert!(!record.steer.unwrap().opening_failed);
    }

    /// The stored handle names the sender it was filed from, so a re-filing from another
    /// identity that would inherit it is refused and the file is left as it was.
    #[test]
    fn a_carried_steer_is_judged_against_the_record_it_lands_in() {
        let tmp = TempDir::new("inbound-steer-carry-judged");
        let now = t_epoch(1_000);
        let store = InboundStore::new(&tmp.path, "inst");
        store.upsert(steered("s1", now), now).unwrap();
        let before = fs::read_to_string(store.path()).unwrap();

        let other_identity = InboundRecord {
            peer_identity: hex_lower(&[0xef; 16]),
            ..inbound("s1", now)
        };
        assert_eq!(
            store.upsert(other_identity, now).unwrap_err().to_string(),
            "An inbound question's steer handle names another sender or message; refusing to store it."
        );
        assert_eq!(fs::read_to_string(store.path()).unwrap(), before);
    }

    #[test]
    fn a_turn_is_claimed_once() {
        let tmp = TempDir::new("inbound-claim-turn");
        let now = t_epoch(1_000);
        let store = InboundStore::new(&tmp.path, "inst");
        let claim = |id: &str| store.advance_steer(id, SteerStep::ClaimTurn).unwrap();
        assert!(!claim("s1"), "no file yet");
        store.upsert(steered("s1", now), now).unwrap();
        store.upsert(inbound("q1", now), now).unwrap();

        assert!(claim("s1"));
        assert!(!claim("s1"));
        assert!(!claim("q1"), "no steer to claim");
        assert!(!claim("gone"));
        assert!(
            InboundStore::new(&tmp.path, "inst")
                .get("s1")
                .unwrap()
                .unwrap()
                .steer
                .unwrap()
                .turn_begun
        );
    }

    #[test]
    fn an_opening_does_not_fail_before_its_turn_is_claimed() {
        let tmp = TempDir::new("inbound-opening-failed-unclaimed");
        let now = t_epoch(1_000);
        let store = InboundStore::new(&tmp.path, "inst");
        store.upsert(steered("s1", now), now).unwrap();
        let before = fs::read_to_string(store.path()).unwrap();

        assert!(!store.advance_steer("s1", SteerStep::OpeningFailed).unwrap());
        assert_eq!(fs::read_to_string(store.path()).unwrap(), before);
        assert!(store.advance_steer("s1", SteerStep::ClaimTurn).unwrap());
        assert!(store.advance_steer("s1", SteerStep::OpeningFailed).unwrap());
    }

    #[test]
    fn a_steer_is_taken_elsewhere_once_delivered_or_while_its_claimed_opening_has_not_failed() {
        let fresh = InboundRecord::steer_fixture(&"cd".repeat(16), &"ab".repeat(16), "s1")
            .steer
            .unwrap();
        for (turn_begun, delivered, opening_failed, taken) in [
            (false, false, false, false),
            (false, false, true, false),
            (true, false, false, true),
            (true, false, true, false),
            (false, true, false, true),
            (false, true, true, true),
            (true, true, false, true),
            (true, true, true, true),
        ] {
            let mark = SteerMark {
                turn_begun,
                delivered,
                opening_failed,
                ..fresh.clone()
            };
            assert_eq!(
                mark.taken_elsewhere(),
                taken,
                "turn_begun {turn_begun}, delivered {delivered}, opening_failed {opening_failed}"
            );
        }
    }

    #[test]
    fn a_saved_steer_line_with_every_flag_loads_and_round_trips_unchanged() {
        let tmp = TempDir::new("inbound-steer-flags-legacy");
        let now = t_epoch(1_000);
        let store = InboundStore::new(&tmp.path, "inst");
        fs::create_dir_all(store.path().parent().unwrap()).unwrap();
        let saved = r#"{"version":2,"id":"s1","peer_destination":"abababababababababababababababab","peer_identity":"cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd","thread":"s1","question":"question s1","envoy_question":"proposal s1","received_at":"1970-01-01T00:16:40Z","kind":"question","paths":[],"reason":"","class":"proposal","steer":{"handle":"steer:cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd:abababababababababababababababab:czE","proposal":{"title":null,"content":"steer s1","fields":null,"parts":[],"files_withheld":0},"turn_begun":true,"delivered":false,"opening_failed":true}}"#;
        fs::write(store.path(), format!("{saved}\n")).unwrap();

        let loaded = store.get("s1").unwrap().unwrap();
        let mark = loaded.steer.clone().unwrap();
        assert!(mark.turn_begun);
        assert!(!mark.delivered);
        assert!(mark.opening_failed);
        assert_eq!(mark.proposal.content, "steer s1");

        store.upsert(loaded.clone(), now).unwrap();
        assert_eq!(
            fs::read_to_string(store.path()).unwrap(),
            format!("{saved}\n")
        );
        assert_eq!(
            InboundStore::new(&tmp.path, "inst").get("s1").unwrap(),
            Some(loaded)
        );
    }

    #[test]
    fn the_epoch_moves_with_each_filing_and_removal() {
        let tmp = TempDir::new("inbound-epoch");
        let now = t_epoch(1_000);
        let store = InboundStore::new(&tmp.path, "inst");
        assert_eq!(store.epoch(), 0);

        store.upsert(steered("s1", now), now).unwrap();
        assert_eq!(store.epoch(), 1);
        store.upsert(steered("s1", now), now).unwrap();
        assert_eq!(store.epoch(), 2, "a re-filing moves it too");
        let other_session = InboundRecord {
            peer_destination: hex_lower(&[0xef; 16]),
            ..inbound("s1", now)
        };
        assert!(store.upsert(other_session, now).is_err());
        assert!(store.advance_steer("s1", SteerStep::ClaimTurn).unwrap());
        assert_eq!(store.epoch(), 2);

        assert!(store.remove("s1").unwrap());
        assert_eq!(store.epoch(), 3);
        assert!(!store.remove("s1").unwrap());
        assert_eq!(store.epoch(), 3);

        let other = InboundStore::new(&tmp.path, "other");
        other.upsert(steered("s2", now), now).unwrap();
        assert_eq!(store.adopt_from(&other, now).unwrap().count, 1);
        assert_eq!(store.epoch(), 4, "adopted rows are filed rows");
        assert_eq!(store.adopt_from(&other, now).unwrap().count, 0);
        assert_eq!(store.epoch(), 4);

        assert!(store.prune_expired(now).unwrap().is_empty());
        assert_eq!(store.epoch(), 4, "a prune of nothing leaves it");
        let pruned = store.prune_expired(now + PENDING_TTL).unwrap();
        assert_eq!(pruned.len(), 1);
        assert_eq!(store.epoch(), 5, "a prune that removes rows moves it");
    }

    /// Each claimant opens its own store on the one file, as two processes would.
    #[test]
    fn concurrent_claims_give_one_turn() {
        let tmp = TempDir::new("inbound-claim-race");
        let now = t_epoch(1_000);
        InboundStore::new(&tmp.path, "inst")
            .upsert(steered("s1", now), now)
            .unwrap();
        let claimants = 8;
        let barrier = std::sync::Barrier::new(claimants);
        let claimed = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..claimants)
                .map(|_| {
                    scope.spawn(|| {
                        let store = InboundStore::new(&tmp.path, "inst");
                        barrier.wait();
                        store.advance_steer("s1", SteerStep::ClaimTurn).unwrap()
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .filter(|claimed| *claimed)
                .count()
        });
        assert_eq!(claimed, 1);
    }

    #[test]
    fn upsert_refuses_a_steer_the_record_cannot_carry() {
        let tmp = TempDir::new("inbound-steer-refuse");
        let now = t_epoch(1_000);
        let store = InboundStore::new(&tmp.path, "inst");
        let oversize_data = serde_json::json!({"k": "x".repeat(PEER_FIELDS_MAX_BYTES)});
        let with = |change: &dyn Fn(&mut InboundRecord)| {
            let mut record = steered("s1", now);
            change(&mut record);
            record
        };
        let other_handle = |identity: &str, destination: &str, id: &str| {
            with(&|record| {
                record.steer.as_mut().unwrap().handle =
                    SteerHandle::mint(identity, destination, id).unwrap();
            })
        };
        let (ab, cd, ef) = (
            hex_lower(&[0xab; 16]),
            hex_lower(&[0xcd; 16]),
            hex_lower(&[0xef; 16]),
        );
        let wrong_handle = "An inbound question's steer handle names another sender or message; refusing to store it.";
        let cases = [
            (
                with(&|record| record.class = EscalationClass::Unclassified),
                "An inbound question carries a steer but was not filed as a proposal; refusing to store it.".to_string(),
            ),
            (
                InboundRecord {
                    class: EscalationClass::Proposal,
                    steer: steered("a1", now).steer,
                    ..access("a1", now)
                },
                "An inbound access request carries a steer, which only a question may; refusing to store it.".to_string(),
            ),
            (other_handle(&cd, &ab, "s2"), wrong_handle.to_string()),
            (other_handle(&ef, &ab, "s1"), wrong_handle.to_string()),
            (other_handle(&cd, &ef, "s1"), wrong_handle.to_string()),
            (
                with(&|record| {
                    proposal_of(record).title = Some("t".repeat(PEER_TITLE_MAX_CHARS + 1));
                }),
                format!("An inbound steer's title is longer than {PEER_TITLE_MAX_CHARS} characters; refusing to store it."),
            ),
            (
                with(&|record| {
                    proposal_of(record).content = "c".repeat(PEER_CONTENT_MAX_CHARS + 1);
                }),
                format!("An inbound steer is longer than {PEER_CONTENT_MAX_CHARS} characters; refusing to store it."),
            ),
            (
                with(&|record| proposal_of(record).fields = Some(oversize_data.clone())),
                format!("An inbound steer's fields take more than {PEER_FIELDS_MAX_BYTES} bytes; refusing to store it."),
            ),
            (
                with(&|record| {
                    let text = SteerPart::Text { text: "p".to_string() };
                    proposal_of(record).parts = vec![text; MAX_PARTS + 1];
                }),
                format!("An inbound steer has {} parts, more than {MAX_PARTS}; refusing to store it.", MAX_PARTS + 1),
            ),
            (
                with(&|record| {
                    proposal_of(record).parts[1] = SteerPart::Text {
                        text: "p".repeat(PEER_CONTENT_MAX_CHARS + 1),
                    };
                }),
                "Part 2 of an inbound steer is larger than a message part may be; refusing to store it.".to_string(),
            ),
            (
                with(&|record| {
                    proposal_of(record).parts[0] = SteerPart::Data {
                        data: oversize_data.clone(),
                    };
                }),
                "Part 1 of an inbound steer is larger than a message part may be; refusing to store it.".to_string(),
            ),
            (
                with(&|record| {
                    let wide = "\u{1F980}".repeat(PEER_CONTENT_MAX_CHARS);
                    let proposal = proposal_of(record);
                    proposal.content = wide.clone();
                    proposal.parts = vec![SteerPart::Text { text: wide }; MAX_PARTS];
                }),
                format!("An inbound steer takes more than {MAX_FETCHED_MESSAGE_BYTES} bytes in all; refusing to store it."),
            ),
        ];
        for (broken, refusal) in cases {
            assert_eq!(store.upsert(broken, now).unwrap_err().to_string(), refusal);
        }
        assert!(!store.path().exists(), "nothing is written");

        let mut at_the_caps = steered("s1", now);
        let proposal = proposal_of(&mut at_the_caps);
        proposal.title = Some("t".repeat(PEER_TITLE_MAX_CHARS));
        proposal.content = "c".repeat(PEER_CONTENT_MAX_CHARS);
        proposal.parts = vec![
            SteerPart::Text {
                text: "p".repeat(PEER_CONTENT_MAX_CHARS),
            };
            MAX_PARTS
        ];
        store.upsert(at_the_caps, now).unwrap();
    }

    #[test]
    fn inbound_store_survives_reopen_and_prunes_by_ttl_and_cap() {
        let tmp = TempDir::new("inbound-reopen");
        let base = 1_000_000;
        {
            let store = InboundStore::new(&tmp.path, "inst-a");
            assert!(store.list(t_epoch(base)).unwrap().is_empty());
            assert!(store.get("old").unwrap().is_none());
            assert!(!tmp.path.join("mesh").exists(), "reading creates nothing");
            store
                .upsert(inbound("old", t_epoch(base - 10)), t_epoch(base))
                .unwrap();
            store
                .upsert(inbound("new", t_epoch(base)), t_epoch(base))
                .unwrap();
            let mut proposed = inbound("old", t_epoch(base - 10));
            proposed.envoy_question = "second thoughts".into();
            proposed.session_thread = "old-session".into();
            store.upsert(proposed, t_epoch(base)).unwrap();
        }

        let store = InboundStore::new(&tmp.path, "inst-a");
        assert_eq!(
            store.path(),
            tmp.path.join("mesh").join("inbound-inst-a.jsonl")
        );
        let listed = store.list(t_epoch(base)).unwrap();
        assert_eq!(
            inbound_ids(&listed),
            vec!["new", "old"],
            "an upsert keeps its place"
        );
        assert_eq!(listed[1].envoy_question, "second thoughts");
        assert_eq!(listed[1].session_thread, "old-session");
        assert_eq!(store.get("old").unwrap(), Some(listed[1].clone()));
        assert!(
            InboundStore::new(&tmp.path, "inst-b")
                .list(t_epoch(base))
                .unwrap()
                .is_empty(),
            "another instance has its own file"
        );
        assert!(
            PendingStore::new(&tmp.path, "inst-a")
                .list(t_epoch(base))
                .unwrap()
                .is_empty(),
            "the pending store never sees a peer's question"
        );

        let expiry = t_epoch(base - 10) + PENDING_TTL;
        assert_eq!(inbound_ids(&store.list(expiry).unwrap()), vec!["new"]);
        store.upsert(inbound("newer", expiry), expiry).unwrap();
        assert_eq!(
            inbound_ids(&store.list(expiry).unwrap()),
            vec!["newer", "new"],
            "the listing hides the expired"
        );
        assert!(
            store.get("old").unwrap().is_some(),
            "an upsert leaves the expired row in the file for the sweep"
        );
        assert!(store.remove("new").unwrap());
        assert!(!store.remove("new").unwrap());
        assert!(store.get("new").unwrap().is_none());

        let records: Vec<InboundRecord> = (0..INBOUND_MAX_ENTRIES)
            .rev()
            .map(|n| inbound(&format!("q{n}"), t_epoch(base + n as u64)))
            .collect();
        store.file.write_all(&records).unwrap();
        store
            .upsert(
                inbound("latest", t_epoch(base + 10_000)),
                t_epoch(base + 10_000),
            )
            .unwrap();
        let listed = store.list(t_epoch(base + 10_000)).unwrap();
        assert_eq!(listed.len(), INBOUND_MAX_ENTRIES);
        assert_eq!(listed[0].id, "latest");
        assert!(!inbound_ids(&listed).contains(&"q0"), "the oldest goes");
        assert!(inbound_ids(&listed).contains(&"q1"));
    }

    #[test]
    fn inbound_adopt_from_merges_once_skipping_ids_already_held_and_the_expired() {
        let tmp = TempDir::new("inbound-adopt");
        let base = 1_000_000;
        let source = InboundStore::new(&tmp.path, "inst-a");
        source
            .upsert(inbound("shared", t_epoch(base - 20)), t_epoch(base))
            .unwrap();
        source
            .upsert(inbound("fresh", t_epoch(base - 5)), t_epoch(base))
            .unwrap();
        source
            .upsert(inbound("stale", t_epoch(base - 30)), t_epoch(base))
            .unwrap();
        let target = InboundStore::new(&tmp.path, "inst-b");
        let mut held = inbound("shared", t_epoch(base - 20));
        held.envoy_question = "the fork's own proposal".into();
        target.upsert(held, t_epoch(base)).unwrap();
        target
            .upsert(inbound("own", t_epoch(base - 10)), t_epoch(base))
            .unwrap();

        let now = t_epoch(base - 30) + PENDING_TTL;
        assert_eq!(target.adopt_from(&source, now).unwrap().count, 1);

        let listed = target.list(now).unwrap();
        assert_eq!(inbound_ids(&listed), vec!["fresh", "own", "shared"]);
        assert_eq!(
            listed[2].envoy_question, "the fork's own proposal",
            "a colliding id keeps the target's record"
        );
        assert_eq!(
            inbound_ids(&source.list(now).unwrap()),
            vec!["fresh", "shared"],
            "the source is not touched"
        );
        assert_eq!(target.adopt_from(&source, now).unwrap().count, 0);
    }

    #[test]
    fn a_fresh_filing_keeps_an_expired_row_for_the_sweep() {
        let tmp = TempDir::new("inbound-keep-expired");
        let store = InboundStore::new(&tmp.path, "inst");
        let now = t_epoch(1_000_000);
        let stale = inbound("stale", now - PENDING_TTL - Duration::from_secs(1));
        assert_eq!(
            store.upsert(stale.clone(), now - PENDING_TTL).unwrap(),
            None
        );

        assert_eq!(
            store.upsert(inbound("fresh", now), now).unwrap(),
            None,
            "a filing under a new id displaces nothing"
        );

        assert_eq!(
            store.get("stale").unwrap(),
            Some(stale.clone()),
            "the fresh filing leaves the expired row in the file"
        );
        assert_eq!(inbound_ids(&store.list(now).unwrap()), vec!["fresh"]);
        let seen = store
            .file_unless(inbound("next", now), now, |open| {
                Some(inbound_ids(open).join(","))
            })
            .unwrap();
        assert_eq!(
            seen,
            Err("fresh".to_string()),
            "a stale row refuses nothing"
        );

        assert_eq!(store.prune_expired(now).unwrap(), vec![stale]);
        assert!(store.get("stale").unwrap().is_none());
        assert_eq!(inbound_ids(&store.list(now).unwrap()), vec!["fresh"]);
    }

    /// The other writer, the merge a re-key runs: an expired row already in the target
    /// stays in the file through `adopt_from`, hidden from the listing, and is handed
    /// back by `prune_expired` alone, so the sweep can still say it went.
    #[test]
    fn adopt_from_keeps_the_targets_expired_row_for_the_sweep() {
        let tmp = TempDir::new("inbound-adopt-keeps-expired");
        let base = 1_000_000;
        let now = t_epoch(base);
        let source = InboundStore::new(&tmp.path, "inst-a");
        source.upsert(inbound("fresh", now), now).unwrap();
        let target = InboundStore::new(&tmp.path, "inst-b");
        let stale = inbound("stale", now - PENDING_TTL - Duration::from_secs(1));
        target.upsert(stale.clone(), now - PENDING_TTL).unwrap();

        assert_eq!(
            target.adopt_from(&source, now).unwrap(),
            Adopted {
                count: 1,
                displaced: Vec::new()
            }
        );

        assert_eq!(
            target.get("stale").unwrap(),
            Some(stale.clone()),
            "the merge leaves the expired row in the file"
        );
        assert_eq!(inbound_ids(&target.list(now).unwrap()), vec!["fresh"]);
        assert_eq!(
            target.prune_expired(now).unwrap(),
            vec![stale],
            "the sweep is what takes it out"
        );
        assert!(target.get("stale").unwrap().is_none());
        assert_eq!(inbound_ids(&target.list(now).unwrap()), vec!["fresh"]);
    }

    /// A peer that asked again under an id whose row in the target has expired: the
    /// merge files the fresh row and hands the expired twin back, as `upsert` does, so
    /// the caller announces it and the sweep has nothing left to say for that id.
    #[test]
    fn adopt_from_lets_a_fresh_row_replace_the_targets_expired_twin() {
        let tmp = TempDir::new("inbound-adopt-replaces-expired-twin");
        let now = t_epoch(1_000_000);
        let source = InboundStore::new(&tmp.path, "inst-a");
        let fresh = InboundRecord {
            question: "are you there now?".to_string(),
            ..inbound("shared", now)
        };
        source.upsert(fresh.clone(), now).unwrap();
        let target = InboundStore::new(&tmp.path, "inst-b");
        let stale = inbound("shared", now - PENDING_TTL - Duration::from_secs(1));
        target.upsert(stale.clone(), now - PENDING_TTL).unwrap();

        assert_eq!(
            target.adopt_from(&source, now).unwrap(),
            Adopted {
                count: 1,
                displaced: vec![stale]
            },
            "the expired twin comes back to be announced"
        );

        assert_eq!(
            target.get("shared").unwrap(),
            Some(fresh),
            "the fresh filing wins over the expired twin"
        );
        assert_eq!(inbound_ids(&target.list(now).unwrap()), vec!["shared"]);
        assert!(
            target.prune_expired(now).unwrap().is_empty(),
            "nothing is left for the sweep to announce"
        );
    }

    /// The merge dedups against the target's LIVE rows only: an expired twin gives way
    /// to the incoming row whoever filed either (the id is free again, as under
    /// `upsert`, so another peer's fresh row takes it), a live twin keeps the target's
    /// row whatever the source carries, a target row the source does not name stays,
    /// the merged file is ordered by `received_at` newest first, nothing is left for
    /// the sweep, and repeating the merge (as the re-key does) adopts nothing more and
    /// changes nothing.
    #[test]
    fn adopt_from_frees_an_expired_twins_id_for_any_peer_keeps_live_twins_and_repeats_as_a_no_op() {
        let tmp = TempDir::new("inbound-adopt-expired-twin-any-peer");
        let now = t_epoch(1_000_000);
        let hour = Duration::from_secs(3_600);
        let other_peer = |mut record: InboundRecord| {
            record.peer_destination = hex_lower(&[0x11; 16]);
            record.peer_identity = hex_lower(&[0x22; 16]);
            record
        };

        let source = InboundStore::new(&tmp.path, "inst-a");
        let fresh_shared = other_peer(InboundRecord {
            question: "still there, from someone else?".to_string(),
            ..inbound("shared", now - 2 * hour)
        });
        source.upsert(fresh_shared.clone(), now).unwrap();
        source
            .upsert(
                InboundRecord {
                    question: "the source's words".to_string(),
                    ..inbound("live-dup", now - 3 * hour)
                },
                now,
            )
            .unwrap();

        let target = InboundStore::new(&tmp.path, "inst-b");
        let targets_stale_shared = inbound("shared", now - PENDING_TTL - hour);
        target
            .upsert(targets_stale_shared.clone(), now - PENDING_TTL)
            .unwrap();
        let targets_live_dup = InboundRecord {
            question: "the target's words".to_string(),
            ..inbound("live-dup", now - hour)
        };
        target.upsert(targets_live_dup.clone(), now).unwrap();
        target.upsert(inbound("l0", now - hour / 2), now).unwrap();
        target
            .upsert(
                inbound("stale-alone", now - PENDING_TTL - 2 * hour),
                now - PENDING_TTL,
            )
            .unwrap();

        assert_eq!(
            target.adopt_from(&source, now).unwrap(),
            Adopted {
                count: 1,
                displaced: vec![targets_stale_shared]
            },
            "only the freed id is adopted, and its expired twin comes back"
        );
        assert_eq!(
            target.get("shared").unwrap(),
            Some(fresh_shared.clone()),
            "another peer's fresh row takes the expired twin's id"
        );
        assert_eq!(
            target.get("live-dup").unwrap(),
            Some(targets_live_dup.clone()),
            "a live twin keeps the target's row"
        );
        assert_eq!(
            inbound_ids(&target.list(now).unwrap()),
            vec!["l0", "live-dup", "shared"],
            "merged newest first by received_at"
        );
        assert!(
            target.get("stale-alone").unwrap().is_some(),
            "an expired row the source does not name stays for the sweep"
        );
        assert_eq!(
            inbound_ids(&source.list(now).unwrap()),
            vec!["live-dup", "shared"],
            "the source is not touched (file order, latest filing first)"
        );

        assert_eq!(
            target.adopt_from(&source, now).unwrap(),
            Adopted::default(),
            "the re-key's second carry adopts and displaces nothing"
        );
        assert_eq!(
            inbound_ids(&target.list(now).unwrap()),
            vec!["l0", "live-dup", "shared"]
        );
        assert_eq!(target.get("live-dup").unwrap(), Some(targets_live_dup));
        assert_eq!(
            inbound_ids(&target.prune_expired(now).unwrap()),
            vec!["stale-alone"],
            "the sweep announces the lone expired row and never the replaced twin"
        );
    }

    #[test]
    fn prune_expired_returns_the_removed_rows_and_keeps_the_rest() {
        let tmp = TempDir::new("inbound-prune-expired");
        let base = 1_000_000;
        let store = InboundStore::new(&tmp.path, "inst");
        assert!(
            store.prune_expired(t_epoch(base)).unwrap().is_empty(),
            "no file, nothing expired"
        );
        assert!(!store.path().exists(), "a prune creates no file");
        store
            .upsert(inbound("stale-q", t_epoch(base - 30)), t_epoch(base))
            .unwrap();
        store
            .upsert(
                InboundRecord {
                    kind: InboundKind::Access,
                    question: String::new(),
                    envoy_question: String::new(),
                    paths: vec!["src/x.rs".into()],
                    ..inbound("stale-a", t_epoch(base - 20))
                },
                t_epoch(base),
            )
            .unwrap();
        store
            .upsert(inbound("fresh", t_epoch(base - 5)), t_epoch(base))
            .unwrap();
        let now = t_epoch(base - 20) + PENDING_TTL;

        let expired = store.prune_expired(now).unwrap();

        assert_eq!(inbound_ids(&expired), vec!["stale-a", "stale-q"]);
        assert_eq!(expired[0].kind, InboundKind::Access);
        assert_eq!(expired[1].kind, InboundKind::Question);
        let bytes = fs::read(store.path()).unwrap();
        assert_eq!(inbound_ids(&store.list(now).unwrap()), vec!["fresh"]);
        assert!(store.get("stale-q").unwrap().is_none());
        assert!(store.get("stale-a").unwrap().is_none());

        assert!(store.prune_expired(now).unwrap().is_empty());
        assert_eq!(
            fs::read(store.path()).unwrap(),
            bytes,
            "a prune with nothing expired does not rewrite the file"
        );
    }

    #[test]
    fn inbound_upsert_refuses_records_the_reader_would_refuse() {
        let tmp = TempDir::new("inbound-refuse");
        let store = InboundStore::new(&tmp.path, "inst");
        let base = inbound("fine", t_epoch(1_000));
        for (what, broken, needle) in [
            (
                "version",
                InboundRecord {
                    version: INBOUND_RECORD_VERSION + 1,
                    ..base.clone()
                },
                "version",
            ),
            (
                "empty id",
                InboundRecord {
                    id: String::new(),
                    ..base.clone()
                },
                "id",
            ),
            (
                "bad received_at",
                InboundRecord {
                    received_at: "yesterday".into(),
                    ..base.clone()
                },
                "RFC 3339",
            ),
            (
                "bad identity",
                InboundRecord {
                    peer_identity: "CD".repeat(16),
                    ..base.clone()
                },
                "peer_identity",
            ),
            (
                "long question",
                InboundRecord {
                    question: "q".repeat(PENDING_QUESTION_MAX_CHARS + 1),
                    ..base.clone()
                },
                "characters",
            ),
            (
                "long envoy question",
                InboundRecord {
                    envoy_question: "p".repeat(INBOUND_ENVOY_QUESTION_MAX_CHARS + 1),
                    ..base.clone()
                },
                "envoy question",
            ),
        ] {
            let err = store
                .upsert(broken, t_epoch(1_000))
                .unwrap_err()
                .to_string();
            assert!(err.contains("refusing"), "{what}: {err}");
            assert!(err.contains(needle), "{what}: {err}");
        }
        assert!(!store.path().exists());
    }

    #[test]
    fn a_newer_inbound_line_refuses_the_whole_store_and_surfaces_no_record() {
        let tmp = TempDir::new("inbound-newer-whole-store");
        let store = InboundStore::new(&tmp.path, "inst");
        store
            .upsert(inbound("fine", t_epoch(1_000)), t_epoch(1_000))
            .unwrap();
        let mut newer = serde_json::to_value(inbound("future", t_epoch(2_000))).unwrap();
        newer["version"] = serde_json::json!(INBOUND_RECORD_VERSION + 1);
        newer["future_field"] = serde_json::json!(1);
        let existing = fs::read_to_string(store.path()).unwrap();
        let written = format!("{newer}\n{existing}");
        fs::write(store.path(), &written).unwrap();

        let err = store.list(t_epoch(2_000)).unwrap_err().to_string();

        assert!(err.contains(&store.path().display().to_string()), "{err}");
        assert!(err.contains("inbound store"), "{err}");
        assert!(err.contains("line 1"), "{err}");
        assert!(
            err.contains(&format!("version {}", INBOUND_RECORD_VERSION + 1)),
            "{err}"
        );
        assert!(
            err.contains(&format!("version {INBOUND_RECORD_VERSION}")),
            "{err}"
        );
        assert!(err.contains("upgrade Coyote"), "{err}");
        assert!(err.contains("move the file aside"), "{err}");
        assert!(
            store.get("fine").is_err(),
            "no record of a refused store is readable"
        );
        assert_eq!(
            fs::read_to_string(store.path()).unwrap(),
            written,
            "a refused file is left where it is"
        );
    }

    #[test]
    fn a_pre_baseline_inbound_line_refuses_as_having_no_migration() {
        let tmp = TempDir::new("inbound-older");
        let store = InboundStore::new(&tmp.path, "inst");
        let mut older = serde_json::to_value(inbound("q1", t_epoch(1_000))).unwrap();
        older["version"] = serde_json::json!(0);
        fs::create_dir_all(store.path().parent().unwrap()).unwrap();
        fs::write(store.path(), format!("{older}\n")).unwrap();

        let err = store.list(t_epoch(1_000)).unwrap_err().to_string();

        assert!(err.contains("inbound store"), "{err}");
        assert!(err.contains("line 1"), "{err}");
        assert!(err.contains("version 0"), "{err}");
        assert!(err.contains("no migration"), "{err}");
        assert!(err.contains("move the file aside"), "{err}");
    }

    #[test]
    fn an_inbound_line_without_a_version_refuses_the_whole_store() {
        let tmp = TempDir::new("inbound-unversioned");
        let store = InboundStore::new(&tmp.path, "inst");
        let mut bare = serde_json::to_value(inbound("q1", t_epoch(1_000))).unwrap();
        bare.as_object_mut().unwrap().remove("version");
        fs::create_dir_all(store.path().parent().unwrap()).unwrap();
        fs::write(store.path(), format!("{bare}\n")).unwrap();

        let err = format!("{:#}", store.list(t_epoch(1_000)).unwrap_err());

        assert!(err.contains(&store.path().display().to_string()), "{err}");
        assert!(err.contains("line 1"), "{err}");
        assert!(err.contains("no readable `version` field"), "{err}");
        assert!(err.contains("move the file aside"), "{err}");
    }

    #[test]
    fn an_inbound_record_with_an_unknown_field_is_refused() {
        let tmp = TempDir::new("inbound-unknown-field");
        let store = InboundStore::new(&tmp.path, "inst");
        let mut current = serde_json::to_value(inbound("q1", t_epoch(1_000))).unwrap();
        current["added_later"] = serde_json::json!(true);
        fs::create_dir_all(store.path().parent().unwrap()).unwrap();
        fs::write(store.path(), format!("{current}\n")).unwrap();

        let err = format!("{:#}", store.list(t_epoch(1_000)).unwrap_err());

        assert!(err.contains("line 1"), "{err}");
        assert!(err.contains("inbound question"), "{err}");
        assert!(err.contains("added_later"), "{err}");
    }

    #[test]
    fn an_inbound_line_without_the_access_placeholders_loads_as_a_question() {
        let tmp = TempDir::new("inbound-access-defaults");
        let store = InboundStore::new(&tmp.path, "inst");
        let mut question = serde_json::to_value(inbound("q", t_epoch(1_000))).unwrap();
        let fields = question.as_object_mut().unwrap();
        assert!(
            !fields.contains_key("session_thread"),
            "an empty session_thread is not written"
        );
        for placeholder in ["kind", "paths", "reason"] {
            assert!(fields.remove(placeholder).is_some());
        }
        assert_eq!(
            question["version"],
            serde_json::json!(INBOUND_RECORD_VERSION)
        );
        let mut access = serde_json::to_value(inbound("a", t_epoch(1_001))).unwrap();
        access["kind"] = serde_json::json!("access");
        access["paths"] = serde_json::json!(["src/x.rs"]);
        access["reason"] = serde_json::json!("need it");
        fs::create_dir_all(store.path().parent().unwrap()).unwrap();
        fs::write(store.path(), format!("{access}\n{question}\n")).unwrap();

        let listed = store.list(t_epoch(1_001)).unwrap();

        assert_eq!(inbound_ids(&listed), vec!["a", "q"]);
        assert_eq!(listed[1].kind, InboundKind::Question);
        assert!(listed[1].paths.is_empty());
        assert!(listed[1].reason.is_empty());
        assert!(listed[1].session_thread.is_empty());
        assert_eq!(listed[0].kind, InboundKind::Access);
        assert_eq!(listed[0].paths, vec!["src/x.rs".to_string()]);
        assert_eq!(listed[0].reason, "need it");
    }

    #[test]
    fn inbound_upsert_holds_the_access_fields_to_the_record_kind() {
        let tmp = TempDir::new("inbound-kind-shape");
        let store = InboundStore::new(&tmp.path, "inst");
        let question = inbound("q", t_epoch(1_000));
        let access = InboundRecord {
            kind: InboundKind::Access,
            question: String::new(),
            envoy_question: String::new(),
            paths: vec!["src/x.rs".to_string()],
            reason: "need it".to_string(),
            ..inbound("a", t_epoch(1_000))
        };
        store.upsert(question.clone(), t_epoch(1_000)).unwrap();
        store.upsert(access.clone(), t_epoch(1_000)).unwrap();

        let cases = [
            (
                "a question with paths",
                InboundRecord {
                    paths: vec!["src/x.rs".to_string()],
                    ..question.clone()
                },
            ),
            (
                "a question with a reason",
                InboundRecord {
                    reason: "why".to_string(),
                    ..question.clone()
                },
            ),
            (
                "an access request without paths",
                InboundRecord {
                    paths: Vec::new(),
                    ..access.clone()
                },
            ),
            (
                "an access request past the path cap",
                InboundRecord {
                    paths: (0..=ACCESS_MAX_PATHS).map(|i| format!("p{i}.rs")).collect(),
                    ..access.clone()
                },
            ),
            (
                "an access request with a path that is not a wire path",
                InboundRecord {
                    paths: vec!["../x.rs".to_string()],
                    ..access.clone()
                },
            ),
            (
                "an access request with a reason past the cap",
                InboundRecord {
                    reason: "r".repeat(ACCESS_REASON_MAX_CHARS + 1),
                    ..access.clone()
                },
            ),
            (
                "an access request with a question",
                InboundRecord {
                    question: "may I?".to_string(),
                    ..access.clone()
                },
            ),
            (
                "an access request with an envoy question",
                InboundRecord {
                    envoy_question: "should we?".to_string(),
                    ..access.clone()
                },
            ),
        ];
        // Each under its own id, so the shape rule and not the no-rewrite rule refuses it.
        for (n, (what, broken)) in cases.into_iter().enumerate() {
            let broken = InboundRecord {
                id: format!("broken-{n}"),
                ..broken
            };
            assert!(
                store.upsert(broken, t_epoch(1_000)).is_err(),
                "{what} was stored"
            );
        }
        assert_eq!(
            inbound_ids(&store.list(t_epoch(1_000)).unwrap()),
            vec!["a", "q"]
        );
    }

    #[test]
    fn inbound_upsert_refuses_an_id_another_peer_holds_open() {
        let tmp = TempDir::new("inbound-collide");
        let store = InboundStore::new(&tmp.path, "inst");
        let first = inbound("shared", t_epoch(1_000));
        store.upsert(first.clone(), t_epoch(1_000)).unwrap();

        let mut other_peer = inbound("shared", t_epoch(1_001));
        other_peer.peer_destination = hex_lower(&[0xee; 16]);
        let err = store
            .upsert(other_peer, t_epoch(1_001))
            .unwrap_err()
            .to_string();
        assert!(err.contains("belongs to another session"), "{err}");
        assert_eq!(store.get("shared").unwrap(), Some(first.clone()));

        let mut same_peer = inbound("shared", t_epoch(1_002));
        same_peer.envoy_question = "asked again".into();
        store.upsert(same_peer.clone(), t_epoch(1_002)).unwrap();
        assert_eq!(store.get("shared").unwrap(), Some(same_peer));
        assert_eq!(store.list(t_epoch(1_002)).unwrap().len(), 1);
    }

    #[test]
    fn inbound_upsert_never_rewrites_an_access_request_or_changes_a_records_kind() {
        let tmp = TempDir::new("inbound-no-rewrite");
        let store = InboundStore::new(&tmp.path, "inst");
        let access = InboundRecord {
            kind: InboundKind::Access,
            question: String::new(),
            envoy_question: String::new(),
            paths: vec!["README.md".to_string()],
            reason: "the readme".to_string(),
            ..inbound("a", t_epoch(1_000))
        };
        let question = inbound("q", t_epoch(1_000));
        store.upsert(access.clone(), t_epoch(1_000)).unwrap();
        store.upsert(question.clone(), t_epoch(1_000)).unwrap();

        let swapped = InboundRecord {
            paths: vec!["src/secrets.rs".to_string()],
            received_at: Rfc3339::at(t_epoch(1_001)),
            ..access.clone()
        };
        let err = store
            .upsert(swapped, t_epoch(1_001))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("An access request is decided, never rewritten; refusing to replace `a`"),
            "{err}"
        );
        assert_eq!(store.get("a").unwrap(), Some(access.clone()));

        let question_as_access = InboundRecord {
            id: "q".to_string(),
            thread: "q".to_string(),
            ..access.clone()
        };
        let err = store
            .upsert(question_as_access, t_epoch(1_001))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(
                "`q` is already filed as a question; refusing to rewrite it as an access request"
            ),
            "{err}"
        );
        assert_eq!(store.get("q").unwrap(), Some(question.clone()));

        let access_as_question = InboundRecord {
            id: "a".to_string(),
            thread: "a".to_string(),
            ..question.clone()
        };
        let err = store
            .upsert(access_as_question, t_epoch(1_001))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(
                "`a` is already filed as an access request; refusing to rewrite it as a question"
            ),
            "{err}"
        );
        assert_eq!(store.get("a").unwrap(), Some(access));

        let mut reworded = question.clone();
        reworded.envoy_question = "asked again".into();
        store.upsert(reworded.clone(), t_epoch(1_002)).unwrap();
        assert_eq!(store.get("q").unwrap(), Some(reworded));
        assert_eq!(store.list(t_epoch(1_002)).unwrap().len(), 2);
    }

    #[test]
    fn file_unless_judges_the_rule_on_the_live_records_and_writes_nothing_when_it_refuses() {
        let tmp = TempDir::new("inbound-file-unless");
        let store = InboundStore::new(&tmp.path, "inst");
        let now = t_epoch(1_000_000);
        store
            .upsert(
                inbound("stale", now - PENDING_TTL - Duration::from_secs(1)),
                now - PENDING_TTL,
            )
            .unwrap();
        store.upsert(inbound("fresh", now), now).unwrap();

        let mut seen = Vec::new();
        let refused = store
            .file_unless(inbound("next", now), now, |open| {
                seen = inbound_ids(open).into_iter().map(str::to_string).collect();
                Some("full")
            })
            .unwrap();
        assert_eq!(refused, Err("full"));
        assert_eq!(seen, vec!["fresh".to_string()]);
        assert_eq!(inbound_ids(&store.list(now).unwrap()), vec!["fresh"]);

        let filed = store
            .file_unless(inbound("next", now), now, |_| None::<&str>)
            .unwrap();
        assert_eq!(filed, Ok(None));
        assert_eq!(
            inbound_ids(&store.list(now).unwrap()),
            vec!["next", "fresh"]
        );
    }

    #[test]
    fn inbound_upsert_lets_a_new_peer_reuse_an_expired_id() {
        let tmp = TempDir::new("inbound-expired-reuse");
        let store = InboundStore::new(&tmp.path, "inst");
        let now = t_epoch(1_000_000);
        let stale = inbound("shared", now - PENDING_TTL - Duration::from_secs(1));
        store.upsert(stale.clone(), now - PENDING_TTL).unwrap();
        store
            .upsert(inbound("between", now - Duration::from_secs(10)), now)
            .unwrap();

        let mut other_peer = inbound("shared", now);
        other_peer.peer_destination = hex_lower(&[0xee; 16]);
        assert_eq!(
            store.upsert(other_peer.clone(), now).unwrap(),
            Some(stale),
            "the expired row the id was taken from comes back to be announced"
        );

        let listed = store.list(now).unwrap();
        assert_eq!(
            inbound_ids(&listed),
            vec!["shared", "between"],
            "the reused id is filed at the head, not where the expired row sat"
        );
        assert_eq!(listed[0], other_peer);
    }

    /// A filing hands back a row only when it took an EXPIRED twin's id: a rewrite of a
    /// live row, a fresh id, a refusal judged under the lock and a `file_unless` that
    /// goes through all answer `None` (nothing is owed a line), while a `file_unless`
    /// over an expired twin hands it back like `upsert` does. The cap is the one
    /// remover that hands nothing back: a full store lets its oldest rows, expired or
    /// not, go without a word, and the sweep finds nothing of them afterwards.
    #[test]
    fn a_filing_hands_back_only_the_expired_twin_it_displaced_and_the_cap_hands_back_nothing() {
        let tmp = TempDir::new("inbound-displaced-only-when-expired");
        let store = InboundStore::new(&tmp.path, "inst");
        let now = t_epoch(1_000_000);
        let live = inbound("live", now - Duration::from_secs(60));
        assert_eq!(store.upsert(live.clone(), now).unwrap(), None, "a fresh id");
        let mut rewrite = live.clone();
        rewrite.envoy_question = "second thoughts".into();
        assert_eq!(
            store.upsert(rewrite, now).unwrap(),
            None,
            "a live row rewritten in place owes no line"
        );
        let stale = inbound("stale", now - PENDING_TTL - Duration::from_secs(1));
        store.upsert(stale.clone(), now - PENDING_TTL).unwrap();
        assert_eq!(
            store
                .file_unless(inbound("other", now), now, |live_rows| {
                    assert_eq!(
                        inbound_ids(live_rows),
                        vec!["live"],
                        "the rule sees live rows only"
                    );
                    Some("over the limit")
                })
                .unwrap(),
            Err("over the limit"),
            "a refusal files nothing"
        );
        assert_eq!(
            store
                .file_unless(inbound("other", now), now, |_| None::<&str>)
                .unwrap(),
            Ok(None),
            "a filing under a new id through the rule owes no line either"
        );
        assert_eq!(
            store
                .file_unless(inbound("stale", now), now, |_| None::<&str>)
                .unwrap(),
            Ok(Some(stale.clone())),
            "the expired twin comes back through the rule as it does through upsert"
        );
        assert!(
            store.prune_expired(now).unwrap().is_empty(),
            "the displaced row is not left for the sweep to announce twice"
        );

        // The cap: a full store of old rows, half of them expired, takes one more at the
        // head and lets the oldest go; the filing hands back nothing and the sweep later
        // finds only the expired rows that stayed.
        let base = now - PENDING_TTL - Duration::from_secs(INBOUND_MAX_ENTRIES as u64);
        let full: Vec<InboundRecord> = (0..INBOUND_MAX_ENTRIES)
            .rev()
            .map(|n| inbound(&format!("q{n}"), base + Duration::from_secs(n as u64 * 2)))
            .collect();
        store.file.write_all(&full).unwrap();
        let expired_before = store.list(now).unwrap().len();
        assert!(
            expired_before < INBOUND_MAX_ENTRIES,
            "some of the full store has expired"
        );
        assert_eq!(store.upsert(inbound("latest", now), now).unwrap(), None);
        assert!(
            store.get("q0").unwrap().is_none(),
            "the oldest row went silently"
        );
        assert_eq!(
            store
                .get("latest")
                .unwrap()
                .map(|record| record.id)
                .as_deref(),
            Some("latest")
        );
        let swept = store.prune_expired(now).unwrap();
        assert!(
            !swept.iter().any(|record| record.id == "q0"),
            "q0 is not the sweep's to announce"
        );
        assert_eq!(
            swept.len() + store.list(now).unwrap().len(),
            INBOUND_MAX_ENTRIES
        );
    }

    #[tokio::test]
    async fn correlations_answer_wakes_a_waiter_and_wait_never_removes_the_record() {
        let correlations = std::sync::Arc::new(Correlations::new());
        correlations
            .open(record("q1", SystemTime::now(), PendingState::Open))
            .unwrap();
        assert!(correlations.is_open("q1"));
        assert_eq!(
            correlations.wait("q1", Duration::from_millis(50)).await,
            WaitOutcome::Pending
        );
        assert_eq!(
            correlations.wait("nope", Duration::from_millis(50)).await,
            WaitOutcome::Unknown
        );

        let waiter = {
            let correlations = correlations.clone();
            tokio::spawn(async move { correlations.wait("q1", Duration::from_secs(10)).await })
        };
        tokio::task::yield_now().await;
        assert_eq!(
            correlations.answer("q1", reply_to("q1")),
            Some(Answered::Collectable)
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), waiter)
                .await
                .unwrap()
                .unwrap(),
            WaitOutcome::Replied(Box::new(reply_to("q1")))
        );

        assert!(!correlations.is_open("q1"), "answered is no longer open");
        assert_eq!(
            correlations.wait("q1", Duration::from_millis(10)).await,
            WaitOutcome::Replied(Box::new(reply_to("q1"))),
            "a wait collects nothing"
        );
        let listed = correlations.list();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].record.state, PendingState::Answered);
        assert_eq!(correlations.take_answer("q1"), Some(reply_to("q1")));
        assert_eq!(correlations.take_answer("q1"), None);
        assert!(correlations.get("q1").is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_reply_landing_between_the_state_read_and_the_first_poll_still_wakes_the_waiter() {
        let correlations = Correlations::new();
        correlations
            .open(record("q1", SystemTime::now(), PendingState::Open))
            .unwrap();
        *correlations.between_read_and_await.lock() =
            Some(Box::new(|correlations: &Correlations| {
                assert!(correlations.answer("q1", reply_to("q1")).is_some());
            }));
        let started = tokio::time::Instant::now();

        let outcome = correlations.wait("q1", Duration::from_secs(600)).await;

        assert!(
            correlations.between_read_and_await.lock().is_none(),
            "the answer must have landed inside the window"
        );
        assert_eq!(outcome, WaitOutcome::Replied(Box::new(reply_to("q1"))));
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "the waiter slept {:?} on a reply that was already there",
            started.elapsed()
        );
    }

    fn watched(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|id| id.to_string()).collect()
    }

    /// `wait_any` returns as soon as one watched id can be collected or has been
    /// escalated, reports every watched id, and removes nothing: the reply it saw is
    /// still there for `take_answer`.
    #[tokio::test]
    async fn wait_any_reports_each_id_and_never_removes_a_reply() {
        let correlations = std::sync::Arc::new(Correlations::new());
        for id in ["q1", "q2", "q3"] {
            correlations
                .open(record(id, SystemTime::now(), PendingState::Open))
                .unwrap();
        }
        let every = watched(&["q1", "q2", "q3", "gone"]);
        assert_eq!(
            correlations
                .wait_any(&watched(&["q1", "q2"]), Duration::from_millis(50))
                .await,
            [
                ("q1".to_string(), Readiness::Waiting),
                ("q2".to_string(), Readiness::Waiting),
            ]
        );

        let waiter = {
            let correlations = correlations.clone();
            let ids = watched(&["q1", "q2"]);
            tokio::spawn(async move { correlations.wait_any(&ids, Duration::from_secs(10)).await })
        };
        tokio::task::yield_now().await;
        assert_eq!(
            correlations.answer("q2", reply_to("q2")),
            Some(Answered::Collectable)
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), waiter)
                .await
                .unwrap()
                .unwrap(),
            [
                ("q1".to_string(), Readiness::Waiting),
                ("q2".to_string(), Readiness::Answered),
            ]
        );

        assert_eq!(
            correlations.answer("q3", reply_with("q3", Disposition::Escalated, None)),
            Some(Answered::Escalated)
        );
        assert_eq!(
            correlations
                .wait_any(&every, Duration::from_secs(600))
                .await,
            [
                ("q1".to_string(), Readiness::Waiting),
                ("q2".to_string(), Readiness::Answered),
                ("q3".to_string(), Readiness::Escalated),
                ("gone".to_string(), Readiness::Gone),
            ]
        );
        assert_eq!(correlations.take_answer("q2"), Some(reply_to("q2")));
    }

    /// A refusal is an answer like any other: it is filed for collection.
    #[tokio::test]
    async fn wait_any_reads_a_refused_reply_as_answered() {
        let correlations = Correlations::new();
        correlations
            .open(record("q1", SystemTime::now(), PendingState::Open))
            .unwrap();
        correlations.answer("q1", reply_with("q1", Disposition::Refused, Some(30)));
        assert_eq!(
            correlations
                .wait_any(&watched(&["q1"]), Duration::from_secs(600))
                .await,
            [("q1".to_string(), Readiness::Answered)]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn wait_any_waits_on_past_a_gone_id_until_none_is_left() {
        let correlations = std::sync::Arc::new(Correlations::new());
        for id in ["q1", "q2"] {
            correlations
                .open(record(id, SystemTime::now(), PendingState::Open))
                .unwrap();
        }
        let waiter = {
            let correlations = correlations.clone();
            tokio::spawn(async move {
                correlations
                    .wait_any(&watched(&["q1", "q2"]), Duration::from_secs(600))
                    .await
            })
        };
        tokio::task::yield_now().await;
        assert!(correlations.abandon("q1"));
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert!(!waiter.is_finished(), "a gone id alone ended the wait");

        assert!(correlations.abandon("q2"));
        assert_eq!(
            waiter.await.unwrap(),
            [
                ("q1".to_string(), Readiness::Gone),
                ("q2".to_string(), Readiness::Gone),
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_reply_landing_between_the_state_read_and_the_first_poll_still_wakes_wait_any() {
        let correlations = Correlations::new();
        correlations
            .open(record("q1", SystemTime::now(), PendingState::Open))
            .unwrap();
        *correlations.between_read_and_await.lock() =
            Some(Box::new(|correlations: &Correlations| {
                assert!(correlations.answer("q1", reply_to("q1")).is_some());
            }));
        let started = tokio::time::Instant::now();

        let readiness = correlations
            .wait_any(&watched(&["q1"]), Duration::from_secs(600))
            .await;

        assert!(correlations.between_read_and_await.lock().is_none());
        assert_eq!(readiness, [("q1".to_string(), Readiness::Answered)]);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "the waiter slept {:?} on a reply that was already there",
            started.elapsed()
        );
    }

    #[test]
    fn an_unmatched_reply_is_not_an_answer() {
        let correlations = Correlations::new();
        correlations
            .open(record("q1", SystemTime::now(), PendingState::Open))
            .unwrap();

        assert_eq!(correlations.answer("q2", reply_to("q2")), None);
        assert_eq!(
            correlations.answer("q1", reply_to("q1")),
            Some(Answered::Collectable)
        );
        assert!(
            correlations.answer("q1", reply_to("q1")).is_none(),
            "the first answer stands"
        );
        assert_eq!(
            correlations.take_answer("unknown"),
            None,
            "collecting an unknown id removes nothing"
        );
        assert_eq!(correlations.list().len(), 1);
    }

    #[test]
    fn a_reply_from_another_identity_does_not_answer_the_question() {
        let correlations = Correlations::new();
        correlations
            .open(record("q1", SystemTime::now(), PendingState::Open))
            .unwrap();
        let mut impostor = reply_to("q1");
        impostor.source_identity = hex_lower(&[0xee; 16]);

        assert_eq!(correlations.answer("q1", impostor), None);
        assert!(correlations.is_open("q1"), "the question is still waiting");

        let mut upper = reply_to("q1");
        upper.source_identity = upper.source_identity.to_ascii_uppercase();
        assert!(
            correlations.answer("q1", upper).is_some(),
            "the identity compare is case-insensitive"
        );
    }

    /// A message's escalation keeps it waiting, on disk too; the reply that follows
    /// closes it, in memory and on disk, and leaves nothing to collect.
    #[test]
    fn a_reply_to_a_message_closes_it_and_an_escalation_keeps_it_open() {
        let tmp = TempDir::new("pending-message-closes");
        let now = SystemTime::now();
        let correlations = Correlations::new();
        correlations
            .attach_store(PendingStore::new(&tmp.path, "inst"), now)
            .unwrap();
        correlations
            .open(PendingRecord {
                kind: CorrelationKind::Message,
                ..record("m1", now, PendingState::Open)
            })
            .unwrap();
        let on_disk = || ids(&PendingStore::new(&tmp.path, "inst").list(now).unwrap()).join(",");

        assert_eq!(
            correlations.answer("m1", reply_with("m1", Disposition::Escalated, None)),
            Some(Answered::Escalated)
        );
        assert_eq!(
            correlations.get("m1").unwrap().record.state,
            PendingState::Escalated
        );
        assert_eq!(on_disk(), "m1");

        assert_eq!(
            correlations.answer("m1", reply_to("m1")),
            Some(Answered::ClosedMessage)
        );
        assert!(correlations.get("m1").is_none());
        assert_eq!(on_disk(), "", "the store forgets it too");
        assert_eq!(correlations.take_answer("m1"), None);
        assert_eq!(
            correlations.answer("m1", reply_to("m1")),
            None,
            "a second reply answers nothing"
        );
    }

    #[test]
    fn a_store_carries_open_and_uncollected_questions_to_the_next_correlations() {
        let tmp = TempDir::new("pending-carry");
        // `open` and `answer` stamp their store writes with the wall clock, so the
        // records must be sent now or the TTL evicts them on the way in.
        let now = SystemTime::now();
        let first = Correlations::new();
        assert_eq!(
            first
                .attach_store(PendingStore::new(&tmp.path, "inst"), now)
                .unwrap(),
            0
        );
        first.open(record("open", now, PendingState::Open)).unwrap();
        first
            .open(record(
                "answered",
                now + Duration::from_secs(1),
                PendingState::Open,
            ))
            .unwrap();
        assert!(first.answer("answered", reply_to("answered")).is_some());
        first
            .open(record(
                "collected",
                now + Duration::from_secs(2),
                PendingState::Open,
            ))
            .unwrap();
        assert!(first.answer("collected", reply_to("collected")).is_some());
        assert!(first.take_answer("collected").is_some());
        drop(first);
        // An answered record on disk with no reply persisted beside it: nothing to collect.
        let store = PendingStore::new(&tmp.path, "inst");
        store
            .upsert(
                record(
                    "legacy",
                    now + Duration::from_secs(3),
                    PendingState::Answered,
                ),
                now,
            )
            .unwrap();

        let second = Correlations::new();
        assert_eq!(second.attach_store(store, now).unwrap(), 2);
        assert!(second.is_open("open"));
        assert!(second.get("legacy").is_none());
        assert_eq!(
            second.take_answer("answered"),
            Some(reply_to("answered")),
            "an uncollected answer is there for the next process"
        );
        assert_eq!(
            ids(&PendingStore::new(&tmp.path, "inst").list(now).unwrap()),
            vec!["open"]
        );
        assert!(second.answer("open", reply_to("open")).is_some());
        let on_disk = PendingStore::new(&tmp.path, "inst").list(now).unwrap();
        assert_eq!(on_disk[0].state, PendingState::Answered);
        assert_eq!(on_disk[0].reply, Some(reply_to("open")));
    }

    #[test]
    fn a_store_that_cannot_be_read_is_refused_and_what_was_attached_stays() {
        let tmp = TempDir::new("pending-unreadable");
        let now = SystemTime::now();
        let correlations = Correlations::new();
        correlations
            .attach_store(PendingStore::new(&tmp.path, "inst-a"), now)
            .unwrap();
        correlations
            .open(record("from-a", now, PendingState::Open))
            .unwrap();
        let store_b = PendingStore::new(&tmp.path, "inst-b");
        fs::write(store_b.path(), "not json\n").unwrap();
        let before = fs::read_to_string(store_b.path()).unwrap();

        let err = store_b.load_pending(now).unwrap_err().to_string();
        assert!(err.contains("move the file aside"), "{err}");
        assert_eq!(
            fs::read_to_string(store_b.path()).unwrap(),
            before,
            "a refused file is left as it was"
        );
        let err = correlations
            .attach_store(PendingStore::new(&tmp.path, "inst-b"), now)
            .unwrap_err()
            .to_string();
        assert!(err.contains("line 1"), "{err}");
        assert!(
            correlations.is_open("from-a"),
            "A's questions stay in memory"
        );
        correlations
            .open(record("still-a", now, PendingState::Open))
            .unwrap();
        assert_eq!(
            ids(&PendingStore::new(&tmp.path, "inst-a").list(now).unwrap()),
            vec!["still-a", "from-a"],
            "writes still go to A"
        );

        correlations.adopt(PendingStore::new(&tmp.path, "inst-c"), vec![]);
        assert!(correlations.list().is_empty());
        correlations
            .open(record("from-c", now, PendingState::Open))
            .unwrap();
        assert_eq!(
            ids(&PendingStore::new(&tmp.path, "inst-c").list(now).unwrap()),
            vec!["from-c"]
        );
    }

    #[test]
    fn attaching_another_store_rebuilds_from_it_and_detaching_forgets_everything() {
        let tmp = TempDir::new("pending-rebind");
        let now = SystemTime::now();
        let correlations = Correlations::new();
        correlations
            .attach_store(PendingStore::new(&tmp.path, "inst-a"), now)
            .unwrap();
        correlations
            .open(record("from-a", now, PendingState::Open))
            .unwrap();
        let store_b = PendingStore::new(&tmp.path, "inst-b");
        store_b
            .upsert(record("from-b", now, PendingState::Open), now)
            .unwrap();

        assert_eq!(correlations.attach_store(store_b, now).unwrap(), 1);
        assert!(
            correlations.get("from-a").is_none(),
            "A's questions are A's"
        );
        assert!(correlations.is_open("from-b"));
        assert_eq!(
            ids(&PendingStore::new(&tmp.path, "inst-a").list(now).unwrap()),
            vec!["from-a"],
            "A's file is left for A's next install"
        );

        correlations.detach_store();
        assert!(correlations.list().is_empty());
        correlations
            .open(record("unstored", now, PendingState::Open))
            .unwrap();
        assert!(
            PendingStore::new(&tmp.path, "inst-b")
                .list(now)
                .unwrap()
                .iter()
                .all(|record| record.id != "unstored"),
            "nothing is written once detached"
        );
    }

    #[test]
    fn abandon_forgets_an_open_question_on_disk_too_and_leaves_an_answered_one() {
        let tmp = TempDir::new("pending-abandon");
        let now = SystemTime::now();
        let correlations = Correlations::new();
        correlations
            .attach_store(PendingStore::new(&tmp.path, "inst"), now)
            .unwrap();
        correlations
            .open(record("failed", now, PendingState::Open))
            .unwrap();
        correlations
            .open(record("answered", now, PendingState::Open))
            .unwrap();
        assert!(
            correlations
                .answer("answered", reply_to("answered"))
                .is_some()
        );

        assert!(correlations.abandon("failed"));
        assert!(!correlations.abandon("failed"), "already gone");
        assert!(
            !correlations.abandon("answered"),
            "an answer waits for take_answer"
        );
        assert!(!correlations.abandon("unknown"));
        assert!(correlations.get("failed").is_none());
        assert_eq!(
            ids(&PendingStore::new(&tmp.path, "inst").list(now).unwrap()),
            vec!["answered"]
        );
    }

    #[tokio::test]
    async fn an_escalated_reply_keeps_the_question_pending_across_a_reopen() {
        let tmp = TempDir::new("pending-escalated");
        let now = SystemTime::now();
        let identity = hex_lower(&[0xcd; 16]);
        let first = Correlations::new();
        first
            .attach_store(PendingStore::new(&tmp.path, "inst"), now)
            .unwrap();
        first.open(record("q1", now, PendingState::Open)).unwrap();

        assert_eq!(
            first.answer("q1", reply_with("q1", Disposition::Escalated, None)),
            Some(Answered::Escalated)
        );

        let listed = first.list();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].record.state, PendingState::Escalated);
        assert!(listed[0].record.reply.is_none());
        assert!(listed[0].reply.is_none());
        assert_eq!(
            first.wait("q1", Duration::from_millis(10)).await,
            WaitOutcome::Escalated
        );
        assert!(first.is_open("q1"));
        assert!(first.accepts_reply_from("q1", &identity, Disposition::Answered));
        assert_eq!(first.take_answer("q1"), None, "nothing to collect yet");
        drop(first);

        let second = Correlations::new();
        assert_eq!(
            second
                .attach_store(PendingStore::new(&tmp.path, "inst"), now)
                .unwrap(),
            1
        );
        let listed = second.list();
        assert_eq!(listed[0].record.state, PendingState::Escalated);
        assert_eq!(
            second.wait("q1", Duration::from_millis(10)).await,
            WaitOutcome::Escalated
        );
        assert!(second.accepts_reply_from("q1", &identity, Disposition::Answered));

        let answer = reply_with("q1", Disposition::Answered, None);
        assert_eq!(
            second.answer("q1", answer.clone()),
            Some(Answered::Collectable)
        );
        assert_eq!(
            second.wait("q1", Duration::from_millis(10)).await,
            WaitOutcome::Replied(Box::new(answer.clone()))
        );
        assert!(!second.accepts_reply_from("q1", &identity, Disposition::Answered));
        assert_eq!(second.take_answer("q1"), Some(answer));
    }

    #[test]
    fn a_second_escalated_reply_to_an_escalated_question_is_not_an_answer_and_is_not_recorded() {
        let tmp = TempDir::new("pending-escalated-twice");
        let now = SystemTime::now();
        let identity = hex_lower(&[0xcd; 16]);
        let correlations = Correlations::new();
        correlations
            .attach_store(PendingStore::new(&tmp.path, "inst"), now)
            .unwrap();
        correlations
            .open(record("q1", now, PendingState::Open))
            .unwrap();
        assert_eq!(
            correlations.answer("q1", reply_with("q1", Disposition::Escalated, None)),
            Some(Answered::Escalated)
        );
        let store_file = mesh_cache_dir(&tmp.path).join("pending-inst.jsonl");
        assert!(store_file.is_file());
        fs::remove_file(&store_file).unwrap();

        assert!(!correlations.accepts_reply_from("q1", &identity, Disposition::Escalated));
        assert!(
            correlations
                .answer("q1", reply_with("q1", Disposition::Escalated, None))
                .is_none(),
            "escalation is one-shot"
        );
        assert!(
            !store_file.exists(),
            "a reply that answers nothing does not touch the store"
        );
        assert_eq!(
            correlations.get("q1").unwrap().record.state,
            PendingState::Escalated
        );

        for disposition in [
            Disposition::Answered,
            Disposition::Refused,
            Disposition::BudgetExhausted,
        ] {
            assert!(
                correlations.accepts_reply_from("q1", &identity, disposition),
                "{disposition:?} still closes an escalated question"
            );
        }
        assert!(
            correlations
                .answer("q1", reply_with("q1", Disposition::Answered, None))
                .is_some()
        );
        assert_eq!(
            correlations.get("q1").unwrap().record.state,
            PendingState::Answered
        );
        assert!(store_file.is_file(), "the answer is recorded");
    }

    fn task(id: &str, sent_at: SystemTime) -> PendingRecord {
        PendingRecord {
            kind: CorrelationKind::Task,
            ..record(id, sent_at, PendingState::Open)
        }
    }

    #[tokio::test]
    async fn an_accepted_task_stays_open_across_a_reopen_until_its_answer() {
        let tmp = TempDir::new("pending-task-accepted");
        let now = SystemTime::now();
        let identity = hex_lower(&[0xcd; 16]);
        let first = Correlations::new();
        first
            .attach_store(PendingStore::new(&tmp.path, "inst"), now)
            .unwrap();
        first.open(task("t1", now)).unwrap();

        assert_eq!(
            first.answer("t1", reply_with("t1", Disposition::Accepted, None)),
            Some(Answered::Accepted)
        );
        let listed = first.list();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].record.state, PendingState::Accepted);
        assert!(listed[0].reply.is_none());
        assert!(first.is_open("t1"));
        assert_eq!(
            first.wait("t1", Duration::from_millis(10)).await,
            WaitOutcome::Accepted
        );
        assert_eq!(first.take_answer("t1"), None, "nothing to collect yet");
        let on_disk = PendingStore::new(&tmp.path, "inst").list(now).unwrap();
        assert_eq!(on_disk[0].state, PendingState::Accepted);
        assert_eq!(on_disk[0].kind, CorrelationKind::Task);
        drop(first);

        let second = Correlations::new();
        assert_eq!(
            second
                .attach_store(PendingStore::new(&tmp.path, "inst"), now)
                .unwrap(),
            1
        );
        let listed = second.list();
        assert_eq!(listed[0].record.state, PendingState::Accepted);
        assert_eq!(listed[0].record.kind, CorrelationKind::Task);
        assert_eq!(
            second.wait("t1", Duration::from_millis(10)).await,
            WaitOutcome::Accepted
        );
        assert!(second.accepts_reply_from("t1", &identity, Disposition::Answered));

        let answer = reply_with("t1", Disposition::Answered, None);
        assert_eq!(
            second.answer("t1", answer.clone()),
            Some(Answered::TaskResult)
        );
        assert_eq!(
            second.wait("t1", Duration::from_millis(10)).await,
            WaitOutcome::Replied(Box::new(answer.clone()))
        );
        assert_eq!(second.take_answer("t1"), Some(answer));
        assert_eq!(second.take_answer("t1"), None);
    }

    #[test]
    fn a_failed_reply_closes_an_accepted_task_and_is_collected_once() {
        let correlations = Correlations::new();
        correlations.open(task("t1", SystemTime::now())).unwrap();
        assert_eq!(
            correlations.answer("t1", reply_with("t1", Disposition::Accepted, None)),
            Some(Answered::Accepted)
        );

        let failed = reply_with("t1", Disposition::Failed, None);
        assert_eq!(
            correlations.answer("t1", failed.clone()),
            Some(Answered::TaskResult)
        );
        assert_eq!(
            correlations.get("t1").unwrap().record.state,
            PendingState::Answered
        );
        assert!(!correlations.is_open("t1"));
        assert_eq!(correlations.take_answer("t1"), Some(failed));
        assert_eq!(correlations.take_answer("t1"), None);
    }

    /// A cancel the requester sends is a message naming the task: it opens and closes no
    /// correlation, so the task stays open for a cancel and a late answer is still its
    /// result.
    #[test]
    fn a_task_stays_open_after_its_cancel_and_a_late_answer_closes_it_as_the_result() {
        let correlations = Correlations::new();
        correlations.open(task("t1", SystemTime::now())).unwrap();
        correlations.answer("t1", reply_with("t1", Disposition::Accepted, None));
        assert!(correlations.open_task("t1").is_some());
        assert!(correlations.is_open("t1"));

        let late = reply_with("t1", Disposition::Answered, None);
        assert_eq!(
            correlations.answer("t1", late.clone()),
            Some(Answered::TaskResult)
        );
        assert!(!correlations.is_open("t1"));
        assert!(correlations.open_task("t1").is_none());
        assert_eq!(correlations.take_answer("t1"), Some(late));
    }

    #[test]
    fn an_answered_or_failed_task_result_survives_a_reopen_until_it_is_collected() {
        for disposition in [Disposition::Answered, Disposition::Failed] {
            let tmp = TempDir::new("pending-task-result-reopen");
            let now = SystemTime::now();
            let first = Correlations::new();
            first
                .attach_store(PendingStore::new(&tmp.path, "inst"), now)
                .unwrap();
            first.open(task("t1", now)).unwrap();
            let result = reply_with("t1", disposition, None);
            assert_eq!(
                first.answer("t1", result.clone()),
                Some(Answered::TaskResult)
            );
            drop(first);

            let second = Correlations::new();
            second
                .attach_store(PendingStore::new(&tmp.path, "inst"), now)
                .unwrap();
            assert_eq!(
                second.get("t1").map(|correlation| correlation.record.state),
                Some(PendingState::Answered),
                "{disposition:?}"
            );
            assert_eq!(second.take_answer("t1"), Some(result), "{disposition:?}");
            drop(second);

            let third = Correlations::new();
            third
                .attach_store(PendingStore::new(&tmp.path, "inst"), now)
                .unwrap();
            assert_eq!(third.take_answer("t1"), None, "{disposition:?}");
        }
    }

    #[test]
    fn only_a_running_task_awaits_progress_and_only_from_its_worker() {
        let correlations = Correlations::new();
        let now = SystemTime::now();
        let worker = hex_lower(&[0xcd; 16]);
        correlations.open(task("t1", now)).unwrap();
        correlations
            .open(record("q1", now, PendingState::Open))
            .unwrap();

        assert!(correlations.awaits_task_progress_from("t1", &worker));
        assert!(correlations.awaits_task_progress_from("t1", &worker.to_uppercase()));
        assert!(!correlations.awaits_task_progress_from("t1", &hex_lower(&[0xee; 16])));
        assert!(!correlations.awaits_task_progress_from("q1", &worker));
        assert!(!correlations.awaits_task_progress_from("t2", &worker));

        correlations.answer("t1", reply_with("t1", Disposition::Accepted, None));
        assert!(correlations.awaits_task_progress_from("t1", &worker));
        assert_eq!(
            correlations.get("t1").unwrap().record.state,
            PendingState::Accepted,
            "asking changes nothing"
        );

        correlations.answer("t1", reply_with("t1", Disposition::Answered, None));
        assert!(!correlations.awaits_task_progress_from("t1", &worker));
    }

    #[test]
    fn only_a_task_still_open_or_accepted_is_open_for_a_cancel() {
        let correlations = Correlations::new();
        let now = SystemTime::now();
        correlations.open(task("t1", now)).unwrap();
        correlations
            .open(record("q1", now, PendingState::Open))
            .unwrap();

        assert!(correlations.open_task("t1").is_some());
        assert!(correlations.open_task("q1").is_none());
        assert!(correlations.open_task("t2").is_none());

        correlations.answer("t1", reply_with("t1", Disposition::Accepted, None));
        assert!(correlations.open_task("t1").is_some());

        correlations.answer("t1", reply_with("t1", Disposition::Failed, None));
        assert!(correlations.open_task("t1").is_none());
    }

    #[test]
    fn a_failed_reply_closes_an_open_task_and_is_collected_once() {
        let tmp = TempDir::new("pending-task-failed");
        let now = SystemTime::now();
        let correlations = Correlations::new();
        correlations
            .attach_store(PendingStore::new(&tmp.path, "inst"), now)
            .unwrap();
        correlations.open(task("t1", now)).unwrap();

        let failed = reply_with("t1", Disposition::Failed, None);
        assert_eq!(
            correlations.answer("t1", failed.clone()),
            Some(Answered::TaskResult)
        );
        let on_disk = PendingStore::new(&tmp.path, "inst").list(now).unwrap();
        assert_eq!(on_disk[0].state, PendingState::Answered);
        assert_eq!(on_disk[0].reply, Some(failed.clone()));
        assert_eq!(correlations.take_answer("t1"), Some(failed));
        assert_eq!(correlations.take_answer("t1"), None);
        assert_eq!(
            correlations.answer("t1", reply_with("t1", Disposition::Failed, None)),
            None,
            "a second terminal reply answers nothing"
        );
    }

    #[test]
    fn a_second_accepted_reply_to_an_accepted_task_is_not_an_answer() {
        let identity = hex_lower(&[0xcd; 16]);
        let correlations = Correlations::new();
        correlations.open(task("t1", SystemTime::now())).unwrap();
        assert_eq!(
            correlations.answer("t1", reply_with("t1", Disposition::Accepted, None)),
            Some(Answered::Accepted)
        );

        assert!(!correlations.accepts_reply_from("t1", &identity, Disposition::Accepted));
        assert_eq!(
            correlations.answer("t1", reply_with("t1", Disposition::Accepted, None)),
            None,
            "acceptance is one-shot"
        );
        assert_eq!(
            correlations.get("t1").unwrap().record.state,
            PendingState::Accepted
        );
        for disposition in [
            Disposition::Answered,
            Disposition::Failed,
            Disposition::Refused,
            Disposition::BudgetExhausted,
        ] {
            assert!(
                correlations.accepts_reply_from("t1", &identity, disposition),
                "{disposition:?} still closes an accepted task"
            );
        }
    }

    #[test]
    fn an_accepted_reply_from_another_identity_leaves_the_task_open() {
        let correlations = Correlations::new();
        correlations.open(task("t1", SystemTime::now())).unwrap();
        let mut impostor = reply_with("t1", Disposition::Accepted, None);
        impostor.source_identity = hex_lower(&[0xee; 16]);

        assert!(!correlations.accepts_reply_from(
            "t1",
            &impostor.source_identity,
            Disposition::Accepted
        ));
        assert_eq!(correlations.answer("t1", impostor), None);
        assert_eq!(
            correlations.get("t1").unwrap().record.state,
            PendingState::Open
        );
    }

    #[test]
    fn an_accepted_reply_to_a_question_still_closes_it() {
        let correlations = Correlations::new();
        correlations
            .open(record("q1", SystemTime::now(), PendingState::Open))
            .unwrap();

        let accepted = reply_with("q1", Disposition::Accepted, None);
        assert_eq!(
            correlations.answer("q1", accepted.clone()),
            Some(Answered::Collectable)
        );
        assert_eq!(correlations.take_answer("q1"), Some(accepted));
    }

    #[test]
    fn an_escalated_reply_to_an_accepted_task_is_not_an_answer() {
        let identity = hex_lower(&[0xcd; 16]);
        let correlations = Correlations::new();
        correlations.open(task("t1", SystemTime::now())).unwrap();
        assert_eq!(
            correlations.answer("t1", reply_with("t1", Disposition::Accepted, None)),
            Some(Answered::Accepted)
        );

        assert!(!correlations.accepts_reply_from("t1", &identity, Disposition::Escalated));
        assert_eq!(
            correlations.answer("t1", reply_with("t1", Disposition::Escalated, None)),
            None,
            "an accepted task never moves to escalated"
        );
        assert_eq!(
            correlations.get("t1").unwrap().record.state,
            PendingState::Accepted
        );
        let answered = reply_with("t1", Disposition::Answered, None);
        assert_eq!(
            correlations.answer("t1", answered.clone()),
            Some(Answered::TaskResult)
        );
        assert_eq!(correlations.take_answer("t1"), Some(answered));
    }

    #[test]
    fn an_accepted_reply_to_an_escalated_task_is_not_an_answer() {
        let identity = hex_lower(&[0xcd; 16]);
        let correlations = Correlations::new();
        correlations.open(task("t1", SystemTime::now())).unwrap();
        assert_eq!(
            correlations.answer("t1", reply_with("t1", Disposition::Escalated, None)),
            Some(Answered::Escalated)
        );

        assert!(!correlations.accepts_reply_from("t1", &identity, Disposition::Accepted));
        assert_eq!(
            correlations.answer("t1", reply_with("t1", Disposition::Accepted, None)),
            None,
            "an escalated task never moves to accepted"
        );
        assert_eq!(
            correlations.get("t1").unwrap().record.state,
            PendingState::Escalated
        );
        assert!(correlations.accepts_reply_from("t1", &identity, Disposition::Failed));
    }

    #[test]
    fn an_accepted_reply_still_closes_an_escalated_question() {
        let correlations = Correlations::new();
        correlations
            .open(record("q1", SystemTime::now(), PendingState::Open))
            .unwrap();
        assert_eq!(
            correlations.answer("q1", reply_with("q1", Disposition::Escalated, None)),
            Some(Answered::Escalated)
        );

        let accepted = reply_with("q1", Disposition::Accepted, None);
        assert_eq!(
            correlations.answer("q1", accepted.clone()),
            Some(Answered::Collectable)
        );
        assert_eq!(correlations.take_answer("q1"), Some(accepted));
    }

    #[test]
    fn pending_lines_written_without_a_kind_load_as_questions() {
        let tmp = TempDir::new("pending-no-kind");
        let store = PendingStore::new(&tmp.path, "inst");
        let line = |id: &str, state: &str| {
            format!(
                concat!(
                    r#"{{"version":2,"id":"{id}","#,
                    r#""peer_destination":"abababababababababababababababab","#,
                    r#""peer_identity":"cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd","#,
                    r#""thread":"{id}","question":"still pending?","#,
                    r#""sent_at":"1970-01-01T00:16:40Z","timeout_at":"1970-01-01T00:17:10Z","#,
                    r#""state":"{state}"}}"#,
                    "\n"
                ),
                id = id,
                state = state
            )
        };
        fs::create_dir_all(store.path().parent().unwrap()).unwrap();
        fs::write(
            store.path(),
            [
                line("q-open", "open"),
                line("q-escalated", "escalated"),
                line("q-answered", "answered"),
            ]
            .concat(),
        )
        .unwrap();

        let mut listed = store.list(t_epoch(1_100)).unwrap();
        listed.sort_by(|a, b| a.id.cmp(&b.id));

        let loaded: Vec<(&str, PendingState, CorrelationKind)> = listed
            .iter()
            .map(|record| (record.id.as_str(), record.state, record.kind))
            .collect();
        assert_eq!(
            loaded,
            vec![
                ("q-answered", PendingState::Answered, CorrelationKind::Ask),
                ("q-escalated", PendingState::Escalated, CorrelationKind::Ask),
                ("q-open", PendingState::Open, CorrelationKind::Ask),
            ]
        );
    }

    #[test]
    fn a_task_profile_is_written_only_when_named_and_an_old_line_loads_without_one() {
        let tmp = TempDir::new("pending-no-profile");
        let store = PendingStore::new(&tmp.path, "inst");
        fs::create_dir_all(store.path().parent().unwrap()).unwrap();
        fs::write(
            store.path(),
            concat!(
                r#"{"version":2,"id":"t-old","#,
                r#""peer_destination":"abababababababababababababababab","#,
                r#""peer_identity":"cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd","#,
                r#""thread":"t-old","question":"fix the build","#,
                r#""sent_at":"1970-01-01T00:16:40Z","timeout_at":"1970-01-01T00:17:10Z","#,
                r#""state":"open","kind":"task"}"#,
                "\n"
            ),
        )
        .unwrap();
        let listed = store.list(t_epoch(1_100)).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].kind, CorrelationKind::Task);
        assert_eq!(listed[0].profile, None);

        let unnamed = serde_json::to_value(&listed[0]).unwrap();
        assert!(unnamed.get("profile").is_none(), "{unnamed}");

        let named = PendingRecord {
            profile: Some("notes".to_string()),
            ..listed[0].clone()
        };
        let line = serde_json::to_string(&named).unwrap();
        assert!(line.contains(r#""profile":"notes""#), "{line}");
        assert_eq!(serde_json::from_str::<PendingRecord>(&line).unwrap(), named);
    }

    #[test]
    fn a_task_profile_survives_a_reopen() {
        let tmp = TempDir::new("pending-task-profile-reopen");
        let now = SystemTime::now();
        let first = Correlations::new();
        first
            .attach_store(PendingStore::new(&tmp.path, "inst"), now)
            .unwrap();
        first
            .open(PendingRecord {
                profile: Some("notes".to_string()),
                ..task("t1", now)
            })
            .unwrap();
        first.open(task("t2", now)).unwrap();
        drop(first);

        let second = Correlations::new();
        second
            .attach_store(PendingStore::new(&tmp.path, "inst"), now)
            .unwrap();
        let profile_of = |id: &str| second.get(id).unwrap().record.profile;
        assert_eq!(profile_of("t1").as_deref(), Some("notes"));
        assert_eq!(profile_of("t2"), None);
    }

    fn a_closing_disposition_ends_the_question(disposition: Disposition, retry_after: u32) {
        let correlations = Correlations::new();
        correlations
            .open(record("q1", SystemTime::now(), PendingState::Open))
            .unwrap();

        assert_eq!(
            correlations.answer("q1", reply_with("q1", disposition, Some(retry_after))),
            Some(Answered::Collectable)
        );

        assert_eq!(
            correlations.get("q1").unwrap().record.state,
            PendingState::Answered
        );
        assert!(!correlations.is_open("q1"));
        assert!(
            correlations
                .answer("q1", reply_with("q1", Disposition::Answered, None))
                .is_none(),
            "the question is closed to a second reply"
        );
        let reply = correlations.take_answer("q1").unwrap();
        assert_eq!(reply.disposition(), disposition);
        assert_eq!(reply.retry_after, Some(retry_after));
        assert!(correlations.get("q1").is_none());
    }

    #[test]
    fn a_refused_reply_closes_the_question_with_its_disposition_and_retry_after() {
        a_closing_disposition_ends_the_question(Disposition::Refused, 90);
    }

    #[test]
    fn a_budget_exhausted_reply_closes_the_question_like_a_refusal() {
        a_closing_disposition_ends_the_question(Disposition::BudgetExhausted, 3600);
    }

    #[test]
    fn a_refused_task_reply_is_kept_as_if_it_named_no_wait() {
        let tmp = TempDir::new("pending-task-refused-wait");
        let now = SystemTime::now();
        let correlations = Correlations::new();
        correlations
            .attach_store(PendingStore::new(&tmp.path, "inst"), now)
            .unwrap();
        correlations.open(task("t1", now)).unwrap();

        assert_eq!(
            correlations.answer("t1", reply_with("t1", Disposition::Refused, Some(3600))),
            Some(Answered::TaskResult)
        );

        let without_wait = reply_with("t1", Disposition::Refused, None);
        let listed = correlations.list();
        assert_eq!(listed[0].record.reply.as_ref(), Some(&without_wait));
        assert_eq!(listed[0].reply.as_ref(), Some(&without_wait));
        let on_disk = PendingStore::new(&tmp.path, "inst").list(now).unwrap();
        assert_eq!(on_disk[0].reply.as_ref(), Some(&without_wait));
        assert_eq!(correlations.take_answer("t1"), Some(without_wait));
    }

    #[test]
    fn a_budget_exhausted_task_reply_keeps_its_wait() {
        let correlations = Correlations::new();
        correlations.open(task("t1", SystemTime::now())).unwrap();
        let reply = reply_with("t1", Disposition::BudgetExhausted, Some(3600));

        assert_eq!(
            correlations.answer("t1", reply.clone()),
            Some(Answered::TaskResult)
        );
        assert_eq!(correlations.take_answer("t1"), Some(reply));
    }

    #[test]
    fn thread_is_persisted_on_pending_and_inbound_records() {
        let tmp = TempDir::new("pending-thread");
        let now = SystemTime::now();
        let correlations = Correlations::new();
        correlations
            .attach_store(PendingStore::new(&tmp.path, "inst"), now)
            .unwrap();
        correlations
            .open(PendingRecord {
                thread: "t-root".into(),
                ..record("q1", now, PendingState::Open)
            })
            .unwrap();
        assert_eq!(correlations.thread_of("q1"), Some("t-root".to_string()));
        assert_eq!(correlations.thread_of("nope"), None);
        assert!(correlations.knows_thread("t-root"));
        assert!(
            !correlations.knows_thread("q1"),
            "a question asked in another thread does not name its own id"
        );
        InboundStore::new(&tmp.path, "inst")
            .upsert(
                InboundRecord {
                    thread: "t-in".into(),
                    session_thread: "t-session".into(),
                    ..inbound("peer-q", now)
                },
                now,
            )
            .unwrap();

        let reopened = Correlations::new();
        reopened
            .attach_store(PendingStore::new(&tmp.path, "inst"), now)
            .unwrap();
        assert_eq!(reopened.get("q1").unwrap().record.thread, "t-root");
        assert_eq!(reopened.thread_of("q1"), Some("t-root".to_string()));
        assert!(reopened.knows_thread("t-root"));
        let filed = InboundStore::new(&tmp.path, "inst")
            .get("peer-q")
            .unwrap()
            .unwrap();
        assert_eq!(filed.thread, "t-in");
        assert_eq!(filed.session_thread, "t-session");
    }

    #[test]
    fn evict_drops_an_answered_record_before_an_escalated_one() {
        let tmp = TempDir::new("pending-evict-escalated");
        let store = PendingStore::new(&tmp.path, "inst");
        let base = 1_000_000;
        let mut records: Vec<PendingRecord> = (1..=PENDING_MAX_ENTRIES)
            .rev()
            .map(|n| {
                record(
                    &format!("q{n}"),
                    t_epoch(base + n as u64),
                    PendingState::Open,
                )
            })
            .collect();
        records[PENDING_MAX_ENTRIES / 2] = PendingRecord {
            reply: Some(reply_to("answered")),
            ..record(
                "answered",
                t_epoch(base + (PENDING_MAX_ENTRIES / 2) as u64),
                PendingState::Answered,
            )
        };
        records.push(record("escalated", t_epoch(base), PendingState::Escalated));
        assert_eq!(records.len(), PENDING_MAX_ENTRIES + 1);
        store.file.write_all(&records).unwrap();

        assert_eq!(store.prune(t_epoch(base + 10_000)).unwrap(), 1);

        let listed = store.list(t_epoch(base + 10_000)).unwrap();
        assert_eq!(listed.len(), PENDING_MAX_ENTRIES);
        assert!(!ids(&listed).contains(&"answered"), "the answered one goes");
        assert_eq!(
            listed.last().map(|record| record.id.as_str()),
            Some("escalated"),
            "the oldest, still awaiting a reply, stays"
        );
    }

    #[test]
    fn eviction_drops_open_messages_before_open_questions() {
        let tmp = TempDir::new("pending-evict-message");
        let store = PendingStore::new(&tmp.path, "inst");
        let base = 1_000_000;
        let mut records: Vec<PendingRecord> = (1..=PENDING_MAX_ENTRIES)
            .rev()
            .map(|n| {
                record(
                    &format!("q{n}"),
                    t_epoch(base + n as u64),
                    PendingState::Open,
                )
            })
            .collect();
        records[PENDING_MAX_ENTRIES / 2] = PendingRecord {
            kind: CorrelationKind::Message,
            ..record(
                "message",
                t_epoch(base + (PENDING_MAX_ENTRIES / 2) as u64),
                PendingState::Open,
            )
        };
        records.push(record("oldest-question", t_epoch(base), PendingState::Open));
        assert_eq!(records.len(), PENDING_MAX_ENTRIES + 1);
        store.file.write_all(&records).unwrap();

        assert_eq!(store.prune(t_epoch(base + 10_000)).unwrap(), 1);

        let listed = store.list(t_epoch(base + 10_000)).unwrap();
        assert_eq!(listed.len(), PENDING_MAX_ENTRIES);
        assert!(
            !ids(&listed).contains(&"message"),
            "the open message goes, newer as it is"
        );
        assert_eq!(
            listed.last().map(|record| record.id.as_str()),
            Some("oldest-question"),
            "the oldest open question stays"
        );
    }

    /// A question's line carries no `kind`, so it reads byte for byte as before the
    /// field existed; a message's names itself, and both load back unchanged.
    #[test]
    fn only_a_message_writes_its_kind_on_the_line() {
        let question = record("q1", t_epoch(1_000), PendingState::Open);
        let line = serde_json::to_string(&question).unwrap();
        assert!(!line.contains("\"kind\""), "{line}");
        assert_eq!(
            serde_json::from_str::<PendingRecord>(&line).unwrap(),
            question
        );

        let message = PendingRecord {
            kind: CorrelationKind::Message,
            ..record("m1", t_epoch(1_000), PendingState::Open)
        };
        let line = serde_json::to_string(&message).unwrap();
        assert!(line.ends_with(r#","kind":"message"}"#), "{line}");
        assert_eq!(
            serde_json::from_str::<PendingRecord>(&line).unwrap(),
            message
        );
    }

    /// A human send's line carries no `sent_by`, so a line from before the field
    /// existed loads as the human's; a model send names itself and loads back unchanged.
    #[test]
    fn only_a_model_send_writes_who_sent_it_on_the_line() {
        let human = record("q1", t_epoch(1_000), PendingState::Open);
        let fields = serde_json::to_value(&human).unwrap();
        assert!(fields.get("sent_by").is_none(), "{fields}");
        let loaded: PendingRecord = serde_json::from_value(fields).unwrap();
        assert_eq!(loaded.sent_by, SentBy::Human);

        let model = PendingRecord {
            sent_by: SentBy::Model,
            ..record("q2", t_epoch(1_000), PendingState::Open)
        };
        let mut fields = serde_json::to_value(&model).unwrap();
        assert_eq!(fields["sent_by"], serde_json::json!("model"));
        assert_eq!(
            serde_json::from_value::<PendingRecord>(fields.clone()).unwrap(),
            model
        );

        fields.as_object_mut().unwrap().remove("sent_by");
        let without: PendingRecord = serde_json::from_value(fields).unwrap();
        assert_eq!(without.sent_by, SentBy::Human);
    }

    /// A version-1 file (no `thread`) is refused whole with the `schema::version_refusal`
    /// wording naming both versions and "no migration", never read as a store with zero
    /// records, never migrated in place.
    #[test]
    fn a_version_one_pending_or_inbound_file_from_the_previous_build_is_refused_not_migrated() {
        assert_eq!(PENDING_RECORD_VERSION, 2);
        assert_eq!(INBOUND_RECORD_VERSION, 2);
        let tmp = TempDir::new("pending-v1-previous-build");
        let now = t_epoch(1_000);

        let mut v1_pending = serde_json::to_value(record("q1", now, PendingState::Open)).unwrap();
        v1_pending["version"] = serde_json::json!(1);
        v1_pending.as_object_mut().unwrap().remove("thread");
        let pending = PendingStore::new(&tmp.path, "inst");
        fs::create_dir_all(pending.path().parent().unwrap()).unwrap();
        fs::write(pending.path(), format!("{v1_pending}\n")).unwrap();

        let mut v1_inbound = serde_json::to_value(inbound("peer-q", now)).unwrap();
        v1_inbound["version"] = serde_json::json!(1);
        for placeholder in ["thread", "kind", "paths", "reason"] {
            v1_inbound.as_object_mut().unwrap().remove(placeholder);
        }
        let inbound_store = InboundStore::new(&tmp.path, "inst");
        fs::create_dir_all(inbound_store.path().parent().unwrap()).unwrap();
        fs::write(inbound_store.path(), format!("{v1_inbound}\n")).unwrap();
        let before = fs::read(inbound_store.path()).unwrap();

        let err = pending.list(now).unwrap_err().to_string();
        assert!(err.contains("line 1"), "{err}");
        assert!(
            err.contains("is version 1 but this Coyote writes version 2"),
            "{err}"
        );
        assert!(
            err.contains("no migration exists for versions before 2"),
            "{err}"
        );
        assert!(!err.contains("upgrade Coyote"), "{err}");

        let err = inbound_store.list(now).unwrap_err().to_string();
        assert!(err.contains("line 1"), "{err}");
        assert!(
            err.contains("is version 1 but this Coyote writes version 2"),
            "{err}"
        );
        assert!(
            err.contains("no migration exists for versions before 2"),
            "{err}"
        );
        assert!(inbound_store.get("peer-q").is_err(), "a lookup refuses too");
        assert_eq!(
            fs::read(inbound_store.path()).unwrap(),
            before,
            "refusal leaves the old file byte-for-byte as it was"
        );
        assert!(
            Correlations::new().attach_store(pending, now).is_err(),
            "attaching the refused store surfaces the refusal rather than an empty store"
        );
    }

    fn access(id: &str, received_at: SystemTime) -> InboundRecord {
        InboundRecord {
            kind: InboundKind::Access,
            question: String::new(),
            envoy_question: String::new(),
            paths: vec!["src/x.rs".to_string()],
            reason: "need it".to_string(),
            ..inbound(id, received_at)
        }
    }

    /// The data file is the temp file renamed into place, so its `0o600` under umask 0
    /// is the temp's create mode; a file left `0o644` by hand is replaced the same way.
    /// The directory and the lock file are created owner-only too, whatever the umask.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial(umask)]
    fn the_data_file_directory_and_lock_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        fn mode(path: &Path) -> u32 {
            fs::metadata(path).unwrap().permissions().mode() & 0o777
        }
        fn check(path: &Path, write: &dyn Fn()) {
            let dir = path.parent().unwrap();
            assert!(!dir.exists(), "{}", dir.display());
            write();
            assert_eq!(mode(path), 0o600, "{}", path.display());
            assert_eq!(mode(dir), 0o700, "{}", dir.display());
            let lock_path = path.with_added_extension("lock");
            assert_eq!(mode(&lock_path), 0o600, "{}", lock_path.display());
            fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
            write();
            assert_eq!(mode(path), 0o600, "{} after a rewrite", path.display());
            let temps: Vec<PathBuf> = fs::read_dir(dir)
                .unwrap()
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.to_string_lossy().ends_with(".tmp"))
                .collect();
            assert!(temps.is_empty(), "{temps:?}");
        }
        let _umask = crate::testing::UmaskGuard::zero();
        let now = SystemTime::now();
        let pending_tmp = TempDir::new("pending-modes");
        let pending = PendingStore::new(&pending_tmp.path, "inst");
        check(pending.path(), &|| {
            pending
                .upsert(record("q1", now, PendingState::Open), now)
                .unwrap();
        });
        let inbound_tmp = TempDir::new("inbound-modes");
        let inbound_store = InboundStore::new(&inbound_tmp.path, "inst");
        check(inbound_store.path(), &|| {
            inbound_store.upsert(inbound("p1", now), now).unwrap();
        });
    }

    /// A write waits on the file lock for as long as another process holds it, well
    /// past the bounded wait other stores give up after, and lands once it is let go.
    #[test]
    fn a_store_write_waits_on_the_file_lock_without_a_bound() {
        let tmp = TempDir::new("pending-unbounded-lock-wait");
        let now = SystemTime::now();
        let pending = Arc::new(PendingStore::new(&tmp.path, "inst"));
        let inbound_store = Arc::new(InboundStore::new(&tmp.path, "inst"));
        let held = [
            lock_waits::hold_file_lock(pending.path()),
            lock_waits::hold_file_lock(inbound_store.path()),
        ];
        let writers = [
            std::thread::spawn({
                let pending = Arc::clone(&pending);
                move || pending.upsert(record("q1", now, PendingState::Open), now)
            }),
            std::thread::spawn({
                let inbound_store = Arc::clone(&inbound_store);
                move || inbound_store.upsert(inbound("p1", now), now).map(|_| ())
            }),
        ];

        std::thread::sleep(lock_waits::WELL_PAST_ANY_BOUNDED_WAIT);
        let waiting: Vec<bool> = writers.iter().map(|writer| !writer.is_finished()).collect();
        drop(held);
        let results: Vec<String> = writers
            .into_iter()
            .map(|writer| {
                format!(
                    "{:?}",
                    writer.join().unwrap().map_err(|err| err.to_string())
                )
            })
            .collect();

        assert_eq!(waiting, [true, true], "{results:?}");
        assert_eq!(results, ["Ok(())", "Ok(())"]);
        assert_eq!(ids(&pending.list(now).unwrap()), ["q1"]);
        assert_eq!(inbound_ids(&inbound_store.list(now).unwrap()), ["p1"]);
    }

    /// Every call on a store with no file answers as an empty store, and none of them,
    /// nor a pending record refused before it is stored, creates the directory.
    #[test]
    fn a_missing_store_reads_as_empty_and_creates_nothing() {
        let tmp = TempDir::new("pending-missing");
        let now = t_epoch(1_000);
        let pending = PendingStore::new(&tmp.path, "inst");
        assert!(pending.list(now).unwrap().is_empty());
        assert!(!pending.remove("q1").unwrap());
        assert_eq!(pending.prune(now).unwrap(), 0);
        assert!(pending.load_pending(now).unwrap().is_empty());
        let invalid = PendingRecord {
            id: String::new(),
            ..record("q1", now, PendingState::Open)
        };
        assert!(pending.upsert(invalid, now).is_err());
        let inbound_store = InboundStore::new(&tmp.path, "inst");
        assert!(inbound_store.list(now).unwrap().is_empty());
        assert_eq!(inbound_store.get("p1").unwrap(), None);
        assert!(!inbound_store.remove("p1").unwrap());
        assert!(inbound_store.prune_expired(now).unwrap().is_empty());
        let other = InboundStore::new(&tmp.path, "other");
        assert_eq!(
            inbound_store.adopt_from(&other, now).unwrap(),
            Adopted::default()
        );

        assert!(!mesh_cache_dir(&tmp.path).exists());
    }

    #[test]
    fn a_store_path_that_cannot_be_read_names_the_store_and_the_path() {
        let tmp = TempDir::new("pending-unreadable");
        let now = t_epoch(1_000);
        let pending = PendingStore::new(&tmp.path, "inst");
        let inbound_store = InboundStore::new(&tmp.path, "inst");
        fs::create_dir_all(pending.path()).unwrap();
        fs::create_dir_all(inbound_store.path()).unwrap();

        assert_eq!(
            pending.list(now).unwrap_err().to_string(),
            format!(
                "Failed to read mesh pending store '{}'",
                pending.path().display()
            )
        );
        assert_eq!(
            pending.load_pending(now).unwrap_err().to_string(),
            format!(
                "Failed to read mesh pending store '{}'",
                pending.path().display()
            )
        );
        assert_eq!(
            inbound_store.get("p1").unwrap_err().to_string(),
            format!(
                "Failed to read mesh inbound store '{}'",
                inbound_store.path().display()
            )
        );
        assert_eq!(
            inbound_store
                .upsert(inbound("p1", now), now)
                .unwrap_err()
                .to_string(),
            format!(
                "Failed to read mesh inbound store '{}'",
                inbound_store.path().display()
            )
        );
    }

    /// The fourth line of a file whose first is a good record and whose second and
    /// third are blank and whitespace-only, so the line count includes the skipped ones.
    fn after_blank_lines(good: &str, bad: &str) -> String {
        format!("{good}\n\n  \t \n{bad}\n")
    }

    /// Each kind of bad line refuses the whole pending file with its own text, through
    /// every read; a mutation through it is refused with the file untouched, except
    /// that a record `upsert` itself refuses is refused before the file is read.
    #[test]
    fn each_bad_pending_line_refuses_the_whole_file_with_its_own_text() {
        let now = t_epoch(1_000);
        let good = serde_json::to_string(&record("q1", now, PendingState::Open)).unwrap();
        let mut unversioned = serde_json::to_value(record("q2", now, PendingState::Open)).unwrap();
        unversioned.as_object_mut().unwrap().remove("version");
        let with_version = |version: u64| {
            let mut line = serde_json::to_value(record("q2", now, PendingState::Open)).unwrap();
            line["version"] = serde_json::json!(version);
            line.to_string()
        };
        let mut unknown = serde_json::to_value(record("q2", now, PendingState::Open)).unwrap();
        unknown["added_later"] = serde_json::json!(1);
        let bad_stamp = serde_json::to_string(&PendingRecord {
            sent_at: "yesterday".into(),
            ..record("q2", now, PendingState::Open)
        })
        .unwrap();
        let cases = [
            (
                "unversioned",
                unversioned.to_string(),
                "has no readable `version` field, so its shape is unknown; this Coyote writes version 2. It is cache: move the file aside to start fresh.",
            ),
            (
                "not json",
                "{not json".to_string(),
                "has no readable `version` field, so its shape is unknown; this Coyote writes version 2. It is cache: move the file aside to start fresh.",
            ),
            (
                "newer",
                with_version(3),
                "is version 3 but this Coyote writes version 2. A newer Coyote wrote it: upgrade Coyote to read it. It is cache: move the file aside to start fresh.",
            ),
            (
                "older",
                with_version(1),
                "is version 1 but this Coyote writes version 2. It predates this layout and no migration exists for versions before 2. It is cache: move the file aside to start fresh.",
            ),
            (
                "malformed",
                r#"{"version":2,"id":7}"#.to_string(),
                "is not a pending question. It is cache: move the file aside to start fresh.",
            ),
            (
                "unknown field",
                unknown.to_string(),
                "is not a pending question. It is cache: move the file aside to start fresh.",
            ),
            (
                "bad stamp",
                bad_stamp,
                "has a `sent_at` that is not an RFC 3339 timestamp. It is cache: move the file aside to start fresh.",
            ),
        ];
        for (what, bad, refusal) in cases {
            let tmp = TempDir::new("pending-bad-line");
            let store = PendingStore::new(&tmp.path, "inst");
            fs::create_dir_all(store.path().parent().unwrap()).unwrap();
            let text = after_blank_lines(&good, &bad);
            fs::write(store.path(), &text).unwrap();
            let expected = format!(
                "Mesh pending store '{}' line 4 {refusal}",
                store.path().display()
            );
            let invalid = PendingRecord {
                version: 3,
                ..record("q3", now, PendingState::Open)
            };

            assert_eq!(store.list(now).unwrap_err().to_string(), expected, "{what}");
            assert_eq!(
                store.load_pending(now).unwrap_err().to_string(),
                expected,
                "{what}"
            );
            assert_eq!(
                store.prune(now).unwrap_err().to_string(),
                expected,
                "{what}"
            );
            assert_eq!(
                store.remove("q1").unwrap_err().to_string(),
                expected,
                "{what}"
            );
            assert_eq!(
                store
                    .upsert(record("q3", now, PendingState::Open), now)
                    .unwrap_err()
                    .to_string(),
                expected,
                "{what}"
            );
            assert_eq!(
                store.upsert(invalid, now).unwrap_err().to_string(),
                "A pending question is version 3 but this Coyote writes version 2; refusing to store it.",
                "{what}: the record is refused before the file is read"
            );
            assert_eq!(fs::read_to_string(store.path()).unwrap(), text, "{what}");
        }
    }

    /// The inbound mirror of the pending case, with one difference: a record `upsert`
    /// refuses is judged only after the file is read, so the read's refusal wins.
    #[test]
    fn each_bad_inbound_line_refuses_the_whole_file_with_its_own_text() {
        let now = t_epoch(1_000);
        let good = serde_json::to_string(&inbound("p1", now)).unwrap();
        let mut unversioned = serde_json::to_value(inbound("p2", now)).unwrap();
        unversioned.as_object_mut().unwrap().remove("version");
        let with_version = |version: u64| {
            let mut line = serde_json::to_value(inbound("p2", now)).unwrap();
            line["version"] = serde_json::json!(version);
            line.to_string()
        };
        let mut unknown = serde_json::to_value(inbound("p2", now)).unwrap();
        unknown["added_later"] = serde_json::json!(1);
        let bad_stamp = serde_json::to_string(&InboundRecord {
            received_at: "yesterday".into(),
            ..inbound("p2", now)
        })
        .unwrap();
        let cases = [
            (
                "unversioned",
                unversioned.to_string(),
                "has no readable `version` field, so its shape is unknown; this Coyote writes version 2. It is cache: move the file aside to start fresh.",
            ),
            (
                "newer",
                with_version(3),
                "is version 3 but this Coyote writes version 2. A newer Coyote wrote it: upgrade Coyote to read it. It is cache: move the file aside to start fresh.",
            ),
            (
                "older",
                with_version(1),
                "is version 1 but this Coyote writes version 2. It predates this layout and no migration exists for versions before 2. It is cache: move the file aside to start fresh.",
            ),
            (
                "malformed",
                r#"{"version":2,"id":7}"#.to_string(),
                "is not a inbound question. It is cache: move the file aside to start fresh.",
            ),
            (
                "unknown field",
                unknown.to_string(),
                "is not a inbound question. It is cache: move the file aside to start fresh.",
            ),
            (
                "bad stamp",
                bad_stamp,
                "has a `received_at` that is not an RFC 3339 timestamp. It is cache: move the file aside to start fresh.",
            ),
        ];
        for (what, bad, refusal) in cases {
            let tmp = TempDir::new("inbound-bad-line");
            let store = InboundStore::new(&tmp.path, "inst");
            fs::create_dir_all(store.path().parent().unwrap()).unwrap();
            let text = after_blank_lines(&good, &bad);
            fs::write(store.path(), &text).unwrap();
            let expected = format!(
                "Mesh inbound store '{}' line 4 {refusal}",
                store.path().display()
            );
            let invalid = InboundRecord {
                version: 3,
                ..inbound("p3", now)
            };
            let other_tmp = TempDir::new("inbound-bad-line-other");
            let other = InboundStore::new(&other_tmp.path, "other");
            other.upsert(inbound("p4", now), now).unwrap();

            assert_eq!(store.list(now).unwrap_err().to_string(), expected, "{what}");
            assert_eq!(store.get("p1").unwrap_err().to_string(), expected, "{what}");
            assert_eq!(
                store.prune_expired(now).unwrap_err().to_string(),
                expected,
                "{what}"
            );
            assert_eq!(
                store.remove("p1").unwrap_err().to_string(),
                expected,
                "{what}"
            );
            assert_eq!(
                store.adopt_from(&other, now).unwrap_err().to_string(),
                expected,
                "{what}"
            );
            assert_eq!(
                store
                    .upsert(inbound("p3", now), now)
                    .unwrap_err()
                    .to_string(),
                expected,
                "{what}"
            );
            assert_eq!(
                store.upsert(invalid, now).unwrap_err().to_string(),
                expected,
                "{what}: the file is read before the record is judged"
            );
            assert_eq!(fs::read_to_string(store.path()).unwrap(), text, "{what}");
        }
    }

    #[test]
    fn blank_and_whitespace_only_lines_between_records_are_skipped() {
        let tmp = TempDir::new("pending-blank-lines");
        let now = t_epoch(1_000);
        let pending = PendingStore::new(&tmp.path, "inst");
        let inbound_store = InboundStore::new(&tmp.path, "inst");
        let q1 = record("q1", now, PendingState::Open);
        let q2 = record("q2", now, PendingState::Open);
        let p1 = inbound("p1", now);
        let p2 = inbound("p2", now);
        fs::create_dir_all(pending.path().parent().unwrap()).unwrap();
        fs::write(
            pending.path(),
            format!(
                "\n{}\n   \n\t\n{}\n\n",
                serde_json::to_string(&q1).unwrap(),
                serde_json::to_string(&q2).unwrap()
            ),
        )
        .unwrap();
        fs::write(
            inbound_store.path(),
            format!(
                " \n{}\n\n{}",
                serde_json::to_string(&p1).unwrap(),
                serde_json::to_string(&p2).unwrap()
            ),
        )
        .unwrap();

        assert_eq!(pending.list(now).unwrap(), [q1, q2]);
        assert_eq!(inbound_store.list(now).unwrap(), [p1, p2]);
    }

    #[test]
    fn pending_upsert_refuses_each_bad_field_with_its_own_text_before_taking_the_lock() {
        let tmp = TempDir::new("pending-validate-text");
        let store = PendingStore::new(&tmp.path, "inst");
        let now = t_epoch(1_000);
        let base = record("q1", now, PendingState::Open);
        let cases = [
            (
                PendingRecord {
                    version: 3,
                    ..base.clone()
                },
                "A pending question is version 3 but this Coyote writes version 2; refusing to store it.",
            ),
            (
                PendingRecord {
                    id: String::new(),
                    ..base.clone()
                },
                "A pending question's id is empty or longer than 64 characters; refusing to store it.",
            ),
            (
                PendingRecord {
                    id: "i".repeat(65),
                    ..base.clone()
                },
                "A pending question's id is empty or longer than 64 characters; refusing to store it.",
            ),
            (
                PendingRecord {
                    sent_at: "yesterday".into(),
                    ..base.clone()
                },
                "A pending question's `sent_at` is not an RFC 3339 timestamp; refusing to store it.",
            ),
            (
                PendingRecord {
                    timeout_at: "tomorrow".into(),
                    ..base.clone()
                },
                "A pending question's `timeout_at` is not an RFC 3339 timestamp; refusing to store it.",
            ),
            (
                PendingRecord {
                    peer_destination: "AB".repeat(16),
                    ..base.clone()
                },
                "A pending question's peer_destination is not 32 lowercase hex characters; refusing to store it.",
            ),
            (
                PendingRecord {
                    peer_identity: "cd".repeat(15),
                    ..base.clone()
                },
                "A pending question's peer_identity is not 32 lowercase hex characters; refusing to store it.",
            ),
            (
                PendingRecord {
                    question: "q".repeat(281),
                    ..base.clone()
                },
                "A pending question is longer than 280 characters; refusing to store it.",
            ),
        ];
        for (broken, refusal) in cases {
            assert_eq!(store.upsert(broken, now).unwrap_err().to_string(), refusal);
        }
        assert!(
            !mesh_cache_dir(&tmp.path).exists(),
            "a refused record takes no lock, so nothing is created"
        );
    }

    #[test]
    fn inbound_upsert_refuses_each_bad_field_with_its_own_text_under_the_lock() {
        let tmp = TempDir::new("inbound-validate-text");
        let store = InboundStore::new(&tmp.path, "inst");
        let now = t_epoch(1_000);
        let question = inbound("p1", now);
        let request = access("a1", now);
        let cases = [
            (
                InboundRecord {
                    version: 3,
                    ..question.clone()
                },
                "An inbound question is version 3 but this Coyote writes version 2; refusing to store it.",
            ),
            (
                InboundRecord {
                    id: String::new(),
                    ..question.clone()
                },
                "An inbound question's id is empty or longer than 64 characters; refusing to store it.",
            ),
            (
                InboundRecord {
                    id: "i".repeat(65),
                    ..question.clone()
                },
                "An inbound question's id is empty or longer than 64 characters; refusing to store it.",
            ),
            (
                InboundRecord {
                    received_at: "yesterday".into(),
                    ..question.clone()
                },
                "An inbound question's `received_at` is not an RFC 3339 timestamp; refusing to store it.",
            ),
            (
                InboundRecord {
                    peer_destination: "AB".repeat(16),
                    ..question.clone()
                },
                "An inbound question's peer_destination is not 32 lowercase hex characters; refusing to store it.",
            ),
            (
                InboundRecord {
                    peer_identity: "cd".repeat(15),
                    ..question.clone()
                },
                "An inbound question's peer_identity is not 32 lowercase hex characters; refusing to store it.",
            ),
            (
                InboundRecord {
                    question: "q".repeat(281),
                    ..question.clone()
                },
                "An inbound question is longer than 280 characters; refusing to store it.",
            ),
            (
                InboundRecord {
                    envoy_question: "e".repeat(1_001),
                    ..question.clone()
                },
                "An inbound question's envoy question is longer than 1000 characters; refusing to store it.",
            ),
            (
                InboundRecord {
                    paths: vec!["src/x.rs".to_string()],
                    ..question.clone()
                },
                "An inbound question carries paths or a reason, which only an access request may; refusing to store it.",
            ),
            (
                InboundRecord {
                    reason: "why".to_string(),
                    ..question.clone()
                },
                "An inbound question carries paths or a reason, which only an access request may; refusing to store it.",
            ),
            (
                InboundRecord {
                    question: "may I?".to_string(),
                    ..request.clone()
                },
                "An inbound access request carries a question, which only a question may; refusing to store it.",
            ),
            (
                InboundRecord {
                    envoy_question: "should we?".to_string(),
                    ..request.clone()
                },
                "An inbound access request carries a question, which only a question may; refusing to store it.",
            ),
            (
                InboundRecord {
                    paths: Vec::new(),
                    ..request.clone()
                },
                "An inbound access request names between 1 and 16 paths, not 0; refusing to store it.",
            ),
            (
                InboundRecord {
                    paths: (0..17).map(|n| format!("p{n}.rs")).collect(),
                    ..request.clone()
                },
                "An inbound access request names between 1 and 16 paths, not 17; refusing to store it.",
            ),
            (
                InboundRecord {
                    paths: vec!["src/x.rs".to_string(), "../y.rs".to_string()],
                    ..request.clone()
                },
                "Requested path 2 of 2 is not a wire path",
            ),
            (
                InboundRecord {
                    reason: "r".repeat(501),
                    ..request.clone()
                },
                "An inbound access request's reason is longer than 500 characters; refusing to store it.",
            ),
        ];
        for (broken, refusal) in cases {
            assert_eq!(store.upsert(broken, now).unwrap_err().to_string(), refusal);
        }
        assert!(!store.path().exists(), "nothing is written");
        assert!(
            store.path().with_added_extension("lock").exists(),
            "the record is judged under the lock"
        );
    }

    fn golden_pending_records() -> [PendingRecord; 3] {
        [
            record("q1", t_epoch(1_000), PendingState::Open),
            PendingRecord {
                kind: CorrelationKind::Message,
                ..record("m2", t_epoch(2_000), PendingState::Open)
            },
            PendingRecord {
                reply: Some(reply_to("q3")),
                ..record("q3", t_epoch(3_000), PendingState::Answered)
            },
        ]
    }

    const GOLDEN_PENDING: &str = concat!(
        r#"{"version":2,"id":"q3","peer_destination":"abababababababababababababababab","peer_identity":"cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd","thread":"q3","question":"question q3","sent_at":"1970-01-01T00:50:00Z","timeout_at":"1970-01-01T00:50:30Z","state":"answered","reply":{"source_identity":"cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd","source_destination":"abababababababababababababababab","destination":"01010101010101010101010101010101","title":null,"content":"answer to q3","fields":null,"timestamp":1700000000.0,"message_id":"reply-q3","in_reply_to":"q3","kind":"reply","via":"direct","thread":null,"parts":[],"dropped_parts":0}}"#,
        "\n",
        r#"{"version":2,"id":"m2","peer_destination":"abababababababababababababababab","peer_identity":"cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd","thread":"m2","question":"question m2","sent_at":"1970-01-01T00:33:20Z","timeout_at":"1970-01-01T00:33:50Z","state":"open","kind":"message"}"#,
        "\n",
        r#"{"version":2,"id":"q1","peer_destination":"abababababababababababababababab","peer_identity":"cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd","thread":"q1","question":"question q1","sent_at":"1970-01-01T00:16:40Z","timeout_at":"1970-01-01T00:17:10Z","state":"open"}"#,
        "\n",
    );

    fn golden_inbound_records() -> [InboundRecord; 2] {
        [
            inbound("p1", t_epoch(1_000)),
            InboundRecord {
                paths: vec!["src/x.rs".to_string(), "docs/y.md".to_string()],
                session_thread: "envoy-session-1".to_string(),
                ..access("a2", t_epoch(2_000))
            },
        ]
    }

    const GOLDEN_INBOUND: &str = concat!(
        r#"{"version":2,"id":"a2","peer_destination":"abababababababababababababababab","peer_identity":"cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd","thread":"a2","question":"","envoy_question":"","received_at":"1970-01-01T00:33:20Z","kind":"access","paths":["src/x.rs","docs/y.md"],"reason":"need it","session_thread":"envoy-session-1"}"#,
        "\n",
        r#"{"version":2,"id":"p1","peer_destination":"abababababababababababababababab","peer_identity":"cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd","thread":"p1","question":"question p1","envoy_question":"proposal p1","received_at":"1970-01-01T00:16:40Z","kind":"question","paths":[],"reason":""}"#,
        "\n",
    );

    /// The bytes on disk, field order and trailing newline included, newest first.
    #[test]
    fn the_pending_store_writes_these_exact_bytes() {
        let tmp = TempDir::new("pending-golden");
        let store = PendingStore::new(&tmp.path, "inst");
        for record in golden_pending_records() {
            store.upsert(record, t_epoch(3_000)).unwrap();
        }
        assert_eq!(fs::read_to_string(store.path()).unwrap(), GOLDEN_PENDING);
    }

    #[test]
    fn the_inbound_store_writes_these_exact_bytes() {
        let tmp = TempDir::new("inbound-golden");
        let store = InboundStore::new(&tmp.path, "inst");
        for record in golden_inbound_records() {
            store.upsert(record, t_epoch(3_000)).unwrap();
        }
        assert_eq!(fs::read_to_string(store.path()).unwrap(), GOLDEN_INBOUND);
    }

    /// Hand-written version-2 lines load back as the records they spell.
    #[test]
    fn hand_written_version_2_lines_load_back() {
        let tmp = TempDir::new("pending-golden-load");
        let now = t_epoch(3_000);
        let pending = PendingStore::new(&tmp.path, "inst");
        let inbound_store = InboundStore::new(&tmp.path, "inst");
        fs::create_dir_all(pending.path().parent().unwrap()).unwrap();
        fs::write(pending.path(), GOLDEN_PENDING).unwrap();
        fs::write(inbound_store.path(), GOLDEN_INBOUND).unwrap();

        let mut pending_records = golden_pending_records().to_vec();
        pending_records.reverse();
        let mut inbound_records = golden_inbound_records().to_vec();
        inbound_records.reverse();
        assert_eq!(pending.list(now).unwrap(), pending_records);
        assert_eq!(inbound_store.list(now).unwrap(), inbound_records);
    }

    /// A file read and written straight back is byte-identical, a stamp with an offset
    /// and a fraction included.
    #[test]
    fn hand_written_version_2_lines_write_back_byte_for_byte() {
        let tmp = TempDir::new("pending-golden-rewrite");
        let pending = PendingStore::new(&tmp.path, "inst");
        let inbound_store = InboundStore::new(&tmp.path, "inst");
        fs::create_dir_all(pending.path().parent().unwrap()).unwrap();
        let offset = "1970-01-01T05:16:40.5+05:00";
        let pending_text = GOLDEN_PENDING.replace("1970-01-01T00:16:40Z", offset);
        let inbound_text = GOLDEN_INBOUND.replace("1970-01-01T00:16:40Z", offset);
        for (golden, text) in [
            (GOLDEN_PENDING, &pending_text),
            (GOLDEN_INBOUND, &inbound_text),
        ] {
            assert_ne!(golden, text.as_str(), "the offset stamp is in the file");
        }

        for text in [GOLDEN_PENDING, &pending_text] {
            fs::write(pending.path(), text).unwrap();
            let records = pending.file.list().unwrap();
            pending.file.write_all(&records).unwrap();
            assert_eq!(fs::read_to_string(pending.path()).unwrap(), text);
        }
        for text in [GOLDEN_INBOUND, &inbound_text] {
            fs::write(inbound_store.path(), text).unwrap();
            let records = inbound_store.file.list().unwrap();
            inbound_store.file.write_all(&records).unwrap();
            assert_eq!(fs::read_to_string(inbound_store.path()).unwrap(), text);
        }
    }

    /// A new id goes to the head of the file and a known one is replaced where it stands.
    #[test]
    fn a_new_record_goes_first_and_a_known_one_keeps_its_place() {
        let tmp = TempDir::new("pending-order");
        let now = t_epoch(1_000);
        let pending = PendingStore::new(&tmp.path, "inst");
        let inbound_store = InboundStore::new(&tmp.path, "inst");
        for id in ["a", "b", "c"] {
            pending
                .upsert(record(id, now, PendingState::Open), now)
                .unwrap();
            inbound_store.upsert(inbound(id, now), now).unwrap();
        }
        assert_eq!(ids(&pending.list(now).unwrap()), ["c", "b", "a"]);
        assert_eq!(
            inbound_ids(&inbound_store.list(now).unwrap()),
            ["c", "b", "a"]
        );

        pending
            .upsert(
                PendingRecord {
                    question: "again".to_string(),
                    ..record("b", now, PendingState::Open)
                },
                now,
            )
            .unwrap();
        inbound_store
            .upsert(
                InboundRecord {
                    envoy_question: "again".to_string(),
                    ..inbound("b", now)
                },
                now,
            )
            .unwrap();

        let listed = pending.list(now).unwrap();
        assert_eq!(ids(&listed), ["c", "b", "a"]);
        assert_eq!(listed[1].question, "again");
        let listed = inbound_store.list(now).unwrap();
        assert_eq!(inbound_ids(&listed), ["c", "b", "a"]);
        assert_eq!(listed[1].envoy_question, "again");
    }

    /// The merged file is ordered by `received_at`, newest first; between two rows
    /// received at the same second, the one already in this store stays first.
    #[test]
    fn adopt_from_orders_the_merged_file_by_received_at_newest_first() {
        let tmp = TempDir::new("inbound-adopt-order");
        let now = t_epoch(10_000);
        let target = InboundStore::new(&tmp.path, "target");
        for (id, at) in [("t2", 2_000), ("t3", 3_000), ("t4", 4_000)] {
            target.upsert(inbound(id, t_epoch(at)), now).unwrap();
        }
        let source = InboundStore::new(&tmp.path, "source");
        for (id, at) in [("s1", 1_000), ("s3", 3_000), ("s5", 5_000)] {
            source.upsert(inbound(id, t_epoch(at)), now).unwrap();
        }

        assert_eq!(target.adopt_from(&source, now).unwrap().count, 3);

        assert_eq!(
            inbound_ids(&target.list(now).unwrap()),
            ["s5", "t4", "t3", "s3", "t2", "s1"]
        );
    }

    /// The merge orders by the `received_at` text, not the time it names; across
    /// offsets the two disagree.
    #[test]
    fn adopt_from_orders_offset_stamps_by_their_text() {
        let tmp = TempDir::new("inbound-adopt-offset-order");
        let now = Rfc3339::from("2026-01-01T07:00:00Z").time().unwrap();
        let target = InboundStore::new(&tmp.path, "target");
        let later_in_time = InboundRecord {
            received_at: "2026-01-01T06:00:00Z".into(),
            ..inbound("t-utc", now)
        };
        target.upsert(later_in_time, now).unwrap();
        let source = InboundStore::new(&tmp.path, "source");
        let later_in_text = InboundRecord {
            received_at: "2026-01-01T10:00:00+05:00".into(),
            ..inbound("s-offset", now)
        };
        source.upsert(later_in_text, now).unwrap();

        assert_eq!(target.adopt_from(&source, now).unwrap().count, 1);

        assert_eq!(
            inbound_ids(&target.list(now).unwrap()),
            ["s-offset", "t-utc"]
        );
    }
}
