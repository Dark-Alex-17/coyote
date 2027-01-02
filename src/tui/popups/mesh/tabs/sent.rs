//! The Sent tab: the messages the user sent and what became of each.

use super::super::MOVE;
use super::super::actions::{ActionSpec, Target};
use super::super::glyphs;
use super::super::tree::{Item, RowKey, Tone, printable};
use super::super::view::{
    MeshView, Presence, Sent, SentBy, SentKind, SentState, Session, SessionId,
};
use super::inbox::{SEPARATOR, Sender, ago, barred, note};
use super::{Rows, TabSpec};
use crate::repl::mesh::{
    ANSWER_PROMPT, Consent, CoreCx, CoreOutcome, Verb, answer_core, asked_text, follow_up_route,
    sync_core,
};
use crate::tui::popups::kit::detail::{DetailPane, Section};
use crate::tui::popups::kit::frame::HintLadder;
use anyhow::Result;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use std::time::{SystemTime, UNIX_EPOCH};

pub(super) static SPEC: TabSpec = TabSpec {
    actions,
    rows: Rows::ByPerson {
        items,
        only_with_items: true,
    },
    hints: HINTS,
    detail,
    empty: "Nothing sent yet.",
    ..TabSpec::EMPTY
};

const HINTS: HintLadder = &[
    &[
        "Tab next tab",
        MOVE,
        "Enter read",
        "v/1-3 views",
        "f follow up",
        "s sync",
        "Space actions",
        "? keys",
        "Esc close",
    ],
    &["Tab next tab", "Enter read", "Space actions", "Esc close"],
];
/// The ellipsis marks the key that asks for more: the follow-up's text.
const FOOTER: &[&str] = &["f follow up…", "s sync now", "d details", "Esc back"]; // debris-exempt: the ellipsis is drawn
const UNFOCUSED_FOOTER: &[&str] = &["Enter focus to scroll"];
const DETAILS: &str = "Details (d shows addresses)";
/// The body rows a pane needs before it shows the facts under To; a
/// shorter one leaves them out so the said text starts on screen.
const FACTS_ROWS: usize = 10;
const SYNC: &str = ".mesh messaging sync";
const FOLLOW_UP: &str = ".mesh messaging follow-up";
const NOT_SENT: &str = "highlight a sent message";

static ACTIONS: &[ActionSpec] = &[
    ActionSpec {
        verb: Some(Verb::MessagingFollowUp),
        key: "f",
        label: "follow up",
        applies: |target, _| highlighted(target).map(|_| ()),
        command: |target| {
            highlighted(target)
                .ok()
                .map(|sent| format!("{FOLLOW_UP} {}", printable(sent.id.as_str())))
        },
        opens: None,
        job: |target| {
            let id = highlighted(target).ok()?.id.as_str().to_string();
            Some(Box::new(move |cx| {
                Box::pin(async move { follow_up(&cx, &id).await })
            }))
        },
        danger: false,
        core_confirms: false,
        call: |_| None,
    },
    ActionSpec {
        verb: Some(Verb::MessagingSync),
        key: "s",
        label: "sync",
        applies: |_, _| Ok(()),
        command: |_| Some(SYNC.to_string()),
        opens: None,
        job: |_| {
            Some(Box::new(|cx| {
                Box::pin(async move { sync_core(&cx, Consent::Yes).await })
            }))
        },
        danger: false,
        core_confirms: false,
        call: |_| None,
    },
];

pub(crate) fn actions() -> &'static [ActionSpec] {
    ACTIONS
}

/// Follows up on the sent message `id` as `.mesh messaging follow-up` does:
/// expired questions swept first, then the text asked for and sent.
async fn follow_up(cx: &CoreCx<'_>, id: &str) -> Result<CoreOutcome> {
    let now = SystemTime::now();
    cx.app.mesh.sweep_expired_pending(now);
    let (answering, who) = follow_up_route(cx.app, id, now)?;
    match asked_text(cx, ANSWER_PROMPT)? {
        Some(text) => answer_core(cx, id, answering, &who, &text, None, Consent::Yes).await,
        None => Ok(CoreOutcome::empty()),
    }
}

fn highlighted<'a>(target: &Target<'a>) -> Result<&'a Sent, &'static str> {
    let Some(RowKey::Sent(id)) = target.key else {
        return Err(NOT_SENT);
    };
    target
        .view
        .sent
        .iter()
        .find(|sent| sent.id == *id)
        .ok_or(NOT_SENT)
}

/// Where a sent message stands. Held is read off the recipient rather than
/// stored: an open message to a session that said goodbye waits in the
/// mailbox until that session comes back.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Fate<'a> {
    Open,
    Held(&'a Session),
    Escalated,
    Answered,
}

