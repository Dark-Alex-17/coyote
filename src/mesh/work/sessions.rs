//! The work sessions index: one record per (sender identity, sending destination,
//! thread, isolation kind), so a task on a thread it has worked before resumes the box or
//! state that thread already has.

use crate::mesh::format::{parse_rfc3339, rfc3339_utc};
use crate::mesh::mesh_cache_dir;
use crate::mesh::schema::Remedy;
use crate::mesh::trust::parse_hash;
use crate::mesh::work::constants::WORK_SESSION_MAX_PER_IDENTITY;
use crate::mesh::work::fields::SessionFlag;
use crate::mesh::work::isolation::{Isolation, IsolationKind, WorkSessionKey, WorkerBoxName};
use crate::mesh::work::store::{VersionedDoc, WORK_STORE_VERSION};

use anyhow::{Result, anyhow, bail};
use rns_transport::hash::AddressHash;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const NOUN: &str = "work sessions index";

/// A stamp from a clock that ran ahead must not pin a session forever.
const LAST_USED_FUTURE_SKEW: Duration = Duration::from_secs(300);

/// The index has no bound on identities, so this is a ceiling on a runaway or hostile
/// file rather than a fit: at a few hundred bytes a record it holds tens of thousands of
/// sessions.
pub(crate) const WORK_SESSIONS_MAX_BYTES: u64 = 16 * 1024 * 1024;

const SESSIONS_DOC: VersionedDoc<WorkSessionsFile> =
    VersionedDoc::new(NOUN, NOUN, Remedy::Cache, WORK_SESSIONS_MAX_BYTES);

#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkSessionsFile {
    pub sessions: Vec<WorkSessionRecord>,
    /// Sessions that went and whose box or state dir is not removed yet; the scheduler
    /// removes them and only then drops them from here.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removing: Vec<WorkSessionRecord>,
}

/// One session as the file holds it. `key` and `box_name` are derived from the other
/// fields and are written out so a person reading the file can match a box to its
/// session; a record whose stored names disagree with the derivation is refused.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkSessionRecord {
    pub key: String,
    pub identity: String,
    pub destination: String,
    pub thread: String,
    pub isolation: RecordedIsolation,
    pub box_name: String,
    pub created_at: String,
    pub last_used_at: String,
}

/// The isolation a session was first used under, as the file spells it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum RecordedIsolation {
    Box,
    Local,
}

impl From<IsolationKind> for RecordedIsolation {
    fn from(kind: IsolationKind) -> Self {
        match kind {
            IsolationKind::Box => Self::Box,
            IsolationKind::Local => Self::Local,
        }
    }
}

impl From<RecordedIsolation> for IsolationKind {
    fn from(recorded: RecordedIsolation) -> Self {
        match recorded {
            RecordedIsolation::Box => Self::Box,
            RecordedIsolation::Local => Self::Local,
        }
    }
}

/// A session that went, waiting for its box or state dir to be removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Evicted {
    pub box_name: WorkerBoxName,
    pub isolation: IsolationKind,
    pub key: WorkSessionKey,
}

impl Evicted {
    pub(crate) fn isolation_in(&self, cache_dir: &Path) -> Isolation {
        self.key.isolation(self.isolation, cache_dir)
    }
}

/// The session a task runs in and whether it was resumed for the `accepted` reply.
#[derive(Debug)]
pub(crate) struct OpenedSession {
    pub key: WorkSessionKey,
    pub flag: SessionFlag,
}

#[derive(Debug)]
struct Session {
    key: WorkSessionKey,
    identity: AddressHash,
    destination: AddressHash,
    thread: String,
    isolation: IsolationKind,
    created_at: String,
    last_used_at: String,
}

impl Session {
    fn last_used(&self) -> Option<SystemTime> {
        parse_rfc3339(&self.last_used_at)
    }

    fn evicted(&self) -> Evicted {
        Evicted {
            box_name: self.key.box_name(),
            isolation: self.isolation,
            key: self.key.clone(),
        }
    }

