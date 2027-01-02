//! The Inbox tab: the messages and replies that reached the user.

use super::super::MOVE;
use super::super::actions::{ActionSpec, Target};
use super::super::dialogs::{answer, compose};
use super::super::glyphs;
use super::super::tree::{Item, RowKey, Tone, printable, printable_lines};
use super::super::view::{
    MeshView, MessageKind, Received, Request, RequestKey, RequestKind, SessionId, SteerProgress,
};
use super::{Enter, Rows, TabSpec, requests};
use crate::repl::mesh::{
    Consent, CoreCx, CoreOutcome, Verb, clear_inbox_confirm, clear_inbox_core, confirmed,
    mark_inbox_read_core, sync_core,
};
use crate::tui::popups::PopupCx;
use crate::tui::popups::kit::detail::{DetailPane, Section};
use crate::tui::popups::kit::frame::HintLadder;
use crate::tui::popups::run::CoreJob;
use anyhow::Result;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use std::time::SystemTime;

pub(super) static SPEC: TabSpec = TabSpec {
    actions,
    rows: Rows::ByPerson {
        items,
        only_with_items: true,
    },
    hints: HINTS,
    detail,
    on_enter,
    badge: |view| view.received.iter().filter(|row| row.new).count() + view.requests.len(),
    empty: "No messages yet.",
    ..TabSpec::EMPTY
};

const HINTS: HintLadder = &[
    &[
        "Tab next tab",
        MOVE,
        "Enter read",
        "v/1-3 views",
        "n new",
        "s sync",
        "x clear",
        "Space actions",
        "? keys",
        "Esc close",
    ],
    &[
        "Tab next tab",
        "Enter read",
        "n new",
        "Space actions",
        "Esc close",
    ],
];
const RECEIVED_FOOTER: &[&str] = &["d details"];
const RECEIVED_UNFOCUSED_FOOTER: &[&str] = &["Enter focus to scroll"];
const QUESTION_FOOTER: &[&str] = &[
    "a answer…",  // debris-exempt: the ellipsis is drawn
    "x dismiss…", // debris-exempt: the ellipsis is drawn
    "c command to composer",
];
const DETAILS: &str = "Details (d shows addresses and delivery facts)";
/// The body rows a pane needs before it shows the facts under From; a
/// shorter one leaves them out so the said text starts on screen.
const FACTS_ROWS: usize = 10;
const SYNC: &str = ".mesh messaging sync";
const INBOX: &str = ".mesh messaging inbox";
const CLEAR: &str = ".mesh messaging inbox clear";
const SEND: &str = ".mesh messaging send";
/// What leads each line someone said: the peer, or the user's envoy.
pub(super) const BAR: &str = "▌ "; // debris-exempt: the bar is drawn
const NOTE_INDENT: &str = "  ";
pub(super) const SEPARATOR: &str = " · "; // debris-exempt: the separator is drawn

static ACTIONS: &[ActionSpec] = &[
    ActionSpec {
        verb: Some(Verb::EnvoyAnswer),
        key: "a",
        label: "answer…", // debris-exempt: the ellipsis is drawn
        applies: answer::on_a_question,
        command: answer::answer_command,
        opens: Some(answer::open),
        job: |_| None,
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
    ActionSpec {
        verb: Some(Verb::MessagingInbox),
        key: "m",
        label: "mark read",
        applies: |target, _| unread(target),
        command: |_| Some(INBOX.to_string()),
        opens: None,
        job: |_| Some(read_mark()),
        danger: false,
        core_confirms: false,
        call: |_| None,
    },
    ActionSpec {
        verb: Some(Verb::EnvoyDismiss),
        key: "x",
        label: "dismiss…", // debris-exempt: the ellipsis is drawn
        applies: answer::on_a_question,
        command: answer::dismiss_command,
        opens: Some(answer::open_on_dismiss),
        job: |_| None,
        danger: false,
        core_confirms: false,
        call: |_| None,
    },
    ActionSpec {
        verb: Some(Verb::MessagingInbox),
        key: "x",
        label: "clear",
        applies: anything_shown,
        command: |_| Some(CLEAR.to_string()),
        opens: None,
        job: |_| Some(Box::new(|cx| Box::pin(async move { clear(&cx).await }))),
        danger: true,
        core_confirms: true,
        call: |_| None,
    },
    ActionSpec {
        verb: Some(Verb::MessagingSend),
        key: "n",
        label: "new",
        applies: |_, _| Ok(()),
        command: |target| Some(send_line(target)),
        opens: Some(compose::open),
        job: |_| None,
        danger: false,
        core_confirms: false,
        call: |_| None,
    },
];

pub(crate) fn actions() -> &'static [ActionSpec] {
    ACTIONS
}

/// `.mesh messaging send`, to the sender of the highlighted message, if one
/// is highlighted, with the text still to type.
fn send_line(target: &Target<'_>) -> String {
    match compose::sender(target) {
        Some(session) => format!("{SEND} {} ", session.as_str()),
        None => SEND.to_string(),
    }
}

