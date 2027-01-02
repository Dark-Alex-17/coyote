//! The work grant dialog: the form `.mesh work grant` stands for, under the
//! question and warning its confirmation asks with, and what holds when the
//! grant was saved but its run limit was not set.

use super::super::actions::ActionSpec;
use super::super::tabs::contacts::who;
use super::super::tree::printable;
use super::super::view::{MeshView, Person, PersonWork, WorkView};
use super::{Body, DialogSpec, FlowBody, FlowStep, Modal, OpenModal, no_answer};
use crate::config::mesh_config::WorkerConfig;
use crate::repl::mesh::{
    BudgetOverrides, Consent, CoreCx, GrantOutcome, ProfileScope, WORK_GRANT_WARNING, WorkGrant,
    check_private_text, grant_command_line, grant_covers_line, grant_flag_value, grant_question,
    grant_replaces_line, limits_text, profiles_text, without_verb_help, work_grant_core,
};
use crate::runs::paths::RunsPaths;
use crate::tui::help::MARGIN;
use crate::tui::keys::PopupPane;
use crate::tui::popups::kit::actions::command_line;
use crate::tui::popups::kit::form::{Field, FormDialog, FormDialogView, FormEvent, FormState, Ink};
use crate::tui::popups::kit::frame::{HintLadder, hint_line, share_width};
use crate::tui::popups::run::{PopupJob, TypedJob, result_banner};
use crate::tui::popups::{PopupKey, PopupOutcome, RunResult};
use crate::tui::theme::Theme;
use crate::utils::create_abort_signal;
use crate::worker::owner::{LiveLimit, person_live_limits};
use crossterm::event::{KeyCode, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Widget};
use std::fmt::Display;
use std::mem;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;
use unicode_width::UnicodeWidthStr;

/// The grant dialog is a flow, which takes its own keys and answers.
pub(super) static SPEC: DialogSpec = DialogSpec {
    actions,
    on_answer: no_answer,
};

const FORM_HINTS: HintLadder = &[
    &[
        "Tab next field",
        "Space choose",
        "Enter grant",
        "c command to composer",
        "Esc cancel",
    ],
    &[
        "Tab next field",
        "Enter grant",
        "c command to composer",
        "Esc cancel",
    ],
    &["Enter grant", "Esc cancel"],
];
/// Label and Note take `c` as a letter, so their keys leave the composer out.
const TEXT_HINTS: HintLadder = &[
    &["Tab next field", "Enter grant", "Esc cancel"],
    &["Enter grant", "Esc cancel"],
];
const PARTIAL_HINTS: HintLadder = &[&["r try the limit again", "Enter done"]];
/// The columns each box takes on a 120-column screen, kept as its share of
/// any other.
const FORM_SHARE: u16 = 100;
const PARTIAL_SHARE: u16 = 90;
/// The borders and a blank inside each side.
const CHROME: u16 = 4;
const LABEL_GAP: u16 = 3;
/// The blanks between the longest row label of the saved box and its values.
const ROW_LABEL_GAP: usize = 6;
const NOTE_INDENT: &str = "  ";
const WARNING_MARK: &str = "! ";

const PROFILES: &str = "Profiles";
const ONLY_THESE: &str = "only these:";
const ALL_PROFILES_FLAG: &str = "--all-profiles";
const PROFILES_FLAG: &str = "--profiles";
const DEFAULT_PROFILE: &str = "default";
const RUNS: &str = "Runs at once";
const QUEUED: &str = "Queued";
const TOKENS: &str = "Tokens a day";
const COST: &str = "Cost a day (USD)";
const TIMEOUT: &str = "Run timeout (s)";
const LABEL: &str = "Label";
const NOTE: &str = "Note";
const CONCURRENCY_FLAG: &str = "--concurrency";
const QUEUED_FLAG: &str = "--max-queued";
const TOKENS_FLAG: &str = "--max-tokens-per-day";
const COST_FLAG: &str = "--max-cost-usd-per-day";
const TIMEOUT_FLAG: &str = "--run-timeout-secs";
const LABEL_FLAG: &str = "--label";
const NOTE_FLAG: &str = "--note";
/// Each limit field and the flag whose parser reads it.
const LIMITS: [(&str, &str); 5] = [
    (RUNS, CONCURRENCY_FLAG),
    (QUEUED, QUEUED_FLAG),
    (TOKENS, TOKENS_FLAG),
    (COST, COST_FLAG),
    (TIMEOUT, TIMEOUT_FLAG),
];
/// Every label a refusal can be shown under.
const FIELD_LABELS: [&str; 8] = [PROFILES, RUNS, QUEUED, TOKENS, COST, TIMEOUT, LABEL, NOTE];
/// What 0 means for Runs at once and for each of the worker's limits.
const ZERO_NO_LIMIT: &str = "0 = no limit";
/// A new run group takes one task at a time until a grant sets a number.
const NEW_GROUP_LIMIT: &str = "1";
/// A profile's own run timeout can stand in for the worker's, so no one
/// number is the default.
const DEFAULT_TIMEOUT: &str = "the default";
const ONLY_YOU: &str = "only you see it";
const NO_LABEL: &str = "none";
const NOTE_PLACEHOLDER: &str = "why you allowed it";
const SAME_AS: &str = "Same as ";
const FIX_FIELDS: &str = "Fix the fields marked above to see what the grant covers.";

const PARTIAL_TITLE: &str = "Work grant saved";
const GRANT_ROW: &str = "Grant";
const RUNS_NOW: &str = "Runs now";
const RUNS_GROUP: &str = "runs group";
const RETRY_NOTE: &str = "r saves the grant again with the same values, which tries the limit again. The runs screen (Alt+R) changes the group limit with +/-.";

fn actions() -> &'static [ActionSpec] {
    &[]
}

/// What the grant job came to: stored whole, or stored with the run limit
/// not set and the group's limit as it stands; `Err` holds the refusal.
type Slot = Arc<Mutex<Option<Result<Sent, String>>>>;

enum Sent {
    Done,
    Partial {
        saved: String,
        cause: String,
        live: LiveLimit,
    },
}

/// A grant that was saved when its run limit could not be set.
struct Partial {
    grant: WorkGrant,
    saved: String,
    cause: String,
    live: LiveLimit,
}

enum Stage {
    Form,
    Saving(WorkGrant),
    Partial { partial: Partial, retrying: bool },
}

/// The grant form, then what a grant whose limit step failed holds, one box
/// that moves on as the grant job returns.
struct GrantFlow {
    identity: String,
    /// How the command line names the person.
    who: String,
    /// The run group their tasks run in.
    group: String,
    form: FormDialog,
    /// Each checkbox's profile, in the order the form lists them.
    profiles: Vec<String>,
    /// What the form opens with over its fields, kept for a refusal to
    /// follow.
    warning: Vec<String>,
    /// The columns of text the form box had when last drawn, which the
    /// command line under it wraps to.
    wrap_at: Arc<AtomicU16>,
    stage: Stage,
    slot: Slot,
}

