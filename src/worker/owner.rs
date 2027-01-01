//! What the user running a worker does to it from a session: grant and take back work,
//! cancel a task, and read the grants, the profiles and the queue. Nothing here prints;
//! the REPL renders the results, and the full-screen UI is meant to call the same
//! functions.

use super::notices::TaskReports;
use super::runs_bridge::{self, RunsPaths};
use crate::config::mesh_config::WorkerConfig;
use crate::mesh::events::MeshHooks;
use crate::mesh::trust::{TrustStore, parse_hash, same_hash};
use crate::mesh::work::card::{WorkOffer, card_preview};
use crate::mesh::work::fields::ParamDescriptor;
use crate::mesh::work::grant::{Acceptance, Why, WorkGrant, acceptance, work_acceptance};
use crate::mesh::work::isolation::WorkSessionKey;
use crate::mesh::work::profile_edit::{self, EditError};
use crate::mesh::work::queue::{CancelBy, WorkQueue};
use crate::mesh::work::task::{TaskRecord, TaskState};

pub(crate) use super::runs_bridge::UNLIMITED_GROUP_LIMIT;

use anyhow::{Context, Result, anyhow};
use log::debug;
use rns_transport::hash::AddressHash;
use std::fmt;
use std::path::Path;

#[derive(Debug)]
pub(crate) struct GrantApplied {
    /// Whether the grant's `concurrency` was handed to a run group that already existed.
    pub(crate) group_limit_changed: bool,
}

/// The context `apply_grant` puts on an error from the run group limit step, which ran
/// after the grant was stored; a caller finds it with `downcast_ref`.
#[derive(Debug)]
pub(crate) struct LimitNotChanged;

impl fmt::Display for LimitNotChanged {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("The work grant was saved; the run group limit was not changed")
    }
}

/// Stores `grant` for `identity`, replacing the whole grant it held. A grant that names
/// `concurrency` also sets the limit of the identity's run group when that group exists;
/// one without it leaves the runs queue alone.
pub(crate) async fn apply_grant(
    store: &TrustStore,
    runs: &RunsPaths,
    identity: &str,
    grant: WorkGrant,
) -> Result<GrantApplied> {
    let concurrency = grant.overrides.concurrency;
    store.set_work_grant(identity, grant)?;
    let group_limit_changed = match concurrency {
        Some(concurrency) => set_live_group_limit(runs, identity, concurrency)
            .await
            .context(LimitNotChanged)?,
        None => false,
    };
    Ok(GrantApplied {
        group_limit_changed,
    })
}

async fn set_live_group_limit(runs: &RunsPaths, identity: &str, concurrency: u32) -> Result<bool> {
    let hash = address(identity)?;
    if runs_bridge::requester_group_limit(runs, &hash)
        .await?
        .is_none()
    {
        return Ok(false);
    }
    runs_bridge::set_group_limit(runs, &hash, runs_bridge::group_limit_for(Some(concurrency)))
        .await?;
    Ok(true)
}

fn address(identity: &str) -> Result<AddressHash> {
    parse_hash(identity).ok_or_else(|| anyhow!("'{identity}' is not a user ID"))
}

pub(crate) fn revoke(store: &TrustStore, identity: &str) -> Result<()> {
    store.remove_work_grant(identity)
}

/// Records the cancel in the queue file, where the worker process picks it up. A task
/// the cancel ends at once fires its hook here, in the process that committed it.
pub(crate) fn cancel(cache_dir: &Path, task: &str, now: u64, hooks: MeshHooks) -> Result<()> {
    let mut queue =
        WorkQueue::open(cache_dir)?.with_observer(TaskReports::hooks_only(hooks).observer());
    queue
        .request_cancel(task, CancelBy::Owner, now)
        .map_err(|err| anyhow!("Task {task} was not cancelled: {err}."))
}

/// Whether `task` is in the queue and still queued or running.
pub(crate) fn open_task(cache_dir: &Path, task: &str) -> Result<bool> {
    let snapshot = WorkQueue::open(cache_dir)?.snapshot()?;
    Ok(snapshot
        .records()
        .iter()
        .find(|record| record.id == task)
        .is_some_and(|record| {
            !matches!(
                record.state(),
                TaskState::Terminal { .. } | TaskState::Tombstone { .. }
            )
        }))
}

/// One grant as `.mesh work grants` lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GrantRow {
    pub(crate) identity: String,
    pub(crate) holder: String,
    pub(crate) grant: WorkGrant,
    /// Why the grant cannot take tasks now; `None` when it can.
    pub(crate) inert: Option<Why>,
}

