use crate::mesh::lock::acquire_mesh_lock;
use crate::mesh::peers::PEER_TTL;
use crate::mesh::schema::{Format, Remedy, Store, Undecoded};
use crate::mesh::{mesh_cache_dir, redact_hashes, write_atomically};
use crate::utils::fs::EXCLUSIVE_LOCK_WAIT;
use crate::utils::process::ProcessStamp;

use anyhow::{Context, Result, anyhow};
use log::{debug, warn};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub(crate) const INSTANCES_VERSION: u64 = 2;

const INSTANCES_STORE: Store = Store {
    store: "instance registry",
    record: "instance registry",
    version: INSTANCES_VERSION,
    remedy: Remedy::Cache,
};

/// The whole registry: the version first, then each node by its instance id.
/// Rejects unknown fields, so any change to the layout bumps `INSTANCES_VERSION`.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct InstancesFile {
    pub version: u64,
    pub instances: BTreeMap<String, InstanceRow>,
}

/// One node on this cache dir: the destination it serves, the session and agent it
/// serves them for, and the process that started it, by pid and start time so a pid the
/// kernel handed to another process does not keep the row alive. `gone_at` is set when
/// the node stops, or when a write first finds its process gone: the row then stays as a
/// tombstone, so the session can still be named as gone, until it is `PEER_TTL` old.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct InstanceRow {
    pub destination: String,
    pub session: String,
    pub agent: Option<String>,
    pub process: ProcessStamp,
    pub started: SystemTime,
    pub gone_at: Option<SystemTime>,
}

impl InstanceRow {
    /// The row this process files for a node it starts now.
    pub(crate) fn started_now(destination: String, session: String, agent: Option<String>) -> Self {
        Self {
            destination,
            session,
            agent,
            process: ProcessStamp::current(),
            started: SystemTime::now(),
            gone_at: None,
        }
    }
}

/// `<cache_dir>/mesh/instances.json`: the nodes on this cache dir, running or recently
/// gone, so a session can tell its own other sessions apart from foreign peers. It is
/// local only and a convenience: nothing in it reaches the mesh, and no read or write
/// failure stops a node from starting or stopping.
fn registry_path(cache_dir: &Path) -> PathBuf {
    mesh_cache_dir(cache_dir).join("instances.json")
}

/// Files `row` under `instance_id`, replacing any row the id had, a tombstone included.
pub(crate) fn register(cache_dir: &Path, instance_id: &str, row: InstanceRow) {
    update(cache_dir, |rows| {
        rows.insert(instance_id.to_string(), row);
    });
}

/// Marks the row of `instance_id` gone, keeping it as a tombstone; a row already gone
/// keeps the time it went.
pub(crate) fn unregister(cache_dir: &Path, instance_id: &str) {
    let now = SystemTime::now();
    update(cache_dir, |rows| {
        if let Some(row) = rows.get_mut(instance_id) {
            row.gone_at.get_or_insert(now);
        }
    });
}

/// The registry's rows by the destination each serves, split into the sessions still
/// running and the tombstones of those that have gone.
#[derive(Debug, Default)]
pub(crate) struct Sessions {
    pub running: HashMap<String, InstanceRow>,
    pub gone: HashMap<String, InstanceRow>,
}

impl Sessions {
    /// The name each session runs under, by the destination it serves: a running
    /// session's over a gone one's.
    pub(crate) fn names(&self) -> HashMap<String, String> {
        let mut names: HashMap<String, String> = self
            .gone
            .iter()
            .map(|(destination, row)| (destination.clone(), row.session.clone()))
            .collect();
        names.extend(
            self.running
                .iter()
                .map(|(destination, row)| (destination.clone(), row.session.clone())),
        );
        names
    }

    /// The names the running sessions go by, in no particular order.
    pub(crate) fn running_names(&self) -> Vec<&str> {
        self.running
            .values()
            .map(|row| row.session.as_str())
            .collect()
    }
}

/// The name each of your sessions on this cache dir runs under, by the destination it
/// serves: a running session's over a gone one's.
pub(crate) fn session_names(cache_dir: &Path) -> HashMap<String, String> {
    by_destination(cache_dir).names()
}

/// The rows whose node still runs, by the destination each serves. A tombstone is never
/// among them.
pub(crate) fn live(cache_dir: &Path) -> HashMap<String, InstanceRow> {
    by_destination(cache_dir).running
}

/// Every row by the destination it serves, running or gone. A registry that cannot be
/// used reads as empty, with a warning, and is left for the next write to deal with; one
/// an older Coyote wrote is cache this build replaces, so it reads as empty with a debug
/// line only.
pub(crate) fn by_destination(cache_dir: &Path) -> Sessions {
    #[cfg(all(test, unix))]
    REGISTRY_READS.with(|reads| reads.set(reads.get() + 1));
    let path = registry_path(cache_dir);
    match read_judged_rows(&path, SystemTime::now()) {
        Ok(rows) => {
            let mut sessions = Sessions::default();
            for row in rows.into_values() {
                match row.gone_at {
                    None => {
                        sessions.running.insert(row.destination.clone(), row);
                    }
                    // Of two tombstones at one destination the one that went last names it.
                    Some(gone_at) => {
                        let newer = sessions
                            .gone
                            .get(&row.destination)
                            .is_none_or(|kept| kept.gone_at < Some(gone_at));
                        if newer {
                            sessions.gone.insert(row.destination.clone(), row);
                        }
                    }
                }
            }
            sessions
        }
        Err(RegistryRead::Older(found)) => {
            debug!("{}", older_registry(&path, found));
            Sessions::default()
        }
        Err(RegistryRead::Version(found)) => {
            warn!(
                "{} Until then `.mesh people list` and `mesh__peers` name none of your sessions.",
                refusal(&path, found)
            );
            Sessions::default()
        }
        Err(RegistryRead::Corrupt { cause, error }) => {
            warn!(
                "Mesh instance registry '{}' {} ({}). `.mesh people list` and `mesh__peers` name none of your sessions until the next `.mesh on` moves the file aside.",
                path.display(),
                redact_hashes(&cause),
                redact_hashes(&error)
            );
            Sessions::default()
        }
    }
}

