//! Tests of the mesh area as a user meets it, written from the screen's
//! promises (its drawn layout and hint rows) and driven through the real
//! key path the way a user reaches the screen.

use super::super::PopupId;
use super::test_support::{open_on, state_of};
use super::view::{MeshView, RequestKind};
use super::{STATUS_HINT, fixtures};
use crate::config::{CommandPrefix, LivePrefix, live_prefix_override};
use crate::tui::Command;
use crate::tui::keys::{OverlayKind, PopupPane};
use crate::tui::tests::Harness;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serial_test::serial;

/// Words of the entries the screen does not offer.
const UNOFFERED: [&str; 6] = [
    "setup",
    "Setup",
    "public nodes",
    "Public nodes",
    "health check",
    "Health check",
];

fn key(harness: &mut Harness, code: KeyCode, modifiers: KeyModifiers) -> Option<Command> {
    let command = harness.app.handle_key(KeyEvent::new(code, modifiers));
    harness.draw();
    command
}

/// The frame's bottom border row: where the area's own hints sit.
fn hint_border(screen: &str) -> String {
    screen
        .lines()
        .find(|row| row.contains('└')) // debris-exempt: the border is drawn
        .unwrap_or_else(|| panic!("no bottom border:\n{screen}"))
        .to_string()
}

/// On the off page only `j` joins: `k`, a capital `J`, and both arrows
/// leave the page open and run nothing; `j` then leaves to `.mesh on`.
#[test]
fn on_the_off_page_only_a_bare_j_joins() {
    for (width, height) in [(120, 36), (80, 24)] {
        let mut harness = open_on(width, height, fixtures::off());
        for (code, modifiers) in [
            (KeyCode::Char('k'), KeyModifiers::NONE),
            (KeyCode::Char('J'), KeyModifiers::SHIFT),
            (KeyCode::Up, KeyModifiers::NONE),
            (KeyCode::Down, KeyModifiers::NONE),
            (KeyCode::Char('S'), KeyModifiers::SHIFT),
            (KeyCode::Char('p'), KeyModifiers::NONE),
            (KeyCode::Char('h'), KeyModifiers::NONE),
        ] {
            let command = key(&mut harness, code, modifiers);
            assert_eq!(command, None, "{width}x{height} {code:?}");
            assert_eq!(
                harness.app.top_popup(),
                Some(PopupId::Mesh),
                "{width}x{height} {code:?}"
            );
            assert_eq!(state_of(&mut harness).pane(), PopupPane::Page);
        }
        let join = key(&mut harness, KeyCode::Char('j'), KeyModifiers::NONE);
        assert_eq!(
            join,
            Some(Command::RunLine(".mesh on".to_string())),
            "{width}x{height}"
        );
        assert_eq!(harness.app.top_popup(), None, "{width}x{height}");
    }
}

/// The off page offers `j join` and `Esc close` and no other action, at
/// 120x36 and at 80x24, with the main status hint shown
/// in full below the area.
#[test]
#[serial]
fn the_off_page_names_only_join_and_close_at_both_sizes() {
    for (width, height) in [(120, 36), (80, 24)] {
        let mut harness = open_on(width, height, fixtures::off());
        let screen = harness.draw();
        let border = hint_border(&screen);
        assert!(border.contains("j join"), "{border}");
        assert!(border.contains("Esc close"), "{border}");
        assert!(screen.contains("You're not on the mesh"), "{screen}");
        assert!(screen.contains(".mesh on"), "{screen}");
        assert!(screen.contains(STATUS_HINT), "{screen}");
        for word in UNOFFERED {
            assert!(!screen.contains(word), "{word}:\n{screen}");
        }
        key(&mut harness, KeyCode::Char(' '), KeyModifiers::NONE);
        let screen = harness.draw();
        for word in UNOFFERED {
            assert!(!screen.contains(word), "after Space, {word}:\n{screen}");
        }
    }
}

/// The off page's join line is spelled in the prefix the user set, and
/// `j` still runs the line the dispatcher parses.
#[test]
#[serial]
fn the_off_page_spells_the_join_line_in_the_live_prefix() {
    let live = LivePrefix::default();
    live.store(CommandPrefix::Slash);
    let _prefix = live_prefix_override::install(live);
    let mut harness = open_on(120, 36, fixtures::off());
    let screen = harness.draw();
    assert!(screen.contains("same as /mesh on"), "{screen}");
    assert!(!screen.contains(".mesh on"), "{screen}");
    let join = key(&mut harness, KeyCode::Char('j'), KeyModifiers::NONE);
    assert_eq!(join, Some(Command::RunLine(".mesh on".to_string())));
}

