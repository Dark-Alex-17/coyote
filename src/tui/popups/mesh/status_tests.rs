//! The status line: where an action's result shows, what clears it, the
//! dialog its whole text opens in, and the placeholder an empty list shows
//! in its place.

use super::super::kit::detail::BannerKind;
use super::super::{PopupKey, PopupOutcome, RunResult};
use super::status::MORE_HINT;
use super::test_support::{CX, loaded, select};
use super::view::MessageId;
use super::{MeshView, RowKey, State, Tab, fixtures, tabs};
use crate::tui::keys::PopupPane;
use crate::tui::theme::Theme;
use ratatui::Terminal;
use ratatui::backend::TestBackend;

const SIZES: [(u16, u16); 2] = [(120, 36), (80, 24)];
const SENTINEL: &str = "sentinel result zq";
const BOTTOM_LEFT: &str = "└"; // debris-exempt: the drawn corner is looked for
const TABS: [Tab; 9] = [
    Tab::Inbox,
    Tab::Sent,
    Tab::Requests,
    Tab::Contacts,
    Tab::Files,
    Tab::Downloaded,
    Tab::Shares,
    Tab::Me,
    Tab::Steers,
];

/// `state` drawn alone at `width` by `height`, row by row.
fn screen(state: &State, width: u16, height: u16) -> Vec<String> {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal
        .draw(|frame| state.render(frame, frame.area(), &Theme::fallback(true)))
        .unwrap();
    let buf = terminal.backend().buffer();
    (0..height)
        .map(|y| (0..width).map(|x| buf[(x, y)].symbol()).collect())
        .collect()
}

/// The row of the frame's bottom border, which carries the hints.
fn hint_row(rows: &[String]) -> usize {
    rows.iter()
        .rposition(|row| row.contains(BOTTOM_LEFT))
        .expect("the frame has a bottom border")
}

fn rows_with(rows: &[String], text: &str) -> Vec<usize> {
    (0..rows.len())
        .filter(|&y| rows[y].contains(text))
        .collect()
}

fn ran(output: &str) -> RunResult {
    RunResult {
        output: output.to_string(),
        error: None,
        cancelled: false,
    }
}

fn on_tab(view: MeshView, tab: Tab) -> State {
    let mut state = loaded(view);
    state.show_tab(tab, &CX);
    state
}

#[test]
fn a_result_shows_on_the_row_above_the_hint_row_alone() {
    for (width, height) in SIZES {
        for pane_open in [false, true] {
            let what = format!("{width}x{height}, pane open {pane_open}");
            let mut state = loaded(fixtures::view());
            select(&mut state, &RowKey::Received(MessageId::new("m-ci")));
            if pane_open {
                state.on_key(PopupKey::Enter, &CX);
                assert!(state.hub.get_mut().detail_open(), "{what}");
            }
            let before = screen(&state, width, height);
            assert!(rows_with(&before, SENTINEL).is_empty(), "{what}");
            state.on_result(ran(SENTINEL));
            let rows = screen(&state, width, height);
            let status_row = hint_row(&rows) - 1;
            assert_eq!(rows_with(&rows, SENTINEL), [status_row], "{what}");
            assert!(
                rows[status_row].contains(BannerKind::Ok.glyph()),
                "{what}: {}",
                rows[status_row]
            );
            assert!(!rows[status_row].contains(MORE_HINT), "{what}");
        }
    }
}

#[test]
fn a_tab_a_view_a_filter_or_esc_clears_the_result() {
    let cases: [(Tab, PopupKey); 7] = [
        (Tab::Inbox, PopupKey::Tab),
        (Tab::Inbox, PopupKey::Act('v')),
        (Tab::Inbox, PopupKey::Act('2')),
        (Tab::Requests, PopupKey::Act('v')),
        (Tab::Requests, PopupKey::Act('3')),
        (Tab::Requests, PopupKey::Tab),
        (Tab::Contacts, PopupKey::Esc),
    ];
    for (tab, key) in cases {
        let what = format!("{tab:?} {key:?}");
        let mut state = on_tab(fixtures::view(), tab);
        state.on_result(ran(SENTINEL));
        assert_eq!(rows_with(&screen(&state, 120, 36), SENTINEL).len(), 1);
        state.on_key(key, &CX);
        assert!(state.banner.is_none(), "{what}");
        assert!(
            rows_with(&screen(&state, 120, 36), SENTINEL).is_empty(),
            "{what}"
        );
    }
}

