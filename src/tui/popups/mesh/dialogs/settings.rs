//! The settings dialog: a form over the `mesh:` keys `.mesh setup` writes
//! and the limits and downloads beside them, the table of what saving it
//! changes, and what the save did.

use super::super::actions::ActionSpec;
use super::super::tree::printable;
use super::super::view::{PeerLimitConfig, SettingChange, SettingsAnswers};
use super::confirm;
use super::{Body, DialogSpec, FlowBody, FlowStep, Modal, OpenModal, no_answer};
use crate::config::mesh_config::{MeshRnsd, NO_COST_CEILING, UNLIMITED_BUDGET, USE_ABSOLUTE_PATH};
use crate::repl::mesh::{
    BAD_MAILBOX_ADDRESS, BAD_PORT, BLANK_INSTANCE, CHANGE_COLUMNS, CONFIRM_QUESTION, Consent,
    CoreCx, MESH_NEEDS_SESSION, NOT_SET, SETTINGS_CHANGED, SettingsPlan, SettingsQuestions,
    asked_consent, nothing_changed, on_confirm, settings_confirm, settings_core, settings_form,
    settings_plan, turn_off_core, turn_on_core,
};
use crate::tui::help::MARGIN;
use crate::tui::keys::PopupPane;
use crate::tui::popups::kit::detail::{Banner, BannerKind};
use crate::tui::popups::kit::dialog::{Dialog, DialogAnswer, DialogView};
use crate::tui::popups::kit::form::{Field, FormDialog, FormDialogView, FormEvent, FormState};
use crate::tui::popups::kit::frame::{HintLadder, hint_line, share_width};
use crate::tui::popups::run::{PopupJob, TypedJob, result_banner};
use crate::tui::popups::{PopupKey, PopupOutcome, RunResult};
use crate::tui::theme::Theme;
use crate::utils::create_abort_signal;
use anyhow::bail;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Widget};
use std::mem;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::{Arc, Mutex, PoisonError};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

pub(super) static SPEC: DialogSpec = DialogSpec {
    actions,
    on_answer: no_answer,
};

const REVIEW: &str = "Ctrl+S review…"; // debris-exempt: the ellipsis says a question follows
const FORM_HINTS: HintLadder = &[
    &["Tab next field", "Space choose", REVIEW, "Esc cancel"],
    &["Tab next field", REVIEW, "Esc cancel"],
    &[REVIEW, "Esc cancel"],
];
const REJOIN_HINTS: HintLadder = &[&["j rejoin now", "Esc later"]];
const DONE_HINTS: HintLadder = &[&["Enter done"]];
const TITLE_NOTE: &str = "mesh: block of config.yaml";
const SAVED_TITLE: &str = "Settings saved";
/// The columns the form takes on a 120-column screen, kept as its share of
/// any other: room for a config key, its value and the question beside it.
const FORM_SHARE: u16 = 112;
const SAVED_SHARE: u16 = 90;

/// The form's fields are labelled with the config keys they write, under
/// `mesh.`, so a refusal that names a key lands on its field.
const KEY_PREFIX: &str = "mesh.";
const DISPLAY_NAME: &str = "display_name";
const PERSON_NAME: &str = "person_name";
const RNSD: &str = "rnsd";
const INSTANCE: &str = "rnsd.instance";
const PORT: &str = "rnsd.port";
const BRIEF: &str = "brief";
const MAILBOX: &str = "propagation_nodes";
const MESSAGES: &str = "peer_max_messages_per_hour";
const CONCURRENT: &str = "peer_max_concurrent";
const TOKENS: &str = "peer_max_tokens_per_hour";
const COST: &str = "peer_max_cost_usd_per_hour";
const INBOX_DIR: &str = "fetch.inbox_dir";
const TEXT_FIELDS: [&str; 10] = [
    DISPLAY_NAME,
    PERSON_NAME,
    INSTANCE,
    PORT,
    MAILBOX,
    MESSAGES,
    CONCURRENT,
    TOKENS,
    COST,
    INBOX_DIR,
];

/// The service options in the order `SettingsQuestions` words them.
const DEFAULT_SERVICE: usize = 0;
const NAMED_SERVICE: usize = 1;
const TCP_SERVICE: usize = 2;
const JOIN_ASIDE: &str = "enabled";
/// Shown on the form when the core's confirmation is not one the review
/// dialog can ask, so Ctrl+S does not pass without a word.
const NO_REVIEW: &str = "These changes cannot be reviewed here, so nothing was saved.";

/// The blanks between the change table's columns.
const COLUMN_GAP: &str = "   ";
/// The change table sits this far in under the line above it.
const TABLE_INDENT: &str = "  ";
/// The borders and a blank inside each side.
const CHROME: u16 = 4;
/// The kit's width for a dialog with a preview section.
const REVIEW_WIDTH: u16 = 78;
/// The review's rows other than its preview lines: the border and a blank
/// inside each end, its two options, and the preview's rules and heading.
const REVIEW_FRAME_ROWS: u16 = 9;
const RULE: &str = "┄"; // debris-exempt: the glyph draws the rule over the warning
const WARNING_MARK: &str = "! ";
const CONTINUED: &str = "  ";

fn actions() -> &'static [ActionSpec] {
    &[]
}

/// Opens the settings form on config.yaml as it is now, or says why it
/// cannot, as `.mesh setup` refuses before it asks.
#[cfg_attr(not(test), expect(dead_code, reason = "TASK-1983: a screen opens it"))]
pub(in crate::tui::popups::mesh) fn open_settings() -> Result<OpenModal, String> {
    let flow = SettingsFlow::open().map_err(|err| err.to_string())?;
    Ok(OpenModal {
        kind: Modal::Settings,
        body: Body::Flow(Box::new(flow)),
        on_yes: None,
        row: None,
    })
}

/// What the save job hands back: the written line, what changed and the
/// warnings, each spelled in the command prefix; `Err` holds the refusal.
type Slot = Arc<Mutex<Option<Result<SaveReport, String>>>>;

struct SaveReport {
    text: String,
    changes: Vec<SettingChange>,
    warnings: Vec<String>,
}

struct SettingsFlow {
    questions: SettingsQuestions,
    mailbox_servers: Vec<String>,
    /// The form, kept through the review and the save so a refusal or a
    /// no returns to what was typed.
    editor: Editor,
    stage: Stage,
    slot: Slot,
}

enum Stage {
    Form,
    /// The table of what saving changes, asking to write it.
    Review {
        dialog: Box<Dialog>,
        plan: Option<SettingsPlan>,
    },
    Saving,
    Saved(SaveReport),
}

impl SettingsFlow {
    fn open() -> anyhow::Result<Self> {
        let form = settings_form()?;
        let values = Values::of(&form.now, &form.questions, &form.mailbox_servers);
        let editor = Editor::new(&form.questions, &form.mailbox_servers, values, None);
        Ok(Self {
            questions: form.questions,
            mailbox_servers: form.mailbox_servers,
            editor,
            stage: Stage::Form,
            slot: Slot::default(),
        })
    }

    fn form_key(&mut self, key: PopupKey) -> FlowStep {
        match self.editor.form.state.on_key(key) {
            FormEvent::Submit => self.submit(),
            FormEvent::Taken => {
                self.editor.rechoose(&self.questions, &self.mailbox_servers);
                FlowStep::Stay
            }
            FormEvent::Unused if key == PopupKey::Esc => FlowStep::Close(PopupOutcome::None),
            FormEvent::Picked | FormEvent::Unused => FlowStep::Stay,
        }
    }

    /// Reviews what the form holds, or shows on the form why it cannot be
    /// saved: on the field a refusal names, else over the fields.
    fn submit(&mut self) -> FlowStep {
        let values = Values::read(
            &self.editor.form.state,
            &self.questions,
            &self.editor.values,
        );
        self.editor.form.set_warning(Vec::new());
        let state = &mut self.editor.form.state;
        let answers = match values.answers(&self.questions) {
            Ok(answers) => answers,
            Err((label, refusal)) => {
                state.set_error(label, Some(refusal));
                return FlowStep::Stay;
            }
        };
        match settings_plan(answers) {
            Ok(plan) => match review(&plan) {
                Some(dialog) => {
                    self.stage = Stage::Review {
                        dialog: Box::new(dialog),
                        plan: Some(plan),
                    };
                }
                None => self.editor.form.set_warning(vec![NO_REVIEW.to_string()]),
            },
            Err(err) => {
                let refusal = err.to_string();
                match refused_field(&refusal).filter(|label| state.value(label).is_some()) {
                    Some(label) => state.set_error(label, Some(refusal)),
                    None => self.editor.form.set_warning(vec![refusal]),
                }
            }
        }
        FlowStep::Stay
    }

    fn review_key(&mut self, key: PopupKey) -> FlowStep {
        let Stage::Review { dialog, plan } = &mut self.stage else {
            return FlowStep::Stay;
        };
        match dialog.on_key(key) {
            Some(DialogAnswer::Chose(0)) => {
                let Some(plan) = plan.take() else {
                    return FlowStep::Stay;
                };
                let consent = settings_confirm(&plan).consent_for(None);
                self.stage = Stage::Saving;
                let job = save(plan, consent, Arc::clone(&self.slot));
                FlowStep::Run(PopupOutcome::Run(PopupJob::Call(job)))
            }
            Some(DialogAnswer::Chose(_) | DialogAnswer::Dismissed) => {
                self.stage = Stage::Form;
                FlowStep::Stay
            }
            None => FlowStep::Stay,
        }
    }