fn fate<'a>(view: &'a MeshView, sent: &Sent) -> Fate<'a> {
    match sent.state {
        SentState::Open => match recipient(view, &sent.to) {
            Some(session) if session.presence == Presence::Left => Fate::Held(session),
            _ => Fate::Open,
        },
        SentState::Escalated => Fate::Escalated,
        SentState::Answered => Fate::Answered,
    }
}

fn recipient<'a>(view: &'a MeshView, id: &SessionId) -> Option<&'a Session> {
    view.people
        .iter()
        .flat_map(|person| &person.sessions)
        .find(|session| session.id == *id)
}

fn tag(fate: Fate<'_>, by: SentBy) -> (&'static str, Tone) {
    match (fate, by) {
        (Fate::Open, SentBy::Model) => ("open  by assistant", Tone::Faded),
        (Fate::Open, SentBy::Human) => ("open  by you", Tone::Faded),
        (Fate::Held(_), SentBy::Model) => ("held  by assistant", Tone::Attention),
        (Fate::Held(_), SentBy::Human) => ("held  by you", Tone::Attention),
        (Fate::Escalated, SentBy::Model) => ("asked their human  by assistant", Tone::Faded),
        (Fate::Escalated, SentBy::Human) => ("asked their human  by you", Tone::Faded),
        (Fate::Answered, SentBy::Model) => ("answered  by assistant", Tone::Envoy),
        (Fate::Answered, SentBy::Human) => ("answered  by you", Tone::Envoy),
    }
}

fn items(view: &MeshView) -> Vec<Item> {
    view.sent
        .iter()
        .map(|sent| Item {
            key: RowKey::Sent(sent.id.clone()),
            session: sent.to.clone(),
            at: sent.at,
            new: false,
            glyph: glyphs::sent(sent.kind),
            text: printable(&sent.text),
            tone: Tone::Text,
            tag: Some(tag(fate(view, sent), sent.sent_by)),
            column: None,
            model_unread: false,
        })
        .collect()
}

/// A sent message: to whom, who sent it, where it stands, what it said and
/// any answer.
fn detail(target: &Target<'_>, tone: &dyn Fn(Tone) -> Style) -> Option<DetailPane> {
    let sent = highlighted(target).ok()?;
    Some(sent_pane(target.view, sent, target.now, tone))
}

fn sent_pane(
    view: &MeshView,
    sent: &Sent,
    now: SystemTime,
    tone: &dyn Fn(Tone) -> Style,
) -> DetailPane {
    let to = Sender::of(view, &sent.to);
    let fate = fate(view, sent);
    let (noun, verb, nothing_yet) = match sent.kind {
        SentKind::Question => ("question", "asked:", "No answer yet."),
        SentKind::Message => ("message", "wrote:", "No reply yet."),
    };
    let (by, sender) = match sent.sent_by {
        SentBy::Model => ("your assistant", "Your assistant"),
        SentBy::Human => ("you", "You"),
    };
    let mine = tone(Tone::Kind);
    let mut facts = Section::new("")
        .needs_rows(FACTS_ROWS)
        .field_styled("Sent by", by, mine.add_modifier(Modifier::BOLD))
        .field_line("Status", status(fate, now, tone));
    if let Some(clock) = sent.gives_up_at.and_then(clock) {
        facts = facts.field_line(
            "Gives up",
            Line::from(vec![
                Span::styled(clock, tone(Tone::Name)),
                Span::styled(format!("{SEPARATOR}if nobody answers"), tone(Tone::Faded)),
            ]),
        );
    }
    let mut details = Section::collapsible(DETAILS).field("Session", printable(sent.to.as_str()));
    if let Some(user) = to.user_id {
        details = details.field("User ID", printable(user));
    }
    let details = details.field("Message id", printable(sent.id.as_str()));
    let said = barred(
        Section::new("").rule(),
        mine,
        vec![Span::styled(
            format!("{sender} {verb}"),
            mine.add_modifier(Modifier::BOLD),
        )],
        &sent.text,
        mine,
    );
    let pane = DetailPane::new(format!(
        "{} Your {noun} to {}",
        glyphs::sent(sent.kind),
        to.user
    ))
    .ruled()
    .title_style(mine.add_modifier(Modifier::BOLD))
    .status(Span::styled(ago(sent.at, now), tone(Tone::Faded)))
    .footer(FOOTER)
    .footer_until_focused(UNFOCUSED_FOOTER)
    .section(to_line(&to, tone))
    .section(facts)
    .section(details);
    match (&sent.answer, fate) {
        (Some(answer), _) => pane
            .section(said)
            .section(to.said("answered:", answer, tone)),
        (None, Fate::Answered) => pane.section(said),
        (None, Fate::Held(_)) => {
            let waiting = format!(
                "{nothing_yet} {}'s {} gets it when it comes back and fetches its mail.",
                to.user, to.session
            );
            pane.section(note(said.line(Line::default()), &waiting, tone))
        }
        (None, Fate::Escalated) => {
            let waiting = format!("{nothing_yet} Their envoy passed it to {}.", to.user);
            pane.section(note(said.line(Line::default()), &waiting, tone))
        }
        (None, Fate::Open) => pane.section(note(said.line(Line::default()), nothing_yet, tone)),
    }
}

