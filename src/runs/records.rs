//! The Coyote-owned files of each run, in `runs/records/<run id>/`, and the
//! run id counter. Every file is owner-only and replaced atomically.

use super::model::{RunEnv, RunId, RunUsage};
use super::paths::RunsPaths;
use super::submit::EnvBase;
use crate::utils::fs::{
    EXCLUSIVE_LOCK_WAIT, ExclusiveLock, create_private_dir_all, write_private_atomic,
};
use anyhow::{Context, Result};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::io;
use std::path::{Path, PathBuf};

const META_FILE: &str = "meta.json";
const STDIN_FILE: &str = "stdin";
const USAGE_FILE: &str = "usage.json";
const KILLED_FILE: &str = "killed";
#[cfg(unix)]
const CHILD_PGID_FILE: &str = "child.pgid";
const FIRST_ID: u64 = 1;

/// What Coyote keeps about a run beside the engine's task: enough to show
/// it and to submit it again.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RunMeta {
    pub(crate) agent: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) prompt: Option<String>,
    /// The invocation's arguments without the run flags.
    pub(crate) argv: Vec<String>,
    pub(crate) cwd: PathBuf,
    pub(crate) label: Option<String>,
    pub(crate) after: Vec<RunId>,
    pub(crate) rerun_of: Option<RunId>,
    pub(crate) priority: i32,
    pub(crate) env: RunEnv,
    #[serde(default, skip_serializing_if = "EnvBase::is_submitter")]
    pub(crate) env_base: EnvBase,
    /// The process that submitted the run, so it can tell its own runs'
    /// notifications from others'.
    pub(crate) submitter_pid: u32,
    /// Set when a worker submitted the run on a requester's behalf.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) worker: Option<WorkerRunTag>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WorkerRunTag {
    pub(crate) task: String,
    pub(crate) requester_label: String,
}

fn records_dir(paths: &RunsPaths) -> PathBuf {
    paths.dir().join("records")
}

fn record_dir(paths: &RunsPaths, id: RunId) -> PathBuf {
    records_dir(paths).join(id.to_string())
}

fn next_id_file(paths: &RunsPaths) -> PathBuf {
    paths.dir().join("next-id")
}

/// The lock sits beside the counter rather than on it: the counter is
/// replaced by rename, which would leave a lock on the old file.
fn next_id_lock(paths: &RunsPaths) -> PathBuf {
    paths.dir().join("next-id.lock")
}

/// Takes the next run id. The counter only grows, so an id is never handed
/// out twice, even after its record is removed.
pub(crate) fn allocate_id(paths: &RunsPaths) -> Result<RunId> {
    let dir = paths.dir();
    create_private_dir_all(dir).with_context(|| format!("Failed to create '{}'", dir.display()))?;
    let _lock = ExclusiveLock::acquire(&next_id_lock(paths), "run id", EXCLUSIVE_LOCK_WAIT)?;
    let file = next_id_file(paths);
    let next = match std::fs::read_to_string(&file) {
        Ok(text) => text
            .trim()
            .parse()
            .with_context(|| format!("The run id counter '{}' is corrupt", file.display()))?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => FIRST_ID,
        Err(error) => {
            return Err(error).with_context(|| format!("Failed to read '{}'", file.display()));
        }
    };
    let after = next
        .checked_add(1)
        .with_context(|| format!("The run id counter '{}' is exhausted", file.display()))?;
    write_private_atomic(&file, after.to_string())
        .with_context(|| format!("Failed to write '{}'", file.display()))?;
    Ok(RunId(next))
}

pub(crate) fn write_meta(paths: &RunsPaths, id: RunId, meta: &RunMeta) -> Result<()> {
    write_record_file(paths, id, META_FILE, serde_json::to_vec_pretty(meta)?)
}

/// `None` when the run has no meta file.
pub(crate) fn read_meta(paths: &RunsPaths, id: RunId) -> Result<Option<RunMeta>> {
    read_json(&record_dir(paths, id).join(META_FILE))
}

/// The input piped to `coyote --run`, replayed into the run child.
pub(crate) fn write_stdin(paths: &RunsPaths, id: RunId, input: &[u8]) -> Result<()> {
    write_record_file(paths, id, STDIN_FILE, input)
}

pub(crate) fn read_stdin(paths: &RunsPaths, id: RunId) -> Result<Option<Vec<u8>>> {
    read_optional(&record_dir(paths, id).join(STDIN_FILE))
}

