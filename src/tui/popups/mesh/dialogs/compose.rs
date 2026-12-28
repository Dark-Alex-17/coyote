//! The dialogs that write a message: what kind of message, the form that
//! writes it, and the ways forward when the session it is for is not
//! trusted.

use super::super::actions::{ActionSpec, Target};
use super::super::glyphs;
use super::super::tree::{RowKey, Segment, Tone, printable};
use super::super::view::{
    MeshView, NoticeText, Person, Presence, Session, SessionId, Standing, TrustStore,
};
use super::super::{styled, tone_style};
use super::{Answer, Body, DialogSpec, Modal, Next, OpenModal};
use crate::events::Origin;
use crate::prompt::{PromptAction, PromptAnswer, PromptRequest};
use crate::repl::mesh::{
    Ask, Confirmation, CoreCx, CoreOutcome, MESH_OFF, ask_core, asked_consent, broadcast_confirm,
    broadcast_core, confirmed, message_core, prepare_message, trust_session_confirm,
    trust_session_core, trust_user_confirm, trust_user_core,
};
use crate::tui::popups::PopupOutcome;
use crate::tui::popups::kit::actions::command_line;
use crate::tui::popups::kit::dialog::{Dialog, DialogOption};
use crate::tui::popups::kit::form::{Field, FormDialog, FormState, PickRows, Value};
use crate::tui::popups::kit::frame::HintLadder;
use crate::tui::popups::run::{CoreJob, core_job};
use crate::tui::theme::Theme;
use anyhow::{Result, anyhow};
use ratatui::text::{Line, Span};
use std::sync::Arc;

pub(super) static SPEC: DialogSpec = DialogSpec { actions, on_answer };

pub(super) static UNTRUSTED: DialogSpec = DialogSpec {
    actions,
    on_answer: on_offer,
};

const CHOOSE: &str = "↑↓ choose"; // debris-exempt: the arrows are the keys
const KIND_HINTS: HintLadder = &[&[CHOOSE, "Enter next", "Esc cancel"]];
const FORM_HINTS: HintLadder = &[&["Ctrl+S send", "Tab next field", "Esc cancel"]];
const PICK_KEYS: HintLadder = &[
    &[
        "↑↓ pick", // debris-exempt: the arrows are the keys
        "Enter choose",
        "Tab next field",
        "Ctrl+S send",
        "Esc cancel",
    ],
    &["Enter choose", "Ctrl+S send", "Esc cancel"],
];
const OFFER_HINTS: HintLadder = &[
    &[CHOOSE, "Enter select", "c command to composer", "Esc back"],
    &["Enter select", "c command to composer", "Esc back"],
];
/// The kind choice's options, in order.
const TO_ONE: usize = 0;
const TO_ALL: usize = 1;
/// The ways forward from a session that is not trusted, in order.
const TRUST_SESSION: usize = 0;
const TRUST_USER: usize = 1;
const ASK: usize = 2;
/// The offers' lines are the commands and the reasons behind them.
const OFFERS_WIDTH: u16 = 86;
const TO: &str = "To";
const MESSAGE: &str = "Message";
const TRUST_SESSION_LINE: &str = ".mesh access trust session";
const TRUST_USER_LINE: &str = ".mesh access trust user";
const ASK_LINE: &str = ".mesh access ask";
const ASK_LABEL: &str = "Ask them to trust you, with an optional intro…"; // debris-exempt: the ellipsis is drawn
/// The offer only shows where the intro goes: it is asked for once chosen.
const INTRO_TO_WRITE: &str = " --intro \"…\""; // debris-exempt: the ellipsis is drawn
const INTRO_QUESTION: &str = "Intro for them (optional):";
/// The standings a message can go to, in the order the To field lists them.
const STANDINGS: [Standing; 4] = [
    Standing::Me,
    Standing::Trusted,
    Standing::Known,
    Standing::Untrusted,
];

pub(crate) fn actions() -> &'static [ActionSpec] {
    &[]
}

/// What kind of message to write: to one session or to every one the user
/// trusts. Writing to one starts on the sender of the highlighted message.
pub(crate) fn open(_target: &Target<'_>) -> OpenModal {
    let option = |label: &str| DialogOption {
        label: label.to_string(),
        danger: false,
    };
    let dialog = Dialog::new(
        Modal::Compose.title(),
        vec!["What do you want to send?".to_string()],
        vec![
            option("A message to one session"),
            option("A broadcast to every session you trust"),
        ],
        KIND_HINTS,
    )
    .menu()
    .detail(
        TO_ONE,
        "Their envoy may answer for them; replies land in Inbox",
    )
    .detail(
        TO_ALL,
        "Goes to each trusted session online now; no replies",
    );
    OpenModal {
        kind: Modal::Compose,
        body: Body::Choice(dialog),
        on_yes: None,
        row: None,
    }
}