/// Every work grant, or only `only`'s, each judged as admission judges a task from it.
pub(crate) fn grant_rows(
    store: &TrustStore,
    worker_enabled: bool,
    known_sessions: &[(String, String)],
    only: Option<&str>,
) -> Vec<GrantRow> {
    store
        .work_grants()
        .into_iter()
        .filter(|held| only.is_none_or(|only| same_hash(only, &held.identity)))
        .map(|held| GrantRow {
            inert: inert_reason(store, worker_enabled, known_sessions, &held.identity),
            identity: held.identity,
            holder: held.holder,
            grant: held.grant,
        })
        .collect()
}

/// `None` when a task from any known session of `identity` would be accepted, else why
/// the first one would not. With no session known, the destination check cannot pass.
fn inert_reason(
    store: &TrustStore,
    worker_enabled: bool,
    known_sessions: &[(String, String)],
    identity: &str,
) -> Option<Why> {
    let mut first = None;
    for (_, destination) in known_sessions
        .iter()
        .filter(|(at, _)| same_hash(at, identity))
    {
        match work_acceptance(store, identity, destination, worker_enabled) {
            Acceptance::Accept(_) => return None,
            Acceptance::NotAccepting(why) => {
                first.get_or_insert(why);
            }
        }
    }
    first.or_else(|| match acceptance(worker_enabled, false, None) {
        Acceptance::Accept(_) => None,
        Acceptance::NotAccepting(why) => Some(why),
    })
}

/// What a requester's status card shows of one profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CardListing {
    WithParams,
    /// Listed, but its params were left out to fit the card.
    NameOnly,
    /// Not listed: the name cannot be shown as written, or the card is full.
    Absent,
}

/// One profile as `.mesh work profiles` lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProfileRow {
    pub(crate) name: String,
    pub(crate) default: bool,
    /// `None` when the params cannot be described.
    pub(crate) params: Option<Vec<ParamDescriptor>>,
    pub(crate) card: CardListing,
}

/// The profiles `worker` declares, each read back from the card built from them, so the
/// listing says what a requester actually sees.
pub(crate) fn profile_rows(worker: &WorkerConfig) -> Result<Vec<ProfileRow>> {
    let descriptors = profile_edit::list(worker).map_err(|err| match err {
        EditError::Invalid(errors) => {
            let lines: Vec<String> = errors.iter().map(|error| format!("  {error}")).collect();
            anyhow!(
                "The profiles in mesh.worker.profiles do not compile; fix them in config.yaml:\n{}",
                lines.join("\n")
            )
        }
        other => anyhow!("{other}"),
    })?;
    let offered = card_preview(&descriptors)
        .work
        .as_ref()
        .and_then(WorkOffer::from_value)
        .unwrap_or_default();
    Ok(descriptors
        .into_iter()
        .map(|descriptor| {
            let card = match offered
                .profiles
                .iter()
                .find(|profile| profile.name == descriptor.name)
            {
                Some(profile) if profile.params.is_some() => CardListing::WithParams,
                Some(_) => CardListing::NameOnly,
                None => CardListing::Absent,
            };
            ProfileRow {
                name: descriptor.name,
                default: descriptor.default,
                params: descriptor.params,
                card,
            }
        })
        .collect())
}

/// One queued or running task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct QueueRow {
    pub(crate) id: String,
    pub(crate) requester: String,
    pub(crate) profile: String,
    pub(crate) state: &'static str,
    /// `None` until the task is handed to the runs queue.
    pub(crate) run_id: Option<u64>,
    /// The worker box the task runs in; `None` when its requester or destination is not
    /// a hash.
    pub(crate) box_name: Option<String>,
}

/// One requester's share of the queue and the limit its run group holds now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RequesterLoad {
    pub(crate) identity: String,
    pub(crate) queued: usize,
    pub(crate) running: usize,
    /// `None` when there is no group yet or it could not be read; `UNLIMITED_GROUP_LIMIT`
    /// when the grant sets no limit.
    pub(crate) limit: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct QueueView {
    pub(crate) tasks: Vec<QueueRow>,
    pub(crate) requesters: Vec<RequesterLoad>,
}

