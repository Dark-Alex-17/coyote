//! The connect dialog: the invite code `.mesh connect` takes with the scope
//! it asks, then the reply code to send back to whoever invited you.

use super::super::actions::ActionSpec;
use super::super::tree::printable;
use super::super::view::{InviteCode, SessionId, hex_lower};
use super::{Body, DialogSpec, FlowBody, FlowStep, Modal, OpenModal, no_answer};
use crate::config::AppState;
use crate::repl::mesh::{
    ANNOUNCE_WAIT_LEAD, CONNECT_LOST_CODE, CONNECT_REPLY_LEAD, CONNECT_SCOPE_QUESTION,
    CONNECT_SCOPES, CONNECT_WAITING, CodeKind, Connected, Consent, CoreCx, InviteScope,
    capture_core, code_check, connect_confirm, connect_core, connect_scope_of,
};
use crate::tui::keys::PopupPane;
use crate::tui::lend::request_copy;
use crate::tui::popups::kit::actions::command_line;
use crate::tui::popups::kit::form::{Field, FormDialog, FormDialogView, FormEvent, FormState, Ink};
use crate::tui::popups::kit::frame::HintLadder;
use crate::tui::popups::run::{PopupJob, TypedJob};
use crate::tui::popups::{PopupKey, PopupOutcome, RunResult};
use crate::tui::theme::Theme;
use crate::utils::{AbortSignal, create_abort_signal};
use crossterm::event::{KeyCode, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::widgets::Widget;
use std::sync::{Arc, Mutex, PoisonError};

/// The connect dialog is a flow, which takes its own keys and answers.
pub(super) static FLOW: DialogSpec = DialogSpec {
    actions,
    on_answer: no_answer,
};

const MOVE: &str = "↑↓ move"; // debris-exempt: the arrows are the keys
const FORM_HINTS: HintLadder = &[
    &[
        "Enter connect",
        MOVE,
        "Space choose",
        "c command to composer",
        "Esc cancel",
    ],
    &["Enter connect", "c command to composer", "Esc cancel"],
    &["Enter connect", "Esc cancel"],
];
/// The code field has nothing to choose, and takes `c` as a letter while
/// it could continue a code.
const CODE_HINTS: HintLadder = &[
    &["Enter connect", MOVE, "c command to composer", "Esc cancel"],
    &["Enter connect", "c command to composer", "Esc cancel"],
    &["Enter connect", "Esc cancel"],
];
const WAIT_HINTS: HintLadder = &[&["Esc cancel"]];
const CONNECTED_HINTS: HintLadder = &[&["y copy", "Enter done", "Esc done"]];
/// The columns the box takes on a 120-column screen, kept as its share of
/// any other.
const SHARE: u16 = 84;
const NOTE_INDENT: u16 = 2;
const CODE_LABEL_GAP: u16 = 4;
const CODE: &str = "Code";
const SCOPE: &str = "Scope";
/// The reply code view's hidden field holding the code `y` copies.
const REPLY_FIELD: &str = "Reply code";
const CONNECTED_TITLE: &str = "Connected";
const CHECKED: &str = "✓ ";
const REFUSED: &str = "✗ ";
const SAME_AS: &str = "Same as ";
const CONNECT_LINE: &str = ".mesh connect";
const CUT: &str = "…"; // debris-exempt: the drawn cut mark
const COPY_FAILED: &str = "Could not copy the code.";

fn actions() -> &'static [ActionSpec] {
    &[]
}

/// What the connect job came to: the reply code, `None` once the wait to
/// hear the inviter was stopped, or the command's refusal.
type Outcome = Arc<Mutex<Option<Result<Option<Connected>, String>>>>;
/// The inviter's session, shortened, while the job waits to hear it.
type Looking = Arc<Mutex<Option<String>>>;
/// Whether the last `y` could not reach the clipboard.
type CopyFailed = Arc<Mutex<bool>>;

fn take<T>(slot: &Mutex<Option<T>>) -> Option<T> {
    slot.lock().unwrap_or_else(PoisonError::into_inner).take()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// The invite code and the scope to trust.
    Code,
    /// The connect job runs; Esc stops a wait to hear the inviter.
    Running,
    /// The reply code to send back.
    Connected,
}

/// The code form, the wait to hear the inviter and the reply code, one box
/// that moves on as the job returns.
struct ConnectFlow {
    stage: Stage,
    form: FormDialog,
    /// Ends the job's wait; shared with each job the flow starts.
    abort: AbortSignal,
    outcome: Outcome,
    looking: Looking,
    copy_failed: CopyFailed,
    /// Why the last connect was refused, shown until the code or the scope
    /// changes.
    refusal: Option<String>,
    /// The verdict and the refusal the code form was built with.
    shown: (Option<String>, Option<String>),
}

impl ConnectFlow {
    fn new() -> Self {
        let scope = CONNECT_SCOPES[0].1;
        Self {
            stage: Stage::Code,
            form: code_form("", scope, false, None),
            abort: create_abort_signal(),
            outcome: Outcome::default(),
            looking: Looking::default(),
            copy_failed: CopyFailed::default(),
            refusal: None,
            shown: (None, None),
        }
    }

    fn open(self) -> OpenModal {
        OpenModal {
            kind: Modal::Connect,
            body: Body::Flow(Box::new(self)),
            on_yes: None,
            row: None,
        }
    }

    fn code_key(&mut self, key: PopupKey) -> FlowStep {
        let state = &self.form.state;
        let code = state.text(CODE);
        let scope = scope(state);
        if pressed(key, 'c') && (state.keys() != Some(CODE_HINTS) || letters_are_keys(&code)) {
            return FlowStep::Run(PopupOutcome::ToComposer(connect_line(&code, scope)));
        }
        match self.form.state.on_key(key) {
            FormEvent::Submit if self.form.state.submit() => self.connect(),
            FormEvent::Unused if key == PopupKey::Esc => FlowStep::Close(PopupOutcome::None),
            FormEvent::Taken => {
                let state = &self.form.state;
                if state.text(CODE) != code || self::scope(state) != scope {
                    self.refusal = None;
                }
                self.show();
                FlowStep::Stay
            }
            FormEvent::Submit | FormEvent::Picked | FormEvent::Unused => FlowStep::Stay,
        }
    }

    /// Rebuilds the code form when its verdict or refusal changed, keeping
    /// what it holds and where the focus is, since a note under the code
    /// field can only be laid out with the fields; else updates the
    /// command line.
    fn show(&mut self) {
        let state = &self.form.state;
        let code = state.text(CODE);
        let scope = scope(state);
        let shown = (verdict(&code), self.refusal.clone());
        if shown == self.shown {
            self.form.set_accent_note(SAME_AS, shown_line(&code, scope));
            return;
        }
        let on_scope = state.keys() != Some(CODE_HINTS);
        self.form = code_form(&code, scope, on_scope, self.refusal.as_deref());
        self.shown = shown;
    }

    /// Connects with the invite code the field holds; the decoder's refusal
    /// of anything else is already under the field.
    fn connect(&mut self) -> FlowStep {
        let state = &self.form.state;
        let code = state.text(CODE);
        if code_check(&code) != Ok(CodeKind::Invite) {
            return FlowStep::Stay;
        }
        let scope = scope(state);
        self.refusal = None;
        self.show();
        self.abort.reset();
        self.stage = Stage::Running;
        let job = connect_job(
            code,
            scope,
            Arc::clone(&self.abort),
            Arc::clone(&self.looking),
            Arc::clone(&self.outcome),
        );
        FlowStep::Run(PopupOutcome::Run(PopupJob::Call(job)))
    }