fn on_answer(answer: Answer, target: &Target<'_>, _aside: Option<Box<OpenModal>>) -> Next {
    let view = target.view;
    match answer {
        Answer::Chose(TO_ONE) => Next::open(message_form(view, sender(target))),
        Answer::Chose(TO_ALL) => Next::open(broadcast_form()),
        Answer::Submitted(form) => submitted(form, view),
        Answer::Picked(form) => match recipient(&form.state, view) {
            Some((person, session)) if !trusted(session) => offers(form, person, session),
            _ => Next::open(writing(form)),
        },
        Answer::Chose(_) | Answer::Typed(_) | Answer::Command(_) | Answer::Dismissed => {
            Next::outcome(PopupOutcome::None)
        }
    }
}

/// The session the highlighted message or request came from.
pub(crate) fn sender<'a>(target: &Target<'a>) -> Option<&'a SessionId> {
    match target.key {
        Some(RowKey::Received(id)) => target
            .view
            .received
            .iter()
            .find(|received| received.id == *id)
            .map(|received| &received.from),
        Some(RowKey::Request(key)) => target.view.request(key).map(|request| &request.from),
        _ => None,
    }
}

pub(in crate::tui::popups::mesh) fn message_form(
    view: &MeshView,
    to: Option<&SessionId>,
) -> OpenModal {
    let to_field = Field::pick(TO, Box::new(recipients(view)), to.map(SessionId::as_str))
        .required()
        .placeholder("type to search")
        .keys(PICK_KEYS);
    let mut state = FormState::new(vec![to_field, Field::lines(MESSAGE, "").required()]);
    if to.is_some() {
        state = state.focused(MESSAGE);
    }
    writing(Box::new(FormDialog::new(
        Modal::Compose.title(),
        "to one session",
        state,
        FORM_HINTS,
    )))
}

fn broadcast_form() -> OpenModal {
    let state = FormState::new(vec![Field::lines(MESSAGE, "").required()]);
    writing(Box::new(FormDialog::new(
        Modal::Compose.title(),
        "to every session you trust",
        state,
        FORM_HINTS,
    )))
}

/// The session the open message form is addressed to; `None` while its To
/// field is empty or no message form is open.
#[cfg(test)]
pub(in crate::tui::popups::mesh) fn addressed_to(open: &OpenModal) -> Option<String> {
    match (&open.kind, &open.body) {
        (Modal::Compose, Body::Form(dialog)) => match dialog.state.value(TO) {
            Some(Value::Text(key)) if !key.is_empty() => Some(key),
            _ => None,
        },
        _ => None,
    }
}

/// The form open for writing, which a yes to a question asked over it
/// leaves open.
fn writing(form: Box<FormDialog>) -> OpenModal {
    OpenModal {
        kind: Modal::Compose,
        body: Body::Form(form),
        on_yes: None,
        row: None,
    }
}

/// Sends what the form holds, the form kept open under the send's question
/// until a yes to it; to a session the user does not trust, offers the
/// ways forward instead.
fn submitted(mut form: Box<FormDialog>, view: &MeshView) -> Next {
    let text = form.state.text(MESSAGE);
    let core = match form.state.value(TO) {
        None => broadcast(text),
        Some(_) => match recipient(&form.state, view) {
            Some((person, session)) if !trusted(session) => return offers(form, person, session),
            Some((_, session)) => send(session.id.as_str().to_string(), text),
            None => {
                form.state.clear(TO);
                return Next::open(writing(form));
            }
        },
    };
    Next {
        outcome: PopupOutcome::Run(core_job(core)),
        open: Some(OpenModal {
            on_yes: Some(PopupOutcome::None),
            ..writing(form)
        }),
        aside: None,
    }
}

/// Whether a message may go to `session` as it stands.
fn trusted(session: &Session) -> bool {
    matches!(session.standing, Standing::Me | Standing::Trusted)
}

/// The person and the session the form's To field holds.
fn recipient<'a>(form: &FormState, view: &'a MeshView) -> Option<(&'a Person, &'a Session)> {
    let Some(Value::Text(key)) = form.value(TO) else {
        return None;
    };
    view.people.iter().find_map(|person| {
        person
            .sessions
            .iter()
            .find(|session| session.id.as_str() == key)
            .map(|session| (person, session))
    })
}

/// The ways forward from a session the user does not trust, the form set
/// aside to come back to.
fn offers(form: Box<FormDialog>, person: &Person, session: &Session) -> Next {
    let name = printable(&session.name);
    let user = printable(&person.name);
    let option = |label: String| DialogOption {
        label,
        danger: false,
    };
    let dialog = Dialog::new(
        format!("{name} isn't trusted"),
        vec![
            format!("You don't trust {name} (user {user}), so nothing can be sent to it."),
            "Trusting it lets it message you, ask your envoy and fetch the files you share."
                .to_string(),
            "They must trust you too, or they refuse your message.".to_string(),
        ],
        vec![
            option("Trust this session, then come back to the message".to_string()),
            option(format!("Trust every session of {user}")),
            option(ASK_LABEL.to_string()),
            option("Pick someone else".to_string()),
        ],
        OFFER_HINTS,
    )
    .menu()
    .width(OFFERS_WIDTH)
    .detail(TRUST_SESSION, offer_line(TRUST_SESSION, person, session))
    .detail(TRUST_USER, offer_line(TRUST_USER, person, session))
    .detail(ASK, offer_line(ASK, person, session) + INTRO_TO_WRITE)
    .note(vec![
        "Asking only reaches them if their user already knows you (they trusted you, or \
         another session of yours, before)."
            .to_string(),
    ]);
    Next {
        outcome: PopupOutcome::None,
        open: Some(OpenModal {
            kind: Modal::Untrusted,
            body: Body::Choice(dialog),
            on_yes: None,
            row: None,
        }),
        aside: Some(Box::new(writing(form))),
    }
}