/// The queued and running tasks, of every requester or only `only`. The runs queue is
/// asked for group limits only when some requester has a task.
pub(crate) async fn queue_view(
    cache_dir: &Path,
    runs: &RunsPaths,
    only: Option<&str>,
) -> Result<QueueView> {
    let snapshot = WorkQueue::open(cache_dir)?.snapshot()?;
    let wanted = |requester: &str| only.is_none_or(|only| same_hash(only, requester));
    let tasks = snapshot
        .records()
        .iter()
        .filter(|record| wanted(&record.requester))
        .filter_map(|record| {
            let run_id = match record.state() {
                TaskState::Admitted {} | TaskState::Accepted { .. } => None,
                TaskState::Submitted { run_id }
                | TaskState::Running { run_id, .. }
                | TaskState::Cancelling { run_id, .. } => Some(*run_id),
                TaskState::Terminal { .. } | TaskState::Tombstone { .. } => return None,
            };
            Some(QueueRow {
                id: record.id.clone(),
                requester: record.requester.clone(),
                profile: record.profile.clone(),
                state: record.state().name(),
                run_id,
                box_name: box_name_of(record),
            })
        })
        .collect();
    let mut requesters: Vec<RequesterLoad> = snapshot
        .per_identity()
        .into_iter()
        .filter(|(identity, _)| wanted(identity))
        .map(|(identity, (queued, running))| RequesterLoad {
            identity: identity.to_string(),
            queued,
            running,
            limit: None,
        })
        .collect();
    fill_group_limits(runs, &mut requesters).await;
    Ok(QueueView { tasks, requesters })
}

fn box_name_of(record: &TaskRecord) -> Option<String> {
    let key = WorkSessionKey::new(
        &parse_hash(&record.requester)?,
        &parse_hash(&record.destination)?,
        &record.thread,
    );
    Some(key.box_name().as_str().to_string())
}

/// Sets each load's limit from one runs snapshot; a limit that cannot be read stays
/// `None`.
async fn fill_group_limits(runs: &RunsPaths, loads: &mut [RequesterLoad]) {
    let known: Vec<(usize, AddressHash)> = loads
        .iter()
        .enumerate()
        .filter_map(|(at, load)| Some((at, address(&load.identity).ok()?)))
        .collect();
    if known.is_empty() {
        return;
    }
    let hashes: Vec<AddressHash> = known.iter().map(|(_, hash)| *hash).collect();
    match runs_bridge::requester_group_limits(runs, &hashes).await {
        Ok(limits) => {
            for ((at, _), limit) in known.into_iter().zip(limits) {
                loads[at].limit = limit;
            }
        }
        Err(error) => debug!("The run group limits could not be read: {error:#}"),
    }
}

/// The limit a person's run group holds now, as the queue listing words it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LiveLimit {
    Number(usize),
    Unlimited,
    Unknown,
}

impl LiveLimit {
    /// `None` (no group, or unreadable) is Unknown; `UNLIMITED_GROUP_LIMIT` is Unlimited.
    pub(crate) fn of(limit: Option<usize>) -> Self {
        match limit {
            None => Self::Unknown,
            Some(UNLIMITED_GROUP_LIMIT) => Self::Unlimited,
            Some(limit) => Self::Number(limit),
        }
    }

    /// "unknown", "unlimited", or the number.
    pub(crate) fn text(&self) -> String {
        match self {
            Self::Number(limit) => limit.to_string(),
            Self::Unlimited => "unlimited".to_string(),
            Self::Unknown => "unknown".to_string(),
        }
    }
}