/// The read mark covers the whole inbox, so it is offered on a received
/// message while anything received is new.
fn unread(target: &Target<'_>) -> Result<(), &'static str> {
    if !matches!(target.key, Some(RowKey::Received(_))) {
        return Err("highlight a received message");
    }
    if !target.view.received.iter().any(|received| received.new) {
        return Err("nothing received is new");
    }
    Ok(())
}

/// Moves the user's read mark, never the assistant's, and says nothing: the
/// pane shows the message.
fn read_mark() -> CoreJob {
    Box::new(|cx| Box::pin(async move { mark_inbox_read_core(&cx, Consent::Yes).await }))
}

/// Enter reads a message, moving the read mark while anything is new. A
/// question is read in the pane; the Requests tab is where Enter answers it.
fn on_enter(target: &Target<'_>) -> Option<Enter> {
    unread(target).ok().map(|()| Enter::Run(read_mark()))
}

/// The questions waiting on the user sit in the inbox too, though the view
/// lists them as requests rather than as received messages. On one of them
/// `x` dismisses that question instead.
fn anything_shown(target: &Target<'_>, cx: &PopupCx) -> Result<(), &'static str> {
    if answer::on_a_question(target, cx).is_ok() {
        return Err("x dismisses the highlighted question");
    }
    let view = target.view;
    let waiting = view.requests.iter().any(|request| {
        matches!(request.key, RequestKey::Inbound(_))
            && matches!(request.kind, RequestKind::Question { .. })
    });
    if view.received.is_empty() && !waiting {
        return Err("nothing received is shown");
    }
    Ok(())
}

/// Empties the inbox as `.mesh messaging inbox clear` does: what it holds is
/// counted when the job runs, and asked about unless there is nothing.
async fn clear(cx: &CoreCx<'_>) -> Result<CoreOutcome> {
    let view = cx.app.mesh.peer_inbox().human_view();
    if view.shown == 0 {
        return clear_inbox_core(cx, view, Consent::Yes).await;
    }
    confirmed(cx, clear_inbox_confirm(&view), |consent| {
        clear_inbox_core(cx, view, consent)
    })
    .await
}

/// What reached the user, then what waits on them. A steer the user's model
/// holds is not waiting on the user, so its row is plain and says how far
/// the model got instead.
fn items(view: &MeshView) -> Vec<Item> {
    view.received
        .iter()
        .map(|received| Item {
            key: RowKey::Received(received.id.clone()),
            session: received.from.clone(),
            at: received.at,
            new: received.new,
            glyph: glyphs::received(received.kind),
            text: printable(&received.text),
            tone: Tone::Text,
            tag: received
                .envoy_reply
                .is_some()
                .then_some(("envoy replied", Tone::Envoy)),
            column: None,
            model_unread: received.model_unread,
        })
        .chain(requests::items(view).into_iter().map(|item| {
            let progress = match &item.key {
                RowKey::Request(key) => view
                    .request(key)
                    .and_then(|request| model_holds(view, request)),
                _ => None,
            };
            match progress {
                Some(progress) => Item {
                    tone: Tone::Text,
                    tag: Some((progress.text(), Tone::Delegated)),
                    ..item
                },
                None => item,
            }
        }))
        .collect()
}

/// How far the user's model has got with `request`, a steer it was handed.
/// With steering off the steer falls back to the user like any question.
fn model_holds(view: &MeshView, request: &Request) -> Option<SteerProgress> {
    let steering = view.steering.enabled && view.steering.session.switch_on;
    request.steer.filter(|_| steering)
}

pub(super) fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

/// A received message, or a question the user's envoy passed on, with who
/// said what in it.
fn detail(target: &Target<'_>, tone: &dyn Fn(Tone) -> Style) -> Option<DetailPane> {
    let view = target.view;
    match target.key? {
        RowKey::Received(id) => {
            let received = view.received.iter().find(|received| received.id == *id)?;
            Some(received_pane(view, received, target.now, tone))
        }
        RowKey::Request(key) => {
            let request = view.request(key)?;
            let RequestKind::Question { text, .. } = &request.kind else {
                return None;
            };
            Some(question_pane(view, request, text, target.now, tone))
        }
        _ => None,
    }
}

fn received_pane(
    view: &MeshView,
    received: &Received,
    now: SystemTime,
    tone: &dyn Fn(Tone) -> Style,
) -> DetailPane {
    let sender = Sender::of(view, &received.from);
    let headline = match (&received.envoy_reply, received.kind) {
        (Some(_), _) => "Question answered by your envoy",
        (None, MessageKind::Message) => "Message",
        (None, MessageKind::Question) => "Question",
        (None, MessageKind::Reply) => "Reply",
        (None, MessageKind::Bulletin) => "Bulletin",
    };
    let status = match (&received.envoy_reply, received.new) {
        (Some(_), _) => "Answered by your envoy",
        (None, true) => "New to you",
        (None, false) => "Seen",
    };
    let delivery = if received.via_mailbox {
        "By a mailbox server that held it"
    } else {
        "Directly"
    };
    let mut said = sender.said("wrote:", &received.text, tone);
    if let Some(reply) = &received.envoy_reply {
        said = envoy_said(said, "Your envoy replied on its own:", reply, tone);
    }
    let mut notes = Vec::new();
    if received.envoy_reply.is_some() {
        notes.push("It answered from your brief.".to_string());
    }
    if received.model_unread {
        notes.push(format!(
            "Your assistant hasn't read this yet ({}) and will on its next inbox check.",
            glyphs::MODEL_UNREAD
        ));
    }
    if !notes.is_empty() {
        said = note(said.line(Line::default()), &notes.join(" "), tone);
    }
    let status_style = if received.envoy_reply.is_some() {
        tone(Tone::Envoy)
    } else {
        tone(Tone::Text)
    };
    DetailPane::new(format!("{} {headline}", glyphs::received(received.kind)))
        .ruled()
        .title_style(tone(Tone::Kind).add_modifier(Modifier::BOLD))
        .status(Span::styled(ago(received.at, now), tone(Tone::Faded)))
        .footer(RECEIVED_FOOTER)
        .footer_until_focused(RECEIVED_UNFOCUSED_FOOTER)
        .section(sender.from(tone))
        .section(
            sender
                .facts(view, tone)
                .field_styled("Status", status, status_style),
        )
        .section(
            sender
                .details()
                .field("Message", printable(received.id.as_str()))
                .field("Delivered", delivery),
        )
        .section(said)
}

fn question_pane(
    view: &MeshView,
    request: &Request,
    text: &str,
    now: SystemTime,
    tone: &dyn Fn(Tone) -> Style,
) -> DetailPane {
    let sender = Sender::of(view, &request.from);
    let holds = model_holds(view, request);
    // A steer's question id stays in a short pane, which leaves out the
    // facts: answering it from the composer needs the id.
    let mut facts = match holds {
        Some(_) => Section::new(""),
        None => sender.facts(view, tone),
    };
    if let RequestKey::Inbound(id) = &request.key {
        facts = facts.field("Question", printable(id.as_str()));
    }
    const TOLD: &str = "was told you will answer";
    let (headline, title_style, sections, closing) = match holds {
        Some(progress) => {
            let progress = capitalized(progress.text());
            let told = Section::new("")
                .needs_rows(FACTS_ROWS)
                .field(sender.user.clone(), TOLD);
            // Outside the facts, which a short pane leaves out: who holds the
            // steer is the one thing the pane must still say there.
            let steering = Section::new("").field_line(
                "Steering",
                Line::from(vec![
                    Span::styled(
                        progress.clone(),
                        tone(Tone::Kind).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(format!("{SEPARATOR}not answered yet"), tone(Tone::Faded)),
                ]),
            );
            (
                progress,
                tone(Tone::Kind).add_modifier(Modifier::BOLD),
                vec![facts, told, steering],
                format!(
                    "{} may steer you, so this went to your model, which may answer it or \
                     leave it for you; you are told either way. Answering it yourself first \
                     closes it.",
                    sender.user
                ),
            )
        }
        None => (
            "Envoy needs you".to_string(),
            tone(Tone::Attention),
            vec![facts.field_styled(
                "Waiting",
                format!("{} {TOLD}", sender.user),
                tone(Tone::Attention),
            )],
            "Nothing more is sent until you answer or dismiss it.".to_string(),
        ),
    };
    let said = envoy_said(
        sender.said("asked:", text, tone),
        "Your envoy could not decide this from your brief.",
        &format!("It told {} that you will answer.", sender.user),
        tone,
    );
    let said = note(said.line(Line::default()), &closing, tone);
    let mut pane = DetailPane::new(format!("{} {headline}", glyphs::request(&request.kind)))
        .ruled()
        .title_style(title_style)
        .status(Span::styled(ago(request.at, now), tone(Tone::Faded)))
        .footer(QUESTION_FOOTER)
        .section(sender.from(tone));
    for section in sections {
        pane = pane.section(section);
    }
    pane.section(sender.details()).section(said)
}

/// The session a message came from and its user, named as they can be shown.
pub(super) struct Sender<'a> {
    pub(super) id: &'a SessionId,
    pub(super) user: String,
    pub(super) user_id: Option<&'a str>,
    pub(super) session: String,
}

impl<'a> Sender<'a> {
    /// A session the view lists no person for is named by its short address.
    pub(super) fn of(view: &'a MeshView, id: &'a SessionId) -> Self {
        let found = view.people.iter().find_map(|person| {
            person
                .sessions
                .iter()
                .find(|session| session.id == *id)
                .map(|session| (person, session))
        });
        match found {
            Some((person, session)) => Self {
                id,
                user: printable(&person.name),
                user_id: Some(person.id.as_str()),
                session: printable(&session.name),
            },
            None => Self {
                id,
                user: printable(id.short()),
                user_id: None,
                session: printable(id.short()),
            },
        }
    }

    /// Who sent it, the names in plain text and the address quiet.
    pub(super) fn from(&self, tone: &dyn Fn(Tone) -> Style) -> Section {
        let from = Line::from(vec![
            Span::styled(
                format!("{} ({})", self.session, self.user),
                tone(Tone::Text),
            ),
            Span::styled(
                format!("{SEPARATOR}{}", printable(self.id.short())),
                tone(Tone::Faded),
            ),
        ]);
        Section::new("").field_line("From", from)
    }

    /// To whom it went, with the facts the caller adds, in a section a
    /// short pane leaves out.
    fn facts(&self, view: &MeshView, tone: &dyn Fn(Tone) -> Style) -> Section {
        let facts = Section::new("").needs_rows(FACTS_ROWS);
        match &view.me.this {
            Some(this) => facts.field_line(
                "To",
                Line::from(vec![
                    Span::styled(printable(&this.name), tone(Tone::Text)),
                    Span::styled(format!("{SEPARATOR}this session"), tone(Tone::Faded)),
                ]),
            ),
            None => facts,
        }
    }

    pub(super) fn details(&self) -> Section {
        let details = Section::collapsible(DETAILS).field("Session", printable(self.id.as_str()));
        match self.user_id {
            Some(user) => details.field("User", printable(user)),
            None => details,
        }
    }

    /// The peer's words under the bar, after who said them.
    pub(super) fn said(&self, verb: &str, text: &str, tone: &dyn Fn(Tone) -> Style) -> Section {
        let heading = vec![
            Span::styled(self.user.clone(), tone(Tone::Name)),
            Span::styled(format!(" ({}) {verb}", self.session), tone(Tone::Text)),
        ];
        barred(
            Section::new("").rule(),
            tone(Tone::Text),
            heading,
            text,
            tone(Tone::Text),
        )
    }
}

/// The envoy's own words, a blank line under what came before, in its voice.
pub(super) fn envoy_said(
    section: Section,
    heading: &str,
    text: &str,
    tone: &dyn Fn(Tone) -> Style,
) -> Section {
    let voice = tone(Tone::Envoy);
    barred(
        section.line(Line::default()),
        voice,
        vec![Span::styled(
            heading.to_string(),
            voice.add_modifier(Modifier::BOLD),
        )],
        text,
        voice,
    )
}

/// `heading`, then each line of a peer's `text` wrapped, every row led by
/// the bar.
pub(super) fn barred(
    section: Section,
    bar: Style,
    heading: Vec<Span<'static>>,
    text: &str,
    style: Style,
) -> Section {
    let section = section.line(Line::from([vec![Span::styled(BAR, bar)], heading].concat()));
    printable_lines(text)
        .into_iter()
        .fold(section, |section, line| {
            section.wrapped(Span::styled(BAR, bar), line, style)
        })
}

/// Quiet words about what happened, indented to the said text.
pub(super) fn note(section: Section, text: &str, tone: &dyn Fn(Tone) -> Style) -> Section {
    section.wrapped(Span::raw(NOTE_INDENT), text, tone(Tone::Faded))
}

/// How long before `now` `at` was, in its largest whole unit, in words.
pub(super) fn ago(at: SystemTime, now: SystemTime) -> String {
    let secs = now.duration_since(at).map_or(0, |age| age.as_secs());
    match secs {
        0..60 => "just now".to_string(),
        60..3_600 => format!("{} min ago", secs / 60),
        3_600..86_400 => format!("{} h ago", secs / 3_600),
        _ => format!("{} d ago", secs / 86_400),
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::test_support::{CX, loaded, open_on, press, select, state_of};
    use super::super::super::view::{MessageId, deliver_test_message};
    use super::super::super::{STRIP, Tab, fixtures, tone_style};
    use super::*;
    use crate::config::AppState;
    use crate::prompt::{PromptAnswer, ScriptedPrompter};
    use crate::repl::mesh::{COMMANDS, capture_core};
    use crate::tui::Command;
    use crate::tui::keys::{HelpContext, KEY_HELP, OverlayKind, PopupPane};
    use crate::tui::popups::kit::detail::DetailView;
    use crate::tui::popups::run::PopupJob;
    use crate::tui::popups::{PopupKey, PopupOutcome, RunResult};
    use crate::tui::tests::Harness;
    use crate::tui::tests::grid::{dark_truecolor_theme, token_grid};
    use crate::tui::theme::Theme;
    use crate::utils::create_abort_signal;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::widgets::Widget;

    const INJECTED: &str = "\u{1b}[2J\u{1b}]0;owned\u{7}x\u{9b}31m\u{8}\u{0}y";

    fn envoy_replied() -> RowKey {
        RowKey::Received(MessageId::new("m-ci"))
    }

    fn needs_you() -> RowKey {
        RowKey::Request(RequestKey::Inbound(MessageId::new("q3")))
    }

    /// The option highlighted in the answer dialog, when that dialog is open.
    fn answer_highlight(state: &super::super::super::State) -> Option<usize> {
        use super::super::super::dialogs::{Body, Modal};
        match state.modal.as_deref() {
            Some(open) if open.kind == Modal::Answer => match &open.body {
                Body::Choice(dialog) => Some(dialog.highlighted()),
                _ => None,
            },
            _ => None,
        }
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
    fn the_reading_pane_snapshots() {
        const ENTER: &[KeyCode] = &[KeyCode::Enter];
        let ci_words = fixtures::view_with(|view| {
            let ci = view
                .received
                .iter_mut()
                .find(|row| row.id == MessageId::new("m-ci"))
                .expect("the fixture has the CI question");
            ci.text = "Heads up: CI is red on main since 13:40. Are you touching the parser \
                       tests? Don't want us both fixing it."
                .to_string();
            ci.envoy_reply = Some(
                "Yes. This session is working on the parser tests on fix/parser-ci. It has \
                 not touched main's CI."
                    .to_string(),
            );
        });
        for (name, view, key, wide, narrow) in [
            (
                "inbox_envoy_replied",
                ci_words,
                envoy_replied(),
                &[][..],
                ENTER,
            ),
            (
                "inbox_needs_you",
                fixtures::view(),
                needs_you(),
                ENTER,
                ENTER,
            ),
        ] {
            let mut harness = open_on(120, 36, view.clone());
            select(state_of(&mut harness), &key);
            for &code in wide {
                press(&mut harness, code);
            }
            insta::assert_snapshot!(format!("{name}_120x36"), harness.draw());
            insta::assert_snapshot!(
                format!("{name}_tokens_120x36"),
                token_screen(&mut harness, 120, 36)
            );

            let mut harness = open_on(80, 24, view);
            select(state_of(&mut harness), &key);
            for &code in narrow {
                press(&mut harness, code);
            }
            insta::assert_snapshot!(format!("{name}_80x24"), harness.draw());
        }
    }

    /// An open steer as it shows beside the list, and on its own on an
    /// 80x24 screen, where Enter gives it the room.
    #[test]
    fn the_steer_snapshots() {
        for (width, height) in [(120, 36), (160, 48)] {
            let mut harness = open_on(width, height, fixtures::steer_view());
            select(state_of(&mut harness), &needs_you());
            insta::assert_snapshot!(format!("inbox_steer_{width}x{height}"), harness.draw());
            if width == 120 {
                insta::assert_snapshot!(
                    "inbox_steer_tokens_120x36",
                    token_screen(&mut harness, 120, 36)
                );
            }
        }

        let mut harness = open_on(80, 24, fixtures::steer_view());
        select(state_of(&mut harness), &needs_you());
        press(&mut harness, KeyCode::Enter);
        let screen = harness.draw();
        for essential in [
            "? Handed to your model",
            "Steering",
            "a answer",
            "x dismiss",
        ] {
            assert!(screen.contains(essential), "{essential}: {screen}");
        }
        insta::assert_snapshot!("inbox_steer_80x24", screen);
    }

    #[test]
    fn the_open_steer_keeps_its_question_id_at_80x24() {
        let mut harness = open_on(80, 24, fixtures::steer_view());
        select(state_of(&mut harness), &needs_you());
        press(&mut harness, KeyCode::Enter);
        let screen = harness.draw();
        let question = screen
            .lines()
            .find(|row| row.contains("Question "))
            .unwrap_or_else(|| panic!("no Question field: {screen}"));
        assert!(question.contains("q3"), "{screen}");
    }

    const LINES: &str = "first line\n\nsecond paragraph\n- item";
    const ONE_ROW: &str = "first line  second paragraph - item";

    /// Where `LINES` stands in `rows`, each line under the bar.
    fn lines_at(rows: &[String]) -> Vec<usize> {
        let quoted: Vec<String> = ["first line", "", "second paragraph", "- item"]
            .iter()
            .map(|line| format!("{BAR}{line}").trim_end().to_string())
            .collect();
        (0..rows.len())
            .filter(|&at| rows[at..].starts_with(&quoted))
            .collect()
    }

    #[test]
    fn a_message_and_a_question_keep_their_lines_in_the_pane_and_one_row_in_the_list() {
        let docs = RowKey::Received(MessageId::new("m-docs"));
        let view = fixtures::view_with(|view| {
            for received in &mut view.received {
                received.text = LINES.to_string();
            }
            for request in &mut view.requests {
                if let RequestKind::Question {
                    text,
                    envoy_question,
                } = &mut request.kind
                {
                    *text = LINES.to_string();
                    *envoy_question = LINES.to_string();
                }
            }
        });
        for key in [&docs, &needs_you()] {
            let rows = rows(&drawn(&view, key));
            assert_eq!(lines_at(&rows).len(), 1, "{key:?}: {rows:#?}");
            let row = items(&view)
                .into_iter()
                .find(|item| item.key == *key)
                .expect("the item has a row");
            assert_eq!(row.text, ONE_ROW);
        }
    }

    #[test]
    fn the_open_steer_highlighted_in_the_list_at_80x24() {
        let mut harness = open_on(80, 24, fixtures::steer_view());
        select(state_of(&mut harness), &needs_you());
        let screen = harness.draw();
        for essential in ["Rebase parser-fix", "handed to your model", "v/1-3"] {
            assert!(screen.contains(essential), "{essential}: {screen}");
        }
        insta::assert_snapshot!("inbox_steer_list_80x24", screen);
    }

    /// The open steer on a tree trimmed to the mockup's rows, so the
    /// conformance check compares like with like.
    #[test]
    fn the_steer_mockup_snapshots() {
        let mut view = fixtures::steer_view();
        view.received
            .retain(|received| !["m-docs", "m-rel", "m-bul"].contains(&received.id.as_str()));
        view.requests
            .retain(|request| !matches!(request.key, RequestKey::Knock(_)));
        let mut harness = open_on(120, 36, view);
        select(state_of(&mut harness), &needs_you());
        insta::assert_snapshot!("inbox_steer_mockup_120x36", harness.draw());
        insta::assert_snapshot!(
            "inbox_steer_mockup_tokens_120x36",
            token_screen(&mut harness, 120, 36)
        );
    }

    /// The pane `key` opens on `view`, drawn as wide as beside the list on
    /// a 120-column screen, in a theme that tells the tones apart.
    fn drawn(view: &MeshView, key: &RowKey) -> Buffer {
        drawn_at(58, view, key)
    }

    fn drawn_at(width: u16, view: &MeshView, key: &RowKey) -> Buffer {
        draw(&mut pane_of(view, key), Rect::new(0, 0, width, 30))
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

    /// Where said words start: past the pane's margin and the bar.
    const SAID_X: u16 = 3;

    /// The buffer's rows without the margins around them.
    fn rows(buf: &Buffer) -> Vec<String> {
        let area = buf.area;
        (0..area.height)
            .map(|y| {
                let row: String = (0..area.width).map(|x| buf[(x, y)].symbol()).collect();
                row.trim().to_string()
            })
            .collect()
    }

    fn row_starting(rows: &[String], lead: &str) -> String {
        rows.iter()
            .find(|row| row.starts_with(lead))
            .unwrap_or_else(|| panic!("no row starts with {lead}: {rows:#?}"))
            .clone()
    }

    /// The said rows, each with whether its words are in the envoy's colour.
    fn said_rows(buf: &Buffer) -> Vec<(String, bool)> {
        let envoy = Theme::fallback(false).thread_completed.fg;
        rows(buf)
            .into_iter()
            .enumerate()
            .filter(|(_, row)| row.starts_with(BAR.trim_end()))
            .map(|(y, row)| {
                let y = u16::try_from(y).unwrap();
                (row, Some(buf[(SAID_X, y)].fg) == envoy)
            })
            .collect()
    }

    #[test]
    fn an_envoy_reply_shows_the_peer_then_the_envoy_in_its_own_voice() {
        let buf = drawn(&fixtures::view(), &envoy_replied());
        let rows = rows(&buf);
        assert!(rows[0].starts_with('?'), "{rows:#?}");
        assert!(rows[0].ends_with("6 min ago"), "{rows:#?}");
        let from = row_starting(&rows, "From");
        assert!(from.contains("ephemeris (Maki)"), "{from}");
        assert!(from.contains("a71c04d2"), "{from}");
        assert!(row_starting(&rows, "To").contains("parser-fix"));
        row_starting(&rows, "Status");
        row_starting(&rows, "▸ Details"); // debris-exempt: the closed mark is drawn

        let said = said_rows(&buf);
        let (peer, envoy): (Vec<_>, Vec<_>) = said.iter().partition(|(_, voice)| !voice);
        assert!(peer[0].0.contains("Maki (ephemeris)"), "{said:#?}");
        assert!(
            peer.iter().any(|(row, _)| row.contains("Are you touching")),
            "{said:#?}"
        );
        assert!(
            envoy.iter().any(|(row, _)| row.contains("Not today")),
            "{said:#?}"
        );
        let first_envoy = said.iter().position(|(_, voice)| *voice).unwrap();
        assert!(said[..first_envoy].iter().all(|(_, voice)| !voice));
        assert!(
            rows.iter()
                .any(|row| !row.starts_with(BAR.trim_end()) && row.contains(glyphs::MODEL_UNREAD))
        );
    }

    #[test]
    fn a_message_the_model_has_read_carries_no_unread_note() {
        let view = fixtures::view_with(|view| {
            for received in &mut view.received {
                received.model_unread = false;
                received.envoy_reply = None;
            }
        });
        let buf = drawn(&view, &envoy_replied());
        let rows = rows(&buf);
        assert!(
            !rows.iter().any(|row| row.contains(glyphs::MODEL_UNREAD)),
            "{rows:#?}"
        );
        assert!(said_rows(&buf).iter().all(|(_, voice)| !voice));
    }

    /// A pane as narrow as beside the list on a 100-column screen wraps
    /// what was said instead of cutting it.
    #[test]
    fn said_text_wraps_to_a_narrow_pane() {
        let words = "one two three four five six seven eight nine ten eleven twelve end";
        let view = fixtures::view_with(|view| {
            for received in &mut view.received {
                received.text = words.to_string();
                received.envoy_reply = None;
            }
        });
        let said: Vec<String> = said_rows(&drawn_at(40, &view, &envoy_replied()))
            .into_iter()
            .map(|(row, _)| row)
            .collect();
        let peer = said[1..]
            .iter()
            .map(|row| row.trim_start_matches(BAR.trim_end()).trim())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(said.len() > 2, "{said:#?}");
        assert_eq!(peer, words, "{said:#?}");
    }

    #[test]
    fn a_question_for_the_user_shows_who_waits_and_what_the_envoy_told_them() {
        let buf = drawn(&fixtures::view(), &needs_you());
        let rows = rows(&buf);
        assert!(rows[0].starts_with('?'), "{rows:#?}");
        assert!(rows[0].ends_with("2 min ago"), "{rows:#?}");
        assert!(row_starting(&rows, "From").contains("ephemeris (Maki)"));
        assert!(row_starting(&rows, "Question").contains("q3"));
        assert!(row_starting(&rows, "Waiting").contains("Maki"));
        row_starting(&rows, "▸ Details"); // debris-exempt: the closed mark is drawn

        let said = said_rows(&buf);
        assert!(
            said.iter()
                .any(|(row, voice)| !voice && row.contains("Should I rebase")),
            "{said:#?}"
        );
        assert!(
            said.iter()
                .any(|(row, voice)| *voice && row.contains("Maki")),
            "{said:#?}"
        );
    }

    fn steer_row(view: &MeshView) -> Item {
        items(view)
            .into_iter()
            .find(|item| item.key == needs_you())
            .expect("the steer has a row")
    }

    /// The fixture's steer with steering turned off one way or another, or
    /// with the model no longer holding it.
    fn fallen_back() -> [MeshView; 3] {
        let mut disabled = fixtures::steer_view();
        disabled.steering.enabled = false;
        let mut switched_off = fixtures::steer_view();
        switched_off.steering.session.switch_on = false;
        let mut left = fixtures::steer_view();
        for request in &mut left.requests {
            request.steer = None;
        }
        [disabled, switched_off, left]
    }

    #[test]
    fn a_steer_the_model_holds_is_a_plain_row_tagged_with_its_progress() {
        let row = steer_row(&fixtures::steer_view());
        assert_eq!(row.tone, Tone::Text);
        assert_eq!(row.tag, Some(("handed to your model", Tone::Delegated)));

        let theme = Theme::fallback(false);
        let attention = tone_style(Tone::Attention, &theme);
        assert_ne!(tone_style(Tone::Delegated, &theme), attention);
        assert!(
            !tone_style(Tone::Delegated, &theme)
                .add_modifier
                .contains(Modifier::BOLD)
        );
    }

    #[test]
    fn a_steer_that_falls_back_to_the_user_needs_them_again() {
        for view in fallen_back() {
            let row = steer_row(&view);
            assert_eq!(row.tone, Tone::Attention);
            assert_eq!(row.tag, Some(("needs you", Tone::Attention)));
        }
    }

    /// The open steer's row as drawn: the kind mark as orange as a question
    /// waiting on the user, the words plain and only the progress accent.
    #[test]
    fn an_open_steers_row_draws_its_mark_orange_and_its_words_plain() {
        let view = fixtures::steer_view();
        let tree = super::super::super::tree::build(&view, &SPEC, fixtures::now());
        let row = tree.row(tree.position(&needs_you()).unwrap());
        let pieces: Vec<(String, Tone)> = row
            .segments(false)
            .into_iter()
            .filter(|(text, _)| !text.trim().is_empty())
            .collect();
        assert_eq!(pieces[1], ("?".to_string(), Tone::Attention));
        assert_eq!(pieces[2].1, Tone::Text);
        assert_eq!(
            row.tag
                .iter()
                .find(|(text, _)| text == "handed to your model"),
            Some(&("handed to your model".to_string(), Tone::Delegated))
        );
    }

    #[test]
    fn a_steer_the_model_holds_says_so_in_the_pane() {
        let theme = Theme::fallback(false);
        let buf = drawn(&fixtures::steer_view(), &needs_you());
        let rows = rows(&buf);
        assert!(rows[0].starts_with("? Handed to your model"), "{rows:#?}");
        let title = buf
            .content()
            .iter()
            .find(|cell| cell.symbol() == "H")
            .unwrap();
        assert_eq!(Some(title.fg), tone_style(Tone::Kind, &theme).fg);
        assert_ne!(Some(title.fg), tone_style(Tone::Attention, &theme).fg);
        assert!(title.modifier.contains(Modifier::BOLD));
        assert_eq!(
            row_starting(&rows, "Steering"),
            format!("Steering   Handed to your model{SEPARATOR}not answered yet")
        );
        let y = u16::try_from(
            rows.iter()
                .position(|row| row.starts_with("Steering"))
                .unwrap(),
        )
        .unwrap();
        let cell = |word: &str| {
            let x = (0..buf.area.width)
                .find(|&x| {
                    word.chars().enumerate().all(|(at, c)| {
                        let x = x + u16::try_from(at).unwrap();
                        x < buf.area.width && buf[(x, y)].symbol() == c.to_string()
                    })
                })
                .unwrap_or_else(|| panic!("no {word} on the Steering row"));
            buf[(x, y)].clone()
        };
        let accent = tone_style(Tone::Kind, &theme).add_modifier(Modifier::BOLD);
        let handed = cell("Handed");
        assert_eq!(Some(handed.fg), accent.fg);
        assert!(handed.modifier.contains(Modifier::BOLD));
        assert_eq!(
            Some(cell("not answered").fg),
            tone_style(Tone::Faded, &theme).fg
        );
        assert!(row_starting(&rows, "Maki").contains("was told you will answer"));
        assert!(
            !rows.iter().any(|row| row.starts_with("Waiting")),
            "{rows:#?}"
        );
        let text = rows.join(" ");
        assert!(text.contains("Maki may steer you"), "{rows:#?}");
        assert!(text.contains("Answering it yourself"), "{rows:#?}");
        assert!(!text.contains("Nothing more is sent"), "{rows:#?}");
    }

    #[test]
    fn a_long_steer_question_wraps_in_the_pane_with_every_word_kept() {
        let words: Vec<String> = (1..=30).map(|n| format!("word{n}")).collect();
        let question = words.join(" ");
        let mut view = fixtures::steer_view();
        for request in &mut view.requests {
            if request.key == RequestKey::Inbound(MessageId::new("q3"))
                && let RequestKind::Question { text, .. } = &mut request.kind
            {
                *text = question.clone();
            }
        }
        let buf = draw(&mut pane_of(&view, &needs_you()), Rect::new(0, 0, 58, 40));
        let said: Vec<String> = said_rows(&buf)
            .into_iter()
            .filter(|(_, voice)| !voice)
            .map(|(row, _)| row.trim_start_matches(BAR.trim_end()).trim().to_string())
            .collect();
        assert!(said.len() > 3, "{said:#?}");
        assert_eq!(said[1..].join(" "), question, "{said:#?}");
    }

    #[test]
    fn a_steer_that_falls_back_to_the_user_keeps_the_question_pane() {
        let plain = rows(&drawn(&fixtures::view(), &needs_you()));
        for view in fallen_back() {
            assert_eq!(rows(&drawn(&view, &needs_you())), plain);
        }
    }

    #[test]
    fn a_and_x_on_an_open_steer_open_the_answer_dialog_as_on_any_question() {
        let views = std::iter::once(fixtures::steer_view()).chain(fallen_back());
        for (at, view) in views.enumerate() {
            for (key, highlight) in [('a', 0), ('x', 2)] {
                let mut state = loaded(view.clone());
                select(&mut state, &needs_you());
                assert!(
                    matches!(state.on_key(PopupKey::Act(key), &CX), PopupOutcome::None),
                    "view {at} key {key}"
                );
                assert_eq!(
                    answer_highlight(&state),
                    Some(highlight),
                    "view {at} key {key}"
                );
            }
        }
    }

    #[test]
    fn a_steers_peer_text_never_reaches_the_row_or_pane_unescaped() {
        let mut view = fixtures::steer_view();
        for request in &mut view.requests {
            if let RequestKind::Question {
                text,
                envoy_question,
            } = &mut request.kind
            {
                text.push_str(INJECTED);
                envoy_question.push_str(INJECTED);
            }
        }
        let row = steer_row(&view);
        assert_eq!(row.tone, Tone::Text);
        assert!(!row.text.chars().any(char::is_control), "{:?}", row.text);
        let buf = drawn(&view, &needs_you());
        assert!(rows(&buf)[0].starts_with("? Handed"));
        for cell in buf.content() {
            assert!(
                !cell.symbol().chars().any(char::is_control),
                "{:?}",
                rows(&buf)
            );
        }
    }

    #[test]
    fn only_messages_and_questions_have_a_reading_pane() {
        let view = fixtures::view();
        for key in [
            RowKey::Request(RequestKey::Inbound(MessageId::new("fr"))),
            RowKey::Request(RequestKey::Knock(fixtures::session_id("build-bot"))),
            RowKey::Session(fixtures::session_id("ephemeris")),
        ] {
            let target = Target {
                key: Some(&key),
                view: &view,
                now: fixtures::now(),
            };
            assert!(detail(&target, &|_| Style::new()).is_none(), "{key:?}");
        }
    }

    #[test]
    fn peer_text_never_reaches_the_pane_unescaped() {
        let ci = MessageId::new(&format!("m-ci{INJECTED}"));
        let q3 = MessageId::new(&format!("q3{INJECTED}"));
        let view = fixtures::view_with(|view| {
            for person in &mut view.people {
                person.name.push_str(INJECTED);
                for session in &mut person.sessions {
                    session.name.push_str(INJECTED);
                }
            }
            if let Some(this) = &mut view.me.this {
                this.name.push_str(INJECTED);
            }
            for received in &mut view.received {
                if received.id == MessageId::new("m-ci") {
                    received.id = ci.clone();
                }
                received.text.push_str(INJECTED);
                if let Some(reply) = &mut received.envoy_reply {
                    reply.push_str(INJECTED);
                }
            }
            for request in &mut view.requests {
                if request.key == RequestKey::Inbound(MessageId::new("q3")) {
                    request.key = RequestKey::Inbound(q3.clone());
                }
                if let RequestKind::Question { text, .. } = &mut request.kind {
                    text.push_str(INJECTED);
                }
            }
        });
        for key in [
            RowKey::Received(ci.clone()),
            RowKey::Request(RequestKey::Inbound(q3.clone())),
        ] {
            let mut pane = pane_of(&view, &key);
            assert!(pane.toggle(), "{key:?}: the details open");
            let buf = draw(&mut pane, Rect::new(0, 0, 58, 30));
            let rows = rows(&buf);
            assert!(
                rows.iter().any(|row| row.contains("Session")),
                "{key:?}: {rows:#?}"
            );
            for cell in buf.content() {
                assert!(
                    !cell.symbol().chars().any(char::is_control),
                    "{key:?}: {:?}",
                    rows
                );
            }
        }
    }

    /// A pane as short as on an 80x24 screen keeps From and the start of
    /// what was said, leaving out the facts under From.
    #[test]
    fn a_short_pane_shows_the_start_of_what_was_said() {
        let view = fixtures::view();
        for (key, first_words, fact) in [
            (envoy_replied(), "Are you touching", "Status"),
            (needs_you(), "Should I rebase", "Waiting"),
        ] {
            let buf = draw(&mut pane_of(&view, &key), Rect::new(0, 0, 78, 10));
            let rows = rows(&buf);
            row_starting(&rows, "From");
            assert!(
                rows.iter().any(|row| row.contains(first_words)),
                "{key:?}: {rows:#?}"
            );
            assert!(
                !rows.iter().any(|row| row.starts_with(fact)),
                "{key:?}: {rows:#?}"
            );
        }
    }

    #[test]
    fn enter_on_a_received_message_at_80x24_shows_its_first_words() {
        let mut harness = open_on(80, 24, fixtures::view());
        select(state_of(&mut harness), &envoy_replied());
        press(&mut harness, KeyCode::Enter);
        let screen = harness.draw();
        assert!(screen.contains("Are you touching"), "{screen}");
    }

    /// In the Inbox a question is read, not answered: Enter gives the pane
    /// the keys, and the footer's `c` still fills the composer from there.
    #[test]
    fn enter_on_a_question_reads_it_in_the_pane() {
        for (width, height) in [(80, 24), (120, 36)] {
            let mut harness = open_on(width, height, fixtures::view());
            select(state_of(&mut harness), &needs_you());
            press(&mut harness, KeyCode::Enter);
            let screen = harness.draw();
            let state = state_of(&mut harness);
            assert!(state.modal.is_none(), "{width}x{height}");
            assert_eq!(state.pane(), PopupPane::Detail, "{width}x{height}");
            assert!(screen.contains("Should I rebase"), "{screen}");
            assert!(screen.contains("Esc back to the list"), "{screen}");
            assert!(
                matches!(
                    state.on_key(PopupKey::Act('c'), &CX),
                    PopupOutcome::ToComposer(_)
                ),
                "{width}x{height}"
            );
        }
    }

    /// The jobs Enter and `m` hand back, run against a real inbox: the
    /// user has nothing new afterwards, and the assistant has not read a word.
    #[tokio::test]
    async fn the_read_mark_moves_the_users_mark_and_leaves_the_assistants() {
        let view = fixtures::view();
        let key = envoy_replied();
        let target = Target {
            key: Some(&key),
            view: &view,
            now: fixtures::now(),
        };
        let Some(Enter::Run(on_enter)) = on_enter(&target) else {
            panic!("Enter on an unread message runs the read mark");
        };
        let mark = actions().iter().find(|spec| spec.key == "m").unwrap();
        let action = (mark.job)(&target).expect("the read mark has a job");

        for (name, job) in [("Enter", on_enter), ("m", action)] {
            let app = AppState::test_with(|_| {});
            for id in ["m1", "m2"] {
                deliver_test_message(&app, id);
            }
            let inbox = app.mesh.peer_inbox();
            assert_eq!(inbox.human_view().unseen, 2, "{name}");
            let abort = create_abort_signal();
            let cx = CoreCx {
                app: &app,
                abort: &abort,
                prompter: &ScriptedPrompter::refusing(),
            };

            job(cx).await.unwrap();

            let after = inbox.human_view();
            assert_eq!((after.shown, after.unseen), (2, 0), "{name}");
            assert_eq!(inbox.read_for_model().0.len(), 2, "{name}");
        }
    }

    /// Enter on an unread message reads it quietly: its job prints and says
    /// nothing, so no banner covers the pane, which still shows the message.
    #[test]
    fn enter_on_an_unread_message_marks_it_read_without_a_banner() {
        let mut harness = open_on(120, 36, fixtures::view());
        select(state_of(&mut harness), &envoy_replied());
        harness.draw();
        let PopupOutcome::Run(PopupJob::Core(job)) =
            state_of(&mut harness).on_key(PopupKey::Enter, &CX)
        else {
            panic!("Enter on an unread message runs no core");
        };
        let app = AppState::test_with(|_| {});
        deliver_test_message(&app, "m1");
        let abort = create_abort_signal();
        let (printed, outcome) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(capture_core(job(CoreCx {
                app: &app,
                abort: &abort,
                prompter: &ScriptedPrompter::refusing(),
            })));
        let outcome = outcome.unwrap();
        assert_eq!(printed, "");
        assert_eq!(outcome.text, Default::default());
        assert!(outcome.warnings.is_empty());
        assert_eq!(app.mesh.peer_inbox().human_view().unseen, 0);
        assert_eq!(app.mesh.peer_inbox().read_for_model().0.len(), 1);

        let state = state_of(&mut harness);
        state.on_result(RunResult {
            output: printed,
            error: None,
            cancelled: false,
        });
        assert!(state.banner.is_none());
        assert_eq!(state.pane(), PopupPane::Detail);
        let screen = harness.draw();
        assert!(screen.contains("Are you touching"), "{screen}");
    }

    /// `n` on a question writes to the session that asked it.
    #[test]
    fn n_on_a_question_addresses_the_asker() {
        let view = fixtures::view();
        let asker = view
            .request(&RequestKey::Inbound(MessageId::new("q3")))
            .unwrap()
            .from
            .clone();
        let mut harness = open_on(120, 36, view);
        select(state_of(&mut harness), &needs_you());
        press(&mut harness, KeyCode::Char('n'));
        press(&mut harness, KeyCode::Enter);
        let state = state_of(&mut harness);
        let open = state.modal.as_deref().expect("the message form is open");
        assert_eq!(
            compose::addressed_to(open),
            Some(asker.as_str().to_string())
        );
    }

    #[tokio::test]
    async fn the_clear_asks_first_and_clears_only_on_a_yes() {
        let view = fixtures::view();
        let key = envoy_replied();
        let target = Target {
            key: Some(&key),
            view: &view,
            now: fixtures::now(),
        };
        let spec = actions()
            .iter()
            .find(|spec| spec.key == "x" && spec.danger)
            .unwrap();
        let cases = [
            ("no", 2, vec![PromptAnswer::Confirmed(false)], 2),
            ("yes", 2, vec![PromptAnswer::Confirmed(true)], 0),
            ("empty", 0, Vec::new(), 0),
        ];
        for (name, delivered, answers, shown) in cases {
            let app = AppState::test_with(|_| {});
            for id in ["m1", "m2"].into_iter().take(delivered) {
                deliver_test_message(&app, id);
            }
            let inbox = app.mesh.peer_inbox();
            let asks = answers.len();
            let prompter = ScriptedPrompter::new(answers);
            let abort = create_abort_signal();
            let cx = CoreCx {
                app: &app,
                abort: &abort,
                prompter: &prompter,
            };
            let job = (spec.job)(&target).expect("the clear has a job");

            let outcome = job(cx).await.unwrap();

            assert!(!outcome.text.plain().is_empty(), "{name}");
            assert!(outcome.warnings.is_empty(), "{name}");
            assert_eq!(inbox.human_view().shown, shown, "{name}");
            assert_eq!(prompter.requests().len(), asks, "{name}");
        }
    }

    #[test]
    fn enter_on_a_message_already_read_only_gives_the_pane_the_keys() {
        let seen = fixtures::view_with(|view| {
            for received in &mut view.received {
                received.new = false;
            }
        });
        let key = envoy_replied();
        let target = Target {
            key: Some(&key),
            view: &seen,
            now: fixtures::now(),
        };
        assert!(on_enter(&target).is_none());

        let mut harness = open_on(120, 36, seen);
        let state = state_of(&mut harness);
        select(state, &key);
        assert!(matches!(
            state.on_key(PopupKey::Enter, &CX),
            PopupOutcome::None
        ));
        assert_eq!(state.pane(), PopupPane::Detail);
    }

    /// The 80-column hint row has no room for `? keys`; the key still works.
    #[test]
    fn the_question_mark_opens_the_key_help_at_80x24() {
        let mut harness = open_on(80, 24, fixtures::view());
        press(&mut harness, KeyCode::Char('?'));
        assert!(matches!(
            harness.app.overlay_kind(),
            Some(OverlayKind::Help)
        ));
    }

    /// Every chord the pop-up rows of `?` name, and every Inbox action key,
    /// pressed on a fresh Inbox with a received message highlighted.
    #[test]
    fn every_key_the_key_help_lists_works_on_the_inbox() {
        let mut harness = open_on(120, 36, fixtures::view());
        press(&mut harness, KeyCode::Char('?'));
        assert!(matches!(
            harness.app.overlay_kind(),
            Some(OverlayKind::Help)
        ));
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
        let leaf = envoy_replied();
        for chord in chords {
            let mut harness = open_on(120, 36, fixtures::view());
            select(state_of(&mut harness), &leaf);
            harness.draw();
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
                "1-9" => (KeyCode::Char('2'), plain, None),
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
                    assert!(harness.app.composer_text().starts_with(".mesh "), "{chord}");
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
                    assert!(runs, "{chord}");
                    assert_eq!(state.pane(), PopupPane::Detail, "{chord}");
                }
                "Space" => assert!(state.menu, "{chord}"),
                "/" => assert_eq!(state.pane(), PopupPane::Filter, "{chord}"),
                "v" | "1-9" => assert_eq!(state.tab, Tab::Sent, "{chord}"),
                "r" => {
                    assert!(command.is_none(), "{chord}");
                    assert_eq!(state.pane(), PopupPane::List, "{chord}");
                    assert_eq!(highlighted.as_ref(), Some(&leaf), "{chord}");
                }
                "s" | "m" => assert!(runs, "{chord}"),
                "x" => {
                    assert!(runs, "{chord}");
                    assert!(state.modal.is_none(), "{chord}");
                    let clear = actions()
                        .iter()
                        .find(|spec| spec.key == "x" && spec.danger)
                        .unwrap();
                    assert!(clear.core_confirms, "{chord}");
                    let mut harness = open_on(120, 36, fixtures::view());
                    select(state_of(&mut harness), &needs_you());
                    send(&mut harness, code, modifiers);
                    let state = state_of(&mut harness);
                    assert_eq!(answer_highlight(state), Some(2), "{chord}");
                }
                "a" => {
                    assert!(!runs && state.modal.is_none(), "{chord}");
                    let mut harness = open_on(120, 36, fixtures::view());
                    select(state_of(&mut harness), &needs_you());
                    send(&mut harness, code, modifiers);
                    let state = state_of(&mut harness);
                    assert_eq!(answer_highlight(state), Some(0), "{chord}");
                }
                "n" => assert!(
                    state.modal.as_ref().is_some_and(
                        |open| open.kind == super::super::super::dialogs::Modal::Compose
                    ),
                    "{chord}"
                ),
                key => panic!("nothing checks what {key} does"),
            }
        }
    }

    /// The pane's hint to take the keys goes once it has them, beside the
    /// list or in its place.
    #[test]
    fn the_focus_hint_leaves_the_footer_once_the_pane_has_the_keys() {
        for (width, height) in [(120, 36), (80, 24)] {
            let mut harness = open_on(width, height, fixtures::view());
            select(state_of(&mut harness), &envoy_replied());
            let before = harness.draw();
            if width == 120 {
                assert!(before.contains("Enter focus to scroll"), "{before}");
            }
            press(&mut harness, KeyCode::Right);
            let after = harness.draw();
            assert_eq!(state_of(&mut harness).pane(), PopupPane::Detail);
            assert!(!after.contains("Enter focus to scroll"), "{after}");
            assert!(after.contains("d details"), "{after}");
        }
    }

    #[test]
    fn every_action_key_runs_its_core_without_the_areas_question() {
        let keys: Vec<&str> = actions().iter().map(|spec| spec.key).collect();
        assert_eq!(keys, ["a", "s", "m", "x", "x", "n"]);
        for spec in actions().iter().filter(|spec| spec.opens.is_none()) {
            let mut state = loaded(fixtures::view());
            select(&mut state, &envoy_replied());
            let key = spec.key.chars().next().unwrap();
            assert!(
                matches!(
                    state.on_key(PopupKey::Act(key), &CX),
                    PopupOutcome::Run(PopupJob::Core(_))
                ),
                "{key}"
            );
            assert!(state.modal.is_none(), "{key}");
        }
        let clear = actions()
            .iter()
            .find(|spec| spec.key == "x" && spec.danger)
            .unwrap();
        assert!(clear.danger && clear.core_confirms);
    }

    #[test]
    fn the_read_mark_and_clear_say_why_they_do_not_apply() {
        let spec = |key: &str| actions().iter().find(|spec| spec.key == key).unwrap();
        let applies = |key: &str, view: &MeshView, row: &RowKey| {
            let target = Target {
                key: Some(row),
                view,
                now: fixtures::now(),
            };
            (spec(key).applies)(&target, &CX)
        };
        let view = fixtures::view();
        assert_eq!(applies("m", &view, &envoy_replied()), Ok(()));
        for row in [
            needs_you(),
            RowKey::Session(fixtures::session_id("ephemeris")),
        ] {
            assert!(applies("m", &view, &row).is_err(), "{row:?}");
        }
        let seen = fixtures::view_with(|view| {
            for received in &mut view.received {
                received.new = false;
            }
        });
        assert!(applies("m", &seen, &envoy_replied()).is_err());
        let empty = fixtures::view_with(|view| view.received.clear());
        assert_eq!(applies("x", &empty, &needs_you()), Ok(()));
        let nothing = fixtures::view_with(|view| {
            view.received.clear();
            view.requests
                .retain(|request| !matches!(request.kind, RequestKind::Question { .. }));
        });
        assert!(applies("x", &nothing, &envoy_replied()).is_err());
        assert_eq!(applies("x", &view, &needs_you()), Ok(()));
        assert_eq!(applies("s", &empty, &needs_you()), Ok(()));

        let mut state = loaded(fixtures::view());
        select(&mut state, &needs_you());
        assert!(matches!(
            state.on_key(PopupKey::Act('m'), &CX),
            PopupOutcome::None
        ));
    }

    /// Each command line is the usage of a `.mesh` verb, its arguments among
    /// the words that usage takes.
    #[test]
    fn each_command_is_spelled_as_its_verbs_usage() {
        let view = MeshView::default();
        let target = Target {
            key: None,
            view: &view,
            now: fixtures::now(),
        };
        for spec in actions() {
            let line = (spec.command)(&target).expect("each action names its command");
            let verb = COMMANDS
                .iter()
                .find(|verb| line.starts_with(&format!(".mesh {} {}", verb.group, verb.verb)))
                .unwrap_or_else(|| panic!("no verb runs {line}"));
            let head = format!(".mesh {} {}", verb.group, verb.verb);
            for word in line[head.len()..].split_whitespace() {
                assert!(verb.usage.contains(word), "{line}: {}", verb.usage);
            }
        }
    }

    #[test]
    fn each_question_footer_entry_names_an_inbox_action_or_the_composer() {
        for entry in QUESTION_FOOTER {
            let named = ACTIONS
                .iter()
                .any(|spec| format!("{} {}", spec.key, spec.label) == *entry);
            assert!(named || *entry == "c command to composer", "{entry}");
        }
    }
}