/// The command line the offer at `index` stands for, spelled as typed.
fn offer_line(index: usize, person: &Person, session: &Session) -> String {
    let (head, id) = match index {
        TRUST_SESSION => (TRUST_SESSION_LINE, session.id.as_str()),
        TRUST_USER => (TRUST_USER_LINE, person.id.as_str()),
        _ => (ASK_LINE, session.id.as_str()),
    };
    command_line(&format!("{head} {id}"))
}

/// Trusting or asking goes back to the form, the core's questions asked
/// over it; `c` puts the offer's line in the composer; any other way back
/// opens the form on the To field.
fn on_offer(answer: Answer, target: &Target<'_>, aside: Option<Box<OpenModal>>) -> Next {
    let Some(mut form) = aside else {
        return Next::outcome(PopupOutcome::None);
    };
    let found = match &form.body {
        Body::Form(dialog) => recipient(&dialog.state, target.view),
        _ => None,
    };
    let Some((person, session)) = found else {
        return Next::open(*form);
    };
    let core = match answer {
        Answer::Chose(TRUST_SESSION) => trust_session(session.id.as_str().to_string()),
        Answer::Chose(TRUST_USER) => trust_user(person.id.as_str().to_string()),
        Answer::Chose(ASK) => ask_trust(session.id.as_str().to_string()),
        Answer::Command(index @ (TRUST_SESSION | TRUST_USER | ASK)) => {
            let line = offer_line(index, person, session);
            return Next::outcome(PopupOutcome::ToComposer(line));
        }
        Answer::Command(_) => {
            return Next {
                aside: Some(form),
                ..Next::outcome(PopupOutcome::None)
            };
        }
        Answer::Chose(_)
        | Answer::Typed(_)
        | Answer::Submitted(_)
        | Answer::Picked(_)
        | Answer::Dismissed => {
            if let Body::Form(dialog) = &mut form.body {
                dialog.state.clear(TO);
            }
            return Next::open(*form);
        }
    };
    Next {
        outcome: PopupOutcome::Run(core_job(core)),
        open: Some(*form),
        aside: None,
    }
}

pub(in crate::tui::popups::mesh) fn send(destination: String, text: String) -> CoreJob {
    Box::new(move |cx| Box::pin(async move { send_message(&cx, &destination, &text).await }))
}

/// Sends as `.mesh messaging send` does: its pre-flight, then its question
/// asked through the area, then its core.
async fn send_message(cx: &CoreCx<'_>, destination: &str, text: &str) -> Result<CoreOutcome> {
    let Some((confirm, mut message)) =
        prepare_message(cx, destination, destination, text, |_| Ok(None)).await?
    else {
        return Ok(nothing_sent());
    };
    confirmed(cx, confirm, move |consent| async move {
        message_core(cx, message.take_send(), consent).await
    })
    .await
}

/// What the area says when the user backed out before anything was sent:
/// Ctrl-C on the wait for an unheard peer, Esc on an intro, or a no.
fn nothing_sent() -> CoreOutcome {
    CoreOutcome {
        text: "Nothing was sent.".into(),
        warnings: Vec::new(),
    }
}

pub(in crate::tui::popups::mesh) fn broadcast(text: String) -> CoreJob {
    Box::new(move |cx| {
        Box::pin(async move {
            confirmed(&cx, broadcast_confirm(), |consent| {
                broadcast_core(&cx, &text, consent)
            })
            .await
        })
    })
}

/// The running mesh's trust store, refused with no mesh running.
pub(in crate::tui::popups::mesh) fn trust_store(cx: &CoreCx<'_>) -> Result<Arc<TrustStore>> {
    Ok(cx.app.mesh.get().ok_or_else(|| anyhow!(MESH_OFF))?.trust())
}

pub(in crate::tui::popups::mesh) fn trust_session(destination: String) -> CoreJob {
    Box::new(move |cx| {
        Box::pin(async move {
            let store = trust_store(&cx)?;
            let Ask { confirm, .. } = trust_session_confirm(cx.app, &store, &destination);
            confirmed(&cx, confirm, |consent| {
                trust_session_core(&cx, &destination, consent)
            })
            .await
        })
    })
}