/// The form for a grant to `person`, on the grant they hold if they hold
/// one, else on the worker's default profile.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "TASK-2008: the person menu's W opens it")
)]
pub(in crate::tui::popups::mesh) fn work_grant_form(
    view: &MeshView,
    person: &Person,
    worker: &WorkerConfig,
) -> OpenModal {
    GrantFlow::new(
        person.id.as_str(),
        &person.name,
        who(view, person),
        &view.work,
        view.work.people.get(&person.id),
        worker,
    )
    .modal()
}

impl GrantFlow {
    fn new(
        identity: &str,
        name: &str,
        who: String,
        work: &WorkView,
        held: Option<&PersonWork>,
        worker: &WorkerConfig,
    ) -> Self {
        let grant = held.and_then(|held| held.facts.grant.as_ref());
        let mut warning = vec![WORK_GRANT_WARNING.to_string()];
        let mut profiles: Vec<(String, bool)> = match &work.profiles {
            Ok(rows) => rows
                .iter()
                .map(|row| (row.name.clone(), row.default))
                .collect(),
            Err(err) => {
                warning.push(printable(err));
                Vec::new()
            }
        };
        if let Some(ProfileScope::Named(names)) = grant.map(|grant| &grant.profiles) {
            for name in names {
                if !profiles.iter().any(|(listed, _)| listed == name) {
                    profiles.push((name.clone(), false));
                }
            }
        }
        let wrap_at = Arc::new(AtomicU16::new(u16::MAX));
        let notes = GrantNotes {
            profiles: profiles.iter().map(|(name, _)| name.clone()).collect(),
            who: who.clone(),
            replaces: grant.map(|_| grant_replaces_line(&printable(name)).replace('`', "")),
            wrap_at: Arc::clone(&wrap_at),
        };
        let live = grant.and(held).map(|held| held.live);
        let state = FormState::new(fields(&profiles, grant, live, worker))
            .well_label_gap(LABEL_GAP)
            .compact()
            .submit_on_enter()
            .pin_warning()
            .last_field_shows_notes()
            .wrap_asides()
            .wrap_errors();
        let mut form = FormDialog::new(grant_question(&printable(name)), "", state, FORM_HINTS)
            .width_share(FORM_SHARE)
            .above_centre()
            .live_notes(move |state| notes.fields(state));
        form.set_warning(warning.clone());
        let mut flow = Self {
            identity: identity.to_string(),
            who,
            group: held.map(|held| held.group.clone()).unwrap_or_default(),
            form,
            profiles: profiles.into_iter().map(|(name, _)| name).collect(),
            warning,
            wrap_at,
            stage: Stage::Form,
            slot: Slot::default(),
        };
        flow.changed();
        flow
    }

    fn modal(self) -> OpenModal {
        OpenModal {
            kind: Modal::WorkGrant,
            body: Body::Flow(Box::new(self)),
            on_yes: None,
            row: None,
        }
    }

    fn form_key(&mut self, key: PopupKey) -> FlowStep {
        if pressed(key, 'c') && self.form.state.keys() != Some(TEXT_HINTS) {
            return read_grant(&self.form.state, &self.profiles).map_or(FlowStep::Stay, |grant| {
                let line = command_line(&grant_command_line(&self.who, &grant));
                FlowStep::Run(PopupOutcome::ToComposer(line))
            });
        }
        match self.form.state.on_key(key) {
            FormEvent::Submit => self.submit(),
            FormEvent::Taken => {
                self.changed();
                FlowStep::Stay
            }
            FormEvent::Unused if key == PopupKey::Esc => FlowStep::Close(PopupOutcome::None),
            FormEvent::Picked | FormEvent::Unused => FlowStep::Stay,
        }
    }

    fn partial_key(&mut self, key: PopupKey) -> FlowStep {
        let Stage::Partial { partial, retrying } = &mut self.stage else {
            return FlowStep::Stay;
        };
        match key {
            _ if *retrying => FlowStep::Stay,
            PopupKey::Act('r') => {
                *retrying = true;
                let job = grant_job(
                    self.identity.clone(),
                    partial.grant.clone(),
                    Arc::clone(&self.slot),
                );
                FlowStep::Run(PopupOutcome::Run(PopupJob::Call(job)))
            }
            PopupKey::Enter | PopupKey::Esc => FlowStep::Close(PopupOutcome::None),
            _ => FlowStep::Stay,
        }
    }

    /// Shows each field's refusal under it, or clears it once the field
    /// reads.
    fn changed(&mut self) {
        let refusals = read_grant(&self.form.state, &self.profiles)
            .err()
            .unwrap_or_default();
        for label in FIELD_LABELS {
            let refusal = refusals
                .iter()
                .find(|(refused, _)| *refused == label)
                .map(|(_, why)| printable(why));
            self.form.state.set_error(label, refusal);
        }
    }

    /// Enter is the yes: the form shows the question, the warning and the
    /// whole grant, so a grant that reads is stored as it stands.
    fn submit(&mut self) -> FlowStep {
        self.changed();
        let Ok(grant) = read_grant(&self.form.state, &self.profiles) else {
            return FlowStep::Stay;
        };
        self.form.set_warning(self.warning.clone());
        let job = grant_job(self.identity.clone(), grant.clone(), Arc::clone(&self.slot));
        self.stage = Stage::Saving(grant);
        FlowStep::Run(PopupOutcome::Run(PopupJob::Call(job)))
    }

    /// Back on the form with `why` under its warning.
    fn refused(&mut self, why: Vec<String>) {
        let mut warning = self.warning.clone();
        warning.extend(why);
        self.form.set_warning(warning);
        self.stage = Stage::Form;
    }
}

impl FlowBody for GrantFlow {
    fn on_key(&mut self, key: PopupKey) -> FlowStep {
        match self.stage {
            Stage::Form => self.form_key(key),
            Stage::Saving(_) => FlowStep::Stay,
            Stage::Partial { .. } => self.partial_key(key),
        }
    }

    /// A stored grant closes the box, so the status line says what the
    /// command says; a grant stored without its limit moves on to say what
    /// holds, and a refusal returns to the form.
    fn on_result(&mut self, result: &RunResult) -> FlowStep {
        let grant = match mem::replace(&mut self.stage, Stage::Form) {
            Stage::Saving(grant)
            | Stage::Partial {
                partial: Partial { grant, .. },
                retrying: true,
            } => grant,
            stage => {
                self.stage = stage;
                return FlowStep::Stay;
            }
        };
        let sent = self
            .slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        match sent {
            Some(Ok(Sent::Done)) => FlowStep::Close(PopupOutcome::None),
            Some(Ok(Sent::Partial { saved, cause, live })) => {
                let partial = Partial {
                    grant,
                    saved,
                    cause,
                    live,
                };
                self.stage = Stage::Partial {
                    partial,
                    retrying: false,
                };
                FlowStep::Stay
            }
            Some(Err(refusal)) => {
                self.refused(vec![printable(&refusal)]);
                FlowStep::Stay
            }
            None => {
                let shown = result_banner(result).map(|banner| banner.paragraphs);
                self.refused(shown.unwrap_or_default());
                FlowStep::Stay
            }
        }
    }