pub(crate) fn write_usage(paths: &RunsPaths, id: RunId, usage: &RunUsage) -> Result<()> {
    write_record_file(paths, id, USAGE_FILE, serde_json::to_vec_pretty(usage)?)
}

/// `None` until the run child has written it.
pub(crate) fn read_usage(paths: &RunsPaths, id: RunId) -> Result<Option<RunUsage>> {
    read_json(&record_dir(paths, id).join(USAGE_FILE))
}

/// Marks a run as killed by a user, so the exit code its wrapper reports
/// on the way out shows as `killed` rather than `failed`.
pub(crate) fn mark_killed(paths: &RunsPaths, id: RunId) -> Result<()> {
    write_record_file(paths, id, KILLED_FILE, "")
}

pub(crate) fn is_killed(paths: &RunsPaths, id: RunId) -> bool {
    record_dir(paths, id).join(KILLED_FILE).exists()
}

/// The process group of the run child, which the run's wrapper records
/// while the child is alive so a pause can stop the child itself.
#[cfg(unix)]
pub(crate) fn write_child_pgid(paths: &RunsPaths, id: RunId, pgid: u32) -> Result<()> {
    write_record_file(paths, id, CHILD_PGID_FILE, pgid.to_string())
}

#[cfg(unix)]
pub(crate) fn read_child_pgid(paths: &RunsPaths, id: RunId) -> Result<Option<u32>> {
    let file = record_dir(paths, id).join(CHILD_PGID_FILE);
    let Some(bytes) = read_optional(&file)? else {
        return Ok(None);
    };
    let pgid = String::from_utf8_lossy(&bytes)
        .trim()
        .parse()
        .with_context(|| format!("'{}' holds no process group id", file.display()))?;
    Ok(Some(pgid))
}

#[cfg(unix)]
pub(crate) fn remove_child_pgid(paths: &RunsPaths, id: RunId) -> Result<()> {
    let file = record_dir(paths, id).join(CHILD_PGID_FILE);
    ignore_missing(std::fs::remove_file(&file), &file)
}

/// Removes every file of the run. A run with no record is left as is.
pub(crate) fn remove(paths: &RunsPaths, id: RunId) -> Result<()> {
    let dir = record_dir(paths, id);
    ignore_missing(std::fs::remove_dir_all(&dir), &dir)
}

fn write_record_file(
    paths: &RunsPaths,
    id: RunId,
    name: &str,
    content: impl AsRef<[u8]>,
) -> Result<()> {
    let dir = record_dir(paths, id);
    create_private_dir_all(&dir)
        .with_context(|| format!("Failed to create '{}'", dir.display()))?;
    let file = dir.join(name);
    write_private_atomic(&file, content)
        .with_context(|| format!("Failed to write '{}'", file.display()))
}

fn read_optional(file: &Path) -> Result<Option<Vec<u8>>> {
    match std::fs::read(file) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("Failed to read '{}'", file.display())),
    }
}

fn read_json<T: DeserializeOwned>(file: &Path) -> Result<Option<T>> {
    read_optional(file)?
        .map(|bytes| {
            serde_json::from_slice(&bytes)
                .with_context(|| format!("Failed to parse '{}'", file.display()))
        })
        .transpose()
}

