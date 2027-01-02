//! The Steers view: the steers settled in the last seven days, as
//! `.mesh steering log` lists them.

use super::super::MOVE;
use super::super::actions::Target;
use super::super::glyphs;
use super::super::tree::{Item, RowKey, Tone, printable};
use super::super::view::{
    AnsweredBy, Disposition, MeshView, MessageKind, REVIEW_KEPT_FOR, SteerReview, settled_words,
};
use super::inbox::{SEPARATOR, Sender, ago, barred, capitalized, envoy_said};
use super::sent::clock;
use super::{Rows, TabSpec};
use crate::tui::popups::kit::detail::{DetailPane, Section};
use crate::tui::popups::kit::frame::HintLadder;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use std::cmp::Reverse;
use std::time::SystemTime;

pub(super) static SPEC: TabSpec = TabSpec {
    rows: Rows::ByPerson {
        items,
        only_with_items: true,
    },
    hints: HINTS,
    detail,
    empty: "No steers settled in the last seven days.",
    ..TabSpec::EMPTY
};

const HINTS: HintLadder = &[
    &[
        "Tab next tab",
        MOVE,
        "Enter read",
        "v/1-3 views",
        "? keys",
        "Esc close",
    ],
    &["Tab next tab", "Enter read", "Esc close"],
];
const FOOTER: &[&str] = &["d details", "Esc back"];
const UNFOCUSED_FOOTER: &[&str] = &["Enter focus to scroll"];

/// The settled steers newest first, each keyed by its place in the view's.
fn items(view: &MeshView) -> Vec<Item> {
    let mut settled: Vec<(usize, &SteerReview)> =
        view.steering.settled.iter().enumerate().collect();
    settled.sort_by_key(|(_, review)| Reverse(review.settled_at));
    settled
        .into_iter()
        .map(|(at, review)| Item {
            key: RowKey::Steer(at),
            session: review.from.clone(),
            at: review.settled_at,
            new: false,
            glyph: glyphs::received(MessageKind::Question),
            text: printable(&review.text),
            tone: Tone::Text,
            tag: Some(tag(review)),
            column: None,
            model_unread: false,
        })
        .collect()
}

/// Who closed the steer, in the colour of their voice in the pane; the
/// user's own closings stay quiet.
fn tag(review: &SteerReview) -> (&'static str, Tone) {
    let tone = match review.answered_by {
        AnsweredBy::Model => Tone::Delegated,
        AnsweredBy::Envoy => Tone::Envoy,
        AnsweredBy::Owner => Tone::Faded,
    };
    (settled_words(review.disposition, review.answered_by), tone)
}

/// When the log lets the steer go; `None` past what the clock can hold.
fn kept_until(review: &SteerReview) -> Option<SystemTime> {
    review.settled_at.checked_add(REVIEW_KEPT_FOR)
}

fn detail(target: &Target<'_>, tone: &dyn Fn(Tone) -> Style) -> Option<DetailPane> {
    let Some(RowKey::Steer(at)) = target.key else {
        return None;
    };
    let review = target.view.steering.settled.get(*at)?;
    Some(steer_pane(target.view, review, target.now, tone))
}

fn steer_pane(
    view: &MeshView,
    review: &SteerReview,
    now: SystemTime,
    tone: &dyn Fn(Tone) -> Style,
) -> DetailPane {
    let sender = Sender::of(view, &review.from);
    let mut kept = Section::new("");
    if let Some(until) = kept_until(review).and_then(clock) {
        kept = kept.field_line(
            "Kept until",
            Line::from(vec![
                Span::styled(until, tone(Tone::Name)),
                Span::styled(
                    format!("{SEPARATOR}settled + seven days"),
                    tone(Tone::Faded),
                ),
            ]),
        );
    }
    let mut said = sender.said("asked:", &review.text, tone);
    if !review.answer.is_empty() {
        said = answer_said(said, review, tone);
    }
    let words = settled_words(review.disposition, review.answered_by);
    DetailPane::new(format!(
        "{} {}",
        glyphs::received(MessageKind::Question),
        capitalized(words)
    ))
    .ruled()
    .title_style(tone(Tone::Kind).add_modifier(Modifier::BOLD))
    .status(Span::styled(ago(review.settled_at, now), tone(Tone::Faded)))
    .footer(FOOTER)
    .footer_until_focused(UNFOCUSED_FOOTER)
    .section(sender.from(tone))
    .section(kept)
    .section(sender.details())
    .section(said)
}