    fn render(&self, area: Rect, buf: &mut Buffer, theme: &Theme) {
        match &self.stage {
            Stage::Form | Stage::Saving(_) => {
                self.wrap_at.store(form_text_width(area), Ordering::Relaxed);
                FormDialogView {
                    dialog: &self.form,
                    theme,
                }
                .render(area, buf);
            }
            Stage::Partial { partial, .. } => {
                render_partial(partial, &self.group, area, buf, theme)
            }
        }
    }

    fn pane(&self) -> PopupPane {
        match self.stage {
            Stage::Form => PopupPane::Form,
            Stage::Saving(_) => PopupPane::Dialog,
            Stage::Partial { .. } => PopupPane::Page,
        }
    }
}

/// The form's fields on `grant`, or on the worker's default profile for a
/// new one, with the limits the worker applies while one is blank; `live`
/// is the holder's run group limit as it stands.
fn fields(
    profiles: &[(String, bool)],
    grant: Option<&WorkGrant>,
    live: Option<LiveLimit>,
    worker: &WorkerConfig,
) -> Vec<Field> {
    let all = profiles_text(&ProfileScope::All);
    let named = grant.map(|grant| &grant.profiles);
    let radio = if profiles.is_empty() {
        Field::select(PROFILES, &[all.as_str()], 0).option_asides(&[ALL_PROFILES_FLAG])
    } else {
        let chosen = usize::from(named != Some(&ProfileScope::All));
        Field::select(PROFILES, &[all.as_str(), ONLY_THESE], chosen)
            .option_asides(&[ALL_PROFILES_FLAG, PROFILES_FLAG])
    };
    let mut fields = vec![Field::note(PROFILES), radio.radio()];
    fields.extend(profiles.iter().map(|(name, default)| {
        let checked = match named {
            Some(ProfileScope::Named(names)) => names.contains(name),
            Some(ProfileScope::All) => false,
            None => *default,
        };
        let check = Field::check(&check_label(name), checked);
        if *default {
            check.aside(DEFAULT_PROFILE)
        } else {
            check
        }
    }));
    let overrides = grant
        .map(|grant| grant.overrides.clone())
        .unwrap_or_default();
    let runs = Field::text(RUNS, &text_of(overrides.concurrency));
    fields.push(match live {
        Some(live) => runs.aside(&format!(
            "now {} (runs screen) · {ZERO_NO_LIMIT}",
            live.text()
        )),
        None => runs
            .placeholder(NEW_GROUP_LIMIT)
            .aside(&format!("{CONCURRENCY_FLAG} · {ZERO_NO_LIMIT}")),
    });
    let cost = overrides.max_cost_usd_per_day.map(|cost| cost.dollars());
    fields.extend([
        Field::text(QUEUED, &text_of(overrides.max_queued))
            .placeholder(&workers(worker.max_queued_per_identity))
            .aside(QUEUED_FLAG),
        Field::text(TOKENS, &text_of(overrides.max_tokens_per_day))
            .placeholder(&workers(worker.max_tokens_per_day))
            .aside(TOKENS_FLAG),
        Field::text(COST, &text_of(cost))
            .placeholder(&workers(worker.max_cost_usd_per_day))
            .aside(COST_FLAG),
        Field::text(TIMEOUT, &text_of(overrides.run_timeout_secs))
            .placeholder(DEFAULT_TIMEOUT)
            .aside(TIMEOUT_FLAG),
    ]);
    let private = |text: &Option<String>| text.as_deref().map(printable).unwrap_or_default();
    let label = grant.map(|grant| private(&grant.label)).unwrap_or_default();
    let note = grant.map(|grant| private(&grant.note)).unwrap_or_default();
    fields.extend([
        Field::text(LABEL, &label)
            .placeholder(NO_LABEL)
            .aside(ONLY_YOU)
            .keys(TEXT_HINTS),
        Field::text(NOTE, &note)
            .placeholder(NOTE_PLACEHOLDER)
            .aside(ONLY_YOU)
            .keys(TEXT_HINTS),
    ]);
    fields
}

fn text_of<T: Display>(value: Option<T>) -> String {
    value.map(|value| value.to_string()).unwrap_or_default()
}

/// A worker limit as a blank field stands for it.
fn workers<T: Display + Default + PartialEq>(limit: T) -> String {
    if limit == T::default() {
        format!("the worker's ({ZERO_NO_LIMIT})")
    } else {
        format!("the worker's ({limit})")
    }
}

/// The form finds a field by its label, the first input so labelled, so a
/// profile named as a field is labelled with a trailing blank, which draws
/// as nothing, to keep that field's text and refusals its own.
fn check_label(name: &str) -> String {
    let shown = printable(name);
    if FIELD_LABELS.contains(&shown.as_str()) {
        format!("{shown} ")
    } else {
        shown
    }
}

type Refusals = Vec<(&'static str, String)>;

/// The grant the form holds, each value read as `.mesh work grant` reads
/// its flag, or each field's refusal in the command's words. A blank limit
/// is left to the worker and a blank label or note is none.
fn read_grant(state: &FormState, profiles: &[String]) -> Result<WorkGrant, Refusals> {
    let mut refusals = Vec::new();
    let scope = if state.text(PROFILES) == ONLY_THESE {
        let named: Vec<String> = profiles
            .iter()
            .zip(state.checks())
            .filter(|(_, checked)| *checked)
            .map(|(name, _)| name.clone())
            .collect();
        if named.is_empty()
            && let Err(err) = grant_flag_value(PROFILES_FLAG, "")
        {
            refusals.push((PROFILES, without_verb_help(&err)));
        }
        ProfileScope::Named(named)
    } else {
        ProfileScope::All
    };
    let mut overrides = BudgetOverrides::default();
    for (label, flag) in LIMITS {
        let text = state.text(label);
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        match grant_flag_value(flag, text) {
            Ok(read) => overrides = merged(overrides, read),
            Err(err) => refusals.push((label, without_verb_help(&err))),
        }
    }
    let mut private = |label: &'static str, flag: &str| {
        let text = state.text(label).trim().to_string();
        if text.is_empty() {
            return None;
        }
        match check_private_text(flag, Some(&text)) {
            Ok(()) => Some(text),
            Err(err) => {
                refusals.push((label, without_verb_help(&err)));
                None
            }
        }
    };
    let label = private(LABEL, LABEL_FLAG);
    let note = private(NOTE, NOTE_FLAG);
    if refusals.is_empty() {
        Ok(WorkGrant::new(
            scope,
            overrides,
            label,
            note,
            SystemTime::now(),
        ))
    } else {
        Err(refusals)
    }
}

fn merged(held: BudgetOverrides, read: BudgetOverrides) -> BudgetOverrides {
    BudgetOverrides {
        concurrency: read.concurrency.or(held.concurrency),
        max_queued: read.max_queued.or(held.max_queued),
        max_tokens_per_day: read.max_tokens_per_day.or(held.max_tokens_per_day),
        max_cost_usd_per_day: read.max_cost_usd_per_day.or(held.max_cost_usd_per_day),
        run_timeout_secs: read.run_timeout_secs.or(held.run_timeout_secs),
    }
}

