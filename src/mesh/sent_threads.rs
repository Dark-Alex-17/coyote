use crate::mesh::message::is_wire_id;
use crate::mesh::ordered_snapshot::OrderedSnapshot;
use crate::mesh::schema::{Remedy, VersionProbe, unversioned_cause, version_refusal};
use crate::mesh::{mesh_cache_dir, redact_hashes, write_atomically_owner_only};

use anyhow::{Context, Result, bail};
use log::{debug, warn};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};

/// Upper bound on remembered threads, sent and received together. Received threads are
/// evicted first, so a peer sending many threads cannot push out the ones this instance
/// started.
pub(crate) const SENT_THREADS_MAX_ENTRIES: usize = 1024;

pub(crate) const SENT_THREADS_VERSION: u64 = 1;

/// The list earlier builds shared between every session of a config dir, and its lock.
/// Neither is read any more: a conversation belongs to the session that had it.
const SHARED_LEFTOVERS: [&str; 2] = ["sent-threads.json", "sent-threads.json.lock"];

/// The whole file: the version first, then each list oldest to newest. Rejects unknown
/// fields, so any change to the layout bumps `SENT_THREADS_VERSION`.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SentThreadsFile {
    pub version: u64,
    pub sent: Vec<String>,
    pub received: Vec<String>,
}

/// Where a message this instance sent went: its thread, and the session and user it was
/// sent to, so a follow-up after the reply closed it goes back to that session and to no
/// one else who wrote in the thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SentRecipient {
    pub thread: String,
    pub destination: String,
    pub identity: String,
}

pub(crate) const SENT_RECIPIENTS_VERSION: u64 = 1;

/// `sent-recipients-<instance_id>.json`, oldest first. Cache: a file that cannot be read
/// or parsed is set aside and the list starts empty, and a follow-up on a thread it no
/// longer names goes to the one session that replied in it, or is refused. A readable
/// version other than `SENT_RECIPIENTS_VERSION` is refused and the file left in place.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SentRecipientsFile {
    version: u64,
    recipients: Vec<SentRecipient>,
}

/// The two list files, read and set aside alike.
#[derive(Clone, Copy)]
enum ListFile {
    Threads,
    Recipients,
}

#[derive(Default)]
struct Held {
    sent: VecDeque<String>,
    received: VecDeque<String>,
}

impl Held {
    /// The lists a file holds, held to what `record` keeps: wire ids only, each once at
    /// its newest place, a thread in both lists kept only as sent, and no more than the
    /// cap.
    fn normalized(file: SentThreadsFile) -> Self {
        let mut held = Self::default();
        for thread in file.sent.iter().filter(|thread| is_wire_id(thread)) {
            Self::bump(&mut held.sent, thread);
        }
        for thread in file.received.iter().filter(|thread| is_wire_id(thread)) {
            if !held.sent.contains(thread) {
                Self::bump(&mut held.received, thread);
            }
        }
        held.evict_over_cap();
        held
    }

    /// Moves `thread` to the newest end of `list`, adding it when absent. Returns whether
    /// the list changed: a thread already newest leaves it as it was.
    fn bump(list: &mut VecDeque<String>, thread: &str) -> bool {
        if list.back().is_some_and(|newest| newest == thread) {
            return false;
        }
        list.retain(|other| other != thread);
        list.push_back(thread.to_string());
        true
    }

    fn evict_over_cap(&mut self) {
        while self.sent.len() + self.received.len() > SENT_THREADS_MAX_ENTRIES {
            if self.received.pop_front().is_none() {
                self.sent.pop_front();
            }
        }
    }
}

/// The threads this instance has sent or received, in
/// `<cache_dir>/mesh/sent-threads-<instance_id>.json`: what `mesh__send` and `mesh__ask`
/// accept as a thread to continue. Keyed by instance because a conversation belongs to
/// the session that had it: a resumed session keeps its instance and so continues its
/// own threads, while another session of the same identity, or a fork, holds its own.
/// The instance lock keeps the file to one process while a node serves that instance.
/// The threads and the recipients are each written as `OrderedSnapshot` says, to their
/// own file.
pub(crate) struct SentThreads {
    held: OrderedSnapshot<Held>,
    recipients: OrderedSnapshot<VecDeque<SentRecipient>>,
}

impl SentThreads {
    /// The list of `instance_id`, loaded as `load` says. The list and lock earlier
    /// builds shared between every session of the cache dir are deleted unread: they
    /// are cache, and no session may continue a thread another session had.
    pub(crate) fn open(cache_dir: &Path, instance_id: &str) -> Result<Self> {
        let dir = mesh_cache_dir(cache_dir);
        remove_shared_leftovers(&dir);
        Self::load(dir.join(format!("sent-threads-{instance_id}.json")))
    }

    /// Loads the lists at `path`, and the recipients beside it, each as `ListFile::read`
    /// says. Both files are read before either is set aside, so a refused version stops
    /// the load with neither file moved. Nothing is created until the first thread or
    /// recipient is recorded. The lists read are normalized as `Held::normalized` says,
    /// in memory only until the next write; recipients whose thread is not a wire id are
    /// dropped.
    pub(crate) fn load(path: PathBuf) -> Result<Self> {
        let recipients_path = recipients_path_of(&path);
        let threads = ListFile::Threads.read(&path);
        let recipients = ListFile::Recipients.read::<SentRecipientsFile>(&recipients_path);
        let (threads, recipients) = (threads?, recipients?);
        let held = ListFile::Threads
            .kept(&path, threads)
            .map(Held::normalized)
            .unwrap_or_default();
        let recipients = ListFile::Recipients
            .kept(&recipients_path, recipients)
            .map(|file| {
                file.recipients
                    .into_iter()
                    .filter(|recipient| is_wire_id(&recipient.thread))
                    .collect()
            })
            .unwrap_or_default();
        Ok(Self {
            held: OrderedSnapshot::new(held, Some(path)),
            recipients: OrderedSnapshot::new(recipients, Some(recipients_path)),
        })
    }

    #[cfg(test)]
    pub(crate) fn path(&self) -> &Path {
        self.held.path().expect("the sent-threads list has a path")
    }

    pub(crate) fn contains(&self, thread: &str) -> bool {
        self.held.read(|held| {
            held.sent
                .iter()
                .chain(&held.received)
                .any(|other| other == thread)
        })
    }

    /// Whether this instance sent or opened `thread`, as opposed to only receiving it.
    pub(crate) fn was_sent(&self, thread: &str) -> bool {
        self.held
            .read(|held| held.sent.iter().any(|other| other == thread))
    }