    fn record(&self) -> WorkSessionRecord {
        WorkSessionRecord {
            key: self.key.as_str().to_string(),
            identity: self.identity.to_hex_string(),
            destination: self.destination.to_hex_string(),
            thread: self.thread.clone(),
            isolation: self.isolation.into(),
            box_name: self.key.box_name().as_str().to_string(),
            created_at: self.created_at.clone(),
            last_used_at: self.last_used_at.clone(),
        }
    }
}

/// The index loaded into memory. Changes reach the file only through `save`; the worker
/// is the one writer, and its intake and scheduler share a lock held from the load to
/// the save.
#[derive(Debug)]
pub(crate) struct WorkSessions {
    path: PathBuf,
    ttl: Duration,
    sessions: Vec<Session>,
    removing: Vec<Session>,
}

pub(crate) fn work_sessions_path(cache_dir: &Path) -> PathBuf {
    mesh_cache_dir(cache_dir).join("work").join("sessions.json")
}

impl WorkSessions {
    /// The index under `cache_dir`, empty when no file is there. A file that cannot be
    /// trusted is an error, never an empty index, so a later save cannot overwrite it.
    pub(crate) fn load(cache_dir: &Path, ttl: Duration) -> Result<Self> {
        let path = work_sessions_path(cache_dir);
        let file = SESSIONS_DOC.load_fail_closed(&path)?.unwrap_or_default();
        Ok(Self {
            sessions: sessions_from(file.sessions).map_err(|cause| refusal(&path, &cause))?,
            removing: sessions_from(file.removing).map_err(|cause| refusal(&path, &cause))?,
            path,
            ttl,
        })
    }

    pub(crate) fn save(&self) -> Result<()> {
        let file = WorkSessionsFile {
            sessions: self.sessions.iter().map(Session::record).collect(),
            removing: self.removing.iter().map(Session::record).collect(),
        };
        SESSIONS_DOC.save(&self.path, &file)
    }

    /// Resumes the session keyed by all four inputs, or opens a fresh one. A task whose
    /// isolation differs from the one its thread was first used under gets its own
    /// session under its own key, so box and host state are never mixed; the other
    /// session stays and resumes when the thread switches back. Opening a session past
    /// `WORK_SESSION_MAX_PER_IDENTITY` evicts the identity's least recently used one. A
    /// session pushed out waits in the pending removals, and one waiting there is not
    /// resumed: its key opens fresh.
    pub(crate) fn resume_or_fresh(
        &mut self,
        identity: &AddressHash,
        destination: &AddressHash,
        thread: &str,
        isolation: IsolationKind,
        now: SystemTime,
    ) -> OpenedSession {
        let key = WorkSessionKey::new(identity, destination, thread, isolation);
        if self.touch(&key, now) {
            return OpenedSession {
                key,
                flag: SessionFlag::Resumed,
            };
        }
        self.make_room_for(identity);
        let stamp = rfc3339_utc(now);
        self.sessions.push(Session {
            key: key.clone(),
            identity: *identity,
            destination: *destination,
            thread: thread.to_string(),
            isolation,
            created_at: stamp.clone(),
            last_used_at: stamp,
        });
        OpenedSession {
            key,
            flag: SessionFlag::Fresh,
        }
    }

    /// Stamps `key`'s session as used at `now`; false when the index holds no such session.
    pub(crate) fn touch(&mut self, key: &WorkSessionKey, now: SystemTime) -> bool {
        match self.sessions.iter_mut().find(|session| session.key == *key) {
            Some(session) => {
                session.last_used_at = rfc3339_utc(now);
                true
            }
            None => false,
        }
    }

    /// True when `key`'s session is live, as it is again after a task reopens a key whose
    /// removal is still pending.
    pub(crate) fn holds(&self, key: &WorkSessionKey) -> bool {
        self.sessions.iter().any(|session| session.key == *key)
    }

