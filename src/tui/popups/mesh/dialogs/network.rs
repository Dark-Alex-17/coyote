//! The public entry dialogs: choosing entries to add to the mesh service
//! config and removing one Coyote added, each asking before it writes and
//! offering the restart when the command offers one.

use super::super::actions::ActionSpec;
use super::super::tree::printable;
use super::super::view::NoticeText;
use super::{Body, DialogSpec, FlowBody, FlowStep, Modal, OpenModal, no_answer};
use crate::config::live_prefix;
use crate::repl::mesh::{
    CHOOSE_QUESTION, Candidate, Candidates, Confirm, Confirmation, Consent, CoreOutcome,
    EMPTY_LIST, FindChoice, LOOKING_UP, MAX_PICKS, NOTHING_CHANGED, PICK_FOR_ME, PICK_FROM_ALL,
    PICK_UP_TO_THREE, PRIVACY_NOTICE, RESTART_QUESTION, RemoveAsk, RemoveChoice, RestartCheck,
    RestartOffer, WRITE_QUESTION, declined_text, network_find_candidates, network_find_confirm,
    network_find_core, network_remove_confirm, network_remove_core, offerable, option_text,
    pick_question, restart_core,
};
use crate::tui::help::MARGIN;
use crate::tui::keys::PopupPane;
use crate::tui::popups::kit::actions::command_line;
use crate::tui::popups::kit::detail::{Banner, BannerKind};
use crate::tui::popups::kit::dialog::{Dialog, DialogOption, DialogView};
use crate::tui::popups::kit::form::{Field, FormDialog, FormDialogView, FormState, Ink};
use crate::tui::popups::kit::frame::{HintLadder, hint_line, share_width};
use crate::tui::popups::run::{CoreJob, PopupJob, result_banner};
use crate::tui::popups::{PopupKey, PopupOutcome, RunResult};
use crate::tui::theme::Theme;
use parking_lot::Mutex;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Widget};
use std::cell::Cell;
use std::sync::Arc;

pub(super) static SPEC: DialogSpec = DialogSpec {
    actions,
    on_answer: no_answer,
};

/// The columns the boxes take on a 120-column screen, kept as their share
/// of any other; the write question is wider for the preview's longest
/// row.
const SHARE: u16 = 100;
const WRITE_SHARE: u16 = 104;
/// The borders and a blank inside each of them.
const CHROME: u16 = 4;
const SOURCE_INDENT: u16 = 2;
const BULLET_INDENT: &str = "  ";
const FIND_LINE: &str = ".mesh network find";
const REMOVE_LINE: &str = ".mesh network remove";
const SAME_AS: &str = "Same as ";
/// How `PRIVACY_NOTICE` marks each of its points.
const NOTICE_POINT: &str = "- ";
const YES: &str = "Yes";
const NO: &str = "No";
const BULLET: &str = "•"; // debris-exempt: the glyph is drawn
const RULE: &str = "┄"; // debris-exempt: the glyph is drawn
const MOVE: &str = "↑↓ move"; // debris-exempt: the arrows are the keys
const SCROLL: &str = "↑↓ scroll"; // debris-exempt: the arrows are the keys
const CHOOSE: &str = "↑↓ choose"; // debris-exempt: the arrows are the keys

const CHOOSE_HINTS: HintLadder = &[
    &[
        MOVE,
        "Space pick",
        "Enter continue",
        "c command to composer",
        "Esc cancel",
    ],
    &["Space pick", "Enter continue", "Esc cancel"],
];
const KEEP_HINTS: HintLadder = &[&["y yes", "n no", "k kept for good", SCROLL]];
const WRITE_HINTS: HintLadder = &[&["y yes", "n no", SCROLL]];
const RESTART_HINTS: HintLadder = &[&["y yes, restart", "n no, later", SCROLL]];
const DISCOVERY_HINTS: HintLadder = &[
    &[CHOOSE, "Enter answer", "y yes", "n no", "Esc cancel"],
    &["y yes", "n no", "Esc cancel"],
];
const EMPTY_HINTS: HintLadder = &[&["Esc close"]];
/// While a job runs no key does anything, so none is offered.
const BUSY_HINTS: HintLadder = &[];
/// Each answer to `CHOOSE_QUESTION` and how it picks: `None` for the human,
/// else by hand, with the hidden entries offered or not.
const WAYS: [(&str, Option<bool>); 3] = [
    (PICK_FOR_ME, None),
    (PICK_UP_TO_THREE, Some(false)),
    (PICK_FROM_ALL, Some(true)),
];

fn actions() -> &'static [ActionSpec] {
    &[]
}

/// What a flow's job hands back through the slot it shares with the
/// dialog: the core's answer, in the terms the dialog draws.
enum Reply {
    List(FindList),
    /// The lines that end the flow with nothing changed.
    Settled(Vec<String>),
    /// Whether discovery goes off with the last entry Coyote added.
    Discovery(String),
    Preview(Confirm),
    Written(Written),
}

type Slot = Arc<Mutex<Option<Reply>>>;

/// The entries `.mesh network find` offers and how to choose among them.
struct FindList {
    source: String,
    /// The answers to `CHOOSE_QUESTION`; none when no entry works here.
    options: Vec<String>,
    entries: Vec<Candidate>,
    /// The entries `PICK_FOR_ME` adds.
    for_me: Vec<Candidate>,
}

impl FindList {
    fn of(candidates: &Candidates) -> Self {
        Self {
            source: candidates.source.clone(),
            options: candidates.options.clone(),
            entries: candidates.list.entries.clone(),
            for_me: candidates.picked_for_me(),
        }
    }

    /// `None` when the entries are picked for the human, else whether every
    /// entry is offered, the hidden ones included.
    fn by_hand(&self, way: usize) -> Option<bool> {
        let chosen = &self.options[way];
        WAYS.iter()
            .find(|(option, _)| option == chosen)
            .and_then(|&(_, by_hand)| by_hand)
    }

    /// The entries the way at `way` shows, as indices into `entries`.
    fn shown(&self, way: usize) -> Vec<usize> {
        let entries = &self.entries;
        match self.by_hand(way) {
            None => (0..entries.len())
                .filter(|&at| self.for_me.contains(&entries[at]))
                .collect(),
            Some(show_all) => (0..entries.len())
                .filter(|&at| offerable(&entries[at], show_all))
                .collect(),
        }
    }

    fn label(&self, at: usize) -> String {
        printable(&option_text(&self.entries[at]))
    }

    /// The choice as a form: the source, the question and its ways, then a
    /// checkbox per entry the way shows, checked and locked when the
    /// entries are picked for the human. The focus is on the ways.
    fn form(&self, way: usize, picked: &[usize]) -> FormState {
        let options: Vec<&str> = self.options.iter().map(String::as_str).collect();
        let source = printable(&self.source);
        let mut fields = vec![
            Field::inked_note(&[(Ink::Faded, &source)]).indent(SOURCE_INDENT),
            Field::note(""),
            Field::inked_note(&[(Ink::Faded, CHOOSE_QUESTION)]),
            Field::select(CHOOSE_QUESTION, &options, way).radio(),
            Field::rule(),
        ];
        let by_hand = self.by_hand(way).is_some();
        fields.extend(self.shown(way).into_iter().map(|at| {
            let check = Field::check(&self.label(at), !by_hand || picked.contains(&at)).square();
            if by_hand { check } else { check.locked() }
        }));
        FormState::new(fields).compact().focused(CHOOSE_QUESTION)
    }
}

/// What a write came to: its outcome lines, then what follows them.
struct Written {
    outcome: Vec<String>,
    after: After,
}

impl Written {
    fn of(outcome: CoreOutcome, restart: anyhow::Result<RestartCheck>) -> Self {
        let prefix = live_prefix();
        let mut lines = vec![outcome.text.render(prefix)];
        lines.extend(
            outcome
                .warnings
                .iter()
                .map(|warning| warning.render(prefix)),
        );
        lines.retain(|line| !line.is_empty());
        let after = match restart {
            Err(err) => After::Failed(format!("{err:#}")),
            Ok(RestartCheck::Said(line)) => After::Said(line),
            Ok(RestartCheck::Offer(offer)) => After::Offer(Offer {
                preview: offer.preview.clone(),
                declined: declined_text(&offer.service),
                run: Some(restart_job(offer)),
            }),
        };
        Self {
            outcome: lines,
            after,
        }
    }
}

enum After {
    Offer(Offer),
    Said(String),
    /// What follows could not be worked out; the outcome still stands.
    Failed(String),
}

/// The restart the command offers: what it shows first, what declining it
/// says and the job that runs it, taken when the human agrees.
struct Offer {
    preview: String,
    declined: String,
    run: Option<CoreJob>,
}

/// The cores the flows run, so a test can stand in for the mesh service
/// and its config.
struct Cores {
    list: fn(Slot) -> CoreJob,
    find_check: fn(FindChoice, Slot) -> CoreJob,
    find_write: fn(FindChoice, Consent, Slot) -> CoreJob,
    remove_check: fn(RemoveChoice, Slot) -> CoreJob,
    remove_write: fn(RemoveChoice, Consent, Slot) -> CoreJob,
}

static SYSTEM: Cores = Cores {
    list,
    find_check,
    find_write,
    remove_check,
    remove_write,
};

fn put(slot: &Slot, reply: Reply) {
    *slot.lock() = Some(reply);
}

fn rendered(lines: &[NoticeText]) -> Vec<String> {
    lines
        .iter()
        .map(|line| line.render(live_prefix()))
        .collect()
}

fn list(reply: Slot) -> CoreJob {
    Box::new(move |cx| {
        Box::pin(async move {
            let candidates = network_find_candidates(&cx).await?;
            put(&reply, Reply::List(FindList::of(&candidates)));
            Ok(CoreOutcome::empty())
        })
    })
}

/// A config that has every pick already needs no agreement, so the write
/// runs in the same job, as the command goes on without asking.
fn find_check(choice: FindChoice, reply: Slot) -> CoreJob {
    Box::new(move |cx| {
        Box::pin(async move {
            let answer = match network_find_confirm(&cx, &choice).await? {
                Confirmation::Settled(lines) => Reply::Settled(rendered(&lines)),
                Confirmation::Needed(Some(ask)) => Reply::Preview(ask.confirm),
                Confirmation::Needed(None) => {
                    let done = network_find_core(&cx, choice, Consent::Yes).await?;
                    Reply::Written(Written::of(done.outcome, done.restart))
                }
            };
            put(&reply, answer);
            Ok(CoreOutcome::empty())
        })
    })
}

fn find_write(choice: FindChoice, consent: Consent, reply: Slot) -> CoreJob {
    Box::new(move |cx| {
        Box::pin(async move {
            let done = network_find_core(&cx, choice, consent).await?;
            put(
                &reply,
                Reply::Written(Written::of(done.outcome, done.restart)),
            );
            Ok(CoreOutcome::empty())
        })
    })
}

