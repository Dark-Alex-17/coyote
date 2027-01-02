//! The invite dialogs: the form `.mesh invite` stands for, the code a new
//! invite is sent as, and the field that takes the reply code back.

use super::super::actions::ActionSpec;
use super::super::tree::printable;
use super::{Body, DialogSpec, FlowBody, FlowStep, Modal, OpenModal, no_answer};
use crate::repl::mesh::{
    CodeKind, CoreCx, INVITE_DEFAULT_LIFETIME, INVITE_LABEL_MAX_CHARS, INVITE_MAX_LIFETIME,
    INVITE_MAX_USES, InviteScope, NewInvite, SESSION_INVITE_TRUSTS, USER_INVITE_TRUSTS, code_check,
    invite_accept_confirm, invite_accept_core, invite_create_core, parse_invite_lifetime,
    parse_invite_uses, quoted_pattern,
};
use crate::repl::mesh::{INVITE_EXCHANGE, lifetime_text};
use crate::tui::keys::PopupPane;
use crate::tui::lend::request_copy;
use crate::tui::popups::kit::actions::command_line;
use crate::tui::popups::kit::form::{Field, FormDialog, FormDialogView, FormEvent, FormState, Ink};
use crate::tui::popups::kit::frame::HintLadder;
use crate::tui::popups::run::{PopupJob, TypedJob};
use crate::tui::popups::{PopupKey, PopupOutcome, RunResult};
use crate::tui::theme::Theme;
use crate::utils::create_abort_signal;
use crossterm::event::{KeyCode, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::widgets::Widget;
use std::sync::{Arc, Mutex, PoisonError};

/// The invite dialogs are flows, which take their own keys and answers.
pub(super) static FLOW: DialogSpec = DialogSpec {
    actions,
    on_answer: no_answer,
};

const MOVE: &str = "↑↓ move"; // debris-exempt: the arrows are the keys
const CREATE_HINTS: HintLadder = &[
    &[
        MOVE,
        "Space choose",
        "Enter create",
        "c command to composer",
        "Esc cancel",
    ],
    &["Enter create", "c command to composer", "Esc cancel"],
];
const VALUE_HINTS: HintLadder = &[
    &[MOVE, "Enter create", "c command to composer", "Esc cancel"],
    &["Enter create", "c command to composer", "Esc cancel"],
];
/// The label takes `c` as a letter, so its keys leave the composer out.
const LABEL_HINTS: HintLadder = &[
    &[MOVE, "Enter create", "Esc cancel"],
    &["Enter create", "Esc cancel"],
];
const CODE_HINTS: HintLadder = &[
    &["y copy", "Tab reply code", "Enter accept reply", "Esc done"],
    &["y copy", "Enter accept reply", "Esc done"],
];
const ACCEPT_HINTS: HintLadder = &[
    &["Enter accept", "c command to composer", "Esc cancel"],
    &["Enter accept", "Esc cancel"],
];
/// The columns each box takes on a 120-column screen, kept as its share of
/// any other.
const CREATE_SHARE: u16 = 80;
const CODE_SHARE: u16 = 84;
const ACCEPT_SHARE: u16 = 84;
const NOTE_INDENT: u16 = 2;
const TRUSTS: &str = "Trusts";
const TRUSTS_HEADING: &str = "Accepting their reply trusts…"; // debris-exempt: the heading the reference draws
const LABEL: &str = "Label";
const USES: &str = "Uses";
const EXPIRES: &str = "Expires after";
const DEFAULT_USES: u32 = 1;
/// The columns between the longest label and its well in the invite form
/// and in the reply-code box, so a long code shows its head.
const CREATE_LABEL_GAP: u16 = 1;
const ACCEPT_LABEL_GAP: u16 = 2;
/// The words of the command's intro drawn in bold.
const REPLY_CODE_WORDS: &str = "reply code";
const REPLY: &str = "Reply code";
/// The code view's hidden field holding the code `y` copies.
const CODE_FIELD: &str = "Code";
const OPTIONAL: &str = "optional";
const CHECKED: &str = "✓ ";
const REFUSED: &str = "✗ ";
const ENTER_NOTE: &str =
    "Enter accepts it: they are trusted as the invite says, and the invite uses one use.";
const SAME_AS: &str = "Same as ";
const INVITE_LINE: &str = ".mesh invite";
const ACCEPT_LINE: &str = ".mesh invite accept";
const CUT: &str = "…"; // debris-exempt: the drawn cut mark
const CODE_TITLE: &str = "Invite ready";
/// How the invite store starts each refusal of a label, so the refusal is
/// shown under the label rather than over the form.
const LABEL_REFUSAL: &str = "The label of an invite ";
/// The command's parser drops every `"` and reads a value starting with
/// `--` as a flag, so no command line carries such a label.
const UNSPELLABLE_LABEL: &str = "A label cannot hold \" or start with --.";
const COPY_FAILED: &str = "Could not copy the code.";
const NO_CODE: &str =
    "No invite code came back to send. .mesh invite list shows your open invites.";

fn actions() -> &'static [ActionSpec] {
    &[]
}

/// What the create job made: the command's text, or its refusal.
type Created = Arc<Mutex<Option<Result<String, String>>>>;
/// Why the reply code was refused before the mesh was asked about its
/// session, or why the code could not be copied; the reply field's note
/// shows it until the field is edited.
type Refusal = Arc<Mutex<Option<String>>>;

fn take<T>(slot: &Mutex<Option<T>>) -> Option<T> {
    slot.lock().unwrap_or_else(PoisonError::into_inner).take()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// What `.mesh invite` takes.
    Create,
    /// The code the invite made, with a field for the reply code.
    Code,
    /// A reply code alone, for an invite made earlier.
    Accept,
}

/// The invite form, the code it makes and the reply code that trusts who
/// answered, one box that moves on as each job returns.
struct InviteFlow {
    stage: Stage,
    form: FormDialog,
    created: Created,
    refusal: Refusal,
}

impl InviteFlow {
    fn open(kind: Modal, stage: Stage, form: FormDialog, refusal: Refusal) -> OpenModal {
        let flow = Self {
            stage,
            form,
            created: Created::default(),
            refusal,
        };
        OpenModal {
            kind,
            body: Body::Flow(Box::new(flow)),
            on_yes: None,
            row: None,
        }
    }

    /// What a key the stage takes before its form does leads to; `None`
    /// leaves it to the form. The label takes `c` as a letter and is told
    /// apart by the keys it names; the code view opens with its reply field
    /// unfocused until Tab, and the field takes `c` and `y` while they could
    /// continue a code.
    fn stage_key(&mut self, key: PopupKey) -> Option<FlowStep> {
        let state = &mut self.form.state;
        match self.stage {
            Stage::Create => (pressed(key, 'c') && state.keys() != Some(LABEL_HINTS)).then(|| {
                create_line(state).map_or(FlowStep::Stay, |line| {
                    FlowStep::Run(PopupOutcome::ToComposer(line))
                })
            }),
            Stage::Code if key == PopupKey::Tab && !state.has_focus() => {
                state.focus_input(REPLY);
                Some(FlowStep::Stay)
            }
            Stage::Code => {
                let typed = state.has_focus() && !letters_are_keys(&state.text(REPLY));
                if !pressed(key, 'y') || typed {
                    return None;
                }
                if !request_copy(&state.text(CODE_FIELD)) {
                    *self.refusal.lock().unwrap_or_else(PoisonError::into_inner) =
                        Some(COPY_FAILED.to_string());
                }
                Some(FlowStep::Stay)
            }
            Stage::Accept => {
                let reply = state.text(REPLY);
                (pressed(key, 'c') && letters_are_keys(&reply))
                    .then(|| FlowStep::Run(PopupOutcome::ToComposer(accept_line(&reply))))
            }
        }
    }

    fn changed(&mut self) {
        match self.stage {
            Stage::Create => show_create_line(&mut self.form),
            Stage::Code => {
                take(&self.refusal);
            }
            Stage::Accept => {
                take(&self.refusal);
                let shown = shown_accept_line(&self.form.state.text(REPLY));
                self.form.set_accent_note(SAME_AS, shown);
            }
        }
    }

    fn submitted(&mut self) -> FlowStep {
        match self.stage {
            Stage::Create => self.create(),
            Stage::Code if self.form.state.text(REPLY).trim().is_empty() => FlowStep::Stay,
            Stage::Code | Stage::Accept => self.accept(),
        }
    }

