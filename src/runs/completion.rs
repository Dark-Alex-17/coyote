//! Completion candidates for group names and run ids. A completer never
//! starts the daemon and never waits long: with no daemon, a slow one or
//! any error, it offers nothing.

use super::engine::Engine;
use super::format::task_text;
use super::model::{RunId, RunRecord, RunsSnapshot};
use super::paths::RunsPaths;
use parking_lot::RwLock;
use std::time::Duration;
use tokio::runtime::{Builder, Handle, RuntimeFlavor};

const BUDGET: Duration = Duration::from_millis(300);

/// The TUI's latest snapshot. While the TUI runs, completion reads this
/// instead of the socket, so a keystroke never waits on the daemon.
static TUI_SNAPSHOT: RwLock<Option<RunsSnapshot>> = RwLock::new(None);

/// Called by the TUI's runs feed with every snapshot it fetches.
pub(crate) fn cache_snapshot(snapshot: RunsSnapshot) {
    *TUI_SNAPSHOT.write() = Some(snapshot);
}

pub(crate) fn group_names() -> Vec<String> {
    snapshot()
        .map(|snapshot| {
            snapshot
                .groups
                .into_iter()
                .map(|group| group.name)
                .collect()
        })
        .unwrap_or_default()
}

/// The ids of the runs `filter` keeps, in id order, each with what the run
/// is about.
pub(crate) fn run_ids(filter: impl Fn(&RunRecord) -> bool) -> Vec<(RunId, String)> {
    snapshot()
        .map(|snapshot| {
            snapshot
                .runs
                .iter()
                .filter(|run| filter(run))
                .map(|run| (run.id, task_text(run)))
                .collect()
        })
        .unwrap_or_default()
}

fn snapshot() -> Option<RunsSnapshot> {
    if crate::tui::active() {
        return TUI_SNAPSHOT.read().clone();
    }
    let paths = RunsPaths::resolve();
    match Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(|| handle.block_on(read(&paths)))
        }
        // block_in_place panics on a current-thread runtime, and block_on
        // cannot nest inside one, so the read gets a thread of its own.
        Ok(_) => std::thread::scope(|scope| {
            scope
                .spawn(|| read_on_own_runtime(&paths))
                .join()
                .ok()
                .flatten()
        }),
        Err(_) => read_on_own_runtime(&paths),
    }
}

async fn read(paths: &RunsPaths) -> Option<RunsSnapshot> {
    tokio::time::timeout(BUDGET, async {
        Engine::connect(paths).await?.snapshot().await
    })
    .await
    .ok()?
    .ok()
}

fn read_on_own_runtime(paths: &RunsPaths) -> Option<RunsSnapshot> {
    Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?
        .block_on(read(paths))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::test_support::TempDir;
    use crate::runs::engine::test_daemon::TestDaemon;
    use crate::runs::model::test_support::record;
    use crate::runs::model::{GroupStatus, RunGroup, RunStatus};
    use crate::testing::EnvVarGuard;
    use crate::utils::get_env_name;
    use serial_test::serial;

    fn ids(rows: Vec<(RunId, String)>) -> Vec<RunId> {
        rows.into_iter().map(|(id, _)| id).collect()
    }

    fn group(name: &str) -> RunGroup {
        RunGroup {
            name: name.to_string(),
            status: GroupStatus::Running,
            parallel: 1,
        }
    }

    #[test]
    #[serial]
    fn with_no_daemon_there_are_no_candidates_and_nothing_starts() {
        let dir = TempDir::new("runs-completion-none");
        let _cache = EnvVarGuard::set(get_env_name("cache_dir"), &dir.path);

        assert!(group_names().is_empty());
        assert!(run_ids(|_| true).is_empty());

        assert!(!RunsPaths::under(&dir.path).dir().exists());
    }

    #[tokio::test]
    #[serial]
    async fn inside_a_current_thread_runtime_no_daemon_means_no_candidates() {
        let dir = TempDir::new("runs-completion-current-thread");
        let _cache = EnvVarGuard::set(get_env_name("cache_dir"), &dir.path);

        assert!(group_names().is_empty());
        assert!(run_ids(|_| true).is_empty());

        assert!(!RunsPaths::under(&dir.path).dir().exists());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn a_serving_daemon_offers_its_groups_and_filtered_run_ids() {
        let daemon = TestDaemon::start().await;
        daemon.add_stashed(&[("COYOTE_RUN_ID", "3")]).await;
        daemon.add_stashed(&[("COYOTE_RUN_ID", "4")]).await;
        let cache_dir = daemon.paths().dir().parent().unwrap().to_path_buf();
        let _cache = EnvVarGuard::set(get_env_name("cache_dir"), &cache_dir);

        assert_eq!(group_names(), vec!["default".to_string()]);
        assert_eq!(ids(run_ids(|_| true)), vec![RunId(3), RunId(4)]);
        assert_eq!(ids(run_ids(|run| run.id != RunId(3))), vec![RunId(4)]);
        assert!(run_ids(|run| run.status.is_finished()).is_empty());
    }

    /// The daemon's socket is swapped for a listener that never accepts, so
    /// the read stalls until the budget runs out.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn a_daemon_that_never_answers_costs_one_budget_and_offers_nothing() {
        let daemon = TestDaemon::start().await;
        let socket = daemon.paths().socket_path();
        std::fs::remove_file(&socket).unwrap();
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let cache_dir = daemon.paths().dir().parent().unwrap().to_path_buf();
        let _cache = EnvVarGuard::set(get_env_name("cache_dir"), &cache_dir);

        let started = std::time::Instant::now();
        assert!(group_names().is_empty());

        let elapsed = started.elapsed();
        assert!(elapsed >= BUDGET, "{elapsed:?}");
        assert!(elapsed < BUDGET * 10, "{elapsed:?}");
    }

    #[test]
    #[serial]
    fn in_the_tui_the_cached_snapshot_answers_and_no_daemon_is_asked() {
        let dir = TempDir::new("runs-completion-tui");
        let _cache = EnvVarGuard::set(get_env_name("cache_dir"), &dir.path);
        let _tui = crate::tui::OwnerGuard::tui_for_test();
        cache_snapshot(RunsSnapshot {
            groups: vec![group("reviews")],
            runs: vec![
                RunRecord {
                    label: Some("review the pull request".to_string()),
                    ..record(1, "reviews", RunStatus::Queued)
                },
                record(2, "reviews", RunStatus::Success),
            ],
        });

        assert_eq!(group_names(), vec!["reviews".to_string()]);
        assert_eq!(
            run_ids(|run| !run.status.is_finished()),
            vec![(RunId(1), "review the pull request".to_string())]
        );
        assert_eq!(ids(run_ids(|_| true)), vec![RunId(1), RunId(2)]);

        assert!(!RunsPaths::under(&dir.path).dir().exists());
    }

    #[test]
    #[serial]
    fn the_cache_holds_the_latest_snapshot() {
        cache_snapshot(RunsSnapshot {
            groups: Vec::new(),
            runs: vec![record(1, "default", RunStatus::Queued)],
        });
        cache_snapshot(RunsSnapshot {
            groups: Vec::new(),
            runs: vec![record(2, "default", RunStatus::Queued)],
        });

        let cached = TUI_SNAPSHOT.read().clone().unwrap();

        assert_eq!(cached.runs[0].id, RunId(2));
    }
}
