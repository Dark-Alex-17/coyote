//! The TUI's only line to the runs daemon. One task polls it, every second
//! while the runs screen is open and every five otherwise, and reports
//! through `UiMsg::Runs`. Each call that can wait on the daemon runs on a
//! work thread, so the UI loop never does.

use super::RunsMsg;
use crate::runs::actions::{self, ActionReport, Outcome, OutcomeKind, RunsAction};
use crate::runs::completion;
use crate::runs::engine::Engine;
use crate::runs::format::strip_control;
use crate::runs::log::read_log;
use crate::runs::model::{RunId, RunRecord, RunsSnapshot};
use crate::runs::paths::RunsPaths;
use crate::tui::sink::UiMsg;
use anyhow::Result;
use parking_lot::Mutex;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::runtime::Handle;
use tokio::sync::Notify;
use tokio::sync::mpsc::UnboundedSender;
use tokio::task::JoinHandle;

const OPEN_POLL: Duration = Duration::from_secs(1);
const FOOTER_POLL: Duration = Duration::from_secs(5);
const LOG_TAIL_LINES: usize = 100;

/// Not `Send`: the compiler cannot prove `actions::perform`'s future is.
pub(in crate::tui) type BoxFuture<T> = Pin<Box<dyn Future<Output = T>>>;

/// What the feed asks of the runs daemon. The feed calls each method on a
/// work thread and drives the future there.
pub(in crate::tui) trait RunsBackend: Send + Sync {
    /// Every group and run. With `start`, a daemon is started when none
    /// answers; without it, no daemon is an error.
    fn snapshot(&self, start: bool) -> BoxFuture<Result<RunsSnapshot>>;
    fn log_tail(&self, run: RunRecord, lines: usize) -> BoxFuture<Result<Vec<String>>>;
    fn perform(&self, action: RunsAction) -> BoxFuture<Result<ActionReport>>;
}

struct EngineBackend {
    paths: RunsPaths,
}

impl RunsBackend for EngineBackend {
    fn snapshot(&self, start: bool) -> BoxFuture<Result<RunsSnapshot>> {
        let paths = self.paths.clone();
        Box::pin(async move {
            let mut engine = if start {
                Engine::connect_or_start(&paths).await?
            } else {
                Engine::connect(&paths).await?
            };
            engine.snapshot().await
        })
    }

    fn log_tail(&self, run: RunRecord, lines: usize) -> BoxFuture<Result<Vec<String>>> {
        Box::pin(async move {
            Ok(read_log(&run, Some(lines))?
                .lines()
                .map(strip_control)
                .collect())
        })
    }

    fn perform(&self, action: RunsAction) -> BoxFuture<Result<ActionReport>> {
        let paths = self.paths.clone();
        Box::pin(async move { actions::perform(&paths, action).await })
    }
}

/// Whether the screen is open and which run it highlights: what the poll
/// reads before each round.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Interest {
    open: bool,
    highlighted: Option<RunId>,
}

/// The polling task and what it shares with the screen. Dropping it stops
/// the poll.
pub(in crate::tui) struct RunsFeed {
    backend: Arc<dyn RunsBackend>,
    ui: UnboundedSender<UiMsg>,
    interest: Arc<Mutex<Interest>>,
    wake: Arc<Notify>,
    poller: JoinHandle<()>,
}

impl RunsFeed {
    pub(in crate::tui) fn start(paths: RunsPaths, ui: UnboundedSender<UiMsg>) -> Self {
        Self::with_backend(Arc::new(EngineBackend { paths }), ui)
    }

    pub(in crate::tui) fn with_backend(
        backend: Arc<dyn RunsBackend>,
        ui: UnboundedSender<UiMsg>,
    ) -> Self {
        let interest = Arc::new(Mutex::new(Interest::default()));
        let wake = Arc::new(Notify::new());
        let poller = tokio::spawn(poll(
            Arc::clone(&backend),
            ui.clone(),
            Arc::clone(&interest),
            Arc::clone(&wake),
        ));
        Self {
            backend,
            ui,
            interest,
            wake,
            poller,
        }
    }