fn remove_check(choice: RemoveChoice, reply: Slot) -> CoreJob {
    Box::new(move |cx| {
        Box::pin(async move {
            let answer = match network_remove_confirm(&cx, &choice).await? {
                Confirmation::Settled(lines) => Reply::Settled(rendered(&lines)),
                Confirmation::Needed(RemoveAsk::Discovery(confirm)) => {
                    Reply::Discovery(confirm.text().plain())
                }
                Confirmation::Needed(RemoveAsk::Write(ask)) => Reply::Preview(ask.confirm),
            };
            put(&reply, answer);
            Ok(CoreOutcome::empty())
        })
    })
}

fn remove_write(choice: RemoveChoice, consent: Consent, reply: Slot) -> CoreJob {
    Box::new(move |cx| {
        Box::pin(async move {
            let done = network_remove_core(&cx, choice, consent).await?;
            put(
                &reply,
                Reply::Written(Written::of(done.outcome, done.restart)),
            );
            Ok(CoreOutcome::empty())
        })
    })
}

/// Its progress line is collected with what the job prints, and its
/// outcome is the job's result.
fn restart_job(offer: RestartOffer) -> CoreJob {
    Box::new(move |cx| Box::pin(async move { restart_core(&cx, &offer, Consent::Yes).await }))
}

/// The find dialog, open on the lookup of the public entries, and the job
/// that looks them up.
#[cfg_attr(not(test), expect(dead_code, reason = "TASK-1983: Me tab opens it"))]
pub(in crate::tui::popups::mesh) fn open_find() -> (OpenModal, PopupOutcome) {
    find_with(&SYSTEM, Slot::default())
}

/// The remove dialog for the entry `name`, open while its first question
/// is worked out, and the job that works it out.
#[cfg_attr(not(test), expect(dead_code, reason = "TASK-1983: Me tab opens it"))]
pub(in crate::tui::popups::mesh) fn open_remove(name: String) -> (OpenModal, PopupOutcome) {
    remove_with(&SYSTEM, name, Slot::default())
}

fn find_with(cores: &'static Cores, reply: Slot) -> (OpenModal, PopupOutcome) {
    let job = (cores.list)(Arc::clone(&reply));
    let flow = Flow::Find {
        picks: Vec::new(),
        keep: false,
    };
    opened(Modal::NetworkFind, flow, cores, reply, job)
}

fn remove_with(cores: &'static Cores, name: String, reply: Slot) -> (OpenModal, PopupOutcome) {
    let flow = Flow::Remove {
        name,
        discovery_off: None,
    };
    let job = flow.check(cores, &reply);
    opened(Modal::NetworkRemove, flow, cores, reply, job)
}

fn opened(
    kind: Modal,
    flow: Flow,
    cores: &'static Cores,
    reply: Slot,
    job: CoreJob,
) -> (OpenModal, PopupOutcome) {
    let body = NetworkFlow {
        flow,
        stage: Stage::Opening,
        busy: true,
        reply,
        cores,
    };
    let open = OpenModal {
        kind,
        body: Body::Flow(Box::new(body)),
        on_yes: None,
        row: None,
    };
    (open, PopupOutcome::Run(PopupJob::Core(job)))
}

/// A find or a remove, from its first question to the restart it offers.
struct NetworkFlow {
    flow: Flow,
    stage: Stage,
    /// Set while a job runs. Every key waits for its result: the job cannot
    /// be called back, and its result would find no dialog to go to.
    busy: bool,
    reply: Slot,
    cores: &'static Cores,
}

/// What the flow writes once agreed to.
enum Flow {
    Find {
        picks: Vec<Candidate>,
        keep: bool,
    },
    Remove {
        name: String,
        discovery_off: Option<bool>,
    },
}

impl Flow {
    fn check(&self, cores: &Cores, reply: &Slot) -> CoreJob {
        let reply = Arc::clone(reply);
        match self {
            Flow::Find { picks, keep } => (cores.find_check)(
                FindChoice {
                    picks: picks.clone(),
                    keep: *keep,
                },
                reply,
            ),
            Flow::Remove {
                name,
                discovery_off,
            } => (cores.remove_check)(
                RemoveChoice {
                    name: name.clone(),
                    discovery_off: *discovery_off,
                },
                reply,
            ),
        }
    }

    fn write(&self, consent: Consent, cores: &Cores, reply: &Slot) -> CoreJob {
        let reply = Arc::clone(reply);
        match self {
            Flow::Find { picks, keep } => (cores.find_write)(
                FindChoice {
                    picks: picks.clone(),
                    keep: *keep,
                },
                consent,
                reply,
            ),
            Flow::Remove {
                name,
                discovery_off,
            } => (cores.remove_write)(
                RemoveChoice {
                    name: name.clone(),
                    discovery_off: *discovery_off,
                },
                consent,
                reply,
            ),
        }
    }

    fn title(&self) -> &'static str {
        match self {
            Flow::Find { .. } => Modal::NetworkFind.title(),
            Flow::Remove { .. } => Modal::NetworkRemove.title(),
        }
    }
}

enum Stage {
    /// Waiting for the first answer: the list to choose from, or the
    /// remove's first question.
    Opening,
    /// No entry in the list works here.
    Empty {
        source: String,
    },
    Choose(Box<Choose>),
    Discovery {
        question: String,
        yes: bool,
    },
    /// The preview of the change and `WRITE_QUESTION`; the consent is taken
    /// by the yes.
    Write {
        text: NoticeText,
        consent: Option<Consent>,
        scroll: Scroll,
    },
    Restart {
        outcome: Vec<String>,
        offer: Offer,
        scroll: Scroll,
    },
}

/// The choice of entries: the ways to choose, then the entries the chosen
/// way offers, asked as a form whose answers are read back after each key.
struct Choose {
    list: FindList,
    /// The way chosen, an index into `list.options`.
    way: usize,
    /// Indices into `list.entries`, in the order picked.
    picked: Vec<usize>,
    dialog: FormDialog,
}

impl Choose {
    fn new(list: FindList) -> Self {
        let dialog = choose_dialog(list.form(0, &[]), None, CHOOSE_HINTS);
        Self {
            list,
            way: 0,
            picked: Vec::new(),
            dialog,
        }
    }

    fn by_hand(&self) -> Option<bool> {
        self.list.by_hand(self.way)
    }

    /// Hands `key` to the form, then reads the way and the checkboxes back.
    /// A new way lays the entries out again, keeping the picks it still
    /// shows; a pick past `MAX_PICKS` is unchecked again by a second Space.
    fn handle(&mut self, key: PopupKey) {
        let state = &mut self.dialog.state;
        state.handle(key);
        let chosen = state.text(CHOOSE_QUESTION);
        let way = self
            .list
            .options
            .iter()
            .position(|option| *option == chosen)
            .unwrap_or(self.way);
        if way != self.way {
            self.way = way;
            let shown = self.list.shown(way);
            self.picked.retain(|at| shown.contains(at));
            *state = self.list.form(way, &self.picked);
        } else if self.list.by_hand(way).is_some() {
            // Peer labels may repeat, so each checkbox is read by its place
            // among the shown entries rather than by its label.
            for (at, checked) in self.list.shown(way).into_iter().zip(state.checks()) {
                let held = self.picked.iter().position(|&picked| picked == at);
                match held {
                    None if checked && self.picked.len() < MAX_PICKS => self.picked.push(at),
                    None if checked => {
                        state.handle(PopupKey::Space);
                    }
                    Some(index) if !checked => {
                        self.picked.remove(index);
                    }
                    _ => {}
                }
            }
        }
        self.reframe(false);
    }

    /// Builds the dialog again around its form, so the title's count and
    /// the keys named follow the picks and a running job.
    fn reframe(&mut self, busy: bool) {
        let state = std::mem::replace(&mut self.dialog.state, FormState::new(Vec::new()));
        let hints = if busy { BUSY_HINTS } else { CHOOSE_HINTS };
        self.dialog = choose_dialog(state, self.counting(), hints);
    }

    fn picks(&self) -> Vec<Candidate> {
        match self.by_hand() {
            None => self.list.for_me.clone(),
            Some(_) => self
                .picked
                .iter()
                .map(|&at| self.list.entries[at].clone())
                .collect(),
        }
    }

    /// The pick the next Space makes, counted as the command's prompt
    /// counts it; `None` when the entries are picked for the human.
    fn counting(&self) -> Option<String> {
        self.by_hand()
            .map(|_| pick_question((self.picked.len() + 1).min(MAX_PICKS)))
    }
}

fn choose_dialog(
    state: FormState,
    count: Option<String>,
    hints: HintLadder<'static>,
) -> FormDialog {
    let title = Modal::NetworkFind.title();
    let mut dialog = FormDialog::new(title, count.unwrap_or_default(), state, hints)
        .width_share(SHARE)
        .above_centre();
    dialog.set_accent_note(SAME_AS, command_line(FIND_LINE));
    dialog
}

/// Where a scrolled box's rows start. The rows are laid out as the box is
/// drawn, so each frame keeps the start in range for the next key.
struct Scroll {
    top: Cell<usize>,
    /// The last start that still fills the last frame; before any frame
    /// there is no bound yet.
    bottom: Cell<Option<usize>>,
}

impl Scroll {
    fn new() -> Self {
        Self {
            top: Cell::new(0),
            bottom: Cell::new(None),
        }
    }

    fn step(&self, down: bool) {
        let top = if down {
            self.top.get().saturating_add(1)
        } else {
            self.top.get().saturating_sub(1)
        };
        self.top
            .set(self.bottom.get().map_or(top, |bottom| top.min(bottom)));
    }

    fn window(&self, rows: Vec<Row>, fits: usize) -> Vec<Row> {
        let bottom = rows.len().saturating_sub(fits);
        self.bottom.set(Some(bottom));
        let top = self.top.get().min(bottom);
        self.top.set(top);
        rows.into_iter().skip(top).take(fits).collect()
    }
}

fn run(busy: &mut bool, job: CoreJob) -> FlowStep {
    *busy = true;
    FlowStep::Run(PopupOutcome::Run(PopupJob::Core(job)))
}

/// Closes on the status line with `lines`, peer text made printable, each
/// line of them a paragraph.
fn banner(kind: BannerKind, lines: impl IntoIterator<Item = String>) -> FlowStep {
    let paragraphs = lines
        .into_iter()
        .flat_map(|line| line.lines().map(printable).collect::<Vec<_>>())
        .filter(|paragraph| !paragraph.trim().is_empty())
        .collect();
    FlowStep::Banner(Banner { kind, paragraphs })
}

fn nothing_changed() -> FlowStep {
    banner(BannerKind::Ok, [NOTHING_CHANGED.to_string()])
}

/// The restart's result on the status line under the outcome lines of the
/// write it follows. The write stands whatever the restart did, so a
/// restart that failed or was cancelled is a warning, never an error.
fn restarted(outcome: Vec<String>, result: &RunResult) -> FlowStep {
    let (kind, later) = match result_banner(result) {
        Some(later) if later.kind != BannerKind::Ok => (BannerKind::Warn, later.paragraphs),
        Some(later) => (BannerKind::Ok, later.paragraphs),
        None => (BannerKind::Ok, Vec::new()),
    };
    banner(kind, outcome.into_iter().chain(later))
}