    /// The threads this instance sent, newest first.
    pub(crate) fn sent(&self) -> Vec<String> {
        self.held
            .read(|held| held.sent.iter().rev().cloned().collect())
    }

    /// The session and user the message that opened `thread` was sent to.
    pub(crate) fn recipient(&self, thread: &str) -> Option<SentRecipient> {
        self.recipients.read(|recipients| {
            recipients
                .iter()
                .rev()
                .find(|recipient| recipient.thread == thread)
                .cloned()
        })
    }

    /// Records where the message that opened `thread` went, newest last and capped as
    /// the threads are. A recipient already on record for the thread is kept: the thread
    /// belongs to the session it was first sent to.
    pub(crate) fn record_recipient(&self, thread: &str, destination: &str, identity: &str) {
        if !is_wire_id(thread) || destination.is_empty() {
            return;
        }
        self.recipients.change(
            |recipients| {
                if recipients
                    .iter()
                    .any(|recipient| recipient.thread == thread)
                {
                    return ((), None);
                }
                recipients.push_back(SentRecipient {
                    thread: thread.to_string(),
                    destination: destination.to_string(),
                    identity: identity.to_string(),
                });
                while recipients.len() > SENT_THREADS_MAX_ENTRIES {
                    recipients.pop_front();
                }
                let file = SentRecipientsFile {
                    version: SENT_RECIPIENTS_VERSION,
                    recipients: recipients.iter().cloned().collect(),
                };
                (
                    (),
                    Some(
                        serde_json::to_vec(&file)
                            .context("Failed to serialize the mesh sent-recipients list"),
                    ),
                )
            },
            |path, json| {
                let written = json.and_then(|json| write_atomically_owner_only(path, &json));
                if let Err(err) = written {
                    warn!(
                        "Mesh sent-recipients list '{}' could not be written ({}); a follow-up on this thread works until the node stops",
                        path.display(),
                        redact_hashes(&format!("{err:#}"))
                    );
                }
            },
        );
    }

    /// Records `thread` as one this instance sent or opened, moving it out of the
    /// received list if a peer named it first.
    pub(crate) fn record_sent(&self, thread: &str) -> Result<()> {
        self.record(thread, |held| {
            let was_received = held.received.iter().any(|other| other == thread);
            if was_received {
                held.received.retain(|other| other != thread);
            }
            Held::bump(&mut held.sent, thread) || was_received
        })
    }

    /// Records `thread` as one a peer sent. A thread this instance sent stays in the sent
    /// list, only moved to its newest end, so a peer cannot make it the first evicted.
    pub(crate) fn record_received(&self, thread: &str) -> Result<()> {
        self.record(thread, |held| {
            if held.sent.iter().any(|other| other == thread) {
                Held::bump(&mut held.sent, thread)
            } else {
                Held::bump(&mut held.received, thread)
            }
        })
    }

    /// Applies `change` to the lists unless `thread` is not a wire id, then writes the
    /// file if `change` reports it changed them. The lists in memory keep the change when
    /// the write fails, so the thread can still be continued until the node stops.
    fn record(&self, thread: &str, change: impl FnOnce(&mut Held) -> bool) -> Result<()> {
        if !is_wire_id(thread) {
            return Ok(());
        }
        self.held
            .change(
                |held| {
                    if !change(held) {
                        return ((), None);
                    }
                    held.evict_over_cap();
                    let file = SentThreadsFile {
                        version: SENT_THREADS_VERSION,
                        sent: held.sent.iter().cloned().collect(),
                        received: held.received.iter().cloned().collect(),
                    };
                    (
                        (),
                        Some(
                            serde_json::to_vec(&file)
                                .context("Failed to serialize the mesh sent-threads list"),
                        ),
                    )
                },
                |path, json| write_atomically_owner_only(path, &json?),
            )
            .1
            .unwrap_or(Ok(()))
    }
}

/// `sent-recipients-<instance_id>.json` beside `sent-threads-<instance_id>.json`, so the
/// threads files `instances_holding_thread` reads never include it.
fn recipients_path_of(threads: &Path) -> PathBuf {
    let name = threads
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("sent-threads.json");
    let recipients = match name.strip_prefix("sent-threads") {
        Some(rest) => format!("sent-recipients{rest}"),
        None => format!("{name}.recipients"),
    };
    threads.with_file_name(recipients)
}

/// Deletes the list and lock in `dir` that earlier builds shared between every session
/// of the cache dir. A file that cannot be deleted is only logged: nothing reads it.
fn remove_shared_leftovers(dir: &Path) {
    for name in SHARED_LEFTOVERS {
        let path = dir.join(name);
        match fs::remove_file(&path) {
            Ok(()) => debug!(
                "Deleted the shared mesh sent-threads file '{}'; each session now keeps its own list",
                path.display()
            ),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => debug!(
                "The shared mesh sent-threads file '{}' could not be deleted ({}); nothing reads it",
                path.display(),
                redact_hashes(&err.to_string())
            ),
        }
    }
}

enum ListParse {
    Version(u64),
    Corrupt(Unusable),
}

/// Why a list file cannot be used: `cause` says in plain words what is wrong with it;
/// `error` is the reader's or parser's own account.
struct Unusable {
    cause: String,
    error: String,
}

