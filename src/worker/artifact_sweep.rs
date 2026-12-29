//! The worker's timed sweep of its published work artifacts: rows whose grants lapsed and
//! each requester's oldest rows past the byte cap go with their grants and files, even
//! while no new publish comes along to evict them.

use crate::mesh::grants::GrantStore;
use crate::mesh::periodic::{FirstTick, run_periodic};
use crate::mesh::redact_hashes;
use crate::mesh::work::artifacts::ArtifactIndex;
use log::warn;
use std::future::Future;
use std::ops::ControlFlow;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tokio_util::sync::CancellationToken;

const ARTIFACT_SWEEP_EVERY: Duration = Duration::from_secs(600);

/// Runs `work` while sweeping the index at once and then every `ARTIFACT_SWEEP_EVERY`,
/// revoking from the grant store the publishes granted from. The sweeps stop when `work`
/// ends or is dropped.
pub(crate) async fn sweeping<F: Future>(
    index: Arc<ArtifactIndex>,
    grants: Arc<GrantStore>,
    work: F,
) -> F::Output {
    sweeping_every(index, grants, ARTIFACT_SWEEP_EVERY, work).await
}

async fn sweeping_every<F: Future>(
    index: Arc<ArtifactIndex>,
    grants: Arc<GrantStore>,
    every: Duration,
    work: F,
) -> F::Output {
    let _sweep = ArtifactSweep::start_every(index, grants, every);
    work.await
}

/// Dropping it stops the sweeps; one in progress runs to its end on its blocking thread.
struct ArtifactSweep {
    cancel: CancellationToken,
}

impl ArtifactSweep {
    fn start_every(index: Arc<ArtifactIndex>, grants: Arc<GrantStore>, every: Duration) -> Self {
        let cancel = CancellationToken::new();
        tokio::spawn(run_periodic(
            every,
            FirstTick::Run,
            cancel.clone(),
            move || {
                let (index, grants) = (Arc::clone(&index), Arc::clone(&grants));
                async move {
                    let swept = tokio::task::spawn_blocking(move || {
                        index.evict_over_cap(&grants, SystemTime::now())
                    });
                    match swept.await {
                        Ok(Ok(_)) => {}
                        Ok(Err(err)) => warn!(
                            "Work artifacts could not be swept: {}",
                            redact_hashes(&format!("{err:#}"))
                        ),
                        Err(err) => warn!("A work artifact sweep did not finish: {err}"),
                    }
                    ControlFlow::Continue(())
                }
            },
        ));
        Self { cancel }
    }
}

impl Drop for ArtifactSweep {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::mesh_config::{MAX_FETCH_FILE_BYTES, WorkerConfig};
    use crate::mesh::message::PartLimits;
    use crate::mesh::test_support::{TempDir, fake_hash, t_epoch};
    use crate::mesh::trust::parse_hash;
    use crate::mesh::wire_path::WirePath;
    use crate::mesh::work::area::WorkArea;
    use crate::mesh::work::artifacts::{EarlyEviction, Offered, Publication, PublishGate};
    use crate::mesh::work::isolation::{IsolationKind, WorkSessionKey};
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Mutex;

    /// Long enough that no test sees a second tick.
    const NEVER_AGAIN: Duration = Duration::from_secs(3_600);

    struct Fixture {
        tmp: TempDir,
        destination: String,
        area: WorkArea,
        index: Arc<ArtifactIndex>,
        grants: Arc<GrantStore>,
    }

    impl Fixture {
        fn new(tag: &str) -> Self {
            let tmp = TempDir::new(tag);
            let cache_dir = tmp.path.join("cache");
            let work_root = WorkerConfig::default().work_root_in(&cache_dir);
            let (identity, destination) = (fake_hash(0x1a), fake_hash(0x2b));
            let identity_hash = parse_hash(&identity).unwrap();
            let session = WorkSessionKey::new(
                &identity_hash,
                &parse_hash(&destination).unwrap(),
                "thread-one",
                IsolationKind::Box,
            );
            let area = WorkArea::new(&work_root, &identity_hash, &session);
            fs::create_dir_all(area.session_dir()).unwrap();
            Self {
                index: Arc::new(ArtifactIndex::new(&cache_dir, &work_root)),
                grants: Arc::new(GrantStore::new(&cache_dir, "inst")),
                tmp,
                destination,
                area,
            }
        }