fn ignore_missing(removal: io::Result<()>, path: &Path) -> Result<()> {
    match removal {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("Failed to remove '{}'", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::test_support::TempDir;
    use std::collections::BTreeSet;
    use std::sync::{Arc, Barrier};

    fn sample_meta() -> RunMeta {
        RunMeta {
            agent: Some("pr-reviewer".to_string()),
            model: None,
            prompt: Some("review it".to_string()),
            argv: vec!["-a".to_string(), "pr-reviewer".to_string()],
            cwd: PathBuf::from("/work"),
            label: Some("pr 812".to_string()),
            after: vec![RunId(3)],
            rerun_of: None,
            priority: 2,
            env: RunEnv {
                inherited: 23,
                excluded: vec!["ANTHROPIC_API_KEY".to_string()],
                deferred: vec!["GH_TOKEN=cmd:gh auth token".to_string()],
                literal_names: Vec::new(),
            },
            env_base: EnvBase::Submitter,
            submitter_pid: 4242,
            worker: None,
        }
    }

    #[test]
    fn ids_start_at_one_and_grow() {
        let dir = TempDir::new("runs-ids");
        let paths = RunsPaths::under(&dir.path);

        let ids: Vec<RunId> = (0..3).map(|_| allocate_id(&paths).unwrap()).collect();

        assert_eq!(ids, vec![RunId(1), RunId(2), RunId(3)]);
    }

    #[test]
    fn ids_allocated_across_threads_are_distinct_and_increase_per_thread() {
        const THREADS: usize = 8;
        const PER_THREAD: usize = 10;
        let dir = TempDir::new("runs-ids-threads");
        let paths = RunsPaths::under(&dir.path);
        let barrier = Arc::new(Barrier::new(THREADS));

        let handles: Vec<_> = (0..THREADS)
            .map(|_| {
                let paths = paths.clone();
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    (0..PER_THREAD)
                        .map(|_| allocate_id(&paths).unwrap())
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        let per_thread: Vec<Vec<RunId>> = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect();

        for ids in &per_thread {
            assert!(ids.windows(2).all(|pair| pair[0] < pair[1]), "{ids:?}");
        }
        let all: BTreeSet<u64> = per_thread.iter().flatten().map(|id| id.0).collect();
        let expected: BTreeSet<u64> = (1..=(THREADS * PER_THREAD) as u64).collect();
        assert_eq!(all, expected);
    }

    #[test]
    fn an_id_is_not_reused_after_the_newest_records_are_removed() {
        let dir = TempDir::new("runs-ids-removed");
        let paths = RunsPaths::under(&dir.path);
        let first = allocate_id(&paths).unwrap();
        let second = allocate_id(&paths).unwrap();
        write_meta(&paths, first, &sample_meta()).unwrap();
        write_meta(&paths, second, &sample_meta()).unwrap();

        remove(&paths, second).unwrap();
        remove(&paths, first).unwrap();

        assert_eq!(allocate_id(&paths).unwrap(), RunId(3));
    }

    #[test]
    fn an_exhausted_counter_is_an_error_and_is_left_unchanged() {
        let dir = TempDir::new("runs-ids-exhausted");
        let paths = RunsPaths::under(&dir.path);
        create_private_dir_all(paths.dir()).unwrap();
        let file = next_id_file(&paths);
        std::fs::write(&file, u64::MAX.to_string()).unwrap();

        let error = allocate_id(&paths).unwrap_err();

        assert!(error.to_string().contains("exhausted"), "{error:#}");
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            u64::MAX.to_string()
        );
    }

    #[test]
    fn meta_round_trips_and_a_missing_one_reads_as_none() {
        let dir = TempDir::new("runs-meta");
        let paths = RunsPaths::under(&dir.path);

        assert_eq!(read_meta(&paths, RunId(1)).unwrap(), None);
        write_meta(&paths, RunId(1), &sample_meta()).unwrap();

        assert_eq!(read_meta(&paths, RunId(1)).unwrap(), Some(sample_meta()));
    }

    #[test]
    fn a_worker_tag_round_trips_through_the_meta_file() {
        let dir = TempDir::new("runs-meta-worker");
        let paths = RunsPaths::under(&dir.path);
        let meta = RunMeta {
            worker: Some(WorkerRunTag {
                task: "task-7".to_string(),
                requester_label: "alice".to_string(),
            }),
            ..sample_meta()
        };

        write_meta(&paths, RunId(1), &meta).unwrap();

        assert_eq!(read_meta(&paths, RunId(1)).unwrap(), Some(meta));
    }

    #[test]
    fn an_untagged_meta_writes_no_worker_key() {
        let json = serde_json::to_string(&sample_meta()).unwrap();

        assert!(!json.contains("worker"), "{json}");
    }

    /// tests/common/runs.rs writes this shape for the binary tests.
    #[test]
    fn meta_reads_the_fixture_shape() {
        let dir = TempDir::new("runs-meta-fixture");
        let paths = RunsPaths::under(&dir.path);
        let record = record_dir(&paths, RunId(7));
        std::fs::create_dir_all(&record).unwrap();
        std::fs::write(
            record.join(META_FILE),
            r#"{"agent":null,"model":null,"prompt":"hi","argv":["hi"],"cwd":"/work","label":null,"after":[],"rerun_of":null,"priority":0,"env":{"inherited":0,"excluded":[],"deferred":[]},"submitter_pid":1}"#,
        )
        .unwrap();

        let meta = read_meta(&paths, RunId(7)).unwrap().unwrap();

        assert_eq!(meta.argv, vec!["hi".to_string()]);
        assert_eq!(meta.submitter_pid, 1);
        assert_eq!(meta.worker, None);
        assert_eq!(meta.env_base, EnvBase::Submitter);
    }

    #[test]
    fn an_empty_env_base_round_trips_with_its_literal_names() {
        let dir = TempDir::new("runs-meta-env-base");
        let paths = RunsPaths::under(&dir.path);
        let mut meta = RunMeta {
            env_base: EnvBase::Empty,
            ..sample_meta()
        };
        meta.env.literal_names = vec!["MODE".to_string()];

        write_meta(&paths, RunId(1), &meta).unwrap();

        assert_eq!(read_meta(&paths, RunId(1)).unwrap(), Some(meta));
    }

    #[test]
    fn a_submitter_meta_writes_no_env_base_or_literal_names_key() {
        let json = serde_json::to_string(&sample_meta()).unwrap();

        assert!(!json.contains("env_base"), "{json}");
        assert!(!json.contains("literal_names"), "{json}");
    }

    #[test]
    fn stdin_and_usage_round_trip() {
        let dir = TempDir::new("runs-files");
        let paths = RunsPaths::under(&dir.path);
        let id = RunId(5);
        let usage = RunUsage {
            turns: 3,
            tool_calls: 4,
            input_tokens: Some(100),
            output_tokens: None,
            cache_read_input_tokens: Some(0),
            cache_creation_input_tokens: None,
            cost_usd: Some(0.25),
        };

        assert_eq!(read_stdin(&paths, id).unwrap(), None);
        assert_eq!(read_usage(&paths, id).unwrap(), None);
        write_stdin(&paths, id, b"piped\n").unwrap();
        write_usage(&paths, id, &usage).unwrap();

        assert_eq!(read_stdin(&paths, id).unwrap(), Some(b"piped\n".to_vec()));
        assert_eq!(read_usage(&paths, id).unwrap(), Some(usage));
    }

    #[cfg(unix)]
    #[test]
    fn child_pgid_round_trips() {
        let dir = TempDir::new("runs-pgid");
        let paths = RunsPaths::under(&dir.path);
        let id = RunId(5);

        assert_eq!(read_child_pgid(&paths, id).unwrap(), None);
        write_child_pgid(&paths, id, 31337).unwrap();

        assert_eq!(read_child_pgid(&paths, id).unwrap(), Some(31337));
        remove_child_pgid(&paths, id).unwrap();
        remove_child_pgid(&paths, id).unwrap();
        assert_eq!(read_child_pgid(&paths, id).unwrap(), None);
    }

    #[test]
    fn the_killed_marker_is_set_and_cleared_with_the_record() {
        let dir = TempDir::new("runs-killed");
        let paths = RunsPaths::under(&dir.path);
        let id = RunId(9);

        assert!(!is_killed(&paths, id));
        mark_killed(&paths, id).unwrap();
        assert!(is_killed(&paths, id));

        remove(&paths, id).unwrap();
        remove(&paths, id).unwrap();
        assert!(!is_killed(&paths, id));
        assert!(!record_dir(&paths, id).exists());
    }

    #[test]
    fn a_corrupt_meta_is_an_error() {
        let dir = TempDir::new("runs-meta-corrupt");
        let paths = RunsPaths::under(&dir.path);
        write_record_file(&paths, RunId(2), META_FILE, "{").unwrap();

        let error = read_meta(&paths, RunId(2)).unwrap_err();

        assert!(
            format!("{error:#}").contains("Failed to parse"),
            "{error:#}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn record_dirs_and_files_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new("runs-private");
        let paths = RunsPaths::under(&dir.path);
        let id = allocate_id(&paths).unwrap();
        write_meta(&paths, id, &sample_meta()).unwrap();

        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;

        assert_eq!(mode(paths.dir()), 0o700);
        assert_eq!(mode(&records_dir(&paths)), 0o700);
        assert_eq!(mode(&record_dir(&paths, id)), 0o700);
        assert_eq!(mode(&record_dir(&paths, id).join(META_FILE)), 0o600);
        assert_eq!(mode(&next_id_file(&paths)), 0o600);
    }
}