#[cfg(all(test, unix))]
thread_local! {
    /// How many registry reads `by_destination` has made on this thread, so a test can
    /// pin how many one caller costs. Counted per thread because tests running beside
    /// the one counting read registries of their own. The code being counted must
    /// therefore run on the calling thread, not on a spawned one.
    static REGISTRY_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(all(test, unix))]
pub(crate) fn registry_reads() -> usize {
    REGISTRY_READS.with(std::cell::Cell::get)
}

/// What the registry says of the session that runs, or ran, an instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InstanceSession {
    /// Its node is still running, under this session name.
    Running(String),
    /// Its node stopped, or its process has gone, and its tombstone is not yet
    /// `PEER_TTL` old.
    Gone(String),
}

/// Every row the registry holds, running or a tombstone, by instance id. A registry that
/// cannot be read names none, logged at debug level; `by_destination` warns about it
/// where the sessions are listed.
pub(crate) fn sessions_by_instance(cache_dir: &Path) -> HashMap<String, InstanceSession> {
    try_sessions_by_instance(cache_dir).unwrap_or_else(|unreadable| {
        debug!("{}", redact_hashes(&unreadable));
        HashMap::new()
    })
}

/// `sessions_by_instance` that tells a registry which cannot be read, for whatever
/// reason, apart from an empty one: the `Err` says why, in a sentence fit for a log.
pub(crate) fn try_sessions_by_instance(
    cache_dir: &Path,
) -> Result<HashMap<String, InstanceSession>, String> {
    let path = registry_path(cache_dir);
    let rows = match read_judged_rows(&path, SystemTime::now()) {
        Ok(rows) => rows,
        Err(RegistryRead::Older(found)) => return Err(older_registry(&path, found)),
        Err(RegistryRead::Version(found)) => return Err(refusal(&path, found)),
        Err(RegistryRead::Corrupt { cause, error }) => {
            return Err(format!(
                "Mesh instance registry '{}' {} ({}), so no session is named",
                path.display(),
                redact_hashes(&cause),
                redact_hashes(&error)
            ));
        }
    };
    Ok(rows
        .into_iter()
        .map(|(instance_id, row)| {
            let session = if row.gone_at.is_some() {
                InstanceSession::Gone(row.session)
            } else {
                InstanceSession::Running(row.session)
            };
            (instance_id, session)
        })
        .collect())
}

/// Applies `change` to the judged rows under the registry's lock and writes the result,
/// which files a tombstone for every row whose process has gone and drops every
/// tombstone `PEER_TTL` old. A failure is only warned about.
fn update(cache_dir: &Path, change: impl FnOnce(&mut BTreeMap<String, InstanceRow>)) {
    let path = registry_path(cache_dir);
    if let Err(err) = rewrite(&path, change) {
        warn!(
            "Mesh instance registry '{}' was not updated ({}). `.mesh people list` and `mesh__peers` may not name your sessions on this computer until each one runs `.mesh on` again; nothing else reads this file.",
            path.display(),
            redact_hashes(&format!("{err:#}"))
        );
    }
}

fn rewrite(path: &Path, change: impl FnOnce(&mut BTreeMap<String, InstanceRow>)) -> Result<()> {
    let _held = acquire_mesh_lock(
        &path.with_added_extension("lock"),
        "mesh instance registry",
        EXCLUSIVE_LOCK_WAIT,
    )?;
    let mut rows = match read_judged_rows(path, SystemTime::now()) {
        Ok(rows) => rows,
        Err(RegistryRead::Older(found)) => {
            set_aside_older(path, found);
            BTreeMap::new()
        }
        Err(RegistryRead::Version(found)) => return Err(anyhow!(refusal(path, found))),
        Err(RegistryRead::Corrupt { cause, error }) => {
            set_aside_corrupt(path, &cause, &error);
            BTreeMap::new()
        }
    };
    change(&mut rows);
    let file = InstancesFile {
        version: INSTANCES_VERSION,
        instances: rows,
    };
    let json =
        serde_json::to_vec(&file).context("Failed to serialize the mesh instance registry")?;
    write_atomically(path, &json)
}

fn refusal(path: &Path, found: u64) -> String {
    INSTANCES_STORE.version_refusal(path, None, found)
}

enum RegistryRead {
    /// A version below `INSTANCES_VERSION`: an earlier Coyote's registry, which the next
    /// write sets aside and starts afresh.
    Older(u64),
    /// A version above `INSTANCES_VERSION`: a newer Coyote's registry, never overwritten.
    Version(u64),
    /// `cause` says in plain words what is wrong with the file; `error` is the parser's
    /// own account.
    Corrupt { cause: String, error: String },
}