/// Trusts every session of the user as `.mesh access trust user` does; one
/// whose every session is trusted already is told so with nothing asked.
pub(in crate::tui::popups::mesh) fn trust_user(identity: String) -> CoreJob {
    Box::new(move |cx| {
        Box::pin(async move {
            let store = trust_store(&cx)?;
            match trust_user_confirm(cx.app, &store, &identity, None)? {
                Confirmation::Settled(lines) => Ok(settled(lines)),
                Confirmation::Needed(Ask { confirm, .. }) => {
                    confirmed(&cx, confirm, |consent| {
                        trust_user_core(&cx, &identity, consent)
                    })
                    .await
                }
            }
        })
    })
}

/// Asks the session at `destination` to trust the user as `.mesh access ask`
/// does, with the intro they write first; nothing is sent if they cancel it.
fn ask_trust(destination: String) -> CoreJob {
    Box::new(move |cx| {
        Box::pin(async move {
            let req = PromptRequest::new(PromptAction::Input, INTRO_QUESTION, Origin::detached());
            let intro = match crate::prompt::ask(cx.prompter, req)? {
                PromptAnswer::Text(text) => text.trim().to_string(),
                _ => return Ok(nothing_sent()),
            };
            let agree = |Ask { confirm, .. }: Ask| asked_consent(&cx, confirm);
            Ok(ask_core(&cx, destination, &intro, agree)
                .await?
                .unwrap_or_else(nothing_sent))
        })
    })
}

/// The lines a confirmation that had nothing to ask ends with, one to a line.
pub(in crate::tui::popups::mesh) fn settled(lines: Vec<NoticeText>) -> CoreOutcome {
    CoreOutcome {
        text: lines
            .into_iter()
            .reduce(|text, line| text.frame("\n").then(line))
            .unwrap_or_default(),
        warnings: Vec::new(),
    }
}

/// A row of the To field: a standing, a person under it, or a session a
/// message can go to.
struct Recipient {
    session: Option<SessionId>,
    depth: u16,
    segments: Vec<Segment>,
    tag: Option<Segment>,
    search: String,
    label: String,
    note: Option<&'static str>,
}

/// Every session a message can go to, under its standing: a trusted one
/// under its person too. This session and the blocked ones are left out.
struct Recipients(Vec<Recipient>);

fn recipients(view: &MeshView) -> Recipients {
    let mut rows = Vec::new();
    for standing in STANDINGS {
        let mut group = Vec::new();
        for person in &view.people {
            let sessions: Vec<&Session> = person
                .sessions
                .iter()
                .filter(|session| {
                    session.standing == standing && session.presence != Presence::ThisSession
                })
                .collect();
            if sessions.is_empty() {
                continue;
            }
            let under_person = standing == Standing::Trusted;
            if under_person {
                group.push(heading(
                    1,
                    vec![
                        (glyphs::OPEN.to_string(), Tone::Faded),
                        (" ".to_string(), Tone::Text),
                        (printable(&person.name), Tone::Name),
                        (format!(" {}", person.id.short()), Tone::Faded),
                    ],
                ));
            }
            let depth = if under_person { 2 } else { 1 };
            group.extend(
                sessions
                    .into_iter()
                    .map(|session| session_row(person, session, depth)),
            );
        }
        if group.is_empty() {
            continue;
        }
        let tone = Tone::Standing(standing);
        rows.push(heading(
            0,
            vec![(format!("{} {}", glyphs::OPEN, group_label(standing)), tone)],
        ));
        rows.extend(group);
    }
    Recipients(rows)
}

fn group_label(standing: Standing) -> &'static str {
    match standing {
        Standing::Me => "ME",
        Standing::Trusted => "TRUSTED",
        Standing::Known => "KNOWN",
        Standing::Untrusted => "UNTRUSTED",
        Standing::Blocked => "BLOCKED",
    }
}

/// A row that groups the rows under it and is not picked itself.
fn heading(depth: u16, segments: Vec<Segment>) -> Recipient {
    Recipient {
        session: None,
        depth,
        segments,
        tag: None,
        search: String::new(),
        label: String::new(),
        note: None,
    }
}

/// A session, behind the blank a folding row's mark takes: listed under
/// its person by its short address, else with its person beside it.
fn session_row(person: &Person, session: &Session, depth: u16) -> Recipient {
    let name = printable(&session.name);
    let user = printable(&person.name);
    let named = person.name != person.id.short();
    let (shown, detail) = match session.standing {
        Standing::Me => (name.clone(), "your other session".to_string()),
        Standing::Trusted => (name.clone(), session.id.short().to_string()),
        _ if named => (format!("{name} ({user})"), session.id.short().to_string()),
        _ => (name.clone(), format!("user {user}")),
    };
    let (note, tag) = match (session.standing, session.presence) {
        (Standing::Me, _) => ("your other session", None),
        (Standing::Trusted, Presence::Left) => (
            "trusted",
            Some(("left: held in mailbox".to_string(), Tone::Attention)),
        ),
        (Standing::Trusted, _) => ("trusted", None),
        (Standing::Known, _) => (
            "not trusted yet",
            Some(("not trusted yet".to_string(), Tone::Faded)),
        ),
        (Standing::Untrusted | Standing::Blocked, _) => (
            "not trusted",
            Some(("not trusted".to_string(), Tone::Faded)),
        ),
    };
    Recipient {
        session: Some(session.id.clone()),
        depth,
        segments: vec![
            (
                format!("  {}", glyphs::presence(session.presence)),
                Tone::Presence(session.presence),
            ),
            (" ".to_string(), Tone::Text),
            (shown, Tone::Name),
            (format!(" {detail}"), Tone::Faded),
        ],
        tag,
        search: [
            session.name.as_str(),
            session.id.as_str(),
            person.name.as_str(),
            person.id.as_str(),
        ]
        .join(" "),
        label: format!("{name} ({user})"),
        note: Some(note),
    }
}

