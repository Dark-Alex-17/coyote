//! The store of answered steers kept for review, for seven days, in
//! `<cache_dir>/mesh/steering-review-<instance_id>.jsonl`. Each entry is one steer as it
//! was settled: who answered it, whether it was answered, declined or dismissed, and what
//! was said.
//! An entry is dropped once its answer is more than seven days old, on open and on every
//! write, and a read leaves out what has aged past that without rewriting the file. Every
//! read parses the whole file and refuses it on the first bad line, as the grant store
//! does, and the file is cache, so the remedy is to move it aside.

use super::SteerHandle;
use crate::mesh::events::MeshEvent;
use crate::mesh::jsonl::{JsonlStore, LockWait, StoreOptions, StoreRecord};
use crate::mesh::node::{Closer, MeshSlot};
use crate::mesh::pending::InboundRecord;
use crate::mesh::schema::{Remedy, Store};
use crate::mesh::{mesh_cache_dir, parse_rfc3339, redact_hashes, rfc3339_utc};

use anyhow::{Result, bail};
use log::warn;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::time::{Duration, SystemTime};

pub(crate) const STEER_REVIEW_RECORD_VERSION: u64 = 1;
const REVIEW_KEPT_FOR: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// One line of `steering-review-<instance_id>.jsonl`. It rejects fields it does not know,
/// so any change to the layout bumps `STEER_REVIEW_RECORD_VERSION` and a reader refuses
/// the whole file on a version it does not write.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReviewRecord {
    pub version: u64,
    /// The sender's identity and destination are read from the handle, not stored again.
    pub handle: SteerHandle,
    pub title: String,
    pub question: String,
    pub answered_by: AnsweredBy,
    pub disposition: Disposition,
    pub answer: String,
    /// RFC 3339 UTC seconds.
    pub answered_at: String,
}

/// Who settled a steer, or answered a turn of a remembered envoy thread, kept apart from
/// `Closer` so the in-process type carries no on-disk layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AnsweredBy {
    Owner,
    Model,
    Envoy,
}

