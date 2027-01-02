use parking_lot::Mutex;
use std::path::{Path, PathBuf};

/// State held in memory and written to `path` as it changes. A change takes `order`
/// first, then `state`, is made and turned into the snapshot to write under `state`,
/// and lets `state` go before the write, holding `order` through it. So a slow write
/// blocks no reader, a change waiting its turn holds nothing a reader needs, and the
/// snapshots reach the disk in the order they were taken, the newest last. With no
/// `path` the state is kept in memory only. The path can be rebound, under `order`, so a
/// write in flight finishes on the old file and every later one goes to the new.
pub(crate) struct OrderedSnapshot<S> {
    state: Mutex<S>,
    order: Mutex<()>,
    path: Mutex<Option<PathBuf>>,
    #[cfg(test)]
    created_path: Option<PathBuf>,
}

impl<S> OrderedSnapshot<S> {
    pub(crate) fn new(state: S, path: Option<PathBuf>) -> Self {
        Self {
            state: Mutex::new(state),
            order: Mutex::new(()),
            #[cfg(test)]
            created_path: path.clone(),
            path: Mutex::new(path),
        }
    }

    /// The path the snapshot was created with, which a `rebind` does not change.
    #[cfg(test)]
    pub(crate) fn path(&self) -> Option<&Path> {
        self.created_path.as_deref()
    }

    pub(crate) fn read<R>(&self, f: impl FnOnce(&S) -> R) -> R {
        f(&self.state.lock())
    }

    /// Changes the state without waiting on any write, for the parts of it no `change`
    /// writes: whatever `f` changes reaches the disk only with the next `change` that
    /// writes.
    pub(crate) fn update<R>(&self, f: impl FnOnce(&mut S) -> R) -> R {
        f(&mut self.state.lock())
    }

    /// Applies `f` and writes every later change to `path` instead, writing nothing
    /// itself. Returns `f`'s result and the path it replaced.
    pub(crate) fn rebind<R>(
        &self,
        path: Option<PathBuf>,
        f: impl FnOnce(&mut S) -> R,
    ) -> (R, Option<PathBuf>) {
        let _order = self.order.lock();
        let result = f(&mut self.state.lock());
        (result, std::mem::replace(&mut *self.path.lock(), path))
    }

    /// Applies `f`, which returns its result and the snapshot to write or `None` when
    /// nothing needs writing, then hands that snapshot to `write` with the state let go.
    /// Returns `f`'s result and what `write` returned, or `None` when nothing was
    /// written.
    pub(crate) fn change<R, T, W>(
        &self,
        f: impl FnOnce(&mut S) -> (R, Option<T>),
        write: impl FnOnce(&Path, T) -> W,
    ) -> (R, Option<W>) {
        #[cfg(test)]
        if let Some(path) = self.path.lock().clone() {
            observations::arrive(&path);
        }
        let _order = self.order.lock();
        let path = self.path.lock().clone();
        let mut state = self.state.lock();
        let (result, snapshot) = f(&mut state);
        drop(state);
        let (Some(path), Some(snapshot)) = (path, snapshot) else {
            return (result, None);
        };
        #[cfg(test)]
        {
            let state_free = self.state.try_lock().is_some();
            observations::write_begins(&path, state_free);
        }
        (result, Some(write(&path, snapshot)))
    }

    #[cfg(test)]
    pub(crate) fn order_for_test(&self) -> &Mutex<()> {
        &self.order
    }

    #[cfg(test)]
    pub(crate) fn state_for_test(&self) -> &Mutex<S> {
        &self.state
    }
}

/// What `change` did for each path: how many changes arrived to take `order`, counted
/// just before they take it, and whether `state` could be locked as each write began.
/// Never forgotten, and every test snapshot has a path of its own under its own temp
/// directory. A store reopened on the same path counts toward the same records, so a
/// test reads them before any reopen that writes.
#[cfg(test)]
pub(crate) mod observations {
    use parking_lot::Mutex;
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::LazyLock;
    use std::time::{Duration, Instant};

    static ARRIVED: LazyLock<Mutex<HashMap<PathBuf, usize>>> = LazyLock::new(Default::default);
    static STATE_FREE_AT_WRITE: LazyLock<Mutex<HashMap<PathBuf, Vec<bool>>>> =
        LazyLock::new(Default::default);

    pub(super) fn arrive(path: &Path) {
        *ARRIVED.lock().entry(path.to_path_buf()).or_default() += 1;
    }

    pub(super) fn write_begins(path: &Path, state_free: bool) {
        STATE_FREE_AT_WRITE
            .lock()
            .entry(path.to_path_buf())
            .or_default()
            .push(state_free);
    }

    pub(crate) fn arrivals_on(path: &Path) -> usize {
        ARRIVED.lock().get(path).copied().unwrap_or(0)
    }

    /// Whether the state was free as each write to `path` began, oldest first.
    pub(crate) fn state_free_at_writes(path: &Path) -> Vec<bool> {
        STATE_FREE_AT_WRITE
            .lock()
            .get(path)
            .cloned()
            .unwrap_or_default()
    }