#[test]
fn esc_clears_the_result_before_it_closes_the_area() {
    let mut state = loaded(fixtures::view());
    state.on_result(ran(SENTINEL));
    assert!(matches!(
        state.on_key(PopupKey::Esc, &CX),
        PopupOutcome::None
    ));
    assert!(state.banner.is_none());
    assert!(matches!(
        state.on_key(PopupKey::Esc, &CX),
        PopupOutcome::Close
    ));
}

/// Opens the menu and highlights the action under `key`.
fn highlight(state: &mut State, key: &str) {
    state.on_key(PopupKey::Space, &CX);
    for _ in 0..state.action_specs().len() {
        if state
            .actions
            .highlighted()
            .is_some_and(|action| action.key == key)
        {
            return;
        }
        state.on_key(PopupKey::Down, &CX);
    }
    panic!("the menu offers no {key}");
}

type Act = fn(&mut State) -> PopupOutcome;

#[test]
fn the_next_action_clears_the_result() {
    let cases: [(&str, Act, bool); 4] = [
        (
            "a key action",
            |state| state.on_key(PopupKey::Act('s'), &CX),
            false,
        ),
        (
            "a menu choice",
            |state| {
                highlight(state, "s");
                state.on_key(PopupKey::Enter, &CX)
            },
            false,
        ),
        (
            "a dialog",
            |state| state.on_key(PopupKey::Act('n'), &CX),
            true,
        ),
        (
            "Enter on a row",
            |state| state.on_key(PopupKey::Enter, &CX),
            false,
        ),
    ];
    for (what, act, opens) in cases {
        let mut state = loaded(fixtures::view());
        select(&mut state, &RowKey::Received(MessageId::new("m-ci")));
        state.on_result(ran(SENTINEL));
        assert_eq!(rows_with(&screen(&state, 120, 36), SENTINEL).len(), 1);
        let outcome = act(&mut state);
        if opens {
            assert!(matches!(outcome, PopupOutcome::None), "{what}");
            assert!(state.modal.is_some(), "{what}");
        } else {
            assert!(matches!(outcome, PopupOutcome::Run(_)), "{what}");
        }
        assert!(state.banner.is_none(), "{what}");
        assert!(
            rows_with(&screen(&state, 120, 36), SENTINEL).is_empty(),
            "{what}"
        );
    }
}

#[test]
fn the_off_page_shows_the_result_and_esc_clears_it_before_closing() {
    for (width, height) in SIZES {
        let what = format!("{width}x{height}");
        let mut state = loaded(fixtures::off());
        state.on_result(RunResult {
            output: String::new(),
            error: Some(SENTINEL.to_string()),
            cancelled: false,
        });
        let rows = screen(&state, width, height);
        let status_row = hint_row(&rows) - 1;
        assert_eq!(rows_with(&rows, SENTINEL), [status_row], "{what}");
        assert!(
            rows[status_row].contains(BannerKind::Error.glyph()),
            "{what}"
        );

        state.on_key(PopupKey::Act('+'), &CX);
        assert_eq!(state.pane(), PopupPane::Dialog, "{what}");
        state.on_key(PopupKey::Esc, &CX);
        assert_eq!(state.pane(), PopupPane::Page, "{what}");
        assert!(state.banner.is_some(), "{what}: the line stays");

        assert!(
            matches!(state.on_key(PopupKey::Esc, &CX), PopupOutcome::None),
            "{what}"
        );
        assert!(state.banner.is_none(), "{what}");
        assert!(
            rows_with(&screen(&state, width, height), SENTINEL).is_empty(),
            "{what}"
        );
        assert!(
            matches!(state.on_key(PopupKey::Esc, &CX), PopupOutcome::Close),
            "{what}"
        );
    }
}

#[test]
fn a_new_result_replaces_the_shown_one() {
    let mut state = loaded(fixtures::view());
    state.on_result(ran("first sentinel zq"));
    state.on_result(RunResult {
        output: String::new(),
        error: Some("second sentinel zq".to_string()),
        cancelled: false,
    });
    let rows = screen(&state, 120, 36);
    assert!(rows_with(&rows, "first sentinel zq").is_empty());
    let status_row = hint_row(&rows) - 1;
    assert_eq!(rows_with(&rows, "second sentinel zq"), [status_row]);
    assert!(rows[status_row].contains(BannerKind::Error.glyph()));
}