/// `?` opens the key help over the off page, and `q` closes the area.
#[test]
fn the_shared_keys_work_on_the_off_page() {
    let mut harness = open_on(120, 36, fixtures::off());
    key(&mut harness, KeyCode::Char('?'), KeyModifiers::NONE);
    assert!(matches!(
        harness.app.overlay_kind(),
        Some(OverlayKind::Help)
    ));
    let mut harness = open_on(120, 36, fixtures::off());
    key(&mut harness, KeyCode::Char('q'), KeyModifiers::NONE);
    assert_eq!(harness.app.top_popup(), None);
}

/// On the mesh a bare `j` moves the highlight like Down and never joins.
#[test]
fn on_the_mesh_j_moves_and_never_joins() {
    let mut harness = open_on(120, 36, fixtures::view());
    let first = state_of(&mut harness).hub.get_mut().selected().cloned();
    let command = key(&mut harness, KeyCode::Char('j'), KeyModifiers::NONE);
    assert_eq!(command, None);
    assert_eq!(harness.app.top_popup(), Some(PopupId::Mesh));
    let moved = state_of(&mut harness).hub.get_mut().selected().cloned();
    assert_ne!(moved, first);
    key(&mut harness, KeyCode::Char('k'), KeyModifiers::NONE);
    assert_eq!(
        state_of(&mut harness).hub.get_mut().selected().cloned(),
        first
    );
}

/// The narrow screen keeps the main status hint in full.
#[test]
fn the_narrow_screen_shows_the_whole_status_hint() {
    let mut harness = open_on(80, 24, fixtures::view());
    let screen = harness.draw();
    assert!(screen.contains(STATUS_HINT), "{screen}");
}

const INJECTED: &str = "\u{1b}[2J\u{1b}]0;owned\u{7}x\u{9b}31m\u{8}\u{0}y";

/// Every peer-controlled string in `view` carries an escape sequence.
fn poisoned() -> MeshView {
    poisoned_with(fixtures::view(), INJECTED)
}

/// Every peer-controlled string in `view` with `injected` after it.
fn poisoned_with(mut view: MeshView, injected: &str) -> MeshView {
    let bad = |text: &mut String| *text = format!("{text}{injected}");
    for person in &mut view.people {
        bad(&mut person.name);
        for session in &mut person.sessions {
            bad(&mut session.name);
            if let Some(card) = &mut session.card {
                for text in [&mut card.objective, &mut card.about].into_iter().flatten() {
                    bad(text);
                }
                if let Some(repo) = &mut card.repo {
                    bad(&mut repo.name);
                }
                if let Some(goal) = card.todo.as_mut().and_then(|todo| todo.goal.as_mut()) {
                    bad(goal);
                }
            }
        }
    }
    for received in &mut view.received {
        bad(&mut received.text);
        if let Some(reply) = &mut received.envoy_reply {
            bad(reply);
        }
    }
    for request in &mut view.requests {
        match &mut request.kind {
            RequestKind::Question {
                text,
                envoy_question,
            } => {
                bad(text);
                bad(envoy_question);
            }
            RequestKind::Files { paths, reason } => {
                paths.iter_mut().for_each(bad);
                bad(reason);
            }
            RequestKind::Contact { intro } => {
                *intro = Some(format!("hello{injected}"));
            }
        }
    }
    for sent in &mut view.sent {
        bad(&mut sent.text);
        if let Some(answer) = &mut sent.answer {
            bad(answer);
        }
    }
    for review in &mut view.steering.settled {
        bad(&mut review.text);
        bad(&mut review.answer);
    }
    view
}

fn assert_clean(screen: &str, at: &str) {
    for ch in screen.chars() {
        let control = ch.is_control() && ch != '\n';
        assert!(!control, "{at}: {ch:?} reached the screen:\n{screen:?}");
    }
}

