//! What an accepted task asked for, kept from admission until its run starts: the text,
//! params and parts its run is built from. Each task has its own file beside the queue,
//! so the queue file holds no peer text and stays small.

use crate::mesh::message::Part;
use crate::mesh::schema::Remedy;
use crate::mesh::work::queue::work_queue_dir;
use crate::mesh::work::store::{Unreadable, VersionedDoc};
use crate::worker_run::protocol::WorkerTaskId;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const NOUN: &str = "work task input";

const EXTENSION: &str = "json";

/// A ceiling on a runaway or hostile file: the text is capped far below it on arrival,
/// and parts carry staged paths rather than file bytes.
pub(crate) const WORK_INPUT_MAX_BYTES: u64 = 16 * 1024 * 1024;

const INPUT_DOC: VersionedDoc<TaskInput> = VersionedDoc::new(
    NOUN,
    NOUN,
    Remedy::UserFile("holds the text and parts of a task still waiting to run"),
    WORK_INPUT_MAX_BYTES,
);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TaskInput {
    pub content: String,
    pub params: Map<String, Value>,
    pub parts: Vec<Part>,
}

impl TaskInput {
    /// Written atomically and private to the user, replacing any file of the same task.
    pub(crate) fn save(&self, cache_dir: &Path, task: &WorkerTaskId) -> Result<()> {
        INPUT_DOC.save(&input_path(cache_dir, task), self)
    }

    /// The input of `task`, or `None` when no file is there.
    pub(crate) fn load(cache_dir: &Path, task: &WorkerTaskId) -> Result<Option<Self>, Unreadable> {
        INPUT_DOC.load_fail_closed(&input_path(cache_dir, task))
    }
}

pub(crate) fn work_inputs_dir(cache_dir: &Path) -> PathBuf {
    work_queue_dir(cache_dir).join("inputs")
}

fn input_path(cache_dir: &Path, task: &WorkerTaskId) -> PathBuf {
    work_inputs_dir(cache_dir).join(task.as_segment().with_added_extension(EXTENSION))
}

/// Removes the input of `task`; one that is already gone counts as removed.
pub(crate) fn remove_input(cache_dir: &Path, task: &WorkerTaskId) -> io::Result<()> {
    match fs::remove_file(input_path(cache_dir, task)) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        removed => removed,
    }
}

/// Every task with an input file, read from the file names. A name that is not a task
/// id and the extension, such as a temporary file a crashed write left, is not listed.
pub(crate) fn held_inputs(cache_dir: &Path) -> io::Result<Vec<WorkerTaskId>> {
    let entries = match fs::read_dir(work_inputs_dir(cache_dir)) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let mut held = Vec::new();
    for entry in entries {
        let name = entry?.file_name();
        let task = name
            .to_str()
            .and_then(|name| name.strip_suffix(EXTENSION)?.strip_suffix('.'))
            .and_then(|id| WorkerTaskId::parse(id).ok());
        held.extend(task);
    }
    held.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    Ok(held)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::test_support::TempDir;
    use crate::mesh::work::store::UnreadableKind;
    use serde_json::json;

    fn task(id: &str) -> WorkerTaskId {
        WorkerTaskId::parse(id).unwrap()
    }

    fn input() -> TaskInput {
        TaskInput {
            content: "Fix the failing build".to_string(),
            params: json!({"repo": "coyote"}).as_object().unwrap().clone(),
            parts: vec![
                Part::Text {
                    text: "notes".to_string(),
                },
                Part::File {
                    name: "log.txt".to_string(),
                    size: 3,
                    sha256: "00".repeat(32),
                    staged: Some(PathBuf::from("/staged/log.txt")),
                    reference: None,
                },
            ],
        }
    }

    #[test]
    fn an_input_saved_under_the_queue_dir_reads_back_and_is_private() {
        let tmp = TempDir::new("work-input-round-trip");
        input().save(&tmp.path, &task("t1.v2")).unwrap();

        let path = tmp
            .path
            .join("mesh")
            .join("work")
            .join("inputs")
            .join("t1.v2.json");
        assert!(path.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        assert_eq!(
            TaskInput::load(&tmp.path, &task("t1.v2")).unwrap(),
            Some(input())
        );
        assert_eq!(TaskInput::load(&tmp.path, &task("t2")).unwrap(), None);
    }

    #[test]
    fn a_corrupt_input_is_unreadable_and_left_in_place() {
        let tmp = TempDir::new("work-input-corrupt");
        input().save(&tmp.path, &task("t1")).unwrap();
        let path = work_inputs_dir(&tmp.path).join("t1.json");
        fs::write(&path, b"{\"v\": 1, \"content\": ").unwrap();

        let unreadable = TaskInput::load(&tmp.path, &task("t1")).unwrap_err();

        assert!(
            matches!(unreadable.kind, UnreadableKind::Unversioned(_)),
            "{unreadable:?}"
        );
        assert!(path.is_file());
    }

    #[test]
    fn held_inputs_lists_task_files_and_remove_forgets_one_even_twice() {
        let tmp = TempDir::new("work-input-held");
        assert!(held_inputs(&tmp.path).unwrap().is_empty());
        for id in ["t2", "t1"] {
            input().save(&tmp.path, &task(id)).unwrap();
        }
        let dir = work_inputs_dir(&tmp.path);
        fs::write(dir.join("t3.json.123-456.tmp"), b"{").unwrap();
        fs::write(dir.join("..json"), b"{").unwrap();

        assert_eq!(held_inputs(&tmp.path).unwrap(), [task("t1"), task("t2")]);

        remove_input(&tmp.path, &task("t1")).unwrap();
        remove_input(&tmp.path, &task("t1")).unwrap();
        assert_eq!(held_inputs(&tmp.path).unwrap(), [task("t2")]);
    }
}
