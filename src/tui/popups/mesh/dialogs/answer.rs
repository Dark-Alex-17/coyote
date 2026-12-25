//! The dialog that answers a question the user's envoy passed on: what to
//! do with it, then the box the answer is written in.

use super::super::actions::{ActionSpec, Target};
use super::super::tree::{RowKey, printable};
use super::super::view::{MessageId, RequestKey, RequestKind};
use super::super::{STRIP, Tab};
use super::{Answer, Body, DialogSpec, Modal, Next, OpenModal, choosing};
use crate::repl::mesh::{
    Answering, Consent, CoreCx, CoreOutcome, MESH_OFF, Verb, answer_core, dismiss_one_core,
    no_open_question,
};
use crate::tui::notices::cut;
use crate::tui::popups::kit::actions::{ActionList, command_line};
use crate::tui::popups::kit::dialog::{Dialog, DialogOption};
use crate::tui::popups::kit::form::{Field, FormDialog, FormState, Value};
use crate::tui::popups::kit::frame::HintLadder;
use crate::tui::popups::kit::hub::HubItem;
use crate::tui::popups::kit::list::StyledRow;
use crate::tui::popups::run::{CoreJob, core_job};
use crate::tui::popups::{PopupCx, PopupFocus, PopupKey, PopupOutcome};
use anyhow::{Result, anyhow};
use std::time::SystemTime;

pub(super) static SPEC: DialogSpec = DialogSpec { actions, on_answer };

const CHOICE_HINTS: HintLadder = &[
    &[
        "↑↓ choose", // debris-exempt: the arrows are the keys
        "1-4 pick",
        "Enter select",
        "c command to composer",
        "Esc cancel",
    ],
    &["1-4 pick", "Enter select", "Esc cancel"],
];
const FORM_HINTS: HintLadder = &[&["Ctrl+S send", "Tab next field", "Esc cancel"]];
/// The choice's options, in the order `OPTIONS` lists them.
const ANSWER: usize = 0;
const DISMISS: usize = 2;
/// The choice is as wide as the question's lines it leads with.
const CHOICE_WIDTH: u16 = 78;
const WRITE_ROWS: usize = 4;
/// The answer's text the write box's `Same as` line quotes, cut to this.
const QUOTE_WIDTH: usize = 32;
/// The question's lines past the borders, the blanks inside them and the bar.
const BODY_WIDTH: usize = 72;
/// The write box's To and Answering values, cut to one row of their column.
const VALUE_WIDTH: usize = 48;
/// The label column of the write box's To and Answering rows. They are
/// notes rather than locked fields because a form in a box puts a blank row
/// after every input, and the two rows read as one block over the answer;
/// as notes, their values draw faded with their labels.
const HEADER_LABEL_WIDTH: usize = 14;
const BAR: &str = "▌ "; // debris-exempt: the bar is drawn
const ANSWER_LINE: &str = ".mesh envoy answer";
const DISMISS_LINE: &str = ".mesh envoy dismiss";
const ATTACH_FLAG: &str = " --attach ";
const SILENT_FLAG: &str = " --silent";
/// The answer's quoted text, empty for the user to fill in, and as a line
/// shown before it is written.
const NO_TEXT: &str = "\"\"";
const TEXT_TO_WRITE: &str = "\"…\""; // debris-exempt: the ellipsis is drawn
const TO: &str = "To";
const ANSWERING: &str = "Answering";
const YOUR_ANSWER: &str = "Your answer";
const MARKDOWN: &str = "Markdown";

