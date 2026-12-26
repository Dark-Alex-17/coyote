//! The reference `file` parts of a task: fetched by node code from the requester instance
//! before the run, checked against the size and hash each part names, and written into
//! the task's inputs dir beside the parts `stage_parts` writes. No model sees a fetch.
//! A reference part whose name is not a path segment fails the task, where `stage_parts`
//! skips such an inline part: a reference is a fetch the requester asked for, so it fails
//! closed.

use crate::config::mesh_config::MAX_FETCH_FILE_BYTES;
use crate::mesh::file_share::{FILE_FETCH_REQUEST_TIMEOUT, FetchReply, InputFetcher};
use crate::mesh::hex_lower;
use crate::mesh::message::{PEER_LINK_TIMEOUT, Part};
use crate::mesh::wire_path::WirePath;
use crate::mesh::work::area::TaskInputs;

use anyhow::{Context, Result, anyhow, bail};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::time::Duration;

/// How long one part's fetch may take: the request's own deadline plus bringing its link up.
const PART_FETCH_TIMEOUT: Duration = FILE_FETCH_REQUEST_TIMEOUT.saturating_add(PEER_LINK_TIMEOUT);

/// How long all of a task's fetches may take together. They run as a job of their own,
/// one per requester at a time, so this bounds how long the requester's other tasks
/// wait behind one task's inputs.
const INPUTS_FETCH_TIMEOUT: Duration = Duration::from_secs(300);

/// A reference part's checked bytes and the `NN-<name>` file they are written to.
#[derive(Debug)]
pub(super) struct FetchedInput {
    name: String,
    bytes: Vec<u8>,
}

/// Whether `parts` holds a part `fetch_inputs` would fetch.
pub(super) fn has_references(parts: &[Part]) -> bool {
    parts.iter().any(|part| {
        matches!(
            part,
            Part::File {
                staged: None,
                reference: Some(_),
                ..
            }
        )
    })
}

/// Fetches every reference `file` part of `parts` (no staged copy, a `reference` path)
/// from the instance `destination`, in order, holding the bytes in memory. A part that
/// cannot be fetched, or whose bytes differ from its `size` or `sha256`, fails them all.
pub(super) async fn fetch_inputs(
    fetcher: &dyn InputFetcher,
    destination: &str,
    parts: &[Part],
) -> Result<Vec<FetchedInput>> {
    tokio::time::timeout(
        INPUTS_FETCH_TIMEOUT,
        fetch_each(fetcher, destination, parts),
    )
    .await
    .map_err(|_| anyhow!("Timed out after {INPUTS_FETCH_TIMEOUT:?} fetching its input files"))?
}

async fn fetch_each(
    fetcher: &dyn InputFetcher,
    destination: &str,
    parts: &[Part],
) -> Result<Vec<FetchedInput>> {
    let mut fetched = Vec::new();
    for (n, part) in parts.iter().enumerate() {
        let Part::File {
            name,
            size,
            sha256,
            staged: None,
            reference: Some(reference),
        } = part
        else {
            continue;
        };
        let name = format!("{n:02}-{name}");
        if WirePath::parse_segment(&name).is_none() {
            bail!("Input part {n} has a name that is not a path segment");
        }
        if *size > MAX_FETCH_FILE_BYTES {
            bail!("Input part {n} is {size} bytes, above the {MAX_FETCH_FILE_BYTES}-byte limit");
        }
        let reply = tokio::time::timeout(PART_FETCH_TIMEOUT, fetcher.fetch(destination, reference))
            .await
            .map_err(|_| anyhow!("Timed out after {PART_FETCH_TIMEOUT:?} fetching input part {n}"))?
            .with_context(|| format!("Input part {n} could not be fetched"))?;
        let bytes =
            served_bytes(reply).with_context(|| format!("Input part {n} was not served"))?;
        check_bytes(&bytes, *size, sha256)
            .with_context(|| format!("Input part {n} is not the file the task named"))?;
        fetched.push(FetchedInput { name, bytes });
    }
    Ok(fetched)
}

