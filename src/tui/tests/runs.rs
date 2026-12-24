use super::*;
use crate::hooks::HookEvent;
use crate::mesh::test_support::TempDir;
use crate::runs::actions::{ActionReport, Outcome, OutcomeKind, RunsAction};
use crate::runs::engine::test_daemon::TestDaemon;
use crate::runs::model::test_support::record;
use crate::runs::model::{GroupStatus, RunGroup, RunId, RunRecord, RunStatus, RunsSnapshot};
use crate::runs::paths::RunsPaths;
use crate::runs::submit::SubmitRequest;
use crate::tui::runs::{BoxFuture, Pane, RunsBackend, RunsFeed, RunsMsg, RunsOutcome, runs_key};
use chrono::{DateTime, Local, TimeZone, Utc};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Notify;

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

        harness.press(KeyCode::BackTab);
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
    let mut harness = runs_harness(120, 48, dashboard());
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

/// A worker group beside an untagged one; the worker run carries a prompt
/// to prove it never shows.
fn with_worker(requester_label: &str) -> RunsSnapshot {
    let worker = RunRecord {
        prompt: Some("peer task text".to_string()),
        worker: Some(crate::runs::records::WorkerRunTag {
            task: "task-7".to_string(),
            requester_label: requester_label.to_string(),
        }),
        ..started(
            run(
                70,
                "work-ab12cd34",
                RunStatus::Running,
                "work:dev 7f3a9c01",
                None,
            ),
            43,
        )
    };
    RunsSnapshot {
        groups: vec![
            group("triage", GroupStatus::Running, 5),
            group("work-ab12cd34", GroupStatus::Running, 2),
        ],
        runs: vec![
            started(
                run(
                    56,
                    "triage",
                    RunStatus::Running,
                    "triage bug 4823",
                    Some("triage"),
                ),
                142,
            ),
            worker,
        ],
    }
}

#[test]
fn a_worker_run_shows_its_tag_and_its_group_the_requester() {
    let mut harness = runs_harness(120, 36, with_worker("alice"));
    open(&mut harness);
    let frame = harness.draw();
    assert!(frame.contains("worker · alice · task task-7"), "{frame}");
    assert!(
        frame.contains("run 70 · worker · alice · task task-7"),
        "{frame}"
    );
    assert!(frame.contains("triage bug 4823"), "{frame}");
    assert!(!frame.contains("work:dev"), "{frame}");
    assert!(!frame.contains("peer task text"), "{frame}");

    harness.press(KeyCode::Char('i'));
    let frame = harness.draw();
    assert!(frame.contains("run 70 · details"), "{frame}");
    assert!(
        frame.contains("task       worker · alice · task task-7"),
        "{frame}"
    );
    assert!(!frame.contains("peer task text"), "{frame}");

    harness.press(KeyCode::BackTab);
    harness.press(KeyCode::Down);
    let frame = harness.draw();
    assert!(frame.contains("triage · parallel 5 · running"), "{frame}");
    assert!(!frame.contains("triage ("), "{frame}");
    assert!(!frame.contains("worker ·"), "{frame}");
    harness.press(KeyCode::Down);
    let frame = harness.draw();
    assert!(
        frame.contains("work-ab12cd34 (alice) · parallel 2 · running"),
        "{frame}"
    );
}

#[test]
fn a_worker_group_dialog_names_the_requester() {
    let mut harness = runs_harness(120, 36, with_worker("alice"));
    open(&mut harness);
    harness.press(KeyCode::BackTab);
    harness.press(KeyCode::Down);
    harness.press(KeyCode::Down);

    for (key, title) in [
        (' ', "Group work-ab12cd34 (alice)"),
        ('d', "Remove group work-ab12cd34 (alice)?"),
        ('x', "Kill the runs of group work-ab12cd34 (alice)?"),
    ] {
        harness.press(KeyCode::Char(key));
        let frame = harness.draw();
        assert!(frame.contains(title), "{title:?} in\n{frame}");
        harness.press(KeyCode::Esc);
    }
}

#[test]
fn the_filter_never_matches_a_worker_run_prompt() {
    let mut harness = runs_harness(120, 36, with_worker("alice"));
    open(&mut harness);
    harness.type_text("/peer task");
    assert_eq!(harness.app.runs.highlighted(), None);
    harness.press(KeyCode::Esc);

    harness.type_text("/work:dev");
    assert_eq!(harness.app.runs.highlighted(), Some(RunId(70)));
}

#[test]
fn a_worker_run_drops_control_characters_from_its_requester() {
    let mut harness = runs_harness(120, 36, with_worker("al\u{1b}[31mice\u{7}\r\n\u{202E}"));
    open(&mut harness);
    let frame = harness.draw();
    assert!(
        frame.contains("worker · al[31mice · task task-7"),
        "{frame}"
    );
    assert!(
        !frame.contains(['\u{1b}', '\u{7}', '\r', '\u{202E}']),
        "{frame:?}"
    );

    harness.press(KeyCode::BackTab);
    harness.press(KeyCode::Down);
    harness.press(KeyCode::Down);
    let frame = harness.draw();
    assert!(
        frame.contains("work-ab12cd34 (al[31mice) · parallel 2"),
        "{frame}"
    );
    assert!(
        !frame.contains(['\u{1b}', '\u{7}', '\r', '\u{202E}']),
        "{frame:?}"
    );
}

/// Alt+Q is not `q`: it leaves the screen open, as Ctrl+Q does.
#[test]
fn alt_r_esc_and_q_close_the_runs_screen() {
    let mut harness = runs_harness(80, 24, dashboard());
    open(&mut harness);
    assert_eq!(harness.press_event(alt(KeyCode::Char('r'))), None);
    assert_eq!(harness.app.layer(), Layer::Composer);

    open(&mut harness);
    harness.press(KeyCode::Esc);
    assert_eq!(harness.app.layer(), Layer::Composer);

    open(&mut harness);
    assert_eq!(harness.press(KeyCode::Char('q')), None);
    assert_eq!(harness.app.layer(), Layer::Composer);
    open(&mut harness);
    for held in [alt(KeyCode::Char('q')), ctrl(KeyCode::Char('q'))] {
        harness.press_event(held);
        assert_eq!(
            harness.app.layer(),
            Layer::Overlay(OverlayKind::Runs),
            "{held:?}"
        );
    }
}

