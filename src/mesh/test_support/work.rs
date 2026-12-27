//! A worker's work state for tests: a trust list holding granted requesters, compiled
//! profiles and the cache dir the queue and sessions index live in, so no test builds its
//! own granted identity, profile or queue.

use super::{MeshOn, TempDir, TestNode, TrustList, fake_hash, t_epoch};
use crate::config::mesh_config::{MAX_FETCH_FILE_BYTES, WorkerConfig};
use crate::config::{Config, WORKSPACE_COYOTE_DIR_NAME};
use crate::mesh::grants::GrantStore;
use crate::mesh::message::{Origin, PeerKind, PeerMessage, PeerVia, WorkRequester};
use crate::mesh::peers::PeerTable;
use crate::mesh::shares::{PeerRef, Served, ServedFile, ShareLocations, ShareSet, Via};
use crate::mesh::trust::TrustStore;
use crate::mesh::work::fields::CancelNotice;
use crate::mesh::work::grant::{BudgetOverrides, ProfileScope, UsdAmount, WorkGrant};
use crate::mesh::work::profile::ProfileSet;
use crate::mesh::work::queue::{WORK_TOMBSTONE_KEEP_SECS, WorkQueue};
use crate::mesh::work::task::{TaskEvent, TaskRecord, TaskState, TaskUsage, TerminalOutcome};

use parking_lot::Mutex;
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

/// The clock every fixture task arrives by, in Unix seconds.
pub(crate) const WORK_NOW: u64 = 1_700_000_000;

/// Sandboxed, declaring one optional str param, `repo`, of at most 32 characters, and
/// collecting what its run leaves under `out/`.
pub(crate) const BOXED_PROFILE: &str = "coding";
/// `sandbox: false`, declaring no params.
pub(crate) const HOST_PROFILE: &str = "host";
/// Declared by the worker but covered by no fixture grant.
pub(crate) const UNGRANTED_PROFILE: &str = "research";

