//! The TUI's only line to the runs daemon. One task polls it, every second
//! while the runs screen is open and every five otherwise, and reports
//! through `UiMsg::Runs`, and each step a run takes that may file a notice
//! through `UiMsg::RunNotice`. Each call that can wait on the daemon runs
//! on a work thread, so the UI loop never does.

use super::RunsMsg;
use crate::hooks::HookEvent;
use crate::runs::actions::{self, ActionReport, Outcome, OutcomeKind, RunsAction};
use crate::runs::completion;
use crate::runs::engine::Engine;
use crate::runs::format::strip_control;
use crate::runs::log::tail_lines;
use crate::runs::model::{RunId, RunRecord, RunsSnapshot};
use crate::runs::paths::RunsPaths;
use crate::runs::records;
use crate::runs::watcher::{RunEvent, run_events};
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
    /// The process that submitted the run; `None` when that is not known.
    fn submitter_pid(&self, _id: RunId) -> BoxFuture<Option<u32>> {
        Box::pin(async { None })
    }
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
        Box::pin(async move { tail_lines(&run, lines, true) })
    }

    fn perform(&self, action: RunsAction) -> BoxFuture<Result<ActionReport>> {
        let paths = self.paths.clone();
        Box::pin(async move { actions::perform(&paths, action).await })
    }

    fn submitter_pid(&self, id: RunId) -> BoxFuture<Option<u32>> {
        let paths = self.paths.clone();
        Box::pin(async move {
            match records::read_meta(&paths, id) {
                Ok(meta) => meta.map(|meta| meta.submitter_pid),
                Err(error) => {
                    warn!("Run {id} has no readable meta: {error:#}");
                    None
                }
            }
        })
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

    /// Performs a submit and reports the queued run's id as
    /// `RunsMsg::Submitted`, or anything else as `RunsMsg::SubmitFailed`.
    pub(super) fn submit(&self, action: RunsAction) {
        let backend = Arc::clone(&self.backend);
        let ui = self.ui.clone();
        on_work_thread(move || {
            Box::pin(async move {
                let msg = match backend.perform(action).await {
                    Ok(report) => match report.outcomes.as_slice() {
                        [
                            Outcome {
                                id: Some(id),
                                kind: OutcomeKind::Ok,
                                ..
                            },
                        ] => RunsMsg::Submitted(*id),
                        outcomes => RunsMsg::SubmitFailed(
                            outcomes
                                .iter()
                                .map(|outcome| strip_control(&outcome.message))
                                .collect::<Vec<_>>()
                                .join("; "),
                        ),
                    },
                    Err(err) => RunsMsg::SubmitFailed(strip_control(&format!("{err:#}"))),
                };
                let _ = ui.send(UiMsg::Runs(msg));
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
/// why. Run notices compare each snapshot with the last one read; the first
/// is only kept, so runs that changed before the UI started stay quiet, and
/// a failed round keeps the last one, so runs do not notify again after it.
async fn poll(
    backend: Arc<dyn RunsBackend>,
    ui: UnboundedSender<UiMsg>,
    interest: Arc<Mutex<Interest>>,
    wake: Arc<Notify>,
) {
    let mut was_open = false;
    let mut last_read: Option<RunsSnapshot> = None;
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
        if failure.is_none() {
            let events = last_read
                .replace(snapshot.clone())
                .map(|prev| run_events(&prev, &snapshot))
                .unwrap_or_default();
            if !send_run_notices(&backend, &ui, events).await {
                return;
            }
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

/// Sends each event that may file a notice, and returns false once the UI's
/// inbox is closed. A queued run counts only when it first appears and this
/// process submitted it.
async fn send_run_notices(
    backend: &Arc<dyn RunsBackend>,
    ui: &UnboundedSender<UiMsg>,
    events: Vec<RunEvent>,
) -> bool {
    for RunEvent {
        hook,
        run,
        previous,
        ..
    } in events
    {
        let notifies = match hook {
            HookEvent::RunCompleted | HookEvent::RunFailed | HookEvent::RunInterrupted => true,
            HookEvent::RunQueued if previous.is_none() => {
                let call = Arc::clone(backend);
                let id = run.id;
                let submitter = on_work_thread(move || call.submitter_pid(id)).await;
                matches!(submitter, Ok(Some(pid)) if pid == std::process::id())
            }
            _ => false,
        };
        if notifies
            && ui
                .send(UiMsg::RunNotice {
                    hook,
                    run: Box::new(run),
                })
                .is_err()
        {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runs::model::RunStatus;
    use crate::runs::model::test_support::record;
    use std::collections::{HashMap, VecDeque};
    use tokio::sync::mpsc::unbounded_channel;

    const FEED_WAIT: Duration = Duration::from_secs(10);

    /// A daemon that answers each poll with the next scripted round, an
    /// `Err` standing for a round that could not reach it.
    struct Scripted {
        rounds: Mutex<VecDeque<Result<RunsSnapshot, &'static str>>>,
        submitters: HashMap<RunId, u32>,
    }

    impl RunsBackend for Scripted {
        fn snapshot(&self, _start: bool) -> BoxFuture<Result<RunsSnapshot>> {
            let round = self
                .rounds
                .lock()
                .pop_front()
                .unwrap_or(Err("the script is over"));
            Box::pin(std::future::ready(round.map_err(anyhow::Error::msg)))
        }

        fn log_tail(&self, _run: RunRecord, _lines: usize) -> BoxFuture<Result<Vec<String>>> {
            Box::pin(std::future::ready(Ok(Vec::new())))
        }

        fn perform(&self, _action: RunsAction) -> BoxFuture<Result<ActionReport>> {
            Box::pin(std::future::ready(Err(anyhow::anyhow!("not scripted"))))
        }

        fn submitter_pid(&self, id: RunId) -> BoxFuture<Option<u32>> {
            Box::pin(std::future::ready(self.submitters.get(&id).copied()))
        }
    }

    fn snapshot(runs: Vec<RunRecord>) -> RunsSnapshot {
        RunsSnapshot {
            groups: Vec::new(),
            runs,
        }
    }

    /// The run notices the feed sends over `rounds` polls, as run id and
    /// step.
    async fn notices_over(
        rounds: Vec<Result<RunsSnapshot, &'static str>>,
        submitters: HashMap<RunId, u32>,
    ) -> Vec<(u64, HookEvent)> {
        let count = rounds.len();
        let backend = Scripted {
            rounds: Mutex::new(rounds.into()),
            submitters,
        };
        let (tx, mut rx) = unbounded_channel();
        let feed = RunsFeed::with_backend(Arc::new(backend), tx);
        let mut notices = Vec::new();
        let mut polled = 0;
        while polled < count {
            match tokio::time::timeout(FEED_WAIT, rx.recv()).await {
                Ok(Some(UiMsg::RunNotice { hook, run })) => notices.push((run.id.0, hook)),
                Ok(Some(UiMsg::Runs(_))) => {
                    polled += 1;
                    feed.refresh();
                }
                other => panic!("the feed stopped early: {other:?}"),
            }
        }
        notices
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_first_snapshot_files_nothing_and_later_steps_notify() {
        let other_pid = std::process::id().wrapping_add(1);
        let baseline = snapshot(vec![
            record(1, "default", RunStatus::Success),
            record(2, "default", RunStatus::Running),
        ]);
        let later = snapshot(vec![
            record(1, "default", RunStatus::Success),
            record(2, "default", RunStatus::Failed),
            record(3, "default", RunStatus::Killed),
            record(4, "default", RunStatus::Queued),
            record(5, "default", RunStatus::Queued),
            record(6, "default", RunStatus::Success),
        ]);
        let submitters = HashMap::from([
            (RunId(4), std::process::id()),
            (RunId(5), other_pid),
            (RunId(6), other_pid),
        ]);

        let notices = notices_over(vec![Ok(baseline), Ok(later)], submitters).await;

        assert_eq!(
            notices,
            [
                (2, HookEvent::RunFailed),
                (3, HookEvent::RunInterrupted),
                (4, HookEvent::RunQueued),
                (6, HookEvent::RunCompleted),
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_round_is_never_the_snapshot_compared_with() {
        let before = snapshot(vec![
            record(1, "default", RunStatus::Success),
            record(2, "default", RunStatus::Running),
        ]);
        let after = snapshot(vec![
            record(1, "default", RunStatus::Success),
            record(2, "default", RunStatus::Success),
        ]);

        let notices = notices_over(
            vec![
                Err("no daemon yet"),
                Ok(before),
                Err("daemon restarting"),
                Ok(after),
            ],
            HashMap::new(),
        )
        .await;

        assert_eq!(notices, [(2, HookEvent::RunCompleted)]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_run_queued_again_after_a_stash_files_no_second_queued_notice() {
        let submitters = HashMap::from([(RunId(1), std::process::id())]);

        let notices = notices_over(
            vec![
                Ok(snapshot(Vec::new())),
                Ok(snapshot(vec![record(1, "default", RunStatus::Queued)])),
                Ok(snapshot(vec![record(1, "default", RunStatus::Stashed)])),
                Ok(snapshot(vec![record(1, "default", RunStatus::Queued)])),
            ],
            submitters,
        )
        .await;

        assert_eq!(notices, [(1, HookEvent::RunQueued)]);
    }
}
