use super::*;
use crate::mesh::test_support::TempDir;
use crate::runs::actions::{ActionReport, Outcome, OutcomeKind, RunsAction};
use crate::runs::engine::test_daemon::TestDaemon;
use crate::runs::model::test_support::record;
use crate::runs::model::{GroupStatus, RunGroup, RunId, RunRecord, RunStatus, RunsSnapshot};
use crate::runs::paths::RunsPaths;
use crate::tui::runs::{BoxFuture, RunsBackend, RunsFeed, RunsMsg, RunsOutcome};
use chrono::{DateTime, Local, TimeZone, Utc};
use std::sync::atomic::{AtomicUsize, Ordering};

/// How long a test waits for the feed before it is declared stuck.
const FEED_WAIT: Duration = Duration::from_secs(10);

fn wall() -> DateTime<Local> {
    Local.with_ymd_and_hms(2026, 12, 15, 13, 6, 24).unwrap()
}

fn ago(seconds: i64) -> DateTime<Utc> {
    (wall() - chrono::Duration::seconds(seconds)).with_timezone(&Utc)
}

fn run(id: u64, group: &str, status: RunStatus, task: &str, agent: Option<&str>) -> RunRecord {
    RunRecord {
        label: Some(task.to_string()),
        agent: agent.map(str::to_string),
        ..record(id, group, status)
    }
}

fn started(run: RunRecord, seconds_ago: i64) -> RunRecord {
    RunRecord {
        started_at: Some(ago(seconds_ago)),
        ..run
    }
}

fn finished(run: RunRecord, seconds_ago: i64, took: i64) -> RunRecord {
    RunRecord {
        ended_at: Some(ago(seconds_ago - took)),
        ..started(run, seconds_ago)
    }
}

fn group(name: &str, status: GroupStatus, parallel: usize) -> RunGroup {
    RunGroup {
        name: name.to_string(),
        status,
        parallel,
    }
}

/// Three groups with running, paused, queued, waiting and finished runs,
/// and more finished reviews than the screen lists.
fn dashboard() -> RunsSnapshot {
    use RunStatus::*;
    let reviewer = Some("pr-reviewer");
    let mut runs = vec![
        started(
            run(
                52,
                "reviews",
                Running,
                "web-app/pr:812#jdoe@44ab01c9",
                reviewer,
            ),
            43,
        ),
        started(
            run(
                51,
                "reviews",
                Running,
                "example-api/pr:1690#alicedev@9c1e2a7b",
                reviewer,
            ),
            252,
        ),
        started(
            run(56, "triage", Running, "triage bug 4823", Some("triage")),
            142,
        ),
        started(
            run(55, "triage", Paused, "triage bug 4821", Some("triage")),
            361,
        ),
        run(
            53,
            "reviews",
            Queued,
            "example-api/pr:1691#alicedev@0f3d6e21",
            reviewer,
        ),
        run(
            54,
            "default",
            Queued,
            "summarize what changed in ~/code/foo since Monday",
            None,
        ),
        run(
            57,
            "default",
            Waiting,
            "dependency audit (after 54)",
            Some("auditor"),
        ),
        finished(
            run(
                50,
                "reviews",
                Success,
                "example-api/pr:1674#alicedev@d50453b0",
                reviewer,
            ),
            12_319,
            226,
        ),
        finished(
            RunRecord {
                exit_code: Some(1),
                ..run(
                    49,
                    "reviews",
                    Failed,
                    "web-app/pr:809#jdoe@a1b2c3d4",
                    reviewer,
                )
            },
            153_984,
            722,
        ),
        finished(
            run(47, "triage", Success, "triage bug 4817", Some("triage")),
            160_000,
            310,
        ),
        finished(
            run(
                46,
                "reviews",
                Killed,
                "example-api/pr:1668#alicedev@77e0a1f2",
                reviewer,
            ),
            170_000,
            65,
        ),
    ];
    for id in 40..=43 {
        runs.push(finished(
            run(
                id,
                "reviews",
                Success,
                &format!("older review {id}"),
                reviewer,
            ),
            200_000 + i64::try_from(id).unwrap() * 100,
            60,
        ));
    }
    runs.sort_by_key(|run| run.id);
    RunsSnapshot {
        groups: vec![
            group("default", GroupStatus::Paused, 1),
            group("reviews", GroupStatus::Running, 3),
            group("triage", GroupStatus::Running, 5),
        ],
        runs,
    }
}

fn empty() -> RunsSnapshot {
    RunsSnapshot {
        groups: vec![group("default", GroupStatus::Running, 1)],
        runs: Vec::new(),
    }
}

fn runs_harness(width: u16, height: u16, snapshot: RunsSnapshot) -> Harness {
    let mut harness = Harness::standalone(width, height);
    harness.app.wall_origin = wall();
    harness
        .app
        .handle_msg(UiMsg::Runs(RunsMsg::Snapshot(snapshot)));
    harness
}