impl FlowBody for NetworkFlow {
    fn on_key(&mut self, key: PopupKey) -> FlowStep {
        if self.busy {
            return FlowStep::Stay;
        }
        let (flow, cores, reply) = (&mut self.flow, self.cores, &self.reply);
        match &mut self.stage {
            Stage::Opening => FlowStep::Stay,
            Stage::Empty { .. } => match key {
                PopupKey::Esc => FlowStep::Close(PopupOutcome::None),
                _ => FlowStep::Stay,
            },
            Stage::Choose(choose) => match key {
                PopupKey::Up
                | PopupKey::Down
                | PopupKey::Left
                | PopupKey::Right
                | PopupKey::Space => {
                    choose.handle(key);
                    FlowStep::Stay
                }
                PopupKey::Enter => {
                    let chosen = choose.picks();
                    match flow {
                        Flow::Find { picks, keep } if !chosen.is_empty() => {
                            *picks = chosen;
                            *keep = false;
                            let step = run(&mut self.busy, flow.check(cores, reply));
                            choose.reframe(true);
                            step
                        }
                        _ => FlowStep::Stay,
                    }
                }
                PopupKey::Act('c') => {
                    FlowStep::Close(PopupOutcome::ToComposer(command_line(FIND_LINE)))
                }
                PopupKey::Esc => nothing_changed(),
                _ => FlowStep::Stay,
            },
            Stage::Discovery { yes, .. } => {
                let answer = match key {
                    PopupKey::Up => {
                        *yes = true;
                        return FlowStep::Stay;
                    }
                    PopupKey::Down => {
                        *yes = false;
                        return FlowStep::Stay;
                    }
                    PopupKey::Enter => *yes,
                    PopupKey::Act('y') => true,
                    PopupKey::Act('n') => false,
                    PopupKey::Esc => return nothing_changed(),
                    _ => return FlowStep::Stay,
                };
                match flow {
                    Flow::Remove { discovery_off, .. } => {
                        *discovery_off = Some(answer);
                        run(&mut self.busy, flow.check(cores, reply))
                    }
                    Flow::Find { .. } => FlowStep::Stay,
                }
            }
            Stage::Write {
                consent, scroll, ..
            } => match key {
                PopupKey::Up | PopupKey::Down => {
                    scroll.step(key == PopupKey::Down);
                    FlowStep::Stay
                }
                PopupKey::Act('y') => match consent.take() {
                    Some(consent) => run(&mut self.busy, flow.write(consent, cores, reply)),
                    None => FlowStep::Stay,
                },
                PopupKey::Act('k') => match flow {
                    Flow::Find { keep, .. } if !*keep => {
                        *keep = true;
                        run(&mut self.busy, flow.check(cores, reply))
                    }
                    _ => FlowStep::Stay,
                },
                PopupKey::Act('n') | PopupKey::Esc => nothing_changed(),
                _ => FlowStep::Stay,
            },
            Stage::Restart {
                outcome,
                offer,
                scroll,
            } => match key {
                PopupKey::Up | PopupKey::Down => {
                    scroll.step(key == PopupKey::Down);
                    FlowStep::Stay
                }
                PopupKey::Act('y') => match offer.run.take() {
                    Some(job) => run(&mut self.busy, job),
                    None => FlowStep::Stay,
                },
                PopupKey::Act('n') | PopupKey::Esc => {
                    let mut lines = std::mem::take(outcome);
                    lines.push(std::mem::take(&mut offer.declined));
                    banner(BannerKind::Warn, lines)
                }
                _ => FlowStep::Stay,
            },
        }
    }

    /// A job that fails closes the dialog and leaves its error to the status
    /// line. The restart hands back nothing through the slot: its result goes
    /// to the status line under the outcome lines the dialog showed.
    fn on_result(&mut self, result: &RunResult) -> FlowStep {
        self.busy = false;
        let Some(reply) = self.reply.lock().take() else {
            return match &mut self.stage {
                Stage::Restart { outcome, .. } => restarted(std::mem::take(outcome), result),
                _ => FlowStep::Close(PopupOutcome::None),
            };
        };
        self.stage = match reply {
            Reply::List(list) if list.options.is_empty() => Stage::Empty {
                source: list.source,
            },
            Reply::List(list) => Stage::Choose(Box::new(Choose::new(list))),
            Reply::Settled(lines) => return banner(BannerKind::Warn, lines),
            Reply::Discovery(question) => Stage::Discovery {
                question,
                yes: true,
            },
            Reply::Preview(confirm) => Stage::Write {
                text: confirm.text().clone(),
                consent: Some(confirm.consent_for(None)),
                scroll: Scroll::new(),
            },
            Reply::Written(Written { outcome, after }) => match after {
                After::Offer(offer) => Stage::Restart {
                    outcome,
                    offer,
                    scroll: Scroll::new(),
                },
                After::Said(line) => {
                    return banner(BannerKind::Ok, outcome.into_iter().chain([line]));
                }
                After::Failed(error) => {
                    return banner(BannerKind::Warn, outcome.into_iter().chain([error]));
                }
            },
        };
        FlowStep::Stay
    }

    fn render(&self, area: Rect, buf: &mut Buffer, theme: &Theme) {
        let hints = |ladder: HintLadder<'static>| if self.busy { BUSY_HINTS } else { ladder };
        let title = self.flow.title();
        match &self.stage {
            Stage::Opening => {
                let body = match &self.flow {
                    Flow::Find { .. } => LOOKING_UP.to_string(),
                    Flow::Remove { name, .. } => format!(
                        "{SAME_AS}{}",
                        command_line(&format!("{REMOVE_LINE} {}", printable(name)))
                    ),
                };
                let dialog =
                    Dialog::new(title, vec![body], Vec::new(), BUSY_HINTS).width_share(SHARE);
                DialogView {
                    dialog: &dialog,
                    theme,
                }
                .render(area, buf);
            }
            Stage::Empty { source } => {
                let body = vec![printable(source), EMPTY_LIST.to_string()];
                let dialog = Dialog::new(title, body, Vec::new(), EMPTY_HINTS).width_share(SHARE);
                DialogView {
                    dialog: &dialog,
                    theme,
                }
                .render(area, buf);
            }
            Stage::Choose(choose) => FormDialogView {
                dialog: &choose.dialog,
                theme,
            }
            .render(area, buf),
            Stage::Discovery { question, yes } => {
                let option = |label: &str| DialogOption {
                    label: label.to_string(),
                    danger: false,
                };
                let dialog = Dialog::new(
                    title,
                    vec![printable(question)],
                    vec![option(YES), option(NO)],
                    hints(DISCOVERY_HINTS),
                )
                .menu()
                .radio()
                .selected(usize::from(!*yes))
                .width_share(SHARE);
                DialogView {
                    dialog: &dialog,
                    theme,
                }
                .render(area, buf);
            }
            Stage::Write { text, scroll, .. } => {
                let (notice, ladder) = match &self.flow {
                    Flow::Find { keep: false, .. } => (true, KEEP_HINTS),
                    Flow::Find { keep: true, .. } => (true, WRITE_HINTS),
                    Flow::Remove { .. } => (false, WRITE_HINTS),
                };
                let frame = Frame {
                    title: WRITE_QUESTION,
                    warn: true,
                    share: WRITE_SHARE,
                    hints: hints(ladder),
                };
                draw_frame(area, buf, theme, &frame, |width, fits| {
                    scroll.window(write_rows(notice, text, width, theme), fits)
                });
            }
            Stage::Restart {
                outcome,
                offer,
                scroll,
            } => {
                let frame = Frame {
                    title: RESTART_QUESTION,
                    warn: false,
                    share: SHARE,
                    hints: hints(RESTART_HINTS),
                };
                draw_frame(area, buf, theme, &frame, |width, fits| {
                    scroll.window(restart_rows(outcome, &offer.preview, width, theme), fits)
                });
            }
        }
    }

    /// The write question takes `k` as a key, which a dialog pane moves by.
    fn pane(&self) -> PopupPane {
        match self.stage {
            Stage::Write { .. } => PopupPane::Page,
            _ => PopupPane::Dialog,
        }
    }
}

/// A row of a drawn box.
enum Row {
    Line(Line<'static>),
    Rule,
}

/// How a drawn box looks: its title, its border in the warning colour or
/// the accent, its width as the columns it takes on a 120-column screen and
/// its key hints.
struct Frame<'a> {
    title: &'a str,
    warn: bool,
    share: u16,
    hints: HintLadder<'static>,
}

/// Centres a box in `upper`, a row above centre as a menu sits, around the
/// rows `rows` lays out for the text width and the rows that fit.
fn draw_frame(
    upper: Rect,
    buf: &mut Buffer,
    theme: &Theme,
    frame: &Frame,
    rows: impl FnOnce(u16, usize) -> Vec<Row>,
) {
    let room = upper.inner(MARGIN).intersection(*buf.area());
    let width = share_width(frame.share, upper.width).min(room.width.saturating_sub(2));
    if width <= CHROME || room.height <= 2 {
        return;
    }
    let text_width = width - CHROME;
    let fits = usize::from(room.height - 2);
    let mut rows = rows(text_width, fits);
    rows.truncate(fits);
    let height = u16::try_from(rows.len()).unwrap_or(u16::MAX) + 2;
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
    let border = if frame.warn {
        theme.thread_running
    } else {
        theme
            .your_turn
            .fg
            .map_or(Style::new(), |accent| Style::new().fg(accent))
    };
    let block = Block::bordered()
        .border_style(border)
        .title(Span::styled(format!(" {} ", frame.title), theme.title))
        .title_bottom(hint_line(frame.hints, width, theme));
    buf.set_style(area, theme.surface_raised);
    block.render(area, buf);
    let x = area.x + 2;
    let room = usize::from(text_width);
    for (y, row) in (area.y + 1..area.bottom() - 1).zip(rows) {
        match row {
            Row::Line(line) => {
                buf.set_line(x, y, &line, text_width);
            }
            Row::Rule => {
                buf.set_stringn(x, y, RULE.repeat(room), room, theme.separator);
            }
        }
    }
}

/// `text` wrapped `width` columns wide, its first row led by `first` and
/// the rest by `rest`.
fn wrap(text: &str, width: usize, first: &str, rest: &str) -> Vec<String> {
    let options = textwrap::Options::new(width.max(1))
        .initial_indent(first)
        .subsequent_indent(rest);
    textwrap::wrap(text, options)
        .into_iter()
        .map(|piece| piece.into_owned())
        .collect()
}

/// A preview's rows `width` columns wide, each line of it wrapped under its
/// own indent.
fn text_rows(text: &str, width: usize, style: impl Fn(usize, &str) -> Style) -> Vec<Row> {
    text.lines()
        .enumerate()
        .flat_map(|(at, line)| {
            let line = printable(line);
            let indent = &line[..line.len() - line.trim_start().len()];
            let style = style(at, &line);
            wrap(line.trim_start(), width, indent, indent)
                .into_iter()
                .map(move |piece| Row::Line(Line::styled(piece, style)))
        })
        .collect()
}

