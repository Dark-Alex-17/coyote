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
use crate::mesh::work::area::{RESERVED_DIRS, WorkArea, names_dir};
use crate::worker_run::protocol::WorkerTaskId;

use anyhow::{Context, Result, anyhow, bail};
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Component, Path};
use std::time::Duration;

/// How long one part's fetch may take: the request's own deadline plus bringing its link up.
const PART_FETCH_TIMEOUT: Duration = FILE_FETCH_REQUEST_TIMEOUT.saturating_add(PEER_LINK_TIMEOUT);

/// How long all of a task's fetches may take together. The scheduler tick awaits them
/// inline, so this bounds how long every other task waits behind one task's inputs.
const INPUTS_FETCH_TIMEOUT: Duration = Duration::from_secs(300);

/// A reference part's checked bytes and the `NN-<name>` file they are written to.
#[derive(Debug)]
pub(super) struct FetchedInput {
    name: String,
    bytes: Vec<u8>,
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

/// Writes each fetched input into `area.inputs_dir(task)` as a new file, refusing any
/// entry already there, a link included. `inputs/<task>` is a reserved dir so that no
/// param can name it, yet it is the node's own staging dir: fetched inputs go there and
/// never into the run state dir. Call it after `stage_parts` has made the dir.
pub(super) fn write_inputs(
    area: &WorkArea,
    task: &WorkerTaskId,
    inputs: &[FetchedInput],
) -> Result<()> {
    if inputs.is_empty() {
        return Ok(());
    }
    let dir = area.inputs_dir(task);
    check_inputs_dir(area, &dir)?;
    for input in inputs {
        let path = dir.join(&input.name);
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .with_context(|| format!("Failed to create '{}'", path.display()))?;
        file.write_all(&input.bytes)
            .with_context(|| format!("Failed to write '{}'", path.display()))?;
    }
    Ok(())
}

/// Refuses `dir` unless it is `<session>/inputs/<task>`, a dir one below the reserved
/// inputs dir, with both levels real dirs rather than links out of the area.
fn check_inputs_dir(area: &WorkArea, dir: &Path) -> Result<()> {
    let session = area.session_dir();
    let relative = dir
        .strip_prefix(session)
        .context("The inputs dir is outside the session dir")?;
    let mut components = relative.components();
    let (Some(Component::Normal(top)), Some(Component::Normal(_)), None) =
        (components.next(), components.next(), components.next())
    else {
        bail!("The inputs dir is not one dir below a reserved dir");
    };
    let is_inputs = WorkArea::is_reserved(relative)
        && top
            .to_str()
            .is_some_and(|top| names_dir(top, RESERVED_DIRS[1]));
    if !is_inputs {
        bail!("The inputs dir is not under the reserved inputs dir");
    }
    for level in [session.join(top), dir.to_path_buf()] {
        let meta = fs::symlink_metadata(&level)
            .with_context(|| format!("Failed to inspect '{}'", level.display()))?;
        if !meta.file_type().is_dir() {
            bail!("'{}' is not a dir", level.display());
        }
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

    #[derive(Default)]
    pub(crate) struct FakeFetcher {
        /// The answer to each path, an `Err` holding the error's text. A path missing is
        /// answered as an unreachable requester's would be.
        pub(crate) answers: Mutex<BTreeMap<String, Result<FetchReply, String>>>,
        /// How long each fetch takes. The clock is paused and advanced past it, so a slow
        /// fetch costs no real time; the test must run on a current-thread runtime.
        pub(crate) delay: Mutex<Option<Duration>>,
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

    #[async_trait]
    impl InputFetcher for FakeFetcher {
        async fn fetch(&self, destination: &str, path: &str) -> Result<FetchReply> {
            self.calls
                .lock()
                .unwrap()
                .push((destination.to_string(), path.to_string()));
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
    use crate::mesh::work::area::RUN_STATE_DIR;
    use crate::mesh::work::isolation::{IsolationKind, WorkSessionKey};
    use std::path::PathBuf;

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

    /// An area under `tmp/work` whose inputs dir for task `t1` exists, as `stage_parts`
    /// leaves it.
    fn area(tmp: &TempDir) -> (WorkArea, WorkerTaskId) {
        let identity = parse_hash(IDENTITY).unwrap();
        let session = WorkSessionKey::new(
            &identity,
            &parse_hash(DESTINATION).unwrap(),
            "thread-one",
            IsolationKind::Box,
        );
        let area = WorkArea::new(&tmp.path.join("work"), &identity, &session);
        let task = WorkerTaskId::parse("t1").unwrap();
        fs::create_dir_all(area.inputs_dir(&task)).unwrap();
        (area, task)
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
        let (area, task) = area(&tmp);
        write_inputs(&area, &task, &[input("00-a.txt")]).unwrap();
        let written = area.inputs_dir(&task).join("00-a.txt");
        assert_eq!(fs::read(&written).unwrap(), b"a");
        let before = tree(&tmp.path);

        assert!(write_inputs(&area, &task, &[input("00-a.txt")]).is_err());

        assert_eq!(tree(&tmp.path), before);
    }

    #[cfg(unix)]
    #[test]
    fn writing_refuses_a_link_planted_at_the_file_name() {
        for target in ["outside.txt", "missing.txt"] {
            let tmp = TempDir::new("fetch-inputs-file-link");
            let (area, task) = area(&tmp);
            fs::write(tmp.path.join("outside.txt"), b"outside").unwrap();
            let link = area.inputs_dir(&task).join("00-a.txt");
            std::os::unix::fs::symlink(tmp.path.join(target), &link).unwrap();
            let before = tree(&tmp.path);

            let err = write_inputs(&area, &task, &[input("00-a.txt")]).unwrap_err();

            assert_eq!(
                err.to_string(),
                format!("Failed to create '{}'", link.display()),
                "{target}"
            );
            assert_eq!(tree(&tmp.path), before, "{target}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn writing_refuses_an_inputs_dir_level_that_is_a_link_out_of_the_area() {
        for depth in [1, 2] {
            let tmp = TempDir::new("fetch-inputs-dir-link");
            let (area, task) = area(&tmp);
            let outside = tmp.path.join("outside");
            fs::create_dir_all(outside.join(task.as_segment())).unwrap();
            let dir = area.inputs_dir(&task);
            let level = if depth == 1 {
                dir.parent().unwrap().to_path_buf()
            } else {
                dir.clone()
            };
            fs::remove_dir_all(&level).unwrap();
            std::os::unix::fs::symlink(&outside, &level).unwrap();
            let before = tree(&tmp.path);

            let err = write_inputs(&area, &task, &[input("00-a.txt")]).unwrap_err();

            assert_eq!(
                err.to_string(),
                format!("'{}' is not a dir", level.display()),
                "depth {depth}"
            );
            assert_eq!(tree(&tmp.path), before, "depth {depth}");
        }
    }
}