#[test]
fn a_longer_result_shows_its_first_line_and_opens_whole_on_the_more_key() {
    let paragraphs = ["first line zq", "second line zq", "third line zq"];
    for (width, height) in SIZES {
        let what = format!("{width}x{height}");
        let mut state = loaded(fixtures::view());
        state.on_result(ran(&paragraphs.join("\n")));
        let rows = screen(&state, width, height);
        let status_row = hint_row(&rows) - 1;
        assert_eq!(rows_with(&rows, paragraphs[0]), [status_row], "{what}");
        assert!(rows[status_row].contains(MORE_HINT), "{what}");
        for paragraph in &paragraphs[1..] {
            assert!(rows_with(&rows, paragraph).is_empty(), "{what}");
        }

        state.on_key(PopupKey::Space, &CX);
        assert!(state.menu_open(), "{what}");
        state.on_key(PopupKey::Act('+'), &CX);
        assert!(!state.menu, "{what}: the menu gives way to the dialog");
        assert_eq!(state.pane(), PopupPane::Dialog, "{what}");
        let rows = screen(&state, width, height);
        for paragraph in paragraphs {
            assert!(
                rows.iter()
                    .enumerate()
                    .any(|(y, row)| y != status_row && row.contains(paragraph)),
                "{what}: {paragraph} is not in the dialog"
            );
        }
        state.on_key(PopupKey::Act('v'), &CX);
        assert_eq!(state.tab, Tab::Inbox, "{what}: the dialog takes the keys");

        state.on_key(PopupKey::Esc, &CX);
        assert_eq!(state.pane(), PopupPane::List, "{what}");
        assert!(state.banner.is_some(), "{what}: the line stays");
        let rows = screen(&state, width, height);
        assert_eq!(rows_with(&rows, paragraphs[1]), Vec::<usize>::new());
        assert_eq!(rows_with(&rows, paragraphs[0]), [status_row], "{what}");
    }
}

#[test]
fn a_wide_single_line_result_shows_the_more_hint() {
    let mut state = loaded(fixtures::view());
    state.on_result(ran(&"wide zq ".repeat(30)));
    let rows = screen(&state, 80, 24);
    assert!(rows[hint_row(&rows) - 1].contains(MORE_HINT));
}

fn empty_view() -> MeshView {
    fixtures::view_with(|view| {
        view.people.clear();
        view.received.clear();
        view.requests.clear();
        view.sent.clear();
        view.downloaded.clear();
        view.me.this = None;
    })
}

fn assert_no_result_mark(state: &State, rows: &[String], what: &str) {
    assert!(state.banner.is_none(), "{what}");
    for kind in [BannerKind::Ok, BannerKind::Warn, BannerKind::Error] {
        assert!(
            rows_with(rows, kind.glyph()).is_empty(),
            "{what}: a {kind:?} mark is drawn"
        );
    }
}

#[test]
fn each_empty_list_shows_its_placeholder_and_no_result() {
    let empty_tabs = [
        Tab::Inbox,
        Tab::Sent,
        Tab::Requests,
        Tab::Contacts,
        Tab::Files,
        Tab::Downloaded,
    ];
    for tab in empty_tabs {
        let state = on_tab(empty_view(), tab);
        assert_eq!(state.tree.visible(&state.folds).count(), 0, "{tab:?}");
        let rows = screen(&state, 120, 36);
        assert_eq!(rows_with(&rows, tabs::spec(tab).empty).len(), 1, "{tab:?}");
        assert_no_result_mark(&state, &rows, &format!("{tab:?}"));
    }

    let placeholder = tabs::spec(Tab::Requests).empty;
    let mut state = on_tab(empty_view(), Tab::Requests);
    for (at, filter) in tabs::spec(Tab::Requests).filters.iter().enumerate() {
        state.show_filter(at, &CX);
        let rows = screen(&state, 120, 36);
        assert_eq!(rows_with(&rows, placeholder).len(), 1, "{}", filter.label);
        assert_no_result_mark(&state, &rows, filter.label);
    }
}

#[test]
fn a_list_with_rows_shows_no_placeholder() {
    for tab in TABS {
        let state = on_tab(fixtures::view_with(fixtures::with_downloads), tab);
        if state.tree.visible(&state.folds).count() == 0 {
            continue;
        }
        let rows = screen(&state, 120, 36);
        assert!(rows_with(&rows, state.spec().empty).is_empty(), "{tab:?}");
    }
}

#[test]
fn space_over_no_actions_leaves_the_menu_shut() {
    let mut state = on_tab(fixtures::view(), Tab::Files);
    assert!(state.actions.is_empty());
    state.on_key(PopupKey::Space, &CX);
    assert!(!state.menu);
}

#[test]
fn no_action_table_takes_the_more_key() {
    for tab in TABS {
        for action in (tabs::spec(tab).actions)() {
            assert_ne!(action.key, "+", "{tab:?}");
        }
    }
}