/// The write question's rows: for a find, the notice about the public
/// network, a lead and its points; then the preview, its heading faded and
/// each change in the success colour.
fn write_rows(notice: bool, text: &NoticeText, width: u16, theme: &Theme) -> Vec<Row> {
    let width = usize::from(width);
    let mut rows = Vec::new();
    if notice {
        let mut lines = PRIVACY_NOTICE.lines().map(str::trim);
        if let Some(lead) = lines.next() {
            let style = Style::new().add_modifier(Modifier::BOLD);
            rows.push(Row::Line(Line::styled(lead.to_string(), style)));
        }
        for point in lines {
            let point = point.strip_prefix(NOTICE_POINT).unwrap_or(point);
            for (at, piece) in wrap(point, width.saturating_sub(BULLET_INDENT.len()), "", "")
                .into_iter()
                .enumerate()
            {
                let lead = if at == 0 {
                    Span::styled(format!("{BULLET} "), theme.your_turn)
                } else {
                    Span::raw(BULLET_INDENT)
                };
                rows.push(Row::Line(Line::from(vec![lead, Span::raw(piece)])));
            }
        }
        rows.push(Row::Rule);
    }
    rows.extend(text_rows(&text.plain(), width, |at, line| {
        if at == 0 {
            theme.faded
        } else if line.starts_with(' ') {
            theme.thread_completed
        } else {
            Style::new()
        }
    }));
    rows
}

/// The restart question's rows: what the write came to, then what the
/// restart does.
fn restart_rows(outcome: &[String], preview: &str, width: u16, theme: &Theme) -> Vec<Row> {
    let width = usize::from(width);
    let mut rows = Vec::new();
    for line in outcome {
        rows.extend(text_rows(line, width, |_, _| Style::new()));
    }
    if !rows.is_empty() {
        rows.push(Row::Rule);
    }
    rows.extend(text_rows(preview, width, |_, line| {
        if line.starts_with(' ') {
            theme.your_turn
        } else {
            Style::new()
        }
    }));
    rows
}

#[cfg(test)]
mod tests {
    use super::super::super::test_support::{CX, open_on, press, state_of};
    use super::super::super::{Tab, fixtures};
    use super::*;
    use crate::config::AppState;
    use crate::prompt::ScriptedPrompter;
    use crate::repl::mesh::{COMMANDS, CoreCx, Hidden, Kind, Network, capture, capture_core};
    use crate::testing::EnvVarGuard;
    use crate::tui::tests::Harness;
    use crate::tui::tests::grid::{dark_truecolor_theme, token_grid};
    use crossterm::event::KeyCode;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use serial_test::serial;

    const SIZES: [(u16, u16); 3] = [(80, 24), (120, 36), (160, 48)];
    const LIVE: &str = "Public entries from directory.rns.recipes, fetched just now.";
    const BUNDLED: &str = "directory.rns.recipes did not answer (error sending request for url (https://directory.rns.recipes/api/directory/submitted?search=&type=&status=online)), so this is the list shipped with Coyote, from 2026-11-02. Some entries may be offline.";
    const PREVIEW: &str = "Coyote will change the mesh service (rnsd) config at ~/.reticulum/config:\n  \
        add  Air Barcelona Node  airbarcelona.strangled.net:4242, used until the mesh service finds others\n  \
        add  Arborisis Belgium  rns.arborisis.com:4242, used until the mesh service finds others\n  \
        set  discover_interfaces = yes  (now: not set)\n  \
        set  autoconnect_discovered_interfaces = 3  (now: not set)\n\
        The old file is kept as config.bak.";
    const REMOVE_PREVIEW: &str = "Coyote will change the mesh service (rnsd) config at ~/.reticulum/config:\n  \
        remove  Arborisis Belgium  rns.arborisis.com:4242\n\
        The old file is kept as config.bak.";
    const WROTE: &str = "Wrote the change to ~/.reticulum/config; the old file is config.bak.";
    const REMOVED: &str =
        "Removed 'Arborisis Belgium' from ~/.reticulum/config; the old file is config.bak.";
    const REMOVE_DISCOVERY_PREVIEW: &str = "Coyote will change the mesh service (rnsd) config at ~/.reticulum/config:\n  \
        remove  Arborisis Belgium  rns.arborisis.com:4242\n  \
        set     discover_interfaces = no  (now: Yes)\n\
        The old file is kept as config.bak.";
    const RESTART_PREVIEW: &str = "Your mesh service config at ~/.reticulum/config has changed. The change applies when the mesh service restarts.\n\
        Coyote can restart it now through the coyote-rnsd user service:\n  \
        systemctl --user restart coyote-rnsd\n\
        While it restarts, every program using the mesh service, Coyote's mesh included, loses it for a few seconds.";
    const DECLINED: &str = "The mesh service was not restarted, so the change waits until it restarts. To restart it yourself, run:\n  systemctl --user restart coyote-rnsd";
    const RESTARTED: &str = "The mesh service restarted and loaded the change.";
    const DISCOVERY: &str = "'Arborisis Belgium' is the last public entry Coyote added. Turn discovery off too, so the mesh service stops finding others?";
    /// Peer text carrying an escape sequence, a tab and a line break, and
    /// how it reads once made printable.
    const HOSTILE: &str = "Evil\u{1b}[31m\tName\nTail";
    const CLEANED: &str = "Evil[31m Name";
    /// The sizes a resize test draws at, in turn.
    const RESIZES: [(u16, u16); 4] = [(80, 24), (160, 48), (80, 24), (120, 36)];
    const TEMPLATE: &str = include_str!("../../../../../scripts/reticulum.config.tmpl");
    const RNSD_CONFIG_DIR_ENV: &str = "COYOTE_TEST_RNSD_CONFIG_DIR";
    const PROXY_ENVS: [&str; 6] = [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
    ];

    static FAKE: Cores = Cores {
        list: fake_list,
        find_check: fake_find_check,
        find_write: fake_find_write,
        remove_check: fake_remove_check,
        remove_write: fake_remove_write,
    };

    /// Writes that land but whose restart check fails, their outcome
    /// through the same `Written::of` the real cores use.
    static UNSURE: Cores = Cores {
        list: fake_list,
        find_check: fake_find_check,
        find_write: fake_find_write_unsure,
        remove_check: fake_remove_check,
        remove_write: fake_remove_write_unsure,
    };

    /// The last entry Coyote added, discovery on: the remove asks first and
    /// previews the discovery row only after a yes.
    static LAST: Cores = Cores {
        list: fake_list,
        find_check: fake_find_check,
        find_write: fake_find_write,
        remove_check: fake_remove_check_last,
        remove_write: fake_remove_write,
    };

    /// A job that hands back `answer` and prints nothing.
    fn answering(reply: Slot, answer: Reply) -> CoreJob {
        Box::new(move |_| {
            Box::pin(async move {
                put(&reply, answer);
                Ok(CoreOutcome::empty())
            })
        })
    }

    fn fake_list(reply: Slot) -> CoreJob {
        answering(reply, Reply::List(list()))
    }

    /// A preview naming the picks and whether they are kept, its token the
    /// same words.
    fn fake_find_check(choice: FindChoice, reply: Slot) -> CoreJob {
        let names: Vec<String> = choice.picks.iter().map(|pick| pick.name.clone()).collect();
        let token = format!("{} kept {}", names.join(" + "), choice.keep);
        answering(
            reply,
            Reply::Preview(preview(&format!("  add  {token}"), &token)),
        )
    }

    fn fake_find_write(_choice: FindChoice, consent: Consent, reply: Slot) -> CoreJob {
        let outcome = format!("wrote with {}", consent_text(&consent));
        answering(reply, Reply::Written(said(&outcome)))
    }

    fn fake_remove_check(choice: RemoveChoice, reply: Slot) -> CoreJob {
        let token = format!("{} discovery off {:?}", choice.name, choice.discovery_off);
        answering(
            reply,
            Reply::Preview(preview(&format!("  remove  {token}"), &token)),
        )
    }

    fn fake_remove_write(choice: RemoveChoice, consent: Consent, reply: Slot) -> CoreJob {
        let outcome = format!("removed {} with {}", choice.name, consent_text(&consent));
        answering(reply, Reply::Written(offered(&outcome)))
    }

    fn written_unsure(reply: Slot, outcome: &'static str) -> CoreJob {
        Box::new(move |_| {
            Box::pin(async move {
                let outcome = CoreOutcome {
                    text: NoticeText::default().peer(outcome),
                    warnings: Vec::new(),
                };
                let restart = Err(anyhow::anyhow!("no service manager").context("restart check"));
                put(&reply, Reply::Written(Written::of(outcome, restart)));
                Ok(CoreOutcome::empty())
            })
        })
    }

    fn fake_find_write_unsure(_choice: FindChoice, _consent: Consent, reply: Slot) -> CoreJob {
        written_unsure(reply, WROTE)
    }

    fn fake_remove_write_unsure(_choice: RemoveChoice, _consent: Consent, reply: Slot) -> CoreJob {
        written_unsure(reply, REMOVED)
    }

    fn fake_remove_check_last(choice: RemoveChoice, reply: Slot) -> CoreJob {
        let answer = match choice.discovery_off {
            None => Reply::Discovery(DISCOVERY.to_string()),
            Some(true) => Reply::Preview(preview(REMOVE_DISCOVERY_PREVIEW, "off")),
            Some(false) => Reply::Preview(preview(REMOVE_PREVIEW, "kept")),
        };
        answering(reply, answer)
    }

    fn consent_text(consent: &Consent) -> String {
        match consent {
            Consent::Yes => "yes".to_string(),
            Consent::Token(token) => format!("token {token}"),
        }
    }

    fn preview(text: &str, token: &str) -> Confirm {
        Confirm::Preview {
            token: token.to_string(),
            text: NoticeText::default().peer(text),
        }
    }

    fn said(outcome: &str) -> Written {
        Written {
            outcome: vec![outcome.to_string()],
            after: After::Said("Nothing changed: the mesh service already has 'A'.".to_string()),
        }
    }

    fn offered(outcome: &str) -> Written {
        let run: CoreJob = Box::new(|_| {
            Box::pin(async {
                Ok(CoreOutcome {
                    text: NoticeText::default().peer(RESTARTED),
                    warnings: Vec::new(),
                })
            })
        });
        Written {
            outcome: vec![outcome.to_string()],
            after: After::Offer(Offer {
                preview: RESTART_PREVIEW.to_string(),
                declined: DECLINED.to_string(),
                run: Some(run),
            }),
        }
    }

    fn entry(name: &str, host: &str, port: u16) -> Candidate {
        Candidate {
            name: name.to_string(),
            kind: Kind::Tcp,
            written_as: Kind::Tcp,
            network: Network::Clearnet,
            host: host.to_string(),
            port: Some(port),
            network_name: None,
            ifac: false,
            supported_here: true,
            hidden_reason: None,
        }
    }

    fn hidden(name: &str, host: &str) -> Candidate {
        Candidate {
            kind: Kind::I2p,
            written_as: Kind::I2p,
            network: Network::I2p,
            port: None,
            hidden_reason: Some(Hidden::I2p),
            ..entry(name, host, 0)
        }
    }