/// No escape or control character from a peer reaches the terminal, on
/// any tab, on any highlighted row, wide or narrow, list or detail.
#[test]
fn peer_text_never_puts_a_control_character_on_any_tab() {
    for (width, height) in [(120, 36), (80, 24)] {
        let mut harness = open_on(width, height, poisoned());
        for tab in 0..8 {
            for row in 0..30 {
                let screen = harness.draw();
                assert_clean(&screen, &format!("{width}x{height} tab {tab} row {row}"));
                if width < 100 {
                    key(&mut harness, KeyCode::Enter, KeyModifiers::NONE);
                    let screen = harness.draw();
                    assert_clean(&screen, &format!("{width} detail tab {tab} row {row}"));
                    key(&mut harness, KeyCode::Esc, KeyModifiers::NONE);
                    if harness.app.top_popup() != Some(PopupId::Mesh) {
                        harness = open_on(width, height, poisoned());
                    }
                }
                key(&mut harness, KeyCode::Down, KeyModifiers::NONE);
            }
            key(&mut harness, KeyCode::Tab, KeyModifiers::NONE);
        }
    }
}

/// Peer text over several lines, with an escape sequence, a bell, a tab
/// and format characters that would reorder or hide what follows them, the
/// Unicode line and paragraph separators and a lone tag character among them.
const INJECTED_LINES: &str = "\r\nfirst line\r\n\r\nsecond\u{1b}[31m paragraph\r- item\u{7}\n\
                              \t\u{202e}desrever\u{2066}x\u{2069}\u{200b}\u{200d}\u{feff}\
                              \u{2028}after\u{2029}\u{00ad}\u{034f}\u{180e}\u{2061}\u{2064}\
                              \u{206a}\u{206f}\u{fff9}\u{fffb}\u{e0041}tagged\u{061c}\u{200e}\
                              \u{200f}\u{2060}";

fn assert_plain(screen: &str, at: &str) {
    assert_clean(screen, at);
    let hidden = screen.chars().find(|ch| {
        matches!(
            ch,
            '\u{00ad}'
                | '\u{034f}'
                | '\u{061c}'
                | '\u{180e}'
                | '\u{200b}'
                | '\u{200d}'..='\u{200f}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2060}'..='\u{2064}'
                | '\u{2066}'..='\u{206f}'
                | '\u{feff}'
                | '\u{fff9}'..='\u{fffb}'
                | '\u{e0000}'..='\u{e007f}'
        )
    });
    assert_eq!(hidden, None, "{at}: reached the screen:\n{screen:?}");
}

/// Peer text over several lines reaches no tab, the Steers view included,
/// with a control or format character in it, list or reading pane.
#[test]
fn multi_line_peer_text_never_puts_a_control_or_format_character_on_any_tab() {
    for view in [fixtures::view(), fixtures::steer_view()] {
        let view = poisoned_with(view, INJECTED_LINES);
        for (width, height) in [(120, 36), (80, 24)] {
            for (start, tabs) in [(None, 8), (Some('3'), 1)] {
                let open = || {
                    let mut harness = open_on(width, height, view.clone());
                    if let Some(chord) = start {
                        key(&mut harness, KeyCode::Char(chord), KeyModifiers::NONE);
                    }
                    harness
                };
                let mut harness = open();
                for tab in 0..tabs {
                    for row in 0..30 {
                        let at = format!("{width}x{height} {start:?} tab {tab} row {row}");
                        assert_plain(&harness.draw(), &at);
                        if width < 100 {
                            key(&mut harness, KeyCode::Enter, KeyModifiers::NONE);
                            assert_plain(&harness.draw(), &format!("{at} detail"));
                            key(&mut harness, KeyCode::Esc, KeyModifiers::NONE);
                            if harness.app.top_popup() != Some(PopupId::Mesh) {
                                harness = open();
                            }
                        }
                        key(&mut harness, KeyCode::Down, KeyModifiers::NONE);
                    }
                    key(&mut harness, KeyCode::Tab, KeyModifiers::NONE);
                }
            }
        }
    }
}