const WORKER_YAML: &str = "mesh:
  worker:
    enabled: true
    profiles:
    - name: coding
      macro: [\"Code {{repo}}\"]
      params:
        repo: {type: str, max_chars: 32}
      outputs: [\"out/**\"]
    - name: host
      macro: [\"Check the build\"]
      sandbox: false
    - name: research
      macro: [\"Research {{topic}}\"]
      params:
        topic: {type: str}
";

/// The share set a worker serves its work areas from, placed as a running worker places
/// it: the work root is the default one inside the protected mesh cache dir and is the
/// share root, and nothing is allowed, so only a grant lets a requester fetch an artifact.
pub(crate) fn work_root_share_set(config_dir: &Path, cache_dir: &Path) -> ShareSet {
    let work_root = WorkerConfig::default().work_root_in(cache_dir);
    fs::create_dir_all(&work_root).expect("the fixture work root is created");
    let locations = ShareLocations::with_dir_names(
        config_dir,
        &work_root,
        vec![WORKSPACE_COYOTE_DIR_NAME.to_string()],
    )
    .with_cache_dir(cache_dir)
    .with_work_root(&work_root)
    .serving_work_artifacts();
    ShareSet::load(locations)
}

/// Whether `set` serves wire path `path` to the peer at `identity` and `destination` on a
/// grant from `grants`, spending one of its uses when it does.
pub(crate) fn served_on_grant(
    set: &ShareSet,
    grants: &GrantStore,
    identity: &str,
    destination: &str,
    path: &str,
    now: SystemTime,
) -> bool {
    let peer = PeerRef {
        identity,
        destination,
    };
    matches!(
        set.is_served(
            &peer,
            path,
            false,
            MAX_FETCH_FILE_BYTES,
            Some((grants, now))
        ),
        Served::File(ServedFile {
            via: Via::Grant,
            ..
        })
    )
}

/// A peer as the worker's trust list knows it, both hashes lowercase hex.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorkPeer {
    pub(crate) identity: String,
    pub(crate) destination: String,
}

impl WorkPeer {
    fn new(fill: u8) -> Self {
        Self {
            identity: fake_hash(fill),
            destination: fake_hash(fill.wrapping_add(1)),
        }
    }

    /// This peer as the requester of a task that arrived by `via`.
    pub(crate) fn requester(&self, via: PeerVia) -> WorkRequester {
        WorkRequester {
            identity: self.identity.clone(),
            destination: self.destination.clone(),
            via,
        }
    }
}

/// The worker config starts from `TestNode`'s, replaced by three profiles and work turned
/// on; `worker` adjusts it.
pub(crate) struct WorkerFixture {
    node: TestNode,
    pub(crate) tmp: TempDir,
    pub(crate) trust: Arc<TrustStore>,
    /// Granted `BOXED_PROFILE` and `HOST_PROFILE`.
    pub(crate) requester: WorkPeer,
    /// A second requester granted the same.
    pub(crate) other: WorkPeer,
    /// Trusted for its destination, holding no work grant.
    pub(crate) stranger: WorkPeer,
    /// The worker's own destination, where every task arrives.
    pub(crate) destination: String,
}

impl WorkerFixture {
    pub(crate) fn new(mut node: TestNode) -> Self {
        node.config.worker = Config::load_from_str(WORKER_YAML)
            .expect("the fixture worker config loads")
            .mesh
            .worker;
        let tmp = TempDir::new(node.tag.as_deref().unwrap_or("worker"));
        let (requester, other, stranger) = (
            WorkPeer::new(0x10),
            WorkPeer::new(0x20),
            WorkPeer::new(0x30),
        );
        let mut list = TrustList::default();
        for peer in [&requester, &other, &stranger] {
            list = list.destination(&peer.destination, &peer.identity);
        }
        list.write(&tmp.path);
        let trust = Arc::new(TrustStore::open(&tmp.path).expect("the fixture trust list opens"));
        let fixture = Self {
            node,
            tmp,
            trust,
            requester,
            other,
            stranger,
            destination: fake_hash(0x01),
        };
        for peer in [&fixture.requester, &fixture.other] {
            fixture.grant(peer, BudgetOverrides::default());
        }
        fixture
    }

    pub(crate) fn worker(mut self, edit: impl FnOnce(&mut WorkerConfig)) -> Self {
        edit(&mut self.node.config.worker);
        self
    }

    pub(crate) fn config(&self) -> &WorkerConfig {
        &self.node.config.worker
    }

    pub(crate) fn profiles(&self) -> ProfileSet {
        ProfileSet::compile(self.config()).expect("the fixture profiles compile")
    }

    pub(crate) fn cache_dir(&self) -> PathBuf {
        self.tmp.path.join("cache")
    }

    pub(crate) fn queue(&self) -> WorkQueue {
        WorkQueue::open(&self.cache_dir()).expect("the fixture queue opens")
    }

    /// The trust list as another process on the worker's config dir holds it, such as a
    /// session revoking a grant while the worker runs.
    pub(crate) fn other_process_trust(&self) -> TrustStore {
        TrustStore::open(&self.tmp.path).expect("the fixture trust list opens again")
    }

    /// Pushes the trust file's mtime out of the window in which the worker's store
    /// re-reads it on every look, as time passing would, so only a later write to the
    /// file makes the store reload it.
    pub(crate) fn settle_trust_file(&self) {
        fs::OpenOptions::new()
            .write(true)
            .open(self.trust.path())
            .and_then(|file| file.set_modified(SystemTime::now() - Duration::from_secs(10)))
            .expect("the fixture trust file is aged");
    }

    /// A running mesh with nobody in its peer table, for the trust mutators that refuse
    /// to run with the mesh off.
    pub(crate) fn live_mesh(&self) -> MeshOn {
        let peers = PeerTable::load(self.tmp.path.join("peers.json"), t_epoch(WORK_NOW))
            .expect("the fixture peer table loads");
        MeshOn(Arc::new(peers), Mutex::new(Vec::new()))
    }

    /// Replaces `peer`'s grant with one covering `BOXED_PROFILE` and `HOST_PROFILE`.
    pub(crate) fn grant(&self, peer: &WorkPeer, overrides: BudgetOverrides) {
        let profiles =
            ProfileScope::Named(vec![BOXED_PROFILE.to_string(), HOST_PROFILE.to_string()]);
        let grant = WorkGrant::new(profiles, overrides, None, None, t_epoch(WORK_NOW));
        self.trust
            .set_work_grant(&peer.identity, grant)
            .expect("the fixture grant is written");
    }

    /// A task from `from` with `fields.work` set to `work`, on its own thread.
    pub(crate) fn task(&self, from: &WorkPeer, id: &str, work: Value) -> PeerMessage {
        self.message(from, PeerKind::Task, id, None, json!({ "work": work }))
    }

    /// A cancel notice from `from` naming `task`.
    pub(crate) fn cancel(&self, from: &WorkPeer, id: &str, task: &str) -> PeerMessage {
        self.message(
            from,
            PeerKind::Message,
            id,
            Some(task),
            CancelNotice.to_fields(),
        )
    }

    fn message(
        &self,
        from: &WorkPeer,
        kind: PeerKind,
        id: &str,
        in_reply_to: Option<&str>,
        fields: Value,
    ) -> PeerMessage {
        PeerMessage {
            source_identity: from.identity.clone(),
            source_destination: from.destination.clone(),
            destination: self.destination.clone(),
            title: None,
            content: "Fix the failing build".to_string(),
            fields: Some(fields),
            timestamp: WORK_NOW as f64,
            message_id: id.to_string(),
            in_reply_to: in_reply_to.map(str::to_string),
            kind,
            via: PeerVia::Direct,
            thread: None,
            disposition: None,
            retry_after: None,
            parts: Vec::new(),
            dropped_parts: 0,
            content_truncated: false,
            content_lossy: false,
        }
    }

    pub(crate) fn origin(&self, via: PeerVia) -> Origin {
        Origin {
            via,
            received_at: t_epoch(WORK_NOW),
        }
    }

    /// The state the queue file holds for `id`, read back from disk.
    pub(crate) fn state(&self, id: &str) -> Option<TaskState> {
        self.queue()
            .snapshot()
            .expect("the fixture queue reads")
            .records()
            .iter()
            .find(|record| record.id == id)
            .map(|record| record.state().clone())
    }

    pub(crate) fn held_count(&self) -> usize {
        self.queue()
            .snapshot()
            .expect("the fixture queue reads")
            .records()
            .len()
    }

    /// Writes `records` to the queue in one commit, past every bound it keeps.
    pub(crate) fn seed(&self, records: Vec<TaskRecord>) {
        self.queue().seed(records, WORK_NOW);
    }

    /// A task of `requester` admitted an hour ago and still waiting.
    pub(crate) fn admitted(requester: &str, id: &str) -> TaskRecord {
        TaskRecord::admit(
            id.to_string(),
            requester.to_string(),
            fake_hash(0x02),
            id.to_string(),
            BOXED_PROFILE.to_string(),
            WORK_NOW - 3_600,
            None,
        )
    }

    /// A task of `requester` whose reply went out, kept as a tombstone for its id.
    pub(crate) fn tombstoned(requester: &str, id: &str) -> TaskRecord {
        Self::tombstone(Self::finished(Self::admitted(requester, id)))
    }

    /// `spent`, then kept as a tombstone for its id.
    pub(crate) fn tombstoned_spent(requester: &str, id: &str, tokens: u64, ago: u64) -> TaskRecord {
        Self::tombstone(Self::spent(requester, id, tokens, 0.0, ago))
    }

    fn tombstone(mut record: TaskRecord) -> TaskRecord {
        record
            .apply(TaskEvent::Tombstone {
                until: WORK_NOW + WORK_TOMBSTONE_KEEP_SECS,
            })
            .expect("a sent task tombstones");
        record
    }

    /// A finished task of `requester` that spent `tokens` and `cost_usd`, `ago` seconds
    /// before `WORK_NOW`.
    pub(crate) fn spent(
        requester: &str,
        id: &str,
        tokens: u64,
        cost_usd: f64,
        ago: u64,
    ) -> TaskRecord {
        let mut record = Self::admitted(requester, id);
        record.record_usage(TaskUsage {
            tokens,
            cost_usd: UsdAmount::new(cost_usd).expect("a dollar amount"),
            at: WORK_NOW - ago,
        });
        Self::finished(record)
    }

    fn finished(mut record: TaskRecord) -> TaskRecord {
        for event in [
            TaskEvent::Finish(TerminalOutcome::Answered {}),
            TaskEvent::MarkSent,
        ] {
            record.apply(event).expect("a waiting task finishes");
        }
        record
    }
}