    /// Returns once more than `since` changes have arrived to take the order lock of the
    /// snapshot written to `path`, panicking if that has not happened within `within`.
    /// Pass the `arrivals_on` count taken before starting a change to wait for that
    /// change only.
    pub(crate) fn wait_for_a_change_on(path: &Path, since: usize, within: Duration) {
        let deadline = Instant::now() + within;
        while arrivals_on(path) <= since {
            assert!(
                Instant::now() < deadline,
                "no change reached the order lock of '{}' within {within:?}",
                path.display()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::observations::{arrivals_on, state_free_at_writes, wait_for_a_change_on};
    use super::*;
    use crate::mesh::test_support::TempDir;

    use std::fs;
    use std::sync::mpsc;
    use std::time::Duration;

    const WAIT: Duration = Duration::from_secs(5);

    fn snapshot(tmp: &TempDir) -> OrderedSnapshot<Vec<u32>> {
        OrderedSnapshot::new(Vec::new(), Some(tmp.path.join("snapshot")))
    }

    /// Pushes `value` and writes the whole list as text.
    fn push(snapshot: &OrderedSnapshot<Vec<u32>>, value: u32) -> Option<()> {
        snapshot
            .change(
                |state| {
                    state.push(value);
                    ((), Some(format!("{state:?}")))
                },
                |path, text| fs::write(path, text).unwrap(),
            )
            .1
    }

    #[test]
    fn a_change_waiting_its_turn_holds_no_state() {
        let tmp = TempDir::new("ordered-snapshot-queued");
        let snapshot = snapshot(&tmp);
        let path = snapshot.path().unwrap().to_path_buf();
        let since = arrivals_on(&path);
        let earlier_write = snapshot.order_for_test().lock();
        std::thread::scope(|scope| {
            let queued = scope.spawn(|| push(&snapshot, 1));
            wait_for_a_change_on(&path, since, WAIT);
            let seen = snapshot
                .state_for_test()
                .try_lock_for(WAIT)
                .map(|state| state.clone());
            drop(earlier_write);
            assert_eq!(
                seen,
                Some(Vec::new()),
                "a reader waited behind a queued change"
            );
            assert_eq!(queued.join().unwrap(), Some(()));
        });
        assert_eq!(fs::read_to_string(&path).unwrap(), "[1]");
    }

    #[test]
    fn the_state_is_free_while_the_write_runs() {
        let tmp = TempDir::new("ordered-snapshot-free-at-write");
        let snapshot = snapshot(&tmp);

        let ((), free) = snapshot.change(
            |state| {
                state.push(1);
                ((), Some(()))
            },
            |_, ()| snapshot.state_for_test().try_lock().is_some(),
        );

        assert_eq!(free, Some(true));
        assert_eq!(state_free_at_writes(snapshot.path().unwrap()), [true]);
    }

    /// A change that arrives while an earlier one is writing waits for that write to
    /// finish before it takes its own snapshot, so the newer snapshot is written last.
    #[test]
    fn a_change_queued_behind_a_write_is_written_after_it() {
        let tmp = TempDir::new("ordered-snapshot-in-order");
        let snapshot = snapshot(&tmp);
        let path = snapshot.path().unwrap().to_path_buf();
        let written = Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            let (snapshot, written) = (&snapshot, &written);
            let (writing_tx, writing_rx) = mpsc::channel();
            // Owned by this closure, so a failed assertion below drops it and lets the
            // first write go instead of leaving the scope waiting on it.
            let (finish_tx, finish_rx) = mpsc::channel::<()>();
            let first = scope.spawn(move || {
                snapshot
                    .change(
                        |state| {
                            state.push(1);
                            ((), Some(state.clone()))
                        },
                        |path, state| {
                            writing_tx.send(()).unwrap();
                            finish_rx.recv().unwrap();
                            fs::write(path, format!("{state:?}")).unwrap();
                            written.lock().push(state);
                        },
                    )
                    .1
            });
            writing_rx.recv_timeout(WAIT).unwrap();
            assert!(
                snapshot.order_for_test().is_locked(),
                "the order lock is let go before the write"
            );
            let since = arrivals_on(&path);
            let second = scope.spawn(move || {
                snapshot
                    .change(
                        |state| {
                            state.push(2);
                            ((), Some(state.clone()))
                        },
                        |path, state| {
                            fs::write(path, format!("{state:?}")).unwrap();
                            written.lock().push(state);
                        },
                    )
                    .1
            });
            wait_for_a_change_on(&path, since, WAIT);
            finish_tx.send(()).unwrap();
            assert_eq!(first.join().unwrap(), Some(()));
            assert_eq!(second.join().unwrap(), Some(()));
        });

        assert_eq!(*written.lock(), [vec![1], vec![1, 2]]);
        assert_eq!(fs::read_to_string(&path).unwrap(), "[1, 2]");
    }

    /// A rebind waits for a write in flight, so that write lands on the old file and
    /// only the changes after the rebind reach the new one.
    #[test]
    fn a_rebind_waits_for_the_write_in_flight() {
        let tmp = TempDir::new("ordered-snapshot-rebind");
        let snapshot = snapshot(&tmp);
        let old = snapshot.path().unwrap().to_path_buf();
        let new = tmp.path.join("rebound");
        std::thread::scope(|scope| {
            let snapshot = &snapshot;
            let (writing_tx, writing_rx) = mpsc::channel();
            // Owned by this closure, so a failed assertion below drops it and lets the
            // write go instead of leaving the scope waiting on it.
            let (finish_tx, finish_rx) = mpsc::channel::<()>();
            let in_flight = scope.spawn(move || {
                snapshot
                    .change(
                        |state| {
                            state.push(1);
                            ((), Some(state.clone()))
                        },
                        |path, state| {
                            writing_tx.send(()).unwrap();
                            finish_rx.recv().unwrap();
                            fs::write(path, format!("{state:?}")).unwrap();
                        },
                    )
                    .1
            });
            writing_rx.recv_timeout(WAIT).unwrap();
            let (rebound_tx, rebound_rx) = mpsc::channel();
            let rebound_to = new.clone();
            let rebind = scope.spawn(move || {
                let ((), replaced) = snapshot.rebind(Some(rebound_to), |_| ());
                rebound_tx.send(()).unwrap();
                replaced
            });
            assert!(
                rebound_rx.recv_timeout(Duration::from_millis(200)).is_err(),
                "the rebind went ahead while a write was in flight"
            );
            finish_tx.send(()).unwrap();
            assert_eq!(in_flight.join().unwrap(), Some(()));
            assert_eq!(rebind.join().unwrap().as_deref(), Some(old.as_path()));
        });
        assert_eq!(
            fs::read_to_string(&old).unwrap(),
            "[1]",
            "the write in flight lands on the old file"
        );

        push(&snapshot, 2);

        assert_eq!(fs::read_to_string(&new).unwrap(), "[1, 2]");
        assert_eq!(
            fs::read_to_string(&old).unwrap(),
            "[1]",
            "a change after the rebind does not reach the old file"
        );
    }

    #[test]
    fn a_change_with_nothing_to_write_writes_nothing() {
        let tmp = TempDir::new("ordered-snapshot-nothing");
        let snapshot = snapshot(&tmp);
        let path = snapshot.path().unwrap().to_path_buf();

        let (result, written) = snapshot.change(
            |state| {
                state.push(1);
                (7u32, None::<()>)
            },
            |path, ()| fs::write(path, "written").unwrap(),
        );

        assert_eq!(result, 7);
        assert_eq!(written, None);
        assert!(!path.exists());
        assert!(state_free_at_writes(&path).is_empty());
        assert_eq!(snapshot.read(Vec::clone), [1], "the change is kept");
        push(&snapshot, 2);
        assert_eq!(
            state_free_at_writes(&path),
            [true],
            "a write is recorded under this path"
        );
    }

    #[test]
    fn a_snapshot_without_a_path_is_kept_in_memory_only() {
        let snapshot = OrderedSnapshot::new(Vec::new(), None);

        let (result, written) = snapshot.change(
            |state| {
                state.push(1);
                (7u32, Some(()))
            },
            |_, ()| panic!("a snapshot without a path was written"),
        );

        assert_eq!(result, 7);
        assert_eq!(written, None::<()>);
        assert_eq!(snapshot.read(Vec::clone), [1]);
    }

    #[test]
    fn an_update_changes_the_state_and_writes_nothing() {
        let tmp = TempDir::new("ordered-snapshot-update");
        let snapshot = snapshot(&tmp);

        snapshot.update(|state| state.push(1));
        push(&snapshot, 2);

        assert_eq!(snapshot.read(Vec::clone), [1, 2]);
        assert_eq!(
            fs::read_to_string(snapshot.path().unwrap()).unwrap(),
            "[1, 2]"
        );
        assert_eq!(state_free_at_writes(snapshot.path().unwrap()), [true]);
    }

    /// An update and a read take no order lock, so neither waits on a write in progress.
    #[test]
    fn an_update_or_a_read_never_waits_on_a_write() {
        let tmp = TempDir::new("ordered-snapshot-update-unordered");
        let snapshot = snapshot(&tmp);
        let (updated_tx, updated_rx) = mpsc::channel();
        let (read_tx, read_rx) = mpsc::channel();
        let writing = snapshot.order_for_test().lock();
        let (updated, read) = std::thread::scope(|scope| {
            scope.spawn(|| {
                snapshot.update(|state| state.push(1));
                updated_tx.send(()).unwrap();
                read_tx.send(snapshot.read(Vec::clone)).unwrap();
            });
            let seen = (updated_rx.recv_timeout(WAIT), read_rx.recv_timeout(WAIT));
            drop(writing);
            seen
        });
        assert_eq!(updated, Ok(()), "an update waited on a write");
        assert_eq!(read, Ok(vec![1]), "a read waited on a write");
        assert!(state_free_at_writes(snapshot.path().unwrap()).is_empty());
        push(&snapshot, 2);
        assert_eq!(
            state_free_at_writes(snapshot.path().unwrap()),
            [true],
            "a write is recorded under this path"
        );
    }
}
