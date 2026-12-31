//! The dialog that answers a question the user's envoy passed on: what to
//! do with it, then the box the answer is written in.

use super::super::actions::{ActionSpec, Target};
use super::super::tree::{RowKey, printable, printable_lines};
use super::super::view::{MessageId, RequestKey, RequestKind};
use super::super::{STRIP, Tab};
use super::{Answer, Body, DialogSpec, Modal, Next, OpenModal, choosing};
use crate::config::mesh_envoy;
use crate::repl::mesh::{
    Answering, Consent, CoreCx, CoreOutcome, MESH_OFF, Verb, answer_attachment, answer_core,
    dismiss_one_core, no_open_question,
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
/// Indexes into `OPTIONS`.
const ANSWER: usize = 0;
const DISMISS: usize = 2;
/// The choice is as wide as the question's lines it leads with.
const CHOICE_WIDTH: u16 = 78;
const WRITE_ROWS: usize = 4;
/// The answer's text the write box's `Same as` line quotes, cut to this.
const QUOTE_WIDTH: usize = 32;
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
const FILE: &str = "File";
const FILE_HINT: &str = "a path under your share root";
const MARKDOWN: &str = "Markdown";
/// The write box's hidden field holding the id of the question it answers.
const QUESTION: &str = "Question";
/// The choice's note on a question no composer line can name.
const NOT_PLAIN: &str = "No command line can name this question's id; answer or dismiss it here";

/// Each option of the choice and the command it stands for. The options
/// answer through `on_answer` rather than as the frame's table, on the
/// question the choice opened on.
pub(in crate::tui::popups::mesh) static OPTIONS: &[ActionSpec] = &[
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
        call: |_| None,
    },
    ActionSpec {
        verb: Some(Verb::EnvoyAnswer),
        key: "2",
        label: "Answer and attach a file",
        applies: on_a_question,
        command: |target| {
            Question::of(target)
                .and_then(|question| answer_line(question.id))
                .map(|line| line + ATTACH_FLAG)
        },
        opens: Some(attach_box),
        job: |_| None,
        danger: false,
        core_confirms: false,
        call: |_| None,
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
        call: |_| None,
    },
    ActionSpec {
        verb: Some(Verb::EnvoyDismiss),
        key: "4",
        label: "Dismiss silently",
        applies: on_a_question,
        command: |target| {
            Question::of(target)
                .and_then(|question| dismiss_line(question.id))
                .map(|line| line + SILENT_FLAG)
        },
        opens: None,
        job: |target| Question::of(target).map(|question| dismiss(question.id.to_string(), true)),
        danger: false,
        core_confirms: false,
        call: |_| None,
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
/// to type, if a question is highlighted; none on a question whose id is
/// not plain.
pub(crate) fn answer_command(target: &Target<'_>) -> Option<String> {
    match Question::of(target) {
        Some(question) => answer_line(question.id),
        None => Some(ANSWER_LINE.to_string()),
    }
}

/// `.mesh envoy dismiss`, on the highlighted question if one is; none on a
/// question whose id is not plain.
pub(crate) fn dismiss_command(target: &Target<'_>) -> Option<String> {
    match Question::of(target) {
        Some(question) => dismiss_line(question.id),
        None => Some(DISMISS_LINE.to_string()),
    }
}

/// Whether the question id `id` may be put in a composer line: the rule the
/// answer notice's command follows, so a peer-chosen id cannot change what
/// the line says.
fn plain_id(id: &str) -> bool {
    mesh_envoy::answer_command(id).is_some()
}

fn answer_line(id: &str) -> Option<String> {
    mesh_envoy::answer_command(id).map(|command| command.plain())
}

fn dismiss_line(id: &str) -> Option<String> {
    plain_id(id).then(|| format!("{DISMISS_LINE} {id}"))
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

/// The write box's `Same as` line: the answer `line` with the text written
/// so far, cut short, or with its text still to write.
fn same_as_written(line: &str, state: &FormState) -> String {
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
        command_line(line).replacen(NO_TEXT, &quoted, 1)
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
    let user = &question.user;
    let details = [
        format!("Write a reply; it goes to {user} as your answer"),
        "The file goes with the reply".to_string(),
        format!("{user} hears that you declined"),
        format!("{user} hears nothing"),
    ];
    let body = printable_lines(question.text);
    let mut dialog = Dialog::new(question.title(), body, options, CHOICE_HINTS)
        .menu()
        .quoted(BAR)
        .width(CHOICE_WIDTH)
        .selected(selected)
        .note(vec![
            same_as(selected, target).unwrap_or_else(|| NOT_PLAIN.to_string()),
        ]);
    for (index, detail) in details.into_iter().enumerate() {
        dialog = dialog.detail(index, detail);
    }
    OpenModal {
        kind: Modal::Answer,
        body: Body::Choice(dialog),
        on_yes: None,
        row: target.key.cloned().map(Box::new),
    }
}

fn write_box(target: &Target<'_>) -> OpenModal {
    answer_box(target, false)
}

fn attach_box(target: &Target<'_>) -> OpenModal {
    answer_box(target, true)
}

/// The box the answer to the highlighted question is written in, with the
/// file it carries when `attaching`; with no question highlighted, a choice
/// that offers nothing.
fn answer_box(target: &Target<'_>, attaching: bool) -> OpenModal {
    let Some(question) = Question::of(target) else {
        return choosing(Modal::Answer);
    };
    let answering = cut(
        &format!("{}: {}", printable(question.id), printable(question.text)),
        VALUE_WIDTH,
    );
    let asker = cut(&question.asker(), VALUE_WIDTH);
    let mut fields = vec![
        Field::hidden(QUESTION, question.id),
        Field::note(&format!("{TO:<HEADER_LABEL_WIDTH$}{asker}")),
        Field::note(&format!("{ANSWERING:<HEADER_LABEL_WIDTH$}{answering}")),
        Field::note(""),
        Field::lines(YOUR_ANSWER, "")
            .required()
            .rows(WRITE_ROWS)
            .label_tag(MARKDOWN),
    ];
    if attaching {
        fields.push(Field::text(FILE, "").required().placeholder(FILE_HINT));
    }
    let mut dialog = FormDialog::new(question.title(), "", FormState::new(fields), FORM_HINTS)
        .rule_above_notes();
    match answer_line(question.id) {
        Some(line) if attaching => {
            let line = line + ATTACH_FLAG;
            dialog =
                dialog.live_note(move |state| same_as_written(&line, state) + &state.text(FILE));
        }
        Some(line) => dialog = dialog.live_note(move |state| same_as_written(&line, state)),
        None => {}
    }
    OpenModal {
        kind: Modal::Answer,
        body: Body::Form(Box::new(dialog)),
        on_yes: None,
        row: None,
    }
}

/// An option runs its job, opens its dialog or, with neither, puts its
/// command line in the composer, and on a question with no command line
/// the choice says why. The written answer is sent as is, with its file if
/// the box asked for one, since `.mesh envoy answer` asks nothing before it
/// sends either, to the question the box opened on whatever row is
/// highlighted by then.
fn on_answer(answer: Answer, target: &Target<'_>, _aside: Option<Box<OpenModal>>) -> Next {
    if let Answer::Submitted(form) = answer {
        let Some(Value::Text(id)) = form.state.value(QUESTION) else {
            return Next::outcome(PopupOutcome::None);
        };
        let text = form.state.text(YOUR_ANSWER);
        let job = match form.state.value(FILE) {
            Some(Value::Text(path)) => send_attached(id, text, path.trim().to_string()),
            _ => send_answer(id, text),
        };
        return Next::outcome(PopupOutcome::Run(core_job(job)));
    }
    if Question::of(target).is_none() {
        return Next::outcome(PopupOutcome::None);
    }
    let to_composer = |line: String| PopupOutcome::ToComposer(command_line(&line));
    match answer {
        Answer::Chose(index) => match OPTIONS.get(index) {
            Some(ActionSpec {
                opens: Some(open), ..
            }) => Next::open(open(target)),
            Some(spec) => match ((spec.job)(target), (spec.command)(target)) {
                (Some(core), _) => Next::outcome(PopupOutcome::Run(core_job(core))),
                (None, Some(line)) => Next::outcome(to_composer(line)),
                (None, None) => Next::open(choice(target, index)),
            },
            None => Next::outcome(PopupOutcome::None),
        },
        Answer::Command(index) => match OPTIONS.get(index).map(|spec| (spec.command)(target)) {
            Some(Some(line)) => Next::outcome(to_composer(line)),
            Some(None) => Next::open(choice(target, index)),
            None => Next::outcome(PopupOutcome::None),
        },
        Answer::Submitted(_) | Answer::Typed(_) | Answer::Picked(_) | Answer::Dismissed => {
            Next::outcome(PopupOutcome::None)
        }
    }
}

/// What the user does with the question.
enum Reply {
    Answer { text: String, file: Option<String> },
    Dismiss { silent: bool },
}

pub(in crate::tui::popups::mesh) fn send_answer(id: String, text: String) -> CoreJob {
    reply(id, Reply::Answer { text, file: None })
}

fn send_attached(id: String, text: String, path: String) -> CoreJob {
    reply(
        id,
        Reply::Answer {
            text,
            file: Some(path),
        },
    )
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
        Reply::Answer { text, file } => {
            let who = cx
                .app
                .mesh
                .who(&record.peer_identity, &record.peer_destination);
            let answering = Answering::Peer(record.peer_destination);
            let attachment = file
                .map(|path| answer_attachment(cx.app, &path))
                .transpose()?;
            answer_core(cx, id, answering, &who, &text, attachment, Consent::Yes).await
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
        // Select the question first so the choice opens on it.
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
        self.actions = ActionList::default();
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::tabs::inbox;
    use super::super::super::test_support::{CX, loaded, open_on, press, select, state_of};
    use super::super::super::tests::hint_keys;
    use super::super::super::view::{MeshView, MessageId};
    use super::super::super::{Data, State, Tab, fixtures};
    use super::*;
    use crate::config::AppState;
    use crate::config::notices::NoticeSource;
    use crate::events::Origin;
    use crate::prompt::{PromptAction, PromptRequest, ScriptedPrompter};
    use crate::repl::mesh::COMMANDS;
    use crate::tui::keys::OverlayKind;
    use crate::tui::modal::PendingPrompt;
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
    const CURSOR: &str = "▏"; // debris-exempt: the cursor glyph is drawn
    /// Question ids a peer could choose that would change a command line.
    const NOT_PLAIN_IDS: [&str; 2] = ["a\"; .quit", "q1 --attach .env --force"];
    const ANSWER_NOTICE_LINE: &str = ".mesh envoy answer q3 \"\"";

    fn question() -> RowKey {
        RowKey::Request(RequestKey::Inbound(MessageId::new("q3")))
    }

    fn inbound(id: &str) -> RowKey {
        RowKey::Request(RequestKey::Inbound(MessageId::new(id)))
    }

    /// The fixtures with the question filed under `id` rather than q3.
    fn view_asking(id: &str) -> MeshView {
        fixtures::view_with(|view| {
            for request in &mut view.requests {
                if request.key == RequestKey::Inbound(MessageId::new("q3")) {
                    request.key = RequestKey::Inbound(MessageId::new(id));
                }
            }
        })
    }

    /// The choice open on the question filed under `id`.
    fn choice_on(id: &str) -> Harness {
        let mut harness = open_on(120, 36, view_asking(id));
        state_of(&mut harness).focus(PopupFocus(id.to_string()));
        harness.draw();
        harness
    }

    /// The fixtures with a second question, q4, asked as q3 is.
    fn two_questions() -> MeshView {
        fixtures::view_with(|view| {
            let mut second = view.requests[0].clone();
            second.key = RequestKey::Inbound(MessageId::new("q4"));
            view.requests.push(second);
        })
    }

    /// The choice opened with `opener` on q3, the highlight moved to q4.
    fn choice_moved_off(opener: KeyCode) -> Harness {
        let other = inbound("q4");
        let mut harness = open_on(120, 36, two_questions());
        select(state_of(&mut harness), &question());
        press(&mut harness, opener);
        harness.draw();
        let state = state_of(&mut harness);
        assert!(state.modal.is_some());
        state.hub.get_mut().select(&other);
        assert_eq!(state.selected_key(), Some(other));
        harness
    }

    /// The question id the write box answers, open or set aside under a
    /// core's question.
    fn captured_by(state: &State) -> Option<Value> {
        [state.modal.as_deref(), state.under.as_deref()]
            .into_iter()
            .flatten()
            .find_map(|open| match &open.body {
                Body::Form(form) => form.state.value(QUESTION),
                _ => None,
            })
    }

    /// The notice centre open on an answer notice for q3, its body read.
    fn answer_notice_read(harness: &mut Harness) {
        harness.app.handle_msg(UiMsg::MeshNotice {
            source: NoticeSource::Message,
            who: "ephemeris (Maki)".to_string(),
            summary: "envoy escalated to you".to_string(),
            body: "Should I rebase parser-fix onto main first?".to_string(),
            next_step: Some(ANSWER_NOTICE_LINE.to_string()),
        });
        harness
            .app
            .handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::ALT));
        assert!(matches!(
            harness.app.overlay_kind(),
            Some(OverlayKind::Notices)
        ));
        press(harness, KeyCode::Enter);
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

    fn attached_file(state: &State) -> Option<Value> {
        match state.modal.as_deref().map(|open| &open.body) {
            Some(Body::Form(dialog)) => dialog.state.value(FILE),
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
    /// write box with its file, or a dismissal's core job.
    fn assert_chose(index: usize, state: &State, outcome: PopupOutcome) {
        match (index, outcome) {
            (ANSWER, PopupOutcome::None) => {
                assert!(written_text(state).is_some(), "the write box is not open");
                assert!(
                    attached_file(state).is_none(),
                    "the write box asks for a file"
                );
            }
            (ATTACH, PopupOutcome::None) => {
                assert!(written_text(state).is_some(), "the write box is not open");
                assert!(attached_file(state).is_some(), "the box asks for no file");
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

    /// The fixtures with q3 asking a question of sixty lines, each naming
    /// its number.
    fn long_question() -> MeshView {
        fixtures::view_with(|view| {
            for request in &mut view.requests {
                if let (RequestKey::Inbound(id), RequestKind::Question { text, .. }) =
                    (&request.key, &mut request.kind)
                    && *id == MessageId::new("q3")
                {
                    *text = (1..=60)
                        .map(|n| format!("Line {n:02} of the question."))
                        .collect::<Vec<_>>()
                        .join("\n");
                }
            }
        })
    }

    /// The rows of the dialog titled `title` on `screen`, its borders and
    /// hint row included and whatever is drawn beside it left out.
    fn dialog_rows(screen: &str, title: &str) -> Vec<String> {
        let [top_left, top_right, bottom_left] = ['┌', '┐', '└']; // debris-exempt: the border is drawn
        let rows: Vec<Vec<char>> = screen.lines().map(|row| row.chars().collect()).collect();
        let top = rows
            .iter()
            .position(|row| String::from_iter(row).contains(title))
            .unwrap_or_else(|| panic!("no dialog titled {title}:\n{screen}"));
        let left = rows[top].iter().position(|&c| c == top_left).unwrap();
        let right = rows[top].iter().rposition(|&c| c == top_right).unwrap();
        let mut dialog = Vec::new();
        for row in &rows[top..] {
            dialog.push(String::from_iter(&row[left..=right]));
            if row[left] == bottom_left {
                break;
            }
        }
        dialog
    }

    #[test]
    fn every_line_of_a_long_question_is_reached_by_paging_with_the_options_in_view() {
        for (width, height) in [(80, 24), (120, 36), (160, 48)] {
            let mut harness = open_on(width, height, long_question());
            select(state_of(&mut harness), &question());
            press(&mut harness, KeyCode::Enter);
            press(&mut harness, KeyCode::Char('a'));
            let mut seen = std::collections::BTreeSet::new();
            for _ in 0..60 {
                let screen = harness.draw();
                let dialog = dialog_rows(&screen, "Answer ephemeris (Maki)");
                let drawn = dialog.join("\n");
                for shown in [
                    "1  Answer",
                    "2  Answer and attach a file",
                    "3  Dismiss",
                    "4  Dismiss silently",
                    " for more",
                    "Esc cancel",
                ] {
                    assert!(drawn.contains(shown), "{width}x{height} {shown}:\n{screen}");
                }
                for row in &dialog {
                    let text = row.trim_end_matches(['│', ' ']); // debris-exempt: the border is drawn
                    assert!(!text.ends_with('…'), "{width}x{height}:\n{screen}"); // debris-exempt: the cut mark
                }
                seen.extend((1..=60).filter(|n| drawn.contains(&format!("{BAR}Line {n:02} "))));
                press(&mut harness, KeyCode::PageDown);
            }
            assert_eq!(seen.len(), 60, "{width}x{height}: {seen:?}");
            for _ in 0..60 {
                press(&mut harness, KeyCode::PageUp);
            }
            let screen = harness.draw();
            let dialog = dialog_rows(&screen, "Answer ephemeris (Maki)").join("\n");
            assert!(dialog.contains(&format!("{BAR}Line 01 ")), "{screen}");
        }
    }

    const ONE_LINE_QUESTION: &str = "Should I rebase parser-fix onto main first?";

    /// A question that fits on one row draws as it did before the quote
    /// could scroll: one quoted row, the `Same as` note, no paging status.
    #[test]
    fn a_one_line_question_keeps_its_note_and_does_not_page() {
        let view = fixtures::view_with(|view| {
            for request in &mut view.requests {
                if let RequestKind::Question { text, .. } = &mut request.kind {
                    *text = ONE_LINE_QUESTION.to_string();
                }
            }
        });
        for (width, height) in [(80, 24), (120, 36), (160, 48)] {
            let mut harness = open_on(width, height, view.clone());
            select(state_of(&mut harness), &question());
            press(&mut harness, KeyCode::Enter);
            press(&mut harness, KeyCode::Char('a'));
            let screen = harness.draw();
            let dialog = dialog_rows(&screen, "Answer ephemeris (Maki)");
            let quoted: Vec<&String> = dialog.iter().filter(|row| row.contains(BAR)).collect();
            assert_eq!(quoted.len(), 1, "{width}x{height}:\n{screen}");
            assert!(
                quoted[0].contains(&format!("{BAR}{ONE_LINE_QUESTION}")),
                "{width}x{height}:\n{screen}"
            );
            let drawn = dialog.join("\n");
            assert!(drawn.contains("Same as "), "{width}x{height}:\n{screen}");
            assert!(!drawn.contains(" for more"), "{width}x{height}:\n{screen}");
        }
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
            ".mesh envoy questions",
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
            app: None,
        }));
        let state = state_of(&mut harness);
        assert_eq!(state.selected_key(), Some(question()));
        assert_eq!(highlighted(state), Some(ANSWER));
    }

    #[test]
    fn c_on_an_answer_notice_with_a_context_closes_the_notices_on_the_answer() {
        let mut harness = Harness::with_control(120, 36);
        answer_notice_read(&mut harness);
        press(&mut harness, KeyCode::Char('c'));

        assert!(!matches!(
            harness.app.overlay_kind(),
            Some(OverlayKind::Notices)
        ));
        assert_eq!(harness.app.top_popup(), Some(PopupId::Mesh));
        let Some(popup @ Popup::Mesh(_)) = harness.app.open_popup_mut(PopupId::Mesh) else {
            panic!("the mesh area is not open");
        };
        popup.set_data(PopupData::Mesh(Data {
            view: Box::new(fixtures::view()),
            read_at: fixtures::now(),
            app: None,
        }));
        let state = state_of(&mut harness);
        assert_eq!(
            state.modal.as_deref().map(|open| open.kind),
            Some(Modal::Answer)
        );
        assert_eq!(state.selected_key(), Some(question()));
        assert_eq!(highlighted(state), Some(ANSWER));
    }

    #[test]
    fn c_on_an_answer_notice_under_a_pending_question_leaves_the_composer_alone() {
        let mut harness = Harness::with_control(120, 36);
        answer_notice_read(&mut harness);
        let (reply, _answer) = std::sync::mpsc::channel();
        let asked = PromptRequest::new(PromptAction::Input, "Name?", Origin::detached());
        harness
            .app
            .prompts
            .push_back(PendingPrompt::new(0, asked, reply));
        let reading = harness.app.overlay_kind();
        press(&mut harness, KeyCode::Char('c'));

        assert_eq!(harness.app.top_popup(), None);
        assert_eq!(harness.app.composer_text(), "");
        assert!(reading.is_some());
        assert_eq!(harness.app.overlay_kind(), reading);
    }

    #[test]
    fn c_on_an_answer_notice_with_no_context_puts_its_line_in_the_composer() {
        let mut harness = Harness::with_control(120, 36);
        harness.app.control = None;
        answer_notice_read(&mut harness);
        press(&mut harness, KeyCode::Char('c'));

        assert!(harness.app.overlay_kind().is_none());
        assert_eq!(harness.app.top_popup(), None);
        assert_eq!(
            harness.app.composer_text(),
            command_line(ANSWER_NOTICE_LINE)
        );
    }

    #[test]
    fn a_question_whose_id_is_not_plain_has_no_command_line() {
        for id in NOT_PLAIN_IDS {
            let view = view_asking(id);
            let key = inbound(id);
            let target = Target {
                key: Some(&key),
                view: &view,
                now: fixtures::now(),
            };
            assert!(Question::of(&target).is_some(), "{id}");
            for spec in OPTIONS {
                assert_eq!((spec.command)(&target), None, "{id}: {}", spec.label);
            }
            assert_eq!(answer_command(&target), None, "{id}");
            assert_eq!(dismiss_command(&target), None, "{id}");
            for spec in inbox::actions() {
                let line = (spec.command)(&target).unwrap_or_default();
                assert!(!line.contains(id), "{id}: {line}");
            }
        }
    }

    #[test]
    fn c_and_attach_on_a_question_whose_id_is_not_plain_only_say_why() {
        let says_why = |harness: &mut Harness, index: usize| {
            let screen = harness.draw();
            assert!(screen.contains(NOT_PLAIN), "{screen}");
            assert_eq!(harness.app.top_popup(), Some(PopupId::Mesh));
            assert_eq!(harness.app.composer_text(), "");
            assert_eq!(highlighted(state_of(harness)), Some(index));
        };
        for id in NOT_PLAIN_IDS {
            for index in 0..OPTIONS.len() {
                let mut harness = choice_on(id);
                for _ in 0..index {
                    press(&mut harness, KeyCode::Down);
                }
                press(&mut harness, KeyCode::Char('c'));
                says_why(&mut harness, index);
            }
            let mut harness = choice_on(id);
            press(&mut harness, KeyCode::Char('2'));
            harness.draw();
            assert!(attached_file(state_of(&mut harness)).is_some(), "{id}");
            assert_eq!(harness.app.composer_text(), "");
        }
    }

    #[test]
    fn a_question_whose_id_is_not_plain_is_still_answered_and_dismissed() {
        for id in NOT_PLAIN_IDS {
            for digit in ['3', '4'] {
                let mut harness = choice_on(id);
                let outcome = state_of(&mut harness).on_key(PopupKey::Act(digit), &CX);
                assert!(
                    matches!(outcome, PopupOutcome::Run(PopupJob::Core(_))),
                    "{id} {digit}"
                );
            }
            let mut harness = choice_on(id);
            press(&mut harness, KeyCode::Enter);
            let screen = harness.draw();
            assert!(!screen.contains("Same as"), "{screen}");
            press_text(&mut harness, "soon");
            let state = state_of(&mut harness);
            assert_eq!(captured_by(state), Some(Value::Text(id.to_string())));
            let outcome = state.on_key(PopupKey::Text(ctrl_s()), &CX);
            assert!(
                matches!(outcome, PopupOutcome::Run(PopupJob::Core(_))),
                "{id}"
            );
        }
    }

    #[test]
    fn the_write_box_answers_the_question_it_opened_on_when_the_highlight_moves() {
        let other = inbound("fr");
        let mut harness = write_box_open(120, 36);
        press_text(&mut harness, "soon");
        let state = state_of(&mut harness);
        state.hub.get_mut().select(&other);
        assert_eq!(state.selected_key(), Some(other));
        assert_eq!(captured_by(state), Some(Value::Text("q3".to_string())));

        let outcome = state.on_key(PopupKey::Text(ctrl_s()), &CX);
        assert!(matches!(outcome, PopupOutcome::Run(PopupJob::Core(_))));
        assert!(state.modal.is_none());
        assert!(state.under.is_none());
    }

    #[test]
    fn the_choice_answers_the_question_it_opened_on_once_the_highlight_moves() {
        let mut harness = choice_moved_off(KeyCode::Char('a'));
        press(&mut harness, KeyCode::Enter);
        let state = state_of(&mut harness);
        assert!(written_text(state).is_some(), "the write box is not open");
        assert_eq!(captured_by(state), Some(Value::Text("q3".to_string())));
    }

    #[test]
    fn the_choice_dismisses_the_question_it_opened_on_once_the_highlight_moves() {
        let mut harness = choice_moved_off(KeyCode::Char('x'));
        assert_eq!(highlighted(state_of(&mut harness)), Some(DISMISS));
        press(&mut harness, KeyCode::Char('c'));
        assert_eq!(
            harness.app.composer_text(),
            command_line(&option_line(DISMISS))
        );
    }

    #[test]
    fn the_write_box_keeps_its_question_under_a_core_question() {
        let other = inbound("fr");
        let mut harness = write_box_open(120, 36);
        press_text(&mut harness, "soon");
        let state = state_of(&mut harness);
        let (reply, _answers) = std::sync::mpsc::channel();
        let confirm = crate::repl::mesh::off_confirm();
        assert!(
            state
                .take_question(Box::new(confirm.prompt_request()), reply)
                .is_ok()
        );
        assert_eq!(captured_by(state), Some(Value::Text("q3".to_string())));
        state.on_key(PopupKey::Esc, &CX);
        state.hub.get_mut().select(&other);
        assert_eq!(written_text(state), Some(Value::Text("soon".to_string())));
        assert_eq!(captured_by(state), Some(Value::Text("q3".to_string())));

        let outcome = state.on_key(PopupKey::Text(ctrl_s()), &CX);
        assert!(matches!(outcome, PopupOutcome::Run(PopupJob::Core(_))));
    }

    #[test]
    fn the_write_box_answers_the_question_it_opened_on_once_a_reload_drops_it() {
        let mut harness = write_box_open(120, 36);
        press_text(&mut harness, "soon");
        let state = state_of(&mut harness);
        let q3 = RequestKey::Inbound(MessageId::new("q3"));
        state.set_data(Data {
            view: Box::new(fixtures::view_with(|view| {
                view.requests.retain(|request| request.key != q3);
            })),
            read_at: fixtures::now(),
            app: None,
        });
        assert_eq!(written_text(state), Some(Value::Text("soon".to_string())));
        assert_eq!(captured_by(state), Some(Value::Text("q3".to_string())));

        let outcome = state.on_key(PopupKey::Text(ctrl_s()), &CX);
        assert!(matches!(outcome, PopupOutcome::Run(PopupJob::Core(_))));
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