/// What closed the steer said, a blank line under the question: the
/// user's model in the accent, their envoy in its own voice, the user plain.
fn answer_said(said: Section, review: &SteerReview, tone: &dyn Fn(Tone) -> Style) -> Section {
    let verb = match review.disposition {
        Disposition::Answered => "answered:",
        Disposition::Declined => "declined:",
        Disposition::Dismissed => "dismissed:",
    };
    let (speaker, voice) = match review.answered_by {
        AnsweredBy::Envoy => {
            return envoy_said(said, &format!("Your envoy {verb}"), &review.answer, tone);
        }
        AnsweredBy::Model => ("Your model", tone(Tone::Kind).add_modifier(Modifier::BOLD)),
        AnsweredBy::Owner => ("You", tone(Tone::Text)),
    };
    barred(
        said.line(Line::default()),
        voice,
        vec![Span::styled(format!("{speaker} {verb}"), voice)],
        &review.answer,
        voice.remove_modifier(Modifier::BOLD),
    )
}

#[cfg(test)]
mod tests {
    use super::super::super::test_support::{open_on, press, select, state_of};
    use super::super::super::tests::hint_keys;
    use super::super::super::{Tab, fixtures, tone_style, tree};
    use super::super::inbox::BAR;
    use super::*;
    use crate::tui::keys::{OverlayKind, PopupPane};
    use crate::tui::popups::kit::detail::DetailView;
    use crate::tui::tests::Harness;
    use crate::tui::tests::grid::{dark_truecolor_theme, token_grid};
    use crate::tui::theme::Theme;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::widgets::Widget;
    use std::collections::HashSet;
    use std::time::Duration;

    const INJECTED: &str = "\u{1b}[2J\u{1b}]0;owned\u{7}x\u{9b}31m\u{8}\u{0}y";

    /// "Pin the CI image?", which the user's model answered.
    fn pinned() -> RowKey {
        RowKey::Steer(1)
    }

    /// "Skip the flaky test?", which the user answered.
    fn skipped() -> RowKey {
        RowKey::Steer(0)
    }

    fn steers_on(width: u16, height: u16, view: MeshView, key: &RowKey) -> Harness {
        let mut harness = open_on(width, height, view);
        press(&mut harness, KeyCode::Char('3'));
        harness.draw();
        assert_eq!(state_of(&mut harness).tab, Tab::Steers);
        select(state_of(&mut harness), key);
        harness.draw();
        harness
    }