/// What the form shows under its rule, made from what it holds each time
/// it is drawn: what the grant covers, what it replaces for a holder, and
/// the command line it stands for.
struct GrantNotes {
    profiles: Vec<String>,
    who: String,
    replaces: Option<String>,
    wrap_at: Arc<AtomicU16>,
}

impl GrantNotes {
    fn fields(&self, state: &FormState) -> Vec<Field> {
        let mut notes = vec![Field::rule()];
        let grant = read_grant(state, &self.profiles);
        match &grant {
            Ok(grant) => {
                let covers = printable(&grant_covers_line(grant));
                notes.push(Field::inked_note(&[(Ink::Text, &covers)]));
            }
            Err(_) => notes.push(Field::note(FIX_FIELDS)),
        }
        if let Some(replaces) = &self.replaces {
            notes.push(Field::inked_note(&[(Ink::Text, replaces)]));
        }
        if let Ok(grant) = &grant {
            let line = printable(&command_line(&grant_command_line(&self.who, grant)));
            let width = usize::from(self.wrap_at.load(Ordering::Relaxed));
            notes.extend(same_as_notes(&line, width));
        }
        notes
    }
}

/// The command line after its lead, broken only at spaces so no flag is
/// split, each further row set in under the first's line.
fn same_as_notes(line: &str, width: usize) -> Vec<Field> {
    let indent = SAME_AS.width();
    let options = textwrap::Options::new(width.saturating_sub(indent).max(1))
        .word_separator(textwrap::WordSeparator::AsciiSpace)
        .word_splitter(textwrap::WordSplitter::NoHyphenation);
    textwrap::wrap(line, &options)
        .iter()
        .enumerate()
        .map(|(at, row)| {
            if at == 0 {
                Field::inked_note(&[(Ink::Faded, SAME_AS), (Ink::Accent, row)])
            } else {
                Field::inked_note(&[(Ink::Accent, row)]).indent(u16::try_from(indent).unwrap_or(0))
            }
        })
        .collect()
}