/// The limit each identity's run group holds now, in `identities` order, from one runs
/// snapshot; Unknown when it has no group or the limit cannot be read.
pub(crate) async fn person_live_limits(runs: &RunsPaths, identities: &[&str]) -> Vec<LiveLimit> {
    let mut limits = vec![LiveLimit::Unknown; identities.len()];
    let known: Vec<(usize, AddressHash)> = identities
        .iter()
        .enumerate()
        .filter_map(|(at, identity)| Some((at, address(identity).ok()?)))
        .collect();
    if known.is_empty() {
        return limits;
    }
    let hashes: Vec<AddressHash> = known.iter().map(|(_, hash)| *hash).collect();
    match runs_bridge::requester_group_limits(runs, &hashes).await {
        Ok(read) => {
            for ((at, _), limit) in known.into_iter().zip(read) {
                limits[at] = LiveLimit::of(limit);
            }
        }
        Err(error) => debug!("The run group limits could not be read: {error:#}"),
    }
    limits
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::mesh::events::{MeshHooks, RecordingHookSink, TrustHookObserver};
    use crate::mesh::test_support::{TempDir, fake_hash};
    use crate::mesh::trust::TRUST_FILE_VERSION;
    use crate::mesh::work::fields::SessionFlag;
    use crate::mesh::work::grant::{BudgetOverrides, ProfileScope};
    use crate::mesh::work::task::{TaskEvent, TaskRecord};
    use crate::testing::TestConfigDirGuard;
    use serial_test::serial;
    use std::fs;
    use std::sync::Arc;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    const NOW: u64 = 1_700_000_000;

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    /// A trust list knowing each of `identities`, opened as a store.
    fn store_knowing(tmp: &TempDir, identities: &[&str]) -> TrustStore {
        let ts = "2023-11-14T22:13:20Z";
        let mut yaml = format!("version: {TRUST_FILE_VERSION}\nidentities:\n");
        for identity in identities {
            yaml.push_str(&format!(
                "  {identity}:\n    added_at: {ts}\n    last_seen_at: {ts}\n    note: null\n    all_destinations: true\n"
            ));
        }
        fs::create_dir_all(tmp.path.join("mesh")).unwrap();
        fs::write(tmp.path.join("mesh").join("trust.yaml"), yaml).unwrap();
        TrustStore::open(&tmp.path).unwrap()
    }

    fn worker(yaml: &str) -> WorkerConfig {
        Config::load_from_str(&format!("mesh:\n  worker:\n    enabled: true\n{yaml}"))
            .unwrap()
            .mesh
            .worker
    }

    fn two_profiles() -> WorkerConfig {
        worker(
            "    profiles:\n    - name: coding\n      macro: [\"Code {{r}}\"]\n      params:\n        r: {type: str}\n    - name: shell\n      macro: [\"Run {{r}}\"]\n      params:\n        r: {type: str}\n",
        )
    }

    fn grant(profiles: ProfileScope, concurrency: Option<u32>) -> WorkGrant {
        WorkGrant::new(
            profiles,
            BudgetOverrides {
                concurrency,
                ..BudgetOverrides::default()
            },
            None,
            None,
            at(NOW),
        )
    }

    fn named(names: &[&str]) -> ProfileScope {
        ProfileScope::Named(names.iter().map(|name| name.to_string()).collect())
    }

    fn no_runs(tmp: &TempDir) -> RunsPaths {
        RunsPaths::under(&tmp.path.join("no-runs"))
    }

    #[tokio::test]
    async fn apply_grant_creates_then_updates_the_grant() {
        let tmp = TempDir::new("owner-apply-grant");
        let alice = fake_hash(0x11);
        let store = store_knowing(&tmp, &[&alice]);

        let first = grant(named(&["coding"]), None);
        let applied = apply_grant(&store, &no_runs(&tmp), &alice, first.clone())
            .await
            .unwrap();
        assert!(!applied.group_limit_changed);
        assert_eq!(store.work_grant(&alice), Some(first));

        let second = grant(ProfileScope::All, None);
        apply_grant(&store, &no_runs(&tmp), &alice, second.clone())
            .await
            .unwrap();
        assert_eq!(store.work_grant(&alice), Some(second));
        assert_eq!(store.work_grants().len(), 1);
    }

    #[tokio::test]
    #[serial]
    async fn concurrency_sets_an_existing_group_limit_and_its_absence_leaves_it() {
        let _config = TestConfigDirGuard::new("owner-regrant-limit");
        let tmp = TempDir::new("owner-regrant-limit");
        let daemon = runs_bridge::test_daemon().await;
        let runs = daemon.paths();
        let alice = fake_hash(0x11);
        let hash = parse_hash(&alice).unwrap();
        let store = store_knowing(&tmp, &[&alice]);

        let applied = apply_grant(&store, runs, &alice, grant(ProfileScope::All, Some(3)))
            .await
            .unwrap();
        assert!(!applied.group_limit_changed, "there is no group to change");
        assert_eq!(
            runs_bridge::requester_group_limit(runs, &hash)
                .await
                .unwrap(),
            None
        );

        let applied = apply_grant(&store, runs, &alice, grant(ProfileScope::All, Some(2)))
            .await
            .unwrap();
        assert!(!applied.group_limit_changed, "there is no group to change");

        runs_bridge::ensure_group(runs, &hash, 2).await.unwrap();
        let applied = apply_grant(&store, runs, &alice, grant(ProfileScope::All, Some(5)))
            .await
            .unwrap();
        assert!(applied.group_limit_changed);
        assert_eq!(
            runs_bridge::requester_group_limit(runs, &hash)
                .await
                .unwrap(),
            Some(5)
        );

        let applied = apply_grant(&store, runs, &alice, grant(ProfileScope::All, None))
            .await
            .unwrap();
        assert!(!applied.group_limit_changed);
        assert_eq!(
            runs_bridge::requester_group_limit(runs, &hash)
                .await
                .unwrap(),
            Some(5)
        );

        apply_grant(&store, runs, &alice, grant(ProfileScope::All, Some(0)))
            .await
            .unwrap();
        assert_eq!(
            runs_bridge::requester_group_limit(runs, &hash)
                .await
                .unwrap(),
            Some(UNLIMITED_GROUP_LIMIT)
        );
    }

    #[tokio::test]
    #[serial]
    async fn a_fresh_grant_with_concurrency_sets_the_limit_of_a_group_left_by_a_revoke() {
        let _config = TestConfigDirGuard::new("owner-fresh-grant-limit");
        let tmp = TempDir::new("owner-fresh-grant-limit");
        let daemon = runs_bridge::test_daemon().await;
        let runs = daemon.paths();
        let alice = fake_hash(0x11);
        let hash = parse_hash(&alice).unwrap();
        let store = store_knowing(&tmp, &[&alice]);
        runs_bridge::ensure_group(runs, &hash, 2).await.unwrap();

        let applied = apply_grant(&store, runs, &alice, grant(ProfileScope::All, None))
            .await
            .unwrap();
        assert!(!applied.group_limit_changed);
        assert_eq!(
            runs_bridge::requester_group_limit(runs, &hash)
                .await
                .unwrap(),
            Some(2)
        );

        revoke(&store, &alice).unwrap();
        let applied = apply_grant(&store, runs, &alice, grant(ProfileScope::All, Some(4)))
            .await
            .unwrap();
        assert!(applied.group_limit_changed);
        assert_eq!(
            runs_bridge::requester_group_limit(runs, &hash)
                .await
                .unwrap(),
            Some(4)
        );
    }

    /// A runs dir that cannot be read fails the limit step after the grant is stored, and
    /// the error says so in a form a caller can recognise.
    #[tokio::test]
    async fn a_failed_limit_step_keeps_the_grant_and_marks_the_error() {
        let tmp = TempDir::new("owner-limit-failed");
        let alice = fake_hash(0x11);
        let store = store_knowing(&tmp, &[&alice]);
        fs::write(tmp.path.join("runs"), "not a dir").unwrap();
        let held = grant(ProfileScope::All, Some(2));

        let err = apply_grant(&store, &RunsPaths::under(&tmp.path), &alice, held.clone())
            .await
            .unwrap_err();

        assert!(err.downcast_ref::<LimitNotChanged>().is_some(), "{err:#}");
        let shown = format!("{err:#}");
        assert!(
            shown.starts_with("The work grant was saved; the run group limit was not changed: "),
            "{shown}"
        );
        assert_eq!(store.work_grant(&alice), Some(held));
    }

    #[tokio::test]
    async fn revoke_removes_the_grant_and_refuses_when_there_is_none() {
        let tmp = TempDir::new("owner-revoke");
        let alice = fake_hash(0x11);
        let store = store_knowing(&tmp, &[&alice]);
        apply_grant(
            &store,
            &no_runs(&tmp),
            &alice,
            grant(ProfileScope::All, None),
        )
        .await
        .unwrap();

        revoke(&store, &alice).unwrap();

        assert_eq!(store.work_grant(&alice), None);
        let err = revoke(&store, &alice).unwrap_err().to_string();
        assert!(err.contains("holds no work grant"), "{err}");
    }

    #[tokio::test]
    async fn a_profile_name_with_a_control_or_invisible_character_is_refused_at_write() {
        let tmp = TempDir::new("owner-control-profile");
        let alice = fake_hash(0x11);
        let store = store_knowing(&tmp, &[&alice]);

        for name in ["cod\u{7}ing", "cod\u{200b}ing", "cod\u{202e}ing"] {
            let err = apply_grant(&store, &no_runs(&tmp), &alice, grant(named(&[name]), None))
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains("control or invisible character"), "{err}");
            assert!(!err.contains(name), "the raw name is not echoed: {err:?}");
        }
        assert_eq!(store.work_grant(&alice), None);
    }

    #[tokio::test]
    async fn label_and_note_reach_neither_the_card_nor_a_hook() {
        let tmp = TempDir::new("owner-private-text");
        let alice = fake_hash(0x11);
        let store = store_knowing(&tmp, &[&alice]);
        let hooks = MeshHooks::default();
        let sink = RecordingHookSink::attach(&hooks);
        store.set_observer(Arc::new(TrustHookObserver(hooks)));
        let worker = two_profiles();
        let (label, note) = ("private-label-text", "private-note-text");
        let held = WorkGrant::new(
            ProfileScope::All,
            BudgetOverrides::default(),
            Some(label.to_string()),
            Some(note.to_string()),
            at(NOW),
        );

        let applied = apply_grant(&store, &no_runs(&tmp), &alice, held)
            .await
            .unwrap();
        revoke(&store, &alice).unwrap();

        let card = card_preview(&profile_edit::list(&worker).unwrap());
        let mut shown = vec![
            format!("{card:?}"),
            format!("{applied:?}"),
            format!("{:?}", profile_rows(&worker).unwrap()),
        ];
        for (event, extras) in sink.drain() {
            shown.push(format!("{event:?} {extras:?}"));
        }
        for text in shown {
            assert!(!text.contains(label) && !text.contains(note), "{text}");
        }
    }

    #[test]
    fn grant_rows_mark_a_grant_that_cannot_take_tasks_inert_with_why() {
        let tmp = TempDir::new("owner-grant-rows");
        let (alice, bob) = (fake_hash(0x11), fake_hash(0x22));
        let store = store_knowing(&tmp, &[&alice, &bob]);
        for identity in [&alice, &bob] {
            store
                .set_work_grant(identity, grant(ProfileScope::All, None))
                .unwrap();
        }
        let sessions = vec![(alice.clone(), fake_hash(0x33))];

        let rows = grant_rows(&store, true, &sessions, None);
        let inert: Vec<(&str, Option<Why>)> = rows
            .iter()
            .map(|row| (row.identity.as_str(), row.inert))
            .collect();
        assert_eq!(
            inert,
            [
                (alice.as_str(), None),
                (bob.as_str(), Some(Why::DestinationNotTrusted))
            ]
        );

        let off = grant_rows(&store, false, &sessions, Some(&alice));
        assert_eq!(off.len(), 1);
        assert_eq!(off[0].inert, Some(Why::WorkOff));
    }

    #[test]
    fn profile_rows_say_params_default_and_what_the_card_shows() {
        let worker = worker(
            "    default_profile: coding\n    profiles:\n    - name: coding\n      macro: [\"Code {{r}}\"]\n      params:\n        r: {type: str}\n    - name: shell\n      macro: [\"Run {{mode}}\"]\n      params:\n        mode: {type: str, values: [\"a\\u001bb\"]}\n",
        );

        let rows = profile_rows(&worker).unwrap();

        let summary: Vec<(&str, bool, bool, CardListing)> = rows
            .iter()
            .map(|row| {
                (
                    row.name.as_str(),
                    row.default,
                    row.params.is_some(),
                    row.card,
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                ("coding", true, true, CardListing::WithParams),
                ("shell", false, true, CardListing::WithParams),
            ]
        );
        let shell = rows[1].params.as_deref().unwrap();
        assert_eq!((shell[0].values.as_ref(), shell[0].pattern), (None, true));
    }

    fn admitted(id: &str, requester: &str) -> TaskRecord {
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

    fn submit(queue: &mut WorkQueue, id: &str, run_id: u64) {
        let accept = TaskEvent::Accept {
            session: SessionFlag::Fresh,
            position: Some(0),
        };
        queue.transition(id, accept, NOW).unwrap();
        queue
            .transition(id, TaskEvent::Submit { run_id }, NOW)
            .unwrap();
    }

    fn state_of(cache_dir: &Path, id: &str) -> TaskState {
        WorkQueue::open(cache_dir)
            .unwrap()
            .snapshot()
            .unwrap()
            .records()
            .iter()
            .find(|record| record.id == id)
            .unwrap()
            .state()
            .clone()
    }

    #[test]
    fn a_cancel_by_the_user_running_the_worker_is_recorded_in_the_queue() {
        let tmp = TempDir::new("owner-cancel");
        let alice = "ab".repeat(16);
        let mut queue = WorkQueue::open(&tmp.path).unwrap();
        queue.admit(admitted("t0001abc", &alice), NOW).unwrap();
        queue.admit(admitted("t0002abc", &alice), NOW).unwrap();
        submit(&mut queue, "t0002abc", 7);

        cancel(&tmp.path, "t0001abc", NOW, MeshHooks::default()).unwrap();
        cancel(&tmp.path, "t0002abc", NOW, MeshHooks::default()).unwrap();

        assert!(matches!(
            state_of(&tmp.path, "t0001abc"),
            TaskState::Terminal { sent: false, .. }
        ));
        assert!(matches!(
            state_of(&tmp.path, "t0002abc"),
            TaskState::Cancelling { run_id: 7, .. }
        ));
        let err = cancel(&tmp.path, "t0009abc", NOW, MeshHooks::default())
            .unwrap_err()
            .to_string();
        assert!(err.contains("t0009abc"), "{err}");
    }

    #[test]
    fn only_a_queued_or_running_task_is_open() {
        let tmp = TempDir::new("owner-open-task");
        let alice = "ab".repeat(16);
        let mut queue = WorkQueue::open(&tmp.path).unwrap();
        queue.admit(admitted("t0001abc", &alice), NOW).unwrap();
        queue.admit(admitted("t0002abc", &alice), NOW).unwrap();
        submit(&mut queue, "t0002abc", 7);
        queue.admit(admitted("t0003abc", &alice), NOW).unwrap();
        cancel(&tmp.path, "t0003abc", NOW, MeshHooks::default()).unwrap();

        assert!(open_task(&tmp.path, "t0001abc").unwrap());
        assert!(open_task(&tmp.path, "t0002abc").unwrap());
        assert!(!open_task(&tmp.path, "t0003abc").unwrap());
        assert!(!open_task(&tmp.path, "t0009abc").unwrap());
    }

    #[tokio::test]
    #[serial]
    async fn queue_view_lists_queued_and_running_tasks_with_each_requester_load() {
        let _config = TestConfigDirGuard::new("owner-queue-view");
        let tmp = TempDir::new("owner-queue-view");
        let daemon = runs_bridge::test_daemon().await;
        let runs = daemon.paths();
        let (alice, bob) = ("ab".repeat(16), "ef".repeat(16));
        let mut queue = WorkQueue::open(&tmp.path).unwrap();
        queue.admit(admitted("t0001abc", &alice), NOW).unwrap();
        queue.admit(admitted("t0002abc", &alice), NOW).unwrap();
        submit(&mut queue, "t0002abc", 4);
        queue.admit(admitted("t0003abc", &bob), NOW).unwrap();
        queue
            .request_cancel("t0003abc", CancelBy::Owner, NOW)
            .unwrap();
        queue.admit(admitted("t0004abc", &bob), NOW).unwrap();
        runs_bridge::ensure_group(runs, &parse_hash(&alice).unwrap(), 2)
            .await
            .unwrap();

        let view = queue_view(&tmp.path, runs, None).await.unwrap();

        let rows: Vec<(&str, &str, &str, Option<u64>)> = view
            .tasks
            .iter()
            .map(|row| {
                (
                    row.id.as_str(),
                    row.requester.as_str(),
                    row.state,
                    row.run_id,
                )
            })
            .collect();
        assert_eq!(
            rows,
            [
                ("t0001abc", alice.as_str(), "admitted", None),
                ("t0002abc", alice.as_str(), "submitted", Some(4)),
                ("t0004abc", bob.as_str(), "admitted", None),
            ]
        );
        assert!(view.tasks.iter().all(|row| row.profile == "coding"));
        assert_eq!(
            view.requesters,
            [
                RequesterLoad {
                    identity: alice.clone(),
                    queued: 1,
                    running: 1,
                    limit: Some(2),
                },
                RequesterLoad {
                    identity: bob.clone(),
                    queued: 1,
                    running: 0,
                    limit: None,
                },
            ]
        );

        let only = queue_view(&tmp.path, runs, Some(&bob)).await.unwrap();
        assert_eq!(only.tasks.len(), 1);
        assert_eq!(only.requesters.len(), 1);
        assert_eq!(only.requesters[0].identity, bob);
    }

    #[tokio::test]
    #[serial]
    async fn a_queue_row_names_the_worker_box_its_task_runs_in() {
        let _config = TestConfigDirGuard::new("owner-queue-box");
        let tmp = TempDir::new("owner-queue-box");
        let daemon = runs_bridge::test_daemon().await;
        let alice = "ab".repeat(16);
        let record = admitted("t0001abc", &alice);
        let expected = WorkSessionKey::new(
            &parse_hash(&record.requester).unwrap(),
            &parse_hash(&record.destination).unwrap(),
            &record.thread,
        )
        .box_name();
        let mut queue = WorkQueue::open(&tmp.path).unwrap();
        queue.admit(record, NOW).unwrap();

        let view = queue_view(&tmp.path, daemon.paths(), None).await.unwrap();

        let name = view.tasks[0].box_name.as_deref().unwrap();
        assert_eq!(name, expected.as_str());
        let hex = name.strip_prefix("coyote-work-").unwrap();
        assert_eq!(hex.len(), 24, "{name}");
        assert!(hex.chars().all(|c| c.is_ascii_hexdigit()), "{name}");
    }

    #[tokio::test]
    #[serial]
    async fn a_queue_row_has_no_box_name_when_a_hash_does_not_parse() {
        let _config = TestConfigDirGuard::new("owner-queue-box-name");
        let tmp = TempDir::new("owner-queue-box-name");
        let daemon = runs_bridge::test_daemon().await;
        let mut queue = WorkQueue::open(&tmp.path).unwrap();
        queue
            .admit(admitted("t0001abc", "not-a-user"), NOW)
            .unwrap();
        let mut bad_destination = admitted("t0002abc", &"ab".repeat(16));
        bad_destination.destination = "not-a-session".to_string();
        queue.admit(bad_destination, NOW).unwrap();

        let view = queue_view(&tmp.path, daemon.paths(), None).await.unwrap();

        let names: Vec<(&str, Option<&str>)> = view
            .tasks
            .iter()
            .map(|row| (row.id.as_str(), row.box_name.as_deref()))
            .collect();
        assert_eq!(names, [("t0001abc", None), ("t0002abc", None)]);
    }

    #[tokio::test]
    async fn an_empty_queue_never_asks_the_runs_queue() {
        let tmp = TempDir::new("owner-queue-empty");

        let view = queue_view(&tmp.path, &no_runs(&tmp), None).await.unwrap();

        assert!(view.tasks.is_empty() && view.requesters.is_empty());
        assert!(!tmp.path.join("no-runs").exists());
    }

    #[test]
    fn a_live_limit_words_no_group_unlimited_and_a_number() {
        let words: Vec<(LiveLimit, String)> = [None, Some(UNLIMITED_GROUP_LIMIT), Some(3)]
            .into_iter()
            .map(|limit| (LiveLimit::of(limit), LiveLimit::of(limit).text()))
            .collect();
        assert_eq!(
            words,
            [
                (LiveLimit::Unknown, "unknown".to_string()),
                (LiveLimit::Unlimited, "unlimited".to_string()),
                (LiveLimit::Number(3), "3".to_string()),
            ]
        );
    }

    #[tokio::test]
    #[serial]
    async fn person_live_limits_reads_no_group_a_number_and_unlimited() {
        let _config = TestConfigDirGuard::new("owner-live-limit");
        let daemon = runs_bridge::test_daemon().await;
        let runs = daemon.paths();
        let (alice, bob) = (fake_hash(0x11), fake_hash(0x22));

        assert_eq!(
            person_live_limits(runs, &[&alice]).await,
            [LiveLimit::Unknown]
        );

        runs_bridge::ensure_group(runs, &parse_hash(&alice).unwrap(), 3)
            .await
            .unwrap();
        runs_bridge::ensure_group(runs, &parse_hash(&bob).unwrap(), UNLIMITED_GROUP_LIMIT)
            .await
            .unwrap();
        assert_eq!(
            person_live_limits(runs, &[&alice]).await,
            [LiveLimit::Number(3)]
        );
        assert_eq!(
            person_live_limits(runs, &[&bob]).await,
            [LiveLimit::Unlimited]
        );
    }

    #[tokio::test]
    #[serial]
    async fn person_live_limits_reads_every_holder_from_one_call() {
        let _config = TestConfigDirGuard::new("owner-live-limits");
        let daemon = runs_bridge::test_daemon().await;
        let runs = daemon.paths();
        let (alice, bob) = (fake_hash(0x11), fake_hash(0x22));
        runs_bridge::ensure_group(runs, &parse_hash(&alice).unwrap(), 3)
            .await
            .unwrap();
        runs_bridge::ensure_group(runs, &parse_hash(&bob).unwrap(), 5)
            .await
            .unwrap();

        assert_eq!(
            person_live_limits(runs, &[&bob, "not-a-user", &alice]).await,
            [
                LiveLimit::Number(5),
                LiveLimit::Unknown,
                LiveLimit::Number(3)
            ]
        );
    }

    #[tokio::test]
    async fn person_live_limits_is_unknown_for_an_unparseable_identity_or_no_runs_queue() {
        let tmp = TempDir::new("owner-live-limit-unknown");

        assert_eq!(
            person_live_limits(&no_runs(&tmp), &["not-a-user"]).await,
            [LiveLimit::Unknown]
        );
        assert_eq!(
            person_live_limits(&no_runs(&tmp), &[&fake_hash(0x11), &fake_hash(0x22)]).await,
            [LiveLimit::Unknown, LiveLimit::Unknown]
        );
    }
}