/// Each option of the choice and the command it stands for. The options
/// answer through `on_answer` rather than as the frame's table: attaching
/// hands its line to the composer, which no table action does.
static OPTIONS: &[ActionSpec] = &[
    ActionSpec {
        verb: Some(Verb::EnvoyAnswer),
        key: "1",
        label: "Answer",
        applies: on_a_question,
        command: answer_command,
        opens: Some(write_box),
        job: |_| None,
        danger: false,
        core_confirms: false,
    },
    ActionSpec {
        verb: Some(Verb::EnvoyAnswer),
        key: "2",
        label: "Answer and attach a file",
        applies: on_a_question,
        command: |target| {
            Question::of(target).map(|question| answer_line(question.id) + ATTACH_FLAG)
        },
        opens: None,
        job: |_| None,
        danger: false,
        core_confirms: false,
    },
    ActionSpec {
        verb: Some(Verb::EnvoyDismiss),
        key: "3",
        label: "Dismiss",
        applies: on_a_question,
        command: dismiss_command,
        opens: None,
        job: |target| Question::of(target).map(|question| dismiss(question.id.to_string(), false)),
        danger: false,
        core_confirms: false,
    },
    ActionSpec {
        verb: Some(Verb::EnvoyDismiss),
        key: "4",
        label: "Dismiss silently",
        applies: on_a_question,
        command: |target| {
            Question::of(target).map(|question| dismiss_line(question.id) + SILENT_FLAG)
        },
        opens: None,
        job: |target| Question::of(target).map(|question| dismiss(question.id.to_string(), true)),
        danger: false,
        core_confirms: false,
    },
];

/// The frame runs no action of this dialog itself; see `OPTIONS`.
pub(crate) fn actions() -> &'static [ActionSpec] {
    &[]
}

/// The question the highlighted row holds, with who asked it.
struct Question<'a> {
    id: &'a str,
    text: &'a str,
    session: String,
    user: String,
}

impl<'a> Question<'a> {
    fn of(target: &Target<'a>) -> Option<Self> {
        let Some(RowKey::Request(key @ RequestKey::Inbound(id))) = target.key else {
            return None;
        };
        let request = target.view.request(key)?;
        let RequestKind::Question { text, .. } = &request.kind else {
            return None;
        };
        let (session, user) = target
            .view
            .people
            .iter()
            .find_map(|person| {
                person
                    .sessions
                    .iter()
                    .find(|session| session.id == request.from)
                    .map(|session| (printable(&session.name), printable(&person.name)))
            })
            .unwrap_or_else(|| {
                let short = printable(request.from.short());
                (short.clone(), short)
            });
        Some(Self {
            id: id.as_str(),
            text,
            session,
            user,
        })
    }

    fn asker(&self) -> String {
        format!("{} ({})", self.session, self.user)
    }

    fn title(&self) -> String {
        format!("{} {}", Modal::Answer.title(), self.asker())
    }
}

/// The question id `line` answers, when it is `.mesh envoy answer <id> ...`.
pub(crate) fn claims_line(line: &str) -> Option<String> {
    let rest = line.trim().strip_prefix(ANSWER_LINE)?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    rest.split_whitespace().next().map(str::to_string)
}