fn open(harness: &mut Harness) {
    assert_eq!(harness.press_event(alt(KeyCode::Char('r'))), None);
    assert_eq!(harness.app.layer(), Layer::Overlay(OverlayKind::Runs));
}

#[test]
fn the_runs_screen_frames() {
    for (width, height) in [(120, 36), (80, 24)] {
        let mut harness = runs_harness(width, height, dashboard());
        open(&mut harness);
        insta::assert_snapshot!(format!("runs_dashboard_{width}x{height}"), harness.draw());

        harness.press(KeyCode::Tab);
        harness.press(KeyCode::Down);
        harness.press(KeyCode::Down);
        insta::assert_snapshot!(format!("runs_group_{width}x{height}"), harness.draw());

        let mut harness = runs_harness(width, height, empty());
        open(&mut harness);
        insta::assert_snapshot!(format!("runs_empty_{width}x{height}"), harness.draw());
    }
}

/// The finished runs past the last five of a group are counted, not
/// listed, and the table's rows follow the running, queued, finished order.
#[test]
fn the_table_lists_active_runs_first_and_counts_the_hidden_finished_ones() {
    let mut harness = runs_harness(120, 36, dashboard());
    open(&mut harness);
    let frame = harness.draw();
    assert!(frame.contains("+ 2 older finished runs"), "{frame}");
    assert!(frame.contains("older review 41"), "{frame}");
    assert!(!frame.contains("older review 42"), "{frame}");
    let row_of = |text: &str| {
        frame
            .lines()
            .position(|line| line.contains(text))
            .unwrap_or_else(|| panic!("no {text:?} in\n{frame}"))
    };
    assert!(row_of("triage bug 4823") < row_of("example-api/pr:1691"));
    assert!(row_of("example-api/pr:1691") < row_of("example-api/pr:1674"));
}

#[test]
fn alt_r_esc_and_q_close_the_runs_screen() {
    let mut harness = runs_harness(80, 24, dashboard());
    open(&mut harness);
    assert_eq!(harness.press_event(alt(KeyCode::Char('r'))), None);
    assert_eq!(harness.app.layer(), Layer::Composer);

    open(&mut harness);
    harness.press(KeyCode::Esc);
    assert_eq!(harness.app.layer(), Layer::Composer);

    for q in [KeyEvent::from(KeyCode::Char('q')), alt(KeyCode::Char('q'))] {
        open(&mut harness);
        assert_eq!(harness.press_event(q), None);
        assert_eq!(harness.app.layer(), Layer::Composer, "{q:?}");
    }
    open(&mut harness);
    harness.press_event(ctrl(KeyCode::Char('q')));
    assert_eq!(harness.app.layer(), Layer::Overlay(OverlayKind::Runs));
}

/// Bare `.runs` opens the screen between turns and during one, and is
/// never handed on as a line; a macro named `runs` takes the line instead.
#[test]
fn the_runs_command_opens_the_screen_unless_a_macro_takes_it() {
    let mut harness = runs_harness(80, 24, dashboard());
    harness.type_text(".runs");
    assert_eq!(harness.press(KeyCode::Enter), None);
    assert_eq!(harness.app.layer(), Layer::Overlay(OverlayKind::Runs));
    assert_eq!(harness.app.composer_text(), "");
    harness.press(KeyCode::Esc);

    harness.app.begin_turn("work", false);
    harness.type_text(".runs");
    assert_eq!(harness.press(KeyCode::Enter), None);
    assert_eq!(harness.app.layer(), Layer::Overlay(OverlayKind::Runs));
    assert!(harness.app.queued.is_empty());

    let mut harness = runs_harness(80, 24, dashboard());
    harness.app.macros = vec![(RUNS_COMMAND.to_string(), "my runs".to_string())];
    harness.type_text(".runs");
    assert_eq!(
        harness.press(KeyCode::Enter),
        Some(Command::Submit(".runs".to_string(), Vec::new()))
    );
    assert_eq!(harness.app.layer(), Layer::Composer);
}

#[test]
fn a_close_outcome_closes_the_screen() {
    let mut harness = runs_harness(80, 24, dashboard());
    open(&mut harness);
    harness.app.carry_out_runs(RunsOutcome::Close);
    assert_eq!(harness.app.layer(), Layer::Composer);
}

#[test]
fn a_set_composer_outcome_fills_the_composer_and_closes_the_screen() {
    let mut harness = runs_harness(80, 24, dashboard());
    open(&mut harness);
    harness
        .app
        .carry_out_runs(RunsOutcome::SetComposer("coyote --run-show 51".to_string()));
    assert_eq!(harness.app.layer(), Layer::Composer);
    assert_eq!(harness.app.composer_text(), "coyote --run-show 51");
}