    /// Drops every session idle for the TTL or longer, or stamped later than `now` by more
    /// than `LAST_USED_FUTURE_SKEW`. A session whose `last_used_at` does not parse cannot
    /// show it is in use, so it goes too.
    pub(crate) fn evict_expired(&mut self, now: SystemTime) -> Vec<Evicted> {
        let ttl = self.ttl;
        self.evict_where(|session| {
            session
                .last_used()
                .is_none_or(|at| match now.duration_since(at) {
                    Ok(idle) => idle >= ttl,
                    Err(ahead) => ahead.duration() > LAST_USED_FUTURE_SKEW,
                })
        })
    }

    pub(crate) fn purge_identity(&mut self, identity: &AddressHash) -> Vec<Evicted> {
        self.evict_where(|session| session.identity == *identity)
    }

    /// True while `identity` has a live session or one whose removal is still pending.
    pub(crate) fn holds_identity(&self, identity: &AddressHash) -> bool {
        self.sessions
            .iter()
            .chain(&self.removing)
            .any(|session| session.identity == *identity)
    }

    /// Every identity with a live session or one whose removal is still pending.
    pub(crate) fn identities(&self) -> BTreeSet<AddressHash> {
        self.sessions
            .iter()
            .chain(&self.removing)
            .map(|session| session.identity)
            .collect()
    }

    /// Evicts `identity`'s least recently used sessions until one more fits under the bound.
    fn make_room_for(&mut self, identity: &AddressHash) {
        loop {
            let held = self
                .sessions
                .iter()
                .enumerate()
                .filter(|(_, session)| session.identity == *identity);
            if held.clone().count() < WORK_SESSION_MAX_PER_IDENTITY {
                return;
            }
            let Some((oldest, _)) = held.min_by_key(|(_, session)| session.last_used()) else {
                return;
            };
            let session = self.sessions.remove(oldest);
            self.retire(session);
        }
    }

    fn evict_where(&mut self, mut gone: impl FnMut(&Session) -> bool) -> Vec<Evicted> {
        let went: Vec<Session> = self
            .sessions
            .extract_if(.., |session| gone(session))
            .collect();
        went.into_iter()
            .map(|session| self.retire(session))
            .collect()
    }

    /// Queues `session` for removal, in place of an earlier removal of the same key that
    /// is still pending.
    fn retire(&mut self, session: Session) -> Evicted {
        let evicted = session.evicted();
        self.removing.retain(|pending| pending.key != session.key);
        self.removing.push(session);
        evicted
    }

    /// The sessions whose box or state dir is still to be removed.
    pub(crate) fn pending_removals(&self) -> Vec<Evicted> {
        self.removing.iter().map(Session::evicted).collect()
    }

    /// Drops `key` from the pending removals once its box and state dir are gone.
    pub(crate) fn removed(&mut self, key: &WorkSessionKey) {
        self.removing.retain(|pending| pending.key != *key);
    }
}

/// Each record as a session, refusing a key held twice.
fn sessions_from(records: Vec<WorkSessionRecord>) -> Result<Vec<Session>> {
    let mut seen = HashSet::new();
    let mut sessions = Vec::with_capacity(records.len());
    for record in records {
        if !seen.insert(record.key.clone()) {
            bail!("session {:?} appears more than once", record.key);
        }
        sessions.push(session_from(record)?);
    }
    Ok(sessions)
}

fn session_from(record: WorkSessionRecord) -> Result<Session> {
    let identity = parse_hash(&record.identity)
        .ok_or_else(|| anyhow!("identity {:?} is not an address hash", record.identity))?;
    let destination = parse_hash(&record.destination).ok_or_else(|| {
        anyhow!(
            "destination {:?} is not an address hash",
            record.destination
        )
    })?;
    WorkerBoxName::parse(&record.box_name)?;
    let isolation = IsolationKind::from(record.isolation);
    let key = WorkSessionKey::new(&identity, &destination, &record.thread, isolation);
    if record.key != key.as_str() || record.box_name != key.box_name().as_str() {
        bail!(
            "session {:?} with box {:?} does not match the key its identity, destination, thread and isolation give",
            record.key,
            record.box_name
        );
    }
    Ok(Session {
        key,
        identity,
        destination,
        thread: record.thread,
        isolation,
        created_at: record.created_at,
        last_used_at: record.last_used_at,
    })
}