/// The bytes of an `ok` answer; every other answer fails the part. The `rule` of an
/// `invalid_path` answer is one of `wire_path::RULES`' ids, so it is safe to log.
fn served_bytes(reply: FetchReply) -> Result<Vec<u8>> {
    match reply {
        FetchReply::Ok { bytes, .. } => Ok(bytes),
        FetchReply::NotModified { .. } => bail!("the requester answered not_modified"),
        FetchReply::NotShared => bail!("the requester does not share it"),
        FetchReply::InvalidPath { rule } => bail!("the requester refused its path: {rule}"),
        FetchReply::TooLarge { limit } => {
            bail!("the requester sends no file above {limit} bytes")
        }
    }
}

/// `sha256` is the part's lower-hex digest.
fn check_bytes(bytes: &[u8], size: u64, sha256: &str) -> Result<()> {
    if bytes.len() as u64 != size {
        bail!("{} bytes arrived where it named {size}", bytes.len());
    }
    if hex_lower(&Sha256::digest(bytes)) != sha256 {
        bail!("its bytes do not match its sha256");
    }
    Ok(())
}

/// Writes each fetched input into the task's `inputs/<task>` dir as a new file, refusing
/// any entry already there, a link included. `inputs/<task>` is a reserved dir so that no
/// param can name it, yet it is the node's own staging dir: fetched inputs go there and
/// never into the run state dir.
pub(super) fn write_inputs(inputs: &TaskInputs, fetched: &[FetchedInput]) -> Result<()> {
    for input in fetched {
        let mut file = inputs
            .create_file(&input.name)
            .with_context(|| format!("Failed to create '{}'", input.name))?;
        file.write_all(&input.bytes)
            .with_context(|| format!("Failed to write '{}'", input.name))?;
    }
    Ok(())
}

/// A fetcher that answers from a script and records every call.
#[cfg(test)]
pub(crate) mod fake {
    use super::*;
    use async_trait::async_trait;
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    pub(crate) struct FakeFetcher {
        /// The answer to each path, an `Err` holding the error's text. A path missing is
        /// answered as an unreachable requester's would be.
        pub(crate) answers: Mutex<BTreeMap<String, Result<FetchReply, String>>>,
        /// How long each fetch takes. The clock is paused and advanced past it, so a slow
        /// fetch costs no real time; the test must run on a current-thread runtime.
        pub(crate) delay: Mutex<Option<Duration>>,
        /// Paths whose fetch never answers.
        pub(crate) stalled: Mutex<Vec<String>>,
        /// How many stalled fetches were dropped, as an aborted job drops them.
        pub(crate) stalls_dropped: AtomicUsize,
        /// Each fetch as its destination and path.
        pub(crate) calls: Mutex<Vec<(String, String)>>,
    }

    impl FakeFetcher {
        /// `path` is served as `bytes`.
        pub(crate) fn serve(&self, path: &str, bytes: &[u8]) {
            self.answer(
                path,
                Ok(FetchReply::Ok {
                    bytes: bytes.to_vec(),
                    size: bytes.len() as u64,
                    sha256: Sha256::digest(bytes).into(),
                }),
            );
        }

        pub(crate) fn answer(&self, path: &str, answer: Result<FetchReply, String>) {
            self.answers
                .lock()
                .unwrap()
                .insert(path.to_string(), answer);
        }

        pub(crate) fn calls(&self) -> Vec<(String, String)> {
            self.calls.lock().unwrap().clone()
        }
    }