    /// A form read afresh from config.yaml, saying why: the one the human
    /// filled was read from a file that has changed since.
    fn reopen_fresh(&mut self) -> FlowStep {
        match Self::open() {
            Ok(mut fresh) => {
                fresh.slot = Arc::clone(&self.slot);
                fresh
                    .editor
                    .form
                    .set_warning(vec![SETTINGS_CHANGED.to_string()]);
                *self = fresh;
                FlowStep::Stay
            }
            Err(err) => FlowStep::Banner(Banner {
                kind: BannerKind::Error,
                paragraphs: vec![err.to_string()],
            }),
        }
    }
}

impl FlowBody for SettingsFlow {
    fn on_key(&mut self, key: PopupKey) -> FlowStep {
        match self.stage {
            Stage::Form => self.form_key(key),
            Stage::Review { .. } => self.review_key(key),
            Stage::Saving => FlowStep::Stay,
            Stage::Saved(ref report) => saved_key(report, key),
        }
    }

    fn on_result(&mut self, result: &RunResult) -> FlowStep {
        if !matches!(self.stage, Stage::Saving) {
            return FlowStep::Stay;
        }
        let saved = self
            .slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        match saved {
            // Nothing written: the area's status says the settings match.
            Some(Ok(report)) if report.changes.is_empty() => FlowStep::Close(PopupOutcome::None),
            Some(Ok(report)) => {
                self.stage = Stage::Saved(report);
                FlowStep::Stay
            }
            Some(Err(refusal)) if refusal == SETTINGS_CHANGED => self.reopen_fresh(),
            Some(Err(refusal)) => {
                self.editor.form.set_warning(vec![refusal]);
                self.stage = Stage::Form;
                FlowStep::Stay
            }
            None => {
                let shown = result_banner(result).map(|banner| banner.paragraphs);
                self.editor.form.set_warning(shown.unwrap_or_default());
                self.stage = Stage::Form;
                FlowStep::Stay
            }
        }
    }

    fn render(&self, area: Rect, buf: &mut Buffer, theme: &Theme) {
        match &self.stage {
            Stage::Form | Stage::Saving => FormDialogView {
                dialog: &self.editor.form,
                theme,
            }
            .render(area, buf),
            Stage::Review { dialog, plan } => {
                let elided = plan
                    .as_ref()
                    .and_then(|plan| elided_review(plan, area, buf))
                    .map(|elided| elided.selected(dialog.highlighted()));
                let dialog = elided.as_ref().unwrap_or(&**dialog);
                DialogView { dialog, theme }.render(area, buf);
            }
            Stage::Saved(report) => render_saved(report, area, buf, theme),
        }
    }

    fn pane(&self) -> PopupPane {
        match self.stage {
            Stage::Form => PopupPane::Form,
            Stage::Review { .. } | Stage::Saving => PopupPane::Dialog,
            Stage::Saved(_) => PopupPane::Page,
        }
    }
}

fn saved_key(report: &SaveReport, key: PopupKey) -> FlowStep {
    match key {
        PopupKey::Enter if report.warnings.is_empty() => FlowStep::Close(PopupOutcome::None),
        // Closing first leaves the area free for the join question `.mesh on`
        // asks.
        PopupKey::Act('j') if !report.warnings.is_empty() => {
            FlowStep::Close(PopupOutcome::Run(PopupJob::Call(rejoin())))
        }
        PopupKey::Esc => FlowStep::Close(PopupOutcome::None),
        _ => FlowStep::Stay,
    }
}

/// What the form holds, as text where it is typed.
struct Values {
    display_name: String,
    person_name: String,
    rnsd: usize,
    /// Kept while another service is chosen, for when it is chosen again.
    instance: String,
    port: String,
    join: bool,
    brief: usize,
    mailbox: String,
    messages: String,
    concurrent: String,
    tokens: String,
    cost: String,
    inbox_dir: String,
}

impl Values {
    /// `now` as text, the well holding the first pinned mailbox server:
    /// saving a server already listed adds nothing, so an untouched form
    /// still changes nothing.
    fn of(
        now: &SettingsAnswers,
        questions: &SettingsQuestions,
        mailbox_servers: &[String],
    ) -> Self {
        let rnsd = match (&now.rnsd.instance, now.rnsd.port) {
            (_, Some(_)) => TCP_SERVICE,
            (Some(_), None) => NAMED_SERVICE,
            (None, None) => DEFAULT_SERVICE,
        };
        let limits = now.limits;
        Self {
            display_name: now.display_name.clone().unwrap_or_default(),
            person_name: now.person_name.clone().unwrap_or_default(),
            rnsd,
            instance: now.rnsd.instance.clone().unwrap_or_default(),
            port: now
                .rnsd
                .port
                .map(|port| port.to_string())
                .unwrap_or_default(),
            join: now.join_at_startup,
            brief: questions
                .brief_options
                .iter()
                .position(|(brief, _)| *brief == now.brief)
                .unwrap_or_default(),
            mailbox: mailbox_servers.first().cloned().unwrap_or_default(),
            messages: limits.messages_per_hour.to_string(),
            concurrent: limits.concurrency.to_string(),
            tokens: limits.tokens_per_hour.to_string(),
            cost: limits.cost_usd_per_hour.to_string(),
            inbox_dir: now
                .inbox_dir
                .as_ref()
                .map(|dir| dir.display().to_string())
                .unwrap_or_default(),
        }
    }

    /// What `state` holds, keeping from `kept` the text of a field the
    /// chosen service leaves out.
    fn read(state: &FormState, questions: &SettingsQuestions, kept: &Values) -> Self {
        let text_or_kept = |label: &str, kept: &str| match state.value(label) {
            Some(_) => state.text(label),
            None => kept.to_string(),
        };
        let chosen = state.text(RNSD);
        let brief = state.text(BRIEF);
        Self {
            display_name: state.text(DISPLAY_NAME),
            person_name: state.text(PERSON_NAME),
            rnsd: questions
                .service_options
                .iter()
                .position(|option| *option == chosen)
                .unwrap_or_default(),
            instance: text_or_kept(INSTANCE, &kept.instance),
            port: text_or_kept(PORT, &kept.port),
            join: state.checked(questions.join).unwrap_or(kept.join),
            brief: questions
                .brief_options
                .iter()
                .position(|(_, text)| *text == brief)
                .unwrap_or_default(),
            mailbox: state.text(MAILBOX),
            messages: state.text(MESSAGES),
            concurrent: state.text(CONCURRENT),
            tokens: state.text(TOKENS),
            cost: state.text(COST),
            inbox_dir: state.text(INBOX_DIR),
        }
    }

    /// The answers the text stands for, or the field whose text is not a
    /// value of its key and why. What the core refuses is left to it.
    fn answers(
        &self,
        questions: &SettingsQuestions,
    ) -> Result<SettingsAnswers, (&'static str, String)> {
        let rnsd = match self.rnsd {
            NAMED_SERVICE => MeshRnsd {
                instance: Some(self.instance.trim().to_string()),
                port: None,
            },
            TCP_SERVICE => MeshRnsd {
                instance: None,
                port: Some(
                    self.port
                        .trim()
                        .parse()
                        .map_err(|_| (PORT, BAD_PORT.to_string()))?,
                ),
            },
            _ => MeshRnsd::default(),
        };
        Ok(SettingsAnswers {
            display_name: filled(&self.display_name),
            person_name: filled(&self.person_name),
            rnsd,
            mailbox_server: filled(&self.mailbox),
            join_at_startup: self.join,
            brief: questions
                .brief_options
                .get(self.brief)
                .map(|(brief, _)| *brief)
                .unwrap_or_default(),
            limits: PeerLimitConfig {
                messages_per_hour: whole(MESSAGES, &self.messages)?,
                concurrency: whole(CONCURRENT, &self.concurrent)?,
                tokens_per_hour: whole(TOKENS, &self.tokens)?,
                cost_usd_per_hour: amount(COST, &self.cost)?,
            },
            inbox_dir: filled(&self.inbox_dir).map(PathBuf::from),
        })
    }
}

fn filled(text: &str) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// A whole-number limit, refused in the shape of the config check's
/// refusals.
fn whole<T: FromStr>(label: &'static str, text: &str) -> Result<T, (&'static str, String)> {
    let text = text.trim();
    text.parse().map_err(|_| {
        (
            label,
            format!(
                "{KEY_PREFIX}{label} is '{text}', which is not a whole number; use {UNLIMITED_BUDGET} or a positive whole number"
            ),
        )
    })
}

/// An amount of money; one the core's range refuses is left to it.
fn amount(label: &'static str, text: &str) -> Result<f64, (&'static str, String)> {
    let text = text.trim();
    text.parse().map_err(|_| {
        (
            label,
            format!(
                "{KEY_PREFIX}{label} is '{text}', which is not a number; use {NO_COST_CEILING} or a positive amount"
            ),
        )
    })
}

/// The field the core's refusal is about: a check `.mesh setup` asks
/// again on, or a config key it names.
fn refused_field(refusal: &str) -> Option<&'static str> {
    match refusal {
        BLANK_INSTANCE => Some(INSTANCE),
        BAD_PORT => Some(PORT),
        BAD_MAILBOX_ADDRESS => Some(MAILBOX),
        _ => {
            let key = refusal.strip_prefix(KEY_PREFIX)?;
            TEXT_FIELDS.into_iter().find(|label| {
                key.strip_prefix(label)
                    .is_some_and(|rest| rest.starts_with(' '))
            })
        }
    }
}

/// The form and the service and brief choices it was built with, which
/// decide the fields it shows.
struct Editor {
    form: FormDialog,
    values: Values,
}

impl Editor {
    fn new(
        questions: &SettingsQuestions,
        mailbox_servers: &[String],
        values: Values,
        focus: Option<&str>,
    ) -> Self {
        let mut state = form_state(questions, mailbox_servers, &values);
        if let Some(label) = focus {
            state = state.focused(label);
        }
        let form = FormDialog::new(Modal::Settings.title(), TITLE_NOTE, state, FORM_HINTS)
            .width_share(FORM_SHARE)
            .rule_above_notes();
        Self { form, values }
    }