/// The rows inside the answer dialog's border, whatever is drawn beside it
/// left out.
fn answer_dialog_rows(screen: &str) -> Vec<String> {
    let [top_left, top_right, bottom_left] = ['┌', '┐', '└']; // debris-exempt: the border is drawn
    let rows: Vec<Vec<char>> = screen.lines().map(|row| row.chars().collect()).collect();
    let top = rows
        .iter()
        .position(|row| String::from_iter(row).contains("Answer ephemeris (Maki)"))
        .unwrap_or_else(|| panic!("no answer dialog:\n{screen}"));
    let left = rows[top].iter().position(|&c| c == top_left).unwrap();
    let right = rows[top].iter().rposition(|&c| c == top_right).unwrap();
    rows[top + 1..]
        .iter()
        .take_while(|row| row.get(left) != Some(&bottom_left))
        .map(|row| String::from_iter(&row[left + 1..right]))
        .collect()
}

/// Peer text over several lines, quoted in the answer dialog and paged
/// through to its last row, reaches the screen without a control or format
/// character and keeps its blank line.
#[test]
fn a_multi_line_question_in_the_answer_dialog_reaches_the_screen_plain() {
    use super::test_support::{press, select};
    let bar = '▌'; // debris-exempt: the quote bar is drawn
    let view = fixtures::view_with(|view| {
        for request in &mut view.requests {
            if let RequestKind::Question { text, .. } = &mut request.kind {
                let numbered: Vec<String> = (1..=60).map(|n| format!("Line {n:02}")).collect();
                *text = format!("{INJECTED_LINES}\n{}", numbered.join("\n"));
            }
        }
    });
    for (width, height) in [(80, 24), (120, 36)] {
        let mut harness = open_on(width, height, view.clone());
        select(state_of(&mut harness), &open_steer());
        press(&mut harness, KeyCode::Enter);
        press(&mut harness, KeyCode::Char('a'));
        let mut after_first = false;
        let mut before_second = false;
        let mut last_reached = false;
        let mut paged = false;
        let mut drawn = Vec::new();
        for page in 0..60 {
            let screen = harness.draw();
            assert_plain(&screen, &format!("{width}x{height} page {page}"));
            let rows = answer_dialog_rows(&screen);
            drawn.push(screen);
            let quote: Vec<&str> = rows
                .iter()
                .filter_map(|row| row.split_once(bar))
                .map(|(_, text)| text.trim())
                .collect();
            for pair in quote.windows(2) {
                after_first |= pair[0] == "first line" && pair[1].is_empty();
                before_second |= pair[0].is_empty() && pair[1].starts_with("second");
            }
            last_reached |= quote.contains(&"Line 60");
            if !rows.iter().any(|row| row.contains("PgDn for more")) {
                break;
            }
            paged = true;
            press(&mut harness, KeyCode::PageDown);
        }
        assert!(paged, "{width}x{height}: the question never paged");
        let drawn = drawn.join("\n");
        let blank_kept = after_first && before_second;
        assert!(
            blank_kept,
            "{width}x{height}: the blank line was lost\n{drawn}"
        );
        assert!(last_reached, "{width}x{height}: no last line\n{drawn}");
    }
}

/// Checks the quote rows of the answer dialog on a question of 60 numbered
/// lines against the status row under them, with every option in view, and
/// returns the number of the first line in view.
fn assert_quote_valid(screen: &str, at: &str) -> usize {
    let bar = '▌'; // debris-exempt: the quote bar is drawn
    let rows = answer_dialog_rows(screen);
    let quote: Vec<&str> = rows
        .iter()
        .filter_map(|row| row.split_once(bar))
        .map(|(_, text)| text.trim())
        .collect();
    let status = rows
        .iter()
        .map(|row| row.trim())
        .find(|row| row.starts_with("Lines ") && row.ends_with(" for more"))
        .unwrap_or_else(|| panic!("{at}: no status row:\n{screen}"));
    let (span, keys) = status["Lines ".len()..].split_once(", ").unwrap();
    let (first, last) = span
        .split_once(" of 60")
        .unwrap()
        .0
        .split_once('-')
        .unwrap();
    let [first, last]: [usize; 2] = [first.parse().unwrap(), last.parse().unwrap()];
    assert!(first >= 1 && last <= 60, "{at}: {status}\n{screen}");
    let expected: Vec<String> = (first..=last).map(|n| format!("Line {n:02}")).collect();
    assert_eq!(quote, expected, "{at}: {status}\n{screen}");
    assert_eq!(keys.contains("PgUp"), first > 1, "{at}: {status}");
    assert_eq!(keys.contains("PgDn"), last < 60, "{at}: {status}");
    let drawn = rows.join("\n");
    for option in [
        "1  Answer",
        "2  Answer and attach a file",
        "3  Dismiss",
        "4  Dismiss silently",
    ] {
        assert!(drawn.contains(option), "{at}: {option}\n{screen}");
    }
    first
}