impl From<Closer> for AnsweredBy {
    fn from(closer: Closer) -> Self {
        match closer {
            Closer::Owner => Self::Owner,
            Closer::Model => Self::Model,
            Closer::Envoy => Self::Envoy,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Disposition {
    Answered,
    Declined,
    /// Closed by the owner with nothing sent to the peer.
    Dismissed,
}

const STEER_REVIEW_STORE: Store = Store {
    store: "steer review store",
    record: "steer review",
    version: STEER_REVIEW_RECORD_VERSION,
    remedy: Remedy::Cache,
};

const STORE_OPTIONS: StoreOptions = StoreOptions {
    lock_wait: LockWait::Blocking,
};

impl StoreRecord for ReviewRecord {
    // Spelled with its path because the schema scan takes every `: Store =` for a
    // literal; this one names the literal above, which the scan does read.
    const NAMES: crate::mesh::schema::Store = STEER_REVIEW_STORE;
    const STAMP_ARTICLE: &'static str = "an";

    fn stamp(&self) -> (&'static str, &str) {
        ("answered_at", &self.answered_at)
    }

    fn validate(&self) -> Result<()> {
        if self.version != STEER_REVIEW_RECORD_VERSION {
            bail!(
                "A steer review record is version {} but this Coyote writes version {STEER_REVIEW_RECORD_VERSION}; refusing to store it.",
                self.version
            );
        }
        if self.stamp_time().is_none() {
            bail!(
                "A steer review record's `answered_at` is not an RFC 3339 timestamp; refusing to store it."
            );
        }
        Ok(())
    }
}

impl ReviewRecord {
    /// A record whose time does not parse reads as stale: the reader refuses such a line,
    /// so this only decides for a stamp it has already accepted. An answer dated in the
    /// future is kept, since a skewed clock must not erase it.
    fn is_stale(&self, now: SystemTime) -> bool {
        parse_rfc3339(&self.answered_at).is_none_or(|at| {
            now.duration_since(at)
                .is_ok_and(|age| age > REVIEW_KEPT_FOR)
        })
    }
}

/// The steers one instance has settled, keyed by instance because a fork answers its own.
pub(crate) struct ReviewStore {
    file: JsonlStore<ReviewRecord>,
}

impl ReviewStore {
    pub(crate) fn new(cache_dir: &Path, instance_id: &str) -> Self {
        Self {
            file: JsonlStore::new(
                mesh_cache_dir(cache_dir).join(format!("steering-review-{instance_id}.jsonl")),
                STORE_OPTIONS,
            ),
        }
    }

    /// `new`, then a sweep of what aged out while nothing was running; a missing file
    /// creates nothing.
    pub(crate) fn open(cache_dir: &Path, instance_id: &str, now: SystemTime) -> Result<Self> {
        let store = Self::new(cache_dir, instance_id);
        store.prune(now)?;
        Ok(store)
    }

    #[cfg(test)]
    pub(crate) fn path(&self) -> &Path {
        self.file.path()
    }

    /// Adds `entry`, replacing an earlier entry for the same handle so a steer settled
    /// twice is reviewed once, and sweeps what has aged out in the same write.
    pub(crate) fn record(&self, entry: ReviewRecord, now: SystemTime) -> Result<()> {
        entry.validate()?;
        self.file.with_locked(|mut records| {
            records.retain(|existing| !(existing.is_stale(now) || existing.handle == entry.handle));
            records.push(entry);
            self.write_all(&records)
        })
    }

    /// Every entry still inside the review window, oldest write first. Nothing is
    /// rewritten, so a read takes no lock.
    pub(crate) fn list(&self, now: SystemTime) -> Result<Vec<ReviewRecord>> {
        let mut records = self.file.list()?;
        records.retain(|record| !record.is_stale(now));
        Ok(records)
    }

    #[cfg_attr(not(test), expect(dead_code, reason = "read when a steer is answered"))]
    pub(crate) fn find(
        &self,
        handle: &SteerHandle,
        now: SystemTime,
    ) -> Result<Option<ReviewRecord>> {
        Ok(self
            .list(now)?
            .into_iter()
            .find(|record| record.handle == *handle))
    }

    pub(crate) fn prune(&self, now: SystemTime) -> Result<usize> {
        let removed = self.file.with_locked_if_exists(|mut records| {
            let before = records.len();
            records.retain(|record| !record.is_stale(now));
            let removed = before - records.len();
            if removed > 0 {
                self.write_all(&records)?;
            }
            Ok(removed)
        })?;
        Ok(removed.unwrap_or(0))
    }

    /// Refuses the whole write, before anything reaches the file, on a record the reader
    /// would refuse. The caller holds the store's locks.
    fn write_all(&self, records: &[ReviewRecord]) -> Result<()> {
        for record in records {
            record.validate()?;
        }
        self.file.write_all(records)
    }
}

/// Files the steer `record` carries as settled `by` with `text`, under the running node's
/// cache dir and instance. Called only once the reply that settles it was sent; a
/// question that is no steer files nothing. A write that fails is logged and leaves the
/// sent reply as it is. Fires `mesh.steer.answered` for every steer, whether or not the
/// write lands, since the reply already settled it.
pub(crate) fn note_steer_settled(
    slot: &MeshSlot,
    record: &InboundRecord,
    by: Closer,
    text: &str,
    disposition: Disposition,
) {
    let Some(steer) = &record.steer else {
        return;
    };
    slot.hooks().fire(MeshEvent::SteerAnswered {
        identity: steer.handle.identity().to_string(),
        destination: steer.handle.destination().to_string(),
        id: steer.handle.correlation_id().to_string(),
        closer: by,
    });
    file_review(slot, record, by, text, disposition);
}

/// Files the steer `record` carries as dismissed by the owner, who sent the peer nothing.
/// Fires no hook: nothing answered the peer. A question that is no steer files nothing.
pub(crate) fn note_steer_dismissed(slot: &MeshSlot, record: &InboundRecord) {
    file_review(slot, record, Closer::Owner, "", Disposition::Dismissed);
}

/// The one writer of the review store. A write that fails is logged.
fn file_review(
    slot: &MeshSlot,
    record: &InboundRecord,
    by: Closer,
    text: &str,
    disposition: Disposition,
) {
    let Some(steer) = &record.steer else {
        return;
    };
    let Some(runtime) = slot.get() else {
        return;
    };
    let now = SystemTime::now();
    let entry = ReviewRecord {
        version: STEER_REVIEW_RECORD_VERSION,
        handle: steer.handle.clone(),
        title: steer.proposal.title.clone().unwrap_or_default(),
        question: steer.proposal.content.clone(),
        answered_by: by.into(),
        disposition,
        answer: text.to_string(),
        answered_at: rfc3339_utc(now),
    };
    let written = ReviewStore::open(runtime.cache_dir(), &runtime.current_instance_id(), now)
        .and_then(|store| store.record(entry, now));
    if let Err(err) = written {
        warn!(
            "Mesh steer review store could not be written; the settled steer is left out of the log: {}",
            redact_hashes(&format!("{err:#}"))
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::rfc3339_utc;
    use crate::mesh::test_support::{TempDir, fake_hash, t_epoch};
    use std::fs;

    const DAY: u64 = 24 * 60 * 60;
    const NOW: u64 = 100 * DAY;

    fn store(tag: &str) -> (ReviewStore, TempDir) {
        let tmp = TempDir::new(tag);
        let store = ReviewStore::new(&tmp.path, "inst");
        (store, tmp)
    }

    fn handle(correlation_id: &str) -> SteerHandle {
        SteerHandle::mint(&fake_hash(0x1a), &fake_hash(0x2b), correlation_id).unwrap()
    }

    fn entry(correlation_id: &str, answered_at: u64) -> ReviewRecord {
        ReviewRecord {
            version: STEER_REVIEW_RECORD_VERSION,
            handle: handle(correlation_id),
            title: "Rename the flag".into(),
            question: "Should `--fast` become `--quick`?".into(),
            answered_by: AnsweredBy::Model,
            disposition: Disposition::Declined,
            answer: "No, scripts depend on it.".into(),
            answered_at: rfc3339_utc(t_epoch(answered_at)),
        }
    }

    fn correlation_ids(records: &[ReviewRecord]) -> Vec<&str> {
        records
            .iter()
            .map(|record| record.handle.correlation_id())
            .collect()
    }

    /// Writes the file directly, as if the entries aged while nothing was running, so no
    /// `record` sweep runs first.
    fn seed(store: &ReviewStore, entries: &[ReviewRecord]) -> Vec<u8> {
        let lines: String = entries
            .iter()
            .map(|entry| format!("{}\n", serde_json::to_string(entry).unwrap()))
            .collect();
        fs::create_dir_all(store.path().parent().unwrap()).unwrap();
        fs::write(store.path(), &lines).unwrap();
        lines.into_bytes()
    }

    #[test]
    fn a_missing_file_is_empty_and_creates_nothing() {
        let tmp = TempDir::new("steer-review-missing");

        let store = ReviewStore::open(&tmp.path, "inst", t_epoch(NOW)).unwrap();

        assert!(store.list(t_epoch(NOW)).unwrap().is_empty());
        assert_eq!(store.find(&handle("m-1"), t_epoch(NOW)).unwrap(), None);
        assert_eq!(store.prune(t_epoch(NOW)).unwrap(), 0);
        assert!(!mesh_cache_dir(&tmp.path).exists());
    }

    #[test]
    fn a_recorded_entry_is_listed_and_found_by_its_handle() {
        let (store, _tmp) = store("steer-review-record");
        let recorded = entry("m-1", NOW);

        store.record(recorded.clone(), t_epoch(NOW)).unwrap();

        assert_eq!(
            store.list(t_epoch(NOW)).unwrap(),
            std::slice::from_ref(&recorded)
        );
        assert_eq!(
            store.find(&handle("m-1"), t_epoch(NOW)).unwrap(),
            Some(recorded)
        );
        assert_eq!(store.find(&handle("m-2"), t_epoch(NOW)).unwrap(), None);
        assert!(store.path().ends_with("mesh/steering-review-inst.jsonl"));
    }

    #[test]
    fn the_line_on_disk_is_pinned() {
        let (store, _tmp) = store("steer-review-golden");

        store.record(entry("m-1", NOW), t_epoch(NOW)).unwrap();

        let identity = fake_hash(0x1a);
        let destination = fake_hash(0x2b);
        assert_eq!(
            fs::read_to_string(store.path()).unwrap(),
            format!(
                "{{\"version\":1,\"handle\":\"steer:{identity}:{destination}:bS0x\",\"title\":\"Rename the flag\",\"question\":\"Should `--fast` become `--quick`?\",\"answered_by\":\"model\",\"disposition\":\"declined\",\"answer\":\"No, scripts depend on it.\",\"answered_at\":\"1970-04-11T00:00:00Z\"}}\n"
            )
        );
    }

    #[test]
    fn recording_the_same_handle_again_replaces_the_entry() {
        let (store, _tmp) = store("steer-review-replace");
        store.record(entry("m-1", NOW), t_epoch(NOW)).unwrap();
        store.record(entry("m-2", NOW), t_epoch(NOW)).unwrap();
        let mut again = entry("m-1", NOW + 60);
        again.disposition = Disposition::Answered;
        again.answered_by = AnsweredBy::Owner;

        store.record(again.clone(), t_epoch(NOW + 60)).unwrap();

        let listed = store.list(t_epoch(NOW + 60)).unwrap();
        assert_eq!(correlation_ids(&listed), ["m-2", "m-1"]);
        assert_eq!(
            store.find(&handle("m-1"), t_epoch(NOW + 60)).unwrap(),
            Some(again)
        );
    }

    #[test]
    fn reading_leaves_out_a_stale_entry_without_rewriting_the_file() {
        let (store, _tmp) = store("steer-review-age-read");
        let before = seed(
            &store,
            &[
                entry("old", NOW - 8 * DAY),
                entry("edge", NOW - 7 * DAY),
                entry("new", NOW),
                entry("ahead", NOW + DAY),
            ],
        );

        assert_eq!(
            correlation_ids(&store.list(t_epoch(NOW)).unwrap()),
            ["edge", "new", "ahead"]
        );
        assert_eq!(store.find(&handle("old"), t_epoch(NOW)).unwrap(), None);
        assert!(store.find(&handle("edge"), t_epoch(NOW)).unwrap().is_some());
        assert_eq!(fs::read(store.path()).unwrap(), before);

        assert_eq!(
            correlation_ids(&store.list(t_epoch(NOW + 1)).unwrap()),
            ["new", "ahead"]
        );
        assert_eq!(fs::read(store.path()).unwrap(), before);
    }

    #[test]
    fn opening_removes_a_stale_entry_from_disk() {
        let (store, tmp) = store("steer-review-age-open");
        let fresh = entry("new", NOW);
        seed(&store, &[entry("old", NOW - 8 * DAY), fresh.clone()]);

        ReviewStore::open(&tmp.path, "inst", t_epoch(NOW)).unwrap();

        assert_eq!(
            fs::read_to_string(store.path()).unwrap(),
            format!("{}\n", serde_json::to_string(&fresh).unwrap())
        );
    }

    #[test]
    fn recording_sweeps_what_has_aged_out() {
        let (store, _tmp) = store("steer-review-sweep");
        store.record(entry("old", NOW), t_epoch(NOW)).unwrap();

        store
            .record(entry("new", NOW + 8 * DAY), t_epoch(NOW + 8 * DAY))
            .unwrap();

        let on_disk = fs::read_to_string(store.path()).unwrap();
        assert_eq!(on_disk.lines().count(), 1, "{on_disk}");
        assert!(on_disk.contains(&handle("new").to_string()), "{on_disk}");
    }

    #[test]
    fn a_newer_version_is_refused_and_the_file_is_left_as_it_was() {
        let (store, tmp) = store("steer-review-newer");
        let mut line = serde_json::to_value(entry("m-1", NOW - 30 * DAY)).unwrap();
        line["version"] = serde_json::json!(2);
        line["added_later"] = serde_json::json!(true);
        fs::create_dir_all(store.path().parent().unwrap()).unwrap();
        fs::write(store.path(), format!("{line}\n")).unwrap();
        let before = fs::read(store.path()).unwrap();
        let expected = format!(
            "Mesh steer review store '{}' line 1 is version 2 but this Coyote writes version 1. A newer Coyote wrote it: upgrade Coyote to read it. It is cache: move the file aside to start fresh.",
            store.path().display()
        );

        let refusals = [
            store.list(t_epoch(NOW)).unwrap_err(),
            store.find(&handle("m-1"), t_epoch(NOW)).unwrap_err(),
            store.record(entry("m-2", NOW), t_epoch(NOW)).unwrap_err(),
            store.prune(t_epoch(NOW)).unwrap_err(),
            ReviewStore::open(&tmp.path, "inst", t_epoch(NOW))
                .err()
                .unwrap(),
        ];

        for refusal in refusals {
            assert_eq!(refusal.to_string(), expected);
        }
        assert_eq!(fs::read(store.path()).unwrap(), before);
    }

    #[test]
    fn a_record_the_reader_would_refuse_is_never_written() {
        let (store, tmp) = store("steer-review-validate");
        let mut newer = entry("m-1", NOW);
        newer.version = STEER_REVIEW_RECORD_VERSION + 1;
        let mut undated = entry("m-1", NOW);
        undated.answered_at = "yesterday".into();

        let refusals = [
            store.record(newer, t_epoch(NOW)).unwrap_err().to_string(),
            store.record(undated, t_epoch(NOW)).unwrap_err().to_string(),
        ];

        assert_eq!(
            refusals,
            [
                "A steer review record is version 2 but this Coyote writes version 1; refusing to store it.",
                "A steer review record's `answered_at` is not an RFC 3339 timestamp; refusing to store it.",
            ]
        );
        assert!(!mesh_cache_dir(&tmp.path).exists());
    }

    #[test]
    fn every_closer_maps_to_its_answerer() {
        assert_eq!(AnsweredBy::from(Closer::Owner), AnsweredBy::Owner);
        assert_eq!(AnsweredBy::from(Closer::Model), AnsweredBy::Model);
        assert_eq!(AnsweredBy::from(Closer::Envoy), AnsweredBy::Envoy);
    }

    /// The entry goes under the running node's cache dir and instance, from the steer the
    /// record carries; a settled question that is no steer files nothing.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn note_steer_settled_files_the_steer_and_nothing_else() {
        use crate::mesh::pending::SteerProposal;
        use crate::mesh::test_support::started_runtime;
        use std::sync::Arc;

        let started = started_runtime("steer-review-note").await;
        let slot = Arc::new(MeshSlot::default());
        slot.install(started.runtime.clone()).unwrap();
        let steer = InboundRecord::steer_fixture(&fake_hash(0x1a), &fake_hash(0x2b), "m-1")
            .with_proposal(SteerProposal {
                title: Some("Rename the flag".into()),
                content: "Should `--fast` become `--quick`?".into(),
                fields: None,
                parts: Vec::new(),
                files_withheld: 0,
            });
        let question = InboundRecord {
            id: "m-2".into(),
            ..InboundRecord::fixture()
        };

        note_steer_settled(
            &slot,
            &question,
            Closer::Owner,
            "yes",
            Disposition::Answered,
        );
        note_steer_settled(
            &slot,
            &steer,
            Closer::Model,
            "No, scripts depend on it.",
            Disposition::Declined,
        );

        let store = ReviewStore::new(
            started.runtime.cache_dir(),
            &started.runtime.current_instance_id(),
        );
        let listed = store.list(SystemTime::now()).unwrap();
        assert_eq!(listed.len(), 1, "{listed:?}");
        assert_eq!(
            listed[0],
            ReviewRecord {
                answered_at: listed[0].answered_at.clone(),
                ..entry("m-1", 0)
            }
        );
        assert!(parse_rfc3339(&listed[0].answered_at).is_some());
        assert!(slot.stop().await.unwrap());
        started.relay_handle.abort();
    }

    /// A steer the owner dismisses silently is kept for review as dismissed by them, with
    /// no answer and no `mesh.steer.answered` fire; a plain question dismissed the same
    /// way files nothing.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_silent_dismissal_files_a_steer_as_dismissed_without_firing() {
        use crate::hooks::HookEvent;
        use crate::mesh::Rfc3339;
        use crate::mesh::events::RecordingHookSink;
        use crate::mesh::test_support::started_runtime;
        use std::sync::Arc;

        let started = started_runtime("steer-review-dismiss").await;
        let slot = Arc::new(MeshSlot::default());
        slot.install(started.runtime.clone()).unwrap();
        let hooks = RecordingHookSink::attach(&slot.hooks());
        let now = SystemTime::now();
        let inbound = slot.inbound_store().unwrap();
        let steer = InboundRecord {
            received_at: Rfc3339::at(now),
            ..InboundRecord::steer_fixture(&fake_hash(0x1a), &fake_hash(0x2b), "m-1")
        };
        let question = InboundRecord {
            id: "m-2".into(),
            received_at: Rfc3339::at(now),
            ..InboundRecord::fixture()
        };
        inbound.upsert(steer, now).unwrap();
        inbound.upsert(question, now).unwrap();

        slot.dismiss_inbound("m-1", true).await.unwrap();
        slot.dismiss_inbound("m-2", true).await.unwrap();

        let store = ReviewStore::new(
            started.runtime.cache_dir(),
            &started.runtime.current_instance_id(),
        );
        let listed = store.list(SystemTime::now()).unwrap();
        let [filed] = &listed[..] else {
            panic!("{listed:?}");
        };
        assert_eq!(filed.handle, handle("m-1"));
        assert_eq!(filed.answered_by, AnsweredBy::Owner);
        assert_eq!(filed.disposition, Disposition::Dismissed);
        assert_eq!(filed.answer, "");
        let fired = hooks.snapshot();
        assert!(
            !fired
                .iter()
                .any(|(event, _)| *event == HookEvent::MeshSteerAnswered),
            "{fired:?}"
        );
        assert!(slot.stop().await.unwrap());
        started.relay_handle.abort();
    }

    /// Fires with no node running, so with nowhere to write the review either.
    #[test]
    fn note_steer_settled_fires_answered_for_a_steer_without_its_text() {
        use crate::hooks::HookEvent;
        use crate::mesh::events::{RecordingHookSink, env_value, one_fire};
        use crate::mesh::pending::SteerProposal;

        let slot = MeshSlot::default();
        let hooks = RecordingHookSink::attach(&slot.hooks());
        let steer = InboundRecord::steer_fixture(&fake_hash(0x1a), &fake_hash(0x2b), "m-1")
            .with_proposal(SteerProposal {
                title: Some("title-probe".into()),
                content: "content-probe".into(),
                fields: None,
                parts: Vec::new(),
                files_withheld: 0,
            });
        let question = InboundRecord {
            id: "m-2".into(),
            ..InboundRecord::fixture()
        };

        note_steer_settled(
            &slot,
            &question,
            Closer::Owner,
            "answer-probe",
            Disposition::Answered,
        );
        assert!(hooks.snapshot().is_empty(), "a question that is no steer");
        note_steer_settled(
            &slot,
            &steer,
            Closer::Envoy,
            "answer-probe",
            Disposition::Answered,
        );

        let envs = one_fire(&hooks, HookEvent::MeshSteerAnswered);
        assert_eq!(
            env_value(&envs, "COYOTE_MESH_PEER_IDENTITY"),
            Some(fake_hash(0x1a).to_lowercase().as_str())
        );
        assert_eq!(
            env_value(&envs, "COYOTE_MESH_PEER_DESTINATION"),
            Some(fake_hash(0x2b).to_lowercase().as_str())
        );
        assert_eq!(env_value(&envs, "COYOTE_MESH_MESSAGE_ID"), Some("m-1"));
        assert_eq!(env_value(&envs, "COYOTE_MESH_CLOSER"), Some("envoy"));
        for (key, value) in &envs {
            for probe in ["title-probe", "content-probe", "answer-probe"] {
                assert!(!value.contains(probe), "{key}={value}");
            }
        }
    }
}