    /// Builds the form again, keeping what it holds and the focus, once a
    /// choice changes what it shows: the service's own field, or which
    /// brief option carries the key.
    fn rechoose(&mut self, questions: &SettingsQuestions, mailbox_servers: &[String]) {
        let now = Values::read(&self.form.state, questions, &self.values);
        let focus = if now.rnsd != self.values.rnsd {
            RNSD
        } else if now.brief != self.values.brief {
            BRIEF
        } else {
            return;
        };
        *self = Editor::new(questions, mailbox_servers, now, Some(focus));
    }
}

fn form_state(
    questions: &SettingsQuestions,
    mailbox_servers: &[String],
    values: &Values,
) -> FormState {
    let default_aside = format!("{INSTANCE}: default");
    let mut fields = vec![
        Field::text(DISPLAY_NAME, &values.display_name).aside(questions.display_name),
        Field::text(PERSON_NAME, &values.person_name).aside(questions.person_name),
        Field::section(questions.service).faded(),
        Field::select(RNSD, &questions.service_options, values.rnsd)
            .radio()
            .option_asides(&[&default_aside, INSTANCE, PORT]),
    ];
    match values.rnsd {
        NAMED_SERVICE => {
            fields.push(Field::text(INSTANCE, &values.instance).aside(questions.instance));
        }
        TCP_SERVICE => fields.push(Field::text(PORT, &values.port).aside(questions.port)),
        _ => {}
    }
    let brief_options = questions.brief_options.map(|(_, text)| text);
    let mut brief_asides = [""; 3];
    if let Some(aside) = brief_asides.get_mut(values.brief) {
        *aside = BRIEF;
    }
    fields.extend([
        Field::check(questions.join, values.join).aside(JOIN_ASIDE),
        Field::section(questions.brief).faded(),
        Field::select(BRIEF, &brief_options, values.brief)
            .radio()
            .option_asides(&brief_asides),
        Field::section(questions.mailbox).faded(),
        Field::text(MAILBOX, &values.mailbox)
            .placeholder(&mailbox_placeholder(questions, mailbox_servers))
            .aside(&mailbox_aside(questions, mailbox_servers)),
        Field::text(MESSAGES, &values.messages).aside(UNLIMITED_BUDGET),
        Field::text(CONCURRENT, &values.concurrent).aside(UNLIMITED_BUDGET),
        Field::text(TOKENS, &values.tokens).aside(UNLIMITED_BUDGET),
        Field::text(COST, &values.cost).aside(NO_COST_CEILING),
        Field::text(INBOX_DIR, &values.inbox_dir)
            .placeholder(NOT_SET)
            .aside(USE_ABSOLUTE_PATH),
        Field::note(&format!(
            "Ctrl+S shows each change as {}, then asks: {CONFIRM_QUESTION}",
            CHANGE_COLUMNS.join(" | ")
        )),
    ]);
    FormState::new(fields)
        .tight_well_labels()
        .adjacent_wells()
        .wrap_asides()
        .wrap_errors()
        .pin_warning()
        .last_field_shows_notes()
}

/// The servers the well adds to, or while there are none, the setup's way
/// of adding one.
fn mailbox_placeholder(questions: &SettingsQuestions, mailbox_servers: &[String]) -> String {
    if mailbox_servers.is_empty() {
        questions.add_mailbox.to_string()
    } else {
        mailbox_servers.join(", ")
    }
}

/// The address question, naming the pinned servers the well does not hold.
fn mailbox_aside(questions: &SettingsQuestions, mailbox_servers: &[String]) -> String {
    match mailbox_servers.get(1..) {
        Some(rest) if !rest.is_empty() => {
            format!(
                "{} also pinned: {}",
                questions.mailbox_address,
                rest.join(", ")
            )
        }
        _ => questions.mailbox_address.to_string(),
    }
}

/// The core's preview confirmation of `plan`, its table laid out in
/// columns that wrap in the dialog rather than the REPL's bordered table.
fn review(plan: &SettingsPlan) -> Option<Dialog> {
    review_of(plan, change_rows(plan.changes()))
}

/// The review asking over `table`, the change table's lines.
fn review_of(plan: &SettingsPlan, table: Vec<String>) -> Option<Dialog> {
    let mut request = settings_confirm(plan).prompt_request();
    let mut lines = table;
    lines.extend([String::new(), CONFIRM_QUESTION.to_string()]);
    request.question = lines.join("\n");
    match confirm::ask(&request, None)?.0.body {
        Body::Choice(dialog) => Some(dialog),
        Body::Typed(_) | Body::Form(_) | Body::Flow(_) => None,
    }
}

/// The review drawn in `upper` with only the change rows that fit, so the
/// question and the options stay; None when the whole table fits.
fn elided_review(plan: &SettingsPlan, upper: Rect, buf: &Buffer) -> Option<Dialog> {
    let room = upper.inner(MARGIN).intersection(*buf.area());
    let width = usize::from(
        REVIEW_WIDTH
            .min(room.width.saturating_sub(2))
            .saturating_sub(CHROME),
    );
    let rows = usize::from(room.height.saturating_sub(REVIEW_FRAME_ROWS));
    let wrap = |line: &str| -> Vec<String> {
        textwrap::wrap(line, width.max(1))
            .into_iter()
            .map(|piece| piece.into_owned())
            .collect()
    };
    let help = settings_confirm(plan).prompt_request().help;
    let tail: usize = ["", CONFIRM_QUESTION]
        .into_iter()
        .chain(help.iter().flat_map(|help| help.split('\n')))
        .map(|line| wrap(line).len())
        .sum();
    let mut table: Vec<Vec<String>> = change_rows(plan.changes())
        .iter()
        .map(|row| wrap(row))
        .collect();
    if !elide_rows(&mut table, rows.saturating_sub(tail), more_text) {
        return None;
    }
    review_of(plan, table.into_iter().flatten().collect())
}

/// The header and a row per change, in columns; an absent value reads as
/// the command's `not set`.
fn change_rows(changes: &[SettingChange]) -> Vec<String> {
    let cells: Vec<[String; 3]> = std::iter::once(CHANGE_COLUMNS.map(str::to_string))
        .chain(changes.iter().map(|change| {
            [
                printable(change.key),
                printable(change.before.as_deref().unwrap_or(NOT_SET)),
                printable(change.after.as_deref().unwrap_or(NOT_SET)),
            ]
        }))
        .collect();
    let width = |column: usize| {
        cells
            .iter()
            .map(|row| row[column].width())
            .max()
            .unwrap_or_default()
    };
    let (key, now) = (width(0), width(1));
    cells
        .iter()
        .map(|[setting, before, after]| {
            let padded = |text: &str, width: usize| {
                format!("{text}{}", " ".repeat(width.saturating_sub(text.width())))
            };
            format!(
                "{}{COLUMN_GAP}{}{COLUMN_GAP}{after}",
                padded(setting, key),
                padded(before, now)
            )
        })
        .collect()
}

/// Writes the settings plan with the preview's token and hands the session
/// the settings written, which only the context can replace.
fn save(plan: SettingsPlan, consent: Consent, slot: Slot) -> TypedJob {
    Box::new(move |ctx| {
        Box::pin(async move {
            let abort = create_abort_signal();
            let saved = {
                let cx = CoreCx {
                    app: &ctx.app,
                    abort: &abort,
                    prompter: ctx.prompter.as_ref(),
                };
                settings_core(&cx, plan, consent).await
            };
            let saved = match saved {
                Ok(saved) => saved,
                Err(err) => {
                    *slot.lock().unwrap_or_else(PoisonError::into_inner) =
                        Some(Err(err.to_string()));
                    return Err(err);
                }
            };
            if let Some(mesh) = saved.mesh {
                ctx.update_app_config(|app| app.mesh = mesh);
            }
            let prefix = ctx.command_prefix();
            let report = SaveReport {
                text: saved.outcome.text.render(prefix),
                changes: saved
                    .changes
                    .into_iter()
                    .map(|(change, _)| change)
                    .collect(),
                warnings: saved
                    .outcome
                    .warnings
                    .iter()
                    .map(|warning| warning.render(prefix))
                    .collect(),
            };
            let output = std::iter::once(&report.text)
                .chain(&report.warnings)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n");
            *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(Ok(report));
            Ok(output)
        })
    })
}

/// `.mesh off` then `.mesh on`, once the join question `.mesh on` asks is
/// answered yes, so the node runs on the settings just written.
fn rejoin() -> TypedJob {
    Box::new(|ctx| {
        Box::pin(async move {
            let Some(session_name) = ctx
                .session
                .as_ref()
                .map(|session| session.name().to_string())
            else {
                bail!(MESH_NEEDS_SESSION);
            };
            let abort = create_abort_signal();
            let consent = {
                let cx = CoreCx {
                    app: &ctx.app,
                    abort: &abort,
                    prompter: ctx.prompter.as_ref(),
                };
                asked_consent(&cx, on_confirm(&ctx.app.config.mesh))?
            };
            if consent.is_none() {
                return Ok(nothing_changed().text.render(ctx.command_prefix()));
            }
            let off = turn_off_core(ctx, Consent::Yes).await?;
            let on = turn_on_core(ctx, &session_name, false, Consent::Yes).await?;
            let prefix = ctx.command_prefix();
            Ok([off, on]
                .iter()
                .flat_map(|outcome| std::iter::once(&outcome.text).chain(&outcome.warnings))
                .map(|text| text.render(prefix))
                .collect::<Vec<_>>()
                .join("\n"))
        })
    })
}