    /// Checks the uses and the lifetime as `.mesh invite` reads its flags
    /// and the label as a command line can carry it, and makes the invite,
    /// or keeps the form with why not under each field it refuses.
    fn create(&mut self) -> FlowStep {
        self.form.set_warning(Vec::new());
        let state = &mut self.form.state;
        let uses = parse_invite_uses(state.text(USES).trim()).map_err(|err| err.to_string());
        let lifetime =
            parse_invite_lifetime(state.text(EXPIRES).trim()).map_err(|err| err.to_string());
        let unspellable = create_line(state)
            .is_none()
            .then(|| UNSPELLABLE_LABEL.to_string());
        match (uses, lifetime, unspellable) {
            (Ok(uses), Ok(lifetime), None) => {
                state.set_error(LABEL, None);
                let label = state.text(LABEL).trim().to_string();
                let invite = NewInvite {
                    scope: scope(state),
                    lifetime,
                    uses,
                    label: (!label.is_empty()).then_some(label),
                };
                let job = create_job(invite, Arc::clone(&self.created));
                FlowStep::Run(PopupOutcome::Run(PopupJob::Call(job)))
            }
            (uses, lifetime, unspellable) => {
                state.set_error(USES, uses.err());
                state.set_error(EXPIRES, lifetime.err());
                state.set_error(LABEL, unspellable);
                FlowStep::Stay
            }
        }
    }

    /// Accepts the reply code the field holds; the decoder's refusal of
    /// anything else is already in the field's note.
    fn accept(&mut self) -> FlowStep {
        let reply = self.form.state.text(REPLY);
        if code_check(&reply) != Ok(CodeKind::Reply) {
            return FlowStep::Stay;
        }
        take(&self.refusal);
        let job = accept_job(reply, Arc::clone(&self.refusal));
        FlowStep::Run(PopupOutcome::Run(PopupJob::Call(job)))
    }
}

impl FlowBody for InviteFlow {
    fn on_key(&mut self, key: PopupKey) -> FlowStep {
        if let Some(step) = self.stage_key(key) {
            return step;
        }
        match self.form.state.on_key(key) {
            FormEvent::Submit if self.form.state.submit() => self.submitted(),
            FormEvent::Unused if key == PopupKey::Esc => FlowStep::Close(PopupOutcome::None),
            FormEvent::Taken => {
                self.changed();
                FlowStep::Stay
            }
            FormEvent::Submit | FormEvent::Picked | FormEvent::Unused => FlowStep::Stay,
        }
    }

    /// A made invite moves on to its code and a refused one stays on the
    /// form; an accepted reply closes the box, so the status line says what
    /// the command says, and one refused before the mesh was asked stays.
    fn on_result(&mut self, _result: &RunResult) -> FlowStep {
        match self.stage {
            Stage::Create => {
                match take(&self.created) {
                    Some(Ok(text)) => match code_dialog(&text, &self.refusal) {
                        Some(form) => {
                            self.form = form;
                            self.stage = Stage::Code;
                        }
                        None => self.form.set_warning(vec![NO_CODE.to_string()]),
                    },
                    Some(Err(refusal)) if refusal.starts_with(LABEL_REFUSAL) => {
                        self.form.state.set_error(LABEL, Some(printable(&refusal)));
                    }
                    // A form laid out in a well draws no banner, so the
                    // refusal opens the box as its warning.
                    Some(Err(refusal)) => self.form.set_warning(vec![printable(&refusal)]),
                    None => {}
                }
                FlowStep::Stay
            }
            Stage::Code | Stage::Accept => {
                let refused = self
                    .refusal
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .is_some();
                if refused {
                    FlowStep::Stay
                } else {
                    FlowStep::Close(PopupOutcome::None)
                }
            }
        }
    }

    fn render(&self, area: Rect, buf: &mut Buffer, theme: &Theme) {
        FormDialogView {
            dialog: &self.form,
            theme,
        }
        .render(area, buf);
    }

    fn pane(&self) -> PopupPane {
        PopupPane::Form
    }
}

/// The form for what `.mesh invite` takes, on its defaults.
#[cfg_attr(not(test), expect(dead_code, reason = "TASK-1949: Me tab opens it"))]
pub(in crate::tui::popups::mesh) fn invite_form() -> OpenModal {
    InviteFlow::open(
        Modal::InviteCreate,
        Stage::Create,
        create_form(),
        Refusal::default(),
    )
}

fn create_form() -> FormDialog {
    let label_note = format!("only you see it · up to {INVITE_LABEL_MAX_CHARS} characters");
    let uses_note = format!("1 to {INVITE_MAX_USES}");
    let expires_note = format!(
        "e.g. 2h, 7d · at most {}",
        lifetime_text(INVITE_MAX_LIFETIME)
    );
    let bold_at = INVITE_EXCHANGE
        .rfind(REPLY_CODE_WORDS)
        .unwrap_or(INVITE_EXCHANGE.len());
    let (lead, reply_code) = INVITE_EXCHANGE.split_at(bold_at);
    let state = FormState::new(vec![
        Field::inked_note(&[(Ink::Text, lead), (Ink::Bold, reply_code), (Ink::Text, ".")]),
        Field::note(""),
        Field::note(TRUSTS_HEADING),
        Field::select(TRUSTS, &[SESSION_INVITE_TRUSTS, USER_INVITE_TRUSTS], 0).radio(),
        Field::note(""),
        Field::text(LABEL, "").aside(&label_note).keys(LABEL_HINTS),
        Field::text(USES, &DEFAULT_USES.to_string())
            .aside(&uses_note)
            .keys(VALUE_HINTS),
        Field::text(EXPIRES, &lifetime_text(INVITE_DEFAULT_LIFETIME))
            .aside(&expires_note)
            .keys(VALUE_HINTS),
    ])
    .well_label_gap(CREATE_LABEL_GAP)
    .compact()
    .submit_on_enter();
    let mut form = FormDialog::new(Modal::InviteCreate.title(), "", state, CREATE_HINTS)
        .width_share(CREATE_SHARE)
        .above_centre();
    show_create_line(&mut form);
    form
}

fn scope(state: &FormState) -> InviteScope {
    if state.text(TRUSTS) == USER_INVITE_TRUSTS {
        InviteScope::User
    } else {
        InviteScope::Session
    }
}

/// The command line the form stands for: who it trusts always, the rest
/// only where it differs from the command's defaults. `None` when the label
/// cannot be written so the command reads it back.
fn create_line(state: &FormState) -> Option<String> {
    let mut line = INVITE_LINE.to_string();
    line.push_str(match scope(state) {
        InviteScope::Session => " --session",
        InviteScope::User => " --user",
    });
    let label = state.text(LABEL);
    let label = label.trim();
    if !label.is_empty() {
        let quoted = quoted_pattern(label)?;
        if label.contains(char::is_whitespace) {
            line.push_str(&format!(" --label {quoted}"));
        } else {
            line.push_str(&format!(" --label {label}"));
        }
    }
    let uses = state.text(USES);
    let uses = uses.trim();
    if !uses.is_empty() && parse_invite_uses(uses).ok() != Some(DEFAULT_USES) {
        line.push_str(&format!(" --uses {uses}"));
    }
    let expires = state.text(EXPIRES);
    let expires = expires.trim();
    if !expires.is_empty() && parse_invite_lifetime(expires).ok() != Some(INVITE_DEFAULT_LIFETIME) {
        line.push_str(&format!(" --expires {expires}"));
    }
    Some(command_line(&line))
}