    struct CountsDrop<'a>(&'a AtomicUsize);

    impl Drop for CountsDrop<'_> {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[async_trait]
    impl InputFetcher for FakeFetcher {
        async fn fetch(&self, destination: &str, path: &str) -> Result<FetchReply> {
            self.calls
                .lock()
                .unwrap()
                .push((destination.to_string(), path.to_string()));
            if self.stalled.lock().unwrap().iter().any(|held| held == path) {
                let _dropped = CountsDrop(&self.stalls_dropped);
                std::future::pending::<()>().await;
            }
            let delay = *self.delay.lock().unwrap();
            if let Some(delay) = delay {
                tokio::time::pause();
                tokio::time::advance(delay).await;
                tokio::time::resume();
            }
            let answer = self.answers.lock().unwrap().get(path).cloned();
            match answer {
                Some(answer) => answer.map_err(|why| anyhow!(why)),
                None => bail!("no route to the requester"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::FakeFetcher;
    use super::*;
    use crate::mesh::test_support::TempDir;
    use crate::mesh::trust::parse_hash;
    #[cfg(unix)]
    use crate::mesh::work::area::INPUTS_DIR;
    use crate::mesh::work::area::{RUN_STATE_DIR, WorkArea};
    use crate::mesh::work::isolation::{IsolationKind, WorkSessionKey};
    use crate::worker_run::protocol::WorkerTaskId;
    use std::fs;
    use std::path::{Path, PathBuf};

    const DESTINATION: &str = "cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd";
    const IDENTITY: &str = "0123456789abcdef0123456789abcdef";

    fn reference(name: &str, path: &str, bytes: &[u8]) -> Part {
        Part::File {
            name: name.to_string(),
            size: bytes.len() as u64,
            sha256: hex_lower(&Sha256::digest(bytes)),
            staged: None,
            reference: Some(path.to_string()),
        }
    }

    /// An area under `tmp/work` and the inputs dir `create_inputs_dir` made for task `t1`.
    fn area(tmp: &TempDir) -> (WorkArea, WorkerTaskId, TaskInputs) {
        let identity = parse_hash(IDENTITY).unwrap();
        let session = WorkSessionKey::new(
            &identity,
            &parse_hash(DESTINATION).unwrap(),
            "thread-one",
            IsolationKind::Box,
        );
        let area = WorkArea::new(&tmp.path.join("work"), &identity, &session);
        let task = WorkerTaskId::parse("t1").unwrap();
        fs::create_dir_all(area.session_dir()).unwrap();
        let inputs = area.create_inputs_dir(&task).unwrap();
        (area, task, inputs)
    }

    fn input(name: &str) -> FetchedInput {
        FetchedInput {
            name: name.to_string(),
            bytes: b"a".to_vec(),
        }
    }

    /// Every entry under `root` with its bytes when it is a file, links not followed.
    fn tree(root: &Path) -> Vec<(PathBuf, Option<Vec<u8>>)> {
        let mut entries = Vec::new();
        let mut pending = vec![root.to_path_buf()];
        while let Some(dir) = pending.pop() {
            for entry in fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                let kind = fs::symlink_metadata(&path).unwrap().file_type();
                if kind.is_dir() {
                    pending.push(path.clone());
                }
                let bytes = kind.is_file().then(|| fs::read(&path).unwrap());
                entries.push((path, bytes));
            }
        }
        entries.sort();
        entries
    }

    #[test]
    fn only_an_ok_answer_yields_bytes() {
        assert_eq!(
            served_bytes(FetchReply::Ok {
                bytes: b"abc".to_vec(),
                size: 3,
                sha256: Sha256::digest(b"abc").into(),
            })
            .unwrap(),
            b"abc"
        );
        let refused = [
            (
                FetchReply::NotModified { sha256: [0; 32] },
                "the requester answered not_modified",
            ),
            (FetchReply::NotShared, "the requester does not share it"),
            (
                FetchReply::InvalidPath {
                    rule: "dot_segment".to_string(),
                },
                "the requester refused its path: dot_segment",
            ),
            (
                FetchReply::TooLarge { limit: 10 },
                "the requester sends no file above 10 bytes",
            ),
        ];
        for (reply, why) in refused {
            assert_eq!(served_bytes(reply).unwrap_err().to_string(), why);
        }
    }

    #[test]
    fn bytes_must_match_the_size_and_hash_the_part_names() {
        let sha256 = hex_lower(&Sha256::digest(b"abc"));
        check_bytes(b"abc", 3, &sha256).unwrap();
        assert!(check_bytes(b"abc", 4, &sha256).is_err());
        assert!(check_bytes(b"abd", 3, &sha256).is_err());
        assert!(check_bytes(b"abc", 3, &sha256.to_uppercase()).is_err());
    }

    #[tokio::test]
    async fn only_reference_parts_are_fetched_each_named_by_its_place() {
        let fetcher = FakeFetcher::default();
        fetcher.serve("shared/b.txt", b"bee");
        let parts = [
            Part::Text {
                text: "notes".to_string(),
            },
            Part::File {
                name: "staged.txt".to_string(),
                size: 1,
                sha256: "00".repeat(32),
                staged: Some("/nowhere".into()),
                reference: None,
            },
            reference("b.txt", "shared/b.txt", b"bee"),
        ];

        let fetched = fetch_inputs(&fetcher, DESTINATION, &parts).await.unwrap();

        assert_eq!(
            fetcher.calls(),
            [(DESTINATION.to_string(), "shared/b.txt".to_string())]
        );
        assert_eq!(fetched.len(), 1);
        assert_eq!(fetched[0].name, "02-b.txt");
        assert_eq!(fetched[0].bytes, b"bee");
    }

    #[tokio::test]
    async fn an_error_from_the_fetcher_fails_the_fetch() {
        let fetcher = FakeFetcher::default();
        fetcher.answer("shared/a.txt", Err("mesh is off".to_string()));
        let parts = [reference("a.txt", "shared/a.txt", b"a")];

        let err = fetch_inputs(&fetcher, DESTINATION, &parts)
            .await
            .unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            "Input part 0 could not be fetched: mesh is off"
        );
    }

    #[tokio::test]
    async fn a_name_that_is_not_one_path_segment_fails_before_any_fetch() {
        let fetcher = FakeFetcher::default();
        let reserved = format!("{RUN_STATE_DIR}/x");
        for name in ["..", "../x", "a/b.txt", &reserved, "/abs"] {
            let part = reference(name, "shared/a.txt", b"a");

            let err = fetch_inputs(&fetcher, DESTINATION, &[part])
                .await
                .unwrap_err();

            assert_eq!(
                err.to_string(),
                "Input part 0 has a name that is not a path segment",
                "{name}"
            );
        }
        assert!(fetcher.calls().is_empty());
    }

    #[tokio::test]
    async fn a_size_above_the_cap_fails_before_any_fetch() {
        let fetcher = FakeFetcher::default();
        let mut oversize = reference("big.bin", "shared/big.bin", b"x");
        if let Part::File { size, .. } = &mut oversize {
            *size = MAX_FETCH_FILE_BYTES + 1;
        }

        let err = fetch_inputs(&fetcher, DESTINATION, &[oversize])
            .await
            .unwrap_err();

        assert_eq!(
            err.to_string(),
            format!(
                "Input part 0 is {} bytes, above the {MAX_FETCH_FILE_BYTES}-byte limit",
                MAX_FETCH_FILE_BYTES + 1
            )
        );
        assert!(fetcher.calls().is_empty());
    }

    #[test]
    fn writing_refuses_an_entry_already_there() {
        let tmp = TempDir::new("fetch-inputs-write");
        let (area, task, inputs) = area(&tmp);
        write_inputs(&inputs, &[input("00-a.txt")]).unwrap();
        let written = area.inputs_dir(&task).join("00-a.txt");
        assert_eq!(fs::read(&written).unwrap(), b"a");
        let before = tree(&tmp.path);

        assert!(write_inputs(&inputs, &[input("00-a.txt")]).is_err());

        assert_eq!(tree(&tmp.path), before);
    }

    #[cfg(unix)]
    #[test]
    fn writing_refuses_a_link_planted_at_the_file_name() {
        for target in ["outside.txt", "missing.txt"] {
            let tmp = TempDir::new("fetch-inputs-file-link");
            let (area, task, inputs) = area(&tmp);
            fs::write(tmp.path.join("outside.txt"), b"outside").unwrap();
            let link = area.inputs_dir(&task).join("00-a.txt");
            std::os::unix::fs::symlink(tmp.path.join(target), &link).unwrap();
            let before = tree(&tmp.path);

            let err = write_inputs(&inputs, &[input("00-a.txt")]).unwrap_err();

            assert_eq!(err.to_string(), "Failed to create '00-a.txt'", "{target}");
            assert_eq!(tree(&tmp.path), before, "{target}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn writing_after_inputs_is_swapped_for_a_link_lands_in_the_dir_that_was_opened() {
        let tmp = TempDir::new("fetch-inputs-dir-swap");
        let (area, task, inputs) = area(&tmp);
        let session = area.session_dir();
        let moved = session.join("moved");
        fs::rename(session.join(INPUTS_DIR), &moved).unwrap();
        let outside = tmp.path.join("outside");
        fs::create_dir_all(outside.join(task.as_segment())).unwrap();
        std::os::unix::fs::symlink(&outside, session.join(INPUTS_DIR)).unwrap();
        let before = tree(&outside);

        write_inputs(&inputs, &[input("00-a.txt")]).unwrap();

        assert_eq!(
            fs::read(moved.join(task.as_segment()).join("00-a.txt")).unwrap(),
            b"a"
        );
        assert_eq!(tree(&outside), before);
    }
}