/// What the save did: its line, the change table and, when the mesh must
/// be rejoined for a change to apply, the command's line saying so, in a
/// box framed in the ok colour, a row above centre over the tab as the
/// steer box sits.
fn render_saved(report: &SaveReport, upper: Rect, buf: &mut Buffer, theme: &Theme) {
    let room = upper.inner(MARGIN).intersection(*buf.area());
    let width = share_width(SAVED_SHARE, upper.width).min(room.width.saturating_sub(2));
    if width <= CHROME || room.height < 3 {
        return;
    }
    let text_width = usize::from(width - CHROME);
    let lines = saved_lines(report, text_width, usize::from(room.height - 2), theme);
    let height = u16::try_from(lines.len())
        .unwrap_or(u16::MAX)
        .saturating_add(2)
        .min(room.height);
    let spare = room.height - height;
    let area = Rect {
        x: upper.x + (upper.width - width) / 2,
        y: room.y + (spare / 2).max(1).min(spare).saturating_sub(1),
        width,
        height,
    };
    let band = Rect {
        x: area.x.saturating_sub(1),
        width: area.width + 2,
        ..area
    }
    .intersection(room);
    Clear.render(band, buf);
    buf.set_style(band, theme.surface_chrome);
    buf.set_style(area, theme.surface_raised);
    let hints = if report.warnings.is_empty() {
        DONE_HINTS
    } else {
        REJOIN_HINTS
    };
    Block::bordered()
        .border_style(theme.thread_completed)
        .title(Span::styled(format!(" {SAVED_TITLE} "), theme.title))
        .title_bottom(hint_line(hints, width, theme))
        .render(area, buf);
    let x = area.x + 2;
    for (y, line) in (area.y + 1..area.bottom() - 1).zip(&lines) {
        buf.set_line(x, y, line, width - CHROME);
    }
}

/// The saved box's lines in at most `rows` when they can be: change rows
/// that do not fit give way to one line counting them, so the line above
/// the table, its header and the warnings stay.
fn saved_lines(
    report: &SaveReport,
    width: usize,
    rows: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let mark = format!("{} ", BannerKind::Ok.glyph());
    let mut lines: Vec<Line> = hanging(&report.text, &mark, width)
        .into_iter()
        .map(|line| Line::styled(line, theme.thread_completed))
        .collect();
    lines.push(Line::default());
    let table_width = width.saturating_sub(TABLE_INDENT.width());
    let mut table: Vec<Vec<Line>> = change_rows(&report.changes)
        .into_iter()
        .enumerate()
        .map(|(at, row)| {
            let style = if at == 0 { theme.faded } else { Style::new() };
            textwrap::wrap(&row, table_width.max(1))
                .into_iter()
                .map(|piece| Line::styled(format!("{TABLE_INDENT}{piece}"), style))
                .collect()
        })
        .collect();
    let mut tail = Vec::new();
    if !report.warnings.is_empty() {
        tail.push(Line::styled(RULE.repeat(width), theme.separator));
        for warning in &report.warnings {
            tail.extend(warning_lines(warning, width, theme));
        }
    }
    elide_rows(
        &mut table,
        rows.saturating_sub(lines.len() + tail.len()),
        |hidden| Line::styled(format!("{TABLE_INDENT}{}", more_text(hidden)), theme.faded),
    );
    lines.extend(table.into_iter().flatten());
    lines.extend(tail);
    lines
}

/// Whether `table`, its header and then a row per change, each as the
/// lines it takes, had to be cut to `room` lines: the header stays, then
/// the rows that fit and one line from `more` counting those left out.
fn elide_rows<T>(table: &mut Vec<Vec<T>>, room: usize, more: impl FnOnce(usize) -> T) -> bool {
    let height: usize = table.iter().map(Vec::len).sum();
    if height <= room || table.len() <= 1 {
        return false;
    }
    let mut left = room.saturating_sub(table[0].len() + 1);
    let shown = 1 + table[1..]
        .iter()
        .take_while(|row| {
            let fits = row.len() <= left;
            left = left.saturating_sub(row.len());
            fits
        })
        .count();
    let hidden = table.len() - shown;
    table.truncate(shown);
    table.push(vec![more(hidden)]);
    true
}

fn more_text(hidden: usize) -> String {
    format!("and {hidden} more")
}

/// `text` wrapped after `mark`, its further rows set in under the first's
/// text.
fn hanging(text: &str, mark: &str, width: usize) -> Vec<String> {
    let room = width.saturating_sub(mark.width()).max(1);
    textwrap::wrap(text, room)
        .into_iter()
        .enumerate()
        .map(|(at, line)| {
            let lead = if at == 0 {
                mark.to_string()
            } else {
                " ".repeat(mark.width())
            };
            format!("{lead}{line}")
        })
        .collect()
}

/// A warning in the warn colour after its mark, the commands it quotes in
/// backticks drawn in the accent without them, wrapped at spaces.
fn warning_lines(text: &str, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let room = width.saturating_sub(WARNING_MARK.width()).max(1);
    let mut rows: Vec<Vec<(char, bool)>> = vec![Vec::new()];
    for word in quoted_words(text) {
        let used: usize = rows
            .last()
            .map_or(0, |row| row.iter().filter_map(|(c, _)| c.width()).sum());
        let wide: usize = word.iter().filter_map(|(c, _)| c.width()).sum();
        match rows.last_mut() {
            Some(row) if row.is_empty() => row.extend(word),
            Some(row) if used + 1 + wide <= room => {
                row.push((' ', false));
                row.extend(word);
            }
            _ => rows.push(word),
        }
    }
    rows.into_iter()
        .enumerate()
        .map(|(at, row)| {
            let lead = if at == 0 { WARNING_MARK } else { CONTINUED };
            let mut spans = vec![Span::styled(lead, theme.thread_running)];
            let mut run = String::new();
            let mut quoted = false;
            for (c, code) in row {
                if code != quoted && !run.is_empty() {
                    spans.push(quoted_span(mem::take(&mut run), quoted, theme));
                }
                quoted = code;
                run.push(c);
            }
            if !run.is_empty() {
                spans.push(quoted_span(run, quoted, theme));
            }
            Line::from(spans)
        })
        .collect()
}

fn quoted_span(text: String, quoted: bool, theme: &Theme) -> Span<'static> {
    let style = if quoted {
        theme.your_turn
    } else {
        theme.thread_running
    };
    Span::styled(text, style)
}