/// The line the form stands for, or why no line can stand for its label.
fn show_create_line(form: &mut FormDialog) {
    match create_line(&form.state) {
        Some(line) => form.set_accent_note(SAME_AS, line),
        None => form.set_accent_note(UNSPELLABLE_LABEL, ""),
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

/// Makes the invite and hands what `.mesh invite` says, the code with it,
/// or its refusal to the flow; the status line shows neither.
fn create_job(invite: NewInvite, created: Created) -> TypedJob {
    Box::new(move |ctx| {
        Box::pin(async move {
            let abort = create_abort_signal();
            let cx = CoreCx {
                app: &ctx.app,
                abort: &abort,
                prompter: ctx.prompter.as_ref(),
            };
            let made = invite_create_core(&cx, invite)
                .map(|outcome| outcome.text.render(ctx.command_prefix()))
                .map_err(|err| err.to_string());
            *created.lock().unwrap_or_else(PoisonError::into_inner) = Some(made);
            Ok(String::new())
        })
    })
}

/// What `.mesh invite` said as the box shows it: the head line, the code in
/// the accent, its paragraphs with the second in the warning colour and the
/// rest faded, then a field for the reply code whose note shows `refusal`
/// while it holds one. The box opens at its top with the field unfocused,
/// so the head line with the uses and the expiry always shows. `None` when
/// no line of `text` is an invite code.
fn code_dialog(text: &str, refusal: &Refusal) -> Option<FormDialog> {
    let lines: Vec<String> = text
        .lines()
        .map(|line| printable(line).trim().to_string())
        .collect();
    let code_at = lines
        .iter()
        .position(|line| code_check(line) == Ok(CodeKind::Invite))?;
    let (head, body) = lines.split_at(code_at);
    let (code, rest) = body.split_first()?;
    let mut paragraphs = rest.iter().filter(|line| !line.is_empty());
    let mut fields: Vec<Field> = head
        .iter()
        .filter(|line| !line.is_empty())
        .map(|line| Field::inked_note(&[(Ink::Text, line.as_str())]))
        .collect();
    fields.extend([
        Field::gap(),
        Field::inked_note(&[(Ink::Accent, code.as_str())]),
        Field::gap(),
    ]);
    fields.extend(
        paragraphs
            .next()
            .map(|first| Field::inked_note(&command_runs(first))),
    );
    fields.extend(
        paragraphs
            .next()
            .map(|second| Field::warning_note(&second.replace('`', ""))),
    );
    fields.extend(paragraphs.map(|rest| Field::note(&rest.replace('`', "")).indent(NOTE_INDENT)));
    fields.extend([
        Field::rule(),
        Field::hidden(CODE_FIELD, code),
        Field::text(REPLY, "").aside(OPTIONAL),
    ]);
    let state = FormState::new(fields)
        .fit_well_labels()
        .compact()
        .submit_on_enter()
        .unfocused();
    let refusal = Arc::clone(refusal);
    let form = FormDialog::new(CODE_TITLE, "", state, CODE_HINTS)
        .width_share(CODE_SHARE)
        .above_centre()
        .frame_ink(Ink::Ok)
        .live_notes(move |state| {
            reply_note(state, &refusal)
                .map(inked_verdict)
                .into_iter()
                .collect()
        });
    Some(form)
}

/// `line` in the text colour with each command it quotes in backticks in
/// the accent, the backticks dropped.
fn command_runs(line: &str) -> Vec<(Ink, &str)> {
    line.split('`')
        .enumerate()
        .filter(|(_, run)| !run.is_empty())
        .map(|(at, run)| (if at % 2 == 1 { Ink::Accent } else { Ink::Text }, run))
        .collect()
}

/// Whether a letter in the reply field is a key rather than typed: while the
/// field is empty or holds a whole reply code, no letter can continue it.
fn letters_are_keys(reply: &str) -> bool {
    reply.trim().is_empty() || code_check(reply) == Ok(CodeKind::Reply)
}

/// What the decoder makes of the reply field once it holds anything: that
/// it is a reply code, or why not in the decoder's words. It is drawn as a
/// note rather than a field error because a field error keeps to one row
/// and the decoder's refusals are longer.
fn verdict(reply: &str) -> Option<String> {
    if reply.trim().is_empty() {
        return None;
    }
    Some(match code_check(reply) {
        Ok(CodeKind::Reply) => format!("{CHECKED}{}", CodeKind::Reply.checked_line()),
        Ok(kind @ CodeKind::Invite) => format!("{REFUSED}{}", kind.wrong_kind_line()),
        Err(reason) => format!("{REFUSED}{reason}"),
    })
}

/// The refusal of the reply code the field holds, if the last accept was
/// refused, else what the decoder makes of it, made printable because a
/// refusal can name a peer's session.
fn reply_note(state: &FormState, refusal: &Mutex<Option<String>>) -> Option<String> {
    let refused = refusal.lock().unwrap_or_else(PoisonError::into_inner);
    let note = match refused.as_deref() {
        Some(refused) => Some(format!("{REFUSED}{refused}")),
        None => verdict(&state.text(REPLY)),
    };
    note.as_deref().map(printable)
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

/// The field that takes a reply code back, checking it as it is typed.
#[cfg_attr(not(test), expect(dead_code, reason = "TASK-1949: Me tab opens it"))]
pub(in crate::tui::popups::mesh) fn accept_form() -> OpenModal {
    let state = FormState::new(vec![Field::text(REPLY, "")])
        .well_label_gap(ACCEPT_LABEL_GAP)
        .compact()
        .submit_on_enter();
    let refusal = Refusal::default();
    let note = Arc::clone(&refusal);
    let mut form = FormDialog::new(Modal::InviteAccept.title(), "", state, ACCEPT_HINTS)
        .width_share(ACCEPT_SHARE)
        .above_centre()
        .live_notes(move |state| {
            let mut notes: Vec<Field> = reply_note(state, &note)
                .map(inked_verdict)
                .into_iter()
                .collect();
            notes.extend([Field::note(""), Field::note(ENTER_NOTE).indent(NOTE_INDENT)]);
            notes
        });
    form.set_accent_note(SAME_AS, shown_accept_line(""));
    InviteFlow::open(Modal::InviteAccept, Stage::Accept, form, refusal)
}

fn accept_line(reply: &str) -> String {
    command_line(format!("{ACCEPT_LINE} {}", reply.trim()).trim_end())
}

/// The accept line under the field, its code cut after the first group; `c`
/// sends it whole.
fn shown_accept_line(reply: &str) -> String {
    let reply = reply.trim();
    let mut groups = reply.splitn(3, '-');
    match (groups.next(), groups.next(), groups.next()) {
        (Some(prefix), Some(first), Some(_)) => accept_line(&format!("{prefix}-{first}-{CUT}")),
        _ => accept_line(reply),
    }
}

/// The checks `.mesh invite accept` makes, then its wait to hear the reply's
/// session and its trust, saying what the command says. A refusal of the
/// checks goes to `refusal` instead, for the reply field's note.
fn accept_job(reply: String, refusal: Refusal) -> TypedJob {
    Box::new(move |ctx| {
        Box::pin(async move {
            let pending = match invite_accept_confirm(&ctx.app, &reply) {
                Ok(pending) => pending,
                Err(err) => {
                    *refusal.lock().unwrap_or_else(PoisonError::into_inner) = Some(err.to_string());
                    return Ok(String::new());
                }
            };
            let abort = create_abort_signal();
            let cx = CoreCx {
                app: &ctx.app,
                abort: &abort,
                prompter: ctx.prompter.as_ref(),
            };
            let outcome = invite_accept_core(&cx, pending).await?;
            Ok(outcome.text.render(ctx.command_prefix()))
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
    use crate::config::AppState;
    use crate::repl::mesh::{ADDRESS_UNREADABLE, InviteCode, ReplyCode};
    use crate::tui::lend::OwnerGuard;
    use crate::tui::sink::UiMsg;
    use crate::tui::tests::Harness;
    use crate::tui::tests::grid::{dark_truecolor_theme, token_grid};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use serial_test::serial;
    use std::sync::Arc;
    use tokio::sync::mpsc::unbounded_channel;

    const WIDTH: u16 = 120;
    const HEIGHT: u16 = 36;
    const SIZES: [(u16, u16); 3] = [(80, 24), (WIDTH, HEIGHT), (160, 48)];

    /// Contacts on the fixture view with the trusted group highlighted, the
    /// area holding an app so the dialogs' forms follow their keys.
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
        let theme = dark_truecolor_theme();
        harness.app.set_no_color(false);
        harness.app.set_theme(dark_truecolor_theme());
        let mut terminal = Terminal::new(TestBackend::new(WIDTH, HEIGHT)).unwrap();
        terminal.draw(|frame| harness.app.render(frame)).unwrap();
        token_grid(terminal.backend().buffer(), &theme)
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

    /// The accent note from "Same as" on, its wrapped rows joined.
    fn accent_shown(screen: &str, title: &str) -> String {
        let rows = box_rows(screen, title);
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

    /// The title of the invite box on screen, `None` once it closed.
    fn showing(harness: &mut Harness) -> Option<&'static str> {
        state_of(harness).modal.as_ref()?;
        let screen = harness.draw();
        [CREATE_TITLE, CODE_TITLE, ACCEPT_TITLE]
            .into_iter()
            .find(|title| screen.contains(&format!("┌ {title} "))) // debris-exempt: the box's drawn corner
    }

    /// What the reply field's note says of what the field holds.
    fn reply_verdict(harness: &mut Harness) -> String {
        let title = showing(harness).expect("no invite box is open");
        let text = joined(&harness.draw(), title);
        let start = [CHECKED, REFUSED]
            .iter()
            .filter_map(|mark| text.find(mark))
            .min()
            .unwrap_or(text.len());
        text[start..].to_string()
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

    fn sample_code() -> String {
        InviteCode::new([0x3c; 16], [0x5a; 10]).to_string()
    }

    fn sample_reply() -> String {
        ReplyCode::new([0x7e; 16], [0x5a; 10]).to_string()
    }

    /// What `.mesh invite --label Sam` prints, its code and time fixed.
    fn sample_text() -> String {
        format!(
            "Invite code for Sam (one use, expires in 24h at 2026-12-31 16:40 UTC):\n\n  {}\n\n\
             Send it to them yourself. They answer it from their Coyote and send you back a reply code; accepting that reply with `.mesh invite accept <reply-code>` trusts the one session that answered.\n\
             Anyone holding this code can answer it, so share it only with them and accept only a reply code they sent you.\n\
             It names this session's address: after `.mesh on --fresh` it no longer reaches you. `.mesh invite list` shows your open invites.",
            sample_code()
        )
    }

    const CREATE_TITLE: &str = "Invite someone";
    const ACCEPT_TITLE: &str = "Accept a reply code";

    /// The invite form with Sam typed as its label and the focus back on who
    /// it trusts.
    fn inviting_sam(width: u16, height: u16) -> Harness {
        let mut harness = opened(width, height, invite_form());
        press(&mut harness, KeyCode::Down);
        type_into(&mut harness, "Sam");
        press(&mut harness, KeyCode::Up);
        harness.draw();
        harness
    }

    #[test]
    fn the_invite_form_snapshot() {
        let mut harness = inviting_sam(WIDTH, HEIGHT);
        assert_eq!(showing(&mut harness), Some(CREATE_TITLE));
        let screen = harness.draw();
        assert_eq!(
            accent_shown(&screen, CREATE_TITLE),
            format!(
                "Same as {}",
                command_line(".mesh invite --session --label Sam")
            )
        );
        insta::assert_snapshot!("invite_form_120x36", screen);
        insta::assert_snapshot!("invite_form_tokens_120x36", token_screen(&mut harness));
    }

    #[test]
    fn the_invite_form_keeps_its_text_fields_limits_line_and_keys_at_every_size() {
        for (width, height) in SIZES {
            let mut harness = inviting_sam(width, height);
            let screen = harness.draw();
            let text = joined(&screen, CREATE_TITLE);
            for essential in [
                INVITE_EXCHANGE,
                TRUSTS_HEADING,
                SESSION_INVITE_TRUSTS,
                USER_INVITE_TRUSTS,
                "Label",
                "Sam",
                "Uses",
                "1 to 100",
                "Expires after",
                "24h",
                "e.g. 2h, 7d · at most 30d",
            ] {
                assert!(
                    text.contains(essential),
                    "{essential} at {width}x{height}: {text}"
                );
            }
            for key in ["Enter create", "Esc cancel"] {
                assert!(screen.contains(key), "{key} at {width}x{height}: {screen}");
            }
            assert_eq!(
                accent_shown(&screen, CREATE_TITLE),
                format!(
                    "Same as {}",
                    command_line(".mesh invite --session --label Sam")
                ),
                "{width}x{height}: {screen}"
            );
            if width > 80 {
                assert!(
                    text.contains("only you see it · up to 80 characters"),
                    "{width}x{height}: {text}"
                );
            }
            if (width, height) != (WIDTH, HEIGHT) {
                insta::assert_snapshot!(format!("invite_form_{width}x{height}"), screen);
            }
        }
    }

    #[test]
    fn the_command_line_follows_the_form_with_only_the_flags_that_differ() {
        let mut harness = opened(WIDTH, HEIGHT, invite_form());
        let line = |harness: &mut Harness| accent_shown(&harness.draw(), CREATE_TITLE);
        assert_eq!(
            line(&mut harness),
            format!("Same as {}", command_line(".mesh invite --session"))
        );
        press(&mut harness, KeyCode::Right);
        press(&mut harness, KeyCode::Down);
        type_into(&mut harness, "Sam K");
        press(&mut harness, KeyCode::Down);
        erase(&mut harness, 1);
        type_into(&mut harness, "3");
        press(&mut harness, KeyCode::Down);
        erase(&mut harness, 3);
        type_into(&mut harness, "2h");
        let full = command_line(".mesh invite --user --label \"Sam K\" --uses 3 --expires 2h");
        assert_eq!(line(&mut harness), format!("Same as {full}"));
        let outcome = state_of(&mut harness).on_key(PopupKey::Act('c'), &CX);
        assert!(matches!(outcome, PopupOutcome::ToComposer(sent) if sent == full));

        erase(&mut harness, 2);
        type_into(&mut harness, "24h");
        press(&mut harness, KeyCode::Up);
        erase(&mut harness, 1);
        type_into(&mut harness, "1");
        assert_eq!(
            line(&mut harness),
            format!(
                "Same as {}",
                command_line(".mesh invite --user --label \"Sam K\"")
            )
        );
    }

    #[test]
    fn the_label_takes_c_as_a_letter_and_names_no_composer_key() {
        let mut harness = opened(WIDTH, HEIGHT, invite_form());
        press(&mut harness, KeyCode::Down);
        let screen = harness.draw();
        assert!(!screen.contains("c command to composer"), "{screen}");
        press(&mut harness, KeyCode::Char('c'));
        assert_eq!(showing(&mut harness), Some(CREATE_TITLE));
        assert_eq!(
            accent_shown(&harness.draw(), CREATE_TITLE),
            format!(
                "Same as {}",
                command_line(".mesh invite --session --label c")
            )
        );
        assert_eq!(harness.app.composer_text(), "");
    }

    #[test]
    fn a_label_no_command_line_can_carry_is_refused_before_any_job() {
        for label in ["Sam \"K\"", "--user", "--label Sam"] {
            let mut harness = opened(WIDTH, HEIGHT, invite_form());
            press(&mut harness, KeyCode::Down);
            type_into(&mut harness, label);
            assert_eq!(accent_shown(&harness.draw(), CREATE_TITLE), "", "{label}");
            assert!(joined(&harness.draw(), CREATE_TITLE).contains(UNSPELLABLE_LABEL));
            press(&mut harness, KeyCode::Down);
            let outcome = state_of(&mut harness).on_key(PopupKey::Act('c'), &CX);
            assert!(matches!(outcome, PopupOutcome::None), "{label}");
            assert_eq!(harness.app.composer_text(), "");

            assert!(matches!(enter(&mut harness), PopupOutcome::None), "{label}");
            assert_eq!(showing(&mut harness), Some(CREATE_TITLE));
            let rows = box_rows(&harness.draw(), CREATE_TITLE);
            let under = rows
                .iter()
                .position(|row| row.trim_start().starts_with(LABEL))
                .map(|at| rows[at + 1].trim().to_string());
            assert!(
                under
                    .as_deref()
                    .is_some_and(|row| row.ends_with(UNSPELLABLE_LABEL)),
                "{label}: {rows:#?}"
            );
        }
    }

    #[test]
    fn a_created_text_without_an_invite_code_keeps_the_form_with_why() {
        let created = Created::default();
        let mut harness = creating(&created);
        let text = "Invite code for Sam (one use, expires in 24h):\n\n  mesh-not-a-code\n";
        assert!(code_dialog(text, &Refusal::default()).is_none());
        *created.lock().unwrap() = Some(Ok(text.to_string()));
        job_returned(&mut harness);
        assert_eq!(showing(&mut harness), Some(CREATE_TITLE));
        let text = joined(&harness.draw(), CREATE_TITLE);
        assert!(text.contains(NO_CODE), "{text}");
    }

    #[test]
    fn an_address_the_create_job_cannot_read_is_refused_on_the_form() {
        let created = Created::default();
        let mut harness = creating(&created);
        *created.lock().unwrap() = Some(Err(ADDRESS_UNREADABLE.to_string()));
        job_returned(&mut harness);
        assert_eq!(showing(&mut harness), Some(CREATE_TITLE));
        let text = joined(&harness.draw(), CREATE_TITLE);
        assert!(text.contains(ADDRESS_UNREADABLE), "{text}");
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
    fn a_peer_name_in_a_refusal_of_the_reply_is_drawn_printable() {
        let refusal = Refusal::default();
        let form = code_dialog(&sample_text(), &refusal).expect("no invite code in the text");
        let mut harness = opened(
            160,
            48,
            InviteFlow::open(Modal::InviteCreate, Stage::Code, form, Arc::clone(&refusal)),
        );
        *refusal.lock().unwrap() = Some(format!(
            "You blocked this session ({HOSTILE_NAME}). Unblock it with `.mesh access unblock session 7e7e7e7e` first if you want to accept their reply code."
        ));
        let rows = box_rows(&harness.draw(), CODE_TITLE);
        assert_printable(&rows);
        let text = rows.join(" ");
        assert!(
            text.contains(&format!("You blocked this session ({READABLE_NAME}).")),
            "{text}"
        );
    }

    #[test]
    fn a_peer_name_in_a_create_refusal_is_drawn_printable() {
        for refused in [
            format!("{LABEL_REFUSAL}names {HOSTILE_NAME}."),
            format!("{HOSTILE_NAME} refused."),
        ] {
            let created = Created::default();
            let mut harness = creating(&created);
            *created.lock().unwrap() = Some(Err(refused));
            job_returned(&mut harness);
            assert_eq!(showing(&mut harness), Some(CREATE_TITLE));
            let rows = box_rows(&harness.draw(), CREATE_TITLE);
            assert_printable(&rows);
            let text = rows.join(" ");
            assert!(text.contains(READABLE_NAME), "{text}");
        }
    }

    #[test]
    fn control_characters_in_the_created_text_never_reach_the_code_view() {
        let text = sample_text()
            .replace("Sam", HOSTILE_NAME)
            .replace("Send it", &format!("{HOSTILE_NAME} Send it"))
            .replace("Anyone", &format!("{HOSTILE_NAME} Anyone"))
            .replace("It names", &format!("{HOSTILE_NAME} It names"));
        let mut harness = opened(160, 48, code_view(&text));
        let rows = box_rows(&harness.draw(), CODE_TITLE);
        assert_printable(&rows);
        let shown = joined(&harness.draw(), CODE_TITLE);
        assert!(
            shown.contains(&format!("Invite code for {READABLE_NAME} (one use")),
            "{shown}"
        );
        assert_eq!(shown.matches(READABLE_NAME).count(), 4, "{shown}");
        assert!(shown.contains(&sample_code()), "{shown}");
    }

    /// The invite form whose create job hands what it made to `created`.
    fn creating(created: &Created) -> Harness {
        let flow = InviteFlow {
            stage: Stage::Create,
            form: create_form(),
            created: Arc::clone(created),
            refusal: Refusal::default(),
        };
        let open = OpenModal {
            kind: Modal::InviteCreate,
            body: Body::Flow(Box::new(flow)),
            on_yes: None,
            row: None,
        };
        opened(160, 48, open)
    }

    fn job_returned(harness: &mut Harness) {
        state_of(harness).on_result(RunResult {
            output: String::new(),
            error: None,
            cancelled: false,
        });
    }

    #[test]
    fn the_refusals_are_the_commands_own() {
        assert_eq!(
            parse_invite_uses("abc").unwrap_err().to_string(),
            "'abc' is not a number of uses: use a whole number from 1 to 100."
        );
        assert_eq!(
            parse_invite_lifetime("31d").unwrap_err().to_string(),
            "'31d' is too long: an invite lasts at most 30d."
        );
    }

    #[test]
    fn enter_refuses_uses_and_a_lifetime_the_command_refuses_and_keeps_the_form() {
        for (uses, expires) in [("lots", "24h"), ("101", "24h"), ("1", "31d"), ("0", "31d")] {
            let mut harness = opened(160, 48, invite_form());
            press(&mut harness, KeyCode::Down);
            press(&mut harness, KeyCode::Down);
            erase(&mut harness, 1);
            type_into(&mut harness, uses);
            press(&mut harness, KeyCode::Down);
            erase(&mut harness, 3);
            type_into(&mut harness, expires);
            assert!(matches!(enter(&mut harness), PopupOutcome::None));
            assert_eq!(showing(&mut harness), Some(CREATE_TITLE));
            let screen = harness.draw();
            let text = joined(&screen, CREATE_TITLE);
            let refusals = [
                parse_invite_uses(uses).err(),
                parse_invite_lifetime(expires).err(),
            ];
            for refusal in refusals.iter().flatten() {
                assert!(text.contains(&refusal.to_string()), "{refusal} in {text}");
            }
            let kept = accent_shown(&screen, CREATE_TITLE).contains(&format!("--uses {uses}"));
            assert_eq!(kept, uses != "1", "{uses} in {screen}");
        }
    }

    #[test]
    fn every_key_the_invite_form_names_does_what_it_says() {
        let mut keys = hint_keys(CREATE_HINTS);
        for key in hint_keys(VALUE_HINTS)
            .into_iter()
            .chain(hint_keys(LABEL_HINTS))
        {
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
        for key in keys {
            let mut harness = opened(WIDTH, HEIGHT, invite_form());
            let line = |harness: &mut Harness| accent_shown(&harness.draw(), CREATE_TITLE);
            match key {
                k if k == MOVE.split(' ').next().unwrap() => {
                    press(&mut harness, KeyCode::Down);
                    type_into(&mut harness, "x");
                    press(&mut harness, KeyCode::Up);
                    press(&mut harness, KeyCode::Down);
                    type_into(&mut harness, "y");
                    assert!(line(&mut harness).ends_with("--label xy"));
                }
                "Space" => {
                    press(&mut harness, KeyCode::Char(' '));
                    assert!(line(&mut harness).ends_with("--user"));
                    press(&mut harness, KeyCode::Char(' '));
                    assert!(line(&mut harness).ends_with("--session"));
                }
                "Enter" => {
                    assert!(matches!(
                        enter(&mut harness),
                        PopupOutcome::Run(PopupJob::Call(_))
                    ));
                    assert_eq!(showing(&mut harness), Some(CREATE_TITLE));
                }
                "c" => {
                    press(&mut harness, KeyCode::Char('c'));
                    assert_eq!(
                        harness.app.composer_text(),
                        command_line(".mesh invite --session")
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

    #[test]
    fn the_code_view_snapshot() {
        let mut harness = opened(WIDTH, HEIGHT, code_view(&sample_text()));
        assert_eq!(showing(&mut harness), Some(CODE_TITLE));
        insta::assert_snapshot!("invite_code_120x36", harness.draw());
        insta::assert_snapshot!("invite_code_tokens_120x36", token_screen(&mut harness));
    }

    #[test]
    fn the_code_view_keeps_the_code_warning_field_and_keys_at_every_size() {
        let head = "Invite code for Sam (one use, expires in 24h at 2026-12-31 16:40 UTC):";
        let warning = "Anyone holding this code can answer it, so share it only with them and accept only a reply code they sent you.";
        for (width, height) in SIZES {
            let mut harness = opened(width, height, code_view(&sample_text()));
            let screen = harness.draw();
            let rows = box_rows(&screen, CODE_TITLE);
            assert!(
                joined(&screen, CODE_TITLE).starts_with(head),
                "{width}x{height}: {rows:#?}"
            );
            let marked: Vec<&str> = rows
                .iter()
                .filter_map(|row| row.trim_start().strip_prefix("! "))
                .map(str::trim)
                .collect();
            assert_eq!(marked.join(" "), warning, "{width}x{height}: {rows:#?}");
            let unbroken: String = rows.iter().map(|row| row.trim()).collect();
            assert!(
                unbroken.contains(&sample_code()),
                "{width}x{height}: {rows:#?}"
            );
            let text = joined(&screen, CODE_TITLE);
            assert!(text.contains(REPLY), "{width}x{height}: {text}");
            assert!(!text.contains('`'), "{width}x{height}: {text}");
            for key in ["y copy", "Enter accept reply", "Esc done"] {
                assert!(screen.contains(key), "{key} at {width}x{height}: {screen}");
            }
            if (width, height) != (WIDTH, HEIGHT) {
                insta::assert_snapshot!(format!("invite_code_{width}x{height}"), screen);
            }
        }
    }

    #[test]
    fn the_code_view_shows_every_paragraph_of_the_command_in_order() {
        let screen = opened(160, 48, code_view(&sample_text())).draw();
        let text = joined(&screen, CODE_TITLE);
        let ordered = [
            "Invite code for Sam (one use, expires in 24h at 2026-12-31 16:40 UTC):",
            &sample_code(),
            "Send it to them yourself.",
            "with .mesh invite accept <reply-code> trusts the one session that answered.",
            "It names this session's address: after .mesh on --fresh it no longer reaches you. .mesh invite list shows your open invites.",
            REPLY,
        ]
        .map(|part| {
            text.find(part)
                .unwrap_or_else(|| panic!("no {part} in {text}"))
        });
        assert!(ordered.is_sorted(), "{ordered:?} in {text}");
    }

    #[test]
    #[serial]
    fn y_copies_the_code_unless_the_reply_field_takes_it_as_a_letter() {
        let mut harness = opened(WIDTH, HEIGHT, code_view(&sample_text()));
        let (tx, mut rx) = unbounded_channel();
        let owner = OwnerGuard::tui(tx);
        let outcome = state_of(&mut harness).on_key(PopupKey::Act('y'), &CX);
        assert!(matches!(outcome, PopupOutcome::None));
        assert_eq!(showing(&mut harness), Some(CODE_TITLE));
        assert_eq!(reply_verdict(&mut harness), "");
        let msg = rx.try_recv().expect("y asked for no copy");
        assert!(matches!(&msg, UiMsg::Copy(text) if *text == sample_code()));
        press(&mut harness, KeyCode::Tab);
        press(&mut harness, KeyCode::Char('y'));
        assert!(matches!(rx.try_recv(), Ok(UiMsg::Copy(text)) if text == sample_code()));
        assert_eq!(reply_verdict(&mut harness), "");
        type_into(&mut harness, "mesh-");
        press(&mut harness, KeyCode::Char('y'));
        drop(owner);
        assert!(rx.try_recv().is_err());
        assert!(reply_verdict(&mut harness).starts_with(&verdict("mesh-y").unwrap()));
    }

    #[test]
    fn the_code_view_opens_with_the_reply_field_unfocused_until_tab() {
        let mut harness = opened(WIDTH, HEIGHT, code_view(&sample_text()));
        type_into(&mut harness, "mesh");
        assert_eq!(reply_verdict(&mut harness), "");
        press(&mut harness, KeyCode::Tab);
        type_into(&mut harness, "mesh");
        assert!(reply_verdict(&mut harness).starts_with(&verdict("mesh").unwrap()));
    }

    #[test]
    #[serial]
    fn a_copy_no_screen_takes_says_so_under_the_field_until_it_is_edited() {
        let mut harness = opened(WIDTH, HEIGHT, code_view(&sample_text()));
        let owner = OwnerGuard::tui_for_test();
        press(&mut harness, KeyCode::Char('y'));
        drop(owner);
        assert_eq!(showing(&mut harness), Some(CODE_TITLE));
        assert_eq!(
            reply_verdict(&mut harness),
            format!("{REFUSED}{COPY_FAILED}")
        );
        let unbroken: String = box_rows(&harness.draw(), CODE_TITLE)
            .iter()
            .map(|row| row.trim())
            .collect();
        assert!(unbroken.contains(&sample_code()), "{unbroken}");
        press(&mut harness, KeyCode::Tab);
        type_into(&mut harness, "m");
        assert!(!reply_verdict(&mut harness).contains(COPY_FAILED));
    }

    #[test]
    fn enter_on_the_code_view_waits_for_a_reply_code_and_refuses_anything_else() {
        let mut harness = opened(160, 48, code_view(&sample_text()));
        assert!(matches!(enter(&mut harness), PopupOutcome::None));
        assert_eq!(showing(&mut harness), Some(CODE_TITLE));

        press(&mut harness, KeyCode::Tab);
        type_into(&mut harness, &sample_code());
        let wrong = CodeKind::Invite.wrong_kind_line();
        assert!(joined(&harness.draw(), CODE_TITLE).contains(&wrong));
        assert!(matches!(enter(&mut harness), PopupOutcome::None));
        assert_eq!(showing(&mut harness), Some(CODE_TITLE));
        assert!(joined(&harness.draw(), CODE_TITLE).contains(&wrong));

        erase(&mut harness, sample_code().chars().count());
        type_into(&mut harness, &sample_reply());
        let text = joined(&harness.draw(), CODE_TITLE);
        assert!(text.contains("✓ This is a reply code."), "{text}");
        assert!(matches!(
            enter(&mut harness),
            PopupOutcome::Run(PopupJob::Call(_))
        ));
        assert_eq!(showing(&mut harness), Some(CODE_TITLE));
    }

    #[test]
    #[serial]
    fn every_key_the_code_view_names_does_what_it_says() {
        for key in hint_keys(CODE_HINTS) {
            let mut harness = opened(WIDTH, HEIGHT, code_view(&sample_text()));
            match key {
                "y" => {
                    let (tx, mut rx) = unbounded_channel();
                    let owner = OwnerGuard::tui(tx);
                    press(&mut harness, KeyCode::Char('y'));
                    drop(owner);
                    assert!(
                        matches!(rx.try_recv(), Ok(UiMsg::Copy(text)) if text == sample_code())
                    );
                    assert_eq!(showing(&mut harness), Some(CODE_TITLE));
                    assert_eq!(reply_verdict(&mut harness), "");
                }
                "Tab" => {
                    press(&mut harness, KeyCode::Tab);
                    type_into(&mut harness, "mesh");
                    assert!(reply_verdict(&mut harness).starts_with(&verdict("mesh").unwrap()));
                }
                "Enter" => {
                    press(&mut harness, KeyCode::Tab);
                    type_into(&mut harness, &sample_reply());
                    assert!(matches!(
                        enter(&mut harness),
                        PopupOutcome::Run(PopupJob::Call(_))
                    ));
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

    /// The code stage of the invite flow, opened on what `.mesh invite` said.
    fn code_view(text: &str) -> OpenModal {
        let refusal = Refusal::default();
        let form = code_dialog(text, &refusal).expect("no invite code in the text");
        InviteFlow::open(Modal::InviteCreate, Stage::Code, form, refusal)
    }

    /// The accept field with `reply` typed into it.
    fn accepting_at(width: u16, height: u16, reply: &str) -> Harness {
        let mut harness = opened(width, height, accept_form());
        type_into(&mut harness, reply);
        harness.draw();
        harness
    }

    #[test]
    fn the_accept_field_snapshot() {
        let mut harness = accepting_at(WIDTH, HEIGHT, &sample_reply());
        assert_eq!(showing(&mut harness), Some(ACCEPT_TITLE));
        insta::assert_snapshot!("invite_accept_120x36", harness.draw());
        insta::assert_snapshot!("invite_accept_tokens_120x36", token_screen(&mut harness));
    }

    #[test]
    fn the_accept_field_keeps_its_check_note_line_and_keys_at_every_size() {
        let shown = command_line(&format!("{ACCEPT_LINE} {}-{CUT}", &sample_reply()[..9]));
        for (width, height) in SIZES {
            let mut harness = accepting_at(width, height, &sample_reply());
            let screen = harness.draw();
            let text = joined(&screen, ACCEPT_TITLE);
            for essential in [REPLY, "✓ This is a reply code.", ENTER_NOTE] {
                assert!(
                    text.contains(essential),
                    "{essential} at {width}x{height}: {text}"
                );
            }
            assert_eq!(
                accent_shown(&screen, ACCEPT_TITLE),
                format!("{SAME_AS}{shown}"),
                "{width}x{height}: {screen}"
            );
            for key in ["Enter accept", "Esc cancel"] {
                assert!(screen.contains(key), "{key} at {width}x{height}: {screen}");
            }
            if (width, height) != (WIDTH, HEIGHT) {
                insta::assert_snapshot!(format!("invite_accept_{width}x{height}"), screen);
            }
        }
    }

    #[test]
    fn the_accept_field_checks_the_code_on_every_key() {
        let checked = "✓ This is a reply code.";
        let mut harness = opened(160, 48, accept_form());
        let text = joined(&harness.draw(), ACCEPT_TITLE);
        assert!(!text.contains(checked) && !text.contains("✗"), "{text}");

        type_into(&mut harness, "mesh-7Q2K");
        let text = joined(&harness.draw(), ACCEPT_TITLE);
        let cut_off = code_check("mesh-7Q2K").unwrap_err();
        assert!(text.contains(&format!("✗ {cut_off}")), "{text}");
        assert!(!text.contains(checked), "{text}");

        erase(&mut harness, "mesh-7Q2K".len());
        type_into(&mut harness, &sample_code());
        let text = joined(&harness.draw(), ACCEPT_TITLE);
        assert!(
            text.contains("✗ This is an invite code, not a reply code."),
            "{text}"
        );

        erase(&mut harness, sample_code().chars().count());
        type_into(&mut harness, &sample_reply());
        let text = joined(&harness.draw(), ACCEPT_TITLE);
        assert!(text.contains(checked), "{text}");
        assert!(!text.contains("✗"), "{text}");
    }

    #[test]
    fn enter_refuses_what_is_no_reply_code_and_keeps_the_field() {
        let mut harness = accepting_at(160, 48, "");
        assert!(matches!(enter(&mut harness), PopupOutcome::None));
        assert_eq!(showing(&mut harness), Some(ACCEPT_TITLE));
        let text = joined(&harness.draw(), ACCEPT_TITLE);
        assert!(!text.contains(REFUSED.trim()), "{text}");

        let mut harness = accepting_at(160, 48, "mesh-7Q2K");
        assert!(matches!(enter(&mut harness), PopupOutcome::None));
        assert_eq!(showing(&mut harness), Some(ACCEPT_TITLE));
        let refused = verdict("mesh-7Q2K").unwrap();
        let text = reply_verdict(&mut harness);
        assert!(text.starts_with(&refused), "{refused} in {text}");
    }

    #[test]
    fn every_key_the_accept_field_names_does_what_it_says() {
        for key in hint_keys(ACCEPT_HINTS) {
            let mut harness = accepting_at(WIDTH, HEIGHT, &sample_reply());
            match key {
                "Enter" => {
                    assert!(matches!(
                        enter(&mut harness),
                        PopupOutcome::Run(PopupJob::Call(_))
                    ));
                    assert_eq!(showing(&mut harness), Some(ACCEPT_TITLE));
                }
                "c" => {
                    press(&mut harness, KeyCode::Char('c'));
                    assert_eq!(
                        harness.app.composer_text(),
                        command_line(&format!("{ACCEPT_LINE} {}", sample_reply()))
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

    #[test]
    fn c_is_typed_into_a_code_still_being_written() {
        let mut harness = accepting_at(WIDTH, HEIGHT, "mesh-");
        press(&mut harness, KeyCode::Char('c'));
        assert!(reply_verdict(&mut harness).starts_with(&verdict("mesh-c").unwrap()));
        assert_eq!(showing(&mut harness), Some(ACCEPT_TITLE));
        assert_eq!(harness.app.composer_text(), "");
    }

    /// The tests that run the jobs on a running node. Test nodes run on unix
    /// only.
    #[cfg(unix)]
    mod live {
        use super::super::super::super::view::PeerSighting;
        use super::super::super::super::view::{announced, started_runtime};
        use super::*;
        use crate::config::{RequestContext, WorkingMode};
        use crate::prompt::ScriptedPrompter;
        use crate::repl::mesh::{
            AcceptRefusal, Consent, InviteStore, MESH_OFF, StartedRuntime, block_session_core,
            derived_sighting,
        };
        use crate::testing::TestConfigDirGuard;
        use crate::tui::popups::kit::detail::BannerKind;
        use std::time::{Duration, SystemTime};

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

            fn own_address(&self) -> [u8; 16] {
                address_of(&self.started.runtime.current_destination_hash())
            }

            /// An open invite to this node, made `made`.
            fn invite(&self, scope: InviteScope, made: SystemTime) -> InviteCode {
                self.store()
                    .create(
                        self.own_address(),
                        NewInvite {
                            scope,
                            lifetime: Duration::from_secs(3_600),
                            uses: 1,
                            label: Some("Sam".to_string()),
                        },
                        made,
                    )
                    .unwrap()
            }

            fn store(&self) -> InviteStore {
                InviteStore::new(self.started.runtime.cache_dir())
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

        async fn run_on(app: &Arc<AppState>, job: PopupJob) -> anyhow::Result<String> {
            let PopupJob::Call(job) = job else {
                panic!("the dialog runs no call");
            };
            let mut ctx = RequestContext::new(Arc::clone(app), WorkingMode::Repl);
            job(&mut ctx).await
        }

        /// The 16 address bytes a destination hash spells in hex.
        fn address_of(destination: &str) -> [u8; 16] {
            std::array::from_fn(|at| {
                u8::from_str_radix(&destination[2 * at..2 * at + 2], 16).unwrap()
            })
        }

        fn reply_from(destination: &str, code: &InviteCode) -> String {
            ReplyCode::new(address_of(destination), *code.token()).to_string()
        }

        /// Runs the job `outcome` asks for on `app` and hands its result to
        /// the area, as the screen does once a job is done.
        async fn finish(harness: &mut Harness, app: &Arc<AppState>, outcome: PopupOutcome) {
            let PopupOutcome::Run(job) = outcome else {
                panic!("the key ran no job");
            };
            let result = match run_on(app, job).await {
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
            };
            state_of(harness).on_result(result);
        }

        /// The invite form with `label` typed into it, once the job Enter
        /// runs is done on `app`.
        async fn created(app: &Arc<AppState>, label: &str) -> Harness {
            let mut harness = opened(200, 60, invite_form());
            press(&mut harness, KeyCode::Down);
            type_into(&mut harness, label);
            let outcome = enter(&mut harness);
            finish(&mut harness, app, outcome).await;
            harness
        }

        /// What the invite box says once the job Enter ran is done.
        #[derive(Debug, PartialEq)]
        enum Said {
            /// It closed, the status line saying what the command printed.
            Done(String),
            /// It closed, the status line saying the command's error.
            Failed(String),
            /// It stayed open, the reply field's note saying why.
            Refused(String),
        }

        fn said(harness: &mut Harness) -> Said {
            if showing(harness).is_some() {
                let note = reply_verdict(harness);
                let refusal = note
                    .strip_prefix(REFUSED)
                    .unwrap_or_else(|| panic!("{note}"));
                let refusal = refusal.split(ENTER_NOTE).next().unwrap_or_default();
                return Said::Refused(refusal.trim().to_string());
            }
            let banner = state_of(harness)
                .banner
                .clone()
                .expect("no status was shown");
            let text = banner.paragraphs.join("\n");
            match banner.kind {
                BannerKind::Error => Said::Failed(text),
                _ => Said::Done(text),
            }
        }

        /// What Enter on `harness`'s reply field holding `reply` leads to;
        /// the code view's field takes the focus on Tab first.
        async fn replied(harness: &mut Harness, node: &Node, reply: &str) -> Said {
            if showing(harness) == Some(CODE_TITLE) {
                press(harness, KeyCode::Tab);
            }
            type_into(harness, reply);
            let outcome = enter(harness);
            finish(harness, &node.app, outcome).await;
            said(harness)
        }

        /// What Enter on the accept field holding `reply` leads to.
        async fn accepted(node: &Node, reply: &str) -> Said {
            replied(&mut opened(200, 60, accept_form()), node, reply).await
        }

        fn done(said: Said) -> String {
            match said {
                Said::Done(text) => text,
                said => panic!("not accepted: {said:?}"),
            }
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn the_flow_makes_the_invite_shows_its_code_and_accepts_the_reply() {
            let _guard = TestConfigDirGuard::new("invite-dialog-flow");
            let node = Node::start("invite-dialog-flow").await;
            let mut harness = created(&node.app, "Sam").await;
            assert_eq!(showing(&mut harness), Some(CODE_TITLE));
            assert_eq!(state_of(&mut harness).banner, None);
            let text = joined(&harness.draw(), CODE_TITLE);
            assert!(
                text.contains("Invite code for Sam (one use, expires in 24h at "),
                "{text}"
            );
            let code = text
                .split_whitespace()
                .find(|word| code_check(word) == Ok(CodeKind::Invite))
                .unwrap_or_else(|| panic!("no code in {text}"));
            let code = InviteCode::decode(code).unwrap();
            assert_eq!(code.session_address(), &node.own_address());
            let records = node.store().list(SystemTime::now()).unwrap();
            assert_eq!(records.len(), 1);
            assert_eq!(records[0].label.as_deref(), Some("Sam"));

            let bob = node.heard("invite-dialog-flow-bob");
            let text = done(replied(&mut harness, &node, &reply_from(&bob, &code)).await);
            assert!(
                text.ends_with(
                    " is now trusted (invite for Sam): that session can message you, ask your envoy and fetch the files you share."
                ),
                "{text}"
            );
            node.stop().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn the_forms_scope_uses_and_lifetime_reach_the_invite_it_makes() {
            let _guard = TestConfigDirGuard::new("invite-dialog-settings");
            let node = Node::start("invite-dialog-settings").await;
            let started = SystemTime::now();
            let mut harness = opened(200, 60, invite_form());
            press(&mut harness, KeyCode::Char(' '));
            press(&mut harness, KeyCode::Down);
            press(&mut harness, KeyCode::Down);
            erase(&mut harness, 1);
            type_into(&mut harness, "3");
            press(&mut harness, KeyCode::Down);
            erase(&mut harness, 3);
            type_into(&mut harness, "2h");
            let outcome = enter(&mut harness);
            finish(&mut harness, &node.app, outcome).await;
            assert_eq!(showing(&mut harness), Some(CODE_TITLE));
            let text = joined(&harness.draw(), CODE_TITLE);
            assert!(text.contains("expires in 2h at "), "{text}");

            let records = node.store().list(SystemTime::now()).unwrap();
            assert_eq!(records.len(), 1);
            let record = &records[0];
            assert_eq!(record.scope, InviteScope::User);
            assert_eq!(record.uses_left, 3);
            let created = record.created.time().unwrap();
            let expires = record.expires.time().unwrap();
            assert_eq!(
                expires.duration_since(created).unwrap(),
                Duration::from_secs(2 * 3_600)
            );
            assert!(created + Duration::from_secs(5) >= started);
            assert!(created <= SystemTime::now());
            node.stop().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn the_command_line_the_form_shows_makes_the_invite_it_makes() {
            let _guard = TestConfigDirGuard::new("invite-dialog-line");
            let node = Node::start("invite-dialog-line").await;
            let labels = ["Sam and Kim", "Sam's  team", "Sam-K"];
            for label in labels {
                let mut harness = opened(WIDTH, HEIGHT, invite_form());
                press(&mut harness, KeyCode::Down);
                type_into(&mut harness, label);
                press(&mut harness, KeyCode::Down);
                let outcome = state_of(&mut harness).on_key(PopupKey::Act('c'), &CX);
                let PopupOutcome::ToComposer(line) = outcome else {
                    panic!("c sent no line for {label}");
                };
                let (_, args) = line.split_once(' ').expect("a line with no verb");
                let mut ctx = RequestContext::new(Arc::clone(&node.app), WorkingMode::Repl);
                let (_, said) = Box::pin(crate::repl::mesh::run_captured(
                    &mut ctx,
                    create_abort_signal(),
                    Some(args),
                ))
                .await;
                said.unwrap();
            }
            let mut made: Vec<String> = node
                .store()
                .list(SystemTime::now())
                .unwrap()
                .into_iter()
                .filter_map(|record| record.label)
                .collect();
            made.sort();
            let mut labels = labels.map(str::to_string).to_vec();
            labels.sort();
            assert_eq!(made, labels);
            node.stop().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn a_refusal_of_the_reply_on_the_code_view_stays_under_the_field() {
            let _guard = TestConfigDirGuard::new("invite-dialog-code-refused");
            let node = Node::start("invite-dialog-code-refused").await;
            let mut harness = created(&node.app, "Sam").await;
            let own = node.started.runtime.current_destination_hash();
            let code = node.invite(InviteScope::Session, SystemTime::now());
            let said = replied(&mut harness, &node, &reply_from(&own, &code)).await;
            assert_eq!(said, Said::Refused(AcceptRefusal::OwnSession.to_string()));
            assert_eq!(showing(&mut harness), Some(CODE_TITLE));
            assert_eq!(state_of(&mut harness).banner, None);
            erase(&mut harness, 1);
            assert!(!reply_verdict(&mut harness).contains(&AcceptRefusal::OwnSession.to_string()));
            node.stop().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn the_store_refuses_a_long_label_and_one_with_invisible_characters() {
            let _guard = TestConfigDirGuard::new("invite-dialog-labels");
            let node = Node::start("invite-dialog-labels").await;
            let long = "x".repeat(INVITE_LABEL_MAX_CHARS + 1);
            for (label, refusal) in [
                (
                    long.as_str(),
                    "The label of an invite is longer than 80 characters; refusing to save it.",
                ),
                (
                    "Sam\u{200b}",
                    "The label of an invite contains control or invisible characters; refusing to save it.",
                ),
            ] {
                let mut harness = created(&node.app, label).await;
                assert_eq!(showing(&mut harness), Some(CREATE_TITLE));
                let rows = box_rows(&harness.draw(), CREATE_TITLE);
                let under = rows
                    .iter()
                    .position(|row| row.trim_start().starts_with(LABEL))
                    .map(|at| rows[at + 1].trim().to_string());
                assert!(
                    under.as_deref().is_some_and(|row| row.ends_with(refusal)),
                    "{refusal} under the label in {rows:#?}"
                );
            }
            assert!(node.store().list(SystemTime::now()).unwrap().is_empty());
            node.stop().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn with_the_mesh_off_no_invite_is_made_or_accepted() {
            let _guard = TestConfigDirGuard::new("invite-dialog-off");
            let app = AppState::test_with(|_| {});
            let mut harness = created(&app, "Sam").await;
            assert_eq!(showing(&mut harness), Some(CREATE_TITLE));
            assert_eq!(state_of(&mut harness).banner, None);
            let text = joined(&harness.draw(), CREATE_TITLE);
            assert!(text.contains(MESH_OFF), "{text}");

            let mut harness = opened(200, 60, accept_form());
            type_into(&mut harness, &sample_reply());
            let outcome = enter(&mut harness);
            finish(&mut harness, &app, outcome).await;
            assert_eq!(said(&mut harness), Said::Refused(MESH_OFF.to_string()));
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn accepting_refuses_this_session_a_blocked_one_and_one_never_heard() {
            let _guard = TestConfigDirGuard::new("invite-dialog-refusals");
            let node = Node::start("invite-dialog-refusals").await;
            let now = SystemTime::now();
            let code = node.invite(InviteScope::Session, now);
            let own = node.started.runtime.current_destination_hash();
            assert_eq!(
                accepted(&node, &reply_from(&own, &code)).await,
                Said::Refused(AcceptRefusal::OwnSession.to_string())
            );

            let blocked = node.heard("invite-dialog-blocked");
            let abort = create_abort_signal();
            let prompter = ScriptedPrompter::refusing();
            let cx = CoreCx {
                app: &node.app,
                abort: &abort,
                prompter: &prompter,
            };
            block_session_core(&cx, &blocked, None, Consent::Yes)
                .await
                .unwrap();
            let Said::Refused(err) = accepted(&node, &reply_from(&blocked, &code)).await else {
                panic!("a blocked session's reply was not refused");
            };
            assert!(err.starts_with("You blocked this session ("), "{err}");
            assert!(
                err.ends_with(&format!(
                    "Unblock it with `.mesh access unblock session {}` first if you want to accept their reply code.",
                    &blocked[..8]
                )),
                "{err}"
            );

            let unheard = "4b".repeat(16);
            assert_eq!(
                accepted(&node, &reply_from(&unheard, &code)).await,
                Said::Failed(format!(
                    "{} is not reachable yet; try again once both sessions are on the mesh. The invite was not used.",
                    &unheard[..8]
                ))
            );
            assert_eq!(
                node.store().list(SystemTime::now()).unwrap()[0].uses_left,
                1
            );
            node.stop().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn a_reply_to_no_open_invite_reads_the_same_whatever_the_reason() {
            let _guard = TestConfigDirGuard::new("invite-dialog-closed");
            let node = Node::start("invite-dialog-closed").await;
            let now = SystemTime::now();
            let bob = node.heard("invite-dialog-closed-bob");
            let expired = node.invite(InviteScope::Session, now - Duration::from_secs(7_200));
            let cancelled = node.invite(InviteScope::Session, now);
            assert!(node.store().cancel(cancelled.token(), now).unwrap());
            let used = node.invite(InviteScope::Session, now);
            done(accepted(&node, &reply_from(&bob, &used)).await);
            let never_made = InviteCode::new([7; 16], [3; 10]);
            for code in [&expired, &cancelled, &used, &never_made] {
                assert_eq!(
                    accepted(&node, &reply_from(&bob, code)).await,
                    Said::Failed(AcceptRefusal::NoOpenInvite.to_string()),
                    "{code}"
                );
            }
            node.stop().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn accepting_trusts_the_session_or_its_user_as_the_invite_says() {
            let _guard = TestConfigDirGuard::new("invite-dialog-trusts");
            let node = Node::start("invite-dialog-trusts").await;
            let now = SystemTime::now();
            let session = node.invite(InviteScope::Session, now);
            let bob = node.heard("invite-dialog-trusts-bob");
            let text = done(accepted(&node, &reply_from(&bob, &session)).await);
            assert!(
                text.ends_with(
                    " is now trusted (invite for Sam): that session can message you, ask your envoy and fetch the files you share."
                ),
                "{text}"
            );

            let user = node.invite(InviteScope::User, now);
            let cal = node.heard("invite-dialog-trusts-cal");
            let text = done(accepted(&node, &reply_from(&cal, &user)).await);
            assert!(
                text.ends_with(
                    " is now trusted (invite for Sam), every session of theirs, now and later."
                ),
                "{text}"
            );
            node.stop().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn a_user_invite_refuses_a_session_whose_user_id_is_only_claimed() {
            let _guard = TestConfigDirGuard::new("invite-dialog-unseen");
            let node = Node::start("invite-dialog-unseen").await;
            let (peer, claimed) = (announced("alpha"), announced("beta"));
            node.started.runtime.peers().observe(
                PeerSighting {
                    destination_hash: peer.destination_hash.clone(),
                    identity_hash: claimed.identity_hash,
                    name_hash: peer.name_hash,
                    public_key: None,
                    display_name: None,
                    protocol_version: 1,
                },
                SystemTime::now(),
            );
            let code = node.invite(InviteScope::User, SystemTime::now());
            assert_eq!(
                accepted(&node, &reply_from(&peer.destination_hash, &code)).await,
                Said::Failed(format!(
                    "Session {} has not been seen online with what proves its user ID, so its user cannot be trusted yet. Run `.mesh people list` to see the sessions you have seen, and try again once it is there.",
                    peer.destination_hash
                ))
            );
            node.stop().await;
        }
    }
}