/// The rows at `path` as of `now`: a row whose process is gone reads as a tombstone gone
/// at `now`, judged on one process-table refresh over the rows not already gone, and a
/// tombstone `PEER_TTL` old is dropped; a missing file has none. A row stamped without a
/// start time stays running while its pid is in use, since it cannot be told from the
/// process that filed it.
fn read_judged_rows(
    path: &Path,
    now: SystemTime,
) -> Result<BTreeMap<String, InstanceRow>, RegistryRead> {
    let mut rows = read_rows(path)?;
    let stamps: Vec<ProcessStamp> = rows
        .values()
        .filter(|row| row.gone_at.is_none())
        .map(|row| row.process)
        .collect();
    if !stamps.is_empty() {
        let alive = ProcessStamp::alive_or_start_unknown_set(&stamps);
        for row in rows.values_mut() {
            if row.gone_at.is_none() && !alive.contains(&row.process) {
                row.gone_at = Some(now);
            }
        }
    }
    rows.retain(|_, row| {
        !row.gone_at
            .is_some_and(|gone_at| tombstone_expired(gone_at, now))
    });
    Ok(rows)
}

/// A `gone_at` in the future (the clock stepped back) reads as just gone, not as expired.
fn tombstone_expired(gone_at: SystemTime, now: SystemTime) -> bool {
    now.duration_since(gone_at).unwrap_or_default() >= PEER_TTL
}

/// Every row at `path` as filed; a missing file has none.
fn read_rows(path: &Path) -> Result<BTreeMap<String, InstanceRow>, RegistryRead> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(err) => {
            return Err(RegistryRead::Corrupt {
                cause: "could not be read".to_string(),
                error: err.to_string(),
            });
        }
    };
    Ok(parse_instances(&bytes)?.instances)
}

/// Judges a file by its version before its shape, so a file from another layout is
/// refused or set aside by its version rather than as corrupt for whatever field that
/// layout added or dropped.
fn parse_instances(bytes: &[u8]) -> Result<InstancesFile, RegistryRead> {
    INSTANCES_STORE
        .decode_versioned(bytes, Format::Json)
        .map_err(|undecoded| match undecoded {
            Undecoded::Unversioned(error) => RegistryRead::Corrupt {
                cause: INSTANCES_STORE.unversioned_cause(),
                error,
            },
            Undecoded::Version(found) if found < INSTANCES_VERSION => RegistryRead::Older(found),
            Undecoded::Version(found) => RegistryRead::Version(found),
            Undecoded::Malformed(error) => RegistryRead::Corrupt {
                cause: INSTANCES_STORE.malformed_cause(),
                error,
            },
        })
}

/// Where a registry an older Coyote wrote is moved: `instances.json.v<found>`.
fn older_path(path: &Path, found: u64) -> PathBuf {
    path.with_extension(format!("json.v{found}"))
}

fn older_registry(path: &Path, found: u64) -> String {
    format!(
        "Mesh instance registry '{}' is version {found}, written by an earlier Coyote; this one writes version {INSTANCES_VERSION}, so it names no session until the next write (such as `.mesh on`) sets the file aside as '{}' and starts afresh",
        path.display(),
        older_path(path, found).display()
    )
}

/// Moves a registry an older Coyote wrote to `older_path` (replacing any earlier one), so
/// the write that found it starts a fresh one. The file is cache: sessions re-register as
/// each runs `.mesh on` under this build, so this is logged at debug level only.
fn set_aside_older(path: &Path, found: u64) {
    let aside = older_path(path, found);
    debug!(
        "Mesh instance registry '{}' is version {found}, written by an earlier Coyote; moving it to '{}' and starting afresh at version {INSTANCES_VERSION}",
        path.display(),
        aside.display()
    );
    if let Err(err) = fs::rename(path, &aside) {
        debug!(
            "Mesh instance registry '{}' could not be moved to '{}' ({}), so it is replaced in place",
            path.display(),
            aside.display(),
            redact_hashes(&err.to_string())
        );
    }
}