    fn connected_key(&mut self, key: PopupKey) -> FlowStep {
        if pressed(key, 'y') {
            let copied = request_copy(&self.form.state.text(REPLY_FIELD));
            *self
                .copy_failed
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = !copied;
            return FlowStep::Stay;
        }
        match key {
            PopupKey::Enter | PopupKey::Esc => FlowStep::Close(PopupOutcome::None),
            key => {
                self.form.state.handle(key);
                FlowStep::Stay
            }
        }
    }

    fn looking(&self) -> Option<String> {
        self.looking
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl FlowBody for ConnectFlow {
    fn on_key(&mut self, key: PopupKey) -> FlowStep {
        match self.stage {
            Stage::Code => self.code_key(key),
            Stage::Running => {
                if key == PopupKey::Esc {
                    self.abort.set_ctrlc();
                }
                FlowStep::Stay
            }
            Stage::Connected => self.connected_key(key),
        }
    }

    /// A connect that went through moves on to its reply code; a refused
    /// one stays on the form with why, and a stopped wait goes back to it.
    /// The box stays open either way, so what the core printed, its wait
    /// line among it, never reaches the status line.
    fn on_result(&mut self, _result: &RunResult) -> FlowStep {
        take(&self.looking);
        self.stage = Stage::Code;
        match take(&self.outcome) {
            Some(Ok(Some(connected))) => {
                self.form = connected_form(&connected, &self.copy_failed);
                self.stage = Stage::Connected;
            }
            Some(Err(refusal)) => {
                self.refusal = Some(refusal);
                self.show();
            }
            Some(Ok(None)) | None => {}
        }
        FlowStep::Stay
    }

    fn render(&self, area: Rect, buf: &mut Buffer, theme: &Theme) {
        let waiting = (self.stage == Stage::Running)
            .then(|| self.looking())
            .flatten()
            .map(|destination| waiting_form(&destination));
        FormDialogView {
            dialog: waiting.as_ref().unwrap_or(&self.form),
            theme,
        }
        .render(area, buf);
    }

    fn pane(&self) -> PopupPane {
        PopupPane::Form
    }
}

/// The field for an invite code, then the scope `.mesh connect` asks.
#[cfg_attr(not(test), expect(dead_code, reason = "TASK-1953: Contacts opens it"))]
pub(in crate::tui::popups::mesh) fn connect_form() -> OpenModal {
    ConnectFlow::new().open()
}

/// The code field with what the decoder makes of `code` under it, the
/// scope question on `scope`, and `refusal` in the warning colour.
fn code_form(code: &str, scope: InviteScope, on_scope: bool, refusal: Option<&str>) -> FormDialog {
    let options = CONNECT_SCOPES.map(|(text, _)| text);
    let chosen = CONNECT_SCOPES
        .iter()
        .position(|&(_, each)| each == scope)
        .unwrap_or(0);
    let mut fields = vec![Field::text(CODE, code).keys(CODE_HINTS)];
    fields.extend(verdict(code).map(inked_verdict));
    fields.extend([
        Field::gap(),
        Field::note(CONNECT_SCOPE_QUESTION),
        Field::select(SCOPE, &options, chosen).radio(),
    ]);
    if let Some(refusal) = refusal {
        fields.extend([
            Field::gap(),
            Field::warning_note(&printable(refusal).replace('`', "")),
        ]);
    }
    let state = FormState::new(fields)
        .well_label_gap(CODE_LABEL_GAP)
        .compact()
        .submit_on_enter();
    let state = if on_scope {
        state.focused(SCOPE)
    } else {
        state
    };
    let mut form = FormDialog::new(Modal::Connect.title(), "", state, FORM_HINTS)
        .width_share(SHARE)
        .above_centre();
    form.set_accent_note(SAME_AS, shown_line(code, scope));
    form
}

/// What the wait to hear the inviter shows: the command's wait line without
/// its Ctrl-C tail, since Esc stops it here.
fn waiting_form(destination: &str) -> FormDialog {
    let line = format!("{ANNOUNCE_WAIT_LEAD}{destination}");
    let state = FormState::new(vec![Field::inked_note(&[(Ink::Text, line.as_str())])])
        .compact()
        .unfocused();
    FormDialog::new(Modal::Connect.title(), "", state, WAIT_HINTS)
        .width_share(SHARE)
        .above_centre()
}

/// What `.mesh connect` printed as the box shows it: its trust lines, the
/// reply code in the accent, the waiting paragraph, a warning if the code
/// was not noted as waiting, and the lost-code line set in under a rule.
fn connected_form(connected: &Connected, copy_failed: &CopyFailed) -> FormDialog {
    let reply = connected.reply.to_string();
    let mut fields: Vec<Field> = connected
        .trust_lines
        .iter()
        .map(|line| Field::inked_note(&[(Ink::Ok, &format!("{CHECKED}{}", printable(line)))]))
        .collect();
    fields.extend([
        Field::gap(),
        Field::inked_note(&[(Ink::Text, CONNECT_REPLY_LEAD)]),
        Field::gap(),
        Field::inked_note(&[(Ink::Accent, reply.as_str())]),
        Field::gap(),
        Field::inked_note(&command_runs(CONNECT_WAITING, Ink::Text)),
    ]);
    if let Some(warning) = connected.warning() {
        fields.extend([
            Field::gap(),
            Field::warning_note(&printable(&warning).replace('`', "")),
        ]);
    }
    fields.extend([
        Field::rule(),
        Field::inked_note(&command_runs(CONNECT_LOST_CODE, Ink::Faded)).indent(NOTE_INDENT),
        Field::hidden(REPLY_FIELD, &reply),
    ]);
    let state = FormState::new(fields).compact().unfocused();
    let copy_failed = Arc::clone(copy_failed);
    FormDialog::new(CONNECTED_TITLE, "", state, CONNECTED_HINTS)
        .width_share(SHARE)
        .above_centre()
        .frame_ink(Ink::Ok)
        .live_notes(move |_| {
            let failed = *copy_failed.lock().unwrap_or_else(PoisonError::into_inner);
            failed
                .then(|| inked_verdict(format!("{REFUSED}{COPY_FAILED}")))
                .into_iter()
                .collect()
        })
}

/// `line` in `ink` with each command it quotes in backticks in the accent,
/// the backticks dropped.
fn command_runs(line: &str, ink: Ink) -> Vec<(Ink, &str)> {
    line.split('`')
        .enumerate()
        .filter(|(_, run)| !run.is_empty())
        .map(|(at, run)| (if at % 2 == 1 { Ink::Accent } else { ink }, run))
        .collect()
}

fn scope(state: &FormState) -> InviteScope {
    connect_scope_of(&state.text(SCOPE)).unwrap_or(InviteScope::Session)
}

/// The `.mesh connect` line the form stands for, the code whole.
fn connect_line(code: &str, scope: InviteScope) -> String {
    let flag = match scope {
        InviteScope::Session => "--session",
        InviteScope::User => "--user",
    };
    let words: Vec<&str> = [CONNECT_LINE, code.trim(), flag]
        .into_iter()
        .filter(|word| !word.is_empty())
        .collect();
    command_line(&words.join(" "))
}

/// The line under the form, its code cut after the first group; `c` sends
/// it whole.
fn shown_line(code: &str, scope: InviteScope) -> String {
    let code = code.trim();
    let mut groups = code.splitn(3, '-');
    match (groups.next(), groups.next(), groups.next()) {
        (Some(prefix), Some(first), Some(_)) => {
            connect_line(&format!("{prefix}-{first}-{CUT}"), scope)
        }
        _ => connect_line(code, scope),
    }
}

/// Whether `key` is `letter` alone, as an action letter or as typed.
fn pressed(key: PopupKey, letter: char) -> bool {
    match key {
        PopupKey::Act(c) => c == letter,
        PopupKey::Text(event) => {
            event.code == KeyCode::Char(letter) && event.modifiers == KeyModifiers::NONE
        }
        _ => false,
    }
}

/// Whether a letter in the code field is a key rather than typed: while the
/// field is empty or holds a whole invite code, no letter can continue it.
fn letters_are_keys(code: &str) -> bool {
    code.trim().is_empty() || code_check(code) == Ok(CodeKind::Invite)
}

/// What the decoder makes of the code field once it holds anything: that
/// it is an invite code, or why not in the decoder's words, made printable
/// since the field holds whatever was pasted.
fn verdict(code: &str) -> Option<String> {
    if code.trim().is_empty() {
        return None;
    }
    let verdict = match code_check(code) {
        Ok(kind @ CodeKind::Invite) => format!("{CHECKED}{}", kind.checked_line()),
        Ok(kind @ CodeKind::Reply) => format!("{REFUSED}{}", kind.wrong_kind_line()),
        Err(reason) => format!("{REFUSED}{reason}"),
    };
    Some(printable(&verdict))
}

/// A verdict drawn in the colour of what it says.
fn inked_verdict(verdict: String) -> Field {
    let ink = if verdict.starts_with(CHECKED) {
        Ink::Ok
    } else {
        Ink::Error
    };
    Field::inked_note(&[(ink, &verdict)])
}

/// The invite's session, shortened, when the peer table has not heard it,
/// which is when `connect_core` waits to hear it first.
fn unheard(app: &AppState, code: &str) -> Option<String> {
    let runtime = app.mesh.get()?;
    let invite = InviteCode::decode(code).ok()?;
    let destination = hex_lower(invite.session_address());
    runtime
        .peer_row(&destination)
        .is_none()
        .then(|| SessionId::new(&destination).short().to_string())
}

/// Connects as `.mesh connect` does with the scope already chosen and hands
/// the flow what it came to. What the core prints is collected rather than
/// printed, its wait line dropped as progress, and `looking` holds the
/// inviter while the core waits to hear it.
fn connect_job(
    code: String,
    scope: InviteScope,
    abort: AbortSignal,
    looking: Looking,
    outcome: Outcome,
) -> TypedJob {
    Box::new(move |ctx| {
        Box::pin(async move {
            let (printed, reached) = capture_core(async {
                let pending = connect_confirm(&ctx.app, &code)?;
                *looking.lock().unwrap_or_else(PoisonError::into_inner) = unheard(&ctx.app, &code);
                let cx = CoreCx {
                    app: &ctx.app,
                    abort: &abort,
                    prompter: ctx.prompter.as_ref(),
                };
                connect_core(&cx, pending, scope, Consent::Yes).await
            })
            .await;
            *outcome.lock().unwrap_or_else(PoisonError::into_inner) =
                Some(reached.map_err(|err| err.to_string()));
            Ok(printed)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::super::super::Tab;
    use super::super::super::fixtures;
    use super::super::super::test_support::{CX, open_on, press, select, state_of};
    use super::super::super::tests::hint_keys;
    use super::super::super::tree::RowKey;
    use super::super::super::view::Standing;
    use super::*;
    use crate::repl::mesh::{ANNOUNCE_WAIT_TAIL, CONNECT_EVERY_SESSION, CONNECT_ONLY_SESSION};
    use crate::repl::mesh::{InviteCode, ReplyCode};
    use crate::tui::lend::OwnerGuard;
    use crate::tui::sink::UiMsg;
    use crate::tui::tests::Harness;
    use crate::tui::tests::grid::{dark_truecolor_theme, token_grid};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use serial_test::serial;
    use tokio::sync::mpsc::unbounded_channel;

    const WIDTH: u16 = 120;
    const HEIGHT: u16 = 36;
    const SIZES: [(u16, u16); 3] = [(80, 24), (WIDTH, HEIGHT), (160, 48)];
    const TITLE: &str = "Connect with a code";
    const WARNING_LEAD: &str = "! ";

    /// Contacts on the fixture view with the trusted group highlighted, the
    /// area holding an app so the dialog's form follows its keys.
    fn on_contacts(width: u16, height: u16) -> Harness {
        let mut harness = open_on(width, height, fixtures::view());
        press(&mut harness, KeyCode::Tab);
        press(&mut harness, KeyCode::Tab);
        harness.draw();
        let state = state_of(&mut harness);
        assert_eq!(state.tab, Tab::Contacts);
        select(state, &RowKey::Group(Standing::Trusted));
        state.view.as_mut().unwrap().app = Some(Arc::new(AppState::test_default()));
        harness.draw();
        harness
    }

    fn opened(width: u16, height: u16, open: OpenModal) -> Harness {
        let mut harness = on_contacts(width, height);
        state_of(&mut harness).show_modal(open, &CX);
        harness.draw();
        harness
    }

    /// The whole terminal as a grid of colour tokens, drawn in the theme whose
    /// tokens are all told apart.
    fn token_screen(harness: &mut Harness) -> String {
        token_grid(&themed_buffer(harness), &dark_truecolor_theme())
    }

    fn themed_buffer(harness: &mut Harness) -> Buffer {
        harness.app.set_no_color(false);
        harness.app.set_theme(dark_truecolor_theme());
        let mut terminal = Terminal::new(TestBackend::new(WIDTH, HEIGHT)).unwrap();
        terminal.draw(|frame| harness.app.render(frame)).unwrap();
        terminal.backend().buffer().clone()
    }

    /// The token grid's letter for `Ink::Error`, the theme's red.
    const ERROR_INK: char = 'r';

    /// The token letter of every drawn cell of the verdict, from its mark to
    /// the blank row under it. Text and tokens come from one buffer, cell by
    /// cell, since the printed screen drops the cell a wide character covers.
    fn verdict_inks(harness: &mut Harness) -> Vec<char> {
        let buffer = themed_buffer(harness);
        let rows: Vec<Vec<char>> = (0..HEIGHT)
            .map(|y| {
                (0..WIDTH)
                    .map(|x| buffer[(x, y)].symbol().chars().next().unwrap_or(' '))
                    .collect()
            })
            .collect();
        let inks: Vec<Vec<char>> = token_grid(&buffer, &dark_truecolor_theme())
            .lines()
            .map(|row| row.chars().collect())
            .collect();
        let mark = REFUSED.chars().next().unwrap();
        let (top, at) = rows
            .iter()
            .enumerate()
            .find_map(|(y, row)| Some((y, row.iter().position(|&c| c == mark)?)))
            .expect("a verdict on screen");
        let border = '│'; // debris-exempt: the box's drawn side
        let left = rows[top][..at].iter().rposition(|&c| c == border).unwrap();
        let right = at + rows[top][at..].iter().position(|&c| c == border).unwrap();
        rows[top..]
            .iter()
            .zip(&inks[top..])
            .map(|(row, ink)| (&row[left + 1..right], &ink[left + 1..right]))
            .take_while(|(row, _)| row.iter().any(|&c| c != ' '))
            .flat_map(|(row, ink)| {
                row.iter()
                    .zip(ink)
                    .filter(|(c, _)| **c != ' ')
                    .map(|(_, ink)| *ink)
            })
            .collect()
    }

    /// The text inside the box whose top border starts with `title`, row by
    /// row, from the blank by its left border to its right border.
    fn box_rows(screen: &str, title: &str) -> Vec<String> {
        let rows: Vec<Vec<char>> = screen.lines().map(|row| row.chars().collect()).collect();
        let corner: Vec<char> = format!("┌ {title} ").chars().collect(); // debris-exempt: the box's drawn corner
        let (top, left) = rows
            .iter()
            .enumerate()
            .find_map(|(at, row)| {
                let left = row.windows(corner.len()).position(|run| run == corner)?;
                Some((at, left))
            })
            .unwrap_or_else(|| panic!("no box titled {title} in {screen}"));
        let right = (left..rows[top].len())
            .find(|&at| rows[top][at] == '┐') // debris-exempt: the box's drawn corner
            .unwrap_or_else(|| panic!("the box titled {title} has no right corner"));
        rows[top + 1..]
            .iter()
            .take_while(|row| row[left] != '└') // debris-exempt: the box's drawn corner
            .map(|row| row[left + 1..right].iter().collect())
            .collect()
    }

    /// The rows of the box titled `title` trimmed and joined by a space, so
    /// text wrapped over several rows reads whole.
    fn joined(screen: &str, title: &str) -> String {
        box_rows(screen, title)
            .iter()
            .map(|row| row.trim())
            .filter(|row| !row.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// The warning the box titled `title` shows, its rows joined without
    /// their marks.
    fn warning_text(screen: &str, title: &str) -> String {
        box_rows(screen, title)
            .iter()
            .filter_map(|row| row.trim().strip_prefix(WARNING_LEAD))
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// The accent note from "Same as" on, its wrapped rows joined.
    fn accent_shown(screen: &str) -> String {
        let rows = box_rows(screen, TITLE);
        let Some(first) = rows.iter().position(|row| row.contains(SAME_AS)) else {
            return String::new();
        };
        rows[first..]
            .iter()
            .map(|row| row.trim())
            .collect::<Vec<_>>()
            .join(" ")
            .trim()
            .to_string()
    }

    /// The title of the box on screen, `None` once it closed.
    fn showing(harness: &mut Harness) -> Option<&'static str> {
        state_of(harness).modal.as_ref()?;
        let screen = harness.draw();
        [TITLE, CONNECTED_TITLE]
            .into_iter()
            .find(|title| screen.contains(&format!("┌ {title} "))) // debris-exempt: the box's drawn corner
    }

    /// The bottom border of the box titled `title`, where its keys are named.
    fn footer(screen: &str, title: &str) -> String {
        let rows: Vec<&str> = screen.lines().collect();
        let top = rows
            .iter()
            .position(|row| row.contains(&format!("┌ {title} "))) // debris-exempt: the box's drawn corner
            .unwrap_or_else(|| panic!("no box titled {title} in {screen}"));
        let count = box_rows(screen, title).len();
        rows[top + count + 1].to_string()
    }

    fn type_into(harness: &mut Harness, text: &str) {
        for c in text.chars() {
            press(harness, KeyCode::Char(c));
        }
    }

    fn erase(harness: &mut Harness, count: usize) {
        for _ in 0..count {
            press(harness, KeyCode::Backspace);
        }
    }

    fn enter(harness: &mut Harness) -> PopupOutcome {
        state_of(harness).on_key(PopupKey::Enter, &CX)
    }

    fn returned(harness: &mut Harness) {
        state_of(harness).on_result(RunResult {
            output: String::new(),
            error: None,
            cancelled: false,
        });
    }

    const TOKEN: [u8; 10] = [0x5a; 10];
    const INVITER: [u8; 16] = [0x3c; 16];
    /// `INVITER` spelled as a destination hash.
    const INVITER_HASH: &str = "3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c";

    fn sample_code() -> String {
        InviteCode::new(INVITER, TOKEN).to_string()
    }

    fn sample_reply() -> String {
        ReplyCode::new([0x7e; 16], TOKEN).to_string()
    }

    /// The sample invite code claiming a version no coyote writes yet. A `Z`
    /// as its second symbol sets the version's low bits to ones, so the
    /// decoder calls every checksum a typo but the one that passes, and
    /// refuses that one for its version. The encoder is private to the
    /// codec, so the decoder finds it.
    fn newer_code() -> String {
        let code = sample_code();
        let (data, sent) = code.split_at(code.len() - 2);
        let head = format!("{}Z{}", &data[..6], &data[7..]);
        let typo = code_check(&format!("{head}{sent}"));
        let symbols = ('0'..='9').chain('A'..='Z').filter(|&c| c != 'U'); // Crockford base32 reads every other letter
        symbols
            .clone()
            .flat_map(|a| symbols.clone().map(move |b| format!("{a}{b}")))
            .map(|checksum| format!("{head}{checksum}"))
            .find(|text| code_check(text) != typo)
            .expect("a checksum that passes for the newer version")
    }

    /// What the core refuses a user it has not seen proven with, naming the
    /// sample invite's session.
    fn unproven_refusal() -> String {
        format!(
            "Session {} has not been seen online with what proves its user ID, so its user cannot be trusted yet. Run `.mesh people list` to see the sessions you have seen, and try again once it is there.",
            INVITER_HASH
        )
    }

    fn sample_connected(recorded_error: Option<&str>) -> Connected {
        Connected {
            trust_lines: vec![
                "Trusted main (Alex) - added. Alex is now known - their other sessions may ask to be trusted - but only this session is trusted.".to_string(),
            ],
            reply: ReplyCode::new([0x7e; 16], TOKEN),
            recorded_error: recorded_error.map(str::to_string),
        }
    }

    /// The flow opened with its shared slots kept for the test.
    struct Opened {
        harness: Harness,
        outcome: Outcome,
        looking: Looking,
        abort: AbortSignal,
    }

    fn open_flow(width: u16, height: u16) -> Opened {
        let flow = ConnectFlow::new();
        let outcome = Arc::clone(&flow.outcome);
        let looking = Arc::clone(&flow.looking);
        let abort = Arc::clone(&flow.abort);
        Opened {
            harness: opened(width, height, flow.open()),
            outcome,
            looking,
            abort,
        }
    }

    /// The sample invite code typed, every session of its user chosen and
    /// the connect refused as the core refuses an unproven user.
    fn refused_at(width: u16, height: u16) -> Harness {
        let Opened {
            mut harness,
            outcome,
            ..
        } = open_flow(width, height);
        type_into(&mut harness, &sample_code());
        press(&mut harness, KeyCode::Down);
        press(&mut harness, KeyCode::Char(' '));
        assert!(matches!(
            enter(&mut harness),
            PopupOutcome::Run(PopupJob::Call(_))
        ));
        *outcome.lock().unwrap() = Some(Err(unproven_refusal()));
        returned(&mut harness);
        harness.draw();
        harness
    }

    fn shown_refusal(refusal: &str) -> String {
        printable(refusal).replace('`', "")
    }

    #[test]
    fn the_code_form_snapshot() {
        let mut harness = refused_at(WIDTH, HEIGHT);
        assert_eq!(showing(&mut harness), Some(TITLE));
        insta::assert_snapshot!("connect_code_120x36", harness.draw());
        insta::assert_snapshot!("connect_code_tokens_120x36", token_screen(&mut harness));
    }

    #[test]
    fn the_code_form_keeps_its_check_question_refusal_line_and_keys_at_every_size() {
        let checked = format!("{CHECKED}{}", CodeKind::Invite.checked_line());
        let line = format!(
            "{SAME_AS}{}",
            command_line(&format!(
                "{CONNECT_LINE} {}-{CUT} --user",
                &sample_code()[..9]
            ))
        );
        for (width, height) in SIZES {
            let mut harness = refused_at(width, height);
            let screen = harness.draw();
            let text = joined(&screen, TITLE);
            for essential in [
                CODE,
                checked.as_str(),
                CONNECT_SCOPE_QUESTION,
                CONNECT_ONLY_SESSION,
                CONNECT_EVERY_SESSION,
            ] {
                assert!(
                    text.contains(essential),
                    "{essential} at {width}x{height}: {text}"
                );
            }
            assert_eq!(
                warning_text(&screen, TITLE),
                shown_refusal(&unproven_refusal()),
                "{width}x{height}: {screen}"
            );
            assert_eq!(accent_shown(&screen), line, "{width}x{height}: {screen}");
            let keys = footer(&screen, TITLE);
            for key in ["Enter connect", "Esc cancel"] {
                assert!(keys.contains(key), "{key} at {width}x{height}: {screen}");
            }
            if (width, height) != (WIDTH, HEIGHT) {
                insta::assert_snapshot!(format!("connect_code_{width}x{height}"), screen);
            }
        }
    }

    #[test]
    fn the_code_field_checks_the_code_on_every_key() {
        let mut harness = opened(160, 48, connect_form());
        let text = joined(&harness.draw(), TITLE);
        assert!(!text.contains(CHECKED) && !text.contains(REFUSED), "{text}");

        type_into(&mut harness, "mesh-7Q2K");
        let text = joined(&harness.draw(), TITLE);
        let cut_off = code_check("mesh-7Q2K").unwrap_err();
        assert!(text.contains(&format!("{REFUSED}{cut_off}")), "{text}");

        erase(&mut harness, "mesh-7Q2K".len());
        type_into(&mut harness, &sample_reply());
        let text = joined(&harness.draw(), TITLE);
        let wrong = CodeKind::Reply.wrong_kind_line();
        assert!(text.contains(&format!("{REFUSED}{wrong}")), "{text}");

        erase(&mut harness, sample_reply().chars().count());
        type_into(&mut harness, &sample_code());
        let text = joined(&harness.draw(), TITLE);
        let checked = format!("{CHECKED}{}", CodeKind::Invite.checked_line());
        assert!(text.contains(&checked), "{text}");
        assert!(!text.contains(REFUSED), "{text}");
    }

    #[test]
    fn the_check_sits_under_the_code_and_over_the_question() {
        let mut harness = opened(WIDTH, HEIGHT, connect_form());
        type_into(&mut harness, "mesh-");
        let rows: Vec<String> = box_rows(&harness.draw(), TITLE)
            .iter()
            .map(|row| row.trim().to_string())
            .collect();
        let code = rows.iter().position(|row| row.starts_with(CODE)).unwrap();
        assert!(rows[code + 1].starts_with(REFUSED), "{rows:#?}");
        let question = rows
            .iter()
            .position(|row| row.starts_with(CONNECT_SCOPE_QUESTION))
            .unwrap();
        assert!(question > code + 1, "{rows:#?}");
    }

    #[test]
    fn enter_refuses_what_is_no_invite_code_and_runs_nothing() {
        for typed in [String::new(), "mesh-7Q2K".to_string(), sample_reply()] {
            let mut harness = opened(160, 48, connect_form());
            type_into(&mut harness, &typed);
            assert!(matches!(enter(&mut harness), PopupOutcome::None), "{typed}");
            assert_eq!(showing(&mut harness), Some(TITLE));
        }
    }

    #[test]
    fn every_decoder_wording_is_drawn_under_the_code_and_enter_runs_nothing() {
        let code = sample_code();
        let last = code.chars().last().unwrap();
        let flipped = if last == '0' { '1' } else { '0' };
        let inputs = [
            code[5..15].to_string(),
            code[..14].to_string(),
            format!("{code}-0000"),
            format!("{}U{}", &code[..5], &code[6..]),
            format!("{}{flipped}", &code[..code.len() - 1]),
            sample_reply(),
            newer_code(),
        ];
        let mut lines = Vec::new();
        for input in inputs {
            let reason = match code_check(&input) {
                Ok(CodeKind::Reply) => CodeKind::Reply.wrong_kind_line(),
                Ok(CodeKind::Invite) => panic!("{input} is an invite code"),
                Err(reason) => reason,
            };
            let mut harness = opened(WIDTH, HEIGHT, connect_form());
            type_into(&mut harness, &input);
            let text = joined(&harness.draw(), TITLE);
            assert!(
                text.contains(&format!("{REFUSED}{reason}")),
                "{input}: {text}"
            );
            let inks = verdict_inks(&mut harness);
            assert!(
                !inks.is_empty() && inks.iter().all(|&ink| ink == ERROR_INK),
                "{input}: {inks:?}"
            );
            assert!(matches!(enter(&mut harness), PopupOutcome::None), "{input}");
            assert_eq!(showing(&mut harness), Some(TITLE), "{input}");
            lines.push(reason);
        }
        for (at, line) in lines.iter().enumerate() {
            assert!(!lines[at + 1..].contains(line), "{lines:#?}");
        }
    }

    #[test]
    fn the_command_line_follows_the_code_and_the_scope() {
        let mut harness = opened(WIDTH, HEIGHT, connect_form());
        let line = |harness: &mut Harness| accent_shown(&harness.draw());
        assert_eq!(
            line(&mut harness),
            format!("{SAME_AS}{}", command_line(".mesh connect --session"))
        );
        type_into(&mut harness, &sample_code());
        let cut = format!("{}-{CUT}", &sample_code()[..9]);
        assert_eq!(
            line(&mut harness),
            format!(
                "{SAME_AS}{}",
                command_line(&format!(".mesh connect {cut} --session"))
            )
        );
        press(&mut harness, KeyCode::Down);
        press(&mut harness, KeyCode::Char(' '));
        assert_eq!(
            line(&mut harness),
            format!(
                "{SAME_AS}{}",
                command_line(&format!(".mesh connect {cut} --user"))
            )
        );
        press(&mut harness, KeyCode::Char('c'));
        assert_eq!(
            harness.app.composer_text(),
            command_line(&format!(".mesh connect {} --user", sample_code()))
        );
    }

    #[test]
    fn c_is_typed_into_a_code_still_being_written() {
        let mut harness = opened(WIDTH, HEIGHT, connect_form());
        type_into(&mut harness, "mesh-");
        press(&mut harness, KeyCode::Char('c'));
        assert_eq!(showing(&mut harness), Some(TITLE));
        assert_eq!(harness.app.composer_text(), "");
        let text = joined(&harness.draw(), TITLE);
        assert!(text.contains("mesh-c"), "{text}");
    }

    #[test]
    fn every_key_the_code_form_names_does_what_it_says() {
        for key in hint_keys(FORM_HINTS) {
            let mut harness = opened(WIDTH, HEIGHT, connect_form());
            type_into(&mut harness, &sample_code());
            match key {
                "Enter" => {
                    assert!(matches!(
                        enter(&mut harness),
                        PopupOutcome::Run(PopupJob::Call(_))
                    ));
                    assert_eq!(showing(&mut harness), Some(TITLE));
                }
                key if MOVE.starts_with(key) => {
                    assert!(!footer(&harness.draw(), TITLE).contains("Space choose"));
                    press(&mut harness, KeyCode::Down);
                    assert!(footer(&harness.draw(), TITLE).contains("Space choose"));
                    press(&mut harness, KeyCode::Up);
                    assert!(!footer(&harness.draw(), TITLE).contains("Space choose"));
                }
                "Space" => {
                    press(&mut harness, KeyCode::Down);
                    press(&mut harness, KeyCode::Char(' '));
                    assert!(accent_shown(&harness.draw()).ends_with("--user"));
                }
                "c" => {
                    press(&mut harness, KeyCode::Char('c'));
                    assert_eq!(
                        harness.app.composer_text(),
                        command_line(&format!(".mesh connect {} --session", sample_code()))
                    );
                }
                "Esc" => {
                    let outcome = state_of(&mut harness).on_key(PopupKey::Esc, &CX);
                    assert!(matches!(outcome, PopupOutcome::None));
                    assert_eq!(showing(&mut harness), None);
                }
                key => panic!("no test presses {key}"),
            }
        }
    }

    /// The flow once Enter started the job and the job began to wait to
    /// hear the sample invite's session.
    fn waiting_at(width: u16, height: u16) -> Opened {
        let mut opened = open_flow(width, height);
        type_into(&mut opened.harness, &sample_code());
        assert!(matches!(
            enter(&mut opened.harness),
            PopupOutcome::Run(PopupJob::Call(_))
        ));
        *opened.looking.lock().unwrap() = Some(SessionId::new(INVITER_HASH).short().to_string());
        opened.harness.draw();
        opened
    }

    #[test]
    fn the_wait_shows_the_commands_lead_and_esc_at_every_size() {
        let wait = format!(
            "{ANNOUNCE_WAIT_LEAD}{}",
            SessionId::new(INVITER_HASH).short()
        );
        for (width, height) in SIZES {
            let mut opened = waiting_at(width, height);
            let screen = opened.harness.draw();
            let text = joined(&screen, TITLE);
            assert_eq!(text, wait, "{width}x{height}: {screen}");
            assert!(!screen.contains(ANNOUNCE_WAIT_TAIL.trim_end_matches('.')));
            assert!(footer(&screen, TITLE).contains("Esc cancel"), "{screen}");
            insta::assert_snapshot!(format!("connect_wait_{width}x{height}"), screen);
        }
    }

    #[test]
    fn esc_during_the_wait_stops_it_and_other_keys_do_nothing() {
        let mut opened = waiting_at(WIDTH, HEIGHT);
        for key in [KeyCode::Enter, KeyCode::Char('c'), KeyCode::Char('y')] {
            press(&mut opened.harness, key);
        }
        assert!(!opened.abort.aborted_ctrlc());
        assert_eq!(opened.harness.app.composer_text(), "");
        let outcome = state_of(&mut opened.harness).on_key(PopupKey::Esc, &CX);
        assert!(matches!(outcome, PopupOutcome::None));
        assert!(opened.abort.aborted_ctrlc());
        assert_eq!(showing(&mut opened.harness), Some(TITLE));

        *opened.outcome.lock().unwrap() = Some(Ok(None));
        returned(&mut opened.harness);
        let screen = opened.harness.draw();
        let text = joined(&screen, TITLE);
        assert!(text.contains(CONNECT_SCOPE_QUESTION), "{text}");
        assert!(!text.contains(ANNOUNCE_WAIT_LEAD), "{text}");
        assert_eq!(warning_text(&screen, TITLE), "");
        assert!(matches!(
            enter(&mut opened.harness),
            PopupOutcome::Run(PopupJob::Call(_))
        ));
        assert!(!opened.abort.aborted_ctrlc());
    }

    #[test]
    fn a_refusal_shows_only_once_the_wait_is_over_and_goes_with_an_edit() {
        let mut opened = waiting_at(WIDTH, HEIGHT);
        let refusal = "Session 3c3c3c3c did not answer.";
        let screen = opened.harness.draw();
        assert_eq!(warning_text(&screen, TITLE), "");
        *opened.outcome.lock().unwrap() = Some(Err(refusal.to_string()));
        let screen = opened.harness.draw();
        assert_eq!(warning_text(&screen, TITLE), "");
        returned(&mut opened.harness);
        assert_eq!(state_of(&mut opened.harness).banner, None);
        let screen = opened.harness.draw();
        assert_eq!(warning_text(&screen, TITLE), refusal);
        assert!(!joined(&screen, TITLE).contains(ANNOUNCE_WAIT_LEAD));

        press(&mut opened.harness, KeyCode::Down);
        assert_eq!(warning_text(&opened.harness.draw(), TITLE), refusal);
        press(&mut opened.harness, KeyCode::Up);
        erase(&mut opened.harness, 1);
        assert_eq!(warning_text(&opened.harness.draw(), TITLE), "");
    }

    /// A peer's name carrying an escape sequence, a bell, a bidi override
    /// and a zero-width space, and what is left of it once made printable.
    const HOSTILE_NAME: &str = "Ma\u{1b}[31m\u{7}\u{202e}\u{200b}ki";
    const READABLE_NAME: &str = "Ma[31mki";

    fn assert_printable(rows: &[String]) {
        for row in rows {
            assert!(
                !row.chars()
                    .any(|c| c.is_control() || matches!(c, '\u{202e}' | '\u{200b}')),
                "{row:?}"
            );
        }
    }

    #[test]
    fn a_peer_name_in_a_refusal_is_drawn_printable() {
        let mut opened = waiting_at(160, 48);
        *opened.outcome.lock().unwrap() = Some(Err(format!(
            "You blocked this session ({HOSTILE_NAME}). Unblock it first."
        )));
        returned(&mut opened.harness);
        let rows = box_rows(&opened.harness.draw(), TITLE);
        assert_printable(&rows);
        assert!(
            rows.join(" ")
                .contains(&format!("You blocked this session ({READABLE_NAME}).")),
            "{rows:#?}"
        );
    }

    fn connected_view(connected: &Connected) -> OpenModal {
        let mut flow = ConnectFlow::new();
        flow.form = connected_form(connected, &flow.copy_failed);
        flow.stage = Stage::Connected;
        flow.open()
    }

    #[test]
    fn the_reply_code_snapshot() {
        let mut harness = opened(WIDTH, HEIGHT, connected_view(&sample_connected(None)));
        assert_eq!(showing(&mut harness), Some(CONNECTED_TITLE));
        insta::assert_snapshot!("connect_reply_120x36", harness.draw());
        insta::assert_snapshot!("connect_reply_tokens_120x36", token_screen(&mut harness));
    }

    #[test]
    fn the_reply_code_keeps_its_trust_code_paragraphs_and_keys_at_every_size() {
        let connected = sample_connected(None);
        let lead = connected
            .text()
            .lines()
            .find_map(|line| line.strip_suffix(sample_reply().as_str()))
            .map(|lead| lead.trim_end().to_string())
            .expect("no line of the text ends with the reply code");
        for (width, height) in SIZES {
            let mut harness = opened(width, height, connected_view(&connected));
            let screen = harness.draw();
            let text = joined(&screen, CONNECTED_TITLE);
            let trust = format!("{CHECKED}{}", connected.trust_lines[0]);
            for essential in [
                trust.as_str(),
                lead.as_str(),
                &sample_reply(),
                &CONNECT_WAITING.replace('`', ""),
                &CONNECT_LOST_CODE.replace('`', ""),
            ] {
                assert!(
                    text.contains(essential),
                    "{essential} at {width}x{height}: {text}"
                );
            }
            let keys = footer(&screen, CONNECTED_TITLE);
            for key in ["y copy", "Enter done", "Esc done"] {
                assert!(keys.contains(key), "{key} at {width}x{height}: {screen}");
            }
            if (width, height) != (WIDTH, HEIGHT) {
                insta::assert_snapshot!(format!("connect_reply_{width}x{height}"), screen);
            }
        }
    }

    #[test]
    fn a_reply_code_not_noted_as_waiting_is_warned_of() {
        let connected = sample_connected(Some("disk full"));
        let warning = connected.warning().unwrap();
        for (width, height) in SIZES {
            let mut harness = opened(width, height, connected_view(&connected));
            let screen = harness.draw();
            assert_eq!(
                warning_text(&screen, CONNECTED_TITLE),
                warning.replace('`', ""),
                "{width}x{height}: {screen}"
            );
            if (width, height) == (WIDTH, HEIGHT) {
                insta::assert_snapshot!("connect_reply_warned_120x36", screen);
            }
        }
        let mut harness = opened(WIDTH, HEIGHT, connected_view(&sample_connected(None)));
        assert_eq!(warning_text(&harness.draw(), CONNECTED_TITLE), "");
    }

    #[test]
    fn a_connect_that_went_through_moves_on_to_its_reply_code() {
        let mut opened = waiting_at(WIDTH, HEIGHT);
        *opened.outcome.lock().unwrap() = Some(Ok(Some(sample_connected(None))));
        returned(&mut opened.harness);
        assert_eq!(showing(&mut opened.harness), Some(CONNECTED_TITLE));
        assert_eq!(state_of(&mut opened.harness).banner, None);
        let text = joined(&opened.harness.draw(), CONNECTED_TITLE);
        assert!(text.contains(&sample_reply()), "{text}");
    }

    #[test]
    fn control_characters_in_a_trust_line_never_reach_the_reply_view() {
        let mut connected = sample_connected(None);
        connected.trust_lines = vec![format!("Trusted {HOSTILE_NAME} - added.")];
        let mut harness = opened(160, 48, connected_view(&connected));
        let rows = box_rows(&harness.draw(), CONNECTED_TITLE);
        assert_printable(&rows);
        assert!(
            rows.join(" ")
                .contains(&format!("{CHECKED}Trusted {READABLE_NAME} - added.")),
            "{rows:#?}"
        );
    }

    #[test]
    #[serial]
    fn every_key_the_reply_view_names_does_what_it_says() {
        for key in hint_keys(CONNECTED_HINTS) {
            let mut harness = opened(WIDTH, HEIGHT, connected_view(&sample_connected(None)));
            match key {
                "y" => {
                    let (tx, mut rx) = unbounded_channel();
                    let owner = OwnerGuard::tui(tx);
                    press(&mut harness, KeyCode::Char('y'));
                    drop(owner);
                    assert!(
                        matches!(rx.try_recv(), Ok(UiMsg::Copy(text)) if text == sample_reply())
                    );
                    assert_eq!(showing(&mut harness), Some(CONNECTED_TITLE));
                    let text = joined(&harness.draw(), CONNECTED_TITLE);
                    assert!(!text.contains(COPY_FAILED), "{text}");
                }
                "Enter" | "Esc" => {
                    let key = if key == "Enter" {
                        PopupKey::Enter
                    } else {
                        PopupKey::Esc
                    };
                    let outcome = state_of(&mut harness).on_key(key, &CX);
                    assert!(matches!(outcome, PopupOutcome::None));
                    assert_eq!(showing(&mut harness), None);
                    assert_eq!(state_of(&mut harness).banner, None);
                }
                key => panic!("no test presses {key}"),
            }
        }
    }

    #[test]
    #[serial]
    fn a_copy_no_screen_takes_says_so_until_a_copy_works() {
        let mut harness = opened(WIDTH, HEIGHT, connected_view(&sample_connected(None)));
        let owner = OwnerGuard::tui_for_test();
        press(&mut harness, KeyCode::Char('y'));
        drop(owner);
        assert_eq!(showing(&mut harness), Some(CONNECTED_TITLE));
        let text = joined(&harness.draw(), CONNECTED_TITLE);
        assert!(text.contains(&format!("{REFUSED}{COPY_FAILED}")), "{text}");
        assert!(text.contains(&sample_reply()), "{text}");

        let (tx, _rx) = unbounded_channel();
        let owner = OwnerGuard::tui(tx);
        press(&mut harness, KeyCode::Char('y'));
        drop(owner);
        let text = joined(&harness.draw(), CONNECTED_TITLE);
        assert!(!text.contains(COPY_FAILED), "{text}");
    }

    /// The tests that run the job on a running node. Test nodes run on unix
    /// only.
    #[cfg(unix)]
    mod live {
        use super::super::super::super::view::PeerSighting;
        use super::super::super::super::view::started_runtime;
        use super::*;
        use crate::config::{RequestContext, WorkingMode};
        use crate::repl::mesh::{StartedRuntime, capture, derived_sighting};
        use crate::testing::TestConfigDirGuard;
        use std::time::{Duration, SystemTime};
        use tokio::task::JoinHandle;

        /// A session no node answers for.
        const SILENT: &str = "6e6e6e6e6e6e6e6e6e6e6e6e6e6e6e6e";

        /// A running node installed in an app.
        struct Node {
            app: Arc<AppState>,
            started: StartedRuntime,
        }

        impl Node {
            async fn start(tag: &str) -> Self {
                let started = started_runtime(tag).await;
                let app = AppState::test_with(|_| {});
                app.mesh.install(started.runtime.clone()).unwrap();
                Self { app, started }
            }

            fn trusted(&self) -> Vec<String> {
                self.started
                    .runtime
                    .trust()
                    .records()
                    .into_iter()
                    .map(|record| record.hash)
                    .collect()
            }

            /// A session the node has heard from, its user ID proven.
            fn heard(&self, aspect: &str) -> String {
                let sighting = derived_sighting(aspect, Some("Bob"));
                let destination = sighting.destination_hash.clone();
                self.started
                    .runtime
                    .peers()
                    .observe(sighting, SystemTime::now());
                destination
            }

            async fn stop(self) {
                assert!(self.app.mesh.stop().await.unwrap());
                self.started.relay_handle.abort();
            }
        }

        /// The 16 address bytes a destination hash spells in hex.
        fn address_of(destination: &str) -> [u8; 16] {
            std::array::from_fn(|at| {
                u8::from_str_radix(&destination[2 * at..2 * at + 2], 16).unwrap()
            })
        }

        fn invite_for(destination: &str) -> String {
            InviteCode::new(address_of(destination), TOKEN).to_string()
        }

        /// What the core itself says of connecting with `code` at `scope`.
        async fn core_refusal(node: &Node, code: &str, scope: InviteScope) -> String {
            let abort = create_abort_signal();
            let prompter = crate::prompt::ScriptedPrompter::refusing();
            let cx = CoreCx {
                app: &node.app,
                abort: &abort,
                prompter: &prompter,
            };
            let refused = match connect_confirm(&node.app, code) {
                Ok(pending) => connect_core(&cx, pending, scope, Consent::Yes).await.err(),
                Err(err) => Some(err),
            };
            refused.expect("the core connected").to_string()
        }

        /// Runs the job `outcome` asks for on `app` beside the test, as the
        /// screen runs a pop-up's job.
        fn spawned(app: &Arc<AppState>, outcome: PopupOutcome) -> JoinHandle<RunResult> {
            let PopupOutcome::Run(PopupJob::Call(job)) = outcome else {
                panic!("the key ran no call");
            };
            let app = Arc::clone(app);
            tokio::spawn(async move {
                let mut ctx = RequestContext::new(app, WorkingMode::Repl);
                match job(&mut ctx).await {
                    Ok(output) => RunResult {
                        output,
                        error: None,
                        cancelled: false,
                    },
                    Err(err) => RunResult {
                        output: String::new(),
                        error: Some(err.to_string()),
                        cancelled: false,
                    },
                }
            })
        }

        /// Enter on the form holding `code` at `scope`, once its job is done.
        async fn connected(node: &Node, code: &str, scope: InviteScope) -> Harness {
            let mut harness = opened(200, 60, connect_form());
            type_into(&mut harness, code);
            if scope == InviteScope::User {
                press(&mut harness, KeyCode::Down);
                press(&mut harness, KeyCode::Char(' '));
            }
            let outcome = enter(&mut harness);
            let result = spawned(&node.app, outcome).await.unwrap();
            state_of(&mut harness).on_result(result);
            harness
        }

        /// Draws the box until it shows the wait to hear the inviter.
        async fn until_waiting(harness: &mut Harness) -> String {
            for _ in 0..500 {
                let screen = harness.draw();
                if joined(&screen, TITLE).starts_with(ANNOUNCE_WAIT_LEAD) {
                    return screen;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("the box never showed the wait: {}", harness.draw());
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn your_own_code_and_a_blocked_session_are_refused_before_any_wait() {
            let _guard = TestConfigDirGuard::new("connect-dialog-refused");
            let node = Node::start("connect-dialog-refused").await;
            let before = node.trusted();
            let own = invite_for(&node.started.runtime.current_destination_hash());
            let refusal = core_refusal(&node, &own, InviteScope::Session).await;
            let mut harness = connected(&node, &own, InviteScope::Session).await;
            assert_eq!(showing(&mut harness), Some(TITLE));
            assert_eq!(
                warning_text(&harness.draw(), TITLE),
                shown_refusal(&refusal)
            );
            assert_eq!(node.trusted(), before);

            let blocked = derived_sighting("connect-dialog-blocked", None);
            let destination = blocked.destination_hash.clone();
            node.started
                .runtime
                .peers()
                .observe(blocked, SystemTime::now());
            node.started
                .runtime
                .trust()
                .deny_destination(
                    node.app.mesh.as_ref(),
                    &destination,
                    None,
                    SystemTime::now(),
                    false,
                )
                .unwrap();
            let before = node.trusted();
            let code = invite_for(&destination);
            let refusal = core_refusal(&node, &code, InviteScope::Session).await;
            assert!(
                refusal.starts_with("You blocked this session ("),
                "{refusal}"
            );
            let mut harness = connected(&node, &code, InviteScope::Session).await;
            assert_eq!(showing(&mut harness), Some(TITLE));
            assert_eq!(
                warning_text(&harness.draw(), TITLE),
                shown_refusal(&refusal)
            );
            assert_eq!(node.trusted(), before);
            node.stop().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn every_session_of_a_user_not_seen_proven_is_refused() {
            let _guard = TestConfigDirGuard::new("connect-dialog-unproven");
            let node = Node::start("connect-dialog-unproven").await;
            let session = derived_sighting("connect-dialog-claimed", None);
            let claimed = derived_sighting("connect-dialog-claimer", None);
            let destination = session.destination_hash.clone();
            node.started.runtime.peers().observe(
                PeerSighting {
                    identity_hash: claimed.identity_hash,
                    ..session
                },
                SystemTime::now(),
            );
            let before = node.trusted();
            let code = invite_for(&destination);
            let refusal = core_refusal(&node, &code, InviteScope::User).await;
            assert!(refusal.contains(&destination), "{refusal}");
            let mut harness = connected(&node, &code, InviteScope::User).await;
            assert_eq!(showing(&mut harness), Some(TITLE));
            let screen = harness.draw();
            assert_eq!(warning_text(&screen, TITLE), shown_refusal(&refusal));
            assert!(accent_shown(&screen).ends_with("--user"), "{screen}");
            assert_eq!(node.trusted(), before);
            node.stop().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn an_unseen_session_is_looked_for_then_refused_and_the_wait_is_never_printed() {
            let _guard = TestConfigDirGuard::new("connect-dialog-unseen");
            let _capture = capture::install();
            let node = Node::start("connect-dialog-unseen").await;
            let before = node.trusted();
            let mut harness = opened(200, 60, connect_form());
            let code = invite_for(SILENT);
            type_into(&mut harness, &code);
            let job = spawned(&node.app, enter(&mut harness));

            let screen = until_waiting(&mut harness).await;
            assert_eq!(
                joined(&screen, TITLE),
                format!("{ANNOUNCE_WAIT_LEAD}{}", SessionId::new(SILENT).short())
            );
            assert!(footer(&screen, TITLE).contains("Esc cancel"), "{screen}");
            assert_eq!(warning_text(&screen, TITLE), "");

            let (result, (_, refusal)) = tokio::join!(
                job,
                capture_core(core_refusal(&node, &code, InviteScope::Session))
            );
            let result = result.unwrap();
            assert_eq!(result.error, None);
            assert!(
                !result.output.contains(ANNOUNCE_WAIT_TAIL),
                "{}",
                result.output
            );
            state_of(&mut harness).on_result(result);
            assert_eq!(state_of(&mut harness).banner, None);
            let screen = harness.draw();
            assert_eq!(warning_text(&screen, TITLE), shown_refusal(&refusal));
            assert!(
                refusal.contains(SessionId::new(SILENT).short()),
                "{refusal}"
            );
            assert!(!screen.contains(ANNOUNCE_WAIT_TAIL), "{screen}");
            let printed = capture::lines();
            assert!(
                !printed
                    .iter()
                    .any(|(_, line)| line.contains(ANNOUNCE_WAIT_LEAD)),
                "{printed:?}"
            );
            assert_eq!(node.trusted(), before);
            node.stop().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn esc_stops_the_wait_for_an_unseen_session_and_trusts_nothing() {
            let _guard = TestConfigDirGuard::new("connect-dialog-stopped");
            let node = Node::start("connect-dialog-stopped").await;
            let before = node.trusted();
            let mut harness = opened(200, 60, connect_form());
            type_into(&mut harness, &invite_for(SILENT));
            let job = spawned(&node.app, enter(&mut harness));
            until_waiting(&mut harness).await;
            state_of(&mut harness).on_key(PopupKey::Esc, &CX);
            let result = tokio::time::timeout(Duration::from_secs(3), job)
                .await
                .expect("Esc did not stop the wait")
                .unwrap();
            state_of(&mut harness).on_result(result);
            assert_eq!(showing(&mut harness), Some(TITLE));
            let screen = harness.draw();
            let text = joined(&screen, TITLE);
            assert!(text.contains(CONNECT_SCOPE_QUESTION), "{text}");
            assert!(!text.contains(ANNOUNCE_WAIT_LEAD), "{text}");
            assert_eq!(warning_text(&screen, TITLE), "");
            assert_eq!(state_of(&mut harness).banner, None);
            assert_eq!(node.trusted(), before);
            node.stop().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn a_heard_session_is_trusted_and_its_reply_code_shown_and_copied() {
            let _guard = TestConfigDirGuard::new("connect-dialog-trusted");
            let node = Node::start("connect-dialog-trusted").await;
            let bob = node.heard("connect-dialog-bob");
            let mut harness = connected(&node, &invite_for(&bob), InviteScope::Session).await;
            assert_eq!(showing(&mut harness), Some(CONNECTED_TITLE));
            assert_eq!(state_of(&mut harness).banner, None);
            let own = address_of(&node.started.runtime.current_destination_hash());
            let reply = ReplyCode::new(own, TOKEN).to_string();
            let text = joined(&harness.draw(), CONNECTED_TITLE);
            assert!(text.starts_with(CHECKED), "{text}");
            assert!(text.contains(&reply), "{text}");
            assert!(text.contains(&CONNECT_WAITING.replace('`', "")), "{text}");
            assert!(node.trusted().contains(&bob));

            let (tx, mut rx) = unbounded_channel();
            let owner = OwnerGuard::tui(tx);
            press(&mut harness, KeyCode::Char('y'));
            drop(owner);
            assert!(matches!(rx.try_recv(), Ok(UiMsg::Copy(copied)) if copied == reply));
            node.stop().await;
        }
    }
}