        /// Writes `name` in the session and publishes it by reference for `task` at `now`,
        /// granted for an hour.
        fn publish(&self, task: &str, name: &str, now: SystemTime) {
            fs::write(self.area.session_dir().join(name), b"artifact").unwrap();
            let publication = Publication {
                task,
                destination: &self.destination,
                area: &self.area,
                limits: &PartLimits {
                    inline_max_bytes: 1,
                },
                retention: Duration::from_secs(3_600),
                grant_uses: 3,
                listing_budget: 4_000,
                max_file_bytes: MAX_FETCH_FILE_BYTES,
                skipped: 0,
                now,
                gate: &PublishGate::default(),
            };
            let offered = [Offered {
                name: WirePath::parse(name).unwrap(),
                bytes: 8,
                held: None,
            }];
            self.index
                .publish(&publication, &offered, &self.grants)
                .unwrap();
        }

        fn grant_count(&self) -> usize {
            self.grants.list().unwrap().len()
        }

        fn cache_dir(&self) -> PathBuf {
            self.tmp.path.join("cache")
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_first_sweep_retires_only_the_lapsed_artifacts_while_the_work_runs() {
        let fx = Fixture::new("artifact-sweep-first");
        // The live one first: a publish evicts what has lapsed by its own clock.
        fx.publish("new", "new.txt", SystemTime::now());
        fx.publish("old", "old.txt", t_epoch(1_700_000_000));
        assert_eq!(fx.grant_count(), 2);
        let old = fx.area.session_dir().join("old.txt");

        let work = async {
            while old.exists() || fx.grant_count() != 1 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        let swept = sweeping_every(
            Arc::clone(&fx.index),
            Arc::clone(&fx.grants),
            NEVER_AGAIN,
            work,
        );

        tokio::time::timeout(Duration::from_secs(5), swept)
            .await
            .expect("the first sweep retires the lapsed artifact");
        assert!(fx.area.session_dir().join("new.txt").exists());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_sweep_that_evicts_over_the_byte_cap_tells_the_observer_once() {
        let fx = Fixture::new("artifact-sweep-over-cap");
        fx.publish("one", "one.txt", SystemTime::now());
        fx.publish("two", "two.txt", SystemTime::now());
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&recorded);
        let cache_dir = fx.cache_dir();
        let capped = Arc::new(
            ArtifactIndex::new(
                &cache_dir,
                &WorkerConfig::default().work_root_in(&cache_dir),
            )
            .with_byte_cap(10)
            .with_observer(Box::new(move |evictions: &[EarlyEviction]| {
                sink.lock().unwrap().push(evictions.to_vec());
            })),
        );

        let work = async {
            while recorded.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        let swept = sweeping_every(capped, Arc::clone(&fx.grants), NEVER_AGAIN, work);

        tokio::time::timeout(Duration::from_secs(5), swept)
            .await
            .expect("the first sweep evicts over the byte cap");
        let early = EarlyEviction {
            identity: fake_hash(0x1a),
            count: 1,
            bytes: 8,
        };
        assert_eq!(*recorded.lock().unwrap(), [vec![early]]);
        assert!(!fx.area.session_dir().join("one.txt").exists());
        assert!(fx.area.session_dir().join("two.txt").exists());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_sweeps_end_when_the_work_ends() {
        let fx = Fixture::new("artifact-sweep-ends");

        let output = sweeping_every(
            Arc::clone(&fx.index),
            Arc::clone(&fx.grants),
            Duration::from_millis(10),
            async { 7 },
        )
        .await;

        assert_eq!(output, 7);
        // The sweep loop holds a clone of the index until it ends.
        tokio::time::timeout(Duration::from_secs(5), async {
            while Arc::strong_count(&fx.index) != 1 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the sweep loop ends with the work");
    }

    #[test]
    fn the_production_sweep_interval_is_bounded() {
        assert!(ARTIFACT_SWEEP_EVERY >= Duration::from_secs(1));
        assert!(ARTIFACT_SWEEP_EVERY <= Duration::from_secs(3_600));
    }

    #[tokio::test]
    async fn dropping_the_sweep_cancels_it() {
        let fx = Fixture::new("artifact-sweep-drop");
        let sweep =
            ArtifactSweep::start_every(Arc::clone(&fx.index), Arc::clone(&fx.grants), NEVER_AGAIN);
        let cancel = sweep.cancel.clone();

        drop(sweep);

        assert!(cancel.is_cancelled());
    }
}