impl PickRows for Recipients {
    fn count(&self) -> usize {
        self.0.len()
    }

    fn key(&self, row: usize) -> Option<&str> {
        self.0[row].session.as_ref().map(SessionId::as_str)
    }

    fn depth(&self, row: usize) -> u16 {
        self.0[row].depth
    }

    fn search(&self, row: usize) -> &str {
        &self.0[row].search
    }

    fn picked(&self, row: usize) -> (&str, Option<&str>) {
        (&self.0[row].label, self.0[row].note)
    }

    fn draw(&self, row: usize, theme: &Theme) -> (Line<'static>, Option<Span<'static>>) {
        let row = &self.0[row];
        let tag = row
            .tag
            .as_ref()
            .map(|(text, tone)| Span::styled(text.clone(), tone_style(*tone, theme)));
        (styled(&row.segments, theme), tag)
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::test_support::{CX, open_on, press, select, state_of};
    use super::super::super::tests::hint_keys;
    use super::super::super::view::MessageId;
    use super::super::super::{State, fixtures};
    use super::*;
    use crate::config::AppState;
    use crate::prompt::{PromptAnswer, ScriptedPrompter};
    use crate::repl::mesh::message_confirm;
    use crate::tui::Command;
    use crate::tui::keys::{OverlayKind, PopupPane};
    use crate::tui::popups::kit::form::assert_placed_as_a_form;
    use crate::tui::popups::{PopupKey, RunResult};
    use crate::tui::tests::Harness;
    use crate::tui::tests::grid::{dark_truecolor_theme, token_grid};
    use crate::utils::create_abort_signal;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use std::sync::mpsc;

    const ARROWS: &str = "↑↓"; // debris-exempt: the arrows are the keys
    const CURSOR: &str = "▏";

    /// The session the fixture's answered question came from.
    const EPHEMERIS: &str = "a71c04d2";
    const UNTRUSTED_SESSION: &str = "2d6c88e1";
    const UNTRUSTED_USER: &str = "9e04b1f7";

    fn envoy_replied() -> RowKey {
        RowKey::Received(MessageId::new("m-ci"))
    }

    fn ctrl_s() -> KeyEvent {
        KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL)
    }