impl ListFile {
    fn name(self) -> &'static str {
        match self {
            Self::Threads => "sent-threads list",
            Self::Recipients => "sent-recipients list",
        }
    }

    fn version(self) -> u64 {
        match self {
            Self::Threads => SENT_THREADS_VERSION,
            Self::Recipients => SENT_RECIPIENTS_VERSION,
        }
    }

    /// Reads the file at `path` without touching it. A readable version other than
    /// `version` is refused, and the file is left in place. Otherwise the result is the
    /// file, `None` when it is missing, or why it cannot be used, which `kept` acts on.
    fn read<T: DeserializeOwned>(self, path: &Path) -> Result<Result<Option<T>, Unusable>> {
        match fs::read(path) {
            Ok(bytes) => match self.parse(&bytes) {
                Ok(file) => Ok(Ok(Some(file))),
                Err(ListParse::Version(found)) => bail!(version_refusal(
                    self.name(),
                    path,
                    None,
                    found,
                    self.version(),
                    Remedy::Cache
                )),
                Err(ListParse::Corrupt(unusable)) => Ok(Err(unusable)),
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Ok(None)),
            Err(err) => Ok(Err(Unusable {
                cause: "could not be read".to_string(),
                error: err.to_string(),
            })),
        }
    }

    /// The file `read` returned, or `None` when the list starts empty: a file that
    /// cannot be used is set aside as `set_aside` says.
    fn kept<T>(self, path: &Path, read: Result<Option<T>, Unusable>) -> Option<T> {
        read.unwrap_or_else(|unusable| {
            self.set_aside(path, &unusable.cause, &unusable.error);
            None
        })
    }

    /// Reads the version alone first so a file from another layout is refused by its
    /// version rather than set aside as corrupt for whatever field that layout added or
    /// dropped.
    fn parse<T: DeserializeOwned>(self, bytes: &[u8]) -> Result<T, ListParse> {
        let probe: VersionProbe = serde_json::from_slice(bytes).map_err(|err| {
            ListParse::Corrupt(Unusable {
                cause: unversioned_cause(self.version()),
                error: err.to_string(),
            })
        })?;
        if probe.version != self.version() {
            return Err(ListParse::Version(probe.version));
        }
        serde_json::from_slice(bytes).map_err(|err| {
            ListParse::Corrupt(Unusable {
                cause: format!("is not a version-{} {}", self.version(), self.name()),
                error: err.to_string(),
            })
        })
    }

    /// Warns about a list that cannot be used, `cause` first and the raw `error` after
    /// it, then what starting it empty costs, and renames it to `<path>.corrupt`,
    /// replacing any earlier one. A failed rename is only warned about; the file is cache
    /// and nothing downstream depends on the move.
    fn set_aside(self, path: &Path, cause: &str, error: &str) {
        let aside = path.with_extension("json.corrupt");
        warn!(
            "Mesh {} '{}' {} ({}). Starting with an empty list, so {}. Nothing else needs to be done; delete '{}' once you no longer need it.",
            self.name(),
            path.display(),
            redact_hashes(cause),
            redact_hashes(error),
            match self {
                Self::Threads =>
                    "mesh__send and mesh__ask refuse an earlier thread until the peer writes in it again; omit thread to start a new conversation",
                Self::Recipients =>
                    "a follow-up on an earlier thread goes to the one session that replied in it, and is refused when none or several did",
            },
            aside.display()
        );
        if let Err(err) = fs::rename(path, &aside) {
            warn!(
                "Mesh {} '{}' could not be moved to '{}' ({}), so it will be read and set aside again at the next start. Remove or move the file at '{}' to stop this warning.",
                self.name(),
                path.display(),
                aside.display(),
                redact_hashes(&err.to_string()),
                path.display()
            );
        }
    }
}

/// The instances on `cache_dir` whose list holds `thread`, sent or received, sorted.
/// Each `sent-threads-<instance_id>.json` is read as it stands and never written, moved
/// or deleted, since the session it belongs to may be running: `SentThreads::open` is
/// for a session's own list only. A file that cannot be read or parsed, or is of another
/// version, counts as not holding the thread.
pub(crate) fn instances_holding_thread(cache_dir: &Path, thread: &str) -> Vec<String> {
    let Ok(entries) = fs::read_dir(mesh_cache_dir(cache_dir)) else {
        return Vec::new();
    };
    let mut holders: Vec<String> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let instance_id = name
                .to_str()?
                .strip_prefix("sent-threads-")?
                .strip_suffix(".json")?;
            if instance_id.is_empty() {
                return None;
            }
            let file: SentThreadsFile = ListFile::Threads
                .parse(&fs::read(entry.path()).ok()?)
                .ok()?;
            file.sent
                .iter()
                .chain(&file.received)
                .any(|held| held == thread)
                .then(|| instance_id.to_string())
        })
        .collect();
    holders.sort();
    holders
}

#[cfg(test)]
mod tests {
    use super::super::ordered_snapshot::observations::{
        arrivals_on, state_free_at_writes, wait_for_a_change_on,
    };
    use super::super::test_support::TempDir;
    use super::*;
    use crate::testing::{install_log_collector, warn_snapshot};

    fn store(tmp: &TempDir) -> SentThreads {
        SentThreads::open(&tmp.path, "inst").unwrap()
    }

    fn sent(store: &SentThreads) -> Vec<String> {
        store.held.read(|held| held.sent.iter().cloned().collect())
    }

    fn received(store: &SentThreads) -> Vec<String> {
        store
            .held
            .read(|held| held.received.iter().cloned().collect())
    }

    fn written(path: &Path) -> SentThreadsFile {
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    }

    /// The recipients file is written once the list is let go, so a slow disk keeps
    /// no follow-up lookup waiting; the write still lands, oldest first.
    #[test]
    fn a_recipient_is_written_with_the_recipient_list_unlocked() {
        let tmp = TempDir::new("sent-threads-recipient-unlocked");
        let threads = store(&tmp);
        let (first, second) = ("a1".repeat(16), "a2".repeat(16));
        threads.record_recipient(&first, &"d1".repeat(16), &"e1".repeat(16));
        threads.record_recipient(&second, &"d2".repeat(16), &"e2".repeat(16));

        assert_eq!(
            state_free_at_writes(&recipients_path_of(threads.path())),
            [true, true]
        );
        let reopened = store(&tmp);
        assert_eq!(
            reopened
                .recipient(&first)
                .map(|recipient| recipient.destination),
            Some("d1".repeat(16))
        );
        assert_eq!(
            reopened
                .recipient(&second)
                .map(|recipient| recipient.destination),
            Some("d2".repeat(16))
        );
    }

    #[test]
    fn the_file_is_per_instance_under_the_mesh_cache() {
        let tmp = TempDir::new("sent-threads-path");
        assert_eq!(
            store(&tmp).path(),
            tmp.path.join("mesh").join("sent-threads-inst.json")
        );
    }

    /// Another session's list is read, never set aside: a thread in either list names
    /// the session, and a corrupt file, one of another version, a set-aside copy and the
    /// list earlier builds shared name nobody and are left byte for byte.
    #[test]
    fn instances_holding_a_thread_are_read_without_touching_any_file() {
        let tmp = TempDir::new("sent-threads-holders");
        let a = SentThreads::open(&tmp.path, "inst-a").unwrap();
        a.record_sent("t-shared").unwrap();
        let b = SentThreads::open(&tmp.path, "inst-b").unwrap();
        b.record_received("t-shared").unwrap();
        b.record_received("t-b").unwrap();
        let dir = tmp.path.join("mesh");
        fs::write(dir.join("sent-threads-broken.json"), b"{not json").unwrap();
        fs::write(
            dir.join("sent-threads-future.json"),
            br#"{"version":99,"sent":["t-shared"],"received":[]}"#,
        )
        .unwrap();
        fs::write(
            dir.join("sent-threads-aside.json.corrupt"),
            br#"{"version":1,"sent":["t-shared"],"received":[]}"#,
        )
        .unwrap();
        fs::write(
            dir.join("sent-threads.json"),
            br#"{"version":1,"sent":["t-shared"],"received":[]}"#,
        )
        .unwrap();
        let before: Vec<(PathBuf, Vec<u8>)> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|entry| (entry.path(), fs::read(entry.path()).unwrap()))
            .collect();