    /// The directory's entries as the command offers them, an I2P one
    /// among them, each way of choosing offered.
    fn list() -> FindList {
        let entries = vec![
            entry("Air Barcelona Node", "airbarcelona.strangled.net", 4242),
            entry("Arborisis Belgium", "rns.arborisis.com", 4242),
            entry("rmap.world", "rmap.world", 4242),
            entry("rns.kin.earth", "rns.kin.earth", 4242),
            entry("R-Net TCP", "istanbul.reserve.network", 9034),
            entry("noDNS1", "202.61.243.41", 4965),
            hidden(
                "I2P Node",
                "kfamlmwnlw3acqfxip4x6kt53i2tr4ksp5h4qxwvxhoq7mchpolq.b32.i2p",
            ),
        ];
        FindList {
            source: LIVE.to_string(),
            options: vec![
                PICK_FOR_ME.to_string(),
                PICK_UP_TO_THREE.to_string(),
                PICK_FROM_ALL.to_string(),
            ],
            for_me: entries[..2].to_vec(),
            entries,
        }
    }

    fn on_me(width: u16, height: u16) -> Harness {
        let mut harness = open_on(width, height, fixtures::view());
        for _ in 0..4 {
            press(&mut harness, KeyCode::Tab);
        }
        assert_eq!(state_of(&mut harness).tab, Tab::Me);
        harness
    }

    /// The find dialog over the Me tab on the fake cores, and the slot its
    /// jobs answer through.
    fn finding_at(width: u16, height: u16) -> (Harness, Slot) {
        let mut harness = on_me(width, height);
        let reply = Slot::default();
        let (open, _) = find_with(&FAKE, Arc::clone(&reply));
        state_of(&mut harness).show_modal(open, &CX);
        (harness, reply)
    }

    fn removing_at(width: u16, height: u16, name: &str) -> (Harness, Slot) {
        let mut harness = on_me(width, height);
        let reply = Slot::default();
        let (open, _) = remove_with(&FAKE, name.to_string(), Arc::clone(&reply));
        state_of(&mut harness).show_modal(open, &CX);
        (harness, reply)
    }

    /// Hands the open dialog `answer` as its running job's.
    fn answer(harness: &mut Harness, reply: &Slot, answer: Reply) {
        put(reply, answer);
        state_of(harness).on_result(finished(""));
    }

    fn finished(output: &str) -> RunResult {
        RunResult {
            output: output.to_string(),
            error: None,
            cancelled: false,
        }
    }

    fn key(harness: &mut Harness, key: PopupKey) -> PopupOutcome {
        state_of(harness).on_key(key, &CX)
    }

    fn choosing_at(width: u16, height: u16) -> (Harness, Slot) {
        let (mut harness, reply) = finding_at(width, height);
        answer(&mut harness, &reply, Reply::List(list()));
        (harness, reply)
    }

    /// The choice picking by hand, the first two entries picked and the
    /// focus on the second.
    fn picked_two_at(width: u16, height: u16) -> (Harness, Slot) {
        let (mut harness, reply) = choosing_at(width, height);
        for step in [
            PopupKey::Space,
            PopupKey::Down,
            PopupKey::Space,
            PopupKey::Down,
            PopupKey::Space,
        ] {
            key(&mut harness, step);
        }
        (harness, reply)
    }

    fn writing_at(width: u16, height: u16) -> (Harness, Slot) {
        let (mut harness, reply) = picked_two_at(width, height);
        assert!(matches!(
            key(&mut harness, PopupKey::Enter),
            PopupOutcome::Run(_)
        ));
        answer(
            &mut harness,
            &reply,
            Reply::Preview(preview(PREVIEW, "first")),
        );
        (harness, reply)
    }

    fn restarting_at(width: u16, height: u16) -> (Harness, Slot) {
        let (mut harness, reply) = writing_at(width, height);
        assert!(matches!(
            key(&mut harness, PopupKey::Act('y')),
            PopupOutcome::Run(_)
        ));
        answer(&mut harness, &reply, Reply::Written(offered(WROTE)));
        (harness, reply)
    }

    fn restarting_remove_at(width: u16, height: u16) -> (Harness, Slot) {
        let (mut harness, reply) = removing_at(width, height, "Arborisis Belgium");
        answer(
            &mut harness,
            &reply,
            Reply::Preview(preview(REMOVE_PREVIEW, "t")),
        );
        assert!(matches!(
            key(&mut harness, PopupKey::Act('y')),
            PopupOutcome::Run(_)
        ));
        answer(&mut harness, &reply, Reply::Written(offered(REMOVED)));
        (harness, reply)
    }

    /// Says yes to the open write question, runs the write the dialog asks
    /// for and hands its result back.
    async fn agreed(harness: &mut Harness) {
        let result = run(key(harness, PopupKey::Act('y'))).await;
        state_of(harness).on_result(result);
    }

    fn modal_kind(harness: &mut Harness) -> Option<Modal> {
        state_of(harness).modal.as_ref().map(|open| open.kind)
    }

    fn banner_of(harness: &mut Harness) -> Option<Banner> {
        state_of(harness).banner.clone()
    }

    /// Runs `outcome`'s core job as the area's runner does, what it prints
    /// collected into the result.
    async fn run(outcome: PopupOutcome) -> RunResult {
        let PopupOutcome::Run(PopupJob::Core(job)) = outcome else {
            panic!("no core job was asked for");
        };
        let app = AppState::test_default();
        let abort = crate::utils::create_abort_signal();
        let prompter = ScriptedPrompter::refusing();
        let (output, result) = capture_core(job(CoreCx {
            app: &app,
            abort: &abort,
            prompter: &prompter,
        }))
        .await;
        match result {
            Ok(outcome) => RunResult {
                output: output + &outcome.text.plain(),
                error: None,
                cancelled: false,
            },
            Err(err) => RunResult {
                output,
                error: Some(format!("{err:#}")),
                cancelled: false,
            },
        }
    }

    /// The whole terminal as a grid of colour tokens, drawn in the theme
    /// whose tokens are all told apart.
    fn token_screen(harness: &mut Harness) -> String {
        let theme = dark_truecolor_theme();
        harness.app.set_no_color(false);
        harness.app.set_theme(dark_truecolor_theme());
        let mut terminal = Terminal::new(TestBackend::new(120, 36)).unwrap();
        terminal.draw(|frame| harness.app.render(frame)).unwrap();
        token_grid(terminal.backend().buffer(), &theme)
    }