    /// The whole terminal as a grid of colour tokens, drawn in the theme
    /// whose tokens are all told apart.
    fn token_screen(harness: &mut Harness, width: u16, height: u16) -> String {
        let theme = dark_truecolor_theme();
        harness.app.set_no_color(false);
        harness.app.set_theme(dark_truecolor_theme());
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| harness.app.render(frame)).unwrap();
        token_grid(terminal.backend().buffer(), &theme)
    }

    #[test]
    fn the_steers_snapshots() {
        for (width, height) in [(120, 36), (160, 48)] {
            let mut harness = steers_on(width, height, fixtures::steer_view(), &pinned());
            insta::assert_snapshot!(format!("steers_{width}x{height}"), harness.draw());
            if width == 120 {
                insta::assert_snapshot!(
                    "steers_tokens_120x36",
                    token_screen(&mut harness, 120, 36)
                );
            }
        }

        let mut harness = steers_on(80, 24, fixtures::steer_view(), &pinned());
        press(&mut harness, KeyCode::Enter);
        let screen = harness.draw();
        for essential in [
            "? Answered by your model",
            "Kept until",
            "d details",
            "Esc back",
        ] {
            assert!(screen.contains(essential), "{essential}: {screen}");
        }
        insta::assert_snapshot!("steers_80x24", screen);
    }

    #[test]
    fn the_settled_steer_highlighted_in_the_list_at_80x24() {
        let mut harness = steers_on(80, 24, fixtures::steer_view(), &pinned());
        let screen = harness.draw();
        for essential in ["Pin the CI image?", "answered by your model", "v/1-3"] {
            assert!(screen.contains(essential), "{essential}: {screen}");
        }
        insta::assert_snapshot!("steers_list_80x24", screen);
    }

    fn review(disposition: Disposition, answered_by: AnsweredBy) -> SteerReview {
        SteerReview {
            disposition,
            answered_by,
            ..fixtures::steer_view().steering.settled[1].clone()
        }
    }

    #[test]
    fn the_list_runs_newest_first_whatever_order_the_view_holds() {
        let view = fixtures::steer_view();
        let settled = &view.steering.settled;
        assert!(
            settled[0].settled_at < settled[1].settled_at,
            "the fixture holds the older first"
        );
        let keys: Vec<RowKey> = items(&view).into_iter().map(|item| item.key).collect();
        assert_eq!(keys, [pinned(), skipped()]);

        let tree = tree::build(&view, &SPEC, fixtures::now());
        let shown: Vec<RowKey> = tree
            .visible(&HashSet::new())
            .map(|row| row.key.clone())
            .filter(|key| matches!(key, RowKey::Steer(_)))
            .collect();
        assert_eq!(shown, [pinned(), skipped()]);
    }

    #[test]
    fn each_tag_says_how_the_steer_was_settled_and_by_whom() {
        let cases = [
            (Disposition::Answered, AnsweredBy::Owner, "answered by you"),
            (
                Disposition::Answered,
                AnsweredBy::Model,
                "answered by your model",
            ),
            (
                Disposition::Answered,
                AnsweredBy::Envoy,
                "answered by your envoy",
            ),
            (Disposition::Declined, AnsweredBy::Owner, "declined by you"),
            (
                Disposition::Declined,
                AnsweredBy::Model,
                "declined by your model",
            ),
            (
                Disposition::Declined,
                AnsweredBy::Envoy,
                "declined by your envoy",
            ),
            (
                Disposition::Dismissed,
                AnsweredBy::Owner,
                "dismissed by you",
            ),
            (
                Disposition::Dismissed,
                AnsweredBy::Model,
                "dismissed by your model",
            ),
            (
                Disposition::Dismissed,
                AnsweredBy::Envoy,
                "dismissed by your envoy",
            ),
        ];
        for (disposition, by, words) in cases {
            let tone = match by {
                AnsweredBy::Model => Tone::Delegated,
                AnsweredBy::Envoy => Tone::Envoy,
                AnsweredBy::Owner => Tone::Faded,
            };
            assert_eq!(tag(&review(disposition, by)), (words, tone));
        }
    }

    fn pane_of(view: &MeshView, key: &RowKey) -> DetailPane {
        let theme = Theme::fallback(false);
        let target = Target {
            key: Some(key),
            view,
            now: fixtures::now(),
        };
        detail(&target, &|tone| tone_style(tone, &theme)).expect("the row has a pane")
    }

    /// The pane drawn as wide as beside the list on a 120-column screen.
    fn drawn(view: &MeshView, key: &RowKey) -> Buffer {
        let area = Rect::new(0, 0, 58, 30);
        let mut buf = Buffer::empty(area);
        DetailView {
            pane: &mut pane_of(view, key),
            actions: None,
            theme: &Theme::fallback(false),
        }
        .render(area, &mut buf);
        buf
    }

    fn rows(buf: &Buffer) -> Vec<String> {
        (0..buf.area.height)
            .map(|y| {
                let row: String = (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect();
                row.trim().to_string()
            })
            .collect()
    }

    /// The colour of the bar on the first row whose words start with `lead`.
    fn bar_colour(buf: &Buffer, lead: &str) -> ratatui::style::Color {
        let bar = BAR.trim_end();
        let y = rows(buf)
            .iter()
            .position(|row| row.starts_with(&format!("{bar} {lead}")))
            .unwrap_or_else(|| panic!("no said row starts with {lead}: {:#?}", rows(buf)));
        let y = u16::try_from(y).unwrap();
        let x = (0..buf.area.width)
            .find(|&x| buf[(x, y)].symbol() == bar)
            .unwrap();
        buf[(x, y)].fg
    }

    #[test]
    fn the_model_answers_under_the_accent_bar_and_the_envoy_under_its_own() {
        let theme = Theme::fallback(false);
        let colour = |tone| tone_style(tone, &theme).fg.unwrap();
        let model = drawn(&fixtures::steer_view(), &pinned());
        assert_eq!(
            bar_colour(&model, "Your model answered:"),
            colour(Tone::Kind)
        );
        assert_ne!(bar_colour(&model, "Maki (ephemeris)"), colour(Tone::Kind));

        let mut view = fixtures::steer_view();
        view.steering.settled[1].answered_by = AnsweredBy::Envoy;
        let envoy = drawn(&view, &pinned());
        assert_eq!(
            bar_colour(&envoy, "Your envoy answered:"),
            colour(Tone::Envoy)
        );

        let owner = rows(&drawn(&fixtures::steer_view(), &skipped()));
        assert!(
            owner.iter().any(|row| row.contains("You answered:")),
            "{owner:#?}"
        );
    }

    #[test]
    fn the_title_is_accent_bold() {
        let theme = Theme::fallback(false);
        let buf = drawn(&fixtures::steer_view(), &pinned());
        let title = buf
            .content()
            .iter()
            .find(|cell| cell.symbol() == "A")
            .unwrap();
        assert_eq!(Some(title.fg), tone_style(Tone::Kind, &theme).fg);
        assert!(title.modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn a_long_question_and_answer_wrap_in_the_pane_with_every_word_kept() {
        let words = |lead: &str| -> String {
            (1..=30)
                .map(|n| format!("{lead}{n}"))
                .collect::<Vec<_>>()
                .join(" ")
        };
        let (question, answer) = (words("ask"), words("reply"));
        let mut view = fixtures::steer_view();
        view.steering.settled[1].text = question.clone();
        view.steering.settled[1].answer = answer.clone();
        let bar = BAR.trim_end();
        let said: Vec<String> = rows(&drawn(&view, &pinned()))
            .into_iter()
            .filter(|row| row.starts_with(bar))
            .map(|row| row.trim_start_matches(bar).trim().to_string())
            .collect();
        assert!(said.len() > 6, "{said:#?}");
        assert_eq!(
            said.join(" "),
            format!("Maki (ephemeris) asked: {question} Your model answered: {answer}"),
        );
    }

    #[test]
    fn a_steer_settled_with_nothing_said_shows_only_the_question() {
        let mut view = fixtures::steer_view();
        view.steering.settled[1].disposition = Disposition::Dismissed;
        view.steering.settled[1].answered_by = AnsweredBy::Owner;
        view.steering.settled[1].answer.clear();
        let rows = rows(&drawn(&view, &pinned()));
        assert!(rows[0].starts_with("? Dismissed by you"), "{rows:#?}");
        let said: Vec<&String> = rows
            .iter()
            .filter(|row| row.starts_with(BAR.trim_end()))
            .collect();
        assert!(said[0].contains("Maki (ephemeris) asked:"), "{said:#?}");
        assert!(
            !said.iter().any(|row| row.contains("dismissed:")),
            "{said:#?}"
        );
    }

    #[test]
    fn kept_until_is_a_week_after_the_steer_was_settled() {
        let view = fixtures::steer_view();
        let review = &view.steering.settled[1];
        assert_eq!(
            kept_until(review),
            Some(review.settled_at + Duration::from_secs(604_800))
        );
        let rows = rows(&drawn(&view, &pinned()));
        let kept = rows
            .iter()
            .find(|row| row.starts_with("Kept until"))
            .unwrap_or_else(|| panic!("{rows:#?}"));
        assert_eq!(
            kept,
            &format!("Kept until Mon 16:05 UTC{SEPARATOR}settled + seven days")
        );
    }

    #[test]
    fn a_peers_words_never_reach_the_row_or_pane_unescaped() {
        let mut view = fixtures::steer_view();
        for review in &mut view.steering.settled {
            review.text.push_str(INJECTED);
            review.answer.push_str(INJECTED);
        }
        for item in items(&view) {
            assert!(!item.text.chars().any(char::is_control), "{:?}", item.text);
        }
        for key in [pinned(), skipped()] {
            let mut pane = pane_of(&view, &key);
            assert!(pane.toggle(), "{key:?}: the details open");
            let area = Rect::new(0, 0, 58, 30);
            let mut buf = Buffer::empty(area);
            DetailView {
                pane: &mut pane,
                actions: None,
                theme: &Theme::fallback(false),
            }
            .render(area, &mut buf);
            for cell in buf.content() {
                assert!(
                    !cell.symbol().chars().any(char::is_control),
                    "{key:?}: {:#?}",
                    rows(&buf)
                );
            }
        }
    }

    #[test]
    fn a_steers_question_and_answer_keep_their_lines_in_the_pane_and_one_row_in_the_list() {
        const LINES: &str = "first line\n\nsecond paragraph\n- item";
        let mut view = fixtures::steer_view();
        for review in &mut view.steering.settled {
            review.text = LINES.to_string();
            review.answer = LINES.to_string();
        }
        for item in items(&view) {
            assert_eq!(item.text, "first line  second paragraph - item");
        }
        let lines: Vec<String> = ["first line", "", "second paragraph", "- item"]
            .iter()
            .map(|line| format!("{BAR}{line}").trim_end().to_string())
            .collect();
        for key in [pinned(), skipped()] {
            let rows = rows(&drawn(&view, &key));
            let found = (0..rows.len())
                .filter(|&at| rows[at..].starts_with(&lines))
                .count();
            assert_eq!(found, 2, "{key:?}: {rows:#?}");
        }
    }

    /// Each key the Steers hints name, pressed on a settled steer.
    #[test]
    fn every_key_the_steers_hints_name_does_what_it_says() {
        let leaf = pinned();
        for key in hint_keys(SPEC.hints) {
            let mut harness = steers_on(120, 36, fixtures::steer_view(), &leaf);
            let send = |harness: &mut Harness, code: KeyCode| {
                harness
                    .app
                    .handle_key(KeyEvent::new(code, KeyModifiers::NONE));
                harness.draw();
            };
            match key {
                "Tab" => {
                    send(&mut harness, KeyCode::Tab);
                    assert_eq!(state_of(&mut harness).tab, Tab::Requests);
                }
                "Enter" => {
                    send(&mut harness, KeyCode::Enter);
                    assert_eq!(state_of(&mut harness).pane(), PopupPane::Detail);
                }
                "v/1-3" => {
                    send(&mut harness, KeyCode::Char('v'));
                    assert_eq!(state_of(&mut harness).tab, Tab::Inbox);
                    for (digit, tab) in [('2', Tab::Sent), ('3', Tab::Steers), ('1', Tab::Inbox)] {
                        send(&mut harness, KeyCode::Char(digit));
                        assert_eq!(state_of(&mut harness).tab, tab, "{digit}");
                    }
                }
                "?" => {
                    send(&mut harness, KeyCode::Char('?'));
                    assert!(matches!(
                        harness.app.overlay_kind(),
                        Some(OverlayKind::Help)
                    ));
                }
                "Esc" => {
                    send(&mut harness, KeyCode::Esc);
                    assert_eq!(harness.app.top_popup(), None);
                }
                _ if MOVE.starts_with(key) => {
                    send(&mut harness, KeyCode::Down);
                    assert_eq!(
                        state_of(&mut harness).hub.get_mut().selected(),
                        Some(&skipped())
                    );
                }
                key => panic!("no test presses {key}"),
            }
        }
    }

    /// Each key the reading pane's footer names, pressed once the pane has
    /// the keys.
    #[test]
    fn every_key_the_pane_footer_names_does_what_it_says() {
        for entry in FOOTER {
            let key = entry.split(' ').next().unwrap();
            let mut harness = steers_on(120, 36, fixtures::steer_view(), &pinned());
            press(&mut harness, KeyCode::Enter);
            let screen = harness.draw();
            assert!(screen.contains(entry), "{screen}");
            match key {
                "d" => {
                    press(&mut harness, KeyCode::Char('d'));
                    let screen = harness.draw();
                    assert!(screen.contains("▾ Details"), "{screen}"); // debris-exempt: the open mark is drawn
                }
                "Esc" => {
                    press(&mut harness, KeyCode::Esc);
                    harness.draw();
                    assert_eq!(state_of(&mut harness).pane(), PopupPane::List);
                }
                key => panic!("no test presses {key}"),
            }
        }
    }

    #[test]
    fn with_nothing_settled_the_list_says_so() {
        let mut harness = open_on(120, 36, fixtures::view());
        press(&mut harness, KeyCode::Char('3'));
        let screen = harness.draw();
        assert!(screen.contains(SPEC.empty), "{screen}");
    }
}