    /// A change polls at once, so an opened screen or a new highlight does
    /// not wait out the interval.
    pub(super) fn set_interest(&self, open: bool, highlighted: Option<RunId>) {
        let wanted = Interest { open, highlighted };
        if std::mem::replace(&mut *self.interest.lock(), wanted) != wanted {
            self.wake.notify_one();
        }
    }

    pub(super) fn refresh(&self) {
        self.wake.notify_one();
    }

    pub(super) fn perform(&self, action: RunsAction) {
        let backend = Arc::clone(&self.backend);
        let ui = self.ui.clone();
        on_work_thread(move || {
            Box::pin(async move {
                let report = backend
                    .perform(action)
                    .await
                    .unwrap_or_else(|err| ActionReport {
                        outcomes: vec![Outcome {
                            id: None,
                            kind: OutcomeKind::Refused,
                            message: format!("{err:#}"),
                        }],
                        data: None,
                    });
                let _ = ui.send(UiMsg::Runs(RunsMsg::ActionDone(report)));
            })
        });
    }
}

impl Drop for RunsFeed {
    fn drop(&mut self) {
        self.poller.abort();
    }
}

/// `spawn_work` for a future that is not `Send`: `call` builds it on the
/// blocking-pool thread that then drives it.
fn on_work_thread<T: Send + 'static>(
    call: impl FnOnce() -> BoxFuture<T> + Send + 'static,
) -> JoinHandle<T> {
    let handle = Handle::current();
    tokio::task::spawn_blocking(move || handle.block_on(call()))
}

/// Polls until the UI's inbox closes. The daemon is started only on the
/// first round after the screen opens; a failed round clears the runs, so
/// the footer forgets runs it can no longer see, and tells an open screen
/// why.
async fn poll(
    backend: Arc<dyn RunsBackend>,
    ui: UnboundedSender<UiMsg>,
    interest: Arc<Mutex<Interest>>,
    wake: Arc<Notify>,
) {
    let mut was_open = false;
    loop {
        let Interest { open, highlighted } = *interest.lock();
        let start = open && !was_open;
        was_open = open;
        let call = Arc::clone(&backend);
        let (snapshot, failure) = match on_work_thread(move || call.snapshot(start)).await {
            Ok(Ok(snapshot)) => (snapshot, None),
            Ok(Err(err)) => {
                if start {
                    warn!("Failed to reach the runs daemon: {err:#}");
                }
                (
                    RunsSnapshot::default(),
                    Some(format!("Cannot reach the runs daemon: {err:#}")),
                )
            }
            Err(err) => {
                warn!("The runs poll failed: {err}");
                (
                    RunsSnapshot::default(),
                    Some(format!("The runs poll failed: {err}")),
                )
            }
        };
        let shown =
            highlighted.and_then(|id| snapshot.runs.iter().find(|run| run.id == id).cloned());
        // Completion reads this cache only while the TUI is up.
        if crate::tui::active() {
            completion::cache_snapshot(snapshot.clone());
        }
        let msg = match failure {
            Some(reason) if open => RunsMsg::Unreachable(reason),
            _ => RunsMsg::Snapshot(snapshot),
        };
        if ui.send(UiMsg::Runs(msg)).is_err() {
            return;
        }
        if let Some(run) = shown {
            let id = run.id;
            let call = Arc::clone(&backend);
            if let Ok(Ok(lines)) = on_work_thread(move || call.log_tail(run, LOG_TAIL_LINES)).await
                && ui
                    .send(UiMsg::Runs(RunsMsg::LogTail { id, lines }))
                    .is_err()
            {
                return;
            }
        }
        let period = if open { OPEN_POLL } else { FOOTER_POLL };
        tokio::select! {
            () = wake.notified() => {}
            () = tokio::time::sleep(period) => {}
        }
    }
}