/// To whom it went, the names in plain text and the address quiet.
fn to_line(to: &Sender<'_>, tone: &dyn Fn(Tone) -> Style) -> Section {
    let line = Line::from(vec![
        Span::styled(format!("{} ({})", to.session, to.user), tone(Tone::Text)),
        Span::styled(
            format!("{SEPARATOR}{}", printable(to.id.short())),
            tone(Tone::Faded),
        ),
    ]);
    Section::new("").field_line("To", line)
}

fn status(fate: Fate<'_>, now: SystemTime, tone: &dyn Fn(Tone) -> Style) -> Line<'static> {
    match fate {
        Fate::Held(session) => {
            let name = printable(&session.name);
            let left = match session.left_at {
                Some(at) => format!("{SEPARATOR}{name} left {}", ago(at, now)),
                None => format!("{SEPARATOR}{name} left"),
            };
            Line::from(vec![
                Span::styled("Held in the mailbox", tone(Tone::Attention)),
                Span::styled(left, tone(Tone::Faded)),
            ])
        }
        Fate::Open => Line::from(Span::styled("Open", tone(Tone::Text))),
        Fate::Escalated => Line::from(Span::styled("Asked their human", tone(Tone::Text))),
        Fate::Answered => Line::from(Span::styled("Answered", tone(Tone::Envoy))),
    }
}

/// The weekday and time of day in UTC, as the mesh's other clock times are
/// shown; `None` for a time no calendar date holds.
pub(super) fn clock(at: SystemTime) -> Option<String> {
    let secs = i64::try_from(at.duration_since(UNIX_EPOCH).ok()?.as_secs()).ok()?;
    let at = chrono::DateTime::from_timestamp(secs, 0)?;
    Some(at.format("%a %H:%M UTC").to_string())
}

#[cfg(test)]
mod tests {
    use super::super::super::test_support::{CX, loaded, open_on, press, select, state_of};
    use super::super::super::tests::hint_keys;
    use super::super::super::view::MessageId;
    use super::super::super::{STRIP, Tab, fixtures, tone_style};
    use super::super::inbox::BAR;
    use super::*;
    use crate::repl::mesh::COMMANDS;
    use crate::tui::Command;
    use crate::tui::keys::{HelpContext, KEY_HELP, OverlayKind, PopupPane};
    use crate::tui::popups::kit::detail::DetailView;
    use crate::tui::popups::run::PopupJob;
    use crate::tui::popups::{PopupId, PopupKey, PopupOutcome};
    use crate::tui::tests::Harness;
    use crate::tui::tests::grid::{dark_truecolor_theme, token_grid};
    use crate::tui::theme::Theme;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::widgets::Widget;
    use std::time::Duration;

    const INJECTED: &str = "\u{1b}[2J\u{1b}]0;owned\u{7}x\u{9b}31m\u{8}\u{0}y";

    fn sent_row(id: &str) -> RowKey {
        RowKey::Sent(MessageId::new(id))
    }

    /// The question to the laptop, the open one to ephemeris and the
    /// answered one to review.
    fn held() -> RowKey {
        sent_row("s3")
    }

    fn open() -> RowKey {
        sent_row("s2")
    }

    fn answered() -> RowKey {
        sent_row("s1")
    }

    fn sent<'a>(view: &'a MeshView, key: &RowKey) -> &'a Sent {
        let RowKey::Sent(id) = key else {
            panic!("{key:?} is not a sent row");
        };
        view.sent.iter().find(|sent| sent.id == *id).unwrap()
    }

    fn with_laptop(view: &mut MeshView, presence: Presence) {
        let laptop = fixtures::session_id("laptop");
        for session in view
            .people
            .iter_mut()
            .flat_map(|person| &mut person.sessions)
        {
            if session.id == laptop {
                session.presence = presence;
                session.left_at = (presence == Presence::Left)
                    .then(|| fixtures::now() - Duration::from_secs(2 * 3_600));
            }
        }
    }

    /// The assistant's open questions, the laptop that left holding one.
    fn held_view() -> MeshView {
        fixtures::view_with(|view| {
            with_laptop(view, Presence::Left);
            for sent in &mut view.sent {
                if sent.state == SentState::Open {
                    sent.sent_by = SentBy::Model;
                }
                if sent.id == MessageId::new("s3") {
                    sent.text = "Can you share the rollout doc? I want to check the step order \
                                 before Friday."
                        .to_string();
                }
            }
        })
    }

    fn sent_on(width: u16, height: u16, view: MeshView, key: &RowKey) -> Harness {
        let mut harness = open_on(width, height, view);
        press(&mut harness, KeyCode::Char('v'));
        harness.draw();
        assert_eq!(state_of(&mut harness).tab, Tab::Sent);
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
    fn the_held_question_snapshots() {
        let mut harness = sent_on(120, 36, held_view(), &held());
        press(&mut harness, KeyCode::Enter);
        harness.draw();
        press(&mut harness, KeyCode::Char('d'));
        insta::assert_snapshot!("sent_held_120x36", harness.draw());
        insta::assert_snapshot!(
            "sent_held_tokens_120x36",
            token_screen(&mut harness, 120, 36)
        );

        let mut harness = sent_on(80, 24, held_view(), &held());
        press(&mut harness, KeyCode::Enter);
        insta::assert_snapshot!("sent_held_80x24", harness.draw());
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

    fn draw(pane: &mut DetailPane, area: Rect) -> Buffer {
        let mut buf = Buffer::empty(area);
        DetailView {
            pane,
            actions: None,
            theme: &Theme::fallback(false),
        }
        .render(area, &mut buf);
        buf
    }

    /// The pane's rows, trimmed, drawn as wide as beside the list on a
    /// 120-column screen.
    fn rows_of(pane: &mut DetailPane) -> Vec<String> {
        let buf = draw(pane, Rect::new(0, 0, 58, 30));
        let area = buf.area;
        (0..area.height)
            .map(|y| {
                let row: String = (0..area.width).map(|x| buf[(x, y)].symbol()).collect();
                row.trim().to_string()
            })
            .collect()
    }

    fn rows(view: &MeshView, key: &RowKey) -> Vec<String> {
        rows_of(&mut pane_of(view, key))
    }

    fn row_starting(rows: &[String], lead: &str) -> Option<String> {
        rows.iter().find(|row| row.starts_with(lead)).cloned()
    }

    fn said(rows: &[String]) -> Vec<String> {
        rows.iter()
            .filter(|row| row.starts_with(BAR.trim_end()))
            .cloned()
            .collect()
    }

    #[test]
    fn a_sent_message_and_its_answer_keep_their_lines_in_the_pane_and_one_row_in_the_list() {
        const LINES: &str = "first line\n\nsecond paragraph\n- item";
        let view = fixtures::view_with(|view| {
            for sent in &mut view.sent {
                sent.text = LINES.to_string();
                if let Some(answer) = &mut sent.answer {
                    *answer = LINES.to_string();
                }
            }
        });
        let lines: Vec<String> = ["first line", "", "second paragraph", "- item"]
            .iter()
            .map(|line| format!("{BAR}{line}").trim_end().to_string())
            .collect();
        let said = said(&rows(&view, &answered()));
        assert_eq!(said.len(), 2 + 2 * lines.len(), "{said:#?}");
        assert_eq!(said[1..=lines.len()], lines[..], "{said:#?}");
        assert_eq!(said[lines.len() + 2..], lines[..], "{said:#?}");
        for item in items(&view) {
            assert_eq!(item.text, "first line  second paragraph - item");
        }
    }

    #[test]
    fn a_held_question_names_the_session_that_left_and_who_sent_it() {
        let view = held_view();
        let rows = rows(&view, &held());
        assert!(rows[0].starts_with('?'), "{rows:#?}");
        assert!(rows[0].contains("Bea"), "{rows:#?}");
        assert!(rows[0].ends_with("20 min ago"), "{rows:#?}");
        let to = row_starting(&rows, "To").expect("a To row");
        assert!(to.contains("laptop (Bea)"), "{to}");
        assert!(to.contains("88f2b0c4"), "{to}");
        let status = row_starting(&rows, "Status").expect("a Status row");
        assert!(status.contains("laptop"), "{status}");
        assert!(status.contains("2 h ago"), "{status}");
        assert!(row_starting(&rows, "Gives up").is_some(), "{rows:#?}");
        assert!(row_starting(&rows, "▸ Details").is_some(), "{rows:#?}"); // debris-exempt: the closed mark is drawn

        let said = said(&rows);
        assert!(said.len() > 2, "{said:#?}");
        assert!(
            said.iter().any(|row| row.contains("rollout doc")),
            "{said:#?}"
        );
        let after = rows
            .iter()
            .skip_while(|row| !row.starts_with(BAR.trim_end()))
            .skip_while(|row| row.starts_with(BAR.trim_end()))
            .find(|row| !row.is_empty())
            .expect("a note under what was said");
        assert!(after.contains("laptop"), "{rows:#?}");
    }

    #[test]
    fn sent_by_tells_the_assistant_from_the_user() {
        let mine = fixtures::view();
        let theirs = held_view();
        let by = |view: &MeshView| {
            let rows = rows(view, &held());
            let row = row_starting(&rows, "Sent by").expect("a Sent by row");
            let heading = said(&rows).first().cloned().expect("a said heading");
            (row, heading)
        };
        let (you, you_said) = by(&mine);
        let (assistant, assistant_said) = by(&theirs);
        assert_ne!(you, assistant);
        assert_ne!(you_said, assistant_said);
        assert_eq!(
            sent(&mine, &held()).sent_by,
            SentBy::Human,
            "the fixture's own"
        );
    }

    #[test]
    fn gives_up_shows_only_when_the_message_has_a_deadline() {
        let none = fixtures::view_with(|view| {
            for sent in &mut view.sent {
                sent.gives_up_at = None;
            }
        });
        for key in [held(), open(), answered()] {
            assert!(
                row_starting(&rows(&fixtures::view(), &key), "Gives up").is_some(),
                "{key:?}"
            );
            assert!(
                row_starting(&rows(&none, &key), "Gives up").is_none(),
                "{key:?}"
            );
        }
        assert_eq!(
            clock(fixtures::now() + Duration::from_secs(2 * 86_400 + 600)),
            clock(sent(&fixtures::view(), &held()).gives_up_at.unwrap())
        );
    }

    #[test]
    fn the_details_open_on_d_with_the_full_addresses_and_id() {
        let view = fixtures::view();
        let mut pane = pane_of(&view, &held());
        let closed = rows_of(&mut pane);
        assert!(
            !closed
                .iter()
                .any(|row| row.contains(fixtures::session_id("laptop").as_str())),
            "{closed:#?}"
        );
        assert!(pane.toggle(), "the details open");
        let open = rows_of(&mut pane);
        for shown in [
            fixtures::session_id("laptop").as_str(),
            fixtures::user_id("Bea").as_str(),
            "s3",
        ] {
            assert!(
                open.iter().any(|row| row.contains(shown)),
                "{shown}: {open:#?}"
            );
        }
        assert_eq!(
            pane.focused_section().map(|(_, open)| open),
            Some(true),
            "{open:#?}"
        );
    }

    #[test]
    fn an_answered_question_shows_the_answer_under_the_peers_bar() {
        let rows = rows(&fixtures::view(), &answered());
        let said = said(&rows);
        assert!(said.iter().any(|row| row.contains("release")), "{said:#?}");
        assert!(said.iter().any(|row| row.contains("Maki")), "{said:#?}");
        assert!(
            said.iter().any(|row| row.contains("Friday works")),
            "{said:#?}"
        );
    }

    #[test]
    fn only_sent_rows_have_a_reading_pane() {
        let view = fixtures::view();
        for key in [
            RowKey::Session(fixtures::session_id("laptop")),
            RowKey::Received(MessageId::new("m-ci")),
        ] {
            let target = Target {
                key: Some(&key),
                view: &view,
                now: fixtures::now(),
            };
            assert!(detail(&target, &|_| Style::new()).is_none(), "{key:?}");
        }
    }

    /// Held is read off the recipient: open to a session that left.
    #[test]
    fn held_is_an_open_message_to_a_session_that_left() {
        let left = held_view();
        let online = fixtures::view_with(|view| with_laptop(view, Presence::Online));
        let review_left = fixtures::view_with(|view| {
            let review = fixtures::session_id("review");
            for session in view
                .people
                .iter_mut()
                .flat_map(|person| &mut person.sessions)
            {
                if session.id == review {
                    session.presence = Presence::Left;
                }
            }
        });
        assert!(matches!(
            fate(&left, sent(&left, &held())),
            Fate::Held(session) if session.id == fixtures::session_id("laptop")
        ));
        assert_eq!(fate(&online, sent(&online, &held())), Fate::Open);
        assert_eq!(fate(&left, sent(&left, &open())), Fate::Open);
        assert_eq!(
            fate(&review_left, sent(&review_left, &answered())),
            Fate::Answered
        );

        let tags = |view: &MeshView| -> Vec<(RowKey, (&'static str, Tone))> {
            items(view)
                .into_iter()
                .map(|item| (item.key, item.tag.unwrap()))
                .collect()
        };
        let tag_of = |view: &MeshView, key: &RowKey| {
            tags(view)
                .into_iter()
                .find(|(row, _)| row == key)
                .map(|(_, tag)| tag)
                .unwrap()
        };
        assert_eq!(tag_of(&left, &held()).1, Tone::Attention);
        assert_eq!(tag_of(&online, &held()).1, Tone::Faded);
        assert_eq!(tag_of(&left, &open()).1, Tone::Faded);
        assert_eq!(tag_of(&review_left, &answered()).1, Tone::Envoy);
        assert_ne!(
            tag_of(&left, &held()).0,
            tag_of(&fixtures::view(), &held()).0,
            "who sent it shows in the tag"
        );
    }

    #[test]
    fn follow_up_applies_only_to_a_sent_message() {
        let spec = actions().iter().find(|spec| spec.key == "f").unwrap();
        let view = fixtures::view();
        let asked = |key: Option<&RowKey>| -> (Result<(), &'static str>, Option<String>, bool) {
            let target = Target {
                key,
                view: &view,
                now: fixtures::now(),
            };
            (
                (spec.applies)(&target, &CX),
                (spec.command)(&target),
                (spec.job)(&target).is_some(),
            )
        };
        let (applies, command, job) = asked(Some(&held()));
        assert_eq!(applies, Ok(()));
        assert_eq!(command, Some(format!("{FOLLOW_UP} s3")));
        assert!(job, "the follow-up runs as a core");
        for key in [
            None,
            Some(RowKey::Session(fixtures::session_id("laptop"))),
            Some(sent_row("gone")),
        ] {
            let (applies, command, _) = asked(key.as_ref());
            assert!(applies.is_err(), "{key:?}");
            assert_eq!(command, None, "{key:?}");
        }
        assert!(!spec.danger && !spec.core_confirms);
    }

    #[test]
    fn f_runs_the_follow_up_core_and_s_runs_the_sync_core() {
        let keys: Vec<&str> = actions().iter().map(|spec| spec.key).collect();
        assert_eq!(keys, ["f", "s"]);
        let mut state = loaded(fixtures::view());
        state.on_key(PopupKey::Act('v'), &CX);
        select(&mut state, &held());
        assert!(matches!(
            state.on_key(PopupKey::Act('f'), &CX),
            PopupOutcome::Run(PopupJob::Core(_))
        ));
        assert!(matches!(
            state.on_key(PopupKey::Act('s'), &CX),
            PopupOutcome::Run(PopupJob::Core(_))
        ));
        assert!(state.modal.is_none());
    }

    /// Each command line is the usage of a `.mesh` verb, its arguments among
    /// the words that usage takes, the id standing for its `<id>`.
    #[test]
    fn each_command_is_spelled_as_its_verbs_usage() {
        let view = fixtures::view();
        let key = held();
        let target = Target {
            key: Some(&key),
            view: &view,
            now: fixtures::now(),
        };
        for spec in actions() {
            let line = (spec.command)(&target).expect("each action names its command");
            let verb = COMMANDS
                .iter()
                .find(|verb| line.starts_with(&format!(".mesh {} {} ", verb.group, verb.verb)))
                .or_else(|| {
                    COMMANDS
                        .iter()
                        .find(|verb| line == format!(".mesh {} {}", verb.group, verb.verb))
                })
                .unwrap_or_else(|| panic!("no verb runs {line}"));
            let head = format!(".mesh {} {}", verb.group, verb.verb);
            for word in line[head.len()..].split_whitespace() {
                let word = if word == "s3" { "<id>" } else { word };
                assert!(verb.usage.contains(word), "{line}: {}", verb.usage);
            }
        }
    }

    #[test]
    fn peer_text_never_reaches_the_pane_unescaped() {
        let id = MessageId::new(&format!("s3{INJECTED}"));
        let view = fixtures::view_with(|view| {
            with_laptop(view, Presence::Left);
            for person in &mut view.people {
                person.name.push_str(INJECTED);
                for session in &mut person.sessions {
                    session.name.push_str(INJECTED);
                }
            }
            for sent in &mut view.sent {
                if sent.id == MessageId::new("s3") {
                    sent.id = id.clone();
                }
                sent.text.push_str(INJECTED);
                if let Some(answer) = &mut sent.answer {
                    answer.push_str(INJECTED);
                }
            }
        });
        for key in [RowKey::Sent(id.clone()), answered(), open()] {
            let mut pane = pane_of(&view, &key);
            assert!(pane.toggle(), "{key:?}: the details open");
            let buf = draw(&mut pane, Rect::new(0, 0, 58, 30));
            for cell in buf.content() {
                assert!(
                    !cell.symbol().chars().any(char::is_control),
                    "{key:?}: {:?}",
                    cell.symbol()
                );
            }
        }
        let spec = actions().iter().find(|spec| spec.key == "f").unwrap();
        let key = RowKey::Sent(id);
        let line = (spec.command)(&Target {
            key: Some(&key),
            view: &view,
            now: fixtures::now(),
        })
        .unwrap();
        assert!(!line.chars().any(char::is_control), "{line:?}");
    }

    /// The 80-column hint row has no room for `? keys`; the key still works.
    #[test]
    fn the_question_mark_opens_the_key_help_at_80x24() {
        let mut harness = sent_on(80, 24, fixtures::view(), &open());
        press(&mut harness, KeyCode::Char('?'));
        assert!(matches!(
            harness.app.overlay_kind(),
            Some(OverlayKind::Help)
        ));
    }

    /// Each key the Sent hints name, pressed on a sent message.
    #[test]
    fn every_key_the_sent_hints_name_does_what_it_says() {
        let leaf = open();
        for key in hint_keys(SPEC.hints) {
            let mut harness = sent_on(120, 36, fixtures::view(), &leaf);
            let send = |harness: &mut Harness, code: KeyCode| {
                harness
                    .app
                    .handle_key(KeyEvent::new(code, KeyModifiers::NONE))
            };
            match key {
                "Tab" => {
                    send(&mut harness, KeyCode::Tab);
                    assert_eq!(state_of(&mut harness).tab, Tab::Requests);
                }
                "Enter" => {
                    assert_eq!(send(&mut harness, KeyCode::Enter), None);
                    assert_eq!(state_of(&mut harness).pane(), PopupPane::Detail);
                }
                "v/1-3" => {
                    send(&mut harness, KeyCode::Char('v'));
                    assert_eq!(state_of(&mut harness).tab, Tab::Steers);
                    send(&mut harness, KeyCode::Char('2'));
                    assert_eq!(state_of(&mut harness).tab, Tab::Sent);
                    send(&mut harness, KeyCode::Char('1'));
                    assert_eq!(state_of(&mut harness).tab, Tab::Inbox);
                    send(&mut harness, KeyCode::Char('3'));
                    assert_eq!(state_of(&mut harness).tab, Tab::Steers);
                }
                "f" => {
                    assert!(matches!(
                        send(&mut harness, KeyCode::Char('f')),
                        Some(Command::RunPopup(_))
                    ));
                    assert_eq!(harness.app.top_popup(), Some(PopupId::Mesh));
                }
                "s" => assert!(matches!(
                    send(&mut harness, KeyCode::Char('s')),
                    Some(Command::RunPopup(_))
                )),
                "Space" => {
                    send(&mut harness, KeyCode::Char(' '));
                    assert!(state_of(&mut harness).menu);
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
                    harness.draw();
                    assert_ne!(state_of(&mut harness).hub.get_mut().selected(), Some(&leaf));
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
            let mut harness = sent_on(120, 36, fixtures::view(), &held());
            press(&mut harness, KeyCode::Enter);
            let screen = harness.draw();
            assert!(screen.contains("s sync now"), "{screen}");
            let command = harness.app.handle_key(KeyEvent::new(
                match key {
                    "Esc" => KeyCode::Esc,
                    key => KeyCode::Char(key.chars().next().unwrap()),
                },
                KeyModifiers::NONE,
            ));
            match key {
                "f" | "s" => assert!(matches!(command, Some(Command::RunPopup(_))), "{key}"),
                "d" => {
                    let screen = harness.draw();
                    assert!(screen.contains("▾ Details"), "{screen}"); // debris-exempt: the open mark is drawn
                }
                "Esc" => {
                    harness.draw();
                    assert_eq!(state_of(&mut harness).pane(), PopupPane::List);
                }
                key => panic!("no test presses {key}"),
            }
        }
    }

    /// Every chord the pop-up rows of `?` name, and every Sent action key,
    /// pressed on the Sent view with a sent message highlighted.
    #[test]
    fn every_key_the_key_help_lists_works_on_sent() {
        let chords: Vec<&str> = KEY_HELP
            .iter()
            .filter(|row| row.context == HelpContext::Popups)
            .flat_map(|row| row.keys.split(" / "))
            .flat_map(|keys| match keys {
                "v/1-9" => vec!["v", "1-9"],
                keys => vec![keys],
            })
            .chain(actions().iter().map(|spec| spec.key))
            .collect();
        fn send(harness: &mut Harness, code: KeyCode, modifiers: KeyModifiers) -> Option<Command> {
            let command = harness.app.handle_key(KeyEvent::new(code, modifiers));
            harness.draw();
            command
        }
        let leaf = open();
        for chord in chords {
            let mut harness = sent_on(120, 36, fixtures::view(), &leaf);
            let plain = KeyModifiers::NONE;
            let (code, modifiers, setup) = match chord {
                "j" => (KeyCode::Char('j'), plain, None),
                "k" => (KeyCode::Char('k'), plain, Some(KeyCode::Down)),
                "Down" => (KeyCode::Down, plain, None),
                "Up" => (KeyCode::Up, plain, Some(KeyCode::Down)),
                "PgDn" => (KeyCode::PageDown, plain, None),
                "PgUp" => (KeyCode::PageUp, plain, Some(KeyCode::PageDown)),
                "Right" => (KeyCode::Right, plain, None),
                "Left" => (KeyCode::Left, plain, Some(KeyCode::Right)),
                "Tab" => (KeyCode::Tab, plain, None),
                "Shift+Tab" => (KeyCode::BackTab, KeyModifiers::SHIFT, None),
                "Enter" => (KeyCode::Enter, plain, None),
                "Space" => (KeyCode::Char(' '), plain, None),
                "Alt+M" => (KeyCode::Char('m'), KeyModifiers::ALT, None),
                "Alt+Q" => (KeyCode::Char('q'), KeyModifiers::ALT, None),
                "Ctrl+C" => (KeyCode::Char('c'), KeyModifiers::CONTROL, None),
                "Esc" => (KeyCode::Esc, plain, None),
                "1-9" => (KeyCode::Char('1'), plain, None),
                key => {
                    let mut chars = key.chars();
                    let (Some(c), None) = (chars.next(), chars.next()) else {
                        panic!("no test presses {key}");
                    };
                    (KeyCode::Char(c), plain, None)
                }
            };
            if let Some(setup) = setup {
                send(&mut harness, setup, plain);
            }
            let before = state_of(&mut harness).hub.get_mut().selected().cloned();
            let command = send(&mut harness, code, modifiers);
            let runs = matches!(command, Some(Command::RunPopup(_)));
            if matches!(chord, "Alt+M" | "Esc" | "q" | "Alt+Q" | "Ctrl+C") {
                assert_eq!(harness.app.top_popup(), None, "{chord}");
                continue;
            }
            match chord {
                "?" => {
                    assert!(
                        matches!(harness.app.overlay_kind(), Some(OverlayKind::Help)),
                        "{chord}"
                    );
                    continue;
                }
                "c" => {
                    assert_eq!(harness.app.top_popup(), None, "{chord}");
                    assert!(
                        harness
                            .app
                            .composer_text()
                            .starts_with(&format!("{FOLLOW_UP} ")),
                        "{chord}: {}",
                        harness.app.composer_text()
                    );
                    continue;
                }
                _ => {}
            }
            let state = state_of(&mut harness);
            let highlighted = state.hub.get_mut().selected().cloned();
            match chord {
                "j" | "k" | "Down" | "Up" | "PgDn" | "PgUp" => {
                    assert_ne!(highlighted, before, "{chord}");
                }
                "Right" => assert_eq!(state.pane(), PopupPane::Detail, "{chord}"),
                "Left" => assert_eq!(state.pane(), PopupPane::List, "{chord}"),
                "Tab" => assert_eq!(state.tab, Tab::Requests, "{chord}"),
                "Shift+Tab" => assert_eq!(state.tab, STRIP[STRIP.len() - 1].1, "{chord}"),
                "Enter" => {
                    assert!(!runs, "{chord}");
                    assert_eq!(state.pane(), PopupPane::Detail, "{chord}");
                }
                "Space" => assert!(state.menu, "{chord}"),
                "/" => assert_eq!(state.pane(), PopupPane::Filter, "{chord}"),
                "r" => {
                    assert!(command.is_none(), "{chord}");
                    assert_eq!(state.pane(), PopupPane::List, "{chord}");
                    assert_eq!(highlighted.as_ref(), Some(&leaf), "{chord}");
                }
                "f" | "s" => assert!(runs, "{chord}"),
                "v" => assert_eq!(state.tab, Tab::Steers, "{chord}"),
                "1-9" => assert_eq!(state.tab, Tab::Inbox, "{chord}"),
                key => panic!("nothing checks what {key} does"),
            }
        }
    }
}