        assert_eq!(
            instances_holding_thread(&tmp.path, "t-shared"),
            ["inst-a", "inst-b"]
        );
        assert_eq!(instances_holding_thread(&tmp.path, "t-b"), ["inst-b"]);
        assert!(instances_holding_thread(&tmp.path, "t-none").is_empty());
        assert!(instances_holding_thread(&tmp.path.join("nowhere"), "t-b").is_empty());

        let after: Vec<(PathBuf, Vec<u8>)> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|entry| (entry.path(), fs::read(entry.path()).unwrap()))
            .collect();
        assert_eq!(after.len(), before.len());
        for (path, bytes) in before {
            assert_eq!(
                fs::read(&path).unwrap(),
                bytes,
                "{} changed",
                path.display()
            );
        }
    }

    #[test]
    fn load_of_missing_file_is_empty_and_creates_nothing() {
        let tmp = TempDir::new("sent-threads-missing");

        let store = store(&tmp);

        assert!(sent(&store).is_empty());
        assert!(received(&store).is_empty());
        assert!(!tmp.path.join("mesh").exists());
    }

    /// Two sessions of one identity on one cache dir keep apart: a thread one records
    /// is unknown to the other, opened before or after, and each reopens with its own.
    #[test]
    fn each_instance_keeps_its_own_threads() {
        let tmp = TempDir::new("sent-threads-per-session");
        let a = SentThreads::open(&tmp.path, "inst-a").unwrap();
        let c = SentThreads::open(&tmp.path, "inst-c").unwrap();

        a.record_sent("m-a").unwrap();
        c.record_received("t-c").unwrap();

        assert!(!c.contains("m-a"));
        assert!(!a.contains("t-c"));
        assert!(
            !SentThreads::open(&tmp.path, "inst-c")
                .unwrap()
                .contains("m-a")
        );
        let resumed = SentThreads::open(&tmp.path, "inst-a").unwrap();
        assert!(
            resumed.contains("m-a"),
            "a resumed session keeps its threads"
        );
        assert!(!resumed.contains("t-c"));
    }

    #[test]
    fn opening_deletes_the_shared_list_and_its_lock_unread() {
        let tmp = TempDir::new("sent-threads-shared-leftovers");
        let dir = tmp.path.join("mesh");
        fs::create_dir_all(&dir).unwrap();
        let shared = dir.join("sent-threads.json");
        fs::write(
            &shared,
            br#"{"version": 1, "sent": ["m-old"], "received": ["t-old"]}"#,
        )
        .unwrap();
        let lock = dir.join("sent-threads.json.lock");
        fs::write(&lock, b"").unwrap();
        let aside = dir.join("sent-threads.json.corrupt");
        fs::write(&aside, b"{not json").unwrap();

        let store = store(&tmp);

        assert!(!shared.exists(), "the shared list is deleted");
        assert!(!lock.exists(), "and its lock");
        assert!(!store.contains("m-old"), "and the list is never read");
        assert!(!store.contains("t-old"));
        assert!(aside.exists(), "a set-aside file is the user's to delete");
    }

    #[test]
    fn recorded_threads_are_written_as_version_1_and_reload() {
        let tmp = TempDir::new("sent-threads-reload");
        let first = store(&tmp);

        first.record_sent("m-1").unwrap();
        first.record_received("t-1").unwrap();
        first.record_sent("m-2").unwrap();

        let file = written(first.path());
        assert_eq!(file.version, 1);
        assert_eq!(file.sent, vec!["m-1", "m-2"]);
        assert_eq!(file.received, vec!["t-1"]);
        let reloaded = store(&tmp);
        assert_eq!(sent(&reloaded), vec!["m-1", "m-2"]);
        assert_eq!(received(&reloaded), vec!["t-1"]);
        assert!(reloaded.contains("t-1"));
        assert!(reloaded.contains("m-2"));
        assert!(!reloaded.contains("t-2"));
    }

    #[test]
    fn a_thread_that_is_not_a_wire_id_is_not_recorded() {
        let tmp = TempDir::new("sent-threads-not-an-id");
        let store = store(&tmp);

        store.record_sent("has a space").unwrap();
        store.record_received("").unwrap();

        assert!(sent(&store).is_empty());
        assert!(received(&store).is_empty());
        assert!(
            !store.path().exists(),
            "nothing changed, so nothing is written"
        );
    }

    #[test]
    fn recording_a_held_thread_again_moves_it_to_newest_within_its_list() {
        let tmp = TempDir::new("sent-threads-move");
        let store = store(&tmp);
        for thread in ["a", "b", "c"] {
            store.record_sent(thread).unwrap();
            store.record_received(&format!("r-{thread}")).unwrap();
        }

        store.record_sent("a").unwrap();
        store.record_received("r-a").unwrap();

        assert_eq!(sent(&store), vec!["b", "c", "a"]);
        assert_eq!(received(&store), vec!["r-b", "r-c", "r-a"]);
        let file = written(store.path());
        assert_eq!(file.sent, vec!["b", "c", "a"]);
        assert_eq!(file.received, vec!["r-b", "r-c", "r-a"]);
    }

    #[test]
    fn a_sent_thread_is_never_downgraded_to_received() {
        let tmp = TempDir::new("sent-threads-no-downgrade");
        let store = store(&tmp);
        store.record_sent("m-1").unwrap();
        store.record_sent("m-2").unwrap();

        store.record_received("m-1").unwrap();

        assert_eq!(sent(&store), vec!["m-2", "m-1"]);
        assert!(received(&store).is_empty());
    }

    #[test]
    fn sending_a_received_thread_moves_it_to_the_sent_list() {
        let tmp = TempDir::new("sent-threads-upgrade");
        let store = store(&tmp);
        store.record_received("t-1").unwrap();

        store.record_sent("t-1").unwrap();

        assert_eq!(sent(&store), vec!["t-1"]);
        assert!(received(&store).is_empty());
        let file = written(store.path());
        assert_eq!(file.sent, vec!["t-1"]);
        assert!(file.received.is_empty());
    }

    #[test]
    fn recording_the_newest_thread_again_skips_the_write() {
        let tmp = TempDir::new("sent-threads-unchanged");
        let store = store(&tmp);
        store.record_sent("m-1").unwrap();
        store.record_received("t-1").unwrap();
        fs::remove_file(store.path()).unwrap();

        store.record_sent("m-1").unwrap();
        store.record_received("t-1").unwrap();
        store.record_received("m-1").unwrap();

        assert!(
            !store.path().exists(),
            "nothing changed, so nothing is written"
        );
    }

    mod record_order_tests {
        use super::*;

        /// Two threads recording at once: each write is the snapshot its change took, and
        /// the writes land in the order those snapshots were taken, so the file left
        /// behind is the newest snapshot, the lists as they are in memory, never an
        /// older one written last.
        #[test]
        fn racing_records_leave_the_newest_snapshot_on_disk() {
            let tmp = TempDir::new("sent-threads-race");
            let store = store(&tmp);
            for round in 0..10 {
                std::thread::scope(|scope| {
                    for side in ["a", "b"] {
                        let store = &store;
                        scope.spawn(move || {
                            for i in 0..10 {
                                store.record_sent(&format!("{side}-{round}-{i}")).unwrap();
                            }
                        });
                    }
                });

                let file = written(store.path());
                assert_eq!(file.sent, sent(&store), "round {round}");
                assert_eq!(file.received, received(&store), "round {round}");
            }
            assert_eq!(sent(&store).len(), 10 * 2 * 10);
        }

        /// A change waiting for another's write to finish holds neither list, so a
        /// reader gets it at once; the waiting change still reaches the file after.
        #[test]
        fn a_writer_waiting_on_another_write_leaves_the_lists_to_readers() {
            let tmp = TempDir::new("sent-threads-two-writers");
            let threads = store(&tmp);
            let thread = "a1".repeat(16);
            let threads_path = threads.path().to_path_buf();
            let recipients_path = recipients_path_of(&threads_path);
            let wait = std::time::Duration::from_secs(2);
            let (threads_free, recipients_free) = std::thread::scope(|scope| {
                let first_write = threads.held.order_for_test().lock();
                let first_recipient_write = threads.recipients.order_for_test().lock();
                let threads_since = arrivals_on(&threads_path);
                let recipients_since = arrivals_on(&recipients_path);
                let second = scope.spawn(|| threads.record_sent(&thread));
                let second_recipient = scope.spawn(|| {
                    threads.record_recipient(&thread, &"d1".repeat(16), &"e1".repeat(16));
                });
                wait_for_a_change_on(&threads_path, threads_since, wait);
                wait_for_a_change_on(&recipients_path, recipients_since, wait);
                let threads_free = threads.held.state_for_test().try_lock_for(wait).is_some();
                let recipients_free = threads
                    .recipients
                    .state_for_test()
                    .try_lock_for(wait)
                    .is_some();
                drop(first_write);
                drop(first_recipient_write);
                second.join().unwrap().unwrap();
                second_recipient.join().unwrap();
                (threads_free, recipients_free)
            });

            assert!(threads_free, "a reader waited behind a queued thread write");
            assert!(
                recipients_free,
                "a reader waited behind a queued recipient write"
            );
            assert_eq!(written(threads.path()).sent, std::slice::from_ref(&thread));
            assert_eq!(
                store(&tmp)
                    .recipient(&thread)
                    .map(|recipient| recipient.destination),
                Some("d1".repeat(16))
            );
        }
    }

    #[test]
    fn received_threads_beyond_the_cap_evict_received_ones_and_no_sent_one() {
        let tmp = TempDir::new("sent-threads-received-flood");
        let store = store(&tmp);
        let own: Vec<String> = (0..10).map(|i| format!("m-{i}")).collect();
        for thread in &own {
            store.record_sent(thread).unwrap();
        }

        for i in 0..1100 {
            store.record_received(&format!("r-{i}")).unwrap();
        }

        assert_eq!(sent(&store), own);
        for thread in &own {
            assert!(store.contains(thread), "{thread} was evicted");
        }
        let received = received(&store);
        assert_eq!(received.len(), SENT_THREADS_MAX_ENTRIES - own.len());
        assert_eq!(
            received.last().map(String::as_str),
            Some("r-1099"),
            "the newest received thread is kept"
        );
        assert!(!store.contains("r-0"), "the oldest received is evicted");
        let file = written(store.path());
        assert_eq!(
            file.sent.len() + file.received.len(),
            SENT_THREADS_MAX_ENTRIES
        );
    }

    #[test]
    fn the_oldest_sent_thread_is_evicted_at_the_cap_once_no_received_one_is_left() {
        let tmp = TempDir::new("sent-threads-cap");
        let store = store(&tmp);
        store.record_received("r-0").unwrap();

        for i in 0..=SENT_THREADS_MAX_ENTRIES {
            store.record_sent(&format!("m-{i}")).unwrap();
        }

        let threads = sent(&store);
        assert_eq!(threads.len(), SENT_THREADS_MAX_ENTRIES);
        assert!(received(&store).is_empty(), "the received one goes first");
        assert!(!store.contains("m-0"), "then the oldest sent one");
        assert_eq!(threads[0], "m-1");
        assert_eq!(
            threads.last().map(String::as_str),
            Some(format!("m-{SENT_THREADS_MAX_ENTRIES}").as_str())
        );
        assert_eq!(written(store.path()).sent, threads);
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial(umask)]
    fn the_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let _umask = crate::testing::UmaskGuard::zero();
        let tmp = TempDir::new("sent-threads-owner-only");
        let store = store(&tmp);

        store.record_sent("m-1").unwrap();

        let mode = fs::metadata(store.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial(umask)]
    fn the_recipients_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let _umask = crate::testing::UmaskGuard::zero();
        let tmp = TempDir::new("sent-threads-recipients-owner-only");
        let store = store(&tmp);

        store.record_recipient("m-1", "d-1", "e-1");

        let path = recipients_path_of(store.path());
        let mode = fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn the_lists_are_written_as_compact_json() {
        let tmp = TempDir::new("sent-threads-bytes");
        let store = store(&tmp);

        store.record_sent("m-1").unwrap();
        store.record_received("t-1").unwrap();
        store.record_recipient("m-1", "d-1", "e-1");
        store.record_recipient("m-2", "d-2", "");

        assert_eq!(
            fs::read(store.path()).unwrap(),
            br#"{"version":1,"sent":["m-1"],"received":["t-1"]}"#
        );
        assert_eq!(
            fs::read(recipients_path_of(store.path())).unwrap(),
            br#"{"version":1,"recipients":[{"thread":"m-1","destination":"d-1","identity":"e-1"},{"thread":"m-2","destination":"d-2","identity":""}]}"#
        );
    }

    /// A thread already on record keeps its first recipient, and a thread that is not a
    /// wire id or a recipient with no destination is not recorded; none of them writes.
    #[test]
    fn a_recipient_that_changes_nothing_skips_the_write() {
        let tmp = TempDir::new("sent-threads-recipient-unchanged");
        let store = store(&tmp);
        let path = recipients_path_of(store.path());
        store.record_recipient("m-1", "d-1", "e-1");
        fs::remove_file(&path).unwrap();

        store.record_recipient("m-1", "d-2", "e-2");
        store.record_recipient("has a space", "d-1", "e-1");
        store.record_recipient("m-2", "", "e-1");

        assert!(!path.exists(), "nothing changed, so nothing is written");
        assert_eq!(
            store
                .recipient("m-1")
                .map(|recipient| recipient.destination),
            Some("d-1".to_string())
        );
        assert_eq!(store.recipient("has a space"), None);
        assert_eq!(store.recipient("m-2"), None);
    }

    /// A failed threads write is the caller's error, and the lists in memory keep the
    /// change.
    #[test]
    fn a_failed_threads_write_is_returned_and_the_change_kept() {
        let tmp = TempDir::new("sent-threads-write-fails");
        let store = store(&tmp);
        fs::create_dir_all(store.path()).unwrap();

        let err = store.record_sent("m-1").unwrap_err();

        assert!(
            format!("{err:#}")
                .starts_with(&format!("Failed to write '{}': ", store.path().display())),
            "{err:#}"
        );
        assert!(store.contains("m-1"));
    }

    /// A failed recipients write is only warned about, and the recipient is kept in
    /// memory.
    #[test]
    fn a_failed_recipients_write_is_warned_about_and_the_recipient_kept() {
        install_log_collector();
        let tmp = TempDir::new("sent-threads-recipient-write-fails");
        let store = store(&tmp);
        let path = recipients_path_of(store.path());
        fs::create_dir_all(&path).unwrap();

        store.record_recipient("m-1", "d-1", "e-1");

        assert_eq!(
            store
                .recipient("m-1")
                .map(|recipient| recipient.destination),
            Some("d-1".to_string())
        );
        let path_text = path.display().to_string();
        let warns = warn_snapshot();
        assert!(
            warns.iter().any(|message| message.starts_with(&format!(
                "Mesh sent-recipients list '{path_text}' could not be written (Failed to write '{path_text}': "
            )) && message.ends_with(
                "); a follow-up on this thread works until the node stops"
            )),
            "no warning names {path_text}; captured: {warns:#?}"
        );
    }

    #[test]
    fn load_sets_aside_a_corrupt_file_and_starts_empty() {
        install_log_collector();
        let tmp = TempDir::new("sent-threads-corrupt");
        let path = tmp.path.join("sent-threads-inst.json");
        let aside = tmp.path.join("sent-threads-inst.json.corrupt");
        fs::write(&path, b"{not json").unwrap();

        let store =
            SentThreads::load(path.clone()).expect("a corrupt list must not block the load");

        assert!(sent(&store).is_empty());
        assert!(received(&store).is_empty());
        assert!(!path.exists(), "the corrupt file must be moved aside");
        assert_eq!(fs::read(&aside).unwrap(), b"{not json");
        let path_text = path.display().to_string();
        let warns = warn_snapshot();
        assert!(
            warns.iter().any(|message| message.contains(&path_text)
                && message.contains(&unversioned_cause(SENT_THREADS_VERSION))
                && message.contains(&format!(
                    "until the peer writes in it again; omit thread to start a new conversation. Nothing else needs to be done; delete '{}' once you no longer need it.",
                    aside.display()
                ))),
            "no warning names {path_text}; captured: {warns:#?}"
        );
        assert_warned(&threads_set_aside_warning(
            &path,
            &unversioned_cause(SENT_THREADS_VERSION),
            &parse_error::<VersionProbe>(b"{not json"),
        ));
    }

    /// A file with a readable version 1 but another shape is not a list this build can
    /// use: it is set aside like any corrupt file and named for what it is not.
    #[test]
    fn load_sets_aside_an_earlier_shape_under_version_1_and_starts_empty() {
        install_log_collector();
        let tmp = TempDir::new("sent-threads-earlier-shape");
        let path = tmp.path.join("sent-threads-inst.json");
        let aside = tmp.path.join("sent-threads-inst.json.corrupt");
        let bytes = br#"{"version":1,"threads":["m-1"]}"#;
        fs::write(&path, bytes).unwrap();

        let store =
            SentThreads::load(path.clone()).expect("an earlier shape must not block the load");

        assert!(sent(&store).is_empty());
        assert!(received(&store).is_empty());
        assert!(!store.contains("m-1"));
        assert!(!path.exists(), "the file must be moved aside");
        assert_eq!(fs::read(&aside).unwrap(), bytes);
        let path_text = path.display().to_string();
        let warns = warn_snapshot();
        assert!(
            warns.iter().any(|message| message.contains(&path_text)
                && message.contains("is not a version-1 sent-threads list (")),
            "no warning names {path_text}; captured: {warns:#?}"
        );
    }

    /// The warning a recipients file set aside at `path` is reported with.
    fn recipients_set_aside_warning(path: &Path, cause: &str, error: &str) -> String {
        format!(
            "Mesh sent-recipients list '{}' {cause} ({error}). Starting with an empty list, so a follow-up on an earlier thread goes to the one session that replied in it, and is refused when none or several did. Nothing else needs to be done; delete '{}' once you no longer need it.",
            path.display(),
            path.with_extension("json.corrupt").display()
        )
    }

    /// The warning a threads file set aside at `path` is reported with.
    fn threads_set_aside_warning(path: &Path, cause: &str, error: &str) -> String {
        format!(
            "Mesh sent-threads list '{}' {cause} ({error}). Starting with an empty list, so mesh__send and mesh__ask refuse an earlier thread until the peer writes in it again; omit thread to start a new conversation. Nothing else needs to be done; delete '{}' once you no longer need it.",
            path.display(),
            path.with_extension("json.corrupt").display()
        )
    }

    fn assert_warned(expected: &str) {
        let warns = warn_snapshot();
        assert!(
            warns.iter().any(|message| message == expected),
            "no warning reads {expected:?}; captured: {warns:#?}"
        );
    }

    /// The parser's account of why `bytes` is not a `T`.
    fn parse_error<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> String {
        match serde_json::from_slice::<T>(bytes) {
            Ok(_) => panic!("{} parses", String::from_utf8_lossy(bytes)),
            Err(err) => err.to_string(),
        }
    }

    /// A corrupt recipients file is set aside as a corrupt threads list is, and the
    /// threads list beside it still loads.
    #[test]
    fn load_sets_aside_a_corrupt_recipients_file_and_starts_empty() {
        install_log_collector();
        let tmp = TempDir::new("sent-recipients-corrupt");
        let path = tmp.path.join("sent-threads-inst.json");
        let recipients = recipients_path_of(&path);
        let aside = tmp.path.join("sent-recipients-inst.json.corrupt");
        fs::write(&path, br#"{"version":1,"sent":["m-1"],"received":[]}"#).unwrap();
        fs::write(&recipients, b"{not json").unwrap();

        let store =
            SentThreads::load(path).expect("a corrupt recipients list must not block the load");

        assert!(store.contains("m-1"), "the threads list loads as before");
        assert_eq!(store.recipient("m-1"), None);
        assert!(store.recipients.read(|recipients| recipients.is_empty()));
        assert!(!recipients.exists(), "the corrupt file must be moved aside");
        assert_eq!(fs::read(&aside).unwrap(), b"{not json");
        assert_warned(&recipients_set_aside_warning(
            &recipients,
            &unversioned_cause(SENT_RECIPIENTS_VERSION),
            &parse_error::<VersionProbe>(b"{not json"),
        ));
    }

    /// Writes `bytes` as the recipients file beside an empty threads list, loads it and
    /// checks the file was set aside byte for byte with the warning `cause` names.
    fn assert_recipients_set_aside(tag: &str, bytes: &[u8], cause: &str, error: &str) {
        install_log_collector();
        let tmp = TempDir::new(tag);
        let path = tmp.path.join("sent-threads-inst.json");
        let recipients = recipients_path_of(&path);
        fs::write(&recipients, bytes).unwrap();

        let store =
            SentThreads::load(path).expect("a recipients list set aside must not block the load");

        assert_eq!(store.recipient("m-1"), None);
        assert!(store.recipients.read(|recipients| recipients.is_empty()));
        assert!(!recipients.exists(), "the file must be moved aside");
        assert_eq!(
            fs::read(recipients.with_extension("json.corrupt")).unwrap(),
            bytes
        );
        assert_warned(&recipients_set_aside_warning(&recipients, cause, error));
    }

    #[test]
    fn load_sets_aside_an_unversioned_recipients_file() {
        let unversioned = unversioned_cause(SENT_RECIPIENTS_VERSION);
        assert_recipients_set_aside(
            "sent-recipients-empty",
            b"",
            &unversioned,
            &parse_error::<VersionProbe>(b""),
        );
        let bytes = br#"{"recipients":[]}"#;
        assert_recipients_set_aside(
            "sent-recipients-unversioned",
            bytes,
            &unversioned,
            &parse_error::<VersionProbe>(bytes),
        );
    }

    /// A readable version 1 with a field the layout does not have, or an entry that is
    /// not a recipient, is set aside and named for what it is not.
    #[test]
    fn load_sets_aside_a_recipients_file_of_another_shape_under_version_1() {
        let cause = "is not a version-1 sent-recipients list";
        let unknown_field = br#"{"version":1,"recipients":[],"threads":["m-1"]}"#;
        assert_recipients_set_aside(
            "sent-recipients-unknown-field",
            unknown_field,
            cause,
            &parse_error::<SentRecipientsFile>(unknown_field),
        );
        let bad_entry = br#"{"version":1,"recipients":[{"thread":"m-1"}]}"#;
        assert_recipients_set_aside(
            "sent-recipients-bad-entry",
            bad_entry,
            cause,
            &parse_error::<SentRecipientsFile>(bad_entry),
        );
    }

    /// A recipients file that cannot be moved aside is warned about twice, and left
    /// where it is to be read again at the next start.
    #[test]
    fn a_recipients_file_that_cannot_be_moved_aside_is_warned_about() {
        install_log_collector();
        let tmp = TempDir::new("sent-recipients-stuck");
        let path = tmp.path.join("sent-threads-inst.json");
        let recipients = recipients_path_of(&path);
        let aside = recipients.with_extension("json.corrupt");
        fs::write(&recipients, b"{not json").unwrap();
        fs::create_dir_all(&aside).unwrap();
        fs::write(aside.join("keep"), b"").unwrap();

        let store =
            SentThreads::load(path).expect("a stuck recipients list must not block the load");

        assert_eq!(store.recipient("m-1"), None);
        assert!(store.recipients.read(|recipients| recipients.is_empty()));
        assert_eq!(fs::read(&recipients).unwrap(), b"{not json");
        assert!(aside.join("keep").exists());
        assert_warned(&recipients_set_aside_warning(
            &recipients,
            &unversioned_cause(SENT_RECIPIENTS_VERSION),
            &parse_error::<VersionProbe>(b"{not json"),
        ));
        let rename_error = fs::rename(&recipients, &aside).unwrap_err().to_string();
        assert_warned(&format!(
            "Mesh sent-recipients list '{}' could not be moved to '{}' ({rename_error}), so it will be read and set aside again at the next start. Remove or move the file at '{}' to stop this warning.",
            recipients.display(),
            aside.display(),
            recipients.display()
        ));
    }

    /// A recipients path that is a directory reads as an error other than missing on
    /// every platform, so it stands in for a file that cannot be read.
    #[test]
    fn load_sets_aside_a_recipients_file_that_cannot_be_read() {
        install_log_collector();
        let tmp = TempDir::new("sent-recipients-unreadable");
        let path = tmp.path.join("sent-threads-inst.json");
        let recipients = recipients_path_of(&path);
        let aside = recipients.with_extension("json.corrupt");
        fs::create_dir_all(&recipients).unwrap();
        let read_error = fs::read(&recipients).unwrap_err().to_string();

        let store =
            SentThreads::load(path).expect("an unreadable recipients list must not block the load");

        assert_eq!(store.recipient("m-1"), None);
        assert!(store.recipients.read(|recipients| recipients.is_empty()));
        assert!(!recipients.exists(), "the path must be moved aside");
        assert!(aside.is_dir());
        assert_warned(&recipients_set_aside_warning(
            &recipients,
            "could not be read",
            &read_error,
        ));
    }

    /// A recipients file of a version this build does not write is refused as a threads
    /// list of one is, and the file left in place.
    fn assert_recipients_version_is_refused(tag: &str, found: u64, cause: &str) {
        let tmp = TempDir::new(tag);
        let path = tmp.path.join("sent-threads-inst.json");
        let recipients = recipients_path_of(&path);
        let bytes = serde_json::to_vec(&serde_json::json!({
            "version": found,
            "recipients": [],
        }))
        .unwrap();
        fs::write(&recipients, &bytes).unwrap();

        let err = match SentThreads::load(path) {
            Ok(_) => panic!("a version {found} recipients list must be refused"),
            Err(err) => err.to_string(),
        };

        assert_eq!(
            err,
            version_refusal(
                "sent-recipients list",
                &recipients,
                None,
                found,
                SENT_RECIPIENTS_VERSION,
                Remedy::Cache
            )
        );
        assert!(err.contains(&recipients.display().to_string()), "{err}");
        assert!(err.contains(cause), "{err}");
        assert_eq!(
            fs::read(&recipients).unwrap(),
            bytes,
            "a refused file is left as it was"
        );
        assert!(!recipients.with_extension("json.corrupt").exists());
    }

    #[test]
    fn load_refuses_a_newer_recipients_version_naming_the_path() {
        assert_recipients_version_is_refused("sent-recipients-newer", 2, "upgrade Coyote");
    }

    #[test]
    fn load_refuses_a_pre_baseline_recipients_version_as_having_no_migration() {
        assert_recipients_version_is_refused("sent-recipients-older", 0, "no migration");
    }

    /// A refused recipients file stops the load before anything is set aside, so a
    /// corrupt threads list beside it is left where it is and no warning claims it was
    /// started empty.
    #[test]
    fn a_refused_recipients_version_leaves_a_corrupt_threads_list_in_place() {
        install_log_collector();
        let tmp = TempDir::new("sent-recipients-refused-beside-corrupt");
        let path = tmp.path.join("sent-threads-inst.json");
        let recipients = recipients_path_of(&path);
        let recipients_bytes = br#"{"version":2,"recipients":[]}"#;
        fs::write(&path, b"{not json").unwrap();
        fs::write(&recipients, recipients_bytes).unwrap();

        let err = match SentThreads::load(path.clone()) {
            Ok(_) => panic!("a version 2 recipients list must be refused"),
            Err(err) => err.to_string(),
        };

        assert_eq!(
            err,
            version_refusal(
                "sent-recipients list",
                &recipients,
                None,
                2,
                SENT_RECIPIENTS_VERSION,
                Remedy::Cache
            )
        );
        assert_eq!(fs::read(&path).unwrap(), b"{not json");
        assert_eq!(fs::read(&recipients).unwrap(), recipients_bytes);
        assert!(!path.with_extension("json.corrupt").exists());
        assert!(!recipients.with_extension("json.corrupt").exists());
        let path_text = path.display().to_string();
        let warns = warn_snapshot();
        assert!(
            !warns.iter().any(|message| message.contains(&path_text)),
            "a warning names {path_text}; captured: {warns:#?}"
        );
    }

    /// A file this build did not write as it is now is read as `record` would have
    /// left it: ids that are not wire ids go, each list keeps a thread once at its
    /// newest place, a thread in both lists stays only as sent, and the oldest received
    /// ones go first over the cap.
    #[test]
    fn load_normalizes_the_lists_it_reads() {
        let tmp = TempDir::new("sent-threads-normalize");
        let path = tmp.path.join("sent-threads-inst.json");
        let mut received_ids = vec![
            "t-1".to_string(),
            "has a space".to_string(),
            "m-1".to_string(),
            "t-2".to_string(),
            "t-1".to_string(),
        ];
        received_ids.extend((0..SENT_THREADS_MAX_ENTRIES).map(|i| format!("r-{i}")));
        let file = SentThreadsFile {
            version: SENT_THREADS_VERSION,
            sent: vec![
                "m-1".to_string(),
                String::new(),
                "m-2".to_string(),
                "m-1".to_string(),
            ],
            received: received_ids,
        };
        fs::write(&path, serde_json::to_vec(&file).unwrap()).unwrap();

        let store = SentThreads::load(path).unwrap();

        assert_eq!(sent(&store), vec!["m-2", "m-1"]);
        let received = received(&store);
        assert_eq!(received.len(), SENT_THREADS_MAX_ENTRIES - 2);
        assert!(!received.iter().any(|thread| thread == "m-1"));
        assert!(!received.iter().any(|thread| thread == "has a space"));
        assert!(
            !store.contains("t-2"),
            "the oldest received go over the cap"
        );
        assert_eq!(
            received.last().map(String::as_str),
            Some(format!("r-{}", SENT_THREADS_MAX_ENTRIES - 1).as_str())
        );
    }

    /// A version this build does not write is refused outright, the file left in place:
    /// unlike a corrupt file, its remedy depends on which Coyote wrote it.
    fn assert_version_is_refused(tag: &str, found: u64, cause: &str) {
        let tmp = TempDir::new(tag);
        let path = tmp.path.join("sent-threads-inst.json");
        let bytes = serde_json::to_vec(&serde_json::json!({
            "version": found,
            "sent": ["m-1"],
            "received": [],
        }))
        .unwrap();
        fs::write(&path, &bytes).unwrap();

        let err = match SentThreads::load(path.clone()) {
            Ok(_) => panic!("a version {found} list must be refused"),
            Err(err) => err.to_string(),
        };

        assert!(err.contains(&path.display().to_string()), "{err}");
        assert!(err.contains(&format!("version {found}")), "{err}");
        assert!(
            err.contains(&format!("version {SENT_THREADS_VERSION}")),
            "{err}"
        );
        assert!(err.contains(cause), "{err}");
        assert!(err.contains("move the file aside"), "{err}");
        assert_eq!(
            fs::read(&path).unwrap(),
            bytes,
            "a refused file is left as it was"
        );
        assert!(!tmp.path.join("sent-threads-inst.json.corrupt").exists());
    }

    #[test]
    fn load_refuses_a_newer_version_naming_the_path() {
        assert_version_is_refused("sent-threads-newer", 2, "upgrade Coyote");
    }

    #[test]
    fn load_refuses_a_pre_baseline_version_as_having_no_migration() {
        assert_version_is_refused("sent-threads-older", 0, "no migration");
    }
}