    /// The screen drawn at another size, as after a resize.
    fn screen_at(harness: &mut Harness, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| harness.app.render(frame)).unwrap();
        terminal.backend().to_string()
    }

    /// The text inside the box whose top border starts with `title`, row by
    /// row, from the blank by its left border to its right border.
    fn box_rows(screen: &str, title: &str) -> Vec<String> {
        let rows: Vec<Vec<char>> = screen.lines().map(|row| row.chars().collect()).collect();
        let corner: Vec<char> = format!("┌ {title}").chars().collect(); // debris-exempt: the box's drawn corner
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

    /// The box's text one space apart, so wrapped text reads whole, its
    /// rules left out.
    fn box_text(screen: &str, title: &str) -> String {
        box_rows(screen, title)
            .iter()
            .filter(|row| !row.contains(RULE))
            .flat_map(|row| {
                row.split_whitespace()
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn spaced(text: &str) -> String {
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    fn shown(rows: &[String], text: &str) -> bool {
        rows.iter().any(|row| row.contains(text))
    }

    /// `HOSTILE` shows on the screen made printable, and no control
    /// character is drawn anywhere.
    fn assert_printable(screen: &str, stage: &str) {
        assert!(screen.contains(CLEANED), "{stage}: {screen}");
        for row in screen.lines() {
            assert!(!row.chars().any(char::is_control), "{stage}: {row:?}");
        }
    }

    /// A proxy URL nothing listens on.
    fn closed_url() -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", listener.local_addr().unwrap())
    }

    #[test]
    fn the_choice_of_entries_snapshots_at_every_size() {
        for (width, height) in SIZES {
            let (mut harness, _) = picked_two_at(width, height);
            let screen = harness.draw();
            for essential in [
                Modal::NetworkFind.title(),
                "Pick public entry 3 of up to 3",
                CHOOSE_QUESTION,
                "Space pick",
                "Enter continue",
                "Esc cancel",
            ] {
                assert!(
                    screen.contains(essential),
                    "{width}x{height}: {essential} in {screen}"
                );
            }
            let rows = box_rows(&screen, Modal::NetworkFind.title());
            for marked in [
                "  ○  Pick for me: 2 entries run by different operators", // debris-exempt: the drawn radio mark
                "  ●  Let me pick 1 to 3", // debris-exempt: the drawn radio mark
                "  ■  Air Barcelona Node -- airbarcelona.strangled.net:4242", // debris-exempt: the drawn check mark
                "▸ ■  Arborisis Belgium -- rns.arborisis.com:4242", // debris-exempt: the drawn cursor and check mark
            ] {
                assert!(
                    shown(&rows, marked),
                    "{width}x{height}: {marked} in {rows:#?}"
                );
            }
            insta::assert_snapshot!(format!("network_find_choose_{width}x{height}"), screen);
            if width == 120 {
                insta::assert_snapshot!(
                    format!("network_find_choose_tokens_{width}x{height}"),
                    token_screen(&mut harness)
                );
            }
        }
    }

    #[test]
    fn the_write_question_snapshots_at_every_size() {
        for (width, height) in SIZES {
            let (mut harness, _) = writing_at(width, height);
            let screen = harness.draw();
            for essential in [
                WRITE_QUESTION,
                "Before you add a public entry:",
                "y yes",
                "n no",
                "k kept for good",
            ] {
                assert!(
                    screen.contains(essential),
                    "{width}x{height}: {essential} in {screen}"
                );
            }
            let rows = box_rows(&screen, WRITE_QUESTION);
            assert!(
                shown(&rows, " • Everyone on the public network"),
                "{rows:#?}"
            ); // debris-exempt: the drawn bullet
            insta::assert_snapshot!(format!("network_find_write_{width}x{height}"), screen);
            if width == 120 {
                insta::assert_snapshot!(
                    format!("network_find_write_tokens_{width}x{height}"),
                    token_screen(&mut harness)
                );
            }
        }
    }

    #[test]
    fn every_other_stage_keeps_its_question_and_keys_at_every_size() {
        for (width, height) in SIZES {
            let (mut harness, _) = finding_at(width, height);
            let screen = harness.draw();
            assert!(screen.contains(LOOKING_UP), "{width}x{height}: {screen}");
            insta::assert_snapshot!(format!("network_find_looking_{width}x{height}"), screen);

            let (mut harness, reply) = finding_at(width, height);
            let empty = FindList {
                options: Vec::new(),
                ..list()
            };
            answer(&mut harness, &reply, Reply::List(empty));
            let screen = harness.draw();
            for essential in [EMPTY_LIST, "Esc close"] {
                assert!(screen.contains(essential), "{width}x{height}: {screen}");
            }
            insta::assert_snapshot!(format!("network_find_empty_{width}x{height}"), screen);

            let (mut harness, _) = restarting_at(width, height);
            let screen = harness.draw();
            for essential in [RESTART_QUESTION, "y yes, restart", "n no, later"] {
                assert!(screen.contains(essential), "{width}x{height}: {screen}");
            }
            let text = box_text(&screen, RESTART_QUESTION);
            assert!(text.starts_with(&spaced(WROTE)), "{text}");
            insta::assert_snapshot!(format!("network_find_restart_{width}x{height}"), screen);

            let (mut harness, _) = removing_at(width, height, "Arborisis Belgium");
            let screen = harness.draw();
            assert!(
                screen.contains(".mesh network remove Arborisis Belgium"),
                "{width}x{height}: {screen}"
            );
            insta::assert_snapshot!(format!("network_remove_opening_{width}x{height}"), screen);

            let (mut harness, reply) = removing_at(width, height, "Arborisis Belgium");
            answer(
                &mut harness,
                &reply,
                Reply::Discovery(DISCOVERY.to_string()),
            );
            let screen = harness.draw();
            for essential in ["Enter answer", "y yes", "n no", "Esc cancel"] {
                assert!(screen.contains(essential), "{width}x{height}: {screen}");
            }
            let title = Modal::NetworkRemove.title();
            assert_eq!(box_text(&screen, title).find(&spaced(DISCOVERY)), Some(0));
            insta::assert_snapshot!(format!("network_remove_discovery_{width}x{height}"), screen);

            let (mut harness, reply) = removing_at(width, height, "Arborisis Belgium");
            answer(
                &mut harness,
                &reply,
                Reply::Preview(preview(REMOVE_PREVIEW, "t")),
            );
            let screen = harness.draw();
            for essential in [WRITE_QUESTION, "y yes", "n no"] {
                assert!(screen.contains(essential), "{width}x{height}: {screen}");
            }
            assert!(!screen.contains("k kept for good"), "{screen}");
            assert!(!screen.contains("Before you add"), "{screen}");
            insta::assert_snapshot!(format!("network_remove_write_{width}x{height}"), screen);
        }
    }

    #[test]
    fn the_lookup_line_shows_only_while_the_list_is_fetched() {
        let (mut harness, reply) = finding_at(120, 36);
        assert_eq!(modal_kind(&mut harness), Some(Modal::NetworkFind));
        put(&reply, Reply::List(list()));
        state_of(&mut harness).on_result(finished(LOOKING_UP));
        let screen = harness.draw();
        assert!(!screen.contains(LOOKING_UP), "{screen}");
        assert!(screen.contains(CHOOSE_QUESTION), "{screen}");
        assert_eq!(banner_of(&mut harness), None);
    }

    #[test]
    fn an_empty_list_says_so_and_only_esc_closes_it() {
        let (mut harness, reply) = finding_at(120, 36);
        let empty = FindList {
            options: Vec::new(),
            ..list()
        };
        answer(&mut harness, &reply, Reply::List(empty));
        for step in [
            PopupKey::Enter,
            PopupKey::Space,
            PopupKey::Act('y'),
            PopupKey::Act('c'),
        ] {
            assert!(matches!(key(&mut harness, step), PopupOutcome::None));
            assert_eq!(modal_kind(&mut harness), Some(Modal::NetworkFind));
        }
        let screen = harness.draw();
        assert!(screen.contains(EMPTY_LIST), "{screen}");
        assert!(screen.contains(LIVE), "{screen}");
        assert!(matches!(
            key(&mut harness, PopupKey::Esc),
            PopupOutcome::None
        ));
        assert_eq!(modal_kind(&mut harness), None);
        assert_eq!(banner_of(&mut harness), None);
    }

    #[test]
    fn picking_from_every_entry_is_offered_only_when_the_list_offers_it() {
        let (mut harness, _) = choosing_at(120, 36);
        assert!(harness.draw().contains(PICK_FROM_ALL));

        let (mut harness, reply) = finding_at(120, 36);
        let shown_only = FindList {
            options: vec![PICK_FOR_ME.to_string(), PICK_UP_TO_THREE.to_string()],
            ..list()
        };
        answer(&mut harness, &reply, Reply::List(shown_only));
        let screen = harness.draw();
        assert!(!screen.contains(PICK_FROM_ALL), "{screen}");
        assert!(screen.contains(PICK_UP_TO_THREE), "{screen}");
    }

    #[test]
    fn the_hidden_entries_are_offered_only_by_the_way_that_offers_every_entry() {
        let (mut harness, _) = choosing_at(120, 36);
        key(&mut harness, PopupKey::Space);
        assert!(!harness.draw().contains("I2P Node"));
        key(&mut harness, PopupKey::Space);
        let screen = harness.draw();
        let rows = box_rows(&screen, Modal::NetworkFind.title());
        assert!(
            shown(
                &rows,
                "I2P Node -- kfamlmwnlw3acqfxip4x6kt53i2tr4ksp5h4qxwvxhoq7mchpolq.b32.i2p (I2P)"
            ),
            "{rows:#?}"
        );
    }

    #[tokio::test]
    async fn a_fourth_pick_is_ignored() {
        let (mut harness, reply) = picked_two_at(120, 36);
        for _ in 0..2 {
            key(&mut harness, PopupKey::Down);
            key(&mut harness, PopupKey::Space);
        }
        let screen = harness.draw();
        let rows = box_rows(&screen, Modal::NetworkFind.title());
        assert!(
            shown(&rows, "  ■  rmap.world -- rmap.world:4242"), // debris-exempt: the drawn check mark
            "{rows:#?}"
        );
        assert!(
            shown(&rows, "▸ □  rns.kin.earth -- rns.kin.earth:4242"), // debris-exempt: the drawn cursor and check mark
            "{rows:#?}"
        );
        assert!(
            screen.contains("Pick public entry 3 of up to 3"),
            "{screen}"
        );
        let result = run(key(&mut harness, PopupKey::Enter)).await;
        let Some(Reply::Preview(confirm)) = reply.lock().take() else {
            panic!("the picks reached no preview: {:?}", result.error);
        };
        assert_eq!(
            confirm.text().plain(),
            "  add  Air Barcelona Node + Arborisis Belgium + rmap.world kept false"
        );
    }

    #[test]
    fn entries_drawn_alike_are_picked_by_their_own_checkbox() {
        let twin = entry("Twin", "twin.example", 4242);
        let entries = vec![
            twin.clone(),
            Candidate {
                network_name: Some("second".to_string()),
                ..twin
            },
        ];
        let mut choose = Choose::new(FindList {
            for_me: entries[..1].to_vec(),
            entries,
            ..list()
        });
        for step in [
            PopupKey::Space,
            PopupKey::Down,
            PopupKey::Down,
            PopupKey::Space,
        ] {
            choose.handle(step);
        }
        assert_eq!(choose.dialog.state.checks(), vec![false, true]);
        let picks = choose.picks();
        assert_eq!(picks.len(), 1);
        assert_eq!(picks[0].network_name.as_deref(), Some("second"));
    }

    #[tokio::test]
    async fn enter_goes_on_only_with_picks_or_when_the_entries_are_picked_for_the_human() {
        let (mut harness, _) = choosing_at(120, 36);
        key(&mut harness, PopupKey::Space);
        assert!(matches!(
            key(&mut harness, PopupKey::Enter),
            PopupOutcome::None
        ));
        assert!(harness.draw().contains("Enter continue"));

        let (mut harness, reply) = choosing_at(120, 36);
        run(key(&mut harness, PopupKey::Enter)).await;
        assert_eq!(modal_kind(&mut harness), Some(Modal::NetworkFind));
        let Some(Reply::Preview(confirm)) = reply.lock().take() else {
            panic!("picking for the human reached no preview");
        };
        assert_eq!(
            confirm.text().plain(),
            "  add  Air Barcelona Node + Arborisis Belgium kept false"
        );
    }

    #[test]
    fn the_title_counts_the_next_pick_as_the_prompt_does() {
        let (mut harness, _) = choosing_at(120, 36);
        assert!(!harness.draw().contains(&pick_question(1)));
        key(&mut harness, PopupKey::Space);
        assert!(harness.draw().contains(&pick_question(1)));
        key(&mut harness, PopupKey::Down);
        key(&mut harness, PopupKey::Space);
        assert!(harness.draw().contains(&pick_question(2)));
        key(&mut harness, PopupKey::Space);
        assert!(harness.draw().contains(&pick_question(1)));
    }

    #[test]
    fn a_directory_that_did_not_answer_is_named_in_full_at_every_size() {
        for (width, height) in SIZES {
            let (mut harness, reply) = finding_at(width, height);
            let bundled = FindList {
                source: BUNDLED.to_string(),
                ..list()
            };
            answer(&mut harness, &reply, Reply::List(bundled));
            let screen = harness.draw();
            let text = box_text(&screen, Modal::NetworkFind.title());
            // A row may break inside the URL, so the text is compared without its blanks.
            let unspaced = |text: &str| text.split_whitespace().collect::<String>();
            assert!(
                unspaced(&text).starts_with(&unspaced(BUNDLED)),
                "{width}x{height}: {text}"
            );
            assert!(text.contains(CHOOSE_QUESTION), "{width}x{height}: {text}");
            assert!(screen.contains("Esc cancel"), "{width}x{height}: {screen}");
        }
    }

    #[test]
    fn c_puts_the_find_line_in_the_composer() {
        let (mut harness, _) = choosing_at(120, 36);
        match key(&mut harness, PopupKey::Act('c')) {
            PopupOutcome::ToComposer(line) => assert_eq!(line, command_line(FIND_LINE)),
            _ => panic!("c sent nothing to the composer"),
        }
        assert_eq!(modal_kind(&mut harness), None);
    }

    #[test]
    fn the_command_lines_are_mesh_verbs() {
        for line in [FIND_LINE, REMOVE_LINE] {
            assert!(
                COMMANDS
                    .iter()
                    .any(|verb| line == format!(".mesh {} {}", verb.group, verb.verb)),
                "no verb runs {line}"
            );
        }
    }

    #[test]
    fn a_refusal_ends_the_find_on_the_status_line() {
        let refusal = "Nothing was changed: noDNS1 (10.0.0.4) points to a private or local address now, so Coyote will not add it. Pick another entry.";
        let (mut harness, reply) = picked_two_at(120, 36);
        key(&mut harness, PopupKey::Enter);
        answer(
            &mut harness,
            &reply,
            Reply::Settled(vec![refusal.to_string()]),
        );
        assert_eq!(modal_kind(&mut harness), None);
        assert_eq!(
            banner_of(&mut harness),
            Some(Banner {
                kind: BannerKind::Warn,
                paragraphs: vec![refusal.to_string()],
            })
        );
    }

    #[test]
    fn no_or_esc_changes_nothing() {
        let nothing = Some(Banner {
            kind: BannerKind::Ok,
            paragraphs: vec![NOTHING_CHANGED.to_string()],
        });
        for step in [PopupKey::Act('n'), PopupKey::Esc] {
            let (mut harness, _) = writing_at(120, 36);
            assert!(matches!(key(&mut harness, step), PopupOutcome::None));
            assert_eq!(modal_kind(&mut harness), None);
            assert_eq!(banner_of(&mut harness), nothing);
        }
        let (mut harness, _) = choosing_at(120, 36);
        key(&mut harness, PopupKey::Esc);
        assert_eq!(modal_kind(&mut harness), None);
        assert_eq!(banner_of(&mut harness), nothing);
    }

    #[tokio::test]
    async fn k_asks_again_kept_for_good_and_yes_writes_with_that_previews_token() {
        let (mut harness, reply) = writing_at(120, 36);
        assert_eq!(state_of(&mut harness).pane(), PopupPane::Page);
        let result = run(key(&mut harness, PopupKey::Act('k'))).await;
        state_of(&mut harness).on_result(result);
        let screen = harness.draw();
        let token = "Air Barcelona Node + Arborisis Belgium kept true";
        assert!(screen.contains(token), "{screen}");
        assert!(!screen.contains("k kept for good"), "{screen}");
        assert!(matches!(
            key(&mut harness, PopupKey::Act('k')),
            PopupOutcome::None
        ));

        let result = run(key(&mut harness, PopupKey::Act('y'))).await;
        state_of(&mut harness).on_result(result);
        assert_eq!(modal_kind(&mut harness), None);
        let banner = banner_of(&mut harness).unwrap();
        assert_eq!(banner.kind, BannerKind::Ok);
        assert_eq!(banner.paragraphs[0], format!("wrote with token {token}"));
        assert!(reply.lock().is_none());
    }

    #[test]
    fn a_write_the_core_refuses_as_stale_closes_on_its_error() {
        let stale = "The mesh service config changed while the question was open; nothing was changed. Run `.mesh network find` again.";
        let (mut harness, _) = writing_at(120, 36);
        key(&mut harness, PopupKey::Act('y'));
        state_of(&mut harness).on_result(RunResult {
            output: String::new(),
            error: Some(stale.to_string()),
            cancelled: false,
        });
        assert_eq!(modal_kind(&mut harness), None);
        let banner = banner_of(&mut harness).unwrap();
        assert_eq!(banner.kind, BannerKind::Error);
        assert_eq!(banner.paragraphs, [stale]);
    }

    #[test]
    fn a_remove_the_core_refuses_as_stale_closes_on_its_error() {
        let stale = "The mesh service config changed while the question was open; nothing was changed. Run `.mesh network remove` again.";
        let (mut harness, reply) = removing_at(120, 36, "Arborisis Belgium");
        answer(
            &mut harness,
            &reply,
            Reply::Preview(preview(REMOVE_PREVIEW, "remove token")),
        );
        key(&mut harness, PopupKey::Act('y'));
        state_of(&mut harness).on_result(RunResult {
            output: String::new(),
            error: Some(stale.to_string()),
            cancelled: false,
        });
        assert_eq!(modal_kind(&mut harness), None);
        let banner = banner_of(&mut harness).unwrap();
        assert_eq!(banner.kind, BannerKind::Error);
        assert_eq!(banner.paragraphs, [stale]);
    }

    #[test]
    fn the_restart_is_offered_exactly_when_the_command_offers_it() {
        let (mut harness, _) = restarting_at(120, 36);
        let screen = harness.draw();
        let text = box_text(&screen, RESTART_QUESTION);
        assert_eq!(
            text,
            format!("{} {}", spaced(WROTE), spaced(RESTART_PREVIEW))
        );

        let (mut harness, reply) = writing_at(120, 36);
        key(&mut harness, PopupKey::Act('y'));
        answer(&mut harness, &reply, Reply::Written(said(WROTE)));
        assert_eq!(modal_kind(&mut harness), None);
        assert_eq!(
            banner_of(&mut harness).unwrap().paragraphs,
            [WROTE, "Nothing changed: the mesh service already has 'A'."]
        );
    }

    #[tokio::test]
    async fn yes_runs_the_offered_restart_and_no_says_the_change_waits() {
        let (mut harness, _) = restarting_at(120, 36);
        let result = run(key(&mut harness, PopupKey::Act('y'))).await;
        assert_eq!(modal_kind(&mut harness), Some(Modal::NetworkFind));
        assert!(harness.draw().contains(RESTART_QUESTION));
        state_of(&mut harness).on_result(result);
        assert_eq!(modal_kind(&mut harness), None);
        assert_eq!(
            banner_of(&mut harness).unwrap().paragraphs,
            [WROTE, RESTARTED]
        );

        let (mut harness, _) = restarting_at(120, 36);
        key(&mut harness, PopupKey::Act('n'));
        assert_eq!(modal_kind(&mut harness), None);
        let banner = banner_of(&mut harness).unwrap();
        assert_eq!(banner.kind, BannerKind::Warn);
        let mut expected = vec![WROTE];
        expected.extend(DECLINED.lines());
        assert_eq!(banner.paragraphs, expected);
    }

    #[test]
    fn a_restart_check_that_failed_keeps_the_written_outcome() {
        let (mut harness, reply) = writing_at(120, 36);
        key(&mut harness, PopupKey::Act('y'));
        let failed = Written {
            outcome: vec![WROTE.to_string()],
            after: After::Failed("systemctl did not answer".to_string()),
        };
        answer(&mut harness, &reply, Reply::Written(failed));
        let banner = banner_of(&mut harness).unwrap();
        assert_eq!(banner.kind, BannerKind::Warn);
        assert_eq!(banner.paragraphs, [WROTE, "systemctl did not answer"]);
    }

    #[tokio::test]
    async fn a_find_write_whose_restart_check_failed_keeps_its_outcome_with_the_error() {
        let mut harness = on_me(120, 36);
        let reply = Slot::default();
        let (open, _) = find_with(&UNSURE, Arc::clone(&reply));
        state_of(&mut harness).show_modal(open, &CX);
        answer(&mut harness, &reply, Reply::List(list()));
        let check = run(key(&mut harness, PopupKey::Enter)).await;
        state_of(&mut harness).on_result(check);
        agreed(&mut harness).await;
        assert_eq!(modal_kind(&mut harness), None);
        let banner = banner_of(&mut harness).unwrap();
        assert_eq!(banner.kind, BannerKind::Warn);
        assert_eq!(
            banner.paragraphs,
            [WROTE, "restart check: no service manager"]
        );
    }

    #[tokio::test]
    async fn a_remove_write_whose_restart_check_failed_keeps_its_outcome_with_the_error() {
        let mut harness = on_me(120, 36);
        let reply = Slot::default();
        let (open, _) = remove_with(&UNSURE, "Arborisis Belgium".to_string(), Arc::clone(&reply));
        state_of(&mut harness).show_modal(open, &CX);
        answer(
            &mut harness,
            &reply,
            Reply::Preview(preview(REMOVE_PREVIEW, "t")),
        );
        agreed(&mut harness).await;
        assert_eq!(modal_kind(&mut harness), None);
        let banner = banner_of(&mut harness).unwrap();
        assert_eq!(banner.kind, BannerKind::Warn);
        assert_eq!(
            banner.paragraphs,
            [REMOVED, "restart check: no service manager"]
        );
    }

    #[test]
    fn the_restart_result_follows_the_outcome_lines_in_both_flows() {
        let cases = [
            (RESTARTED, None, false, BannerKind::Ok, vec![RESTARTED]),
            (
                "",
                Some("systemctl exited 1"),
                false,
                BannerKind::Warn,
                vec!["systemctl exited 1"],
            ),
            ("", None, true, BannerKind::Warn, vec!["Cancelled"]),
            ("", None, false, BannerKind::Ok, vec![]),
        ];
        let flows = [
            (restarting_at as fn(_, _) -> _, WROTE),
            (restarting_remove_at, REMOVED),
        ];
        for (output, error, cancelled, kind, result_lines) in cases {
            for (restarting, outcome) in flows {
                let (mut harness, _) = restarting(120, 36);
                key(&mut harness, PopupKey::Act('y'));
                state_of(&mut harness).on_result(RunResult {
                    output: output.to_string(),
                    error: error.map(str::to_string),
                    cancelled,
                });
                assert_eq!(modal_kind(&mut harness), None);
                let banner = banner_of(&mut harness).unwrap();
                let mut expected = vec![outcome];
                expected.extend(&result_lines);
                assert_eq!(banner.kind, kind, "{outcome}: {error:?} {cancelled}");
                assert_eq!(banner.paragraphs, expected, "{outcome}: {error:?}");
            }
        }
    }

    #[test]
    fn the_remove_restart_offer_snapshots_at_every_size() {
        for (width, height) in SIZES {
            let (mut harness, _) = restarting_remove_at(width, height);
            let screen = harness.draw();
            for essential in [RESTART_QUESTION, "y yes, restart", "n no, later"] {
                assert!(screen.contains(essential), "{width}x{height}: {screen}");
            }
            let text = box_text(&screen, RESTART_QUESTION);
            assert!(text.starts_with(&spaced(REMOVED)), "{text}");
            insta::assert_snapshot!(format!("network_remove_restart_{width}x{height}"), screen);
        }
    }

    #[tokio::test]
    async fn the_remove_preview_shows_the_discovery_row_only_after_a_yes() {
        let row = spaced("set discover_interfaces = no (now: Yes)");
        for (steps, turned_off) in [
            (vec![PopupKey::Enter], true),
            (vec![PopupKey::Act('n')], false),
        ] {
            let mut harness = on_me(120, 36);
            let (open, job) = remove_with(&LAST, "Arborisis Belgium".to_string(), Slot::default());
            state_of(&mut harness).show_modal(open, &CX);
            let asked = run(job).await;
            state_of(&mut harness).on_result(asked);
            let mut outcome = PopupOutcome::None;
            for step in steps {
                outcome = key(&mut harness, step);
            }
            let previewed = run(outcome).await;
            state_of(&mut harness).on_result(previewed);
            let screen = harness.draw();
            let text = box_text(&screen, WRITE_QUESTION);
            assert_eq!(text.contains(&row), turned_off, "{text}");
            assert!(text.contains("remove Arborisis Belgium"), "{text}");
            if turned_off {
                insta::assert_snapshot!("network_remove_write_discovery_off_120x36", screen);
            }
        }
    }

    #[test]
    fn every_key_waits_while_a_job_runs() {
        let (mut harness, _) = picked_two_at(120, 36);
        key(&mut harness, PopupKey::Enter);
        let screen = harness.draw();
        assert!(!screen.contains("Esc cancel"), "{screen}");
        for step in [
            PopupKey::Esc,
            PopupKey::Enter,
            PopupKey::Space,
            PopupKey::Act('c'),
        ] {
            assert!(matches!(key(&mut harness, step), PopupOutcome::None));
        }
        assert_eq!(modal_kind(&mut harness), Some(Modal::NetworkFind));
        assert_eq!(banner_of(&mut harness), None);
    }

    #[test]
    fn a_resize_keeps_the_scroll_in_range() {
        let (mut harness, _) = writing_at(80, 24);
        for _ in 0..40 {
            key(&mut harness, PopupKey::Down);
        }
        let narrow = harness.draw();
        assert!(!narrow.contains("Before you add"), "{narrow}");
        assert!(narrow.contains("config.bak"), "{narrow}");
        let wide = screen_at(&mut harness, 160, 48);
        assert!(wide.contains("Before you add"), "{wide}");
        assert!(wide.contains("config.bak"), "{wide}");
        let narrow = harness.draw();
        assert!(narrow.contains("Before you add"), "{narrow}");
        key(&mut harness, PopupKey::Down);
        assert!(!harness.draw().contains("Before you add"));
        key(&mut harness, PopupKey::Up);
        assert!(harness.draw().contains("Before you add"));
    }

    #[test]
    fn peer_text_is_drawn_printable() {
        let (mut harness, reply) = finding_at(120, 36);
        let mut named = list();
        named.entries[0].name = "Air\u{1b}[2J\tNode".to_string();
        answer(&mut harness, &reply, Reply::List(named));
        key(&mut harness, PopupKey::Space);
        let screen = harness.draw();
        assert!(screen.contains("Air[2J Node -- airbarcelona"), "{screen}");
        assert!(!screen.contains('\u{1b}'), "{screen}");
    }

    #[test]
    fn a_name_coyote_did_not_add_is_refused_on_the_status_line() {
        let refusal = "Nothing was changed: Coyote added no public entry named 'Nope'. `.mesh network list` shows the ones it added.";
        let (mut harness, reply) = removing_at(120, 36, "Nope");
        assert_eq!(modal_kind(&mut harness), Some(Modal::NetworkRemove));
        answer(
            &mut harness,
            &reply,
            Reply::Settled(vec![refusal.to_string()]),
        );
        assert_eq!(modal_kind(&mut harness), None);
        assert_eq!(banner_of(&mut harness).unwrap().paragraphs, [refusal]);
    }

    #[tokio::test]
    async fn the_discovery_question_opens_on_yes_and_its_answer_reaches_the_second_confirm() {
        for (steps, off) in [
            (vec![PopupKey::Enter], "Some(true)"),
            (vec![PopupKey::Down, PopupKey::Enter], "Some(false)"),
            (vec![PopupKey::Act('n')], "Some(false)"),
        ] {
            let (mut harness, reply) = removing_at(120, 36, "Arborisis Belgium");
            answer(
                &mut harness,
                &reply,
                Reply::Discovery(DISCOVERY.to_string()),
            );
            let rows = box_rows(&harness.draw(), Modal::NetworkRemove.title());
            assert!(shown(&rows, "▸ ●  Yes"), "{rows:#?}"); // debris-exempt: the drawn marks
            let mut outcome = PopupOutcome::None;
            for step in steps {
                outcome = key(&mut harness, step);
            }
            let result = run(outcome).await;
            state_of(&mut harness).on_result(result);
            let screen = harness.draw();
            let token = format!("Arborisis Belgium discovery off {off}");
            assert!(screen.contains(&token), "{screen}");
            let result = run(key(&mut harness, PopupKey::Act('y'))).await;
            state_of(&mut harness).on_result(result);
            let screen = harness.draw();
            let removed = format!("removed Arborisis Belgium with token {token}");
            assert!(
                box_text(&screen, RESTART_QUESTION).starts_with(&removed),
                "{screen}"
            );
        }
    }

    #[test]
    fn no_or_esc_on_the_discovery_question_changes_nothing() {
        let (mut harness, reply) = removing_at(120, 36, "Arborisis Belgium");
        answer(
            &mut harness,
            &reply,
            Reply::Discovery(DISCOVERY.to_string()),
        );
        key(&mut harness, PopupKey::Esc);
        assert_eq!(modal_kind(&mut harness), None);
        assert_eq!(
            banner_of(&mut harness).unwrap().paragraphs,
            [NOTHING_CHANGED]
        );
    }

    #[tokio::test]
    #[serial]
    async fn a_find_runs_its_core_printing_nothing_and_its_failure_reaches_the_status_line() {
        let _capture = capture::install();
        let mut harness = on_me(120, 36);
        let (open, job) = open_find();
        state_of(&mut harness).show_modal(open, &CX);
        let result = run(job).await;
        assert!(result.error.is_some(), "{}", result.output);
        state_of(&mut harness).on_result(result);
        assert_eq!(modal_kind(&mut harness), None);
        let banner = banner_of(&mut harness).unwrap();
        assert_eq!(banner.kind, BannerKind::Error);
        assert!(
            banner.paragraphs[0].contains("mesh service config"),
            "{banner:?}"
        );
        assert!(capture::stdout_lines().is_empty());
    }

    #[tokio::test]
    #[serial]
    async fn a_remove_runs_its_core_printing_nothing_and_its_failure_reaches_the_status_line() {
        let _capture = capture::install();
        let mut harness = on_me(120, 36);
        let (open, job) = open_remove("Arborisis Belgium".to_string());
        state_of(&mut harness).show_modal(open, &CX);
        let result = run(job).await;
        assert!(result.error.is_some(), "{}", result.output);
        state_of(&mut harness).on_result(result);
        assert_eq!(modal_kind(&mut harness), None);
        let banner = banner_of(&mut harness).unwrap();
        assert_eq!(banner.kind, BannerKind::Error);
        assert!(
            banner.paragraphs[0].contains("mesh service config"),
            "{banner:?}"
        );
        assert!(capture::stdout_lines().is_empty());
    }

    /// The real lookup, the config found in a directory of the test's own
    /// and the directory unreachable through a proxy nothing listens on, so
    /// the list shipped with Coyote answers without the network.
    #[tokio::test]
    #[serial]
    async fn the_lookup_line_goes_to_the_job_output_not_the_terminal() {
        let _capture = capture::install();
        let dir = std::env::temp_dir().join(format!(
            "coyote-network-find-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config"), TEMPLATE).unwrap();
        let closed = closed_url();
        let _env: Vec<EnvVarGuard> = PROXY_ENVS
            .iter()
            .map(|name| EnvVarGuard::set(*name, &closed))
            .chain([
                EnvVarGuard::set(RNSD_CONFIG_DIR_ENV, &dir),
                EnvVarGuard::set("NO_PROXY", "127.0.0.1,localhost"),
                EnvVarGuard::set("no_proxy", "127.0.0.1,localhost"),
            ])
            .collect();
        let mut harness = on_me(120, 36);
        let (open, job) = open_find();
        state_of(&mut harness).show_modal(open, &CX);
        let result = run(job).await;
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(result.error, None, "{}", result.output);
        assert!(result.output.contains(LOOKING_UP), "{}", result.output);
        assert!(capture::stdout_lines().is_empty());
        state_of(&mut harness).on_result(result);
        let screen = harness.draw();
        assert!(screen.contains(CHOOSE_QUESTION), "{screen}");
        assert!(!screen.contains(LOOKING_UP), "{screen}");
        assert!(screen.contains("did not answer"), "{screen}");
    }

    #[test]
    fn control_characters_in_peer_text_reach_no_stage() {
        let (mut harness, reply) = finding_at(120, 36);
        let mut named = list();
        named.source = format!("Source {HOSTILE}");
        named.entries[0].name = HOSTILE.to_string();
        answer(&mut harness, &reply, Reply::List(named));
        key(&mut harness, PopupKey::Space);
        let screen = harness.draw();
        assert_printable(&screen, "choose");
        assert!(screen.contains("Source Evil[31m Name Tail"), "{screen}");
        assert!(
            screen.contains("Evil[31m Name Tail -- airbarcelona"),
            "{screen}"
        );

        let text = format!("Coyote will change the config:\n  add  {HOSTILE}");
        answer(&mut harness, &reply, Reply::Preview(preview(&text, "t")));
        assert_printable(&harness.draw(), "write");

        let written = Written {
            outcome: vec![format!("Wrote {HOSTILE}")],
            after: After::Offer(Offer {
                preview: format!("Restart for {HOSTILE}"),
                declined: format!("Declined {HOSTILE}"),
                run: None,
            }),
        };
        answer(&mut harness, &reply, Reply::Written(written));
        assert_printable(&harness.draw(), "restart");
        key(&mut harness, PopupKey::Act('n'));
        assert_eq!(modal_kind(&mut harness), None);
        let banner = banner_of(&mut harness).unwrap();
        assert!(
            banner.paragraphs.iter().any(|line| line.contains(CLEANED)),
            "{banner:?}"
        );
        for line in &banner.paragraphs {
            assert!(!line.chars().any(char::is_control), "{line:?}");
        }
        for row in harness.draw().lines() {
            assert!(!row.chars().any(char::is_control), "banner: {row:?}");
        }

        let (mut harness, reply) = removing_at(120, 36, HOSTILE);
        let screen = harness.draw();
        assert_printable(&screen, "opening");
        assert!(
            screen.contains(".mesh network remove Evil[31m Name Tail"),
            "{screen}"
        );
        let question = format!("'{HOSTILE}' is the last public entry Coyote added.");
        answer(&mut harness, &reply, Reply::Discovery(question));
        assert_printable(&harness.draw(), "discovery");
    }

    #[tokio::test]
    async fn a_resize_keeps_the_picks_the_way_and_the_focus_of_the_choice() {
        let (mut harness, reply) = picked_two_at(80, 24);
        key(&mut harness, PopupKey::Up);
        key(&mut harness, PopupKey::Up);
        key(&mut harness, PopupKey::Right);
        for _ in 0..7 {
            key(&mut harness, PopupKey::Down);
        }
        let title = Modal::NetworkFind.title();
        for (width, height) in RESIZES {
            let screen = screen_at(&mut harness, width, height);
            let rows = box_rows(&screen, title);
            assert!(
                shown(&rows, "▸ □  I2P Node"), // debris-exempt: the drawn cursor and check mark
                "{width}x{height}: {rows:#?}"
            );
            assert!(
                screen.contains("Pick public entry 3 of up to 3"),
                "{width}x{height}: {screen}"
            );
            if height > 24 {
                for marked in [
                    "  ●  Let me pick from all", // debris-exempt: the drawn radio mark
                    "  ■  Air Barcelona Node",   // debris-exempt: the drawn check mark
                    "  ■  Arborisis Belgium",    // debris-exempt: the drawn check mark
                ] {
                    assert!(shown(&rows, marked), "{width}x{height}: {rows:#?}");
                }
            }
        }
        key(&mut harness, PopupKey::Up);
        let rows = box_rows(&harness.draw(), title);
        assert!(shown(&rows, "▸ □  noDNS1"), "{rows:#?}"); // debris-exempt: the drawn cursor and check mark
        let result = run(key(&mut harness, PopupKey::Enter)).await;
        let Some(Reply::Preview(confirm)) = reply.lock().take() else {
            panic!("the picks reached no preview: {:?}", result.error);
        };
        assert_eq!(
            confirm.text().plain(),
            "  add  Air Barcelona Node + Arborisis Belgium kept false"
        );
    }

    #[tokio::test]
    async fn a_resize_keeps_the_discovery_answer() {
        let (mut harness, reply) = removing_at(80, 24, "Arborisis Belgium");
        answer(
            &mut harness,
            &reply,
            Reply::Discovery(DISCOVERY.to_string()),
        );
        key(&mut harness, PopupKey::Down);
        let title = Modal::NetworkRemove.title();
        for (width, height) in RESIZES {
            let rows = box_rows(&screen_at(&mut harness, width, height), title);
            assert!(shown(&rows, "▸ ●  No"), "{width}x{height}: {rows:#?}"); // debris-exempt: the drawn marks
            assert!(shown(&rows, "  ○  Yes"), "{width}x{height}: {rows:#?}"); // debris-exempt: the drawn mark
        }
        let result = run(key(&mut harness, PopupKey::Enter)).await;
        state_of(&mut harness).on_result(result);
        let screen = harness.draw();
        assert!(
            screen.contains("Arborisis Belgium discovery off Some(false)"),
            "{screen}"
        );
    }
}