/// The words of `text` split at spaces, each character marked with whether
/// it stands between backticks, the backticks dropped.
fn quoted_words(text: &str) -> Vec<Vec<(char, bool)>> {
    let mut words = Vec::new();
    let mut word = Vec::new();
    let mut quoted = false;
    for c in text.chars() {
        match c {
            '`' => quoted = !quoted,
            ' ' if !word.is_empty() => words.push(mem::take(&mut word)),
            ' ' => {}
            c => word.push((c, quoted)),
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}

#[cfg(test)]
mod tests {
    use super::super::super::test_support::{CX, loaded, open_on, press, select, state_of};
    use super::super::super::tests::hint_keys;
    use super::super::super::tree::{MeRow, RowKey};
    use super::super::super::view::APPLY_WITH_OFF_ON;
    use super::super::super::{DIALOG_HINTS, State, Tab, fixtures};
    use super::*;
    use crate::config::mesh_config::MeshBrief;
    use crate::config::{AppState, RequestContext, Session, WorkingMode, paths};
    use crate::prompt::{PromptAnswer, ScriptedPrompter};
    use crate::repl::mesh::{ALREADY_MATCH, WROTE};
    use crate::sandbox::SANDBOX_ENV_FLAG;
    use crate::testing::{EnvVarGuard, TestConfigDirGuard};
    use crate::tui::tests::Harness;
    use crate::tui::tests::grid::{dark_truecolor_theme, token_grid};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use serial_test::serial;
    use std::fs;

    const WIDTH: u16 = 120;
    const HEIGHT: u16 = 36;
    const SIZES: [(u16, u16); 3] = [(WIDTH, HEIGHT), (80, 24), (160, 48)];
    const SERVER: &str = "6be1f0a2c94d7e3b5a18f0c2d6e4b9a7";
    const ERROR_MARK: &str = "✗ "; // debris-exempt: the form's drawn error mark
    const WARNING_MARK: &str = "! ";

    /// config.yaml with a `mesh:` block, for the form to read while it lives.
    struct Config {
        _sandbox: EnvVarGuard,
        _dir: TestConfigDirGuard,
    }

    impl Config {
        fn new(name: &str, mesh_body: &str) -> Self {
            let dir = TestConfigDirGuard::new(name);
            Self::write(mesh_body);
            Self {
                _sandbox: EnvVarGuard::unset(SANDBOX_ENV_FLAG),
                _dir: dir,
            }
        }

        fn write(mesh_body: &str) {
            let text = format!("model: openai:gpt-4o\nmesh:\n{mesh_body}");
            fs::write(paths::config_file(), text).unwrap();
        }
    }

    fn body_named(display_name: &str) -> String {
        format!(
            "  display_name: {display_name}\n  person_name: Alex\n  propagation_nodes: [{SERVER}]\n  \
             peer_max_messages_per_hour: 60\n  peer_max_concurrent: 1\n  \
             peer_max_tokens_per_hour: 100000\n  peer_max_cost_usd_per_hour: 0\n"
        )
    }

    fn body() -> String {
        body_named("Alex")
    }

    fn context() -> RequestContext {
        let app = AppState::test_with(|config| config.function_calling_support = true);
        RequestContext::new(app, WorkingMode::Repl)
    }

    fn opened() -> SettingsFlow {
        SettingsFlow::open().unwrap()
    }

    fn ctrl_s() -> PopupKey {
        PopupKey::Text(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL))
    }

    fn text_key(c: char) -> PopupKey {
        PopupKey::Text(KeyEvent::from(KeyCode::Char(c)))
    }

    fn done(output: &str) -> RunResult {
        RunResult {
            output: output.to_string(),
            error: None,
            cancelled: false,
        }
    }

    /// Replaces what the text field `label` holds with `text`, typed.
    fn fill(flow: &mut SettingsFlow, label: &str, text: &str) {
        flow.editor.form.state.clear(label);
        for c in text.chars() {
            flow.on_key(text_key(c));
        }
    }

    /// Moves the radio group `label` on with Space until it shows `option`.
    fn choose(flow: &mut SettingsFlow, label: &str, option: &str) {
        flow.editor.form.state.clear(label);
        for _ in 0..3 {
            if flow.editor.form.state.text(label) == option {
                return;
            }
            flow.on_key(PopupKey::Space);
        }
        assert_eq!(flow.editor.form.state.text(label), option);
    }

    fn choose_service(flow: &mut SettingsFlow, index: usize) {
        let option = flow.questions.service_options[index];
        choose(flow, RNSD, option);
    }

    fn brief_option(flow: &SettingsFlow, brief: MeshBrief) -> &'static str {
        let (_, text) = flow
            .questions
            .brief_options
            .into_iter()
            .find(|(option, _)| *option == brief)
            .unwrap();
        text
    }

    fn submitted(flow: &mut SettingsFlow) {
        assert!(matches!(flow.on_key(ctrl_s()), FlowStep::Stay));
    }

    /// The job a yes to the review runs.
    fn yes(flow: &mut SettingsFlow) -> TypedJob {
        assert!(matches!(flow.stage, Stage::Review { .. }));
        flow.on_key(PopupKey::Up);
        match flow.on_key(PopupKey::Enter) {
            FlowStep::Run(PopupOutcome::Run(PopupJob::Call(job))) => job,
            _ => panic!("yes runs no call"),
        }
    }

    fn rows_of(buffer: &Buffer) -> Vec<String> {
        buffer
            .area
            .rows()
            .map(|row| row.positions().map(|at| buffer[at].symbol()).collect())
            .collect()
    }

    /// The flow drawn alone over a screen `width` by `height`.
    fn drawn(flow: &SettingsFlow, width: u16, height: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| {
                let area = frame.area();
                flow.render(area, frame.buffer_mut(), &Theme::fallback(true));
            })
            .unwrap();
        rows_of(terminal.backend().buffer())
    }

    /// Whether `row` holds the well labelled `label`, set in from a border.
    fn is_well(row: &str, label: &str) -> bool {
        let start = format!("{label} ");
        row.split('│') // debris-exempt: the box's drawn border
            .any(|cell| cell.chars().skip(1).collect::<String>().starts_with(&start))
    }

    /// The error drawn under the well labelled `label`, its wrapped rows
    /// joined; a blank row or the box's bottom edge always follows it.
    fn error_under(rows: &[String], label: &str) -> Option<String> {
        let at = rows.iter().position(|row| is_well(row, label))?;
        let next = rows.get(at + 1)?;
        let start = next.find(ERROR_MARK)? + ERROR_MARK.len();
        let text = next[start..].trim_end().trim_end_matches('│'); // debris-exempt: the box's drawn border
        let more = rows[at + 2..]
            .iter()
            .take_while(|row| row.contains('│')) // debris-exempt: the box's drawn border
            .map(|row| box_text(row).trim())
            .take_while(|text| !text.is_empty());
        Some(
            std::iter::once(text.trim())
                .chain(more)
                .collect::<Vec<_>>()
                .join(" "),
        )
    }

    /// The widest cell between the drawn borders of `row`, the box's text.
    fn box_text(row: &str) -> &str {
        row.split('│') // debris-exempt: the box's drawn border
            .max_by_key(|cell| cell.chars().count())
            .unwrap_or_default()
    }

    /// Saves the form, which stays open with the error under `label`.
    fn refused(flow: &mut SettingsFlow, label: &str) -> Option<String> {
        submitted(flow);
        assert!(matches!(flow.stage, Stage::Form));
        error_under(&drawn(flow, WIDTH, HEIGHT), label)
    }

    /// What the core says of the answers config.yaml holds with `change` made.
    fn core_refusal(change: impl FnOnce(&mut SettingsAnswers)) -> String {
        let mut answers = settings_form().unwrap().now;
        change(&mut answers);
        settings_plan(answers).err().unwrap().to_string()
    }

    #[test]
    #[serial]
    fn a_blank_instance_name_is_refused_on_its_field() {
        let _config = Config::new("settings-blank-instance", &body());
        let mut flow = opened();
        choose_service(&mut flow, NAMED_SERVICE);
        fill(&mut flow, INSTANCE, "  ");
        assert_eq!(
            refused(&mut flow, INSTANCE).as_deref(),
            Some(BLANK_INSTANCE)
        );
    }

    #[test]
    #[serial]
    fn a_port_that_is_not_one_is_refused_on_its_field() {
        let _config = Config::new("settings-bad-port", &body());
        for port in ["abc", "0"] {
            let mut flow = opened();
            choose_service(&mut flow, TCP_SERVICE);
            fill(&mut flow, PORT, port);
            assert_eq!(
                refused(&mut flow, PORT).as_deref(),
                Some(BAD_PORT),
                "{port}"
            );
        }
    }

    #[test]
    #[serial]
    fn a_mailbox_server_that_is_no_address_is_refused_on_its_field() {
        let _config = Config::new("settings-bad-mailbox", &body());
        let mut flow = opened();
        fill(&mut flow, MAILBOX, "not-hex");
        assert_eq!(
            refused(&mut flow, MAILBOX).as_deref(),
            Some(BAD_MAILBOX_ADDRESS)
        );
    }

    #[test]
    #[serial]
    fn a_relative_inbox_dir_is_refused_on_its_field() {
        let _config = Config::new("settings-relative-inbox", &body());
        let refusal = core_refusal(|answers| answers.inbox_dir = Some(PathBuf::from("inbox")));
        assert!(
            refusal.starts_with("mesh.fetch.inbox_dir is 'inbox'"),
            "{refusal}"
        );
        let mut flow = opened();
        fill(&mut flow, INBOX_DIR, "inbox");
        assert_eq!(refused(&mut flow, INBOX_DIR), Some(refusal));
    }

    #[test]
    #[serial]
    fn a_negative_cost_ceiling_is_refused_on_its_field() {
        let _config = Config::new("settings-negative-cost", &body());
        let refusal = core_refusal(|answers| answers.limits.cost_usd_per_hour = -1.0);
        assert!(
            refusal.starts_with("mesh.peer_max_cost_usd_per_hour is -1,"),
            "{refusal}"
        );
        let mut flow = opened();
        fill(&mut flow, COST, "-1");
        assert_eq!(refused(&mut flow, COST), Some(refusal));
    }

    #[test]
    #[serial]
    fn the_whole_number_limits_take_zero_and_a_large_number() {
        let _config = Config::new("settings-limits", &body());
        for label in [MESSAGES, CONCURRENT, TOKENS] {
            for text in ["0", "4000000000"] {
                let mut flow = opened();
                fill(&mut flow, label, text);
                submitted(&mut flow);
                assert!(matches!(flow.stage, Stage::Review { .. }), "{label} {text}");
            }
        }
    }

    #[test]
    #[serial]
    fn a_limit_that_is_not_a_number_is_refused_on_its_field() {
        let _config = Config::new("settings-limit-text", &body());
        for label in [MESSAGES, CONCURRENT, TOKENS] {
            let mut flow = opened();
            fill(&mut flow, label, "abc");
            let refusal = whole::<u64>(label, "abc").unwrap_err().1;
            assert_eq!(refused(&mut flow, label), Some(refusal), "{label}");
        }
        let mut flow = opened();
        fill(&mut flow, COST, "abc");
        let refusal = amount(COST, "abc").unwrap_err().1;
        assert_eq!(refused(&mut flow, COST), Some(refusal));
    }

    #[test]
    #[serial]
    fn the_form_opens_on_what_config_yaml_holds() {
        let more =
            "  rnsd:\n    port: 4242\n  brief: manual\n  fetch:\n    inbox_dir: /srv/inbox\n";
        let _config = Config::new("settings-prefilled", &format!("{}{more}", body()));
        let flow = opened();
        let state = &flow.editor.form.state;
        for (label, text) in [
            (DISPLAY_NAME, "Alex"),
            (PERSON_NAME, "Alex"),
            (PORT, "4242"),
            (MAILBOX, SERVER),
            (MESSAGES, "60"),
            (CONCURRENT, "1"),
            (TOKENS, "100000"),
            (COST, "0"),
            (INBOX_DIR, "/srv/inbox"),
        ] {
            assert_eq!(state.text(label), text, "{label}");
        }
        assert_eq!(
            state.text(RNSD),
            flow.questions.service_options[TCP_SERVICE]
        );
        assert_eq!(state.text(BRIEF), brief_option(&flow, MeshBrief::Manual));
        assert_eq!(state.checked(flow.questions.join), Some(false));
        assert_eq!(state.value(INSTANCE), None);
        let screen = drawn(&flow, WIDTH, HEIGHT).join("\n");
        assert!(screen.contains(SERVER), "{screen}");
    }

    #[test]
    #[serial]
    fn an_untouched_form_plans_no_change() {
        let _config = Config::new("settings-untouched", &body());
        let flow = opened();
        let values = Values::read(
            &flow.editor.form.state,
            &flow.questions,
            &flow.editor.values,
        );
        let answers = values.answers(&flow.questions).unwrap();
        assert_eq!(answers.mailbox_server.as_deref(), Some(SERVER));
        let plan = settings_plan(answers).unwrap();
        assert!(plan.changes().is_empty());
    }

    #[test]
    #[serial]
    fn the_mailbox_well_names_the_other_pinned_servers() {
        let other = "fedcba9876543210fedcba9876543210";
        let pinned = body().replace(&format!("[{SERVER}]"), &format!("[{SERVER}, {other}]"));
        let _config = Config::new("settings-two-servers", &pinned);
        let mut flow = opened();
        let state = mem::replace(&mut flow.editor.form.state, FormState::new(Vec::new()));
        flow.editor.form.state = state.focused(MAILBOX);
        assert_eq!(flow.editor.form.state.text(MAILBOX), SERVER);
        for (width, height) in SIZES {
            let screen = drawn(&flow, width, height).join("\n");
            assert!(screen.contains(other), "{width}x{height}: {screen}");
        }
    }

    #[test]
    #[serial]
    fn each_service_choice_shows_only_its_own_field_and_keeps_what_was_typed() {
        let _config = Config::new("settings-service", &body());
        let mut flow = opened();
        let shown = |flow: &SettingsFlow| {
            let state = &flow.editor.form.state;
            (state.value(INSTANCE).is_some(), state.value(PORT).is_some())
        };
        assert_eq!(shown(&flow), (false, false));
        choose_service(&mut flow, NAMED_SERVICE);
        assert_eq!(shown(&flow), (true, false));
        fill(&mut flow, INSTANCE, "lab");
        choose_service(&mut flow, TCP_SERVICE);
        assert_eq!(shown(&flow), (false, true));
        choose_service(&mut flow, DEFAULT_SERVICE);
        assert_eq!(shown(&flow), (false, false));
        choose_service(&mut flow, NAMED_SERVICE);
        assert_eq!(flow.editor.form.state.text(INSTANCE), "lab");

        flow.on_key(PopupKey::Space);
        assert_eq!(
            flow.editor.form.state.text(RNSD),
            flow.questions.service_options[TCP_SERVICE]
        );
    }

    #[test]
    #[serial]
    fn every_key_the_form_names_does_what_it_says() {
        let _config = Config::new("settings-form-keys", &body());
        for key in hint_keys(FORM_HINTS) {
            let mut flow = opened();
            match key {
                "Tab" => {
                    flow.on_key(PopupKey::Tab);
                    flow.on_key(text_key('x'));
                    assert_eq!(flow.editor.form.state.text(PERSON_NAME), "Alexx");
                }
                "Space" => {
                    let auto = brief_option(&flow, MeshBrief::Auto);
                    choose(&mut flow, BRIEF, auto);
                    flow.on_key(PopupKey::Space);
                    let manual = brief_option(&flow, MeshBrief::Manual);
                    assert_eq!(flow.editor.form.state.text(BRIEF), manual);
                }
                "Ctrl+S" => {
                    submitted(&mut flow);
                    assert!(matches!(flow.stage, Stage::Review { .. }));
                }
                "Esc" => {
                    let step = flow.on_key(PopupKey::Esc);
                    assert!(matches!(step, FlowStep::Close(PopupOutcome::None)));
                }
                key => panic!("no test presses {key}"),
            }
        }
    }

    #[test]
    #[serial]
    fn no_to_the_review_returns_to_the_form_as_it_was_filled() {
        let _config = Config::new("settings-review-no", &body());
        let mut flow = opened();
        fill(&mut flow, PERSON_NAME, "Ada");
        submitted(&mut flow);
        let screen = drawn(&flow, WIDTH, HEIGHT).join("\n");
        for shown in ["mesh.person_name", "Ada", CONFIRM_QUESTION] {
            assert!(screen.contains(shown), "{shown}: {screen}");
        }
        assert_eq!(flow.pane(), PopupPane::Dialog);
        for no in [PopupKey::Esc, PopupKey::Enter] {
            assert!(matches!(flow.on_key(no), FlowStep::Stay));
            assert!(matches!(flow.stage, Stage::Form));
            assert_eq!(flow.editor.form.state.text(PERSON_NAME), "Ada");
            submitted(&mut flow);
        }
    }

    #[test]
    #[serial]
    fn the_review_shows_every_change_its_question_and_keys_at_every_size() {
        let _config = Config::new("settings-review-sizes", &body());
        let mut flow = opened();
        fill(&mut flow, DISPLAY_NAME, "Lab");
        fill(&mut flow, PERSON_NAME, "Ada");
        submitted(&mut flow);
        assert!(matches!(flow.stage, Stage::Review { .. }));
        let shown = [
            "mesh.display_name",
            "mesh.person_name",
            "Alex",
            "Lab",
            "Ada",
            CONFIRM_QUESTION,
        ];
        for (width, height) in SIZES {
            let screen = drawn(&flow, width, height).join("\n");
            for text in shown.iter().copied().chain(hint_keys(DIALOG_HINTS)) {
                assert!(screen.contains(text), "{width}x{height} {text}: {screen}");
            }
        }
    }

    #[test]
    #[serial]
    fn many_changes_in_review_keep_the_header_question_and_keys_at_every_size() {
        let _config = Config::new("settings-review-many", &body());
        let mut flow = opened();
        fill(&mut flow, DISPLAY_NAME, "Ada");
        fill(&mut flow, PERSON_NAME, "Ada Lovelace");
        choose_service(&mut flow, TCP_SERVICE);
        fill(&mut flow, PORT, "37430");
        let auto = brief_option(&flow, MeshBrief::Auto);
        choose(&mut flow, BRIEF, auto);
        fill(&mut flow, MAILBOX, "0123456789abcdef0123456789abcdef");
        fill(&mut flow, MESSAGES, "30");
        fill(&mut flow, CONCURRENT, "2");
        fill(&mut flow, TOKENS, "5000");
        fill(&mut flow, COST, "2");
        fill(&mut flow, INBOX_DIR, "/tmp/coyote-inbox");
        submitted(&mut flow);
        let Stage::Review {
            plan: Some(plan), ..
        } = &flow.stage
        else {
            panic!("no review");
        };
        let changes = plan.changes().to_vec();
        assert!(changes.len() >= 9, "{changes:?}");
        let header = &change_rows(&changes)[0];

        for (width, height) in SIZES {
            let rows = drawn(&flow, width, height);
            let screen = rows.join("\n");
            let words = box_words(&rows)
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            for shown in [header.as_str(), CONFIRM_QUESTION] {
                let shown = shown.split_whitespace().collect::<Vec<_>>().join(" ");
                assert!(words.contains(&shown), "{width}x{height} {shown}: {screen}");
            }
            for key in hint_keys(DIALOG_HINTS) {
                assert!(screen.contains(key), "{width}x{height} {key}: {screen}");
            }
            let hidden = changes
                .iter()
                .filter(|change| !words.contains(&format!("{} ", change.key)))
                .count();
            assert_eq!(
                words.contains(&more_text(hidden)),
                hidden > 0,
                "{width}x{height}: {screen}"
            );
            if (width, height) == (80, 24) {
                assert!(hidden > 0, "{screen}");
            }
        }
    }

    #[test]
    #[serial]
    fn a_refusal_shows_in_full_with_the_keys_at_every_size() {
        let _config = Config::new("settings-refused-sizes", &body());
        let refusal = core_refusal(|answers| answers.inbox_dir = Some(PathBuf::from("inbox")));
        let mut flow = opened();
        fill(&mut flow, INBOX_DIR, "inbox");
        submitted(&mut flow);
        assert!(matches!(flow.stage, Stage::Form));
        for (width, height) in SIZES {
            let rows = drawn(&flow, width, height);
            let error = error_under(&rows, INBOX_DIR);
            assert_eq!(error.as_deref(), Some(refusal.as_str()), "{width}x{height}");
            let screen = rows.join("\n");
            for key in FORM_HINTS.last().unwrap().iter() {
                assert!(screen.contains(key), "{width}x{height} {key}: {screen}");
            }
        }
    }

    #[test]
    #[serial]
    fn a_save_cancelled_before_it_reports_says_so_on_the_form() {
        let _config = Config::new("settings-save-cancelled", &body());
        let mut flow = opened();
        flow.stage = Stage::Saving;
        let cancelled = RunResult {
            output: String::new(),
            error: None,
            cancelled: true,
        };
        assert!(matches!(flow.on_result(&cancelled), FlowStep::Stay));
        assert!(matches!(flow.stage, Stage::Form));
        let screen = drawn(&flow, WIDTH, HEIGHT).join("\n");
        assert!(screen.contains("Cancelled"), "{screen}");
    }

    /// The rows of the form's warning in `rows`, each after its mark, joined.
    fn warning_in(rows: &[String]) -> String {
        rows.iter()
            .filter_map(|row| box_text(row).trim().strip_prefix(WARNING_MARK))
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// The box's text in `rows`, each row trimmed and joined with a blank,
    /// so wrapped words read as one line again.
    fn box_words(rows: &[String]) -> String {
        rows.iter()
            .map(|row| box_text(row).trim())
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    #[serial]
    fn a_warning_stays_in_view_with_the_focus_on_the_last_field_at_every_size() {
        let _config = Config::new("settings-warning-pinned", &body());
        let mut flow = opened();
        let state = mem::replace(&mut flow.editor.form.state, FormState::new(Vec::new()));
        flow.editor.form.state = state.focused(INBOX_DIR);
        flow.editor
            .form
            .set_warning(vec![SETTINGS_CHANGED.to_string()]);
        for (width, height) in SIZES {
            let rows = drawn(&flow, width, height);
            assert_eq!(
                warning_in(&rows),
                SETTINGS_CHANGED,
                "{width}x{height}: {rows:#?}"
            );
            assert!(
                rows.iter().any(|row| is_well(row, INBOX_DIR)),
                "{width}x{height}: {rows:#?}"
            );
        }
    }

    #[test]
    #[serial]
    fn the_confirm_question_note_is_reached_on_a_small_screen() {
        let _config = Config::new("settings-note-small", &body());
        let mut flow = opened();
        let state = mem::replace(&mut flow.editor.form.state, FormState::new(Vec::new()));
        flow.editor.form.state = state.focused(INBOX_DIR);
        let rows = drawn(&flow, 80, 24);
        let words = box_words(&rows);
        assert!(words.contains(CONFIRM_QUESTION), "{rows:#?}");
    }

    #[tokio::test]
    #[serial]
    async fn control_and_format_characters_never_reach_the_review_or_the_saved_table() {
        const RAW: &str = "Al\u{1b}[31mex\u{202e}\u{200b}";
        const HIDDEN: [char; 3] = ['\u{1b}', '\u{202e}', '\u{200b}'];
        let _config = Config::new("settings-printable", &body());
        let mut flow = opened();
        let mut values = Values::read(
            &flow.editor.form.state,
            &flow.questions,
            &flow.editor.values,
        );
        values.display_name = RAW.to_string();
        flow.editor = Editor::new(&flow.questions, &flow.mailbox_servers, values, None);
        let clean = printable(RAW);
        assert_eq!(clean, "Al[31mex");
        let assert_clean = |rows: &[String], stage: &str| {
            let screen = rows.join("\n");
            assert!(!screen.contains(HIDDEN), "{stage}: {screen:?}");
            assert!(screen.contains(&clean), "{stage}: {screen}");
        };

        submitted(&mut flow);
        assert_clean(&drawn(&flow, WIDTH, HEIGHT), "review");
        let output = yes(&mut flow)(&mut context()).await.unwrap();
        assert!(matches!(flow.on_result(&done(&output)), FlowStep::Stay));
        assert_eq!(report(&flow).changes[0].after.as_deref(), Some(RAW));
        assert_clean(&drawn(&flow, WIDTH, HEIGHT), "saved");
    }

    #[tokio::test]
    #[serial]
    async fn yes_writes_with_the_previews_token_and_the_session_takes_the_new_block() {
        let _config = Config::new("settings-save", &body());
        let mut flow = opened();
        fill(&mut flow, PERSON_NAME, "Ada");
        submitted(&mut flow);
        let job = yes(&mut flow);
        assert_eq!(flow.pane(), PopupPane::Dialog);
        let mut ctx = context();

        let output = job(&mut ctx).await.unwrap();

        assert_eq!(output, WROTE);
        let written = fs::read_to_string(paths::config_file()).unwrap();
        assert!(written.contains("person_name: Ada"), "{written}");
        assert_eq!(ctx.app.config.mesh.person_name.as_deref(), Some("Ada"));
        assert!(matches!(flow.on_result(&done(&output)), FlowStep::Stay));
        let Stage::Saved(report) = &flow.stage else {
            panic!("the save shows nothing");
        };
        let change = SettingChange {
            key: "mesh.person_name",
            before: Some("Alex".to_string()),
            after: Some("Ada".to_string()),
        };
        assert_eq!(report.changes, [change]);
        assert!(report.warnings.is_empty());
    }

    #[tokio::test]
    #[serial]
    async fn settings_that_change_nothing_close_on_the_commands_line() {
        let _config = Config::new("settings-unchanged", &body());
        let mut state = loaded(fixtures::view());
        state.show_modal(open_settings().unwrap(), &CX);
        assert!(matches!(state.on_key(ctrl_s(), &CX), PopupOutcome::None));
        state.on_key(PopupKey::Up, &CX);
        let PopupOutcome::Run(PopupJob::Call(job)) = state.on_key(PopupKey::Enter, &CX) else {
            panic!("yes runs no call");
        };
        assert!(state.modal.is_some());

        let output = job(&mut context()).await.unwrap();
        state.on_result(done(&output));

        assert!(state.modal.is_none());
        let banner = Banner {
            kind: BannerKind::Ok,
            paragraphs: vec![ALREADY_MATCH.to_string()],
        };
        assert_eq!(state.banner, Some(banner));
    }

    #[tokio::test]
    #[serial]
    async fn a_config_changed_before_the_yes_reopens_the_form_read_afresh() {
        let _config = Config::new("settings-stale", &body());
        let mut flow = opened();
        fill(&mut flow, PERSON_NAME, "Ada");
        submitted(&mut flow);
        Config::write(&body_named("Bea"));
        let job = yes(&mut flow);

        let err = job(&mut context()).await.err().unwrap();

        assert_eq!(err.to_string(), SETTINGS_CHANGED);
        let result = RunResult {
            output: String::new(),
            error: Some(crate::utils::pretty_error(&err)),
            cancelled: false,
        };
        assert!(matches!(flow.on_result(&result), FlowStep::Stay));
        assert!(matches!(flow.stage, Stage::Form));
        let state = &flow.editor.form.state;
        assert_eq!(state.text(DISPLAY_NAME), "Bea");
        assert_eq!(state.text(PERSON_NAME), "Alex");
        let screen = drawn(&flow, WIDTH, HEIGHT).join("\n");
        let (lead, _) = SETTINGS_CHANGED.split_once(';').unwrap();
        assert!(screen.contains(lead), "{screen}");
    }

    #[tokio::test]
    #[serial]
    async fn the_rejoin_asks_the_join_question_and_a_no_leaves_the_mesh_alone() {
        let mut ctx = context();
        let err = rejoin()(&mut ctx).await.err().unwrap();
        assert_eq!(err.to_string(), MESH_NEEDS_SESSION);

        ctx.session = Some(Session::default());
        ctx.prompter = Arc::new(ScriptedPrompter::new(vec![PromptAnswer::Confirmed(false)]));
        let output = rejoin()(&mut ctx).await.unwrap();
        assert_eq!(output, nothing_changed().text.plain());
        assert!(ctx.app.mesh.get().is_none());
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn yes_to_the_rejoin_turns_the_mesh_off_then_on_with_the_settings_saved() {
        use super::super::super::view::{UserId, started_runtime};
        use crate::repl::mesh::{
            JOINED_LEAD, JOINED_TAIL, OFF_LINE_LEAD, OFF_LINE_OFF, OFF_LINE_SCOPE,
        };
        use tokio::io::AsyncReadExt;
        use tokio::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let relay = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut sink = [0u8; 1024];
                    while stream.read(&mut sink).await.is_ok_and(|read| read > 0) {}
                });
            }
        });
        let body = format!("{}  rnsd:\n    port: {}\n", body(), addr.port());
        let _config = Config::new("settings-rejoin-yes", &body);
        let mut ctx = context();
        let started = started_runtime("settings-rejoin-yes").await;
        ctx.app.mesh.install(started.runtime.clone()).unwrap();
        saved(&mut ctx, |flow| fill(flow, MESSAGES, "30")).await;
        assert_eq!(ctx.app.config.mesh.rnsd.port, Some(addr.port()));
        ctx.session = Some(Session::default());
        let prompter = Arc::new(ScriptedPrompter::new(vec![PromptAnswer::Confirmed(true)]));
        ctx.prompter = prompter.clone();

        let output = rejoin()(&mut ctx).await.unwrap();

        let asked: Vec<String> = prompter
            .requests()
            .into_iter()
            .map(|request| request.question)
            .collect();
        let join = on_confirm(&ctx.app.config.mesh).prompt_request().question;
        assert_eq!(asked, [join]);
        let runtime = ctx.app.mesh.get().expect("the mesh is on after the rejoin");
        let off = output
            .find(&format!("{OFF_LINE_LEAD}{OFF_LINE_OFF}{OFF_LINE_SCOPE}"))
            .unwrap_or_else(|| panic!("no off line: {output}"));
        let on = output
            .find(JOINED_LEAD)
            .unwrap_or_else(|| panic!("no join line: {output}"));
        assert!(off < on, "{output}");
        let joined = output[on..].lines().next().unwrap();
        let destination = UserId::new(&runtime.current_destination_hash());
        assert!(joined.contains(destination.short()), "{output}");
        assert!(joined.ends_with(JOINED_TAIL), "{output}");

        assert!(ctx.app.mesh.stop().await.unwrap());
        relay.abort();
    }

    /// The area over Me with Settings highlighted, as the form opens from.
    fn over_me(width: u16, height: u16) -> Harness {
        let mut harness = open_on(width, height, fixtures::view());
        for _ in 0..4 {
            press(&mut harness, KeyCode::Tab);
        }
        let state = state_of(&mut harness);
        assert_eq!(state.tab, Tab::Me);
        select(state, &RowKey::Me(MeRow::Settings));
        state.on_context(&CX);
        harness.draw();
        harness
    }

    /// `open` drawn over Me on a screen `width` by `height`, and handed back.
    fn drawn_over_me(open: OpenModal, width: u16, height: u16) -> (String, OpenModal) {
        let mut harness = over_me(width, height);
        state_of(&mut harness).show_modal(open, &CX);
        let screen = harness.draw();
        let open = state_of(&mut harness).modal.take().unwrap();
        (screen, *open)
    }

    /// The whole terminal as a grid of colour tokens, drawn in the theme whose
    /// tokens are all told apart.
    fn token_screen(open: OpenModal) -> (String, OpenModal) {
        let mut harness = over_me(WIDTH, HEIGHT);
        state_of(&mut harness).show_modal(open, &CX);
        let theme = dark_truecolor_theme();
        harness.app.set_no_color(false);
        harness.app.set_theme(dark_truecolor_theme());
        let mut terminal = Terminal::new(TestBackend::new(WIDTH, HEIGHT)).unwrap();
        terminal.draw(|frame| harness.app.render(frame)).unwrap();
        let grid = token_grid(terminal.backend().buffer(), &theme);
        let open = state_of(&mut harness).modal.take().unwrap();
        (grid, *open)
    }

    fn settings(flow: SettingsFlow) -> OpenModal {
        OpenModal {
            kind: Modal::Settings,
            body: Body::Flow(Box::new(flow)),
            on_yes: None,
            row: None,
        }
    }

    /// Snapshots `open` as `name` at each size, the tokens at 120x36.
    fn snapshots(name: &str, mut open: OpenModal) -> OpenModal {
        for (width, height) in SIZES {
            let (screen, back) = drawn_over_me(open, width, height);
            insta::assert_snapshot!(format!("{name}_{width}x{height}"), screen);
            open = back;
        }
        let (grid, open) = token_screen(open);
        insta::assert_snapshot!(format!("{name}_tokens_{WIDTH}x{HEIGHT}"), grid);
        open
    }

    #[test]
    #[serial]
    fn the_form_snapshots() {
        let _config = Config::new("settings-form-screen", &body());
        let mut flow = opened();
        let state = mem::replace(&mut flow.editor.form.state, FormState::new(Vec::new()));
        flow.editor.form.state = state.focused(RNSD);
        let open = snapshots("settings_form", settings(flow));
        assert_eq!(open.kind, Modal::Settings);
        let (screen, _) = drawn_over_me(open, WIDTH, HEIGHT);
        for shown in [
            Modal::Settings.title(),
            TITLE_NOTE,
            REVIEW,
            CONFIRM_QUESTION,
        ] {
            assert!(screen.contains(shown), "{shown}: {screen}");
        }
    }

    #[test]
    #[serial]
    fn a_lower_field_keeps_the_focus_and_shows_at_every_size() {
        let _config = Config::new("settings-resize", &body());
        let mut flow = opened();
        let state = mem::replace(&mut flow.editor.form.state, FormState::new(Vec::new()));
        flow.editor.form.state = state.focused(COST);
        let asides = [
            flow.questions.display_name,
            flow.questions.person_name,
            flow.questions.mailbox_address,
            USE_ABSOLUTE_PATH,
        ];
        for (width, height) in SIZES {
            let rows = drawn(&flow, width, height);
            assert!(
                rows.iter().any(|row| is_well(row, COST)),
                "{width}x{height}: {rows:#?}"
            );
            for aside in asides {
                let (half, _) = aside.split_at(aside.len() / 2);
                let cut = rows
                    .iter()
                    .any(|row| row.contains(half) && !row.contains(aside));
                assert!(!cut, "{width}x{height}: {aside} cut in {rows:#?}");
            }
        }
        flow.on_key(text_key('7'));
        assert_eq!(flow.editor.form.state.text(COST), "07");
    }

    /// The flow once yes to `edit`'s change has been saved on `ctx`.
    async fn saved(ctx: &mut RequestContext, edit: impl FnOnce(&mut SettingsFlow)) -> SettingsFlow {
        let mut flow = opened();
        edit(&mut flow);
        submitted(&mut flow);
        let output = yes(&mut flow)(ctx).await.unwrap();
        assert!(matches!(flow.on_result(&done(&output)), FlowStep::Stay));
        assert_eq!(flow.pane(), PopupPane::Page);
        flow
    }

    fn report(flow: &SettingsFlow) -> &SaveReport {
        match &flow.stage {
            Stage::Saved(report) => report,
            _ => panic!("the save shows nothing"),
        }
    }

    #[tokio::test]
    #[serial]
    async fn a_live_change_shows_the_table_and_enter_closes() {
        let _config = Config::new("settings-saved-live", &body());
        let flow = saved(&mut context(), |flow| {
            let manual = brief_option(flow, MeshBrief::Manual);
            choose(flow, BRIEF, manual);
        })
        .await;
        let saved = report(&flow);
        assert_eq!(saved.text, WROTE);
        assert!(saved.warnings.is_empty());
        let change = SettingChange {
            key: "mesh.brief",
            before: Some("auto".to_string()),
            after: Some("manual".to_string()),
        };
        assert_eq!(saved.changes, [change]);

        let open = snapshots("settings_saved_live", settings(flow));
        let (screen, open) = drawn_over_me(open, WIDTH, HEIGHT);
        for shown in [SAVED_TITLE, WROTE, "mesh.brief", "Enter done"] {
            assert!(screen.contains(shown), "{shown}: {screen}");
        }
        let Body::Flow(mut flow) = open.body else {
            panic!("not the flow");
        };
        assert!(matches!(flow.on_key(PopupKey::Act('j')), FlowStep::Stay));
        for key in hint_keys(DONE_HINTS) {
            match key {
                "Enter" => {
                    let step = flow.on_key(PopupKey::Enter);
                    assert!(matches!(step, FlowStep::Close(PopupOutcome::None)));
                }
                key => panic!("no test presses {key}"),
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn a_limit_saved_while_joined_offers_the_rejoin_and_j_runs_it() {
        let _config = Config::new("settings-saved-rejoin", &body());
        let mut ctx = context();
        let started = super::super::super::view::started_runtime("settings-dialog-rejoin").await;
        ctx.app.mesh.install(started.runtime.clone()).unwrap();
        let flow = saved(&mut ctx, |flow| fill(flow, MESSAGES, "30")).await;
        let saved = report(&flow);
        assert_eq!(saved.warnings, [APPLY_WITH_OFF_ON]);
        let change = SettingChange {
            key: "mesh.peer_max_messages_per_hour",
            before: Some("60".to_string()),
            after: Some("30".to_string()),
        };
        assert_eq!(saved.changes, [change]);

        let open = snapshots("settings_saved_rejoin", settings(flow));
        let (screen, open) = drawn_over_me(open, WIDTH, HEIGHT);
        for shown in [SAVED_TITLE, WROTE, "j rejoin now", "Esc later"] {
            assert!(screen.contains(shown), "{shown}: {screen}");
        }
        let Body::Flow(mut flow) = open.body else {
            panic!("not the flow");
        };
        assert!(matches!(flow.on_key(PopupKey::Enter), FlowStep::Stay));
        for key in hint_keys(REJOIN_HINTS) {
            match key {
                "j" => {
                    let step = flow.on_key(PopupKey::Act('j'));
                    assert!(matches!(
                        step,
                        FlowStep::Close(PopupOutcome::Run(PopupJob::Call(_)))
                    ));
                }
                "Esc" => {
                    let step = flow.on_key(PopupKey::Esc);
                    assert!(matches!(step, FlowStep::Close(PopupOutcome::None)));
                }
                key => panic!("no test presses {key}"),
            }
        }

        assert!(ctx.app.mesh.stop().await.unwrap());
        started.relay_handle.abort();
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn many_changes_saved_while_joined_keep_the_header_warning_and_hints() {
        let _config = Config::new("settings-saved-many", &body());
        let mut ctx = context();
        let started = super::super::super::view::started_runtime("settings-saved-many").await;
        ctx.app.mesh.install(started.runtime.clone()).unwrap();
        let flow = saved(&mut ctx, |flow| {
            fill(flow, DISPLAY_NAME, "Ada");
            fill(flow, PERSON_NAME, "Ada Lovelace");
            choose_service(flow, TCP_SERVICE);
            fill(flow, PORT, "37430");
            fill(flow, MESSAGES, "30");
            fill(flow, CONCURRENT, "2");
            fill(flow, TOKENS, "5000");
            fill(flow, COST, "2");
            fill(flow, INBOX_DIR, "/tmp/coyote-inbox");
        })
        .await;
        let saved = report(&flow);
        assert!(saved.changes.len() >= 8, "{:?}", saved.changes);
        assert_eq!(saved.warnings, [APPLY_WITH_OFF_ON]);
        let header = &change_rows(&saved.changes)[0];
        let keys: Vec<&str> = saved.changes.iter().map(|change| change.key).collect();
        let warning = APPLY_WITH_OFF_ON.replace('`', "");

        let mut open = settings(flow);
        for (width, height) in SIZES {
            let (screen, back) = drawn_over_me(open, width, height);
            open = back;
            let rows: Vec<String> = screen.lines().map(str::to_string).collect();
            let words = box_words(&rows)
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            for shown in [
                WROTE,
                header.trim(),
                warning.as_str(),
                "j rejoin now",
                "Esc later",
            ] {
                let shown = shown.split_whitespace().collect::<Vec<_>>().join(" ");
                assert!(words.contains(&shown), "{width}x{height} {shown}: {screen}");
            }
            let hidden = keys.iter().filter(|key| !words.contains(*key)).count();
            let counted = format!("and {hidden} more");
            assert_eq!(
                words.contains(&counted),
                hidden > 0,
                "{width}x{height}: {screen}"
            );
            if (width, height) == (80, 24) {
                assert!(hidden > 0, "{screen}");
            }
        }

        assert!(ctx.app.mesh.stop().await.unwrap());
        started.relay_handle.abort();
    }

    #[test]
    #[serial]
    fn j_reaches_the_saved_dialog_as_a_letter_and_closes_the_area_on_the_rejoin() {
        let _config = Config::new("settings-saved-j", &body());
        let mut flow = opened();
        flow.stage = Stage::Saved(SaveReport {
            text: WROTE.to_string(),
            changes: Vec::new(),
            warnings: vec![APPLY_WITH_OFF_ON.to_string()],
        });
        let mut state: State = loaded(fixtures::view());
        state.show_modal(settings(flow), &CX);
        assert_eq!(state.pane(), PopupPane::Page);
        let outcome = state.on_key(PopupKey::Act('j'), &CX);
        assert!(matches!(outcome, PopupOutcome::Run(PopupJob::Call(_))));
        assert!(state.modal.is_none());
    }
}