/// The columns of text the form box takes over `area`, as the box works
/// them out.
fn form_text_width(area: Rect) -> u16 {
    let room = area.inner(MARGIN);
    share_width(FORM_SHARE, area.width)
        .min(room.width.saturating_sub(2))
        .saturating_sub(CHROME)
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

/// Stores `grant` with the yes the form gave and hands what came of it to
/// the flow. A stored grant's text is the job's output, for the status
/// line; a grant stored without its limit reads the group's limit afresh
/// and outputs nothing, as does a refusal.
fn grant_job(identity: String, grant: WorkGrant, slot: Slot) -> TypedJob {
    Box::new(move |ctx| {
        Box::pin(async move {
            let abort = create_abort_signal();
            let granted = {
                let cx = CoreCx {
                    app: &ctx.app,
                    abort: &abort,
                    prompter: ctx.prompter.as_ref(),
                };
                work_grant_core(&cx, &identity, grant, Consent::Yes).await
            };
            let prefix = ctx.command_prefix();
            let (sent, output) = match granted {
                Ok(GrantOutcome::Done(outcome)) => (Ok(Sent::Done), outcome.text.render(prefix)),
                Ok(GrantOutcome::SavedLimitFailed { saved, cause }) => {
                    let live = person_live_limits(&RunsPaths::resolve(), &[&identity])
                        .await
                        .pop()
                        .unwrap_or(LiveLimit::Unknown);
                    let sent = Sent::Partial {
                        saved: saved.text.render(prefix),
                        cause,
                        live,
                    };
                    (Ok(sent), String::new())
                }
                Err(err) => (Err(err.to_string()), String::new()),
            };
            *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(sent);
            Ok(output)
        })
    })
}

/// The saved grant and the group's limit as they stand, under the error's
/// words, in a box framed in the warning colour a row above centre.
fn render_partial(partial: &Partial, group: &str, upper: Rect, buf: &mut Buffer, theme: &Theme) {
    let room = upper.inner(MARGIN).intersection(*buf.area());
    let width = share_width(PARTIAL_SHARE, upper.width).min(room.width.saturating_sub(2));
    if width <= CHROME || room.height < 3 {
        return;
    }
    let lines = partial_lines(partial, group, usize::from(width - CHROME), theme);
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
    Block::bordered()
        .border_style(theme.thread_running)
        .title(Span::styled(format!(" {PARTIAL_TITLE} "), theme.title))
        .title_bottom(hint_line(PARTIAL_HINTS, width, theme))
        .render(area, buf);
    let x = area.x + 2;
    for (y, line) in (area.y + 1..area.bottom() - 1).zip(&lines) {
        buf.set_line(x, y, line, width - CHROME);
    }
}

fn partial_lines(
    partial: &Partial,
    group: &str,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let said = printable(&format!("{}: {}", partial.saved, partial.cause));
    let mut lines = warning_lines(&said, width, theme);
    lines.push(Line::default());
    let column = GRANT_ROW.width().max(RUNS_NOW.width()) + ROW_LABEL_GAP;
    let held = printable(&format!(
        "{} · {}",
        profiles_text(&partial.grant.profiles),
        limits_text(&partial.grant.overrides)
    ));
    lines.extend(labelled(
        GRANT_ROW,
        &held,
        column,
        width,
        theme.thread_completed,
        theme,
    ));
    let runs = runs_now(partial.live, group);
    lines.extend(labelled(
        RUNS_NOW,
        &runs,
        column,
        width,
        theme.thread_running,
        theme,
    ));
    lines.push(Line::default());
    let room = width.saturating_sub(NOTE_INDENT.width()).max(1);
    lines.extend(
        textwrap::wrap(RETRY_NOTE, room)
            .into_iter()
            .map(|row| Line::styled(format!("{NOTE_INDENT}{row}"), theme.faded)),
    );
    lines
}

/// `text` wrapped in the warning colour, each row after the warning mark.
fn warning_lines(text: &str, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let room = width.saturating_sub(WARNING_MARK.width()).max(1);
    textwrap::wrap(text, room)
        .into_iter()
        .map(|row| {
            Line::from(vec![
                Span::styled(WARNING_MARK, theme.thread_running),
                Span::styled(row.into_owned(), theme.thread_running),
            ])
        })
        .collect()
}

/// `label` faded in a column `column` wide, then `value` in `style` wrapped
/// to the room after it, its further rows under its first.
fn labelled(
    label: &str,
    value: &str,
    column: usize,
    width: usize,
    style: Style,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let room = width.saturating_sub(column).max(1);
    textwrap::wrap(value, room)
        .into_iter()
        .enumerate()
        .map(|(at, row)| {
            let lead = if at == 0 { label } else { "" };
            Line::from(vec![
                Span::styled(format!("{lead:<column$}"), theme.faded),
                Span::styled(row.into_owned(), style),
            ])
        })
        .collect()
}

/// The group's limit in the grant's words where it is a number, then the
/// group it is read from.
fn runs_now(live: LiveLimit, group: &str) -> String {
    let limit = match live {
        LiveLimit::Number(limit) => u32::try_from(limit).map_or_else(
            |_| live.text(),
            |limit| {
                limits_text(&BudgetOverrides {
                    concurrency: Some(limit),
                    ..BudgetOverrides::default()
                })
            },
        ),
        LiveLimit::Unlimited | LiveLimit::Unknown => live.text(),
    };
    if group.is_empty() {
        limit
    } else {
        format!("{limit} · {RUNS_GROUP} {}", printable(group))
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::Tab;
    use super::super::super::fixtures::{self, maki_work_grant, user_id};
    use super::super::super::test_support::{CX, open_on, press, select, state_of};
    use super::super::super::tree::RowKey;
    use super::super::super::view::Standing;
    use super::*;
    use crate::config::{AppState, CommandPrefix, LivePrefix, live_prefix_override};
    use crate::repl::mesh::TRUST_TEXT_MAX_CHARS;
    use crate::tui::popups::kit::detail::BannerKind;
    use crate::tui::tests::Harness;
    use crate::tui::tests::grid::{dark_truecolor_theme, token_grid};
    use crate::worker::owner::LimitNotChanged;
    use crossterm::event::KeyEvent;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use serial_test::serial;

    const WIDTH: u16 = 120;
    const HEIGHT: u16 = 36;
    const SIZES: [(u16, u16); 3] = [(80, 24), (WIDTH, HEIGHT), (160, 48)];
    const CAUSE: &str = "the runs store could not be opened";
    const GRANTED_BEA: &str =
        "Granted Bea work: their sessions may send this machine tasks under review-pr.";

    fn person(view: &MeshView, name: &str) -> Person {
        view.people
            .iter()
            .find(|person| person.id == user_id(name))
            .cloned()
            .unwrap_or_else(|| panic!("no {name} in the view"))
    }

    /// "Bea" reads as a hex id prefix, so the command line names her by id.
    fn bea_on_the_command_line() -> &'static str {
        "c41d77a0e9b3f21c6d08a5b7e4c19d32"
    }

    /// The flow `work_grant_form` opens for `name`, kept open to be set up.
    fn flow(view: &MeshView, name: &str) -> GrantFlow {
        let person = person(view, name);
        GrantFlow::new(
            person.id.as_str(),
            &person.name,
            who(view, &person),
            &view.work,
            view.work.people.get(&person.id),
            &WorkerConfig::default(),
        )
    }

    fn typed(flow: &mut GrantFlow, text: &str) {
        for c in text.chars() {
            let key = PopupKey::Text(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
            assert!(matches!(flow.on_key(key), FlowStep::Stay));
        }
    }

    /// `flow` on `label`, with `text` typed into it.
    fn typed_into(mut flow: GrantFlow, label: &str, text: &str) -> GrantFlow {
        flow.form.state.focus_input(label);
        typed(&mut flow, text);
        flow
    }

    /// Bea's form with a label typed, the focus back on the profiles.
    fn bea_form(view: &MeshView) -> GrantFlow {
        let mut flow = typed_into(flow(view, "Bea"), LABEL, "Bea's reviews");
        flow.form.state.focus_input(PROFILES);
        flow
    }

    /// Maki's form on the grant Maki holds, the focus on Runs at once.
    fn maki_form(view: &MeshView) -> GrantFlow {
        let mut flow = flow(view, "Maki");
        flow.form.state.focus_input(RUNS);
        flow
    }

    /// Maki's grant saved with the run limit not set, as the job hands it on.
    fn maki_partial(view: &MeshView, live: LiveLimit) -> GrantFlow {
        let mut flow = flow(view, "Maki");
        flow.stage = Stage::Partial {
            partial: Partial {
                grant: maki_work_grant(),
                saved: LimitNotChanged.to_string(),
                cause: CAUSE.to_string(),
                live,
            },
            retrying: false,
        };
        flow
    }

    /// Contacts on `view` with the strangers folded and `name` highlighted,
    /// the area holding an app so the form follows its keys.
    fn on_contacts(width: u16, height: u16, view: &MeshView, name: &str) -> Harness {
        let mut harness = open_on(width, height, view.clone());
        press(&mut harness, KeyCode::Tab);
        press(&mut harness, KeyCode::Tab);
        harness.draw();
        let state = state_of(&mut harness);
        assert_eq!(state.tab, Tab::Contacts);
        state.folds.insert(RowKey::Group(Standing::Known));
        state.folds.insert(RowKey::Group(Standing::Untrusted));
        let row = RowKey::User {
            standing: Standing::Trusted,
            id: user_id(name),
        };
        select(state, &row);
        state.view.as_mut().unwrap().app = Some(Arc::new(AppState::test_default()));
        harness.draw();
        harness
    }

    fn opened(width: u16, height: u16, view: &MeshView, name: &str, flow: GrantFlow) -> Harness {
        let mut harness = on_contacts(width, height, view, name);
        state_of(&mut harness).show_modal(flow.modal(), &CX);
        harness.draw();
        harness
    }

    /// The whole terminal as a grid of colour tokens, drawn in the theme
    /// whose tokens are all told apart.
    fn token_screen(harness: &mut Harness) -> String {
        let theme = dark_truecolor_theme();
        harness.app.set_no_color(false);
        harness.app.set_theme(dark_truecolor_theme());
        let mut terminal = Terminal::new(TestBackend::new(WIDTH, HEIGHT)).unwrap();
        terminal.draw(|frame| harness.app.render(frame)).unwrap();
        token_grid(terminal.backend().buffer(), &theme)
    }

    /// The text inside the box whose top border starts with `title`, row by
    /// row, between its side borders.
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

    /// The words of the box titled `title` without the warning marks that
    /// lead its rows, so text wrapped over several rows reads whole.
    fn joined(screen: &str, title: &str) -> String {
        box_rows(screen, title)
            .iter()
            .map(|row| row.trim())
            .map(|row| row.strip_prefix(WARNING_MARK).unwrap_or(row))
            .flat_map(str::split_whitespace)
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn enter(harness: &mut Harness) -> PopupOutcome {
        state_of(harness).on_key(PopupKey::Enter, &CX)
    }

    fn ran_job(outcome: &PopupOutcome) -> bool {
        matches!(outcome, PopupOutcome::Run(PopupJob::Call(_)))
    }

    fn named(names: &[&str]) -> ProfileScope {
        ProfileScope::Named(names.iter().map(|name| name.to_string()).collect())
    }

    fn grant_of(profiles: ProfileScope, overrides: BudgetOverrides) -> WorkGrant {
        WorkGrant::new(profiles, overrides, None, None, SystemTime::now())
    }

    fn result(output: &str) -> RunResult {
        RunResult {
            output: output.to_string(),
            error: None,
            cancelled: false,
        }
    }

    /// Snapshots `flow` over Contacts with `name` highlighted at each size,
    /// and its colour tokens at 120x36.
    fn snapshots(snapshot: &str, view: &MeshView, name: &str, flow: impl Fn() -> GrantFlow) {
        for (width, height) in SIZES {
            let mut harness = opened(width, height, view, name, flow());
            insta::assert_snapshot!(format!("{snapshot}_{width}x{height}"), harness.draw());
            if (width, height) == (WIDTH, HEIGHT) {
                insta::assert_snapshot!(
                    format!("{snapshot}_tokens_{width}x{height}"),
                    token_screen(&mut harness)
                );
            }
        }
    }

    #[test]
    fn the_new_grant_form_snapshots() {
        let view = fixtures::work_view();
        snapshots("work_grant_new", &view, "Bea", || bea_form(&view));
    }

    #[test]
    fn the_regrant_form_snapshots() {
        let view = fixtures::work_view();
        snapshots("work_grant_holder", &view, "Maki", || maki_form(&view));
    }

    #[test]
    fn the_saved_grant_snapshots() {
        let view = fixtures::work_view();
        snapshots("work_grant_partial", &view, "Maki", || {
            maki_partial(&view, LiveLimit::Number(3))
        });
    }

    #[test]
    fn the_form_keeps_its_question_warning_fields_and_keys_at_every_size() {
        let view = fixtures::work_view();
        let warning_start: String = WORK_GRANT_WARNING
            .split_whitespace()
            .take(3)
            .collect::<Vec<_>>()
            .join(" ");
        for (width, height) in SIZES {
            for (name, form) in [("Bea", bea_form(&view)), ("Maki", maki_form(&view))] {
                let mut harness = opened(width, height, &view, name, form);
                let screen = harness.draw();
                let title = grant_question(name);
                let text = joined(&screen, &title);
                let focused = if name == "Bea" { ONLY_THESE } else { RUNS };
                for essential in [warning_start.as_str(), focused] {
                    assert!(
                        text.contains(essential),
                        "{essential} for {name} at {width}x{height}: {screen}"
                    );
                }
                for key in ["Enter grant", "Esc cancel"] {
                    assert!(screen.contains(key), "{key} at {width}x{height}: {screen}");
                }
                let mut on_note = flow(&view, name);
                on_note.form.state.focus_input(NOTE);
                let screen = opened(width, height, &view, name, on_note).draw();
                let text = joined(&screen, &title);
                for essential in ["The grant covers", SAME_AS.trim()] {
                    assert!(
                        text.contains(essential),
                        "{essential} on {NOTE} for {name} at {width}x{height}: {screen}"
                    );
                }
            }
        }
    }

    #[test]
    fn the_saved_grant_keeps_its_words_rows_and_keys_at_every_size() {
        let view = fixtures::work_view();
        for (width, height) in SIZES {
            let flow = maki_partial(&view, LiveLimit::Number(3));
            let mut harness = opened(width, height, &view, "Maki", flow);
            let screen = harness.draw();
            let text = joined(&screen, PARTIAL_TITLE);
            let held = format!(
                "{} · {}",
                profiles_text(&maki_work_grant().profiles),
                limits_text(&maki_work_grant().overrides)
            );
            for essential in [
                format!("{LimitNotChanged}:"),
                CAUSE.to_string(),
                GRANT_ROW.to_string(),
                RUNS_NOW.to_string(),
                held,
                "3 at once · runs group work-3f9a1c2e".to_string(),
            ] {
                assert!(
                    text.contains(&essential),
                    "{essential} at {width}x{height}: {screen}"
                );
            }
            let first = &box_rows(&screen, PARTIAL_TITLE)[0];
            assert!(first.trim().starts_with(WARNING_MARK), "{first}");
            for key in ["r try the limit again", "Enter done"] {
                assert!(screen.contains(key), "{key} at {width}x{height}: {screen}");
            }
        }
    }

    #[test]
    fn the_holders_runs_at_once_shows_the_live_limit_beside_the_granted_number() {
        for (live, now) in [
            (LiveLimit::Number(3), "now 3 (runs screen)"),
            (LiveLimit::Unlimited, "now unlimited (runs screen)"),
            (LiveLimit::Unknown, "now unknown (runs screen)"),
        ] {
            let mut view = fixtures::work_view();
            view.work.people.get_mut(&user_id("Maki")).unwrap().live = live;
            let mut harness = opened(WIDTH, HEIGHT, &view, "Maki", maki_form(&view));
            let screen = harness.draw();
            let runs = box_rows(&screen, &grant_question("Maki"))
                .into_iter()
                .find(|row| row.contains(RUNS))
                .unwrap_or_else(|| panic!("no {RUNS} row in {screen}"));
            let words: Vec<&str> = runs.split_whitespace().collect();
            assert!(words[3].starts_with('2'), "{runs}");
            assert!(runs.contains(now), "{now} in {runs}");
            assert!(runs.contains(ZERO_NO_LIMIT), "{runs}");
        }
    }

    #[test]
    fn the_holders_form_opens_on_the_grant_they_hold_and_says_it_replaces_it() {
        let view = fixtures::work_view();
        let flow = maki_form(&view);
        assert_eq!(
            read_grant(&flow.form.state, &flow.profiles)
                .unwrap()
                .overrides,
            maki_work_grant().overrides
        );
        let mut harness = opened(WIDTH, HEIGHT, &view, "Maki", flow);
        let text = joined(&harness.draw(), &grant_question("Maki"));
        for shown in [
            grant_covers_line(&maki_work_grant()),
            grant_replaces_line("Maki").replace('`', ""),
        ] {
            assert!(text.contains(&shown), "{shown} in {text}");
        }
    }

    #[test]
    fn a_new_grant_opens_on_the_default_profile_with_the_workers_limits() {
        let view = fixtures::work_view();
        let mut harness = opened(WIDTH, HEIGHT, &view, "Bea", flow(&view, "Bea"));
        let text = joined(&harness.draw(), &grant_question("Bea"));
        let worker = WorkerConfig::default();
        for shown in [
            grant_covers_line(&grant_of(named(&["review-pr"]), BudgetOverrides::default())),
            format!("the worker's ({})", worker.max_queued_per_identity),
            format!("the worker's ({})", worker.max_tokens_per_day),
            format!("the worker's ({ZERO_NO_LIMIT})"),
            DEFAULT_TIMEOUT.to_string(),
            format!("{CONCURRENCY_FLAG} · {ZERO_NO_LIMIT}"),
            ONLY_YOU.to_string(),
        ] {
            assert!(text.contains(&shown), "{shown} in {text}");
        }
        assert!(!text.contains("It replaces"), "{text}");
    }

    #[test]
    fn the_covers_and_command_lines_follow_each_key() {
        let view = fixtures::work_view();
        let mut flow = flow(&view, "Bea");
        flow.form.state.focus_input(RUNS);
        let mut harness = opened(WIDTH, HEIGHT, &view, "Bea", flow);
        press(&mut harness, KeyCode::Char('5'));
        let text = joined(&harness.draw(), &grant_question("Bea"));
        let grant = grant_of(
            named(&["review-pr"]),
            BudgetOverrides {
                concurrency: Some(5),
                ..BudgetOverrides::default()
            },
        );
        let line = command_line(&grant_command_line(bea_on_the_command_line(), &grant));
        for shown in [grant_covers_line(&grant), format!("{SAME_AS}{line}")] {
            assert!(text.contains(&shown), "{shown} in {text}");
        }
    }

    #[test]
    fn a_label_or_note_the_trust_list_refuses_is_refused_in_its_field() {
        let view = fixtures::work_view();
        let long = "x".repeat(TRUST_TEXT_MAX_CHARS + 1);
        for (label, flag, text) in [
            (LABEL, LABEL_FLAG, long.as_str()),
            (NOTE, NOTE_FLAG, "a\u{200b}b"),
        ] {
            let flow = typed_into(flow(&view, "Bea"), label, text);
            let refusal = without_verb_help(&check_private_text(flag, Some(text)).unwrap_err());
            let mut harness = opened(WIDTH, HEIGHT, &view, "Bea", flow);
            let shown = joined(&harness.draw(), &grant_question("Bea"));
            assert!(shown.contains(&refusal), "{refusal} in {shown}");
            assert!(shown.contains(FIX_FIELDS), "{shown}");
            assert!(!shown.contains(SAME_AS.trim()), "{shown}");
            assert!(matches!(enter(&mut harness), PopupOutcome::None));
            assert!(state_of(&mut harness).modal.is_some());
        }
    }

    #[test]
    fn a_number_the_command_refuses_is_refused_in_its_field() {
        let view = fixtures::work_view();
        let flow = typed_into(flow(&view, "Bea"), QUEUED, "many");
        let refusal = without_verb_help(&grant_flag_value(QUEUED_FLAG, "many").unwrap_err());
        let mut harness = opened(WIDTH, HEIGHT, &view, "Bea", flow);
        let rows = box_rows(&harness.draw(), &grant_question("Bea"));
        let at = rows
            .iter()
            .position(|row| row.contains(QUEUED))
            .unwrap_or_else(|| panic!("no {QUEUED} row in {rows:?}"));
        let under: String = rows[at + 1..]
            .iter()
            .map(|row| row.trim())
            .take_while(|row| !row.starts_with(TOKENS))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            under.contains(&refusal),
            "{refusal} under {QUEUED}: {rows:?}"
        );
        assert!(matches!(enter(&mut harness), PopupOutcome::None));
    }

    #[test]
    fn a_name_with_bidi_and_zero_width_characters_draws_printable() {
        let mut view = fixtures::work_view();
        let name = "Be\u{202e}a\u{200b}";
        let bea = view
            .people
            .iter_mut()
            .find(|person| person.id == user_id("Bea"))
            .unwrap();
        bea.name = name.to_string();
        let mut harness = opened(WIDTH, HEIGHT, &view, "Bea", flow(&view, "Bea"));
        let screen = harness.draw();
        assert!(!screen.contains('\u{202e}'), "{screen}");
        assert!(!screen.contains('\u{200b}'), "{screen}");
        let title = grant_question(&printable(name));
        assert!(screen.contains(&title), "{title} in {screen}");
    }

    #[test]
    fn a_profile_list_that_cannot_be_read_offers_all_profiles_alone() {
        let mut view = fixtures::work_view();
        view.work.profiles = Err("config.yaml could not be read".to_string());
        let mut harness = opened(WIDTH, HEIGHT, &view, "Bea", flow(&view, "Bea"));
        let text = joined(&harness.draw(), &grant_question("Bea"));
        assert!(text.contains("config.yaml could not be read"), "{text}");
        assert!(!text.contains(ONLY_THESE), "{text}");
        let all = grant_of(ProfileScope::All, BudgetOverrides::default());
        assert!(text.contains(&grant_covers_line(&all)), "{text}");
        assert!(ran_job(&enter(&mut harness)));
    }

    #[test]
    fn c_puts_the_grants_command_in_the_composer() {
        let view = fixtures::work_view();
        let mut harness = opened(WIDTH, HEIGHT, &view, "Bea", bea_form(&view));
        press(&mut harness, KeyCode::Char('c'));
        let mut grant = grant_of(named(&["review-pr"]), BudgetOverrides::default());
        grant.label = Some("Bea's reviews".to_string());
        assert_eq!(
            harness.app.composer_text(),
            command_line(&grant_command_line(bea_on_the_command_line(), &grant))
        );
    }

    #[test]
    fn the_opener_shows_the_form_and_esc_closes_it() {
        let view = fixtures::work_view();
        let mut harness = on_contacts(WIDTH, HEIGHT, &view, "Bea");
        let open = work_grant_form(&view, &person(&view, "Bea"), &WorkerConfig::default());
        state_of(&mut harness).show_modal(open, &CX);
        let text = joined(&harness.draw(), &grant_question("Bea"));
        assert!(text.contains(RUNS), "{text}");
        let outcome = state_of(&mut harness).on_key(PopupKey::Esc, &CX);
        assert!(matches!(outcome, PopupOutcome::None));
        assert!(state_of(&mut harness).modal.is_none());
    }

    #[test]
    #[serial]
    fn the_same_as_line_uses_the_prefix_in_use() {
        let live = LivePrefix::default();
        live.store(CommandPrefix::Slash);
        let _prefix = live_prefix_override::install(live);
        let view = fixtures::work_view();
        let mut harness = opened(WIDTH, HEIGHT, &view, "Bea", flow(&view, "Bea"));
        let text = joined(&harness.draw(), &grant_question("Bea"));
        let bea = bea_on_the_command_line();
        let shown = format!("{SAME_AS}/mesh work grant {bea} --profiles review-pr");
        assert!(text.contains(&shown), "{shown} in {text}");
    }

    #[test]
    fn enter_is_the_yes_and_a_stored_grant_closes_with_the_commands_words() {
        let view = fixtures::work_view();
        let flow = bea_form(&view);
        let slot = Arc::clone(&flow.slot);
        let mut harness = opened(WIDTH, HEIGHT, &view, "Bea", flow);
        assert!(ran_job(&enter(&mut harness)));
        *slot.lock().unwrap() = Some(Ok(Sent::Done));
        state_of(&mut harness).on_result(result(GRANTED_BEA));
        let state = state_of(&mut harness);
        assert!(state.modal.is_none());
        let banner = state.banner.clone().expect("no status was shown");
        assert_eq!(banner.kind, BannerKind::Ok);
        assert_eq!(banner.paragraphs, [GRANTED_BEA]);
    }

    #[test]
    fn a_refused_grant_stays_on_the_form_with_the_refusal() {
        let view = fixtures::work_view();
        let flow = bea_form(&view);
        let slot = Arc::clone(&flow.slot);
        let mut harness = opened(WIDTH, HEIGHT, &view, "Bea", flow);
        assert!(ran_job(&enter(&mut harness)));
        *slot.lock().unwrap() = Some(Err("the mesh is off".to_string()));
        state_of(&mut harness).on_result(result(""));
        assert!(state_of(&mut harness).banner.is_none());
        let rows = box_rows(&harness.draw(), &grant_question("Bea"));
        let refusal = format!("{WARNING_MARK}the mesh is off");
        assert!(
            rows.iter().any(|row| row.trim() == refusal),
            "{refusal} in {rows:?}"
        );
        assert!(ran_job(&enter(&mut harness)));
    }

    #[test]
    fn a_grant_saved_without_its_limit_shows_what_holds_and_no_status() {
        let view = fixtures::work_view();
        let flow = maki_form(&view);
        let slot = Arc::clone(&flow.slot);
        let mut harness = opened(WIDTH, HEIGHT, &view, "Maki", flow);
        assert!(ran_job(&enter(&mut harness)));
        *slot.lock().unwrap() = Some(Ok(Sent::Partial {
            saved: LimitNotChanged.to_string(),
            cause: CAUSE.to_string(),
            live: LiveLimit::Unknown,
        }));
        state_of(&mut harness).on_result(result(""));
        assert!(state_of(&mut harness).banner.is_none());
        let text = joined(&harness.draw(), PARTIAL_TITLE);
        assert!(text.contains(&format!("{RUNS_NOW} unknown")), "{text}");
    }

    #[test]
    fn r_saves_the_same_grant_again_and_no_result_starts_a_job() {
        let view = fixtures::work_view();
        let mut flow = maki_partial(&view, LiveLimit::Number(3));
        assert_eq!(flow.pane(), PopupPane::Page);
        let FlowStep::Run(outcome) = flow.on_key(PopupKey::Act('r')) else {
            panic!("r started no job");
        };
        assert!(ran_job(&outcome));
        assert!(matches!(flow.on_key(PopupKey::Act('r')), FlowStep::Stay));
        let sent = [
            Some(Ok(Sent::Partial {
                saved: LimitNotChanged.to_string(),
                cause: CAUSE.to_string(),
                live: LiveLimit::Unlimited,
            })),
            Some(Err("refused".to_string())),
            None,
            Some(Ok(Sent::Done)),
        ];
        for sent in sent {
            *flow.slot.lock().unwrap() = sent;
            assert!(!matches!(flow.on_result(&result("")), FlowStep::Run(_)));
        }
    }

    #[test]
    fn r_retries_with_the_saved_grant_and_enter_closes() {
        let view = fixtures::work_view();
        let flow = maki_partial(&view, LiveLimit::Number(3));
        let slot = Arc::clone(&flow.slot);
        let mut harness = opened(WIDTH, HEIGHT, &view, "Maki", flow);
        let outcome = state_of(&mut harness).on_key(PopupKey::Act('r'), &CX);
        assert!(ran_job(&outcome));
        *slot.lock().unwrap() = Some(Ok(Sent::Partial {
            saved: LimitNotChanged.to_string(),
            cause: CAUSE.to_string(),
            live: LiveLimit::Unlimited,
        }));
        state_of(&mut harness).on_result(result(""));
        let text = joined(&harness.draw(), PARTIAL_TITLE);
        assert!(text.contains(&format!("{RUNS_NOW} unlimited")), "{text}");
        let outcome = enter(&mut harness);
        assert!(matches!(outcome, PopupOutcome::None));
        assert!(state_of(&mut harness).modal.is_none());
        assert!(state_of(&mut harness).banner.is_none());
    }

    /// The grant job on a running node. Test nodes run on unix only.
    #[cfg(unix)]
    mod live {
        use super::super::super::super::view::{TrustStore, started_runtime};
        use super::*;
        use crate::config::{RequestContext, WorkingMode};
        use crate::repl::mesh::{StartedRuntime, derived_sighting};
        use crate::testing::TestConfigDirGuard;

        /// A running node installed in an app state, which is all the core
        /// reads.
        struct Node {
            started: StartedRuntime,
            app: Arc<AppState>,
        }

        impl Node {
            async fn start(tag: &str) -> Self {
                let started = started_runtime(tag).await;
                let app = AppState::test_with(|config| config.mesh.worker.enabled = true);
                app.mesh.install(started.runtime.clone()).unwrap();
                Self { started, app }
            }

            fn store(&self) -> Arc<TrustStore> {
                self.started.runtime.trust()
            }

            /// Hears and trusts a session of a fresh user named `name`;
            /// returns the user's identity.
            fn named_user(&self, name: &str) -> String {
                let sighting = derived_sighting(name, Some(name));
                let identity = sighting.identity_hash.clone();
                let destination = sighting.destination_hash.clone();
                let now = SystemTime::now();
                self.started.runtime.peers().observe(sighting, now);
                let store = self.store();
                store
                    .trust_destination(
                        self.app.mesh.as_ref(),
                        &destination,
                        Default::default(),
                        now,
                    )
                    .unwrap();
                store.set_person_alias(&identity, Some(name), &[]).unwrap();
                identity
            }

            async fn stop(self) {
                assert!(self.app.mesh.stop().await.unwrap());
                self.started.relay_handle.abort();
            }
        }

        /// A regular file where the runs dir belongs, so the first runs
        /// read fails.
        fn break_runs_dir() -> std::path::PathBuf {
            let runs = RunsPaths::resolve().dir().to_path_buf();
            std::fs::write(&runs, "not a dir").unwrap();
            runs
        }

        async fn finish(flow: &mut GrantFlow, app: &Arc<AppState>, step: FlowStep) {
            let FlowStep::Run(PopupOutcome::Run(PopupJob::Call(job))) = step else {
                panic!("the key ran no job");
            };
            let mut ctx = RequestContext::new(Arc::clone(app), WorkingMode::Repl);
            let output = job(&mut ctx).await.unwrap();
            assert!(matches!(flow.on_result(&result(&output)), FlowStep::Stay));
        }

        fn drawn(flow: &GrantFlow) -> String {
            let mut terminal = Terminal::new(TestBackend::new(WIDTH, HEIGHT)).unwrap();
            terminal
                .draw(|frame| flow.render(frame.area(), frame.buffer_mut(), &Theme::fallback(true)))
                .unwrap();
            let buffer = terminal.backend().buffer();
            (0..buffer.area.height)
                .map(|y| {
                    (0..buffer.area.width)
                        .map(|x| buffer[(x, y)].symbol())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn a_failed_limit_step_shows_the_grant_as_saved() {
            let _guard = TestConfigDirGuard::new("work-grant-dialog-partial");
            let node = Node::start("work-grant-dialog-partial").await;
            let maki = node.named_user("Maki");
            let view = fixtures::work_view();
            let mut flow = GrantFlow::new(
                &maki,
                "Maki",
                "maki".to_string(),
                &view.work,
                None,
                &WorkerConfig::default(),
            );
            flow.form.state.focus_input(RUNS);
            typed(&mut flow, "2");
            let runs = break_runs_dir();

            let step = flow.on_key(PopupKey::Enter);
            finish(&mut flow, &node.app, step).await;

            let Stage::Partial { partial, retrying } = &flow.stage else {
                panic!("the grant did not come back as saved: {}", drawn(&flow));
            };
            assert!(!retrying);
            assert_eq!(partial.saved, LimitNotChanged.to_string());
            assert!(!partial.cause.is_empty());
            let expected = grant_of(
                named(&["review-pr"]),
                BudgetOverrides {
                    concurrency: Some(2),
                    ..BudgetOverrides::default()
                },
            );
            let stored = node.store().work_grant(&maki).expect("no grant was stored");
            assert_eq!(stored.profiles, expected.profiles);
            assert_eq!(stored.overrides, expected.overrides);
            let text = joined(&drawn(&flow), PARTIAL_TITLE);
            assert!(text.contains(&format!("{LimitNotChanged}:")), "{text}");
            let held = format!(
                "{} · {}",
                profiles_text(&expected.profiles),
                limits_text(&expected.overrides)
            );
            assert!(text.contains(&held), "{held} in {text}");

            std::fs::remove_file(runs).unwrap();
            node.stop().await;
        }
    }
}