#[test]
fn a_submitted_run_takes_the_highlight() {
    let mut harness = runs_harness(80, 24, dashboard());
    open(&mut harness);
    assert_eq!(harness.app.runs.highlighted(), Some(RunId(56)));
    harness
        .app
        .handle_msg(UiMsg::Runs(RunsMsg::Submitted(RunId(53))));
    assert_eq!(harness.app.runs.highlighted(), Some(RunId(53)));
}

/// The footer names the runs only while one is running, paused or queued.
#[test]
fn the_footer_shows_the_runs_field_only_while_a_run_is_active() {
    use RunStatus::*;
    let footer = |runs: Vec<RunRecord>| {
        let mut harness = runs_harness(
            120,
            36,
            RunsSnapshot {
                groups: vec![group("default", GroupStatus::Running, 1)],
                runs,
            },
        );
        harness.draw().lines().last().unwrap().to_string()
    };
    let active = footer(vec![
        record(1, "default", Running),
        record(2, "default", Running),
        record(3, "default", Paused),
        record(4, "default", Queued),
        record(5, "default", Success),
    ]);
    assert!(active.contains("runs 2 ⠋ 1 ⏸ 1 ◦"), "{active}");
    assert!(footer(vec![record(1, "default", Paused)]).contains("runs 1 ⏸"));
    for idle in [
        Vec::new(),
        vec![record(1, "default", Success), record(2, "default", Failed)],
        vec![record(1, "default", Stashed)],
    ] {
        let line = footer(idle);
        assert!(!line.contains("runs"), "{line}");
    }
}

/// A stand-in for the runs daemon whose snapshot blocks its thread for
/// `delay`, as a daemon slow to answer would.
#[derive(Default)]
struct FakeBackend {
    snapshot: RunsSnapshot,
    delay: Duration,
    /// Whether every snapshot fails, as with no daemon to reach.
    unreachable: bool,
    fetching: AtomicBool,
    /// Whether each snapshot asked for a daemon to be started.
    starts: parking_lot::Mutex<Vec<bool>>,
    performed: AtomicUsize,
}

impl RunsBackend for FakeBackend {
    fn snapshot(&self, start: bool) -> BoxFuture<anyhow::Result<RunsSnapshot>> {
        self.starts.lock().push(start);
        self.fetching.store(true, Ordering::SeqCst);
        std::thread::sleep(self.delay);
        self.fetching.store(false, Ordering::SeqCst);
        if self.unreachable {
            return Box::pin(std::future::ready(Err(anyhow::anyhow!("no daemon"))));
        }
        Box::pin(std::future::ready(Ok(self.snapshot.clone())))
    }

    fn log_tail(&self, run: RunRecord, lines: usize) -> BoxFuture<anyhow::Result<Vec<String>>> {
        Box::pin(std::future::ready(Ok(vec![format!(
            "the last {lines} lines of run {}",
            run.id
        )])))
    }

    fn perform(&self, _action: RunsAction) -> BoxFuture<anyhow::Result<ActionReport>> {
        self.performed.fetch_add(1, Ordering::SeqCst);
        Box::pin(std::future::ready(Ok(ActionReport {
            outcomes: vec![Outcome {
                id: None,
                kind: OutcomeKind::Ok,
                message: "listed the groups".to_string(),
            }],
            data: None,
        })))
    }
}

fn with_feed(harness: &mut Harness, backend: &Arc<FakeBackend>) -> UnboundedReceiver<UiMsg> {
    let (tx, rx) = unbounded_channel();
    harness.app.runs.attach(RunsFeed::with_backend(
        Arc::clone(backend) as Arc<dyn RunsBackend>,
        tx,
    ));
    rx
}