pub(crate) fn on_a_question(target: &Target<'_>, _: &PopupCx) -> Result<(), &'static str> {
    match Question::of(target) {
        Some(_) => Ok(()),
        None => Err("highlight a question your envoy passed on"),
    }
}

/// `.mesh envoy answer`, on the highlighted question with its text still
/// to type, if a question is highlighted.
pub(crate) fn answer_command(target: &Target<'_>) -> Option<String> {
    Some(Question::of(target).map_or_else(
        || ANSWER_LINE.to_string(),
        |question| answer_line(question.id),
    ))
}

/// `.mesh envoy dismiss`, on the highlighted question if one is.
pub(crate) fn dismiss_command(target: &Target<'_>) -> Option<String> {
    Some(Question::of(target).map_or_else(
        || DISMISS_LINE.to_string(),
        |question| dismiss_line(question.id),
    ))
}

fn answer_line(id: &str) -> String {
    format!("{ANSWER_LINE} {} {NO_TEXT}", printable(id))
}

fn dismiss_line(id: &str) -> String {
    format!("{DISMISS_LINE} {}", printable(id))
}

/// The command a line shows for the option at `index`, its text still to
/// write.
fn same_as(index: usize, target: &Target<'_>) -> Option<String> {
    let line = (OPTIONS.get(index)?.command)(target)?;
    Some(format!(
        "Same as {}",
        command_line(&line).replacen(NO_TEXT, TEXT_TO_WRITE, 1)
    ))
}

/// The write box's `Same as` line: the answer to question `id` with the
/// text written so far, cut short, or with its text still to write.
fn same_as_written(id: &str, state: &FormState) -> String {
    let text = match state.value(YOUR_ANSWER) {
        Some(Value::Text(text)) => {
            printable(&text.split_whitespace().collect::<Vec<_>>().join(" "))
        }
        _ => String::new(),
    };
    let quoted = if text.is_empty() {
        TEXT_TO_WRITE.to_string()
    } else {
        format!("\"{}\"", cut(&text, QUOTE_WIDTH))
    };
    format!(
        "Same as {}",
        command_line(&answer_line(id)).replacen(NO_TEXT, &quoted, 1)
    )
}

/// What to do with the highlighted question, the first option selected.
pub(crate) fn open(target: &Target<'_>) -> OpenModal {
    choice(target, ANSWER)
}

/// What to do with the highlighted question, the dismissal selected.
pub(crate) fn open_on_dismiss(target: &Target<'_>) -> OpenModal {
    choice(target, DISMISS)
}

fn choice(target: &Target<'_>, selected: usize) -> OpenModal {
    let Some(question) = Question::of(target) else {
        return choosing(Modal::Answer);
    };
    let options = OPTIONS
        .iter()
        .map(|spec| DialogOption {
            label: spec.label.to_string(),
            danger: spec.danger,
        })
        .collect();
    let body = textwrap::wrap(&printable(question.text), BODY_WIDTH)
        .into_iter()
        .map(|line| format!("{BAR}{line}"))
        .collect();
    let user = &question.user;
    let details = [
        format!("Write a reply; it goes to {user} as your answer"),
        "The file goes with the reply".to_string(),
        format!("{user} hears that you declined"),
        format!("{user} hears nothing"),
    ];
    let mut dialog = Dialog::new(question.title(), body, options, CHOICE_HINTS)
        .menu()
        .width(CHOICE_WIDTH)
        .selected(selected)
        .note(same_as(selected, target).into_iter().collect());
    for (index, detail) in details.into_iter().enumerate() {
        dialog = dialog.detail(index, detail);
    }
    OpenModal {
        kind: Modal::Answer,
        body: Body::Choice(dialog),
        on_yes: None,
    }
}

/// The box the answer to the highlighted question is written in; with no
/// question highlighted, a choice that offers nothing.
fn write_box(target: &Target<'_>) -> OpenModal {
    let Some(question) = Question::of(target) else {
        return choosing(Modal::Answer);
    };
    let answering = cut(
        &format!("{}: {}", printable(question.id), printable(question.text)),
        VALUE_WIDTH,
    );
    let asker = cut(&question.asker(), VALUE_WIDTH);
    let fields = vec![
        Field::note(&format!("{TO:<HEADER_LABEL_WIDTH$}{asker}")),
        Field::note(&format!("{ANSWERING:<HEADER_LABEL_WIDTH$}{answering}")),
        Field::note(""),
        Field::lines(YOUR_ANSWER, "")
            .required()
            .rows(WRITE_ROWS)
            .label_tag(MARKDOWN),
    ];
    let id = question.id.to_string();
    let dialog = FormDialog::new(question.title(), "", FormState::new(fields), FORM_HINTS)
        .rule_above_notes()
        .live_note(move |state| same_as_written(&id, state));
    OpenModal {
        kind: Modal::Answer,
        body: Body::Form(Box::new(dialog)),
        on_yes: None,
    }
}

/// An option runs its job, opens its dialog or, with neither, puts its
/// command line in the composer; the written answer is sent as is, since
/// `.mesh envoy answer` asks nothing before it sends either.
fn on_answer(answer: Answer, target: &Target<'_>, _aside: Option<Box<OpenModal>>) -> Next {
    let Some(question) = Question::of(target) else {
        return Next::outcome(PopupOutcome::None);
    };
    let to_composer = |line: String| PopupOutcome::ToComposer(command_line(&line));
    match answer {
        Answer::Chose(index) => match OPTIONS.get(index) {
            Some(ActionSpec {
                opens: Some(open), ..
            }) => Next::open(open(target)),
            Some(spec) => Next::outcome(match ((spec.job)(target), (spec.command)(target)) {
                (Some(core), _) => PopupOutcome::Run(core_job(core)),
                (None, Some(line)) => to_composer(line),
                (None, None) => PopupOutcome::None,
            }),
            None => Next::outcome(PopupOutcome::None),
        },
        Answer::Command(index) => Next::outcome(
            OPTIONS
                .get(index)
                .and_then(|spec| (spec.command)(target))
                .map_or(PopupOutcome::None, to_composer),
        ),
        Answer::Submitted(form) => {
            let text = match form.state.value(YOUR_ANSWER) {
                Some(Value::Text(text)) => text,
                _ => String::new(),
            };
            let core = send_answer(question.id.to_string(), text);
            Next::outcome(PopupOutcome::Run(core_job(core)))
        }
        Answer::Typed(_) | Answer::Picked(_) | Answer::Dismissed => {
            Next::outcome(PopupOutcome::None)
        }
    }
}

/// What the user does with the question.
enum Reply {
    Answer(String),
    Dismiss { silent: bool },
}

pub(in crate::tui::popups::mesh) fn send_answer(id: String, text: String) -> CoreJob {
    reply(id, Reply::Answer(text))
}

pub(in crate::tui::popups::mesh) fn dismiss(id: String, silent: bool) -> CoreJob {
    reply(id, Reply::Dismiss { silent })
}

/// Answers or dismisses the question `id` as `.mesh envoy answer` and
/// `.mesh envoy dismiss` do: expired questions swept first, so one gone or
/// past its expiry is no open question, then the verb's core. The cores
/// refuse an access request themselves.
fn reply(id: String, reply: Reply) -> CoreJob {
    Box::new(move |cx| Box::pin(async move { replied(&cx, &id, reply).await }))
}

async fn replied(cx: &CoreCx<'_>, id: &str, reply: Reply) -> Result<CoreOutcome> {
    let now = SystemTime::now();
    cx.app.mesh.sweep_expired_pending(now);
    let store = cx
        .app
        .mesh
        .inbound_store()
        .ok_or_else(|| anyhow!(MESH_OFF))?;
    let record = match store.get(id)? {
        Some(record) if !record.is_expired(now) => record,
        _ => return Err(no_open_question(id)),
    };
    match reply {
        Reply::Answer(text) => {
            let who = cx
                .app
                .mesh
                .who(&record.peer_identity, &record.peer_destination);
            let answering = Answering::Peer(record.peer_destination);
            answer_core(cx, id, answering, &who, &text, None, Consent::Yes).await
        }
        Reply::Dismiss { silent } => dismiss_one_core(cx, record, silent, Consent::Yes).await,
    }
}

impl super::super::State {
    /// Opens the answer dialog on the question `focus` names, over the
    /// Inbox, as soon as the view is loaded.
    pub(crate) fn focus(&mut self, focus: PopupFocus) {
        self.pending = Some(focus);
        self.answer_pending();
    }

    /// Opens the answer dialog on the pending question, its row selected on
    /// the Inbox; a question the view does not list leaves the Inbox as it is.
    pub(in crate::tui::popups::mesh) fn answer_pending(&mut self) {
        if self.view.is_none() {
            return;
        }
        let Some(PopupFocus(id)) = self.pending.take() else {
            return;
        };
        while STRIP[self.tabs.active()].1 != Tab::Inbox {
            self.tabs.on_key(PopupKey::Tab);
        }
        self.tab = Tab::Inbox;
        self.menu = false;
        self.hub.get_mut().set_detail_open(false);
        *self.pane.get_mut() = None;
        self.rebuild();
        // The hub learns the rows' keys as it draws; these rows, drawn in
        // full on the next draw, let the question be selected before it.
        let rows = self
            .tree
            .visible(&self.folds)
            .map(|row| HubItem::Styled {
                key: row.key.clone(),
                row: StyledRow {
                    key: row.label.clone(),
                    cells: Vec::new(),
                },
            })
            .collect();
        let key = RowKey::Request(RequestKey::Inbound(MessageId::new(&id)));
        let hub = self.hub.get_mut();
        hub.set_rows(rows);
        hub.select(&key);
        if hub.selected() != Some(&key) {
            return;
        }
        let Some(data) = &self.view else {
            return;
        };
        self.modal = Some(Box::new(open(&data.target(Some(&key)))));
        // The answer dialog offers no actions of the frame's, and with no
        // context to hand `on_context` this is the list it would build.
        self.actions = ActionList::default();
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::test_support::{CX, loaded, open_on, press, select, state_of};
    use super::super::super::tests::hint_keys;
    use super::super::super::view::MessageId;
    use super::super::super::{Data, State, Tab, fixtures};
    use super::*;
    use crate::config::AppState;
    use crate::config::notices::NoticeSource;
    use crate::prompt::ScriptedPrompter;
    use crate::repl::mesh::COMMANDS;
    use crate::tui::keys::OverlayKind;
    use crate::tui::popups::kit::form::assert_placed_as_a_form;
    use crate::tui::popups::run::PopupJob;
    use crate::tui::popups::{Popup, PopupData, PopupFocus, PopupId, PopupKey, open_for_line};
    use crate::tui::sink::UiMsg;
    use crate::tui::tests::Harness;
    use crate::tui::tests::grid::{dark_truecolor_theme, token_grid};
    use crate::utils::create_abort_signal;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    const ARROWS: &str = "↑↓"; // debris-exempt: the arrows are the keys
    const ATTACH: usize = 1;
    const SILENTLY: usize = 3;
    const FIRST_LINE: &str = "Wait for my merge, I'll push it within the hour.";
    const SECOND_LINE: &str = "I'll ping you when it's in.";
    const CURSOR: &str = "▏";

    fn question() -> RowKey {
        RowKey::Request(RequestKey::Inbound(MessageId::new("q3")))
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

    /// The option the open choice highlights.
    fn highlighted(state: &State) -> Option<usize> {
        match state.modal.as_deref().map(|open| &open.body) {
            Some(Body::Choice(dialog)) => Some(dialog.highlighted()),
            _ => None,
        }
    }

    /// What the open write box holds as the answer.
    fn written_text(state: &State) -> Option<Value> {
        match state.modal.as_deref().map(|open| &open.body) {
            Some(Body::Form(dialog)) => dialog.state.value(YOUR_ANSWER),
            _ => None,
        }
    }

    /// The command line the option at `index` stands for on the question.
    fn option_line(index: usize) -> String {
        let view = fixtures::view();
        let key = question();
        let target = Target {
            key: Some(&key),
            view: &view,
            now: fixtures::now(),
        };
        (OPTIONS[index].command)(&target).expect("each option names its command")
    }

    /// The Inbox on the question, read in the pane, with `a` pressed: the
    /// choice.
    fn choice_open(width: u16, height: u16) -> Harness {
        let mut harness = open_on(width, height, fixtures::view());
        select(state_of(&mut harness), &question());
        press(&mut harness, KeyCode::Enter);
        press(&mut harness, KeyCode::Char('a'));
        harness.draw();
        harness
    }

    fn write_box_open(width: u16, height: u16) -> Harness {
        let mut harness = choice_open(width, height);
        press(&mut harness, KeyCode::Enter);
        harness.draw();
        harness
    }

    /// The write box with two lines of an answer typed.
    fn written(width: u16, height: u16) -> Harness {
        let mut harness = write_box_open(width, height);
        press_text(&mut harness, FIRST_LINE);
        press(&mut harness, KeyCode::Enter);
        press_text(&mut harness, SECOND_LINE);
        harness.draw();
        harness
    }

    /// Checks what choosing the option at `index` led to: the write box, the
    /// attach line for the composer, or a dismissal's core job.
    fn assert_chose(index: usize, state: &State, outcome: PopupOutcome) {
        match (index, outcome) {
            (ANSWER, PopupOutcome::None) => {
                assert!(written_text(state).is_some(), "the write box is not open");
            }
            (ATTACH, PopupOutcome::ToComposer(line)) => {
                assert_eq!(line, command_line(&option_line(ATTACH)));
                assert!(line.ends_with(ATTACH_FLAG), "{line}");
            }
            (DISMISS | SILENTLY, PopupOutcome::Run(PopupJob::Core(_))) => {
                assert!(state.modal.is_none(), "{index}");
            }
            (index, _) => panic!("option {index} led somewhere else"),
        }
    }

    #[test]
    fn the_answer_screens_snapshot() {
        type Open = fn(u16, u16) -> Harness;
        let states: [(&str, Open); 2] = [("answer_choice", choice_open), ("answer_write", written)];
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
    fn the_write_box_keeps_its_place_and_its_text_as_the_terminal_resizes() {
        let mut harness = written(120, 36);
        for (width, height) in [(120, 36), (80, 24), (200, 60), (120, 36)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal.draw(|frame| harness.app.render(frame)).unwrap();
            let rows =
                assert_placed_as_a_form(terminal.backend().buffer(), "Answer ephemeris (Maki)");
            assert!(rows.iter().any(|row| row.contains(FIRST_LINE)), "{rows:#?}");
            assert!(
                rows.iter()
                    .any(|row| row.contains(&format!("{SECOND_LINE}{CURSOR}"))),
                "{rows:#?}"
            );
        }
    }

    #[test]
    fn the_choice_is_titled_by_the_asker_and_leads_with_the_question() {
        let mut harness = choice_open(120, 36);
        let screen = harness.draw();
        assert!(screen.contains("Answer ephemeris (Maki)"), "{screen}");
        assert!(
            screen.contains(&format!("{BAR}Should I rebase parser-fix")),
            "{screen}"
        );
        assert!(screen.contains(&option_line(ANSWER).replacen(NO_TEXT, TEXT_TO_WRITE, 1)));
        let state = state_of(&mut harness);
        assert_eq!(
            state.modal.as_deref().map(|open| open.kind),
            Some(Modal::Answer)
        );
        assert_eq!(highlighted(state), Some(ANSWER));
    }

    #[test]
    fn every_key_the_choice_names_does_what_it_says() {
        for key in hint_keys(CHOICE_HINTS) {
            match key {
                k if k == ARROWS => {
                    let mut harness = choice_open(120, 36);
                    press(&mut harness, KeyCode::Down);
                    assert_eq!(highlighted(state_of(&mut harness)), Some(ATTACH));
                    press(&mut harness, KeyCode::Up);
                    assert_eq!(highlighted(state_of(&mut harness)), Some(ANSWER));
                }
                "1-4" => {
                    for (index, digit) in ['1', '2', '3', '4'].into_iter().enumerate() {
                        let mut harness = choice_open(120, 36);
                        let state = state_of(&mut harness);
                        let outcome = state.on_key(PopupKey::Act(digit), &CX);
                        assert_chose(index, state, outcome);
                    }
                }
                "Enter" => {
                    for index in 0..OPTIONS.len() {
                        let mut harness = choice_open(120, 36);
                        for _ in 0..index {
                            press(&mut harness, KeyCode::Down);
                        }
                        let state = state_of(&mut harness);
                        let outcome = state.on_key(PopupKey::Enter, &CX);
                        assert_chose(index, state, outcome);
                    }
                }
                "c" => {
                    for index in 0..OPTIONS.len() {
                        let mut harness = choice_open(120, 36);
                        for _ in 0..index {
                            press(&mut harness, KeyCode::Down);
                        }
                        press(&mut harness, KeyCode::Char('c'));
                        assert_eq!(harness.app.top_popup(), None, "{index}");
                        assert_eq!(
                            harness.app.composer_text(),
                            command_line(&option_line(index)),
                            "{index}"
                        );
                    }
                }
                "Esc" => {
                    let mut harness = choice_open(120, 36);
                    press(&mut harness, KeyCode::Esc);
                    assert!(state_of(&mut harness).modal.is_none());
                    assert_eq!(harness.app.top_popup(), Some(PopupId::Mesh));
                }
                key => panic!("no test presses {key}"),
            }
        }
    }

    /// Each option's line is a `.mesh` verb's, on the highlighted question.
    #[test]
    fn each_option_stands_for_a_mesh_verb_on_the_question() {
        for index in 0..OPTIONS.len() {
            let line = option_line(index);
            let verb = COMMANDS
                .iter()
                .find(|verb| line.starts_with(&format!(".mesh {} {} ", verb.group, verb.verb)))
                .unwrap_or_else(|| panic!("no verb runs {line}"));
            let head = format!(".mesh {} {} ", verb.group, verb.verb);
            assert!(line[head.len()..].starts_with("q3"), "{line}");
        }
    }

    #[test]
    fn every_key_the_write_box_names_does_what_it_says() {
        for key in hint_keys(FORM_HINTS) {
            let mut harness = write_box_open(120, 36);
            match key {
                "Ctrl+S" => {
                    press_text(&mut harness, "soon");
                    let state = state_of(&mut harness);
                    let outcome = state.on_key(PopupKey::Text(ctrl_s()), &CX);
                    assert!(matches!(outcome, PopupOutcome::Run(PopupJob::Core(_))));
                    assert!(state.modal.is_none());
                }
                "Tab" => {
                    press(&mut harness, KeyCode::Tab);
                    press_text(&mut harness, "x");
                    let state = state_of(&mut harness);
                    assert_eq!(written_text(state), Some(Value::Text("x".to_string())));
                }
                "Esc" => {
                    press(&mut harness, KeyCode::Esc);
                    assert!(state_of(&mut harness).modal.is_none());
                    assert_eq!(harness.app.top_popup(), Some(PopupId::Mesh));
                }
                key => panic!("no test presses {key}"),
            }
        }
    }

    #[test]
    fn the_write_box_holds_both_lines_and_sends_nothing_empty() {
        let mut harness = written(120, 36);
        assert_eq!(
            written_text(state_of(&mut harness)),
            Some(Value::Text(format!("{FIRST_LINE}\n{SECOND_LINE}")))
        );

        let mut harness = write_box_open(120, 36);
        let state = state_of(&mut harness);
        let outcome = state.on_key(PopupKey::Text(ctrl_s()), &CX);
        assert!(matches!(outcome, PopupOutcome::None));
        assert!(written_text(state).is_some());
    }

    #[test]
    fn a_long_asker_stays_on_the_to_row() {
        let long = "ephemeris-".repeat(10);
        let view = fixtures::view_with(|view| {
            for session in view
                .people
                .iter_mut()
                .flat_map(|person| &mut person.sessions)
            {
                if session.name == "ephemeris" {
                    session.name = long.clone();
                }
            }
        });
        let mut harness = open_on(120, 36, view);
        select(state_of(&mut harness), &question());
        press(&mut harness, KeyCode::Char('a'));
        press(&mut harness, KeyCode::Enter);
        let screen = harness.draw();
        let rows: Vec<&str> = screen.lines().collect();
        let to = rows
            .iter()
            .position(|row| row.contains(&format!("│ {TO:<HEADER_LABEL_WIDTH$}ephemeris")))
            .unwrap_or_else(|| panic!("{screen}"));
        assert!(rows[to + 1].contains(ANSWERING), "{screen}");
    }

    #[test]
    fn the_write_boxs_same_as_line_quotes_the_text_written() {
        let mut harness = write_box_open(120, 36);
        let screen = harness.draw();
        let unwritten = command_line(&option_line(ANSWER)).replacen(NO_TEXT, TEXT_TO_WRITE, 1);
        assert!(screen.contains(&format!("Same as {unwritten}")), "{screen}");

        press_text(&mut harness, FIRST_LINE);
        let screen = harness.draw();
        let quoted = "\"Wait for my merge, I'll push it…\""; // debris-exempt: the ellipsis is drawn
        let written = command_line(&option_line(ANSWER)).replacen(NO_TEXT, quoted, 1);
        assert!(screen.contains(&format!("Same as {written}")), "{screen}");
    }

    #[test]
    fn x_on_a_question_opens_the_choice_on_the_dismissal() {
        let mut harness = open_on(120, 36, fixtures::view());
        select(state_of(&mut harness), &question());
        press(&mut harness, KeyCode::Char('x'));
        let screen = harness.draw();
        assert_eq!(highlighted(state_of(&mut harness)), Some(DISMISS));
        assert!(screen.contains(&option_line(DISMISS)), "{screen}");
    }

    #[test]
    fn only_an_answer_line_is_claimed() {
        let line = ".mesh envoy answer q-3 \"\"";
        assert_eq!(claims_line(line).as_deref(), Some("q-3"));
        assert!(matches!(
            open_for_line(line),
            Some((PopupId::Mesh, PopupFocus(id))) if id == "q-3"
        ));
        for refused in [
            ".mesh envoy dismiss q-3",
            ".mesh envoy answer",
            ".mesh envoy answers q-3",
            ".mesh messaging send q-3 \"\"",
            "hello",
        ] {
            assert_eq!(claims_line(refused), None, "{refused}");
            assert!(open_for_line(refused).is_none(), "{refused}");
        }
    }

    #[test]
    fn focus_opens_the_choice_on_its_question_over_the_inbox() {
        let mut state = loaded(fixtures::view());
        state.on_key(PopupKey::Tab, &CX);
        assert_eq!(state.tab, Tab::Requests);
        state.focus(PopupFocus("q3".to_string()));
        assert_eq!(state.tab, Tab::Inbox);
        assert_eq!(state.selected_key(), Some(question()));
        assert_eq!(highlighted(&state), Some(ANSWER));

        let mut state = loaded(fixtures::view());
        state.on_key(PopupKey::Tab, &CX);
        state.focus(PopupFocus("gone".to_string()));
        assert_eq!(state.tab, Tab::Inbox);
        assert!(state.modal.is_none());
        assert!(state.pending.is_none());
    }

    #[test]
    fn c_on_an_answer_notice_opens_the_area_on_its_question() {
        let mut harness = Harness::with_control(120, 36);
        harness.app.handle_msg(UiMsg::MeshNotice {
            source: NoticeSource::Message,
            who: "ephemeris (Maki)".to_string(),
            summary: "envoy escalated to you".to_string(),
            body: "Should I rebase parser-fix onto main first?".to_string(),
            next_step: Some(".mesh envoy answer q3 \"\"".to_string()),
        });
        harness
            .app
            .handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::ALT));
        assert!(matches!(
            harness.app.overlay_kind(),
            Some(OverlayKind::Notices)
        ));
        press(&mut harness, KeyCode::Enter);
        press(&mut harness, KeyCode::Char('c'));

        assert_eq!(harness.app.top_popup(), Some(PopupId::Mesh));
        assert_eq!(harness.app.composer_text(), "");
        assert!(state_of(&mut harness).modal.is_none());
        let Some(popup @ Popup::Mesh(_)) = harness.app.open_popup_mut(PopupId::Mesh) else {
            panic!("the mesh area is not open");
        };
        popup.set_data(PopupData::Mesh(Data {
            view: Box::new(fixtures::view()),
            read_at: fixtures::now(),
        }));
        let state = state_of(&mut harness);
        assert_eq!(state.selected_key(), Some(question()));
        assert_eq!(highlighted(state), Some(ANSWER));
    }

    #[tokio::test]
    async fn a_reply_with_no_mesh_running_is_refused() {
        let app = AppState::test_with(|_| {});
        let abort = create_abort_signal();
        for job in [
            send_answer("q3".to_string(), "soon".to_string()),
            dismiss("q3".to_string(), true),
        ] {
            let cx = CoreCx {
                app: &app,
                abort: &abort,
                prompter: &ScriptedPrompter::refusing(),
            };
            let error = job(cx).await.err().expect("no mesh runs in the test");
            assert_eq!(error.to_string(), MESH_OFF);
        }
    }
}