/// A quote paged down and then drawn on a larger and again a smaller
/// screen still shows rows of the question that match its status row.
#[test]
fn a_paged_question_stays_valid_when_the_screen_is_resized() {
    use super::test_support::{press, select};
    let view = fixtures::view_with(|view| {
        for request in &mut view.requests {
            if let RequestKind::Question { text, .. } = &mut request.kind {
                let numbered: Vec<String> = (1..=60).map(|n| format!("Line {n:02}")).collect();
                *text = numbered.join("\n");
            }
        }
    });
    let mut harness = open_on(80, 24, view);
    select(state_of(&mut harness), &open_steer());
    press(&mut harness, KeyCode::Enter);
    press(&mut harness, KeyCode::Char('a'));
    press(&mut harness, KeyCode::PageDown);
    press(&mut harness, KeyCode::PageDown);
    let first = assert_quote_valid(&harness.draw(), "80x24 paged");
    assert!(first > 1, "the question never paged");
    for (width, height) in [(160, 48), (80, 24)] {
        // A resize only schedules a frame, so the same app drawn on a
        // terminal of the new size is what the user sees after one.
        let mut resized = Harness::with_control(width, height);
        std::mem::swap(&mut resized.app, &mut harness.app);
        harness = resized;
        assert_quote_valid(&harness.draw(), &format!("{width}x{height} resized"));
    }
}

/// The open steer in the steering fixture: Maki's "Rebase parser-fix" question.
fn open_steer() -> super::RowKey {
    super::RowKey::Request(super::view::RequestKey::Inbound(
        super::view::MessageId::new("q3"),
    ))
}

fn steered(progress: super::view::SteerProgress) -> MeshView {
    let mut view = fixtures::steer_view();
    for request in &mut view.requests {
        if request.key == super::view::RequestKey::Inbound(super::view::MessageId::new("q3")) {
            request.steer = Some(progress);
        }
    }
    view
}

/// The tree pane of a 120-column screen: the columns left of the divider.
fn tree_rows(screen: &str) -> Vec<String> {
    screen
        .lines()
        .map(|row| row.chars().take(58).collect::<String>())
        .collect()
}

/// Every progress the pending list gives an open steer reads the same on
/// its Received row (accent, never orange, never "needs you") and heads
/// the reading pane, at the mockup size and at 80x24.
#[test]
fn an_open_steer_says_how_far_it_got_whatever_the_progress() {
    use super::test_support::{press, select};
    use super::view::SteerProgress;
    use crate::tui::tests::grid::{dark_truecolor_theme, token_grid};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    for (progress, words, title) in [
        (SteerProgress::NoTurnYet, "no turn yet", "? No turn yet"),
        (
            SteerProgress::Handed,
            "handed to your model",
            "? Handed to your model",
        ),
        (SteerProgress::TurnBegun, "turn begun", "? Turn begun"),
    ] {
        let mut harness = open_on(120, 36, steered(progress));
        select(state_of(&mut harness), &open_steer());
        let screen = harness.draw();
        let tree = tree_rows(&screen);
        let y = tree
            .iter()
            .position(|row| row.contains("Rebase parser-fix"))
            .unwrap_or_else(|| panic!("{words}: no steer row\n{screen}"));
        assert!(tree[y].contains(words), "{words}\n{screen}");
        assert!(!tree[y].contains("needs you"), "{words}\n{screen}");
        assert!(screen.contains(title), "{title}\n{screen}");
        assert!(screen.contains("Steering"), "{words}\n{screen}");
        assert!(!screen.contains("Envoy needs you"), "{words}\n{screen}");

        let theme = dark_truecolor_theme();
        harness.app.set_no_color(false);
        harness.app.set_theme(dark_truecolor_theme());
        let mut terminal = Terminal::new(TestBackend::new(120, 36)).unwrap();
        terminal.draw(|frame| harness.app.render(frame)).unwrap();
        let grid = token_grid(terminal.backend().buffer(), &theme);
        let tokens: Vec<char> = grid.lines().nth(y).unwrap().chars().collect();
        let chars: Vec<char> = screen.lines().nth(y).unwrap().chars().collect();
        let at = (0..chars.len())
            .find(|&x| chars[x..].iter().collect::<String>().starts_with(words))
            .unwrap();
        let tag: String = tokens[at..at + words.chars().count()]
            .iter()
            .filter(|c| **c != ' ')
            .collect();
        assert!(
            tag.chars().all(|c| c == 'a'),
            "{words}: tag tokens {tag:?}\n{grid}"
        );

        let mut narrow = open_on(80, 24, steered(progress));
        select(state_of(&mut narrow), &open_steer());
        let list = narrow.draw();
        let row = list
            .lines()
            .find(|row| row.contains("Rebase parser-fix"))
            .unwrap_or_else(|| panic!("{words}: no steer row at 80x24\n{list}"));
        assert!(row.contains(words), "{words}\n{list}");
        press(&mut narrow, KeyCode::Enter);
        let pane = narrow.draw();
        assert!(pane.contains(title), "{title} at 80x24\n{pane}");
        assert!(pane.contains("a answer"), "{pane}");
        assert!(pane.contains("x dismiss"), "{pane}");
    }
}