async fn next_runs_msg(rx: &mut UnboundedReceiver<UiMsg>) -> RunsMsg {
    match tokio::time::timeout(FEED_WAIT, rx.recv()).await {
        Ok(Some(UiMsg::Runs(msg))) => msg,
        other => panic!("the feed sent no runs message: {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_perform_outcome_reports_action_done() {
    let backend = Arc::new(FakeBackend::default());
    let mut harness = runs_harness(120, 36, dashboard());
    let mut rx = with_feed(&mut harness, &backend);
    open(&mut harness);

    harness
        .app
        .carry_out_runs(RunsOutcome::Perform(RunsAction::Groups));

    let report = loop {
        if let RunsMsg::ActionDone(report) = next_runs_msg(&mut rx).await {
            break report;
        }
    };
    assert_eq!(backend.performed.load(Ordering::SeqCst), 1);
    assert_eq!(report.outcomes[0].message, "listed the groups");
    harness
        .app
        .handle_msg(UiMsg::Runs(RunsMsg::ActionDone(report)));
    let frame = harness.draw();
    assert!(frame.contains("listed the groups"), "{frame}");
}

/// The feed asks a slow daemon on its own threads: while a snapshot is
/// still on its way, frames draw and keys act at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_daemon_never_holds_up_a_frame() {
    let delay = Duration::from_secs(2);
    let backend = Arc::new(FakeBackend {
        snapshot: dashboard(),
        delay,
        ..FakeBackend::default()
    });
    let mut harness = runs_harness(120, 36, RunsSnapshot::default());
    let mut rx = with_feed(&mut harness, &backend);
    let deadline = Instant::now() + FEED_WAIT;
    while !backend.fetching.load(Ordering::SeqCst) {
        assert!(Instant::now() < deadline, "the feed never asked the daemon");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    let drawing = Instant::now();
    open(&mut harness);
    for _ in 0..20 {
        harness.render();
        harness.press(KeyCode::Down);
    }
    assert!(
        backend.fetching.load(Ordering::SeqCst),
        "the frames waited for the snapshot"
    );
    assert!(drawing.elapsed() < delay, "{:?}", drawing.elapsed());

    loop {
        let msg = next_runs_msg(&mut rx).await;
        let filled = matches!(&msg, RunsMsg::Snapshot(snapshot) if !snapshot.runs.is_empty());
        harness.app.handle_msg(UiMsg::Runs(msg));
        if filled && backend.starts.lock().len() >= 2 {
            break;
        }
    }
    assert!(harness.draw().contains("web-app/pr:812"));
    // The footer's poll never starts a daemon; the round after the screen
    // opened may.
    assert_eq!(backend.starts.lock()[..2], [false, true]);
}

/// While the screen is open the feed reads the highlighted run's log.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_feed_reads_the_highlighted_runs_log() {
    let backend = Arc::new(FakeBackend {
        snapshot: dashboard(),
        ..FakeBackend::default()
    });
    let mut harness = runs_harness(120, 36, RunsSnapshot::default());
    let mut rx = with_feed(&mut harness, &backend);
    open(&mut harness);

    let (id, lines) = loop {
        match next_runs_msg(&mut rx).await {
            RunsMsg::LogTail { id, lines } => break (id, lines),
            msg => harness.app.handle_msg(UiMsg::Runs(msg)),
        }
    };
    assert_eq!(Some(id), harness.app.runs.highlighted());
    harness
        .app
        .handle_msg(UiMsg::Runs(RunsMsg::LogTail { id, lines }));
    assert_eq!(
        harness.app.runs.log_tail(),
        Some(&(id, vec![format!("the last 100 lines of run {id}")]))
    );
}

/// An open screen whose daemon cannot be reached says so instead of
/// showing the empty state.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreachable_daemon_is_named_on_the_open_screen() {
    let backend = Arc::new(FakeBackend {
        unreachable: true,
        ..FakeBackend::default()
    });
    let mut harness = runs_harness(120, 36, dashboard());
    let mut rx = with_feed(&mut harness, &backend);
    open(&mut harness);

    let reason = loop {
        match next_runs_msg(&mut rx).await {
            RunsMsg::Unreachable(reason) => break reason,
            msg => harness.app.handle_msg(UiMsg::Runs(msg)),
        }
    };
    harness
        .app
        .handle_msg(UiMsg::Runs(RunsMsg::Unreachable(reason)));
    let frame = harness.draw();
    assert!(
        frame.contains("Cannot reach the runs daemon: no daemon"),
        "{frame}"
    );
    assert!(!frame.contains("No runs yet"), "{frame}");
    assert!(!frame.contains("web-app/pr:812"), "{frame}");
}

/// The footer's poll reads a serving daemon's runs and, with none
/// serving, reports none without starting one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_footer_poll_reads_a_daemon_and_never_starts_one() {
    let daemon = TestDaemon::start().await;
    daemon.add_stashed(&[("COYOTE_RUN_ID", "7")]).await;
    let (tx, mut rx) = unbounded_channel();
    let feed = RunsFeed::start(daemon.paths().clone(), tx);
    match next_runs_msg(&mut rx).await {
        RunsMsg::Snapshot(snapshot) => {
            let ids: Vec<RunId> = snapshot.runs.iter().map(|run| run.id).collect();
            assert_eq!(ids, [RunId(7)]);
        }
        other => panic!("not a snapshot: {other:?}"),
    }
    drop(feed);

    let dir = TempDir::new("runs-feed-none");
    let paths = RunsPaths::under(&dir.path);
    let (tx, mut rx) = unbounded_channel();
    let _feed = RunsFeed::start(paths.clone(), tx);
    match next_runs_msg(&mut rx).await {
        RunsMsg::Snapshot(snapshot) => assert_eq!(snapshot, RunsSnapshot::default()),
        other => panic!("not a snapshot: {other:?}"),
    }
    assert!(!paths.dir().exists());
}