/// Warns about a registry that cannot be used and renames it to `<path>.corrupt`
/// (replacing any earlier one), so the write that found it starts a fresh one.
fn set_aside_corrupt(path: &Path, cause: &str, error: &str) {
    let aside = path.with_extension("json.corrupt");
    warn!(
        "Mesh instance registry '{}' {} ({}). Starting it afresh, so `.mesh people list` and `mesh__peers` name your other running sessions only once each runs `.mesh on` again. Nothing else needs to be done; delete '{}' once you no longer need it.",
        path.display(),
        redact_hashes(cause),
        redact_hashes(error),
        aside.display()
    );
    if let Err(err) = fs::rename(path, &aside) {
        warn!(
            "Mesh instance registry '{}' could not be moved to '{}' ({}), so it is replaced in place. Remove the file at '{}' if this warning repeats.",
            path.display(),
            aside.display(),
            redact_hashes(&err.to_string()),
            path.display()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::TempDir;
    use super::*;
    use crate::testing::{install_log_collector, warn_snapshot};

    const ID_A: &str = "0123456789abcdef0123456789abcdef";
    const ID_B: &str = "fedcba9876543210fedcba9876543210";

    /// A pid no process can hold on the hosts the tests run on.
    const DEAD_PID: u32 = u32::MAX;

    fn row(destination: &str, session: &str) -> InstanceRow {
        InstanceRow::started_now(
            destination.to_string(),
            session.to_string(),
            Some("coder".to_string()),
        )
    }

    fn written(tmp: &TempDir) -> InstancesFile {
        serde_json::from_slice(&fs::read(registry_path(&tmp.path)).unwrap()).unwrap()
    }

    fn write_raw(tmp: &TempDir, bytes: &[u8]) -> PathBuf {
        let path = registry_path(&tmp.path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn the_registry_is_instances_json_under_the_mesh_cache() {
        let tmp = TempDir::new("instances-path");
        assert_eq!(
            registry_path(&tmp.path),
            tmp.path.join("mesh").join("instances.json")
        );
    }

    #[test]
    fn a_registered_row_reads_back_by_its_destination() {
        let tmp = TempDir::new("instances-register");
        let filed = row(&"aa".repeat(16), "temp");

        register(&tmp.path, ID_A, filed.clone());

        assert_eq!(live(&tmp.path).get(&"aa".repeat(16)), Some(&filed));
        let file = written(&tmp);
        assert_eq!(file.version, INSTANCES_VERSION);
        assert_eq!(file.instances.get(ID_A), Some(&filed));
    }

    #[test]
    fn unregister_keeps_the_row_as_a_tombstone_that_is_never_live() {
        let tmp = TempDir::new("instances-unregister");
        let filed = row(&"aa".repeat(16), "temp");
        register(&tmp.path, ID_A, filed.clone());
        let before = SystemTime::now();

        unregister(&tmp.path, ID_A);

        assert!(live(&tmp.path).is_empty());
        let tombstone = written(&tmp).instances[ID_A].clone();
        let gone_at = tombstone
            .gone_at
            .expect("the row is kept with its gone time");
        assert!(gone_at >= before, "{gone_at:?} before {before:?}");
        assert_eq!(
            InstanceRow {
                gone_at: None,
                ..tombstone
            },
            filed
        );
        let sessions = by_destination(&tmp.path);
        assert!(sessions.running.is_empty());
        assert_eq!(sessions.gone[&"aa".repeat(16)].session, "temp");
        assert_eq!(
            sessions_by_instance(&tmp.path).get(ID_A),
            Some(&InstanceSession::Gone("temp".to_string()))
        );

        unregister(&tmp.path, ID_A);
        assert_eq!(
            written(&tmp).instances[ID_A].gone_at,
            Some(gone_at),
            "a second stop keeps the time the row went"
        );
    }

    /// A node that joins again under the same instance id replaces its tombstone.
    #[test]
    fn registering_over_a_tombstone_makes_the_row_live_again() {
        let tmp = TempDir::new("instances-revive");
        register(&tmp.path, ID_A, row(&"aa".repeat(16), "temp"));
        unregister(&tmp.path, ID_A);

        register(&tmp.path, ID_A, row(&"aa".repeat(16), "temp"));

        assert_eq!(live(&tmp.path)[&"aa".repeat(16)].session, "temp");
        assert!(by_destination(&tmp.path).gone.is_empty());
        assert_eq!(written(&tmp).instances[ID_A].gone_at, None);
    }

    /// A tombstone is pruned once it is `PEER_TTL` old: a read no longer names it, and the
    /// next write drops it. One just under the age, or stamped in the future, stays.
    #[test]
    fn a_tombstone_peer_ttl_old_is_pruned_on_read_and_dropped_by_the_next_write() {
        let tmp = TempDir::new("instances-tombstone-ttl");
        let now = SystemTime::now();
        let gone = |destination: &str, session: &str, gone_at| InstanceRow {
            gone_at: Some(gone_at),
            ..row(destination, session)
        };
        let expired_id = "11".repeat(16);
        let fresh_id = "22".repeat(16);
        let future_id = "33".repeat(16);
        let file = InstancesFile {
            version: INSTANCES_VERSION,
            instances: BTreeMap::from([
                (
                    expired_id.clone(),
                    gone(&"e1".repeat(16), "expired", now - PEER_TTL),
                ),
                (
                    fresh_id.clone(),
                    gone(
                        &"f1".repeat(16),
                        "fresh",
                        now - PEER_TTL + std::time::Duration::from_secs(60),
                    ),
                ),
                (
                    future_id.clone(),
                    gone(
                        &"f2".repeat(16),
                        "future",
                        now + std::time::Duration::from_secs(60),
                    ),
                ),
            ]),
        };
        write_raw(&tmp, &serde_json::to_vec(&file).unwrap());

        let sessions = sessions_by_instance(&tmp.path);
        assert_eq!(sessions.get(&expired_id), None, "{sessions:?}");
        assert_eq!(
            sessions.get(&fresh_id),
            Some(&InstanceSession::Gone("fresh".to_string()))
        );
        assert_eq!(
            sessions.get(&future_id),
            Some(&InstanceSession::Gone("future".to_string()))
        );
        assert!(
            !by_destination(&tmp.path)
                .gone
                .contains_key(&"e1".repeat(16))
        );

        register(&tmp.path, ID_A, row(&"aa".repeat(16), "temp"));

        let instances = written(&tmp).instances;
        assert!(
            !instances.contains_key(&expired_id),
            "{:?}",
            instances.keys()
        );
        assert!(instances.contains_key(&fresh_id));
        assert!(instances.contains_key(&future_id));
    }

    /// `.mesh off` in a session that keeps running: the process is alive, the row is not.
    #[test]
    fn a_tombstone_whose_process_still_runs_reads_gone() {
        let tmp = TempDir::new("instances-off-but-running");
        register(&tmp.path, ID_A, row(&"aa".repeat(16), "a"));
        register(&tmp.path, ID_B, row(&"bb".repeat(16), "b"));

        unregister(&tmp.path, ID_A);

        let sessions = by_destination(&tmp.path);
        assert_eq!(
            sessions.running.keys().collect::<Vec<_>>(),
            [&"bb".repeat(16)]
        );
        assert_eq!(sessions.gone.keys().collect::<Vec<_>>(), [&"aa".repeat(16)]);
        assert_eq!(
            sessions_by_instance(&tmp.path).get(ID_A),
            Some(&InstanceSession::Gone("a".to_string()))
        );
    }

    /// Two tombstones at one destination: the session that went last names it, whatever
    /// order their instance ids sort in.
    #[test]
    fn of_two_tombstones_at_one_destination_the_latest_names_it() {
        let tmp = TempDir::new("instances-two-tombstones");
        let now = SystemTime::now();
        let gone = |session: &str, ago: u64| InstanceRow {
            gone_at: Some(now - std::time::Duration::from_secs(ago)),
            ..row(&"aa".repeat(16), session)
        };
        let file = InstancesFile {
            version: INSTANCES_VERSION,
            instances: BTreeMap::from([
                (ID_A.to_string(), gone("later", 10)),
                (ID_B.to_string(), gone("earlier", 60)),
            ]),
        };
        write_raw(&tmp, &serde_json::to_vec(&file).unwrap());

        assert_eq!(
            by_destination(&tmp.path).gone[&"aa".repeat(16)].session,
            "later"
        );
    }

    #[test]
    fn two_instances_are_filed_side_by_side() {
        let tmp = TempDir::new("instances-two");

        register(&tmp.path, ID_A, row(&"aa".repeat(16), "a"));
        register(&tmp.path, ID_B, row(&"bb".repeat(16), "temp"));

        let rows = live(&tmp.path);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[&"aa".repeat(16)].session, "a");
        assert_eq!(rows[&"bb".repeat(16)].session, "temp");
        assert_eq!(written(&tmp).instances.len(), 2);
    }

    #[test]
    fn a_row_whose_process_is_gone_reads_gone_and_the_next_write_files_its_tombstone() {
        assert!(
            !ProcessStamp::pid_exists(DEAD_PID),
            "pid {DEAD_PID} is in use"
        );
        let tmp = TempDir::new("instances-dead-pid");
        let dead = InstanceRow {
            process: ProcessStamp {
                pid: DEAD_PID,
                start: 0,
            },
            ..row(&"dd".repeat(16), "gone")
        };
        let file = InstancesFile {
            version: INSTANCES_VERSION,
            instances: BTreeMap::from([(ID_B.to_string(), dead)]),
        };
        write_raw(&tmp, &serde_json::to_vec(&file).unwrap());

        assert!(live(&tmp.path).is_empty(), "a dead row is not live");
        assert_eq!(
            by_destination(&tmp.path).gone[&"dd".repeat(16)].session,
            "gone"
        );
        assert!(
            written(&tmp).instances[ID_B].gone_at.is_none(),
            "a read leaves the file alone"
        );

        let before = SystemTime::now();
        register(&tmp.path, ID_A, row(&"aa".repeat(16), "temp"));

        let instances = written(&tmp).instances;
        let gone_at = instances[ID_B]
            .gone_at
            .expect("the write files the dead row as a tombstone");
        assert!(gone_at >= before, "{gone_at:?} before {before:?}");
        assert!(instances.contains_key(ID_A));
    }

    #[test]
    fn sessions_by_instance_names_every_filed_row_and_whether_it_still_runs() {
        let tmp = TempDir::new("instances-sessions");
        assert!(sessions_by_instance(&tmp.path).is_empty());
        let dead = InstanceRow {
            process: ProcessStamp {
                pid: DEAD_PID,
                start: 0,
            },
            ..row(&"dd".repeat(16), "gone")
        };
        let file = InstancesFile {
            version: INSTANCES_VERSION,
            instances: BTreeMap::from([
                (ID_A.to_string(), row(&"aa".repeat(16), "a")),
                (ID_B.to_string(), dead),
            ]),
        };
        write_raw(&tmp, &serde_json::to_vec(&file).unwrap());

        let sessions = sessions_by_instance(&tmp.path);

        assert_eq!(
            sessions.get(ID_A),
            Some(&InstanceSession::Running("a".to_string()))
        );
        assert_eq!(
            sessions.get(ID_B),
            Some(&InstanceSession::Gone("gone".to_string()))
        );
        assert_eq!(sessions.len(), 2);
    }

    mod instances_stamp_tests {
        use super::*;
        use crate::utils::process::alive_set_calls;

        /// The pid is this test's own, so it is in use; only the start time says the
        /// row was filed by an earlier process that held it.
        #[test]
        fn a_live_pid_with_another_start_time_is_pruned() {
            let current = ProcessStamp::current();
            let tmp = TempDir::new("instances-recycled-pid");
            let recycled = InstanceRow {
                process: ProcessStamp {
                    pid: current.pid,
                    start: current.start + 1,
                },
                ..row(&"dd".repeat(16), "recycled")
            };
            let file = InstancesFile {
                version: INSTANCES_VERSION,
                instances: BTreeMap::from([(ID_B.to_string(), recycled)]),
            };
            write_raw(&tmp, &serde_json::to_vec(&file).unwrap());

            assert!(live(&tmp.path).is_empty());
        }

        #[test]
        fn one_read_looks_the_process_table_up_once() {
            let tmp = TempDir::new("instances-one-lookup");
            register(&tmp.path, ID_A, row(&"aa".repeat(16), "a"));
            register(&tmp.path, ID_B, row(&"bb".repeat(16), "b"));

            let before = alive_set_calls();
            let rows = live(&tmp.path);

            assert_eq!(alive_set_calls() - before, 1);
            assert_eq!(rows.len(), 2);
        }

        mod start_unknown_tests {
            use super::*;

            /// A row filed without a start time under a pid in use is kept, and each
            /// read still costs one process-table refresh.
            #[test]
            fn a_live_pid_stamped_start_zero_is_kept_on_one_refresh_per_read() {
                let tmp = TempDir::new("instances-start-unknown");
                let unknown = InstanceRow {
                    process: ProcessStamp {
                        pid: std::process::id(),
                        start: 0,
                    },
                    ..row(&"dd".repeat(16), "unknown")
                };
                let file = InstancesFile {
                    version: INSTANCES_VERSION,
                    instances: BTreeMap::from([(ID_B.to_string(), unknown)]),
                };
                write_raw(&tmp, &serde_json::to_vec(&file).unwrap());
                register(&tmp.path, ID_A, row(&"aa".repeat(16), "a"));

                for _ in 0..2 {
                    let before = alive_set_calls();
                    let rows = live(&tmp.path);
                    assert_eq!(alive_set_calls() - before, 1);
                    assert_eq!(rows.len(), 2, "{rows:?}");
                }
            }
        }
    }

    #[test]
    fn a_newer_version_is_refused_and_left_as_it_was() {
        install_log_collector();
        let tmp = TempDir::new("instances-version");
        let bytes = br#"{"version":3,"instances":{}}"#;
        let path = write_raw(&tmp, bytes);

        register(&tmp.path, ID_A, row(&"aa".repeat(16), "temp"));

        assert_eq!(
            fs::read(&path).unwrap(),
            bytes,
            "a refused file is not overwritten"
        );
        assert!(!path.with_extension("json.corrupt").exists());
        assert!(live(&tmp.path).is_empty());
        let path_text = path.display().to_string();
        let warns = warn_snapshot();
        assert!(
            warns.iter().any(|message| message.contains(&path_text)
                && message.contains("is version 3 but this Coyote writes version 2")
                && message.contains("A newer Coyote wrote it")
                && message.contains("was not updated")),
            "no refusal names {path_text}; captured: {warns:#?}"
        );
    }

    /// A registry an earlier Coyote wrote (version 1, before tombstones) reads as empty
    /// with a debug line, not a warning, and the next write moves it to
    /// `instances.json.v1` and files the new row, so name addressing works at once.
    #[test]
    fn an_older_version_is_set_aside_with_a_debug_line_and_the_next_write_starts_afresh() {
        install_log_collector();
        let tmp = TempDir::new("instances-older");
        let bytes = br#"{"version":1,"instances":{"0123456789abcdef0123456789abcdef":{"destination":"aa","session":"old","agent":null,"process":{"pid":1,"start":0},"started":{"secs_since_epoch":0,"nanos_since_epoch":0}}}}"#;
        let path = write_raw(&tmp, bytes);
        let path_text = path.display().to_string();

        assert!(live(&tmp.path).is_empty());
        assert!(sessions_by_instance(&tmp.path).is_empty());
        assert!(path.exists(), "a read does not move the file");
        let debugs = crate::testing::debug_snapshot();
        assert!(
            debugs.iter().any(|message| message.contains(&path_text)
                && message.contains("names no session until the next write")),
            "a read logs why it names no session: {debugs:#?}"
        );
        let destination = "bb".repeat(16);
        register(&tmp.path, ID_A, row(&destination, "temp"));

        let aside = path.with_extension("json.v1");
        assert_eq!(
            fs::read(&aside).unwrap(),
            bytes,
            "the old file is kept aside"
        );
        assert!(!path.with_extension("json.corrupt").exists());
        let file = written(&tmp);
        assert_eq!(file.version, INSTANCES_VERSION);
        assert_eq!(file.instances.len(), 1, "only the new row is filed");
        assert!(live(&tmp.path).contains_key(&destination));
        assert!(
            !warn_snapshot()
                .iter()
                .any(|message| message.contains(&path_text)),
            "an older registry is cache replaced quietly"
        );
        let debugs = crate::testing::debug_snapshot();
        assert!(
            debugs.iter().any(|message| message.contains(&path_text)
                && message.contains("is version 1, written by an earlier Coyote")
                && message.contains("moving it to")),
            "no debug line names {path_text}; captured: {debugs:#?}"
        );
    }

    #[test]
    fn a_corrupt_registry_is_set_aside_and_started_afresh() {
        install_log_collector();
        let tmp = TempDir::new("instances-corrupt");
        let path = write_raw(&tmp, b"{not json");

        assert!(live(&tmp.path).is_empty());
        assert!(path.exists(), "a read does not move the file");

        register(&tmp.path, ID_A, row(&"aa".repeat(16), "temp"));

        let aside = path.with_extension("json.corrupt");
        assert_eq!(fs::read(&aside).unwrap(), b"{not json");
        assert!(written(&tmp).instances.contains_key(ID_A));
        let path_text = path.display().to_string();
        let warns = warn_snapshot();
        assert!(
            warns.iter().any(|message| message.contains(&path_text)
                && message.contains(&INSTANCES_STORE.unversioned_cause())
                && message.contains("Starting it afresh")),
            "no warning names {path_text}; captured: {warns:#?}"
        );
    }

    /// When `instances.json.corrupt` cannot be replaced, here by a directory that is not
    /// empty, the write warns that it replaces the registry in place and still files the row.
    #[test]
    fn a_corrupt_registry_that_cannot_be_moved_aside_is_replaced_in_place() {
        install_log_collector();
        let tmp = TempDir::new("instances-corrupt-stuck");
        let path = write_raw(&tmp, b"{not json");
        let aside = path.with_extension("json.corrupt");
        fs::create_dir_all(aside.join("kept")).unwrap();
        fs::write(aside.join("kept").join("file"), b"kept").unwrap();
        let err = redact_hashes(&fs::rename(&path, &aside).unwrap_err().to_string());

        assert!(live(&tmp.path).is_empty());
        register(&tmp.path, ID_A, row(&"aa".repeat(16), "temp"));

        assert_eq!(
            lines_naming(warn_snapshot(), &path),
            vec![
                "Mesh instance registry '{path}' has no readable `version` field, so its shape is unknown; this Coyote writes version 2 (key must be a string at line 1 column 2). `.mesh people list` and `mesh__peers` name none of your sessions until the next `.mesh on` moves the file aside.".to_string(),
                "Mesh instance registry '{path}' has no readable `version` field, so its shape is unknown; this Coyote writes version 2 (key must be a string at line 1 column 2). Starting it afresh, so `.mesh people list` and `mesh__peers` name your other running sessions only once each runs `.mesh on` again. Nothing else needs to be done; delete '{path}.corrupt' once you no longer need it.".to_string(),
                format!(
                    "Mesh instance registry '{{path}}' could not be moved to '{{path}}.corrupt' ({err}), so it is replaced in place. Remove the file at '{{path}}' if this warning repeats."
                ),
            ]
        );
        let file = written(&tmp);
        assert_eq!(file.version, INSTANCES_VERSION);
        assert_eq!(
            file.instances.keys().collect::<Vec<_>>(),
            vec![ID_A],
            "the registry is replaced in place"
        );
        assert_eq!(
            fs::read(aside.join("kept").join("file")).unwrap(),
            b"kept",
            "the directory in the way is left as it was"
        );
    }

    /// When `instances.json.v1` cannot be replaced, here by a directory that is not
    /// empty, the write logs at debug level only that it replaces the registry in place.
    #[test]
    fn an_older_registry_that_cannot_be_moved_aside_is_replaced_in_place() {
        install_log_collector();
        let tmp = TempDir::new("instances-older-stuck");
        let path = write_raw(&tmp, br#"{"version":1,"instances":{}}"#);
        let aside = path.with_extension("json.v1");
        fs::create_dir_all(aside.join("kept")).unwrap();
        fs::write(aside.join("kept").join("file"), b"kept").unwrap();
        let err = redact_hashes(&fs::rename(&path, &aside).unwrap_err().to_string());

        register(&tmp.path, ID_A, row(&"aa".repeat(16), "temp"));

        assert_eq!(
            lines_naming(crate::testing::debug_snapshot(), &path),
            vec![
                "Mesh instance registry '{path}' is version 1, written by an earlier Coyote; moving it to '{path}.v1' and starting afresh at version 2".to_string(),
                format!(
                    "Mesh instance registry '{{path}}' could not be moved to '{{path}}.v1' ({err}), so it is replaced in place"
                ),
            ]
        );
        assert_eq!(
            lines_naming(warn_snapshot(), &path),
            Vec::<String>::new(),
            "an older registry is replaced quietly"
        );
        let file = written(&tmp);
        assert_eq!(file.version, INSTANCES_VERSION);
        assert_eq!(
            file.instances.keys().collect::<Vec<_>>(),
            vec![ID_A],
            "only the new row is filed"
        );
        assert_eq!(
            fs::read(aside.join("kept").join("file")).unwrap(),
            b"kept",
            "the directory in the way is left as it was"
        );
    }

    /// Every line logged about the registry at `path`, `{path}` standing for it.
    fn lines_naming(lines: Vec<String>, path: &Path) -> Vec<String> {
        let path_text = path.display().to_string();
        let start = format!("Mesh instance registry '{path_text}' ");
        lines
            .into_iter()
            .filter(|line| line.starts_with(&start))
            .map(|line| line.replace(&path_text, "{path}"))
            .collect()
    }

    /// What each reader of a registry holding `bytes` says of it, `{path}` standing for
    /// the registry: the error `try_sessions_by_instance` gives, then what
    /// `by_destination` warns or logs at debug level, then what the next write warns or
    /// logs, then the files the registry's directory holds after that write.
    fn what_is_said(tag: &str, bytes: &[u8]) -> Vec<String> {
        install_log_collector();
        let tmp = TempDir::new(tag);
        let path = write_raw(&tmp, bytes);

        let read = try_sessions_by_instance(&tmp.path).unwrap_err();
        let mut said = vec![format!(
            "read: {}",
            read.replace(&path.display().to_string(), "{path}")
        )];
        assert!(live(&tmp.path).is_empty());
        assert_eq!(
            fs::read(&path).unwrap(),
            bytes,
            "a read does not move the file"
        );
        let warns_before = lines_naming(warn_snapshot(), &path);
        let debugs_before = lines_naming(crate::testing::debug_snapshot(), &path);
        said.extend(
            warns_before
                .iter()
                .map(|line| format!("listing warns: {line}")),
        );
        said.extend(
            debugs_before
                .iter()
                .map(|line| format!("listing debug: {line}")),
        );

        register(&tmp.path, ID_A, row(&"aa".repeat(16), "temp"));

        let warns = lines_naming(warn_snapshot(), &path);
        let debugs = lines_naming(crate::testing::debug_snapshot(), &path);
        said.extend(
            warns[warns_before.len()..]
                .iter()
                .map(|line| format!("write warns: {line}")),
        );
        said.extend(
            debugs[debugs_before.len()..]
                .iter()
                .map(|line| format!("write debug: {line}")),
        );
        let mut files: Vec<String> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        files.sort();
        said.push(format!("files: {}", files.join(" ")));
        said
    }

    /// What `what_is_said` reports of a registry the next write sets aside as corrupt,
    /// for `what` (the cause and the parser's error in brackets).
    fn set_aside_as_corrupt(what: &str) -> Vec<String> {
        vec![
            format!("read: Mesh instance registry '{{path}}' {what}, so no session is named"),
            format!(
                "listing warns: Mesh instance registry '{{path}}' {what}. `.mesh people list` and `mesh__peers` name none of your sessions until the next `.mesh on` moves the file aside."
            ),
            format!(
                "write warns: Mesh instance registry '{{path}}' {what}. Starting it afresh, so `.mesh people list` and `mesh__peers` name your other running sessions only once each runs `.mesh on` again. Nothing else needs to be done; delete '{{path}}.corrupt' once you no longer need it."
            ),
            "files: instances.json instances.json.corrupt instances.json.lock".to_string(),
        ]
    }

    #[test]
    fn what_each_reader_says_of_an_unusable_registry_reads_in_full() {
        let unversioned = |err: &str| {
            set_aside_as_corrupt(&format!(
                "has no readable `version` field, so its shape is unknown; this Coyote writes version 2 ({err})"
            ))
        };
        let not_a_registry = |err: &str| {
            set_aside_as_corrupt(&format!("is not a version-2 instance registry ({err})"))
        };
        let newer = "Mesh instance registry '{path}' is version 3 but this Coyote writes version 2. A newer Coyote wrote it: upgrade Coyote to read it. It is cache: move the file aside to start fresh.";
        let older = "Mesh instance registry '{path}' is version 1, written by an earlier Coyote; this one writes version 2, so it names no session until the next write (such as `.mesh on`) sets the file aside as '{path}.v1' and starts afresh";
        for (tag, bytes, expected) in [
            (
                "instances-full-empty",
                b"".as_slice(),
                unversioned("EOF while parsing a value at line 1 column 0"),
            ),
            (
                "instances-full-unversioned",
                br#"{"instances":{}}"#,
                unversioned("missing field `version` at line 1 column 16"),
            ),
            (
                "instances-full-garbage",
                b"{not json",
                unversioned("key must be a string at line 1 column 2"),
            ),
            (
                "instances-full-older",
                br#"{"version":1,"instances":{}}"#,
                vec![
                    format!("read: {older}"),
                    format!("listing debug: {older}"),
                    "write debug: Mesh instance registry '{path}' is version 1, written by an earlier Coyote; moving it to '{path}.v1' and starting afresh at version 2".to_string(),
                    "files: instances.json instances.json.lock instances.json.v1".to_string(),
                ],
            ),
            (
                "instances-full-newer",
                br#"{"version":3,"instances":{}}"#,
                vec![
                    format!("read: {newer}"),
                    format!(
                        "listing warns: {newer} Until then `.mesh people list` and `mesh__peers` name none of your sessions."
                    ),
                    format!(
                        "write warns: Mesh instance registry '{{path}}' was not updated ({newer}). `.mesh people list` and `mesh__peers` may not name your sessions on this computer until each one runs `.mesh on` again; nothing else reads this file."
                    ),
                    "files: instances.json instances.json.lock".to_string(),
                ],
            ),
            (
                "instances-full-wrong-type",
                br#"{"version":2,"instances":[]}"#,
                not_a_registry("invalid type: sequence, expected a map at line 1 column 25"),
            ),
            (
                "instances-full-unknown-field",
                br#"{"version":2,"instances":{},"later":true}"#,
                not_a_registry(
                    "unknown field `later`, expected `version` or `instances` at line 1 column 35",
                ),
            ),
            (
                "instances-full-bad-row",
                br#"{"version":2,"instances":{"0123456789abcdef0123456789abcdef":{"destination":"aa"}}}"#,
                not_a_registry("missing field `session` at line 1 column 81"),
            ),
        ] {
            assert_eq!(what_is_said(tag, bytes), expected, "{tag}");
        }
    }

    #[test]
    fn a_registry_that_cannot_be_read_is_set_aside_naming_the_error() {
        install_log_collector();
        let tmp = TempDir::new("instances-full-unreadable");
        let path = registry_path(&tmp.path);
        fs::create_dir_all(&path).unwrap();
        let cause = fs::read(&path).unwrap_err();

        assert_eq!(
            try_sessions_by_instance(&tmp.path).unwrap_err(),
            format!(
                "Mesh instance registry '{}' could not be read ({cause}), so no session is named",
                path.display()
            )
        );
        assert!(live(&tmp.path).is_empty());
        register(&tmp.path, ID_A, row(&"aa".repeat(16), "temp"));

        assert!(path.with_extension("json.corrupt").is_dir());
        assert_eq!(
            lines_naming(warn_snapshot(), &path),
            [
                format!(
                    "Mesh instance registry '{{path}}' could not be read ({cause}). `.mesh people list` and `mesh__peers` name none of your sessions until the next `.mesh on` moves the file aside."
                ),
                format!(
                    "Mesh instance registry '{{path}}' could not be read ({cause}). Starting it afresh, so `.mesh people list` and `mesh__peers` name your other running sessions only once each runs `.mesh on` again. Nothing else needs to be done; delete '{{path}}.corrupt' once you no longer need it."
                ),
            ]
        );
    }

    #[test]
    fn a_missing_registry_names_no_session_and_a_read_creates_nothing() {
        let tmp = TempDir::new("instances-full-missing");

        assert!(try_sessions_by_instance(&tmp.path).unwrap().is_empty());
        assert!(live(&tmp.path).is_empty());
        assert!(!mesh_cache_dir(&tmp.path).exists());
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial(umask)]
    fn the_registry_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let _umask = crate::testing::UmaskGuard::zero();
        let tmp = TempDir::new("instances-owner-only");

        register(&tmp.path, ID_A, row(&"aa".repeat(16), "temp"));

        let mode = fs::metadata(registry_path(&tmp.path))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }
}