/// Received lists only open steers; v and 3 reach Steers, which lists
/// every settled one, newest first, tagged in the log's words.
#[test]
fn settled_steers_live_only_under_steers_newest_first() {
    use super::Tab;
    use super::test_support::press;
    let view = fixtures::steer_view();
    let settled: Vec<String> = view
        .steering
        .settled
        .iter()
        .map(|review| review.text.clone())
        .collect();
    assert!(settled.len() >= 2);
    let mut harness = open_on(120, 36, view.clone());
    let received = tree_rows(&harness.draw()).join("\n");
    for text in &settled {
        let head: String = text.chars().take(12).collect();
        assert!(!received.contains(&head), "{head} on Received\n{received}");
    }
    for chord in ['v', 'v'] {
        press(&mut harness, KeyCode::Char(chord));
    }
    assert_eq!(state_of(&mut harness).tab, Tab::Steers);
    let by_v = harness.draw();
    press(&mut harness, KeyCode::Char('1'));
    assert_eq!(state_of(&mut harness).tab, Tab::Inbox);
    press(&mut harness, KeyCode::Char('3'));
    assert_eq!(state_of(&mut harness).tab, Tab::Steers);
    let screen = harness.draw();
    assert_eq!(by_v, screen);
    let tree = tree_rows(&screen).join("\n");
    let mut newest: Vec<_> = view.steering.settled.clone();
    newest.sort_by_key(|review| std::cmp::Reverse(review.settled_at));
    let places: Vec<usize> = newest
        .iter()
        .map(|review| {
            let head: String = review.text.chars().take(12).collect();
            tree.find(&head)
                .unwrap_or_else(|| panic!("{head} not under Steers\n{tree}"))
        })
        .collect();
    assert!(places.windows(2).all(|w| w[0] < w[1]), "{tree}");
    assert!(tree.contains("answered by your model"), "{tree}");
    assert!(tree.contains("answered by you"), "{tree}");
    assert!(
        !tree.contains("Rebase parser-fix"),
        "open steer under Steers\n{tree}"
    );
}

/// A settled steer cannot be answered or cleared: a and x on Steers open
/// nothing and the log keeps every row.
#[test]
fn a_and_x_on_a_settled_steer_change_nothing() {
    use super::Tab;
    use super::test_support::press;
    let mut harness = open_on(120, 36, fixtures::steer_view());
    press(&mut harness, KeyCode::Char('3'));
    press(&mut harness, KeyCode::Down);
    let before = harness.draw();
    for chord in ['a', 'x'] {
        press(&mut harness, KeyCode::Char(chord));
        let screen = harness.draw();
        let state = state_of(&mut harness);
        assert_eq!(state.tab, Tab::Steers, "{chord}");
        assert!(state.modal.is_none(), "{chord} opened a dialog\n{screen}");
        assert_eq!(harness.app.top_popup(), Some(PopupId::Mesh), "{chord}");
        assert_eq!(tree_rows(&screen), tree_rows(&before), "{chord}\n{screen}");
    }
}