#[test]
fn runs_key_closes_on_q_but_not_on_alt_q() {
    let mut harness = runs_harness(80, 24, dashboard());
    open(&mut harness);
    let screen = &mut harness.app.runs;
    assert!(matches!(
        runs_key(screen, alt(KeyCode::Char('q'))),
        RunsOutcome::None
    ));
    assert!(matches!(
        runs_key(screen, KeyEvent::from(KeyCode::Char('q'))),
        RunsOutcome::Close
    ));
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

fn letter(c: char) -> KeyEvent {
    KeyEvent::from(KeyCode::Char(c))
}

/// The dashboard open on run 51, the last of the four started runs.
fn on_run_51(width: u16, height: u16) -> Harness {
    let mut harness = runs_harness(width, height, dashboard());
    open(&mut harness);
    for _ in 0..3 {
        harness.press(KeyCode::Down);
    }
    assert_eq!(harness.app.runs.highlighted(), Some(RunId(51)));
    harness
}

/// The dashboard open with the groups pane on `reviews`.
fn on_reviews(width: u16, height: u16) -> Harness {
    let mut harness = runs_harness(width, height, dashboard());
    open(&mut harness);
    harness.press(KeyCode::BackTab);
    harness.press(KeyCode::Down);
    harness.press(KeyCode::Down);
    assert_eq!(harness.app.runs.focus(), Pane::Groups);
    harness
}

#[test]
fn the_actions_menus_and_the_kill_confirm_frame() {
    let mut harness = on_run_51(120, 36);
    harness.press(KeyCode::Char(' '));
    let menu = harness.draw();
    for text in [
        "Run 51",
        "running 4m12s",
        "Open the full log",
        "Pause (freeze the process)",
        ".runs pause 51",
        ".runs kill 51",
        ".runs rerun 51",
        ".runs show 51",
        "Command: .runs log 51",
    ] {
        assert!(menu.contains(text), "{text:?} in\n{menu}");
    }
    insta::assert_snapshot!("runs_run_menu_120x36", menu);

    harness.press(KeyCode::Esc);
    harness.press(KeyCode::Char('x'));
    let confirm = harness.draw();
    for text in [
        "Kill run 51?",
        "SIGKILL after 5 s",
        "pr-reviewer",
        "Command: .runs kill 51",
        "y kill",
    ] {
        assert!(confirm.contains(text), "{text:?} in\n{confirm}");
    }
    insta::assert_snapshot!("runs_kill_confirm_120x36", confirm);

    let mut harness = on_reviews(120, 36);
    harness.press(KeyCode::Char(' '));
    let menu = harness.draw();
    for text in [
        "Group reviews",
        "parallel 3",
        ".runs pause --group reviews",
        "Parallel 3 -> 4",
        ".runs group parallel reviews 4",
        "Parallel 3 -> 2",
        ".runs clean --group reviews",
        ".runs group add <name>",
        "Remove group (only when empty)",
    ] {
        assert!(menu.contains(text), "{text:?} in\n{menu}");
    }
    assert!(!menu.contains("--run-group"), "{menu}");
    insta::assert_snapshot!("runs_group_menu_120x36", menu);
}

#[test]
fn x_then_y_kills_the_run_and_x_then_esc_does_not() {
    let mut harness = on_run_51(120, 36);
    let screen = &mut harness.app.runs;
    assert!(matches!(runs_key(screen, letter('x')), RunsOutcome::None));
    assert!(matches!(
        runs_key(screen, letter('y')),
        RunsOutcome::Perform(RunsAction::Kill { ids, group: None }) if ids == [RunId(51)]
    ));

    assert!(matches!(runs_key(screen, letter('x')), RunsOutcome::None));
    assert!(matches!(
        runs_key(screen, KeyEvent::from(KeyCode::Esc)),
        RunsOutcome::None
    ));
    assert!(matches!(runs_key(screen, letter('y')), RunsOutcome::None));
    assert!(matches!(runs_key(screen, letter('x')), RunsOutcome::None));
    assert!(matches!(runs_key(screen, letter('n')), RunsOutcome::None));
    assert!(matches!(runs_key(screen, letter('y')), RunsOutcome::None));
}

/// Only kill, remove and clean ask first; the other letters perform at once.
#[test]
fn only_kill_remove_and_clean_confirm() {
    let mut harness = on_run_51(120, 36);
    let screen = &mut harness.app.runs;
    assert!(matches!(
        runs_key(screen, letter('p')),
        RunsOutcome::Perform(RunsAction::Pause { ids, group: None }) if ids == [RunId(51)]
    ));
    assert!(matches!(
        runs_key(screen, letter('r')),
        RunsOutcome::Perform(RunsAction::Rerun(ids)) if ids == [RunId(51)]
    ));

    let mut harness = on_reviews(120, 36);
    let screen = &mut harness.app.runs;
    assert!(matches!(runs_key(screen, letter('d')), RunsOutcome::None));
    assert!(matches!(
        runs_key(screen, letter('y')),
        RunsOutcome::Perform(RunsAction::GroupRemove(name)) if name == "reviews"
    ));
    assert!(matches!(runs_key(screen, letter(' ')), RunsOutcome::None));
    assert!(matches!(runs_key(screen, letter('C')), RunsOutcome::None));
    assert!(matches!(
        runs_key(screen, letter('y')),
        RunsOutcome::Perform(RunsAction::Clean { group: Some(name) }) if name == "reviews"
    ));
}

/// The dashboard open with the filter kept on `text`, which matches one run.
fn filtered_to(snapshot: RunsSnapshot, text: &str, id: u64) -> Harness {
    let mut harness = runs_harness(120, 36, snapshot);
    open(&mut harness);
    harness.type_text(&format!("/{text}"));
    harness.press(KeyCode::Enter);
    assert_eq!(harness.app.runs.highlighted(), Some(RunId(id)));
    harness
}

#[test]
fn the_run_letters_remove_stash_and_enqueue() {
    let mut harness = filtered_to(dashboard(), "1691", 53);
    let screen = &mut harness.app.runs;
    assert!(matches!(runs_key(screen, letter('d')), RunsOutcome::None));
    assert!(matches!(
        runs_key(screen, letter('y')),
        RunsOutcome::Perform(RunsAction::Remove(ids)) if ids == [RunId(53)]
    ));
    assert!(matches!(
        runs_key(screen, letter('S')),
        RunsOutcome::Perform(RunsAction::Stash(ids)) if ids == [RunId(53)]
    ));

    let mut snapshot = dashboard();
    for run in snapshot.runs.iter_mut().filter(|run| run.id == RunId(54)) {
        run.status = RunStatus::Stashed;
    }
    let mut harness = filtered_to(snapshot, "summarize", 54);
    assert!(matches!(
        runs_key(&mut harness.app.runs, letter('e')),
        RunsOutcome::Perform(RunsAction::Enqueue(ids)) if ids == [RunId(54)]
    ));
}

/// `all` is not a group, so its menu offers no clean and `C` there does
/// nothing.
#[test]
fn clean_on_all_groups_does_nothing() {
    let mut harness = runs_harness(120, 36, dashboard());
    open(&mut harness);
    harness.press(KeyCode::BackTab);
    let screen = &mut harness.app.runs;
    assert!(matches!(runs_key(screen, letter(' ')), RunsOutcome::None));
    assert!(matches!(runs_key(screen, letter('C')), RunsOutcome::None));
    assert!(matches!(runs_key(screen, letter('y')), RunsOutcome::None));
    let frame = harness.draw();
    assert!(frame.contains("Command: .runs group add"), "{frame}");
    assert!(!frame.contains(".runs clean"), "{frame}");
}

#[test]
fn c_puts_the_highlighted_command_in_the_composer() {
    let mut harness = on_run_51(120, 36);
    harness.press(KeyCode::Char(' '));
    harness.press(KeyCode::Char('c'));
    assert_eq!(harness.app.layer(), Layer::Composer);
    assert_eq!(harness.app.composer_text(), ".runs log 51");

    let mut harness = on_run_51(120, 36);
    harness.press(KeyCode::Char(' '));
    harness.press(KeyCode::Down);
    harness.press(KeyCode::Char('c'));
    assert_eq!(harness.app.composer_text(), ".runs pause 51");

    let mut harness = on_run_51(120, 36);
    harness.press(KeyCode::Char('x'));
    harness.press(KeyCode::Char('c'));
    assert_eq!(harness.app.layer(), Layer::Composer);
    assert_eq!(harness.app.composer_text(), ".runs kill 51");

    let mut harness = on_reviews(120, 36);
    harness.press(KeyCode::Char(' '));
    harness.press(KeyCode::Char('a'));
    assert_eq!(harness.app.layer(), Layer::Composer);
    assert_eq!(harness.app.composer_text(), ".runs group add ");
}

#[test]
fn c_quotes_a_group_name_with_a_space() {
    let spaced = || {
        let mut snapshot = dashboard();
        for group in snapshot.groups.iter_mut().filter(|g| g.name == "reviews") {
            group.name = "pr reviews".to_string();
        }
        for run in snapshot
            .runs
            .iter_mut()
            .filter(|run| run.group == "reviews")
        {
            run.group = "pr reviews".to_string();
        }
        let mut harness = runs_harness(120, 36, snapshot);
        open(&mut harness);
        harness.press(KeyCode::BackTab);
        harness.press(KeyCode::Down);
        harness.press(KeyCode::Down);
        harness.press(KeyCode::Char(' '));
        harness
    };
    let mut harness = spaced();
    harness.press(KeyCode::Char('c'));
    assert_eq!(
        harness.app.composer_text(),
        ".runs pause --group 'pr reviews'"
    );

    let mut harness = spaced();
    harness.press(KeyCode::Down);
    harness.press(KeyCode::Char('c'));
    assert_eq!(
        harness.app.composer_text(),
        ".runs group parallel 'pr reviews' 4"
    );
}

/// Esc leaves the confirm for the menu it came from, then the menu, and
/// closes the screen only once nothing is over it.
#[test]
fn esc_backs_out_one_layer_at_a_time() {
    let mut harness = on_run_51(120, 36);
    harness.press(KeyCode::Char(' '));
    harness.press(KeyCode::Down);
    harness.press(KeyCode::Down);
    harness.press(KeyCode::Enter);
    assert!(harness.draw().contains("Kill run 51?"));
    harness.press(KeyCode::Esc);
    let frame = harness.draw();
    assert!(frame.contains("Command: .runs kill 51"), "{frame}");
    assert!(!frame.contains("Kill run 51?"), "{frame}");
    harness.press(KeyCode::Esc);
    assert!(!harness.draw().contains("Command:"));
    assert_eq!(harness.app.layer(), Layer::Overlay(OverlayKind::Runs));
    harness.press(KeyCode::Esc);
    assert_eq!(harness.app.layer(), Layer::Composer);
}

#[test]
fn plus_and_minus_change_the_parallel_limit_but_never_below_one() {
    let mut harness = on_reviews(120, 36);
    let screen = &mut harness.app.runs;
    assert!(matches!(
        runs_key(screen, letter('+')),
        RunsOutcome::Perform(RunsAction::Parallel { group, parallel: 4 }) if group == "reviews"
    ));
    assert!(matches!(
        runs_key(screen, letter('-')),
        RunsOutcome::Perform(RunsAction::Parallel { group, parallel: 2 }) if group == "reviews"
    ));

    let mut harness = on_run_51(120, 36);
    assert!(matches!(
        runs_key(&mut harness.app.runs, letter('+')),
        RunsOutcome::Perform(RunsAction::Parallel { group, parallel: 4 }) if group == "reviews"
    ));

    let mut harness = runs_harness(120, 36, dashboard());
    open(&mut harness);
    harness.press(KeyCode::BackTab);
    assert!(matches!(
        runs_key(&mut harness.app.runs, letter('+')),
        RunsOutcome::None
    ));
    let frame = harness.draw();
    assert!(
        frame.contains("Pick a group to change its parallel limit"),
        "{frame}"
    );

    harness.press(KeyCode::Down);
    assert!(matches!(
        runs_key(&mut harness.app.runs, letter('-')),
        RunsOutcome::None
    ));
    assert!(matches!(
        runs_key(&mut harness.app.runs, letter('+')),
        RunsOutcome::Perform(RunsAction::Parallel { group, parallel: 2 }) if group == "default"
    ));
}

#[test]
fn the_filter_frames_and_keeps_letters_as_text() {
    let mut harness = runs_harness(120, 36, dashboard());
    open(&mut harness);
    harness.type_text("/example");
    let frame = harness.draw();
    assert!(frame.contains("/ example"), "{frame}");
    assert!(frame.contains("4 of 13"), "{frame}");
    assert!(!frame.contains("triage bug"), "{frame}");
    insta::assert_snapshot!("runs_filter_120x36", frame);

    harness.type_text("q?");
    assert_eq!(harness.app.layer(), Layer::Overlay(OverlayKind::Runs));
    assert!(harness.draw().contains("0 of 13"));
    harness.press(KeyCode::Backspace);
    harness.press(KeyCode::Backspace);
    harness.press(KeyCode::Enter);
    harness.press(KeyCode::Down);
    assert_eq!(harness.app.runs.highlighted(), Some(RunId(53)));
    assert!(harness.draw().contains("4 of 13"));

    harness.press(KeyCode::Esc);
    let frame = harness.draw();
    assert!(!frame.contains("of 13"), "{frame}");
    assert!(frame.contains("triage bug"), "{frame}");
    assert_eq!(harness.app.layer(), Layer::Overlay(OverlayKind::Runs));
}

#[test]
fn the_filter_matches_the_prompt_and_the_agent_in_any_case() {
    let mut harness = runs_harness(120, 36, dashboard());
    open(&mut harness);
    harness.type_text("/AUDITOR");
    assert_eq!(harness.app.runs.highlighted(), Some(RunId(57)));
    harness.press(KeyCode::Esc);

    let mut snapshot = dashboard();
    for run in snapshot.runs.iter_mut().filter(|run| run.id == RunId(54)) {
        run.label = None;
        run.prompt = Some("Summarize the week".to_string());
    }
    let mut harness = runs_harness(120, 36, snapshot);
    open(&mut harness);
    harness.type_text("/the week");
    assert_eq!(harness.app.runs.highlighted(), Some(RunId(54)));
}

#[test]
fn question_mark_opens_the_key_help_over_the_screen() {
    let mut harness = runs_harness(120, 36, dashboard());
    open(&mut harness);
    harness.press(KeyCode::Char('?'));
    assert_eq!(harness.app.layer(), Layer::Overlay(OverlayKind::Help));
    harness.press(KeyCode::Esc);
    assert_eq!(harness.app.layer(), Layer::Overlay(OverlayKind::Runs));
}

#[test]
fn the_key_help_lists_the_runs_screen_keys() {
    let rows: Vec<&str> = keys::KEY_HELP
        .iter()
        .filter(|row| row.context == keys::HelpContext::RunsScreen)
        .map(|row| row.keys)
        .collect();
    assert_eq!(keys::HelpContext::RunsScreen.title(), "Runs screen");
    for keys in [
        "Space", "n", "Ctrl+E", "x / d", "S / e", "+ / -", "c", "?", "Esc / q",
    ] {
        assert!(rows.contains(&keys), "{keys:?} in {rows:?}");
    }
    assert!(
        !rows
            .iter()
            .any(|keys| keys.split(" / ").any(|key| key == "Alt+Q")),
        "{rows:?}"
    );
}

#[test]
fn enter_opens_the_full_log_and_esc_comes_back_to_the_same_run() {
    let mut harness = logged_harness(120, 18);
    harness.press(KeyCode::Enter);
    let frame = harness.draw();
    assert!(frame.contains("gh pr diff 1690"), "{frame}");
    assert!(!frame.contains("GROUPS"), "{frame}");
    assert!(frame.contains("following"), "{frame}");
    harness.press(KeyCode::Up);
    assert!(!harness.app.runs.following());
    harness.press(KeyCode::Char('f'));
    assert!(harness.app.runs.following());
    harness.press(KeyCode::Esc);
    assert!(harness.draw().contains("GROUPS"));
    assert_eq!(harness.app.runs.highlighted(), Some(RunId(56)));
    assert_eq!(harness.app.layer(), Layer::Overlay(OverlayKind::Runs));

    harness.press(KeyCode::BackTab);
    harness.press(KeyCode::Enter);
    assert_eq!(harness.app.runs.focus(), Pane::Runs);
}

/// Details, from the menu or by `i`, leaves the full log for the details
/// pane instead of changing what the hidden pane will show.
#[test]
fn details_from_the_full_log_shows_the_details_pane() {
    let mut harness = logged_harness(120, 36);
    harness.press(KeyCode::Enter);
    harness.press(KeyCode::Char(' '));
    harness.press(KeyCode::Char('i'));
    let frame = harness.draw();
    assert!(frame.contains("GROUPS"), "{frame}");
    assert!(frame.contains("run 56 · details"), "{frame}");

    let mut harness = logged_harness(120, 36);
    harness.press(KeyCode::Enter);
    harness.press(KeyCode::Char('i'));
    let frame = harness.draw();
    assert!(frame.contains("GROUPS"), "{frame}");
    assert!(frame.contains("run 56 · details"), "{frame}");
}

#[test]
fn a_shows_every_finished_run() {
    let mut harness = runs_harness(120, 48, dashboard());
    open(&mut harness);
    assert!(!harness.draw().contains("older review 42"));
    harness.press(KeyCode::Char('a'));
    let frame = harness.draw();
    assert!(frame.contains("older review 42"), "{frame}");
    assert!(!frame.contains("older finished runs"), "{frame}");
    harness.press(KeyCode::Char('a'));
    assert!(!harness.draw().contains("older review 42"));
}

/// Twenty-one lines of a review's log, one coloured, as the feed hands them
/// over.
fn review_log() -> Vec<String> {
    let mut lines: Vec<String> = (0..18)
        .map(|step| {
            format!(
                "13:05:{:02} Call fs_grep \"ledger_id\" in migrations/ (pass {step})",
                40 + step
            )
        })
        .collect();
    lines.extend([
        "13:06:12 The migration adds a NOT NULL column without a default.".to_string(),
        "\x1b[33m13:06:20 tool warning: slack_ping: rate limited, retrying in 5s\x1b[0m"
            .to_string(),
        "13:06:24 Call execute_command gh pr diff 1690 -- migrations/".to_string(),
    ]);
    lines
}

fn log_tail(harness: &mut Harness, id: u64, lines: Vec<String>) {
    harness.app.handle_msg(UiMsg::Runs(RunsMsg::LogTail {
        id: RunId(id),
        lines,
    }));
}

/// The dashboard open on run 56 with its log in, drawn once so the scroll
/// keys know the pane's height.
fn logged_harness(width: u16, height: u16) -> Harness {
    let mut harness = runs_harness(width, height, dashboard());
    open(&mut harness);
    log_tail(&mut harness, 56, review_log());
    harness.draw();
    harness
}

#[test]
fn the_lower_pane_frames() {
    let mut harness = logged_harness(120, 36);
    insta::assert_snapshot!("runs_log_following_120x36", harness.draw());

    harness.press(KeyCode::PageUp);
    insta::assert_snapshot!("runs_log_scrolled_120x36", harness.draw());

    for _ in 0..8 {
        harness.press(KeyCode::Down);
    }
    assert_eq!(harness.app.runs.highlighted(), Some(RunId(49)));
    // The record's own creation time is fixed in UTC, so the details would
    // show it differently in each timezone.
    let mut snapshot = dashboard();
    for run in snapshot.runs.iter_mut().filter(|run| run.id == RunId(49)) {
        run.created_at = run.started_at.unwrap() - chrono::Duration::minutes(10);
    }
    harness
        .app
        .handle_msg(UiMsg::Runs(RunsMsg::Snapshot(snapshot)));
    log_tail(
        &mut harness,
        49,
        vec![
            "18:32:04 Call execute_command gh pr view 809 --json files".to_string(),
            "\x1b[31merror: gh: HTTP 502 while fetching pull request files\x1b[0m".to_string(),
        ],
    );
    harness.press(KeyCode::Char('i'));
    let details = harness.draw();
    assert!(
        details.contains("error: gh: HTTP 502 while fetching pull request files"),
        "{details}"
    );
    insta::assert_snapshot!("runs_details_120x36", details);

    let mut harness = logged_harness(80, 24);
    harness.press(KeyCode::Tab);
    insta::assert_snapshot!("runs_narrow_80x24", harness.draw());
}

#[test]
fn the_log_follows_by_default_and_scrolling_up_stops_it() {
    for (up, shown) in [
        (KeyEvent::from(KeyCode::PageUp), "lines 5-13 of 21"),
        (ctrl(KeyCode::Char('p')), "lines 12-20 of 21"),
    ] {
        let mut harness = logged_harness(120, 36);
        assert!(harness.app.runs.following());
        let frame = harness.draw();
        assert!(frame.contains("following"), "{frame}");
        assert!(frame.contains("gh pr diff 1690"), "{frame}");

        harness.press_event(up);
        assert!(!harness.app.runs.following(), "{up:?}");
        let frame = harness.draw();
        assert!(frame.contains(shown), "{frame}");
        assert!(frame.contains("f follows"), "{frame}");
    }
}

#[test]
fn f_and_end_follow_the_log_again() {
    for resume in [KeyCode::Char('f'), KeyCode::End] {
        let mut harness = logged_harness(120, 36);
        harness.press(KeyCode::PageUp);
        harness.press(KeyCode::PageUp);
        assert!(!harness.draw().contains("gh pr diff 1690"));

        harness.press(resume);
        assert!(harness.app.runs.following(), "{resume:?}");
        let frame = harness.draw();
        assert!(frame.contains("gh pr diff 1690"), "{frame}");
    }
}

/// Paging back down to the last line follows again, as `f` would.
#[test]
fn scrolling_down_to_the_end_follows_again() {
    let mut harness = logged_harness(120, 36);
    harness.press(KeyCode::PageUp);
    harness.press_event(ctrl(KeyCode::Char('n')));
    assert!(!harness.app.runs.following());
    harness.press(KeyCode::PageDown);
    assert!(harness.app.runs.following());
}

/// A log that fits the pane is already at its end, so scrolling up moves
/// nothing and the log keeps following as it grows past the pane.
#[test]
fn scrolling_up_a_short_log_keeps_following() {
    for up in [KeyEvent::from(KeyCode::PageUp), ctrl(KeyCode::Char('p'))] {
        let mut harness = runs_harness(120, 36, dashboard());
        open(&mut harness);
        log_tail(&mut harness, 56, review_log()[..2].to_vec());
        harness.draw();
        harness.press_event(up);
        assert!(harness.app.runs.following(), "{up:?}");

        log_tail(&mut harness, 56, review_log());
        let frame = harness.draw();
        assert!(frame.contains("gh pr diff 1690"), "{frame}");
    }
}

/// A narrow screen showing the runs tab has no log on screen to scroll, so
/// the scroll keys leave the log following until its tab is shown.
#[test]
fn a_hidden_log_ignores_the_scroll_keys() {
    for up in [KeyEvent::from(KeyCode::PageUp), ctrl(KeyCode::Char('p'))] {
        let mut harness = logged_harness(80, 24);
        assert_eq!(harness.app.runs.focus(), Pane::Runs);
        harness.press_event(up);
        assert!(harness.app.runs.following(), "{up:?}");

        harness.press(KeyCode::Tab);
        let frame = harness.draw();
        assert!(frame.contains("gh pr diff 1690"), "{frame}");
        harness.press_event(up);
        assert!(!harness.app.runs.following(), "{up:?}");
    }
}

#[test]
fn scrolling_the_log_leaves_the_highlight_and_focus_alone() {
    let mut harness = logged_harness(120, 36);
    for key in [
        KeyEvent::from(KeyCode::PageUp),
        ctrl(KeyCode::Char('p')),
        ctrl(KeyCode::Char('n')),
        KeyEvent::from(KeyCode::PageDown),
        KeyEvent::from(KeyCode::End),
    ] {
        harness.press_event(key);
        assert_eq!(harness.app.runs.highlighted(), Some(RunId(56)), "{key:?}");
        assert_eq!(harness.app.runs.focus(), Pane::Runs, "{key:?}");
    }

    harness.press(KeyCode::Tab);
    harness.press(KeyCode::Char('k'));
    assert_eq!(harness.app.runs.highlighted(), Some(RunId(56)));
    assert!(!harness.app.runs.following());
}

#[test]
fn a_new_highlight_follows_its_log() {
    let mut harness = logged_harness(120, 36);
    harness.press(KeyCode::PageUp);
    harness.press(KeyCode::Down);
    assert_eq!(harness.app.runs.highlighted(), Some(RunId(55)));
    assert!(harness.app.runs.following());
}

/// New lines keep a following log at its end; a scrolled one keeps
/// showing the lines it showed as older ones leave the tail.
#[test]
fn new_lines_move_only_a_following_log() {
    let mut harness = logged_harness(120, 36);
    let mut longer = review_log();
    longer.push("13:06:30 Call fs_read migrations/0042_add_ledger.sql".to_string());
    log_tail(&mut harness, 56, longer.clone());
    assert!(harness.draw().contains("0042_add_ledger"));

    harness.press(KeyCode::PageUp);
    let scrolled = harness.draw();
    assert!(scrolled.contains("(pass 5)"), "{scrolled}");
    longer.drain(..3);
    longer.push("13:06:31 the newest line".to_string());
    log_tail(&mut harness, 56, longer);
    let frame = harness.draw();
    assert!(frame.contains("(pass 5)"), "{frame}");
    assert!(!frame.contains("the newest line"), "{frame}");
}

#[test]
fn tab_cycles_the_three_panes() {
    let mut harness = logged_harness(120, 36);
    assert_eq!(harness.app.runs.focus(), Pane::Runs);
    for expected in [Pane::Lower, Pane::Groups, Pane::Runs] {
        harness.press(KeyCode::Tab);
        assert_eq!(harness.app.runs.focus(), expected);
    }
    for expected in [Pane::Groups, Pane::Lower, Pane::Runs] {
        harness.press(KeyCode::BackTab);
        assert_eq!(harness.app.runs.focus(), expected);
    }
}

/// A wide screen too short for the lower pane leaves it out of the Tab
/// cycle, so the focus never rests on a pane that is not drawn.
#[test]
fn tab_skips_a_lower_pane_with_no_room() {
    let mut harness = runs_harness(120, 18, dashboard());
    open(&mut harness);
    log_tail(&mut harness, 56, review_log());
    let frame = harness.draw();
    assert!(!frame.contains("gh pr diff 1690"), "{frame}");
    for expected in [Pane::Groups, Pane::Runs] {
        harness.press(KeyCode::Tab);
        assert_eq!(harness.app.runs.focus(), expected);
    }
    for expected in [Pane::Groups, Pane::Runs] {
        harness.press(KeyCode::BackTab);
        assert_eq!(harness.app.runs.focus(), expected);
    }
}

/// Bidi controls and invisible characters in a record's task, group and
/// agent reach neither the table nor the details.
#[test]
fn record_cells_draw_no_bidi_or_invisible_characters() {
    let mut harness = runs_harness(
        120,
        36,
        RunsSnapshot {
            groups: vec![group("ev\u{2066}il", GroupStatus::Running, 1)],
            runs: vec![started(
                run(
                    7,
                    "ev\u{2066}il",
                    RunStatus::Running,
                    "fix\u{202E}cod",
                    Some("sp\u{2028}y"),
                ),
                30,
            )],
        },
    );
    open(&mut harness);
    let dashboard = harness.draw();
    harness.press(KeyCode::Char('i'));
    let details = harness.draw();
    for frame in [dashboard, details] {
        assert!(frame.contains("fixcod"), "{frame}");
        assert!(frame.contains("evil"), "{frame}");
        assert!(frame.contains("spy"), "{frame}");
        for hidden in ['\u{202E}', '\u{2066}', '\u{2028}'] {
            assert!(!frame.contains(hidden), "{hidden:?} in\n{frame}");
        }
    }
}

/// A log line left coloured at its end colours only its own text, never
/// the pane's frame, the box's hints or the status line below.
#[test]
fn a_colour_left_on_stays_inside_its_log_line() {
    let mut harness = runs_harness(
        120,
        36,
        RunsSnapshot {
            groups: vec![group("default", GroupStatus::Running, 1)],
            runs: vec![started(
                run(7, "default", RunStatus::Running, "tint", None),
                30,
            )],
        },
    );
    open(&mut harness);
    log_tail(
        &mut harness,
        7,
        vec!["plain".to_string(), "\x1b[31mred".to_string()],
    );
    harness.render();
    let buffer = harness.terminal.backend().buffer();
    let red: Vec<&str> = buffer
        .content
        .iter()
        .filter(|cell| cell.fg == Color::Red)
        .map(|cell| cell.symbol())
        .collect();
    assert_eq!(red, ["r", "e", "d"]);
}

/// Whatever the feed sends, the pane keeps only SGR colours and drops
/// other escapes, bidi controls and invisible characters.
#[test]
fn log_lines_are_sanitized_on_arrival() {
    let mut harness = runs_harness(120, 36, dashboard());
    open(&mut harness);
    log_tail(
        &mut harness,
        56,
        vec!["a\u{202E}b\x1b]0;title\x07c\u{2066}\x1b[31md\x1b[2J\u{2028}e".to_string()],
    );
    assert_eq!(
        harness.app.runs.log_tail(),
        Some(&(RunId(56), vec!["abc\x1b[31mde".to_string()]))
    );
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
        record(3, "default", Running),
        record(4, "default", Paused),
        record(5, "default", Queued),
        record(6, "default", Queued),
        record(7, "default", Success),
    ]);
    assert!(active.contains("runs ⠋3 ⏸1 ◦2"), "{active}");
    assert!(footer(vec![record(1, "default", Paused)]).contains("runs ⏸1"));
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
    /// How long each action takes to report, as a slow daemon's would.
    perform_delay: Duration,
    /// Each action waits for a permit here before it reports.
    release: Option<Arc<Notify>>,
    /// The run each action reports it queued, as a submit does.
    queued: Option<RunId>,
    actions: parking_lot::Mutex<Vec<RunsAction>>,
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

    fn perform(&self, action: RunsAction) -> BoxFuture<anyhow::Result<ActionReport>> {
        self.performed.fetch_add(1, Ordering::SeqCst);
        self.actions.lock().push(action);
        let delay = self.perform_delay;
        let release = self.release.clone();
        let outcome = match self.queued {
            Some(id) => Outcome {
                id: Some(id),
                kind: OutcomeKind::Ok,
                message: format!("Run {id} queued"),
            },
            None => Outcome {
                id: None,
                kind: OutcomeKind::Ok,
                message: "listed the groups".to_string(),
            },
        };
        Box::pin(async move {
            tokio::time::sleep(delay).await;
            if let Some(release) = release {
                release.notified().await;
            }
            Ok(ActionReport {
                outcomes: vec![outcome],
                data: None,
            })
        })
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

/// A kill confirmed with `y` goes to the feed's own threads: while the
/// daemon is still on it, frames draw and keys act at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_action_never_holds_up_the_screen() {
    let delay = Duration::from_secs(2);
    let backend = Arc::new(FakeBackend {
        snapshot: dashboard(),
        perform_delay: delay,
        ..FakeBackend::default()
    });
    let mut harness = on_run_51(120, 36);
    let mut rx = with_feed(&mut harness, &backend);

    let acting = Instant::now();
    harness.press(KeyCode::Char('x'));
    harness.press(KeyCode::Char('y'));
    let deadline = Instant::now() + FEED_WAIT;
    while backend.performed.load(Ordering::SeqCst) == 0 {
        assert!(
            Instant::now() < deadline,
            "the kill never reached the daemon"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    for _ in 0..20 {
        harness.render();
        harness.press(KeyCode::Down);
        harness.press(KeyCode::Up);
    }
    harness.press(KeyCode::Char(' '));
    assert!(harness.draw().contains("Open the full log"));
    assert!(acting.elapsed() < delay, "{:?}", acting.elapsed());
    assert!(matches!(
        backend.actions.lock().as_slice(),
        [RunsAction::Kill { ids, group: None }] if ids == &[RunId(51)]
    ));

    let report = loop {
        if let RunsMsg::ActionDone(report) = next_runs_msg(&mut rx).await {
            break report;
        }
    };
    assert!(acting.elapsed() >= delay, "{:?}", acting.elapsed());
    assert_eq!(report.outcomes[0].message, "listed the groups");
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

const REVIEW_ARGS: &str = r#"--agent-variable pr https://github.com/acme/example-api/pull/1692 "Review this pull request""#;

/// The dashboard with the reviews group selected, for an app whose agent
/// is `pr-reviewer`.
fn on_reviews_with_agent(width: u16, height: u16) -> Harness {
    let footer = FooterInfo {
        who: Some("pr-reviewer".to_string()),
        model: "claude:claude-sonnet-5-5".to_string(),
        session: None,
    };
    let mut harness = Harness::new(width, height, plain_config(), footer);
    harness.app.agent = Some("pr-reviewer".to_string());
    harness.app.wall_origin = wall();
    harness
        .app
        .handle_msg(UiMsg::Runs(RunsMsg::Snapshot(dashboard())));
    open(&mut harness);
    harness.press(KeyCode::BackTab);
    harness.press(KeyCode::Down);
    harness.press(KeyCode::Down);
    harness
}

/// The new-run box open on the dashboard with nothing selected, for an
/// app with no agent: its text starts as `-m openai:test-model `.
fn new_run_box() -> Harness {
    let mut harness = runs_harness(120, 36, dashboard());
    open(&mut harness);
    harness.press(KeyCode::Char('n'));
    assert_eq!(
        harness.app.runs.new_run_text(),
        Some("-m openai:test-model ")
    );
    harness
}

#[test]
fn n_opens_the_new_run_box_prefilled_with_the_group_agent_and_model() {
    let mut harness = on_reviews_with_agent(120, 36);
    harness.press(KeyCode::Char('n'));
    assert_eq!(
        harness.app.runs.new_run_text(),
        Some("--group reviews -a pr-reviewer -m claude:claude-sonnet-5-5 ")
    );
    harness.type_text(REVIEW_ARGS);
    insta::assert_snapshot!("runs_new_run_120x36", harness.draw());
}

#[test]
fn esc_cancels_the_new_run_box_and_ctrl_c_closes_the_screen_under_it() {
    let mut harness = new_run_box();
    harness.press(KeyCode::Esc);
    assert_eq!(harness.app.runs.new_run_text(), None);
    assert_eq!(harness.app.layer(), Layer::Overlay(OverlayKind::Runs));

    harness.press(KeyCode::Char('n'));
    harness.type_text("q?");
    assert_eq!(
        harness.app.runs.new_run_text(),
        Some("-m openai:test-model q?")
    );
    harness.press_event(ctrl(KeyCode::Char('c')));
    assert_eq!(harness.app.layer(), Layer::Composer);
    open(&mut harness);
    assert_eq!(harness.app.runs.new_run_text(), None);
}

#[test]
fn a_pasted_or_edited_submit_line_loses_its_prefix() {
    let mut harness = new_run_box();
    harness.press(KeyCode::Home);
    harness
        .app
        .handle_input(TermInput::Paste(".runs submit -a x \"hi\" ".to_string()));
    assert_eq!(
        harness.app.runs.new_run_text(),
        Some("-a x \"hi\" -m openai:test-model ")
    );

    for (edited, kept) in [
        ("coyote --run --run-label y go\n", "--run-label y go"),
        ("coyote runs submit -a x \"p\"", "-a x \"p\""),
        ("  coyote runs submit\n--group g hi\n", "--group g hi"),
        ("coyote runs submitted", "coyote runs submitted"),
        (".runs submit\n-a x\nhi\n", "-a x hi"),
        ("coyote --run-label y go", "coyote --run-label y go"),
    ] {
        harness
            .app
            .handle_msg(UiMsg::Runs(RunsMsg::Edited(edited.to_string())));
        assert_eq!(harness.app.runs.new_run_text(), Some(kept), "{edited:?}");
    }
}

#[test]
fn ctrl_e_hands_the_box_text_to_the_editor() {
    let mut harness = new_run_box();
    assert_eq!(
        harness.press_event(ctrl(KeyCode::Char('e'))),
        Some(Command::EditNewRun("-m openai:test-model ".to_string()))
    );
    assert_eq!(
        harness.app.runs.new_run_text(),
        Some("-m openai:test-model ")
    );
}

#[test]
fn a_parse_error_shows_under_the_box_and_keeps_the_text() {
    let mut harness = new_run_box();
    harness.press(KeyCode::Enter);
    assert_eq!(
        harness.app.runs.new_run_error(),
        Some("--run requires a prompt argument; REPL mode is not supported")
    );
    assert_eq!(
        harness.app.runs.new_run_text(),
        Some("-m openai:test-model ")
    );

    harness.type_text("\"hi");
    harness.press(KeyCode::Enter);
    assert_eq!(
        harness.app.runs.new_run_error(),
        Some("missing closing quote")
    );

    for _ in 0..3 {
        harness.press(KeyCode::Backspace);
    }
    harness.press(KeyCode::Home);
    harness.type_text("--run-priority high ");
    harness.press(KeyCode::Enter);
    let error = harness.app.runs.new_run_error().unwrap().to_string();
    assert!(error.starts_with("error: invalid value 'high'"), "{error}");
    let frame = harness.draw();
    assert!(frame.contains("error: invalid value 'high'"), "{frame}");
    assert_eq!(
        harness.app.runs.new_run_text(),
        Some("--run-priority high -m openai:test-model ")
    );

    harness.app.handle_msg(UiMsg::Runs(RunsMsg::SubmitFailed(
        "no such group".to_string(),
    )));
    assert_eq!(harness.app.runs.new_run_error(), Some("no such group"));
    assert!(harness.draw().contains("no such group"));
}

#[test]
fn an_empty_box_asks_for_a_prompt() {
    let mut harness = new_run_box();
    clear_new_run_box(&mut harness);
    harness.press(KeyCode::Enter);
    assert_eq!(
        harness.app.runs.new_run_error(),
        Some("--run requires a prompt argument; REPL mode is not supported")
    );
}

/// Erases the `-m openai:test-model ` prefill `new_run_box` opens with.
fn clear_new_run_box(harness: &mut Harness) {
    for _ in 0.."-m openai:test-model ".len() {
        harness.press(KeyCode::Backspace);
    }
    assert_eq!(harness.app.runs.new_run_text(), Some(""));
}

#[test]
fn tab_completes_a_flag_in_the_new_run_box() {
    let mut harness = new_run_box();
    harness.type_text("--run-gr");
    harness.press(KeyCode::Tab);
    assert_eq!(
        harness.app.runs.new_run_text(),
        Some("-m openai:test-model --run-group ")
    );

    let mut harness = new_run_box();
    harness.press(KeyCode::Home);
    harness.type_text("--gr");
    harness.press(KeyCode::Tab);
    assert_eq!(
        harness.app.runs.new_run_text(),
        Some("--group -m openai:test-model ")
    );
}

/// Run 58 queued in the reviews group.
fn with_run_58(mut snapshot: RunsSnapshot) -> (RunsSnapshot, RunRecord) {
    let queued = run(
        58,
        "reviews",
        RunStatus::Queued,
        "example-api/pr:1692#review",
        Some("pr-reviewer"),
    );
    snapshot.runs.push(queued.clone());
    (snapshot, queued)
}

async fn next_submit_result(rx: &mut UnboundedReceiver<UiMsg>) -> RunsMsg {
    loop {
        let msg = next_runs_msg(rx).await;
        if matches!(msg, RunsMsg::Submitted(_) | RunsMsg::SubmitFailed(_)) {
            break msg;
        }
    }
}

/// Enter submits through the feed; the box closes, the new run takes the
/// highlight, and the RunQueued notice the feed would file for it, which
/// the test delivers itself, shows.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_submit_closes_the_box_and_highlights_the_new_run() {
    let backend = Arc::new(FakeBackend {
        snapshot: dashboard(),
        queued: Some(RunId(58)),
        ..FakeBackend::default()
    });
    let mut harness = on_reviews_with_agent(120, 36);
    let mut rx = with_feed(&mut harness, &backend);
    harness.press(KeyCode::Char('n'));
    harness.type_text(REVIEW_ARGS);
    harness.press(KeyCode::Enter);

    let result = next_submit_result(&mut rx).await;
    assert!(
        matches!(result, RunsMsg::Submitted(RunId(58))),
        "{result:?}"
    );
    assert!(matches!(
        backend.actions.lock().as_slice(),
        [RunsAction::Submit(request)] if request.group == "reviews"
            && request.agent.as_deref() == Some("pr-reviewer")
    ));
    harness.app.handle_msg(UiMsg::Runs(result));
    assert_eq!(harness.app.runs.new_run_text(), None);
    assert_eq!(harness.app.runs.highlighted(), Some(RunId(58)));

    let (snapshot, queued) = with_run_58(dashboard());
    harness
        .app
        .handle_msg(UiMsg::Runs(RunsMsg::Snapshot(snapshot)));
    harness.app.handle_msg(UiMsg::RunNotice {
        hook: HookEvent::RunQueued,
        run: Box::new(queued),
    });
    assert_eq!(harness.app.runs.highlighted(), Some(RunId(58)));
    insta::assert_snapshot!("runs_new_run_queued_120x36", harness.draw());
}

/// The request the feed hands the backend after `edit` changes the
/// new-run box opened by `new_run_box` and Enter submits it.
async fn queued_from_box(edit: impl FnOnce(&mut Harness)) -> SubmitRequest {
    let backend = Arc::new(FakeBackend {
        snapshot: dashboard(),
        queued: Some(RunId(58)),
        ..FakeBackend::default()
    });
    let mut harness = new_run_box();
    let mut rx = with_feed(&mut harness, &backend);
    edit(&mut harness);
    harness.press(KeyCode::Enter);
    assert_eq!(harness.app.runs.new_run_error(), None);

    let result = next_submit_result(&mut rx).await;
    assert!(
        matches!(result, RunsMsg::Submitted(RunId(58))),
        "{result:?}"
    );
    let mut actions = std::mem::take(&mut *backend.actions.lock());
    assert_eq!(actions.len(), 1, "expected one action");
    match actions.pop() {
        Some(RunsAction::Submit(request)) => *request,
        _ => panic!("expected a submit"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pasted_runs_submit_line_queues_its_invocation() {
    let request = queued_from_box(|harness| {
        clear_new_run_box(harness);
        harness.app.handle_input(TermInput::Paste(
            "coyote runs submit -a x \"p\"".to_string(),
        ));
        assert_eq!(harness.app.runs.new_run_text(), Some("-a x \"p\""));
    })
    .await;
    assert_eq!(request.prompt.as_deref(), Some("p"));
    assert_eq!(request.agent.as_deref(), Some("x"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_group_typed_before_the_invocation_queues_into_it() {
    let request = queued_from_box(|harness| {
        harness.press(KeyCode::Home);
        harness.type_text("--group reviews ");
        harness.press(KeyCode::End);
        harness.type_text("hi");
    })
    .await;
    assert_eq!(request.group, "reviews");
    assert_eq!(request.prompt.as_deref(), Some("hi"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn flat_run_flags_still_queue_from_the_box() {
    let grouped = queued_from_box(|harness| harness.type_text("--run-group reviews go")).await;
    assert_eq!(grouped.group, "reviews");
    assert_eq!(grouped.prompt.as_deref(), Some("go"));

    let labelled = queued_from_box(|harness| {
        harness.app.handle_input(TermInput::Paste(
            "coyote --run --run-label y go".to_string(),
        ));
        assert_eq!(
            harness.app.runs.new_run_text(),
            Some("-m openai:test-model --run-label y go")
        );
    })
    .await;
    assert_eq!(labelled.label.as_deref(), Some("y"));
    assert_eq!(labelled.prompt.as_deref(), Some("go"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_group_typed_after_the_invocation_is_prompt_text() {
    let request = queued_from_box(|harness| {
        clear_new_run_box(harness);
        harness.type_text("-m openai:test-model --group reviews hi");
    })
    .await;
    assert_eq!(request.group, "default");
    assert_eq!(request.prompt.as_deref(), Some("--group reviews hi"));
}

/// A snapshot read before the submit landed does not take the highlight
/// off the run just queued.
#[test]
fn a_snapshot_without_the_new_run_keeps_its_highlight() {
    let mut harness = runs_harness(120, 36, dashboard());
    open(&mut harness);
    harness
        .app
        .handle_msg(UiMsg::Runs(RunsMsg::Submitted(RunId(58))));
    harness
        .app
        .handle_msg(UiMsg::Runs(RunsMsg::Snapshot(dashboard())));
    assert_eq!(harness.app.runs.highlighted(), Some(RunId(58)));

    harness
        .app
        .handle_msg(UiMsg::Runs(RunsMsg::Snapshot(with_run_58(dashboard()).0)));
    harness.press(KeyCode::Down);
    harness
        .app
        .handle_msg(UiMsg::Runs(RunsMsg::Snapshot(dashboard())));
    assert_ne!(harness.app.runs.highlighted(), Some(RunId(58)));
}

/// While the daemon is still on a submit the screen draws and takes keys,
/// the box stays open and a second Enter submits nothing more.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_submit_never_holds_up_the_screen() {
    let release = Arc::new(Notify::new());
    let backend = Arc::new(FakeBackend {
        snapshot: dashboard(),
        queued: Some(RunId(58)),
        release: Some(Arc::clone(&release)),
        ..FakeBackend::default()
    });
    let mut harness = runs_harness(120, 36, dashboard());
    let mut rx = with_feed(&mut harness, &backend);
    open(&mut harness);
    harness.press(KeyCode::Char('n'));
    harness.type_text("hello");
    harness.press(KeyCode::Enter);
    let deadline = Instant::now() + FEED_WAIT;
    while backend.performed.load(Ordering::SeqCst) == 0 {
        assert!(
            Instant::now() < deadline,
            "the submit never reached the daemon"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    for _ in 0..20 {
        harness.render();
        harness.press(KeyCode::Left);
        harness.press(KeyCode::Right);
    }
    harness.press(KeyCode::Enter);
    harness.type_text("!");
    let frame = harness.draw();
    assert!(frame.contains("Queueing..."), "{frame}");
    assert_eq!(
        harness.app.runs.new_run_text(),
        Some("-m openai:test-model hello!")
    );

    release.notify_one();
    let result = next_submit_result(&mut rx).await;
    harness.app.handle_msg(UiMsg::Runs(result));
    assert_eq!(harness.app.runs.new_run_text(), None);
    assert_eq!(harness.app.runs.highlighted(), Some(RunId(58)));
    assert_eq!(backend.performed.load(Ordering::SeqCst), 1);
}