fn refusal(path: &Path, cause: &anyhow::Error) -> anyhow::Error {
    anyhow!(
        "Mesh {NOUN} '{}' is not a version-{WORK_STORE_VERSION} {NOUN}: {cause}. {}",
        path.display(),
        Remedy::Cache.sentence()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::test_support::TempDir;
    use crate::mesh::work::constants::WORK_SESSION_TTL_SECS;
    use std::fs;

    const IDENTITY: &str = "0123456789abcdef0123456789abcdef";
    const OTHER_IDENTITY: &str = "fedcba9876543210fedcba9876543210";
    const DESTINATION: &str = "00112233445566778899aabbccddeeff";
    const TTL: Duration = Duration::from_secs(WORK_SESSION_TTL_SECS);

    fn hash(text: &str) -> AddressHash {
        parse_hash(text).unwrap()
    }

    fn at(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + secs)
    }

    fn open(
        sessions: &mut WorkSessions,
        identity: &str,
        thread: &str,
        isolation: IsolationKind,
        now: SystemTime,
    ) -> OpenedSession {
        sessions.resume_or_fresh(&hash(identity), &hash(DESTINATION), thread, isolation, now)
    }

    fn box_names(evicted: &[Evicted]) -> Vec<String> {
        evicted
            .iter()
            .map(|gone| gone.key.box_name().as_str().to_string())
            .collect()
    }

    fn empty(tag: &str) -> (TempDir, WorkSessions) {
        let tmp = TempDir::new(tag);
        let sessions = WorkSessions::load(&tmp.path, TTL).unwrap();
        (tmp, sessions)
    }

    #[test]
    fn the_same_tuple_and_isolation_resumes_one_session_across_a_save() {
        let (tmp, mut sessions) = empty("work-sessions-resume");

        let first = open(&mut sessions, IDENTITY, "t1", IsolationKind::Box, at(0));
        sessions.save().unwrap();
        let mut reloaded = WorkSessions::load(&tmp.path, TTL).unwrap();
        let second = open(&mut reloaded, IDENTITY, "t1", IsolationKind::Box, at(60));

        assert_eq!(first.flag, SessionFlag::Fresh);
        assert_eq!(second.flag, SessionFlag::Resumed);
        assert_eq!(first.key, second.key);
        assert_eq!(first.key.box_name(), second.key.box_name());
        assert!(reloaded.pending_removals().is_empty());
        assert_eq!(reloaded.sessions.len(), 1);
        assert_eq!(reloaded.sessions[0].last_used_at, rfc3339_utc(at(60)));
        assert_eq!(reloaded.sessions[0].created_at, rfc3339_utc(at(0)));
    }

    #[test]
    fn a_new_thread_is_a_fresh_session() {
        let (_tmp, mut sessions) = empty("work-sessions-new-thread");

        let first = open(&mut sessions, IDENTITY, "t1", IsolationKind::Box, at(0));
        let second = open(&mut sessions, IDENTITY, "t2", IsolationKind::Box, at(1));

        assert_eq!(second.flag, SessionFlag::Fresh);
        assert_ne!(first.key, second.key);
        assert_eq!(sessions.sessions.len(), 2);
    }

    #[test]
    fn switching_isolation_opens_a_stable_session_of_its_own_and_switching_back_resumes() {
        let (_tmp, mut sessions) = empty("work-sessions-isolation-switch");

        let boxed = open(&mut sessions, IDENTITY, "t1", IsolationKind::Box, at(0));
        let local = open(&mut sessions, IDENTITY, "t1", IsolationKind::Local, at(1));
        let local_again = open(&mut sessions, IDENTITY, "t1", IsolationKind::Local, at(2));
        let boxed_again = open(&mut sessions, IDENTITY, "t1", IsolationKind::Box, at(3));

        assert_eq!(local.flag, SessionFlag::Fresh);
        assert_ne!(local.key, boxed.key);
        assert_ne!(local.key.box_name(), boxed.key.box_name());
        assert_eq!(local_again.flag, SessionFlag::Resumed);
        assert_eq!(local_again.key, local.key);
        assert_eq!(boxed_again.flag, SessionFlag::Resumed);
        assert_eq!(boxed_again.key, boxed.key);
        assert_eq!(sessions.sessions.len(), 2);
    }

    #[test]
    fn sessions_idle_for_the_ttl_are_evicted_with_their_box_names() {
        let (_tmp, mut sessions) = empty("work-sessions-ttl");
        let idle = open(&mut sessions, IDENTITY, "idle", IsolationKind::Box, at(0));
        let busy = open(&mut sessions, IDENTITY, "busy", IsolationKind::Box, at(10));
        let ttl = TTL.as_secs();

        assert!(sessions.evict_expired(at(ttl - 1)).is_empty());
        let evicted = sessions.evict_expired(at(ttl));

        assert_eq!(box_names(&evicted), [idle.key.box_name().as_str()]);
        assert_eq!(sessions.sessions.len(), 1);
        assert_eq!(sessions.sessions[0].key, busy.key);
    }

    #[test]
    fn a_configured_ttl_is_the_one_judged() {
        let tmp = TempDir::new("work-sessions-configured-ttl");
        let mut sessions = WorkSessions::load(&tmp.path, Duration::from_secs(60)).unwrap();
        let opened = open(&mut sessions, IDENTITY, "t1", IsolationKind::Local, at(0));

        let evicted = sessions.evict_expired(at(60));

        assert_eq!(box_names(&evicted), [opened.key.box_name().as_str()]);
    }

    #[test]
    fn a_last_used_at_that_does_not_parse_is_expired_unless_touched() {
        let (_tmp, mut sessions) = empty("work-sessions-bad-stamp");
        let broken = open(&mut sessions, IDENTITY, "broken", IsolationKind::Box, at(0));
        let mended = open(&mut sessions, IDENTITY, "mended", IsolationKind::Box, at(0));
        for session in &mut sessions.sessions {
            session.last_used_at = "yesterday".to_string();
        }

        assert!(sessions.touch(&mended.key, at(5)));
        let evicted = sessions.evict_expired(at(5));

        assert_eq!(box_names(&evicted), [broken.key.box_name().as_str()]);
        assert_eq!(sessions.sessions.len(), 1);
        assert_eq!(sessions.sessions[0].last_used_at, rfc3339_utc(at(5)));
    }

    #[test]
    fn a_last_used_at_too_far_in_the_future_is_expired() {
        let (_tmp, mut sessions) = empty("work-sessions-future-stamp");
        let skew = LAST_USED_FUTURE_SKEW.as_secs();
        let ahead = open(&mut sessions, IDENTITY, "ahead", IsolationKind::Box, at(0));
        let near = open(&mut sessions, IDENTITY, "near", IsolationKind::Box, at(0));
        assert!(sessions.touch(&ahead.key, at(skew + 1)));
        assert!(sessions.touch(&near.key, at(skew)));

        let evicted = sessions.evict_expired(at(0));

        assert_eq!(box_names(&evicted), [ahead.key.box_name().as_str()]);
        assert_eq!(sessions.sessions.len(), 1);
        assert_eq!(sessions.sessions[0].key, near.key);
    }

    #[test]
    fn touch_stamps_only_a_held_session() {
        let (_tmp, mut sessions) = empty("work-sessions-touch");
        let opened = open(&mut sessions, IDENTITY, "t1", IsolationKind::Box, at(0));
        let absent = WorkSessionKey::new(
            &hash(IDENTITY),
            &hash(DESTINATION),
            "t1",
            IsolationKind::Local,
        );

        assert!(sessions.touch(&opened.key, at(100)));
        assert!(!sessions.touch(&absent, at(100)));

        assert_eq!(sessions.sessions.len(), 1);
        assert_eq!(sessions.sessions[0].last_used_at, rfc3339_utc(at(100)));
    }

    #[test]
    fn an_identity_over_the_bound_loses_its_least_recently_used_session() {
        let (_tmp, mut sessions) = empty("work-sessions-bound");
        let mut keys = Vec::new();
        for n in 0..WORK_SESSION_MAX_PER_IDENTITY as u64 {
            let opened = open(
                &mut sessions,
                IDENTITY,
                &format!("t{n}"),
                IsolationKind::Box,
                at(n),
            );
            assert!(sessions.pending_removals().is_empty());
            keys.push(opened.key);
        }
        open(
            &mut sessions,
            OTHER_IDENTITY,
            "t0",
            IsolationKind::Box,
            at(0),
        );
        assert!(sessions.touch(&keys[0], at(100)));

        let extra = open(
            &mut sessions,
            IDENTITY,
            "extra",
            IsolationKind::Box,
            at(101),
        );

        assert_eq!(extra.flag, SessionFlag::Fresh);
        assert_eq!(
            box_names(&sessions.pending_removals()),
            [keys[1].box_name().as_str()]
        );
        let held = |identity: &str| {
            sessions
                .sessions
                .iter()
                .filter(|session| session.identity == hash(identity))
                .count()
        };
        assert_eq!(held(IDENTITY), WORK_SESSION_MAX_PER_IDENTITY);
        assert_eq!(held(OTHER_IDENTITY), 1);
        assert!(
            sessions
                .sessions
                .iter()
                .all(|session| session.key != keys[1])
        );
    }

    #[test]
    fn purging_an_identity_removes_all_its_sessions_and_returns_their_box_names_and_kinds() {
        let (_tmp, mut sessions) = empty("work-sessions-purge");
        let boxed = open(&mut sessions, IDENTITY, "t1", IsolationKind::Box, at(0));
        let local = open(&mut sessions, IDENTITY, "t1", IsolationKind::Local, at(1));
        let other = open(
            &mut sessions,
            OTHER_IDENTITY,
            "t1",
            IsolationKind::Box,
            at(2),
        );

        let evicted = sessions.purge_identity(&hash(IDENTITY));

        assert_eq!(
            box_names(&evicted),
            [boxed.key.box_name().as_str(), local.key.box_name().as_str()]
        );
        let kinds: Vec<IsolationKind> = evicted.iter().map(|gone| gone.isolation).collect();
        assert_eq!(kinds, [IsolationKind::Box, IsolationKind::Local]);
        assert_eq!(sessions.sessions.len(), 1);
        assert_eq!(sessions.sessions[0].key, other.key);
        assert!(sessions.purge_identity(&hash(IDENTITY)).is_empty());
    }

    #[test]
    fn an_identity_is_held_until_its_purged_sessions_are_removed() {
        let (_tmp, mut sessions) = empty("work-sessions-holds-identity");
        let boxed = open(&mut sessions, IDENTITY, "t1", IsolationKind::Box, at(0));
        let local = open(&mut sessions, IDENTITY, "t1", IsolationKind::Local, at(1));
        open(
            &mut sessions,
            OTHER_IDENTITY,
            "t1",
            IsolationKind::Box,
            at(2),
        );
        assert!(sessions.holds_identity(&hash(IDENTITY)));

        sessions.purge_identity(&hash(IDENTITY));
        assert!(sessions.holds_identity(&hash(IDENTITY)));
        assert_eq!(
            sessions.identities(),
            BTreeSet::from([hash(IDENTITY), hash(OTHER_IDENTITY)])
        );
        sessions.removed(&boxed.key);
        assert!(sessions.holds_identity(&hash(IDENTITY)));
        sessions.removed(&local.key);

        assert!(!sessions.holds_identity(&hash(IDENTITY)));
        assert!(sessions.holds_identity(&hash(OTHER_IDENTITY)));
        assert_eq!(
            sessions.identities(),
            BTreeSet::from([hash(OTHER_IDENTITY)])
        );
    }

    #[test]
    fn an_evicted_session_waits_for_removal_across_a_save_and_its_key_opens_fresh() {
        let (tmp, mut sessions) = empty("work-sessions-removing");
        let boxed = open(&mut sessions, IDENTITY, "boxed", IsolationKind::Box, at(0));
        let local = open(
            &mut sessions,
            IDENTITY,
            "local",
            IsolationKind::Local,
            at(0),
        );
        let evicted = sessions.evict_expired(at(TTL.as_secs()));
        sessions.save().unwrap();

        let mut reloaded = WorkSessions::load(&tmp.path, TTL).unwrap();
        let expected = vec![
            Evicted {
                box_name: boxed.key.box_name(),
                isolation: IsolationKind::Box,
                key: boxed.key.clone(),
            },
            Evicted {
                box_name: local.key.box_name(),
                isolation: IsolationKind::Local,
                key: local.key.clone(),
            },
        ];
        assert_eq!(evicted, expected);
        assert_eq!(reloaded.pending_removals(), expected);
        assert_eq!(
            expected[1].isolation_in(&tmp.path),
            Isolation::Local(local.key.state_dir(&tmp.path))
        );

        assert!(!reloaded.holds(&boxed.key));
        let reopened = open(&mut reloaded, IDENTITY, "boxed", IsolationKind::Box, at(1));
        assert_eq!(reopened.flag, SessionFlag::Fresh);
        assert!(reloaded.holds(&boxed.key));
        assert!(!reloaded.holds(&local.key));
        assert_eq!(reloaded.pending_removals().len(), 2);

        reloaded.removed(&boxed.key);
        reloaded.removed(&local.key);
        reloaded.save().unwrap();
        let written: serde_json::Value =
            serde_json::from_slice(&fs::read(work_sessions_path(&tmp.path)).unwrap()).unwrap();
        assert!(written.get("removing").is_none(), "{written}");
        assert_eq!(written["sessions"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn a_key_evicted_again_before_its_removal_is_pending_once() {
        let (tmp, mut sessions) = empty("work-sessions-removing-twice");
        let first = open(&mut sessions, IDENTITY, "t1", IsolationKind::Box, at(0));
        sessions.evict_expired(at(TTL.as_secs()));
        open(
            &mut sessions,
            IDENTITY,
            "t1",
            IsolationKind::Box,
            at(TTL.as_secs()),
        );
        sessions.evict_expired(at(2 * TTL.as_secs()));

        assert_eq!(
            box_names(&sessions.pending_removals()),
            [first.key.box_name().as_str()]
        );
        sessions.save().unwrap();
        assert_eq!(
            WorkSessions::load(&tmp.path, TTL)
                .unwrap()
                .pending_removals()
                .len(),
            1
        );
    }

    #[test]
    fn the_file_holds_the_documented_shape() {
        let (tmp, mut sessions) = empty("work-sessions-shape");
        let opened = open(&mut sessions, IDENTITY, "t1", IsolationKind::Local, at(0));
        sessions.save().unwrap();

        let path = tmp.path.join("mesh").join("work").join("sessions.json");
        let written: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            written,
            serde_json::json!({
                "v": 1,
                "sessions": [{
                    "key": opened.key.as_str(),
                    "identity": IDENTITY,
                    "destination": DESTINATION,
                    "thread": "t1",
                    "isolation": "local",
                    "box_name": opened.key.box_name().as_str(),
                    "created_at": rfc3339_utc(at(0)),
                    "last_used_at": rfc3339_utc(at(0)),
                }]
            })
        );
    }

    fn record_object(key: &str, box_name: &str, isolation: &str) -> String {
        format!(
            r#"{{"key": "{key}", "identity": "{IDENTITY}", "destination": "{DESTINATION}", "thread": "t1", "isolation": "{isolation}", "box_name": "{box_name}", "created_at": "2024-01-01T00:00:00Z", "last_used_at": "2024-01-01T00:00:00Z"}}"#
        )
    }

    fn record_json(key: &str, box_name: &str, isolation: &str) -> String {
        let record = record_object(key, box_name, isolation);
        format!(r#"{{"v": 1, "sessions": [{record}]}}"#)
    }

    #[test]
    fn an_unreadable_file_fails_closed_and_is_left_untouched() {
        let key = WorkSessionKey::new(
            &hash(IDENTITY),
            &hash(DESTINATION),
            "t1",
            IsolationKind::Box,
        );
        let box_name = key.box_name();
        let valid = record_object(key.as_str(), box_name.as_str(), "box");
        let local_key = WorkSessionKey::new(
            &hash(IDENTITY),
            &hash(DESTINATION),
            "t1",
            IsolationKind::Local,
        );
        let cases = [
            ("corrupt", "{\"v\": 1, \"sessions\": [".to_string()),
            ("newer", r#"{"v": 2, "sessions": []}"#.to_string()),
            ("older", r#"{"v": 0, "sessions": []}"#.to_string()),
            (
                "unknown field",
                r#"{"v": 1, "sessions": [], "x": 1}"#.to_string(),
            ),
            (
                "unknown isolation",
                record_json(key.as_str(), box_name.as_str(), "vm"),
            ),
            (
                "bad box name",
                record_json(key.as_str(), "coyote-box-0", "box"),
            ),
            (
                "key of the other isolation",
                record_json(local_key.as_str(), box_name.as_str(), "box"),
            ),
            (
                "box of the other isolation",
                record_json(key.as_str(), local_key.box_name().as_str(), "box"),
            ),
            (
                "duplicate key",
                format!(r#"{{"v": 1, "sessions": [{valid}, {valid}]}}"#),
            ),
            (
                "duplicate pending removal",
                format!(r#"{{"v": 1, "sessions": [], "removing": [{valid}, {valid}]}}"#),
            ),
            (
                "bad pending removal",
                format!(
                    r#"{{"v": 1, "sessions": [], "removing": [{}]}}"#,
                    record_object(key.as_str(), "coyote-box-0", "box")
                ),
            ),
        ];
        for (case, content) in cases {
            let tmp = TempDir::new("work-sessions-unreadable");
            let path = work_sessions_path(&tmp.path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, &content).unwrap();

            let err = WorkSessions::load(&tmp.path, TTL).unwrap_err().to_string();

            assert!(err.contains(&path.display().to_string()), "{case}: {err}");
            assert!(err.contains("move the file aside"), "{case}: {err}");
            assert_eq!(fs::read_to_string(&path).unwrap(), content, "{case}");
        }
    }

    #[test]
    fn a_valid_record_loads() {
        let tmp = TempDir::new("work-sessions-valid-record");
        let key = WorkSessionKey::new(
            &hash(IDENTITY),
            &hash(DESTINATION),
            "t1",
            IsolationKind::Box,
        );
        let path = work_sessions_path(&tmp.path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            record_json(key.as_str(), key.box_name().as_str(), "box"),
        )
        .unwrap();

        let mut sessions = WorkSessions::load(&tmp.path, TTL).unwrap();
        let opened = open(&mut sessions, IDENTITY, "t1", IsolationKind::Box, at(0));

        assert_eq!(opened.flag, SessionFlag::Resumed);
        assert_eq!(opened.key, key);
    }
}