    fn token_screen(harness: &mut Harness, width: u16, height: u16) -> String {
        let theme = dark_truecolor_theme();
        harness.app.set_no_color(false);
        harness.app.set_theme(dark_truecolor_theme());
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| harness.app.render(frame)).unwrap();
        token_grid(terminal.backend().buffer(), &theme)
    }

    fn press_text(harness: &mut Harness, text: &str) {
        for c in text.chars() {
            press(harness, KeyCode::Char(c));
        }
    }

    fn form(state: &State) -> &FormState {
        match state.modal.as_ref().map(|open| &open.body) {
            Some(Body::Form(dialog)) => &dialog.state,
            _ => panic!("the compose form is not open"),
        }
    }

    fn modal_kind(harness: &mut Harness) -> Option<Modal> {
        state_of(harness).modal.as_ref().map(|open| open.kind)
    }

    fn to(state: &State) -> Option<String> {
        match form(state).value(TO) {
            Some(Value::Text(key)) if !key.is_empty() => Some(key),
            _ => None,
        }
    }

    /// The Inbox on the answered question with `n` pressed: the kind choice.
    fn kind_choice(width: u16, height: u16) -> Harness {
        let mut harness = open_on(width, height, fixtures::view());
        select(state_of(&mut harness), &envoy_replied());
        press(&mut harness, KeyCode::Char('n'));
        harness.draw();
        harness
    }

    /// The message form, addressed to the sender of the answered question.
    fn message_form_open(width: u16, height: u16) -> Harness {
        let mut harness = kind_choice(width, height);
        press(&mut harness, KeyCode::Enter);
        harness.draw();
        harness
    }

    /// The To field searched for `query`, its rows listed.
    fn picking(width: u16, height: u16, query: &str) -> Harness {
        let mut harness = message_form_open(width, height);
        press(&mut harness, KeyCode::BackTab);
        press_text(&mut harness, query);
        harness.draw();
        harness
    }

    fn offers_open(width: u16, height: u16) -> Harness {
        let mut harness = picking(width, height, UNTRUSTED_SESSION);
        press(&mut harness, KeyCode::Enter);
        harness.draw();
        harness
    }

    /// The send's own question asked over the form, as its core asks it.
    fn send_confirm(width: u16, height: u16) -> (Harness, mpsc::Receiver<PromptAnswer>) {
        let mut harness = message_form_open(width, height);
        press_text(&mut harness, "Merged the parser fix to main at 14:20.");
        press(&mut harness, KeyCode::Enter);
        press_text(&mut harness, "You can rebase now; the flaky test is gone.");
        let state = state_of(&mut harness);
        assert!(matches!(
            state.on_key(PopupKey::Text(ctrl_s()), &CX),
            PopupOutcome::Run(_)
        ));
        let confirm = message_confirm(&[
            "This sends your text to ephemeris (Maki) (a71c04d2, trust: trusted) over the mesh."
                .into(),
        ]);
        let (reply, answers) = mpsc::channel();
        assert!(
            state
                .take_question(Box::new(confirm.prompt_request()), reply)
                .is_ok()
        );
        harness.draw();
        (harness, answers)
    }

    #[test]
    fn a_cancelled_wait_still_says_something() {
        let outcome = nothing_sent();
        assert!(!outcome.text.plain().trim().is_empty());
        assert!(outcome.warnings.is_empty());
    }

    #[test]
    fn the_compose_screens_snapshot() {
        type Open = fn(u16, u16) -> Harness;
        let states: [(&str, Open); 4] = [
            ("compose_kind_choice", kind_choice),
            ("compose_to_picker", |width, height| {
                picking(width, height, "e")
            }),
            ("compose_send_confirm", |width, height| {
                send_confirm(width, height).0
            }),
            ("compose_untrusted_offers", offers_open),
        ];
        for (name, open) in states {
            let mut harness = open(120, 36);
            insta::assert_snapshot!(format!("{name}_120x36"), harness.draw());
            insta::assert_snapshot!(
                format!("{name}_tokens_120x36"),
                token_screen(&mut harness, 120, 36)
            );
            let mut harness = open(80, 24);
            insta::assert_snapshot!(format!("{name}_80x24"), harness.draw());
        }
    }

    #[test]
    fn the_message_form_keeps_its_place_and_its_text_as_the_terminal_resizes() {
        const TYPED: &str = "Merged the parser fix to main.";
        let mut harness = message_form_open(120, 36);
        press_text(&mut harness, TYPED);
        for (width, height) in [(120, 36), (80, 24), (200, 60), (120, 36)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal.draw(|frame| harness.app.render(frame)).unwrap();
            let rows = assert_placed_as_a_form(terminal.backend().buffer(), "New message");
            assert!(
                rows.iter()
                    .any(|row| row.contains(&format!("{TYPED}{CURSOR}"))),
                "{rows:#?}"
            );
        }
    }

    #[test]
    fn n_on_a_received_message_addresses_its_sender() {
        let harness = &mut message_form_open(120, 36);
        let state = state_of(harness);
        let to = to(state).expect("the sender is the recipient");
        assert!(to.starts_with(EPHEMERIS), "{to}");
        assert_eq!(state.pane(), PopupPane::Form);
    }

    #[test]
    fn every_key_the_kind_choice_names_does_what_it_says() {
        for key in hint_keys(KIND_HINTS) {
            let mut harness = kind_choice(120, 36);
            match key {
                k if k == ARROWS => {
                    press(&mut harness, KeyCode::Down);
                    press(&mut harness, KeyCode::Enter);
                    assert_eq!(form(state_of(&mut harness)).value(TO), None);
                    let mut harness = kind_choice(120, 36);
                    press(&mut harness, KeyCode::Down);
                    press(&mut harness, KeyCode::Up);
                    press(&mut harness, KeyCode::Enter);
                    assert!(to(state_of(&mut harness)).is_some());
                }
                "Enter" => {
                    press(&mut harness, KeyCode::Enter);
                    assert!(to(state_of(&mut harness)).is_some());
                }
                "Esc" => {
                    press(&mut harness, KeyCode::Esc);
                    assert!(state_of(&mut harness).modal.is_none());
                    assert!(harness.app.top_popup().is_some());
                }
                key => panic!("no test presses {key}"),
            }
        }
    }

    #[test]
    fn every_key_the_form_names_does_what_it_says() {
        let keys = hint_keys(FORM_HINTS)
            .into_iter()
            .chain(hint_keys(PICK_KEYS));
        for key in keys {
            match key {
                "Ctrl+S" => {
                    let mut harness = message_form_open(120, 36);
                    press_text(&mut harness, "hi");
                    let outcome = state_of(&mut harness).on_key(PopupKey::Text(ctrl_s()), &CX);
                    assert!(matches!(outcome, PopupOutcome::Run(_)));
                    assert_eq!(modal_kind(&mut harness), Some(Modal::Compose));
                }
                "Tab" => {
                    let mut harness = picking(120, 36, "");
                    press(&mut harness, KeyCode::Tab);
                    press_text(&mut harness, "x");
                    let state = state_of(&mut harness);
                    assert_eq!(form(state).value(MESSAGE), Some(Value::Text("x".into())));
                }
                "Esc" => {
                    let mut harness = message_form_open(120, 36);
                    press(&mut harness, KeyCode::Esc);
                    assert!(state_of(&mut harness).modal.is_none());
                    assert!(harness.app.top_popup().is_some());
                }
                k if k == ARROWS => {
                    let mut harness = picking(120, 36, "");
                    press(&mut harness, KeyCode::Down);
                    press(&mut harness, KeyCode::Enter);
                    let picked = to(state_of(&mut harness));
                    assert!(picked.is_some());
                    assert!(!picked.unwrap().starts_with(EPHEMERIS));
                }
                "Enter" => {
                    let mut harness = picking(120, 36, "review");
                    press(&mut harness, KeyCode::Enter);
                    let to = to(state_of(&mut harness)).expect("the match is picked");
                    assert!(to.starts_with("5be0e913"), "{to}");
                }
                key => panic!("no test presses {key}"),
            }
        }
    }

    #[test]
    fn letters_the_area_takes_as_keys_are_typed_into_the_form() {
        for send in [true, false] {
            let mut harness = message_form_open(120, 36);
            assert_eq!(state_of(&mut harness).pane(), PopupPane::Form);
            press_text(&mut harness, "jkq?");
            assert!(harness.app.top_popup().is_some());
            assert!(!matches!(
                harness.app.overlay_kind(),
                Some(OverlayKind::Help)
            ));
            let state = state_of(&mut harness);
            assert_eq!(
                form(state).value(MESSAGE),
                Some(Value::Text("jkq?".to_string()))
            );
            if send {
                let outcome = state.on_key(PopupKey::Text(ctrl_s()), &CX);
                assert!(matches!(outcome, PopupOutcome::Run(_)));
            } else {
                press(&mut harness, KeyCode::Esc);
                assert!(state_of(&mut harness).modal.is_none());
                assert!(harness.app.top_popup().is_some());
            }
        }
    }

    #[test]
    fn ctrl_s_with_no_message_sends_nothing() {
        let mut harness = message_form_open(120, 36);
        let outcome = state_of(&mut harness).on_key(PopupKey::Text(ctrl_s()), &CX);
        assert!(matches!(outcome, PopupOutcome::None));
        assert_eq!(modal_kind(&mut harness), Some(Modal::Compose));
        assert!(harness.draw().contains("Required."));
    }

    #[test]
    fn a_broadcast_form_has_no_to_field() {
        let mut harness = kind_choice(120, 36);
        press(&mut harness, KeyCode::Char('2'));
        let state = state_of(&mut harness);
        assert_eq!(form(state).value(TO), None);
        assert!(form(state).value(MESSAGE).is_some());
    }

    #[test]
    fn picking_an_untrusted_session_offers_the_ways_forward() {
        let mut harness = offers_open(120, 36);
        assert_eq!(modal_kind(&mut harness), Some(Modal::Untrusted));

        press(&mut harness, KeyCode::Char('4'));
        let state = state_of(&mut harness);
        assert_eq!(to(state), None);
        assert_eq!(form(state).value(MESSAGE), Some(Value::Text(String::new())));

        for digit in ['1', '2'] {
            let mut harness = offers_open(120, 36);
            let outcome = state_of(&mut harness).on_key(PopupKey::Act(digit), &CX);
            assert!(matches!(outcome, PopupOutcome::Run(_)), "{digit}");
            assert_eq!(modal_kind(&mut harness), Some(Modal::Compose), "{digit}");
        }
    }

    #[test]
    fn every_key_the_offers_name_does_what_it_says() {
        for key in hint_keys(OFFER_HINTS) {
            let mut harness = offers_open(120, 36);
            match key {
                k if k == ARROWS => {
                    press(&mut harness, KeyCode::Down);
                    press(&mut harness, KeyCode::Down);
                    press(&mut harness, KeyCode::Up);
                    let outcome = state_of(&mut harness).on_key(PopupKey::Enter, &CX);
                    assert!(matches!(outcome, PopupOutcome::Run(_)));
                }
                "Enter" => {
                    let outcome = state_of(&mut harness).on_key(PopupKey::Enter, &CX);
                    assert!(matches!(outcome, PopupOutcome::Run(_)));
                    assert_eq!(modal_kind(&mut harness), Some(Modal::Compose));
                }
                "c" => {
                    press(&mut harness, KeyCode::Down);
                    press(&mut harness, KeyCode::Char('c'));
                    assert_eq!(harness.app.top_popup(), None);
                    let line = harness.app.composer_text();
                    assert!(line.starts_with(".mesh access "), "{line}");
                    assert!(line.contains(UNTRUSTED_USER), "{line}");
                }
                "Esc" => {
                    press(&mut harness, KeyCode::Esc);
                    let state = state_of(&mut harness);
                    assert_eq!(to(state), None);
                }
                key => panic!("no test presses {key}"),
            }
        }
    }

    #[test]
    fn asking_runs_its_core_over_the_form_and_c_puts_its_line_in_the_composer() {
        let mut harness = offers_open(120, 36);
        let command = harness
            .app
            .handle_key(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE));
        assert!(matches!(command, Some(Command::RunPopup(_))), "{command:?}");
        assert_eq!(harness.app.composer_text(), "");
        assert_eq!(modal_kind(&mut harness), Some(Modal::Compose));

        let mut harness = offers_open(120, 36);
        press(&mut harness, KeyCode::Down);
        press(&mut harness, KeyCode::Down);
        press(&mut harness, KeyCode::Char('c'));
        assert_eq!(harness.app.top_popup(), None);
        let line = harness.app.composer_text();
        assert!(line.starts_with(".mesh access "), "{line}");
        assert!(line.contains(UNTRUSTED_SESSION), "{line}");
    }

    /// A recipient the view no longer lists sends nothing and trusts nothing: the form
    /// comes back instead, whether it was sent or a way forward was chosen for it.
    #[test]
    fn a_recipient_gone_from_the_view_reopens_the_form() {
        let view = fixtures::view();
        let gone = view
            .people
            .iter()
            .flat_map(|person| &person.sessions)
            .find(|session| session.id.as_str().starts_with(UNTRUSTED_SESSION))
            .map(|session| session.id.clone())
            .expect("the fixture lists the untrusted session");
        let mut stale = view.clone();
        stale
            .people
            .retain(|person| person.sessions.iter().all(|session| session.id != gone));
        let target = Target {
            key: None,
            view: &stale,
            now: fixtures::now(),
        };
        let addressed = || message_form(&view, Some(&gone));
        let reopened = |next: Next| {
            assert!(matches!(next.outcome, PopupOutcome::None));
            assert!(next.aside.is_none());
            match next.open.map(|open| open.body) {
                Some(Body::Form(dialog)) => dialog.state,
                _ => panic!("the form is not back"),
            }
        };

        let Body::Form(form) = addressed().body else {
            panic!("the message form is a form");
        };
        let state = reopened(on_answer(Answer::Submitted(form), &target, None));
        assert_eq!(state.value(TO), Some(Value::Text(String::new())));

        for index in [TRUST_SESSION, TRUST_USER] {
            let aside = Some(Box::new(addressed()));
            reopened(on_offer(Answer::Chose(index), &target, aside));
        }
    }

    #[test]
    fn a_question_over_the_form_keeps_its_message_until_answered() {
        fn message(open: Option<&OpenModal>) -> Option<Value> {
            match open.map(|open| &open.body) {
                Some(Body::Form(dialog)) => dialog.state.value(MESSAGE),
                _ => None,
            }
        }
        for (keys, answer, open) in [
            (
                &[KeyCode::Up, KeyCode::Enter][..],
                PromptAnswer::Confirmed(true),
                false,
            ),
            (&[KeyCode::Enter][..], PromptAnswer::Confirmed(false), true),
        ] {
            let (mut harness, answers) = send_confirm(120, 36);
            let typed = message(state_of(&mut harness).under.as_deref());
            assert!(
                matches!(&typed, Some(Value::Text(text)) if text.contains("flaky test")),
                "{typed:?}"
            );
            for &key in keys {
                press(&mut harness, key);
            }
            assert_eq!(answers.try_recv(), Ok(answer));
            let state = state_of(&mut harness);
            assert!(state.under.is_none());
            if open {
                assert_eq!(message(state.modal.as_deref()), typed);
            } else {
                assert!(state.modal.is_none());
                state.on_result(RunResult {
                    output: "Sent 3f9a1c2e to ephemeris (Maki).".to_string(),
                    error: None,
                    cancelled: false,
                });
                let screen = harness.draw();
                assert!(screen.contains("Sent 3f9a1c2e to ephemeris"), "{screen}");
            }
        }
    }

    #[tokio::test]
    async fn the_send_runs_the_sends_pre_flight_before_it_asks() {
        let app = AppState::test_with(|_| {});
        let abort = create_abort_signal();
        let cx = CoreCx {
            app: &app,
            abort: &abort,
            prompter: &ScriptedPrompter::refusing(),
        };
        let job = send(EPHEMERIS.to_string(), "hi".to_string());

        let error = job(cx).await.err().expect("no mesh runs in the test");

        assert_eq!(error.to_string(), MESH_OFF);
    }

    #[tokio::test]
    async fn a_cancelled_intro_sends_nothing_and_says_so() {
        let app = AppState::test_with(|_| {});
        let abort = create_abort_signal();
        let prompter = ScriptedPrompter::new(vec![PromptAnswer::Cancelled]);
        let cx = CoreCx {
            app: &app,
            abort: &abort,
            prompter: &prompter,
        };

        let outcome = ask_trust(UNTRUSTED_SESSION.to_string())(cx).await.unwrap();

        assert_eq!(prompter.requests().len(), 1);
        assert_eq!(outcome.text.plain(), nothing_sent().text.plain());
    }
}
