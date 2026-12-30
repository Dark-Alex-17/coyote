//! The full-screen UI. One loop on the main task owns the terminal and the
//! `RequestContext` while idle; a submitted line moves the context into a
//! spawned work task that runs the same REPL command path the line editor
//! would, and everything the turn says comes back through `UiMsg`s. The
//! transcript is redrawn from its sources on every frame, so a resize is
//! just another frame. A `!cmd` passthrough or an editor borrows the
//! terminal: the loop leaves the screen and runs the job synchronously on
//! its own thread, so nothing is drawn until the job returns.
//! The roster (Alt+T) and the pager (Ctrl+T) act through a control context,
//! a fork of the context taken each time it comes back idle: it shares
//! the supervisor, the escalation queue and the child session root with
//! the context a turn has, so a task can be cancelled or a question
//! answered mid-turn. It never runs a turn.

mod bottom_pane;
mod cells;
mod child_live;
mod command_hints;
mod command_timing;
mod composer;
mod composer_markdown;
mod context;
mod control;
mod debug_timing;
mod events;
mod fold;
mod help;
mod history;
mod idle_target;
mod keys;
mod lend;
mod mesh_host;
mod mesh_log;
mod modal;
mod notice_center;
mod notices;
mod pager;
mod popups;
mod queued;
mod redirect;
mod render;
mod rewind;
mod rich;
mod roster;
mod run_loop;
mod run_now;
mod runs;
mod selection;
mod sink;
mod terminal;
mod theme;
mod thread_tree;
mod threads;
mod throbber;
mod todo;
mod transcript;

use crate::config::child_sessions::ChildSessionRoot;
use crate::config::notices::{Notice, NoticeChange, NoticeSource, NoticeStore};
use crate::config::todo::TodoList;
use crate::config::{
    AppConfig, CommandPrefix, RequestContext, RunNotifications, jobs_enabled,
    vision_unsupported_message,
};
use crate::events::NoticeKind;
use crate::function::agents::CANCEL_CLEANUP_WAIT;
use crate::function::jobs::JOB_KILL_GRACE;
use crate::hooks::HookEvent;
use crate::mesh::MeshSlot;
use crate::prompt::{PromptAction, PromptAnswer, PromptMemory, PromptRequest};
use crate::repl::{
    PasteOutcome, PreparedPaste, is_command, place_prepared_paste, recorded_placeholder_indices,
};
use crate::runs::model::RunRecord;
use anyhow::Result;
use bottom_pane::{
    ArgumentSource, MeshArgumentCache, PaletteSnapshot, PaletteState, PaletteView, RewindTarget,
    RewindView, SearchState, SearchView, View,
};
use cells::{AgentStatus, Cell, JobStatus, LineCache, TaskRow, elapsed_text};
use child_live::{ChildLive, ChildThread, ToolEnd};
use command_timing::Timing;
use composer::Composer;
use context::{CtxSnapshot, SAVED_SESSION_LINE, divider_text};
use control::{ControlRequest, PopupLoads, cancel_report, is_plain_session_id};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
pub(crate) use debug_timing::job_kill_grace;
use events::{Clock, FrameScheduler, TermInput};
use help::Help;
use history::ComposerHistory;
use keys::{
    Action, KeyContext, Layer, NoticeFocus, OverlayKind, PagerMode, PopupKind, PopupPane, ViMode,
};
#[cfg(test)]
pub(crate) use lend::OwnerGuard;
use lend::{Owner, owner};
pub(crate) use lend::{
    TtyHandles, ensure_terminal_lendable, lend_terminal, notice, request_copy, show_history,
    table_width,
};
use modal::{PendingPrompt, PromptModal};
use notice_center::{NoticeCenter, NoticeCenterView, NoticeList};
use notices::{Notices, TOAST_MIN_COLUMNS, cut};
use pager::{Pager, PagerView, text_area};
use popups::run::{PopupJob, PopupQuestion, PopupRun, RunId, stay_blocked};
use popups::{OpenOpts, Popup, PopupCx, PopupId, PopupKey, PopupOutcome, RunResult};
use queued::{QueuedLine, QueuedPreview, remove_sent};
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Widget, Wrap};
use ratatui_textarea::TextArea;
pub(crate) use redirect::{CAPTURE_LIMIT, output_captured};
use render::Renderer;
pub(crate) use render::plain_text;
use rewind::{opens_exchange, rewind_barrier};
use roster::{RosterPopup, RosterRow, RosterSources, RosterState};
pub use run_loop::{ensure_tty, run};
use runs::{RunsOutcome, RunsScreen, RunsView};
use selection::{Pos, Region, Release, SelectionState};
use sink::{AgentOutcome, LendJob, UiMsg};
use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use theme::{ChromeKind, DIM, Theme, chrome_style, composer_state};
use threads::{Threads, ThreadsPopup};
use throbber::{THROBBER_INTERVAL, Tick};
use todo::{TodoPanel, TodoPopup};
use tokio::task::JoinSet;
use transcript::{Transcript, WHEEL_LINES};
use unicode_width::UnicodeWidthStr;

pub(crate) fn active() -> bool {
    matches!(owner(), Owner::Tui(_))
}

/// How long the composer must have been untouched before a bare hotkey
/// counts as a modal answer, so a keystroke meant for the composer never
/// confirms a prompt that appeared under it.
const HOTKEY_IDLE: Duration = Duration::from_secs(1);
/// How long the exit work waits for the roster's and the pager's control
/// tasks before it takes the context; those still running are aborted.
/// A roster cancel of an agent waits up to `CANCEL_CLEANUP_WAIT` for the
/// agent to join and one of a job sits through up to two `JOB_KILL_GRACE`
/// joins, so this outlasts the longer rather than abort that wait.
const CONTROL_TASK_WAIT: Duration = longer(CANCEL_CLEANUP_WAIT, JOB_KILL_GRACE.saturating_mul(2))
    .saturating_add(Duration::from_secs(1));
const _: () = assert!(
    CONTROL_TASK_WAIT.as_nanos() > CANCEL_CLEANUP_WAIT.as_nanos()
        && CONTROL_TASK_WAIT.as_nanos() > JOB_KILL_GRACE.saturating_mul(2).as_nanos()
);

/// `Ord::max` for a const context.
const fn longer(a: Duration, b: Duration) -> Duration {
    if a.as_nanos() >= b.as_nanos() { a } else { b }
}

const TOOL_OUTPUT_TAIL: usize = 20;

/// The lines `output` prints, a final line break not starting another;
/// a `!` row whose output has more than `TOOL_OUTPUT_TAIL` of them folds
/// to its tail.
fn printed_lines(output: &str) -> usize {
    let output = output.trim_end_matches(['\n', '\r']);
    if output.is_empty() {
        0
    } else {
        output.matches('\n').count() + 1
    }
}

/// Most bytes of one call's output kept for the pager; past it the
/// oldest go and the pager says how many.
const FULL_OUTPUT_LIMIT: usize = 4 * 1024 * 1024;
/// Most bytes of whole output kept over all calls; past it the oldest
/// calls' whole output goes first.
const FULL_OUTPUT_BUDGET: usize = 32 * 1024 * 1024;
/// Most text one cell of late command output holds; a leftover child that
/// keeps writing sees its oldest lines dropped rather than the transcript grow.
const LATE_OUTPUT_LIMIT: usize = 64 * 1024;
/// Transcript rows a modal's question may not take from the frame, so the
/// narration being approved stays in view above it. A question that still
/// does not fit is clipped with a marker and cannot be approved until the
/// terminal is tall enough.
const TRANSCRIPT_MIN_ROWS: u16 = 4;
/// Rows of the frame drawn whatever else shows: the status row, the
/// footer and the rule over the status row. The rule yields its row only
/// on a frame with no transcript row left, so the transcript's minimum
/// is counted with it, and a question too tall for the rest is cut (and
/// waits for a taller terminal) rather than take that minimum.
const FIXED_ROWS: u16 = 3;
/// How long the status row waits between two ticks of its elapsed time.
const STATUS_TICK: Duration = Duration::from_secs(1);
/// How long each step of the welcome wordmark's startup sweep shows.
const WELCOME_SWEEP_INTERVAL: Duration = Duration::from_millis(50);
/// The UI's own commands, spelled without their sigil: they open the key
/// help, the thread picker, the runs screen and the notifications list, and
/// none reaches the REPL.
const KEYS_COMMAND: &str = "keys";
const THREADS_COMMAND: &str = "threads";
const RUNS_COMMAND: &str = "runs";
const NOTIFICATIONS_COMMAND: &str = "notifications";
/// The UI commands the palette offers beside the REPL's, with their
/// descriptions. The REPL's completer does not know them.
const UI_PALETTE_COMMANDS: &[(&str, &str)] =
    &[(NOTIFICATIONS_COMMAND, "Open the notifications list")];
/// The status row of a pop-up whose data failed to load.
const LOAD_FAILED_HINT: &str = "r retry  Esc close";
/// The status row between turns, naming the chords of the panels that
/// nothing else on screen points to.
const IDLE_STATUS: &str =
    "Alt+T = tasks  Alt+S = threads  Alt+R = runs  Alt+X = todo  Alt+M = mesh  Alt+O = manage";
/// The status row when `?` would open the key help. The key that lists
/// the rest comes first, so a narrow frame drops the panel chords
/// before it.
const IDLE_STATUS_WITH_HELP: &str = "? = keys  Alt+T = tasks  Alt+S = threads  Alt+R = runs  Alt+X = todo  Alt+M = mesh  Alt+O = manage";
/// The status row after Alt+O: the letter of each area's pop-up.
const LEADER_STATUS: &str = "a agents  s sessions  o models  r roles  g RAGs  t tools  k skills  m MCP  v vault  c clients  e mesh  Alt+O last  Esc";
/// The leader row where the full one does not fit. Eleven area labels cannot
/// share 80 columns with the other entries, so the letters stand alone.
const LEADER_STATUS_COMPACT: &str = "a  s  o  r  g  t  k  m  v  c  e  Alt+O last  Esc cancel";
/// Joins the idle hint, after `THREADS_HINT`, only while a notice is unread.
const NOTICES_HINT: &str = "Alt+A = notifications";
const THREADS_HINT: &str = "Alt+S = threads";

/// Hint entries as key and label spans: each entry's key in one style,
/// the rest in the other. The key ends at ` = `, or at the first space in
/// an entry without one. Only the leading entries that fit in `width`
/// columns whole are kept, so the row never ends in a cut hint.
fn hint_spans(entries: &[&'static str], width: usize, theme: &Theme) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut used = 0;
    for (i, &entry) in entries.iter().enumerate() {
        let gap = if i > 0 { 2 } else { 0 };
        used += gap + entry.width();
        if used > width {
            break;
        }
        if i > 0 {
            spans.push(Span::styled("  ", theme.hint_label));
        }
        let key_end = entry
            .find(" = ")
            .or_else(|| entry.find(' '))
            .unwrap_or(entry.len());
        let (key, label) = entry.split_at(key_end);
        spans.push(Span::styled(key, theme.hint_key));
        if !label.is_empty() {
            spans.push(Span::styled(label, theme.hint_label));
        }
    }
    spans
}

/// The leader row's entries for a status row `width` columns wide.
fn leader_entries(width: usize) -> Vec<&'static str> {
    let row = if LEADER_STATUS.width() <= width {
        LEADER_STATUS
    } else {
        LEADER_STATUS_COMPACT
    };
    row.split("  ").collect()
}

/// Rows of the rule under the transcript on a frame `area_height` tall
/// whose bottom pane takes `bottom_rows`: none when drawing it would leave
/// the transcript no row, so a short frame gives the row to the bottom pane.
fn rule_rows(area_height: u16, bottom_rows: u16) -> u16 {
    u16::from(area_height > FIXED_ROWS + bottom_rows)
}

/// The footer's left half, read from the context only while the UI holds
/// it; the task counts after it are read live when it is drawn.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct FooterInfo {
    who: Option<String>,
    model: String,
    session: Option<String>,
}

impl FooterInfo {
    pub(crate) fn from_ctx(ctx: &RequestContext) -> Self {
        let who = ctx
            .agent
            .as_ref()
            .map(|agent| agent.name().to_string())
            .or_else(|| ctx.role.as_ref().map(|role| role.name().to_string()));
        Self {
            who,
            model: ctx.current_model().id(),
            session: ctx.session.as_ref().map(|s| s.name().to_string()),
        }
    }

    fn parts(&self, (agents, jobs): (usize, usize), runs: Option<String>) -> Vec<String> {
        let mut parts = Vec::new();
        if let Some(who) = &self.who {
            parts.push(who.clone());
        }
        parts.push(self.model.clone());
        parts.push(
            self.session
                .clone()
                .unwrap_or_else(|| "no session".to_string()),
        );
        parts.push(format!("agents {agents}"));
        parts.push(format!("jobs {jobs}"));
        parts.extend(runs);
        parts
    }

    /// The fields joined by ` . `, which is drawn in a style of its own, in
    /// at most `room` columns: past that the mesh field goes, then the runs
    /// field, then the job and agent counts, then the session, and what is
    /// left is cut.
    fn line(
        &self,
        counts: (usize, usize),
        runs: Option<String>,
        mesh: Option<String>,
        room: usize,
        theme: &Theme,
    ) -> Line<'static> {
        let droppable =
            FOOTER_DROPPABLE_FIELDS + usize::from(runs.is_some()) + usize::from(mesh.is_some());
        let mut parts = self.parts(counts, runs);
        parts.extend(mesh);
        let kept = parts.len().saturating_sub(droppable);
        let joined = |parts: &[String]| {
            parts.iter().map(|part| part.width()).sum::<usize>()
                + FOOTER_SEPARATOR.width() * parts.len().saturating_sub(1)
        };
        while parts.len() > kept && joined(&parts) > room {
            parts.pop();
        }
        let mut spans = Vec::new();
        let mut left = room;
        for (i, part) in parts.into_iter().enumerate() {
            if i > 0 {
                if left < FOOTER_SEPARATOR.width() {
                    break;
                }
                left -= FOOTER_SEPARATOR.width();
                spans.push(Span::styled(FOOTER_SEPARATOR, theme.footer_separator));
            }
            let part = cut(&part, left);
            left -= part.width();
            spans.push(Span::styled(part, theme.footer_field));
        }
        Line::from(spans)
    }
}

/// The footer's count of the sessions online in `slot`, None while the mesh
/// runtime is not running so the footer is left as it is with the mesh off.
fn mesh_footer_field(slot: &MeshSlot) -> Option<String> {
    slot.get()
        .is_some()
        .then(|| format!("mesh {} online", popups::online_count(slot)))
}

pub(super) const FOOTER_SEPARATOR: &str = " . ";
/// The room `FooterInfo::line` is given when nothing else on the footer
/// keeps columns back: no field is dropped or cut, and the bar clips the
/// line at its edge.
const FOOTER_ROOM_UNLIMITED: usize = usize::MAX;
/// The session and the agent and job counts, which the footer drops when
/// it is short of room.
const FOOTER_DROPPABLE_FIELDS: usize = 3;

/// A press, drag or release of the left button: what selects text.
fn is_left_button(kind: MouseEventKind) -> bool {
    matches!(
        kind,
        MouseEventKind::Down(MouseButton::Left)
            | MouseEventKind::Drag(MouseButton::Left)
            | MouseEventKind::Up(MouseButton::Left)
    )
}

/// The copy of text selected in the composer.
fn copy_from_composer(text: String) -> Command {
    Command::Copy {
        text,
        from: "the composer".to_string(),
        dropped: 0,
    }
}

/// The footer's right half: the usage line dimmed.
fn footer_right(usage: &str) -> Line<'static> {
    let usage = render::styled_line(usage);
    let base = usage.style.patch(DIM);
    Line::from(
        usage
            .spans
            .into_iter()
            .map(|mut span| {
                span.style = base.patch(span.style);
                span
            })
            .collect::<Vec<_>>(),
    )
}

/// What is drawn over the transcript while open: Ctrl+T's full-screen
/// pager, or the key help, the tasks pop-up, the todo pop-up, the
/// notifications list and the notification opened from it, the runs
/// screen, or an area's pop-up over the transcript's rows.
/// The threads pop-up is drawn over the overlay it was opened from, or
/// over the transcript's rows when there is none, and so is a pop-up
/// that opens over its opener.
enum Overlay {
    Pager(Box<Pager>),
    Help(Help),
    Tasks(RosterState),
    Threads(Threads),
    Todo(TodoPopup),
    Notices(NoticeCenter),
    Popup(Box<Popup>),
    /// Always holds `Popup::SignIn`.
    SignIn(Box<Popup>),
    /// The screen's state lives in `App::runs`, which the feed updates
    /// while it is closed too.
    Runs,
}

impl Overlay {
    fn kind(&self) -> OverlayKind {
        match self {
            Overlay::Pager(pager) => OverlayKind::Pager(pager.mode()),
            Overlay::Help(_) => OverlayKind::Help,
            Overlay::Tasks(_) => OverlayKind::Tasks,
            Overlay::Threads(_) => OverlayKind::Threads,
            Overlay::Todo(popup) => OverlayKind::Todo {
                reason_open: popup.reason_open,
            },
            Overlay::Notices(center) => center.kind(),
            Overlay::Popup(popup) => OverlayKind::Popup(popup.pane()),
            Overlay::SignIn(popup) => OverlayKind::SignIn(popup.pane()),
            Overlay::Runs => OverlayKind::Runs,
        }
    }

    fn scroll(&mut self, delta: i32, thread_folds: &HashSet<String>, notices: &NoticeStore) {
        match self {
            Overlay::Pager(pager) => pager.scroll(delta),
            Overlay::Help(help) => help.scroll(delta),
            // A wheel notch steps one row, as a key does, not a scroll's lines.
            Overlay::Tasks(roster) => roster.move_highlight(delta.signum()),
            Overlay::Threads(threads) => threads.move_highlight(delta.signum(), thread_folds),
            Overlay::Todo(popup) => popup.scroll(delta),
            Overlay::Notices(center) => center.scroll(delta, notices),
            Overlay::Popup(_) | Overlay::SignIn(_) => {}
            Overlay::Runs => {}
        }
    }
}

/// The overlays on screen, the bottom one first: the overlay a threads
/// pop-up, or a pop-up that opens over its opener, was opened from is
/// drawn under it.
fn on_screen<'a>(
    overlay: &'a mut Option<Overlay>,
    below: &'a mut [Overlay],
) -> impl Iterator<Item = &'a mut Overlay> {
    let below = match overlay {
        Some(Overlay::Threads(_)) => below.last_mut(),
        Some(Overlay::Popup(popup) | Overlay::SignIn(popup)) if popup.id().opens_over_opener() => {
            below.last_mut()
        }
        _ => None,
    };
    below.into_iter().chain(overlay.as_mut())
}

/// The pager on screen: the overlay, or the one a threads pop-up is open
/// over.
fn shown_pager<'a>(
    overlay: &'a mut Option<Overlay>,
    below: &'a mut [Overlay],
) -> Option<&'a mut Pager> {
    on_screen(overlay, below).find_map(|overlay| match overlay {
        Overlay::Pager(pager) => Some(&mut **pager),
        _ => None,
    })
}

/// A pop-up whose data failed to load: its rows cleared, and why in
/// place of the loading line.
fn draw_load_failed(frame: &mut Frame, area: Rect, reason: &str, theme: &Theme) {
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(Line::styled(reason.to_string(), theme.thread_failed))
            .wrap(Wrap { trim: false })
            .style(theme.surface_raised),
        area,
    );
}

struct TurnStatus {
    started: Instant,
    busy: Option<String>,
    thinking_since: Option<Instant>,
    tool: Option<String>,
    /// Index of the turn's first cell; tool output never merges into a
    /// cell before it.
    first_cell: usize,
    /// Whether a request reached the model: the first sign of a reply, or
    /// the busy indicator and stream end that the transports raise only
    /// once the request is on the wire. The session records an exchange
    /// for every such request, reply or not.
    requested: bool,
}

/// Something the loop, not the app, has to do.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Command {
    /// A line to run, with the images pasted into it by path; its
    /// `[Image #N]` names the Nth.
    Submit(String, Vec<String>),
    /// A pop-up's command line in `.` form; it runs as a typed command
    /// does, never as a prompt, whatever prefix the user set.
    RunLine(String),
    /// A prompt typed during a turn, with its pasted images as `Submit`
    /// has them; the loop offers it to the running turn's model.
    Queue(String, Vec<String>),
    /// A command typed during a turn that runs at once on the context
    /// the turn started with, without waiting for the turn. A setting
    /// among them reaches the live context when the turn ends.
    RunNow(String),
    /// A held line taken back into the composer: the loop withdraws the
    /// prompt from the running turn and offers the draft it displaced,
    /// each `None` when it was a command the turn never saw.
    Unqueue {
        held: Option<QueuedLine>,
        draft: Option<QueuedLine>,
    },
    /// Interrupt the turn; the lines held for it run next instead of
    /// reaching the model inside the turn being stopped.
    Interrupt,
    /// Interrupt the turn and drop the lines held for it.
    InterruptDroppingHeld,
    /// Cancel the command still running from a turn that has ended.
    Cancel,
    Quit,
    Suspend,
    OpenEditor,
    /// Edit the runs screen's new-run box text in `$EDITOR`; the loop
    /// sends what comes back as `RunsMsg::Edited`.
    EditNewRun(String),
    Redraw,
    /// Put a row's output on the clipboard; the notice of how it went
    /// names `from` and the `dropped` bytes the row no longer held.
    Copy {
        text: String,
        from: String,
        dropped: usize,
    },
    /// Read the clipboard into the composer: its text, or a placeholder
    /// for each image on it.
    PasteImage,
    /// Take the chosen exchanges out of the session and the transcript
    /// and give the oldest one's prompt back to the composer.
    Rewind(RewindTarget),
    /// Run a pop-up's action on the context, as a turn that leaves no
    /// cell and reports to the pop-up.
    RunPopup(PopupRun),
}

/// The kind of question an escalated `question` asks, from the `[kind] `
/// an agent's user tool puts in front of it, and the question without it.
fn escalation_kind(question: &str) -> (Option<PromptAction>, &str) {
    [
        PromptAction::Confirm,
        PromptAction::Select,
        PromptAction::Checkbox,
        PromptAction::Input,
    ]
    .into_iter()
    .find_map(|action| {
        question
            .strip_prefix('[')
            .and_then(|rest| rest.strip_prefix(action.name()))
            .and_then(|rest| rest.strip_prefix("] "))
            .map(|rest| (Some(action), rest))
    })
    .unwrap_or((None, question))
}

/// Whether `prompt`'s question fits both the cap a frame of `frame`
/// allows and the `question` rows a draw gave it; true with no frame.
fn question_fits(prompt: &PendingPrompt, frame: Option<Rect>, question: Option<Rect>) -> bool {
    frame.is_none_or(|area| {
        prompt.question_fits_cap(area.width, area.height)
            && question.is_none_or(|given| prompt.question_fits_rows(given.width, given.height))
    })
}

/// Whether `prompt` may be answered after a draw that gave its question
/// and origin the rows `question` and `origin` of a `frame`. The cap says
/// what the frame should allow; the rows given say what it got. A frame
/// too short for the layout squeezes the question below its cap, or
/// drops the origin row that says a tool is asking, and either locks
/// it. A question scrolled to its end here or in the pager stays read.
fn question_fully_shown(
    prompt: &PendingPrompt,
    frame: Option<Rect>,
    question: Option<Rect>,
    origin: Option<Rect>,
) -> bool {
    (prompt.seen_all() || question_fits(prompt, frame, question))
        && origin.is_none_or(|given| given.height >= prompt.origin_rows())
}

fn new_textarea() -> TextArea<'static> {
    let mut textarea = TextArea::default();
    textarea.set_cursor_line_style(Style::new());
    textarea
}

/// A question's field, wrapping its text as the composer does; a
/// password's shows a `*` per character.
fn new_field(masked: bool) -> TextArea<'static> {
    let mut field = new_textarea();
    field.set_wrap_mode(ratatui_textarea::WrapMode::WordOrGlyph);
    if masked {
        field.set_mask_char('*');
    }
    field
}

/// Everything drawn, and the rules for changing it.
pub(crate) struct App {
    transcript: Transcript,
    todo: TodoPanel,
    notices: Notices,
    composer: Composer,
    /// The images pasted into the draft, by path; its `[Image #N]` names
    /// the Nth. Emptied whenever the draft is sent or replaced.
    pasted_images: Vec<String>,
    /// The draft's pasted images while a history walk shows other
    /// entries; they come back with the draft when the walk ends on it.
    stashed_pasted_images: Vec<String>,
    /// Why the model cannot take a line with images, None when it accepts
    /// them. Read whenever the context is back in hand, so during a turn it
    /// speaks for the model the turn runs on.
    images_refused: Option<String>,
    /// Lines entered while a turn ran, oldest first; the loop submits
    /// what the model did not get, one per turn, once it ends.
    queued: Vec<QueuedLine>,
    prompts: VecDeque<PendingPrompt>,
    next_prompt_id: u64,
    /// Work waiting for the terminal to be released to it; the loop runs
    /// each after the step that queued it.
    lend_requests: Vec<LendJob>,
    /// Text waiting for the loop to copy; see [`UiMsg::Copy`].
    copy_requests: Vec<String>,
    turn: Option<TurnStatus>,
    /// The teardown task owns the context: nothing new can be submitted,
    /// interrupted or quit until it reports back.
    exiting: bool,
    /// Index of the first cell the exit work may add; what came after it
    /// is the exit's late output.
    exit_first_cell: usize,
    footer: FooterInfo,
    /// The mesh whose online sessions the footer counts while it runs;
    /// None until the context is first synced.
    mesh: Option<Arc<MeshSlot>>,
    /// The active agent, never a role: what the runs screen's new-run box
    /// prefills as `-a`. The footer's name may be a role's instead.
    agent: Option<String>,
    usage: String,
    /// The agent, session, role and RAG the composer's top rule names,
    /// as the REPL's prompt does.
    context_label: Option<String>,
    /// What was active at the last return of the context; None until
    /// the first, so what a launch starts in gets no divider.
    ctx_snapshot: Option<CtxSnapshot>,
    last_keystroke: Option<Instant>,
    /// When the front prompt became the front; what Enter on a text
    /// field is settled against, so typing the answer does not postpone
    /// sending it.
    front_since: Option<Instant>,
    /// The area of the last frame drawn; what a modal's question cap and
    /// its clipped state are judged against between frames.
    frame_area: Option<Rect>,
    selection: SelectionState,
    /// The rows the front prompt's question received in the last frame,
    /// None until it has been drawn.
    question_area: Option<Rect>,
    /// The rows the front prompt's origin received in the last frame,
    /// None until it has been drawn.
    origin_area: Option<Rect>,
    /// Where the last frame drew the composer's text; None while a
    /// question covers it.
    composer_area: Option<Rect>,
    clock: Arc<dyn Clock>,
    /// What the throbber counts its frames from, fixed at start so the
    /// frame a given instant shows depends on the clock alone.
    throbber_origin: Instant,
    /// The wall time at `throbber_origin`, so the wall times the pop-ups
    /// count to move with the injected clock.
    wall_origin: chrono::DateTime<chrono::Local>,
    /// When the welcome wordmark's startup sweep began; None before it is
    /// started and once it has settled or input stopped it.
    welcome_sweep_from: Option<Instant>,
    /// The sweep was started and begins with the next frame drawn, so time
    /// spent entering the screen does not use it up.
    welcome_sweep_pending: bool,
    frames: FrameScheduler,
    renderer: Renderer,
    theme: Theme,
    /// The enabled macros as (name, description), refreshed with the
    /// context since a turn can enable or shadow one: the typed-command
    /// highlight accepts them as known and the palette lists them.
    macros: Vec<(String, String)>,
    view: View,
    /// What the palette lists while the context is away on a turn.
    palette_snapshot: PaletteSnapshot,
    /// The `.mesh` argument rows the palette offers while the context is
    /// away on a turn.
    mesh_arguments: MeshArgumentCache,
    /// Set by every edit of the composer; the next `refresh_palette`
    /// rebuilds the palette's rows and clears it. A palette closed by
    /// Esc stays closed until the draft changes again.
    palette_dirty: bool,
    history: ComposerHistory,
    /// Where submitted lines are recorded, None when the config keeps
    /// no shell history; the history then lasts the run.
    history_file: Option<PathBuf>,
    /// None under emacs bindings.
    vi_mode: Option<ViMode>,
    /// A `d` pressed in normal mode, waiting for the second.
    vi_pending_d: bool,
    /// When the last idle Esc was pressed; a second one within
    /// `REWIND_ESC_GAP` opens the rewind picker.
    last_esc: Option<Instant>,
    config: Arc<AppConfig>,
    prompt_memory: Arc<PromptMemory>,
    overlay: Option<Overlay>,
    /// The overlays the open ones were opened from, the newest last;
    /// closing an overlay gives back the one under it.
    overlay_stack: Vec<Overlay>,
    /// The area pop-up opened last, kept once it is closed; Alt+O twice
    /// reopens it.
    last_popup: Option<PopupId>,
    /// Whether Alt+O was the last key, so the next one picks a pop-up.
    leader_armed: bool,
    /// The threads folded in the threads pop-up, by fold key; kept while
    /// the pop-up is closed.
    thread_folds: HashSet<String>,
    runs: RunsScreen,
    /// The generation of the newest child read asked for.
    child_reads: u64,
    /// The generation of the newest pop-up load asked for, data or detail.
    popup_loads: u64,
    popup_data_loads: PopupLoads,
    popup_detail_loads: PopupLoads,
    /// Each pop-up load handed to its pop-up, by pop-up and generation.
    #[cfg(test)]
    popup_deliveries: Vec<(PopupId, u64)>,
    /// Why an open pop-up's data failed to load, shown in its place until
    /// it is loaded again.
    popup_load_failures: Vec<(PopupId, String)>,
    /// How many pop-up actions were asked for; each gets the next id.
    popup_runs: u64,
    /// The pop-up action running, and the pop-up it reports to.
    popup_run: Option<(RunId, PopupId)>,
    /// Whether that action runs without the context, so a turn may run
    /// beside it.
    popup_run_detached: bool,
    /// A question the running action asked, and the pop-up it shows over.
    popup_question: Option<(PopupId, PopupQuestion)>,
    /// The pop-up on top whose refresh is armed, and when its next tick
    /// is due. `popup_tick_deadline` keeps it in step with the top
    /// pop-up, however the overlays changed.
    popup_tick: Option<(PopupId, Instant)>,
    /// Each result handed to a pop-up: its output and its error.
    #[cfg(test)]
    popup_results: Vec<(PopupId, String, Option<String>)>,
    roster_sources: RosterSources,
    /// Each spawned child's tool calls and graph nodes as they happen.
    child_live: ChildLive,
    /// A fork of the context as it last came back idle, for what the
    /// roster and the pager do while a turn has the context: cancelling
    /// a task, replying to an agent's question and reading a child's
    /// session. The fork shares the supervisor, the escalation queue and
    /// the child session root with the context the turn holds, so those
    /// act on the turn's live tasks; it never runs a turn of its own.
    /// None before the first sync and once the exit has begun.
    control: Option<Arc<RequestContext>>,
    /// Where child sessions live: the context's handle as it last came
    /// back, or the one a child's first write named during the turn
    /// that spawned it.
    child_root: Option<Arc<ChildSessionRoot>>,
    /// Work the roster and the pager asked for; the loop runs each off
    /// itself after the step that queued it.
    control_requests: Vec<ControlRequest>,
    /// The control requests still running, which the exit work waits on.
    control_tasks: JoinSet<()>,
    /// Whether a command typed during a turn is still running beside it
    /// or after it; Esc cancels it. The loop keeps it current.
    command_running: bool,
    /// Escalations put to the user through the prompt modal, by id, with
    /// the kind of modal asked and where its answer arrives.
    escalation_answers: Vec<(String, PromptAction, mpsc::Receiver<PromptAnswer>)>,
}

fn history_file(config: &AppConfig, session: Option<&str>) -> Option<PathBuf> {
    config
        .save_shell_history
        .then(|| crate::config::paths::repl_history_file_for(session))
}

fn load_history(path: Option<&Path>) -> ComposerHistory {
    let Some(path) = path else {
        return ComposerHistory::default();
    };
    ComposerHistory::load(path).unwrap_or_else(|err| {
        warn!("Failed to read the history at {}: {err}", path.display());
        ComposerHistory::default()
    })
}

fn vi_mode(config: &AppConfig) -> Option<ViMode> {
    (config.keybindings == "vi").then_some(ViMode::Insert)
}

impl App {
    pub(crate) fn new(
        clock: Arc<dyn Clock>,
        config: Arc<AppConfig>,
        prompt_memory: Arc<PromptMemory>,
        footer: FooterInfo,
    ) -> Result<Self> {
        let options = config.render_options()?;
        let mut renderer = Renderer::new(options)?;
        renderer.chart_height = config.tui_chart_height;
        let theme = Theme::new(
            renderer.markdown_render(),
            renderer.no_color,
            config.light_theme(),
        );
        renderer.adopt_theme(&theme);
        let mut composer = Composer::new(config.command_prefix);
        composer.set_placeholder_style(theme.faded);
        composer.set_selection_style(theme.selection);
        let history_file = history_file(&config, footer.session.as_deref());
        let mut transcript = Transcript::new();
        transcript.set_auto_expand_thinking(config.auto_expand_thinking);
        Ok(Self {
            transcript,
            todo: TodoPanel::default(),
            notices: Notices::default(),
            composer,
            pasted_images: Vec::new(),
            stashed_pasted_images: Vec::new(),
            images_refused: None,
            queued: Vec::new(),
            prompts: VecDeque::new(),
            next_prompt_id: 0,
            lend_requests: Vec::new(),
            copy_requests: Vec::new(),
            turn: None,
            exiting: false,
            exit_first_cell: 0,
            footer,
            mesh: None,
            agent: None,
            usage: String::new(),
            context_label: None,
            ctx_snapshot: None,
            last_keystroke: None,
            selection: SelectionState::default(),
            front_since: None,
            frame_area: None,
            question_area: None,
            origin_area: None,
            composer_area: None,
            throbber_origin: clock.now(),
            wall_origin: chrono::Local::now(),
            welcome_sweep_from: None,
            welcome_sweep_pending: false,
            frames: FrameScheduler::new(Arc::clone(&clock)),
            clock,
            renderer,
            theme,
            macros: Vec::new(),
            view: View::Composer,
            palette_snapshot: PaletteSnapshot::EMPTY,
            mesh_arguments: MeshArgumentCache::default(),
            palette_dirty: false,
            history: load_history(history_file.as_deref()),
            history_file,
            vi_mode: vi_mode(&config),
            vi_pending_d: false,
            last_esc: None,
            config,
            prompt_memory,
            overlay: None,
            overlay_stack: Vec::new(),
            last_popup: None,
            leader_armed: false,
            thread_folds: HashSet::new(),
            runs: RunsScreen::default(),
            roster_sources: RosterSources::default(),
            child_live: ChildLive::default(),
            control: None,
            child_root: None,
            control_requests: Vec::new(),
            control_tasks: JoinSet::new(),
            command_running: false,
            child_reads: 0,
            popup_loads: 0,
            popup_data_loads: PopupLoads::default(),
            popup_detail_loads: PopupLoads::default(),
            #[cfg(test)]
            popup_deliveries: Vec::new(),
            popup_load_failures: Vec::new(),
            popup_runs: 0,
            popup_run: None,
            popup_run_detached: false,
            popup_question: None,
            popup_tick: None,
            #[cfg(test)]
            popup_results: Vec::new(),
            escalation_answers: Vec::new(),
        })
    }

    pub(crate) fn schedule_frame(&mut self) {
        self.frames.schedule_frame();
    }

    fn tick(&self) -> Tick {
        Tick {
            origin: self.throbber_origin,
            now: self.clock.now(),
        }
    }

    fn wall(&self) -> chrono::DateTime<chrono::Local> {
        self.wall_origin
            + self
                .clock
                .now()
                .saturating_duration_since(self.throbber_origin)
    }

    #[cfg(test)]
    fn set_no_color(&mut self, no_color: bool) {
        self.renderer.no_color = no_color;
        let theme = Theme::new(
            self.renderer.markdown_render(),
            no_color,
            self.config.light_theme(),
        );
        self.set_theme(theme);
    }

    /// Swaps in a theme built with the current renderer; the cells and the
    /// composer's placeholder take their styles from here, and a drawn
    /// block, painted in the old theme's colours, is drawn again, as is
    /// every laid-out line.
    fn set_theme(&mut self, theme: Theme) {
        self.renderer.adopt_theme(&theme);
        self.composer.set_placeholder_style(theme.faded);
        self.composer.set_selection_style(theme.selection);
        self.theme = theme;
        self.relayout_all();
    }

    /// Drops every laid-out line, so the next frame renders it all with
    /// the renderer as it is now.
    fn relayout_all(&mut self) {
        self.transcript.forget_layout();
        self.child_live.forget_layout();
        for prompt in &mut self.prompts {
            prompt.forget_question_layout();
        }
        if let Some(pager) = self.pager_mut() {
            pager.forget_layout();
        }
    }

    /// Switches every reply's rich blocks between drawn and source.
    fn toggle_rich_view(&mut self) {
        self.renderer.rich = !self.renderer.rich;
        self.relayout_all();
    }

    /// Starts the welcome wordmark's sweep from the next frame drawn, while
    /// the greeting is all the transcript holds; under `NO_COLOR` it stays
    /// still.
    pub(crate) fn start_welcome_sweep(&mut self) {
        if !self.renderer.no_color && self.transcript.welcome_only() {
            self.welcome_sweep_pending = true;
            self.schedule_frame();
        }
    }

    /// Settles the welcome sweep at once; for input the user made.
    fn settle_welcome_sweep(&mut self) {
        self.welcome_sweep_pending = false;
        self.welcome_sweep_from = None;
    }

    /// The sweep's step for the frame being drawn, None once it has run
    /// its course (which ends it) or while it is not running.
    fn welcome_sweep_step(&mut self) -> Option<usize> {
        if std::mem::take(&mut self.welcome_sweep_pending) {
            self.welcome_sweep_from = Some(self.clock.now());
        }
        let from = self.welcome_sweep_from?;
        let elapsed = self.clock.now().saturating_duration_since(from);
        let step = usize::try_from(elapsed.as_millis() / WELCOME_SWEEP_INTERVAL.as_millis())
            .unwrap_or(usize::MAX);
        if step >= cells::WELCOME_STEPS || self.renderer.no_color {
            self.welcome_sweep_from = None;
            return None;
        }
        Some(step)
    }

    pub(crate) fn composer_text(&self) -> String {
        self.composer.text()
    }

    pub(crate) fn set_composer_text(&mut self, text: &str) {
        self.composer.set_text(text);
        self.composer_text_replaced();
    }

    fn composer_text_replaced(&mut self) {
        // Text put there by anything but the walk ends the walk: the next
        // Up starts from the newest entry again.
        self.end_history_walk();
        self.palette_dirty = true;
        self.schedule_frame();
    }

    fn end_history_walk(&mut self) {
        self.history.reset();
        self.stashed_pasted_images.clear();
    }

    /// Drops the draft's pasted images, and those a history walk holds
    /// for it, once the draft is sent or replaced.
    fn forget_pasted_images(&mut self) {
        self.pasted_images.clear();
        self.stashed_pasted_images.clear();
    }

    /// Re-reads what the footer and the renderer take from the context;
    /// called whenever the context is back in the UI's hands. The usage
    /// is rendered afresh here, as the REPL renders its right prompt at
    /// each prompt: the one a reply publishes is read before the turn's
    /// messages join the session, so it lags a turn behind.
    pub(crate) fn sync_from_ctx(&mut self, ctx: &mut RequestContext) {
        self.footer = FooterInfo::from_ctx(ctx);
        self.mesh = Some(Arc::clone(&ctx.app.mesh));
        self.agent = ctx.agent.as_ref().map(|agent| agent.name().to_string());
        self.context_label = ctx.context_label(&ctx.app.config);
        let model = ctx.current_model();
        self.images_refused = (!model.supports_vision()).then(|| vision_unsupported_message(model));
        self.note_context_change(CtxSnapshot::from_ctx(ctx));
        self.usage = ctx.render_prompt_right(&ctx.app.config);
        self.macros = ctx
            .visible_macro_completions()
            .into_iter()
            .map(|(name, description)| (name, description.unwrap_or_default()))
            .collect();
        self.palette_snapshot = PaletteSnapshot::from_ctx(ctx);
        self.mesh_arguments = MeshArgumentCache::from_ctx(ctx);
        if !Arc::ptr_eq(&self.config, &ctx.app.config) {
            let config = &ctx.app.config;
            match config.render_options().and_then(Renderer::new) {
                Ok(mut renderer) => {
                    renderer.no_color = self.renderer.no_color;
                    renderer.rich = self.renderer.rich;
                    renderer.chart_height = config.tui_chart_height;
                    let theme = Theme::new(
                        renderer.markdown_render(),
                        renderer.no_color,
                        config.light_theme(),
                    );
                    self.renderer = renderer;
                    self.set_theme(theme);
                }
                Err(err) => warn!("Keeping the previous render options: {err}"),
            }
            self.composer.set_command_prefix(config.command_prefix);
            self.transcript
                .set_auto_expand_thinking(config.auto_expand_thinking);
            self.config = Arc::clone(&ctx.app.config);
            self.vi_mode = match (vi_mode(&self.config), self.vi_mode) {
                (Some(_), Some(current)) => Some(current),
                (wanted, _) => wanted,
            };
        }
        // A new session, or history switched on or off, means another
        // file; the entries of the run so far go with the old one.
        let file = history_file(&self.config, self.footer.session.as_deref());
        if file != self.history_file {
            self.history_file = file;
            self.history = load_history(self.history_file.as_deref());
        }
        if let Some(text) = ctx.pending_prefill.take() {
            self.set_composer_text(&text);
            self.forget_pasted_images();
            self.pasted_images = std::mem::take(&mut ctx.pending_prefill_images);
        }
        self.set_todo_list(ctx.todo().list().clone());
        self.notices.sync_with(ctx);
        // Read again on every return, never kept from the start: `.agent`
        // swaps the supervisor and drops the queue. The queue is made here
        // rather than by the first spawn, so the one a turn hands to its
        // children is the one the roster reads.
        ctx.ensure_root_escalation_queue();
        // The same goes for a supervisor `job__start` would otherwise make
        // mid-turn, out of the footer's and the roster's sight.
        if jobs_enabled(ctx.agent.as_ref(), &ctx.app.config) {
            ctx.ensure_supervisor();
        }
        self.roster_sources = RosterSources {
            supervisor: ctx.supervisor.clone(),
            escalations: ctx.escalation_queue.clone(),
        };
        self.settle_vanished_tasks();
        self.child_root = ctx.child_session_root.clone();
        self.control = Some(Arc::new(ctx.fork_for_branch()));
        self.schedule_frame();
    }

    fn set_todo_list(&mut self, list: TodoList) {
        self.todo.set(list);
    }

    /// Appends a divider when the agent, role, session or RAG differs
    /// from the last return's. A session saved on the way out says so in
    /// the divider, which takes the place of the save line the command
    /// printed. Leaving anything starts the main view afresh at the
    /// divider; the pager still shows what came before it.
    fn note_context_change(&mut self, snapshot: CtxSnapshot) {
        let Some(old) = self.ctx_snapshot.replace(snapshot.clone()) else {
            return;
        };
        let left_session = old.session.is_some() && old.session != snapshot.session;
        let saved = left_session.then(|| self.saved_session_output()).flatten();
        let Some(text) = divider_text(&old, &snapshot, saved.is_some()) else {
            return;
        };
        if let Some((index, kept)) = saved
            && let Some(Cell::Command { output, .. }) = self.transcript.cell_mut(index)
        {
            *output = kept;
        }
        self.transcript.push(Cell::divider(text));
        if old.leaves_for(&snapshot) {
            self.transcript.clear_view_from(self.transcript.len() - 1);
        }
    }

    /// The newest line the user entered, when it is a command whose output
    /// says the session was saved: its index, and the output without that.
    fn saved_session_output(&self) -> Option<(usize, String)> {
        let cells = self.transcript.cells();
        let index = cells
            .iter()
            .rposition(|cell| matches!(cell, Cell::User { .. } | Cell::Command { .. }))?;
        let Cell::Command { output, .. } = &cells[index] else {
            return None;
        };
        context::without_lines_holding(output, SAVED_SESSION_LINE).map(|kept| (index, kept))
    }

    fn close_stream(&mut self) {
        if let Some(Cell::Assistant { done, .. }) = self.transcript.close_stream() {
            *done = true;
        }
        self.transcript.flush_thinking();
    }

    fn turn_first_cell(&self) -> usize {
        self.turn.as_ref().map_or(0, |turn| turn.first_cell)
    }

    fn notice_merge_from(&self) -> usize {
        // The exit's output never folds into a cell from before it, so it
        // stays readable as the exit's own.
        if self.exiting {
            self.exit_first_cell
        } else {
            0
        }
    }

    fn key_context(&self) -> KeyContext {
        let now = self.clock.now();
        let hotkey_idle = debug_timing::hotkey_idle();
        let idle_ok = self
            .last_keystroke
            .is_none_or(|at| now.duration_since(at) >= hotkey_idle);
        let field_settled = self
            .front_since
            .is_some_and(|at| now.duration_since(at) >= hotkey_idle);
        let question_fully_shown = match self.prompts.front() {
            Some(prompt) => question_fully_shown(
                prompt,
                self.frame_area,
                self.question_area,
                self.origin_area,
            ),
            None => true,
        };
        KeyContext {
            turn_running: self.turn.is_some() || self.exiting,
            command_running: self.command_running,
            composer_empty: self.composer.is_empty(),
            cursor_on_first_line: self.composer.cursor_on_first_line(),
            cursor_on_last_line: self.composer.cursor_on_last_line(),
            modal: self.prompts.front().map(PendingPrompt::kind),
            idle_ok,
            field_settled,
            question_fully_shown,
            question_overflows: !self.front_question_fits(),
            scrolled: self.transcript.scrolled(),
            focused: self.transcript.focused(),
            popup: self.popup(),
            vi: self.vi_mode,
            overlay: self.overlay_kind(),
            child_thread: self
                .pager()
                .is_some_and(|pager| pager.child_session().is_some()),
            question_pager: self
                .pager()
                .is_some_and(|pager| pager.question_id().is_some()),
            composer_selection: self.composer.has_selection(),
            leader_armed: self.leader_active(),
        }
    }

    /// Whether Alt+O still picks a pop-up: a question or a panel that
    /// arrived after it takes the next key instead.
    fn leader_active(&self) -> bool {
        self.leader_armed && self.prompts.is_empty() && self.overlay.is_none()
    }

    /// Whether the front question fits both the cap the frame allows and
    /// the rows the last draw gave it; true with no question or frame.
    fn front_question_fits(&self) -> bool {
        self.prompts
            .front()
            .is_none_or(|prompt| question_fits(prompt, self.frame_area, self.question_area))
    }

    fn scroll_question(&mut self, scroll: impl FnOnce(&mut PendingPrompt, Rect)) {
        if let (Some(prompt), Some(given)) = (self.prompts.front_mut(), self.question_area) {
            scroll(prompt, given);
        }
    }

    fn popup(&self) -> Option<PopupKind> {
        match self.view {
            View::Composer => None,
            View::Palette(_) => Some(PopupKind::Palette),
            View::HistorySearch(_) => Some(PopupKind::HistorySearch),
            View::Rewind(_) => Some(PopupKind::Rewind),
        }
    }

    fn layer(&self) -> Layer {
        keys::layer(
            self.overlay_kind(),
            self.prompts.front().map(PendingPrompt::kind),
            self.popup(),
        )
    }

    /// The open overlay's kind. A pop-up showing why its load failed
    /// takes its keys as a list does, and one showing a question as the
    /// question's field or choice does.
    fn overlay_kind(&self) -> Option<OverlayKind> {
        let kind = self.overlay.as_ref().map(Overlay::kind)?;
        let pane = self.top_popup().and_then(|id| {
            if self.popup_load_failure(id).is_some() {
                Some(PopupPane::List)
            } else {
                self.popup_question_over(id).map(PopupQuestion::pane)
            }
        });
        Some(match (kind, pane) {
            (OverlayKind::Popup(_), Some(pane)) => OverlayKind::Popup(pane),
            (OverlayKind::SignIn(_), Some(pane)) => OverlayKind::SignIn(pane),
            (kind, _) => kind,
        })
    }

    /// The pager on screen, as `shown_pager` finds it.
    fn pager(&self) -> Option<&Pager> {
        match (&self.overlay, self.overlay_stack.last()) {
            (Some(Overlay::Pager(pager)), _)
            | (Some(Overlay::Threads(_)), Some(Overlay::Pager(pager))) => Some(pager),
            _ => None,
        }
    }

    fn pager_mut(&mut self) -> Option<&mut Pager> {
        shown_pager(&mut self.overlay, &mut self.overlay_stack)
    }

    fn threads_mut(&mut self) -> Option<&mut Threads> {
        match &mut self.overlay {
            Some(Overlay::Threads(threads)) => Some(threads),
            _ => None,
        }
    }

    /// Opens `overlay` over the one open, which closing it gives back.
    fn push_overlay(&mut self, overlay: Overlay) {
        if let Some(below) = self.overlay.replace(overlay) {
            self.overlay_stack.push(below);
        }
    }

    /// Closes the open overlay, giving back the one it was opened from.
    fn pop_overlay(&mut self) {
        self.overlay = self.overlay_stack.pop();
        let open: Vec<PopupId> = self.open_popup_ids().collect();
        self.popup_load_failures.retain(|(id, _)| open.contains(id));
    }

    /// Opens pop-up `id`: over the pop-up open when `id` opens over its
    /// opener, in place of it and anything it opened otherwise. Nothing
    /// opens once the exit has begun, as there is no context to load from.
    fn open_popup(&mut self, id: PopupId, filter: Option<String>) {
        if self.control.is_none() {
            self.transcript.push_notice(
                self.notice_merge_from(),
                NoticeKind::ToolWarning,
                "Pop-ups cannot open while the session is ending".to_string(),
            );
            return;
        }
        if !id.opens_over_opener() {
            self.close_popups();
        }
        let popup = Box::new(Popup::open(id, OpenOpts { filter }));
        self.push_overlay(if id == PopupId::SignIn {
            Overlay::SignIn(popup)
        } else {
            Overlay::Popup(popup)
        });
        if !id.opens_over_opener() {
            self.last_popup = Some(id);
        }
        self.load_popup(id);
        self.settle_popup_question();
        self.popup_context_changed();
    }

    /// The open pop-up `id`, on top or under the pop-ups it opened.
    fn open_popup_mut(&mut self, id: PopupId) -> Option<&mut Popup> {
        self.overlay
            .iter_mut()
            .chain(self.overlay_stack.iter_mut())
            .find_map(|overlay| match overlay {
                Overlay::Popup(popup) | Overlay::SignIn(popup) if popup.id() == id => {
                    Some(&mut **popup)
                }
                _ => None,
            })
    }

    /// Hands the current `popup_cx` to every open pop-up, so one uncovered
    /// later is current too.
    fn popup_context_changed(&mut self) {
        let cx = self.popup_cx();
        for overlay in self.overlay.iter_mut().chain(self.overlay_stack.iter_mut()) {
            if let Overlay::Popup(popup) | Overlay::SignIn(popup) = overlay {
                popup.on_context(&cx);
            }
        }
    }

    /// Loads again every open pop-up, on top or under, that a notice from
    /// `source` leaves stale.
    fn reload_popups_on(&mut self, source: NoticeSource) {
        let stale: Vec<PopupId> = self
            .overlay
            .iter()
            .chain(&self.overlay_stack)
            .filter_map(|overlay| match overlay {
                Overlay::Popup(popup) | Overlay::SignIn(popup) if popup.reloads_on(source) => {
                    Some(popup.id())
                }
                _ => None,
            })
            .collect();
        for id in stale {
            self.load_popup(id);
        }
    }

    /// Closes every pop-up open, back to what the first was opened over.
    fn close_popups(&mut self) {
        while matches!(self.overlay, Some(Overlay::Popup(_) | Overlay::SignIn(_))) {
            self.pop_overlay();
        }
    }

    /// The pop-ups open, on top or under the pop-ups they opened.
    fn open_popup_ids(&self) -> impl Iterator<Item = PopupId> + '_ {
        self.overlay
            .iter()
            .chain(&self.overlay_stack)
            .filter_map(|overlay| match overlay {
                Overlay::Popup(popup) | Overlay::SignIn(popup) => Some(popup.id()),
                _ => None,
            })
    }

    fn popup_open(&self, id: PopupId) -> bool {
        self.open_popup_ids().any(|open| open == id)
    }

    /// The pop-up on top, when the top overlay is one.
    fn top_popup(&self) -> Option<PopupId> {
        match &self.overlay {
            Some(Overlay::Popup(popup) | Overlay::SignIn(popup)) => Some(popup.id()),
            _ => None,
        }
    }

    fn popup_load_failure(&self, id: PopupId) -> Option<&str> {
        self.popup_load_failures
            .iter()
            .find(|(failed, _)| *failed == id)
            .map(|(_, reason)| reason.as_str())
    }

    fn popup_question_over(&self, id: PopupId) -> Option<&PopupQuestion> {
        self.popup_question
            .as_ref()
            .filter(|(opener, _)| *opener == id)
            .map(|(_, question)| question)
    }

    /// Hands `key` to the open pop-up and does what it asks. A pop-up
    /// whose load failed takes only `r` to load again and Esc to close,
    /// and a question over it takes every key until it is answered.
    fn popup_input(&mut self, key: PopupKey) -> Option<Command> {
        let id = self.top_popup()?;
        if self.popup_load_failure(id).is_some() {
            match key {
                PopupKey::Act('r') => self.load_popup(id),
                PopupKey::Esc => self.pop_overlay(),
                _ => {}
            }
            return None;
        }
        if let Some((opener, question)) = self.popup_question.as_mut()
            && *opener == id
        {
            if let Some(answer) = question.on_key(key)
                && let Some((_, question)) = self.popup_question.take()
            {
                question.answer(answer);
            }
            return None;
        }
        let cx = self.popup_cx();
        let outcome = match self.overlay.as_mut() {
            Some(Overlay::Popup(popup) | Overlay::SignIn(popup)) => popup.on_key(key, &cx),
            _ => return None,
        };
        self.apply_popup_outcome(outcome)
    }

    /// Types a bracketed paste into the top pop-up's filter or field, one
    /// key per character. The fields hold one line, so only the first
    /// non-blank line goes in: joined lines would make a value, maybe a
    /// credential, the user never wrote. A load failure or a question over
    /// the pop-up takes no paste.
    fn popup_paste(&mut self, text: &str) -> Option<Command> {
        let id = self.top_popup()?;
        if self.popup_load_failure(id).is_some() || self.popup_question_over(id).is_some() {
            return None;
        }
        let line = text.lines().find(|line| !line.trim().is_empty())?;
        for c in line.chars().filter(|c| !c.is_control()) {
            if !matches!(
                self.layer(),
                Layer::Overlay(
                    OverlayKind::Popup(PopupPane::Form | PopupPane::Filter)
                        | OverlayKind::SignIn(PopupPane::Form | PopupPane::Filter)
                )
            ) {
                return None;
            }
            let key = KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
            if let Some(command) = self.popup_input(PopupKey::Text(key)) {
                return Some(command);
            }
        }
        None
    }

    /// What the open pop-up's keys may depend on beyond its own state.
    /// A context action holds `turn` for the status row; that is no turn.
    fn popup_cx(&self) -> PopupCx {
        PopupCx {
            width: self.frame_area.map_or(0, |area| area.width),
            turn_running: self.turn.is_some()
                && (self.popup_run.is_none() || self.popup_run_detached),
            run_in_flight: self.popup_run.is_some(),
        }
    }

    fn apply_popup_outcome(&mut self, outcome: PopupOutcome) -> Option<Command> {
        match outcome {
            PopupOutcome::None => None,
            PopupOutcome::Run(job) => {
                let opener = self.top_popup()?;
                if let Some(reason) = job.blocked(&self.popup_cx()) {
                    self.hand_popup_result(opener, String::new(), Some(reason.to_string()));
                    return None;
                }
                let job = match job {
                    PopupJob::Line(line) => PopupJob::Line(CommandPrefix::canonical(&line)),
                    job => job,
                };
                if let PopupJob::Line(line) = &job {
                    // The line leaves no command cell, so the rewind
                    // picker could never stop at it.
                    debug_assert!(
                        rewind_barrier(line, CommandPrefix::Dot, &self.macros, true).is_none(),
                        "a pop-up ran a line the rewind picker must stop at"
                    );
                }
                self.popup_runs += 1;
                let id = RunId(self.popup_runs);
                self.popup_run = Some((id, opener));
                self.popup_run_detached = matches!(job, PopupJob::Detached(_) | PopupJob::Core(_));
                self.popup_context_changed();
                Some(Command::RunPopup(PopupRun { id, job }))
            }
            PopupOutcome::Leave(line) => {
                if let Some(reason) = self.popup_run_refusal() {
                    let opener = self.top_popup()?;
                    self.hand_popup_result(opener, String::new(), Some(reason.to_string()));
                    return None;
                }
                self.close_popups();
                Some(Command::RunLine(CommandPrefix::canonical(&line)))
            }
            PopupOutcome::Open { id, filter } => {
                self.open_popup(id, filter);
                None
            }
            PopupOutcome::Close => {
                self.pop_overlay();
                None
            }
            PopupOutcome::LoadDetail(key) => {
                self.load_popup_detail(key);
                None
            }
            PopupOutcome::ToComposer(line) => {
                self.close_popups();
                self.next_step_to_composer(&line)
            }
        }
    }

    /// When the top pop-up's next refresh tick is due, None when it asks
    /// for none. Called before each wait of the loop, so a pop-up newly on
    /// top, however it got there, is armed a whole interval from then.
    pub(crate) fn popup_tick_deadline(&mut self) -> Option<Instant> {
        let wanted = match &self.overlay {
            Some(Overlay::Popup(popup) | Overlay::SignIn(popup)) => popup
                .refresh_every(&self.config)
                .map(|every| (popup.id(), every)),
            _ => None,
        };
        self.popup_tick = match (wanted, self.popup_tick) {
            (Some((id, _)), Some((armed, due))) if armed == id => Some((id, due)),
            (Some((id, every)), _) => self.clock.now().checked_add(every).map(|due| (id, due)),
            (None, _) => None,
        };
        self.popup_tick.map(|(_, due)| due)
    }

    /// Hands the top pop-up its refresh tick once it is due and arms the
    /// next; the outcome is applied as a key's would be. A tick that falls
    /// while an action or a turn runs is skipped, not queued behind it.
    pub(crate) fn popup_tick(&mut self) -> Option<Command> {
        self.popup_tick_with(Popup::on_tick)
    }

    /// `popup_tick` with what the pop-up answers the tick with given, so
    /// tests can stand in for a pop-up whose tick runs a job.
    fn popup_tick_with(
        &mut self,
        tick: impl FnOnce(&mut Popup, &PopupCx) -> PopupOutcome,
    ) -> Option<Command> {
        let (id, due) = self.popup_tick?;
        let now = self.clock.now();
        if now < due {
            return None;
        }
        let cx = self.popup_cx();
        let popup = match self.overlay.as_mut() {
            Some(Overlay::Popup(popup) | Overlay::SignIn(popup)) if popup.id() == id => popup,
            _ => return None,
        };
        let every = popup.refresh_every(&self.config)?;
        self.popup_tick = now.checked_add(every).map(|next| (id, next));
        if self.popup_tick.is_none() || cx.run_in_flight || cx.turn_running {
            return None;
        }
        let outcome = tick(popup, &cx);
        self.schedule_frame();
        self.apply_popup_outcome(outcome)
    }

    /// Why a pop-up's action cannot have the context now, if it cannot.
    fn popup_run_refusal(&self) -> Option<&'static str> {
        stay_blocked(&self.popup_cx())
    }

    /// Hands an action's output and error to pop-up `id`, if it is open.
    fn hand_popup_result(&mut self, id: PopupId, output: String, error: Option<String>) {
        #[cfg(test)]
        self.popup_results.push((id, output.clone(), error.clone()));
        if let Some(popup) = self.open_popup_mut(id) {
            popup.on_result(RunResult {
                output,
                error,
                cancelled: false,
            });
        }
    }

    /// The loop had no context to run action `run` on: it went to a turn
    /// or to the exit after the action was asked for. Only a turn has a
    /// reason to wait for.
    pub(crate) fn popup_run_not_started(&mut self, run: RunId) {
        let Some((id, opener)) = self.popup_run else {
            return;
        };
        if id == run {
            self.popup_run = None;
            self.popup_run_detached = false;
            self.popup_context_changed();
            if let Some(reason) = self.popup_run_refusal() {
                self.hand_popup_result(opener, String::new(), Some(reason.to_string()));
            }
        }
    }

    /// Shows the question action `run` asked in the pop-up that ran it,
    /// or over it when the pop-up does not take it. The modal asks it
    /// instead when that pop-up has closed or is under another, another
    /// question is up, or the pop-up does not ask its kind.
    fn popup_prompt(
        &mut self,
        run: RunId,
        req: Box<PromptRequest>,
        reply: mpsc::Sender<PromptAnswer>,
    ) {
        let opener = self
            .popup_run
            .filter(|(id, _)| *id == run && self.popup_question.is_none())
            .map(|(_, opener)| opener)
            .filter(|opener| self.top_popup() == Some(*opener));
        let offered = match (opener, self.overlay.as_mut()) {
            (Some(_), Some(Overlay::Popup(popup) | Overlay::SignIn(popup))) => {
                popup.take_question(req, reply)
            }
            _ => Err((req, reply)),
        };
        let Err((req, reply)) = offered else {
            return;
        };
        let asked = match opener {
            Some(opener) => PopupQuestion::new(req, reply).map(|question| (opener, question)),
            None => Err((req, reply)),
        };
        match asked {
            Ok(asked) => self.popup_question = Some(asked),
            Err((req, reply)) => self.enqueue_prompt(*req, reply),
        }
    }

    /// Hands the question over a pop-up that has since closed, or that
    /// another pop-up now covers, to the modal: it only shows and takes
    /// keys over the top pop-up, and its asker waits for an answer.
    fn settle_popup_question(&mut self) {
        let orphaned = self
            .popup_question
            .as_ref()
            .is_some_and(|(opener, _)| self.top_popup() != Some(*opener));
        if orphaned && let Some((_, question)) = self.popup_question.take() {
            let (req, reply) = question.into_request();
            self.enqueue_prompt(*req, reply);
        }
    }

    /// Gives the question over a pop-up its unattended answer; used when
    /// the UI is about to go away without a human to ask.
    pub(crate) fn abandon_popup_question(&mut self) {
        if let Some((_, question)) = self.popup_question.take() {
            question.abandon();
        }
    }

    /// Moves the notifications list's selection with `step`; a notification
    /// opened over or beside the list then shows the new selection, which
    /// reads it.
    fn move_notice_selection(&mut self, step: impl FnOnce(&mut NoticeList, &NoticeStore)) {
        let Some(Overlay::Notices(center)) = self.overlay.as_mut() else {
            return;
        };
        if let Some(id) = center.move_selection(self.notices.store(), step) {
            self.notices.change(NoticeChange::read(id));
        }
    }

    fn notice_center_mut(&mut self) -> Option<&mut NoticeCenter> {
        match &mut self.overlay {
            Some(Overlay::Notices(center)) => Some(center),
            _ => None,
        }
    }

    fn help_mut(&mut self) -> Option<&mut Help> {
        match &mut self.overlay {
            Some(Overlay::Help(help)) => Some(help),
            _ => None,
        }
    }

    fn roster(&self) -> Option<&RosterState> {
        match &self.overlay {
            Some(Overlay::Tasks(roster)) => Some(roster),
            _ => None,
        }
    }

    /// The composer's line when it is a single line opening with a
    /// sigil the configured prefix accepts, a leading `:::` fence token
    /// skipped: the line the palette is for.
    fn command_line(&self) -> Option<&str> {
        let [line] = self.composer.lines() else {
            return None;
        };
        let unfenced = line.trim_start();
        let unfenced = match unfenced.strip_prefix(":::") {
            Some(rest) if rest.starts_with(' ') => rest.trim_start(),
            _ => unfenced,
        };
        let first = unfenced.chars().next()?;
        self.config
            .command_prefix
            .accepts(first)
            .then_some(line.as_str())
    }

    /// Opens, refreshes or closes the palette after an edit of the
    /// composer; an edit under another band closes that band. With the
    /// context in hand the rows include arguments and macros; mid-turn
    /// they are the commands the snapshot allows and the cached `.mesh`
    /// arguments.
    pub(crate) fn refresh_palette(&mut self, ctx: Option<&RequestContext>) {
        if !self.palette_dirty {
            return;
        }
        self.palette_dirty = false;
        let palette = match self.command_line() {
            Some(line) if self.prompts.is_empty() => PaletteState::build_from(
                line,
                self.config.command_prefix,
                self.palette_snapshot,
                &self.macros,
                ctx.map_or(
                    ArgumentSource::Cached(&self.mesh_arguments),
                    ArgumentSource::Live,
                ),
            ),
            _ => None,
        };
        self.view = match palette {
            Some(palette) => View::Palette(palette),
            None => View::Composer,
        };
        self.schedule_frame();
    }

    fn close_view(&mut self) {
        self.view = View::Composer;
        self.palette_dirty = false;
    }

    /// Puts a history entry in the composer. Walking the history is not
    /// an edit: the palette stays closed so the next Up or Down keeps
    /// walking, and it reopens with the first real edit. The cursor ends
    /// after the text, so Up climbs a multi-line entry before it steps
    /// to an older one.
    fn recall_history_entry(&mut self, text: &str) {
        self.composer.set_text(text);
        self.pasted_images.clear();
        self.close_view();
        self.schedule_frame();
    }

    fn record_history(&mut self, line: &str) {
        self.history.push(line);
        if let Some(path) = &self.history_file
            && let Err(err) = history::append(path, line)
        {
            warn!("Failed to write the history at {}: {err}", path.display());
        }
    }

    /// Takes the trimmed draft out of the composer and into the history;
    /// None when there is nothing but whitespace.
    fn take_composer_line(&mut self) -> Option<String> {
        let line = self.clear_sent_draft()?;
        self.record_history(&line);
        Some(line)
    }

    /// Empties the composer the way sending a line does and returns the
    /// trimmed draft; None when there is nothing but whitespace.
    fn clear_sent_draft(&mut self) -> Option<String> {
        let text = self.composer_text();
        if text.trim().is_empty() {
            return None;
        }
        self.composer.clear();
        self.forget_pasted_images();
        self.palette_dirty = true;
        self.transcript.clear_focus();
        // The next line is typed, so the vi layer starts it in insert.
        self.vi_mode = self.vi_mode.map(|_| ViMode::Insert);
        Some(text.trim().to_string())
    }

    fn submit_composer(&mut self) -> Option<Command> {
        if self.take_ui_command() {
            return None;
        }
        let images = std::mem::take(&mut self.pasted_images);
        self.take_composer_line()
            .map(|line| Command::Submit(line, images))
    }

    /// Numbers a paste's images against the draft being edited when it
    /// lands, so two pastes in flight keep the order they arrive in. The
    /// result goes into the composer whatever has opened over it since the
    /// key was pressed, since the draft is what the key was pressed in.
    fn paste_prepared(&mut self, prepared: PreparedPaste) {
        match place_prepared_paste(prepared, &mut self.pasted_images) {
            PasteOutcome::InsertText(text) => {
                let text = text.replace("\r\n", "\n").replace('\r', "\n");
                self.composer.insert_str(&text);
                self.palette_dirty = true;
                self.schedule_frame();
            }
            PasteOutcome::Nothing => {}
            PasteOutcome::Error(text) => {
                self.transcript.push_notice(
                    self.notice_merge_from(),
                    NoticeKind::ToolWarning,
                    text,
                );
            }
        }
    }

    fn queue_composer(&mut self) -> Option<Command> {
        if self.exiting {
            return None;
        }
        if self.take_ui_command() {
            return None;
        }
        if self.keep_draft_the_model_cannot_see() {
            return None;
        }
        // A UI command gets this far only when a macro of that name
        // shadows it, and the macro waits like any other.
        let now = matches!(
            command_timing::lookup(&self.composer_text(), self.config.command_prefix),
            Some((name, Timing::Now | Timing::Deferred))
                if !matches!(
                    name.strip_prefix('.'),
                    Some(KEYS_COMMAND | THREADS_COMMAND | RUNS_COMMAND | NOTIFICATIONS_COMMAND)
                )
        );
        if now {
            return self.take_composer_line().map(Command::RunNow);
        }
        self.hold_composer_line()
            .map(|line| Command::Queue(line.text, line.images))
    }

    /// A draft naming a pasted image stays in the composer, with the
    /// refusal a send after the turn would get, while the model does not
    /// accept images.
    fn keep_draft_the_model_cannot_see(&mut self) -> bool {
        let Some(refusal) = self.images_refused.clone() else {
            return false;
        };
        let text = self.composer_text();
        if recorded_placeholder_indices(&text, self.pasted_images.len())
            .next()
            .is_none()
        {
            return false;
        }
        self.transcript
            .push_notice(self.notice_merge_from(), NoticeKind::ToolWarning, refusal);
        true
    }

    /// Takes a draft that is the `.keys`, `.threads`, `.runs` or
    /// `.notifications` command, or an area's command whose bare line opens
    /// its pop-up, and nothing else out of the composer, as any sent line
    /// is, and opens the key help, the thread picker, the runs screen, the
    /// notifications list or the pop-up in place of sending it. The plain
    /// REPL shares the history file and knows none of these, so the line is
    /// kept in this session's history only. An enabled macro of the same
    /// name wins: the line is left for the REPL, which runs the macro.
    fn take_ui_command(&mut self) -> bool {
        let text = self.composer_text();
        let command = self.config.command_prefix.normalize(text.trim());
        let Some(name) = command
            .as_deref()
            .and_then(|command| command.strip_prefix('.'))
        else {
            return false;
        };
        let popup = PopupId::from_command(name).filter(|id| id.opens_on_bare_command());
        if popup.is_none()
            && ![
                KEYS_COMMAND,
                THREADS_COMMAND,
                RUNS_COMMAND,
                NOTIFICATIONS_COMMAND,
            ]
            .contains(&name)
        {
            return false;
        }
        if self.macros.iter().any(|(macro_name, _)| macro_name == name) {
            return false;
        }
        if let Some(line) = self.clear_sent_draft() {
            self.history.push(&line);
        }
        match popup {
            Some(id) => self.open_popup(id, None),
            None => match name {
                KEYS_COMMAND => self.push_overlay(Overlay::Help(Help::default())),
                THREADS_COMMAND => self.open_threads(),
                RUNS_COMMAND => self.open_runs(),
                _ => self.open_notices(),
            },
        }
        true
    }

    /// Holds the draft for the running turn. A prompt is returned for the
    /// loop, which offers it to the model; a command only waits, and the
    /// commands `take_ui_command` takes open their view without waiting.
    fn hold_composer_line(&mut self) -> Option<QueuedLine> {
        if self.take_ui_command() {
            return None;
        }
        self.hold_draft_line()
    }

    /// Holds the draft for the running turn as it stands, without
    /// opening the view a `.keys` or `.threads` draft names.
    fn hold_draft_line(&mut self) -> Option<QueuedLine> {
        let images = self.pasted_images.clone();
        let line = self.take_composer_line()?;
        let command = is_command(&line, self.config.command_prefix);
        let line = QueuedLine {
            text: line,
            images,
            command,
        };
        self.queued.push(line.clone());
        (!command).then_some(line)
    }

    /// Takes the newest held line back into the composer. A draft under
    /// it is not lost: it joins the end of the queue, so the two trade
    /// places.
    fn edit_queued(&mut self) -> Option<Command> {
        if self.queued.is_empty() || self.keep_draft_the_model_cannot_see() {
            return None;
        }
        let line = self.queued.pop()?;
        let draft = self.hold_composer_line();
        self.set_composer_text(&line.text);
        self.forget_pasted_images();
        self.pasted_images = line.images.clone();
        let held = (!line.command).then_some(line);
        if held.is_none() && draft.is_none() {
            return None;
        }
        Some(Command::Unqueue { held, draft })
    }

    /// Puts an opened notification's next step in the composer, spelled
    /// in the prefix in use, and closes the notification and the list. A
    /// draft there is not lost: during a turn it is held for the turn as
    /// `edit_queued` holds one, and otherwise it goes to the history,
    /// where Up brings it back. A draft the model cannot take stays, and
    /// the refusal shows over the transcript the views closed to reveal.
    fn next_step_to_composer(&mut self, next_step: &str) -> Option<Command> {
        // The composer is hidden under a pending question.
        if self.prompts.front().is_some() {
            return None;
        }
        if matches!(self.overlay, Some(Overlay::Notices(_))) {
            self.pop_overlay();
        }
        if self.keep_draft_the_model_cannot_see() {
            return None;
        }
        let draft = if self.turn.is_some() {
            self.hold_draft_line()
        } else {
            self.take_composer_line();
            None
        };
        let command = self
            .config
            .command_prefix
            .render_hints(next_step)
            .into_owned();
        self.composer.set_text_to_fill_in(&command);
        self.composer_text_replaced();
        self.forget_pasted_images();
        draft.map(|draft| Command::Unqueue {
            held: None,
            draft: Some(draft),
        })
    }

    /// An interrupt, or the quit that follows one, is for everything the
    /// user lined up, not just the turn that is running.
    fn drop_queued(&mut self) {
        let dropped = self.queued.len();
        if dropped > 0 {
            self.queued.clear();
            self.transcript.push_notice(
                self.notice_merge_from(),
                NoticeKind::Interrupted,
                format!("Dropped {dropped} queued line(s)"),
            );
        }
    }

    /// The target row's whole output for the loop to put on the
    /// clipboard, or a notice saying why there is none. Over a child's
    /// thread the target is that thread's focused row.
    fn copy_tool_output(&mut self) -> Option<Command> {
        let copied = match self.pager().filter(|pager| pager.child_session().is_some()) {
            Some(pager) => pager.focused_child_cell(&self.child_live),
            None => {
                let floor = self.transcript.view_floor();
                cells::copy_target(
                    &self.transcript.cells()[floor..],
                    self.transcript
                        .focus()
                        .and_then(|focus| focus.checked_sub(floor)),
                )
            }
        }
        .and_then(Cell::copied_output);
        let notice = match copied {
            None => "No tool call to copy: focus one with Ctrl+Up or a click".to_string(),
            Some(copied) if copied.text.is_empty() => {
                format!("Nothing to copy from {}", copied.from)
            }
            Some(copied) => {
                return Some(Command::Copy {
                    text: copied.text,
                    from: copied.from,
                    dropped: copied.dropped,
                });
            }
        };
        self.transcript
            .push_notice(self.notice_merge_from(), NoticeKind::ToolWarning, notice);
        None
    }

    /// Whether a left-button event belongs to the composer: a press on
    /// its text, or any event of a drag that such a press started.
    fn composer_takes(&self, mouse: MouseEvent) -> bool {
        match mouse.kind {
            MouseEventKind::Down(_) => self
                .composer_area
                .is_some_and(|area| area.contains(Position::new(mouse.column, mouse.row))),
            _ => self.composer.mouse_selecting(),
        }
    }

    /// A left-button press, drag or release over the composer, selecting
    /// with the composer's own cursor. The press clears any transcript
    /// selection, and the release copies what was selected; a click with
    /// no drag only moves the cursor.
    fn select_in_composer(&mut self, mouse: MouseEvent) -> Option<Command> {
        let area = self.composer_area;
        let (column, row) = (mouse.column, mouse.row);
        let mut copied = None;
        match (mouse.kind, area) {
            (MouseEventKind::Down(_), Some(area)) => {
                self.selection.clear();
                self.composer.press_at(area, column, row);
            }
            (MouseEventKind::Drag(_), Some(area)) => self.composer.drag_to(area, column, row),
            (MouseEventKind::Up(_), _) => {
                if let Some(area) = area {
                    self.composer.drag_to(area, column, row);
                }
                copied = self.composer.release_mouse();
            }
            _ => {}
        }
        self.schedule_frame();
        copied.map(copy_from_composer)
    }

    /// A left-button press, drag or release over `region`. A press starts
    /// a selection (a second or third on one cell takes the word or the
    /// line), a drag moves its head and scrolls the region a line when
    /// held on its top or bottom row, and the release copies it. A press
    /// and release with no drag between is a click, which folds a row.
    fn select_with_mouse(&mut self, region: Region, mouse: MouseEvent) -> Option<Command> {
        let at = (mouse.column, mouse.row);
        match mouse.kind {
            MouseEventKind::Down(_) => match self.selection_pos(region, at) {
                Some(pos) => {
                    let clicks = self.selection.press(region, pos, at, self.clock.now());
                    if clicks > 1 {
                        let (start, end) = if clicks == 2 {
                            selection::word_at(&self.selection_rows(region, pos, pos), pos)
                        } else {
                            selection::line_at(&self.line_rows(region, pos), pos)
                        };
                        self.selection.widen(start, end);
                    }
                }
                None => {
                    self.selection.clear();
                }
            },
            MouseEventKind::Drag(_) => {
                if self.selection.current().map(|selection| selection.region) != Some(region) {
                    return None;
                }
                if let Some(pos) = self.selection_pos(region, at) {
                    self.selection.drag(pos);
                }
                let area = match region {
                    Region::Transcript => self.transcript.area(),
                    Region::Pager => self.frame_area.map(Pager::body).unwrap_or_default(),
                };
                let edge = if mouse.row <= area.top() {
                    -1
                } else if mouse.row + 1 >= area.bottom() {
                    1
                } else {
                    0
                };
                if edge != 0 && self.selection.dragging() {
                    match region {
                        Region::Transcript => self.transcript.scroll_lines(edge),
                        Region::Pager => {
                            if let Some(pager) = self.pager_mut() {
                                pager.scroll(edge);
                            }
                        }
                    }
                }
            }
            _ => {
                if self.selection.current().map(|selection| selection.region) == Some(region)
                    && let Some(pos) = self.selection_pos(region, at)
                {
                    self.selection.drag(pos);
                }
                let selection = match self.selection.release() {
                    Release::Copy(selection) => selection,
                    Release::Click(pressed, pos)
                        if pressed == region && self.selection_pos(region, at) == Some(pos) =>
                    {
                        match region {
                            Region::Transcript => self.transcript.click(mouse.column, mouse.row),
                            Region::Pager => {
                                if let (Some(Overlay::Pager(pager)), Some(area)) =
                                    (self.overlay.as_mut(), self.frame_area)
                                {
                                    pager.click(
                                        &mut self.child_live,
                                        mouse.column,
                                        mouse.row,
                                        area,
                                    );
                                }
                            }
                        }
                        self.schedule_frame();
                        return None;
                    }
                    Release::Click(..) | Release::Nothing => return None,
                };
                self.schedule_frame();
                if selection.region != region {
                    return None;
                }
                let (start, end) = selection.range();
                let rows = self.selection_rows(region, start, end);
                let text = selection::extract(&rows, start, end);
                return (!text.is_empty()).then(|| Command::Copy {
                    text,
                    from: "the selection".to_string(),
                    dropped: 0,
                });
            }
        }
        self.schedule_frame();
        None
    }

    /// The selection position under screen cell `at` of `region`.
    fn selection_pos(&self, region: Region, (column, row): (u16, u16)) -> Option<Pos> {
        match region {
            Region::Transcript => self.transcript.pos_at(column, row),
            Region::Pager => self
                .pager()
                .zip(self.frame_area)
                .and_then(|(pager, area)| pager.pos_at(column, row, area)),
        }
    }

    /// The rows of `region` from `start`'s to `end`'s, as the copy reads
    /// them.
    fn selection_rows(&mut self, region: Region, start: Pos, end: Pos) -> Vec<selection::Row> {
        match region {
            Region::Transcript => {
                self.transcript
                    .selection_rows(start.cell, end.cell, &mut self.renderer)
            }
            Region::Pager => self
                .pager()
                .map(|pager| pager.selection_rows(start.row, end.row))
                .unwrap_or_default(),
        }
    }

    /// Rows enough for [`selection::line_at`] to find the whole line
    /// `pos` is on: a transcript cell holds its own wrapped lines, a
    /// pager row needs its neighbours.
    fn line_rows(&mut self, region: Region, pos: Pos) -> Vec<selection::Row> {
        match region {
            Region::Transcript => self.selection_rows(region, pos, pos),
            Region::Pager => self
                .pager()
                .map(|pager| pager.line_rows(pos.row))
                .unwrap_or_default(),
        }
    }

    /// Takes the band's highlighted row: the palette's into the typed
    /// token, the search's into the composer, the rewind picker's to
    /// the loop. The palette with no highlight lets the Enter do what
    /// it does without a band: submit when idle, queue during a turn.
    fn accept_popup(&mut self) -> Option<Command> {
        match &self.view {
            View::HistorySearch(search) => {
                let chosen = search.highlighted().map(str::to_string);
                match chosen {
                    Some(text) => self.recall_history_entry(&text),
                    None => self.close_view(),
                }
                self.end_history_walk();
                None
            }
            View::Rewind(rewind) => {
                let chosen = rewind.chosen().map(Command::Rewind);
                self.close_view();
                chosen
            }
            View::Palette(palette) => {
                if palette.highlighted().is_none() {
                    return if self.turn.is_some() || self.exiting {
                        self.queue_composer()
                    } else {
                        self.submit_composer()
                    };
                }
                // The band may outlive the line it was built on (an
                // editor's result, a rewind's prefill); a range the line
                // no longer has names nothing, so the band just closes.
                let accepted = self.command_line().and_then(|line| palette.accept(line));
                self.close_view();
                if let Some(text) = accepted {
                    self.set_composer_text(&text);
                }
                None
            }
            View::Composer => None,
        }
    }

    pub(crate) fn handle_input(&mut self, input: TermInput) -> Option<Command> {
        // Input the user made settles the welcome sweep at once; a resize
        // or an event the UI ignores leaves it running.
        if matches!(input, TermInput::Paste(_) | TermInput::Mouse(_)) {
            self.settle_welcome_sweep();
        }
        match input {
            TermInput::Key(key) => self.handle_key(key),
            TermInput::Paste(text) => {
                self.last_keystroke = Some(self.clock.now());
                // Terminals deliver a multi-line paste with the line ends
                // they use themselves (CR, CRLF or LF); the composer and
                // the field take one shape.
                let text = text.replace("\r\n", "\n").replace('\r', "\n");
                match self.layer() {
                    // Only the find field takes it; the widgets under the
                    // pager are out of sight.
                    Layer::Overlay(OverlayKind::Pager(_)) => {
                        if let Some(pager) = self.pager_mut() {
                            pager.paste(&text);
                        }
                    }
                    // A pop-up's filter or field takes it as typed text.
                    Layer::Overlay(
                        OverlayKind::Popup(PopupPane::Form | PopupPane::Filter)
                        | OverlayKind::SignIn(PopupPane::Form | PopupPane::Filter),
                    ) => {
                        let command = self.popup_paste(&text);
                        self.schedule_frame();
                        return command;
                    }
                    // The help and the other pop-up panes have the keyboard,
                    // so a paste reaches nothing under them, as a typed key
                    // would not.
                    Layer::Overlay(
                        OverlayKind::Help
                        | OverlayKind::Tasks
                        | OverlayKind::Threads
                        | OverlayKind::Todo { .. }
                        | OverlayKind::Notices
                        | OverlayKind::Notice(_)
                        | OverlayKind::Popup(_)
                        | OverlayKind::SignIn(_),
                    ) => {
                        return None;
                    }
                    Layer::Overlay(OverlayKind::Runs) => self.runs.paste(&text),
                    // A confirm has no field, and the composer is hidden
                    // under the modal: a paste there would land where the
                    // user cannot see it.
                    Layer::Modal(_) => {
                        if let Some(field) = self
                            .prompts
                            .front_mut()
                            .and_then(|prompt| prompt.field.as_mut())
                        {
                            field.insert_str(text.replace('\n', " "));
                        }
                    }
                    Layer::Band(_) | Layer::Composer => {
                        self.composer.insert_str(&text);
                        self.palette_dirty = true;
                    }
                }
                self.schedule_frame();
                None
            }
            TermInput::Resize => {
                self.schedule_frame();
                None
            }
            TermInput::Mouse(mouse) => {
                let layer = self.layer();
                // A press or release the composer does not take ends a drag
                // it started: an overlay opened while the button was down
                // gets the release, which still copies the drag, and a
                // release the terminal never sent is followed by a press
                // somewhere else. Left latched, the composer would take
                // every later drag. Such a press also drops the composer's
                // selection, so Alt+C copies what the user picked last.
                let to_composer =
                    matches!(layer, Layer::Modal(_) | Layer::Band(_) | Layer::Composer)
                        && self.composer_takes(mouse);
                if !to_composer {
                    match mouse.kind {
                        MouseEventKind::Up(MouseButton::Left)
                            if self.composer.mouse_selecting() =>
                        {
                            self.schedule_frame();
                            return self.composer.release_mouse().map(copy_from_composer);
                        }
                        MouseEventKind::Down(MouseButton::Left) => {
                            if self.composer.has_selection() {
                                self.schedule_frame();
                            }
                            self.composer.cancel_selection();
                        }
                        _ => {}
                    }
                }
                match layer {
                    Layer::Overlay(OverlayKind::Pager(PagerMode::Browse))
                        if is_left_button(mouse.kind) =>
                    {
                        return self.select_with_mouse(Region::Pager, mouse);
                    }
                    Layer::Overlay(OverlayKind::Threads)
                        if mouse.kind == MouseEventKind::Down(MouseButton::Left) =>
                    {
                        if let Some(Overlay::Threads(threads)) = self.overlay.as_mut() {
                            threads.click(mouse.column, mouse.row, &mut self.thread_folds);
                        }
                    }
                    Layer::Overlay(OverlayKind::Tasks)
                        if mouse.kind == MouseEventKind::Down(MouseButton::Left) =>
                    {
                        if let Some(Overlay::Tasks(roster)) = self.overlay.as_mut() {
                            roster.click(mouse.column, mouse.row);
                        }
                    }
                    // Beside an opened notification the wheel moves the
                    // list while the list has the focus, as j/k do.
                    Layer::Overlay(OverlayKind::Notice(NoticeFocus::List)) => {
                        let step = match mouse.kind {
                            MouseEventKind::ScrollUp => -1,
                            MouseEventKind::ScrollDown => 1,
                            _ => return None,
                        };
                        self.move_notice_selection(|list, store| list.move_by(step, store));
                    }
                    Layer::Overlay(OverlayKind::Runs) => {
                        let step = match mouse.kind {
                            MouseEventKind::ScrollUp => -1,
                            MouseEventKind::ScrollDown => 1,
                            _ => return None,
                        };
                        self.runs.move_by(step);
                    }
                    Layer::Overlay(_) => {
                        let delta = match mouse.kind {
                            MouseEventKind::ScrollUp => -WHEEL_LINES,
                            MouseEventKind::ScrollDown => WHEEL_LINES,
                            _ => return None,
                        };
                        if let Some(overlay) = self.overlay.as_mut() {
                            overlay.scroll(delta, &self.thread_folds, self.notices.store());
                        }
                    }
                    Layer::Band(_) | Layer::Composer
                        if mouse.kind == MouseEventKind::Down(MouseButton::Left)
                            && self.todo.title_contains(mouse.column, mouse.row) =>
                    {
                        self.push_overlay(Overlay::Todo(TodoPopup::default()));
                    }
                    Layer::Modal(_)
                        if matches!(
                            mouse.kind,
                            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                        ) && !self.front_question_fits()
                            && self.question_area.is_some_and(|given| {
                                given.contains(Position::new(mouse.column, mouse.row))
                            }) =>
                    {
                        let delta = if mouse.kind == MouseEventKind::ScrollUp {
                            -WHEEL_LINES
                        } else {
                            WHEEL_LINES
                        };
                        self.scroll_question(|prompt, given| prompt.scroll_question(delta, given));
                    }
                    Layer::Modal(_) | Layer::Band(_) | Layer::Composer => match mouse.kind {
                        MouseEventKind::ScrollUp if self.todo.contains(mouse.column, mouse.row) => {
                            self.todo.scroll(-WHEEL_LINES);
                        }
                        MouseEventKind::ScrollDown
                            if self.todo.contains(mouse.column, mouse.row) =>
                        {
                            self.todo.scroll(WHEEL_LINES);
                        }
                        MouseEventKind::ScrollUp => self.transcript.scroll_lines(-WHEEL_LINES),
                        MouseEventKind::ScrollDown => self.transcript.scroll_lines(WHEEL_LINES),
                        kind if is_left_button(kind) && self.composer_takes(mouse) => {
                            return self.select_in_composer(mouse);
                        }
                        kind if is_left_button(kind) => {
                            return self.select_with_mouse(Region::Transcript, mouse);
                        }
                        _ => return None,
                    },
                }
                self.schedule_frame();
                None
            }
            TermInput::Ignored => None,
        }
    }

    pub(crate) fn handle_key(&mut self, key: KeyEvent) -> Option<Command> {
        self.settle_welcome_sweep();
        // The Esc that backs out of the leader does nothing else.
        let esc = key.code == KeyCode::Esc && key.modifiers.is_empty() && !self.leader_active();
        // Like the composer's, a question field's selection takes the
        // first Esc, so the typed answer survives; the next one cancels.
        if esc
            && self.overlay.is_none()
            && self
                .prompts
                .front_mut()
                .is_some_and(PendingPrompt::cancel_field_selection)
        {
            self.schedule_frame();
            return None;
        }
        let composer_cleared = esc && self.composer.has_selection();
        if composer_cleared {
            self.composer.cancel_selection();
        }
        let cleared = self.selection.clear() || composer_cleared;
        if cleared {
            self.schedule_frame();
        }
        let action = keys::map_key(key, &self.key_context());
        self.leader_armed = false;
        // An Esc with nothing to do but clear the selection stops there;
        // one that would interrupt, cancel or close goes on to do it.
        if cleared && esc && matches!(action, Action::IdleEsc | Action::Nothing) {
            return None;
        }
        // Every key pressed while no question is up re-arms the idle gate,
        // the ignored ones included: an Enter tapped during a turn is a
        // keystroke the user is still making when the confirm appears. So
        // does a key a modal ignores: typing that runs on under a confirm
        // is not idleness either. Hotkeys answering a modal do not count;
        // `answer_front` re-arms for the next queued question instead. Nor
        // do the view keys a modal lets through: scrolling back to reread
        // is not typing.
        if self.prompts.is_empty() || action == Action::Nothing {
            self.last_keystroke = Some(self.clock.now());
        }
        // The two-key sequences only count consecutive presses.
        if action != Action::IdleEsc {
            self.last_esc = None;
        }
        if action != Action::ViDeleteLine {
            self.vi_pending_d = false;
        }
        let command = match action {
            Action::Submit => self.submit_composer(),
            Action::QueueInput => self.queue_composer(),
            Action::EditQueued => self.edit_queued(),
            Action::InsertNewline => {
                self.composer.insert_newline();
                self.palette_dirty = true;
                None
            }
            Action::ClearComposer => {
                self.set_composer_text("");
                self.forget_pasted_images();
                None
            }
            Action::DeleteToLineHead => {
                if let Some(field) = self.prompts.front_mut().and_then(|p| p.field.as_mut()) {
                    self.last_keystroke = Some(self.clock.now());
                    field.delete_line_by_head();
                } else {
                    self.composer.delete_line_by_head();
                    self.palette_dirty = true;
                }
                None
            }
            Action::Undo => {
                if let Some(field) = self.prompts.front_mut().and_then(|p| p.field.as_mut()) {
                    self.last_keystroke = Some(self.clock.now());
                    field.undo();
                } else {
                    self.composer.undo();
                    self.palette_dirty = true;
                }
                None
            }
            Action::Interrupt => {
                self.transcript.clear_focus();
                (!self.exiting).then_some(Command::Interrupt)
            }
            Action::InterruptDroppingHeld => {
                self.transcript.clear_focus();
                self.drop_queued();
                (!self.exiting).then_some(Command::InterruptDroppingHeld)
            }
            Action::CancelCommand => (!self.exiting).then_some(Command::Cancel),
            Action::IdleEsc => {
                self.idle_esc();
                None
            }
            Action::Quit => {
                self.drop_queued();
                (!self.exiting).then_some(Command::Quit)
            }
            Action::Suspend => (!self.exiting).then_some(Command::Suspend),
            Action::OpenEditor => (!self.exiting).then_some(Command::OpenEditor),
            Action::ScheduleFrame => Some(Command::Redraw),
            Action::CopyToolOutput => self.copy_tool_output(),
            Action::CopyComposerSelection => self.composer.selected_text().map(copy_from_composer),
            Action::ToggleRichView => {
                self.toggle_rich_view();
                None
            }
            Action::PasteImage => Some(Command::PasteImage),
            Action::Answer(answer) => {
                self.answer_front(answer);
                None
            }
            Action::AnswerYesForSession => {
                if let Some(prompt) = self.prompts.front() {
                    self.prompt_memory.remember(&prompt.req);
                }
                self.answer_front(PromptAnswer::Confirmed(true));
                None
            }
            Action::SubmitModalInput => {
                if let Some(answer) = self.prompts.front().map(PendingPrompt::field_answer) {
                    self.answer_front(answer);
                }
                None
            }
            Action::SubmitModalChoice => {
                if let Some(prompt) = self.prompts.front_mut() {
                    match prompt.choice() {
                        Some(answer) => self.answer_front(answer),
                        // A closed select with no options has no row to
                        // land on and no custom row to fall back to: the
                        // caller asked an unanswerable question.
                        None if prompt.req.closed => self.answer_front(PromptAnswer::Cancelled),
                        // The select's cursor is on the custom row: the
                        // field opens with a fresh gate, so the Enter that
                        // opened it cannot also send an empty answer.
                        None => {
                            prompt.open_custom_field();
                            let now = self.clock.now();
                            self.last_keystroke = Some(now);
                            self.front_since = Some(now);
                        }
                    }
                }
                None
            }
            Action::ModalMove(delta) => {
                if let Some(prompt) = self.prompts.front_mut() {
                    prompt.move_cursor(delta);
                }
                None
            }
            Action::ModalToggle => {
                if let Some(prompt) = self.prompts.front_mut() {
                    prompt.toggle_cursor();
                }
                None
            }
            Action::ModalJump(index) => {
                if let Some(prompt) = self.prompts.front_mut()
                    && index < prompt.req.options.len()
                {
                    prompt.cursor = index;
                    if let Some(answer) = prompt.choice() {
                        self.answer_front(answer);
                    }
                }
                None
            }
            Action::ModalInput(key) => {
                self.last_keystroke = Some(self.clock.now());
                if let Some(field) = self.prompts.front_mut().and_then(|p| p.field.as_mut()) {
                    field.input(key);
                }
                None
            }
            Action::ComposerInput(key) => {
                // Normal mode's Backspace, Delete and bare arrows would
                // otherwise delete or grow a mouse selection.
                if self.vi_mode == Some(ViMode::Normal)
                    && !key.modifiers.contains(KeyModifiers::SHIFT)
                {
                    self.composer.cancel_selection();
                }
                let deleted = self
                    .composer
                    .delete_placeholder(key, self.pasted_images.len());
                // Tab on a command line asks for the palette rather than
                // indenting the command.
                if !deleted && (key.code != KeyCode::Tab || self.command_line().is_none()) {
                    self.composer.input(key);
                }
                self.palette_dirty = true;
                None
            }
            Action::HistoryPrev => {
                let draft = self.composer_text();
                let starting = !self.history.is_walking();
                if let Some(entry) = self.history.prev(&draft).map(str::to_string) {
                    if starting {
                        self.stashed_pasted_images = std::mem::take(&mut self.pasted_images);
                    }
                    self.recall_history_entry(&entry);
                }
                None
            }
            Action::HistoryNext => {
                if let Some(text) = self.history.next() {
                    self.recall_history_entry(&text);
                    if !self.history.is_walking() {
                        self.pasted_images = std::mem::take(&mut self.stashed_pasted_images);
                    } else if self.composer.lines().len() > 1 {
                        // Mirrors Up: Down descends the newer entry from its
                        // top line before it steps newer again.
                        self.composer.move_cursor_to_start();
                    }
                }
                None
            }
            Action::OpenHistorySearch => {
                self.view = View::HistorySearch(SearchState::new(&self.history));
                None
            }
            Action::PaletteMove(delta) => {
                match &mut self.view {
                    View::Composer => {}
                    View::Palette(palette) => palette.move_highlight(delta),
                    View::HistorySearch(search) => search.move_highlight(delta),
                    View::Rewind(rewind) => rewind.move_highlight(delta),
                }
                None
            }
            Action::PaletteAccept => self.accept_popup(),
            Action::ClosePopup => {
                self.close_view();
                None
            }
            Action::PopupChar(c) => {
                if let View::HistorySearch(search) = &mut self.view {
                    search.push_char(c, &self.history);
                }
                None
            }
            Action::PopupBackspace => {
                if let View::HistorySearch(search) = &mut self.view {
                    search.pop_char(&self.history);
                }
                None
            }
            Action::ViNormal => {
                self.vi_mode = Some(ViMode::Normal);
                None
            }
            Action::ViInsert { append } => {
                // The next typed character would replace a standing
                // mouse selection, whichever key entered insert mode.
                self.composer.cancel_selection();
                if let Some(motion) = append {
                    self.composer.move_cursor_to_append(motion);
                }
                self.vi_mode = Some(ViMode::Insert);
                None
            }
            Action::ViMotion(motion) => {
                self.composer.move_cursor(motion);
                None
            }
            Action::ViDeleteChar => {
                self.composer.delete_next_char();
                self.palette_dirty = true;
                None
            }
            Action::ViDeleteLine => {
                if self.vi_pending_d {
                    self.composer.delete_line();
                    self.palette_dirty = true;
                }
                self.vi_pending_d = !self.vi_pending_d;
                None
            }
            Action::ToggleTodo => {
                self.todo.toggle();
                None
            }
            Action::TodoPage(direction) => {
                if self.todo.visible() {
                    self.todo.page(direction);
                } else {
                    self.transcript.scroll_page(direction);
                }
                None
            }
            Action::ToggleTodoPopup => {
                if let Some(Overlay::Todo(_)) = self.overlay {
                    self.pop_overlay();
                } else {
                    self.push_overlay(Overlay::Todo(TodoPopup::default()));
                }
                None
            }
            Action::ToggleNoticeMute => {
                self.notices.toggle_mute();
                None
            }
            Action::OpenNotices => {
                self.open_notices();
                None
            }
            Action::CloseNotices | Action::CloseNotice => {
                if let Some(center) = self.notice_center_mut()
                    && center.close_one_layer()
                {
                    self.pop_overlay();
                }
                None
            }
            Action::NoticesMove(delta) => {
                self.move_notice_selection(|list, store| list.move_by(delta, store));
                None
            }
            Action::NoticesPage(direction) => {
                self.move_notice_selection(|list, store| list.page(direction, store));
                None
            }
            Action::OpenNotice => {
                if let Some(Overlay::Notices(center)) = self.overlay.as_mut()
                    && let Some(id) = center.open_selected(self.notices.store())
                {
                    self.notices.change(NoticeChange::read(id));
                }
                None
            }
            Action::DismissNotice => {
                if let Some(Overlay::Notices(center)) = self.overlay.as_mut() {
                    let id = center.dismiss_target(self.notices.store());
                    center.close_opened();
                    if let Some(id) = id {
                        self.notices.change(NoticeChange::dismissed(id));
                    }
                }
                None
            }
            Action::DismissAllNotices => {
                if let Some(center) = self.notice_center_mut() {
                    center.close_opened();
                }
                self.notices
                    .change(NoticeChange::Dismissed(self.notices.store().ids()));
                None
            }
            Action::NoticeScroll(delta) => {
                if let Some(detail) = self.notice_center_mut().and_then(NoticeCenter::opened_mut) {
                    detail.scroll(delta);
                }
                None
            }
            Action::NoticePage(direction) => {
                if let Some(detail) = self.notice_center_mut().and_then(NoticeCenter::opened_mut) {
                    detail.page(direction);
                }
                None
            }
            Action::NoticeToComposer => {
                let next_step = match &self.overlay {
                    Some(Overlay::Notices(center)) => center
                        .opened()
                        .and_then(|detail| self.notices.store().get(detail.id()))
                        .and_then(|notice| notice.next_step().map(str::to_string)),
                    _ => None,
                };
                let claimed = next_step.as_deref().and_then(popups::open_for_line);
                match claimed {
                    // An area opens only with a context to load from, and
                    // never over a question the composer is hidden under.
                    Some((id, focus)) if self.control.is_some() && self.prompts.is_empty() => {
                        if matches!(self.overlay, Some(Overlay::Notices(_))) {
                            self.pop_overlay();
                        }
                        self.open_popup(id, None);
                        if let Some(popup) = self.open_popup_mut(id) {
                            popup.focus(focus);
                        }
                        None
                    }
                    _ => next_step.and_then(|next_step| self.next_step_to_composer(&next_step)),
                }
            }
            Action::FocusNoticeList => {
                let side = self
                    .frame_area
                    .is_some_and(|area| notice_center::side_by_side(area.width));
                if side
                    && let Some(detail) =
                        self.notice_center_mut().and_then(NoticeCenter::opened_mut)
                {
                    detail.set_focus(NoticeFocus::List);
                }
                None
            }
            Action::FocusNoticeBody => {
                if let Some(detail) = self.notice_center_mut().and_then(NoticeCenter::opened_mut) {
                    detail.set_focus(NoticeFocus::Body);
                }
                None
            }
            Action::TodoPopupMove(delta) => {
                if let Some(Overlay::Todo(popup)) = self.overlay.as_mut() {
                    popup.move_highlight(delta, &self.todo);
                }
                None
            }
            Action::TodoPopupFold => {
                if let Some(Overlay::Todo(popup)) = self.overlay.as_mut() {
                    popup.fold_selected(&mut self.todo);
                }
                None
            }
            Action::TodoPopupUnfold => {
                if let Some(Overlay::Todo(popup)) = self.overlay.as_mut() {
                    popup.unfold_selected(&mut self.todo);
                }
                None
            }
            Action::TodoPopupToggleFold => {
                if let Some(Overlay::Todo(popup)) = self.overlay.as_mut() {
                    popup.toggle_selected_fold(&mut self.todo);
                }
                None
            }
            Action::TodoPopupShowReason => {
                if let Some(Overlay::Todo(popup)) = self.overlay.as_mut() {
                    popup.show_reason(&self.todo);
                }
                None
            }
            Action::TodoReasonClose => {
                if let Some(Overlay::Todo(popup)) = self.overlay.as_mut() {
                    popup.close_reason();
                }
                None
            }
            Action::TodoPopupPage(direction) => {
                if let Some(Overlay::Todo(popup)) = self.overlay.as_mut() {
                    popup.page(direction);
                }
                None
            }
            Action::TodoPopupHalfPage(direction) => {
                if let Some(Overlay::Todo(popup)) = self.overlay.as_mut() {
                    popup.half_page(direction);
                }
                None
            }
            Action::TodoPopupTop => {
                if let Some(Overlay::Todo(popup)) = self.overlay.as_mut() {
                    popup.jump_to_top();
                }
                None
            }
            Action::TodoPopupBottom => {
                if let Some(Overlay::Todo(popup)) = self.overlay.as_mut() {
                    popup.jump_to_bottom();
                }
                None
            }
            Action::ToggleRoster => {
                if let Some(Overlay::Tasks(_)) = self.overlay {
                    self.pop_overlay();
                } else {
                    self.push_overlay(Overlay::Tasks(RosterState::new(
                        self.roster_sources.rows(self.tick(), chrono::Utc::now()),
                    )));
                }
                None
            }
            Action::ToggleRuns => {
                if matches!(self.overlay, Some(Overlay::Runs)) {
                    self.close_runs();
                } else {
                    self.open_runs();
                }
                None
            }
            Action::RunsKey(key) => {
                let outcome = runs::runs_key(&mut self.runs, key);
                self.carry_out_runs(outcome)
            }
            Action::ToggleHelp => {
                if matches!(self.overlay, Some(Overlay::Help(_))) {
                    self.pop_overlay();
                } else {
                    self.push_overlay(Overlay::Help(Help::default()));
                }
                None
            }
            Action::HelpScroll(delta) => {
                if let Some(help) = self.help_mut() {
                    help.scroll(delta);
                }
                None
            }
            Action::HelpPage(direction) => {
                if let Some(help) = self.help_mut() {
                    help.page(direction);
                }
                None
            }
            Action::HelpHalfPage(direction) => {
                if let Some(help) = self.help_mut() {
                    help.half_page(direction);
                }
                None
            }
            Action::RosterCancel => {
                self.cancel_focused_task();
                None
            }
            Action::RosterOpen => {
                self.open_focused_task();
                None
            }
            Action::OpenThreads => {
                self.open_threads();
                None
            }
            Action::RosterMove(delta) => {
                if let Some(Overlay::Tasks(roster)) = self.overlay.as_mut() {
                    roster.move_highlight(delta);
                }
                None
            }
            Action::RosterHalfPage(direction) => {
                if let Some(Overlay::Tasks(roster)) = self.overlay.as_mut() {
                    roster.move_half_page(direction);
                }
                None
            }
            Action::RosterUnfold => {
                if let Some(Overlay::Tasks(roster)) = self.overlay.as_mut() {
                    roster.unfold();
                }
                None
            }
            Action::RosterFold => {
                if let Some(Overlay::Tasks(roster)) = self.overlay.as_mut() {
                    roster.fold();
                }
                None
            }
            Action::RosterToggle => {
                if let Some(Overlay::Tasks(roster)) = self.overlay.as_mut() {
                    roster.toggle();
                }
                None
            }
            Action::RosterAnswer => {
                if let Some(RosterRow::Escalation(ask)) =
                    self.roster().and_then(RosterState::focused)
                {
                    self.ask_escalation(ask);
                }
                None
            }
            Action::OpenPager => {
                self.open_pager(Pager::root());
                None
            }
            Action::ClosePager => {
                self.close_pager();
                None
            }
            Action::QuestionScroll(delta) => {
                self.scroll_question(|prompt, given| prompt.scroll_question(delta, given));
                None
            }
            Action::QuestionPage(direction) => {
                self.scroll_question(|prompt, given| prompt.page_question(direction, given));
                None
            }
            Action::QuestionHalfPage(direction) => {
                self.scroll_question(|prompt, given| prompt.half_page_question(direction, given));
                None
            }
            Action::OpenQuestionPager => {
                if let Some(prompt) = self.prompts.front() {
                    let pager =
                        Pager::question(prompt.id, prompt.question_source(), prompt.help_text());
                    self.open_pager(pager);
                }
                None
            }
            Action::ThreadPickerChoose => {
                self.choose_thread();
                None
            }
            Action::PagerScroll(delta) => self.with_pager(|pager| pager.scroll(delta)),
            Action::PagerPage(direction) => self.with_pager(|pager| pager.page(direction)),
            Action::PagerHalfPage(direction) => self.with_pager(|pager| pager.half_page(direction)),
            Action::PagerTop => self.with_pager(Pager::jump_to_top),
            Action::PagerBottom => self.with_pager(Pager::jump_to_bottom),
            Action::PagerFindOpen => self.with_pager(Pager::open_find),
            Action::PagerFindChar(c) => self.with_pager(|pager| pager.find_char(c)),
            Action::PagerFindBackspace => self.with_pager(Pager::find_backspace),
            Action::PagerFindNext { forward } => self.with_pager(|pager| pager.find_next(forward)),
            Action::PagerFindSubmit => self.with_pager(Pager::submit_find),
            Action::PagerFindCancel => self.with_pager(Pager::cancel_find),
            Action::ThreadPickerMove(delta) => {
                if let Some(Overlay::Threads(threads)) = self.overlay.as_mut() {
                    threads.move_highlight(delta, &self.thread_folds);
                }
                None
            }
            Action::ThreadPickerHalfPage(direction) => {
                if let Some(Overlay::Threads(threads)) = self.overlay.as_mut() {
                    threads.move_half_page(direction, &self.thread_folds);
                }
                None
            }
            Action::ThreadPickerUnfold => {
                if let Some(Overlay::Threads(threads)) = self.overlay.as_mut() {
                    threads.unfold(&mut self.thread_folds);
                }
                None
            }
            Action::ThreadPickerFold => {
                if let Some(Overlay::Threads(threads)) = self.overlay.as_mut() {
                    threads.fold(&mut self.thread_folds);
                }
                None
            }
            Action::ThreadPickerToggle => {
                if let Some(Overlay::Threads(threads)) = self.overlay.as_mut() {
                    threads.toggle(&mut self.thread_folds);
                }
                None
            }
            Action::CloseThreadPicker => {
                self.pop_overlay();
                None
            }
            Action::PagerFocusPrev => {
                if let Some(Overlay::Pager(pager)) = self.overlay.as_mut() {
                    pager.step_focus(&self.child_live, false);
                }
                None
            }
            Action::PagerFocusNext => {
                if let Some(Overlay::Pager(pager)) = self.overlay.as_mut() {
                    pager.step_focus(&self.child_live, true);
                }
                None
            }
            Action::PagerToggleFocused => {
                if let Some(Overlay::Pager(pager)) = self.overlay.as_mut() {
                    pager.toggle_focused(&mut self.child_live);
                }
                None
            }
            Action::ScrollLines(delta) => {
                self.transcript.scroll_lines(delta);
                None
            }
            Action::ScrollPage(direction) => {
                self.transcript.scroll_page(direction);
                None
            }
            Action::ScrollToBottom => {
                self.transcript.scroll_to_bottom();
                None
            }
            Action::FocusPrev => {
                self.transcript.focus_prev();
                None
            }
            Action::FocusNext => {
                self.transcript.focus_next();
                None
            }
            Action::ToggleFocused => {
                self.transcript.toggle_focused();
                None
            }
            Action::ClearFocus => {
                self.transcript.clear_focus();
                None
            }
            Action::PopupInput(key) => self.popup_input(key),
            Action::PopupClose => {
                self.pop_overlay();
                None
            }
            Action::ArmLeader => {
                self.leader_armed = true;
                None
            }
            Action::DisarmLeader => None,
            Action::OpenPopup(id) => {
                self.open_popup(id, None);
                None
            }
            Action::TogglePopup(id) => {
                if self.top_popup() == Some(id) {
                    self.close_popups();
                } else {
                    self.open_popup(id, None);
                }
                None
            }
            Action::OpenLastPopup => {
                if let Some(id) = self.last_popup {
                    self.open_popup(id, None);
                }
                None
            }
            Action::Nothing => None,
        };
        self.settle_escalation_answers();
        self.settle_popup_question();
        self.schedule_frame();
        command
    }

    fn with_pager(&mut self, f: impl FnOnce(&mut Pager)) -> Option<Command> {
        if let Some(pager) = self.pager_mut() {
            f(pager);
        }
        None
    }

    /// Settles the running job and agent rows of tasks the supervisor no
    /// longer tracks. Only called with the context in hand, when no turn
    /// can be registering a task its row already shows.
    fn settle_vanished_tasks(&mut self) {
        let tracked = self.roster_sources.task_ids();
        self.transcript
            .settle_vanished(&|id: &str| tracked.contains(id));
    }

    /// Forgets the live thread of every finished child the roster no
    /// longer lists, so collected children free what they held.
    fn prune_child_threads(&mut self) {
        let listed = self.roster_sources.task_ids();
        self.child_live.retain_listed(|id| listed.contains(id));
    }

    /// The live rows of child `agent_id` changed: its thread, if on show,
    /// is laid out again at the next frame.
    fn child_rows_changed(&mut self, agent_id: &str) {
        let Some(pager) = shown_pager(&mut self.overlay, &mut self.overlay_stack) else {
            return;
        };
        if pager
            .child_session()
            .is_some_and(|session_id| self.child_live.session_is_of(session_id, agent_id))
        {
            pager.child_rows_changed();
        }
    }

    /// Readies the running rows of the child thread on show, if any, for
    /// the throbber's next frame; whether it has one.
    fn touch_open_child_running(&mut self) -> bool {
        let Some(pager) = shown_pager(&mut self.overlay, &mut self.overlay_stack) else {
            return false;
        };
        let running = pager
            .child_session()
            .and_then(|session_id| self.child_live.by_session_mut(session_id))
            .is_some_and(ChildThread::forget_running_lines);
        if running {
            pager.child_rows_changed();
        }
        running
    }

    /// Closes the pager, giving back what it was opened from, and frees
    /// the lines it laid out. Closing a pager opened on the front
    /// question counts that question as read once the pager has shown
    /// its last line.
    fn close_pager(&mut self) {
        let Some(Overlay::Pager(pager)) = &self.overlay else {
            return;
        };
        let question = pager.question_id().filter(|_| pager.reached_end());
        self.pop_overlay();
        self.release_pager_lines();
        if let Some(prompt) = self.prompts.front_mut()
            && question == Some(prompt.id)
        {
            prompt.mark_seen();
        }
    }

    fn release_pager_lines(&mut self) {
        cells::release_full_output_caches(self.transcript.cells_for_layout().0);
        self.child_live.release_full_output_caches();
        // Rows that ran under a child's thread hold the throbber frame
        // they were last drawn with.
        self.transcript.touch_running();
    }

    /// Opens `pager` over the tasks or threads pop-up, which closing the
    /// pager gives back. A pager or key help it replaces is dropped, not
    /// stacked: only the pager on screen follows its child's output, so
    /// at most one pop-up (the newest) is kept under it. Choosing the root
    /// thread returns to the transcript view with no pop-up kept.
    fn open_pager(&mut self, pager: Pager) {
        match self.overlay.take() {
            Some(Overlay::Pager(previous)) => {
                // A child's thread giving way to another thread, or to
                // the root, frees what its rows laid out.
                if previous.child_session().is_some() {
                    self.child_live.release_full_output_caches();
                }
            }
            Some(tasks @ Overlay::Tasks(_)) => self.overlay_stack.push(tasks),
            Some(threads @ Overlay::Threads(_)) => {
                if let Some(Overlay::Pager(origin)) = self.overlay_stack.last()
                    && origin.child_session().is_some()
                {
                    self.overlay_stack.pop();
                    self.child_live.release_full_output_caches();
                    if let Some(Overlay::Threads(_)) = self.overlay_stack.last() {
                        self.overlay_stack.pop();
                    }
                }
                if pager.shows_root()
                    && matches!(self.overlay_stack.last(), Some(Overlay::Pager(p)) if p.shows_root())
                {
                    self.pop_overlay();
                    return;
                }
                self.overlay_stack.push(threads);
            }
            Some(
                Overlay::Help(_)
                | Overlay::Todo(_)
                | Overlay::Notices(_)
                | Overlay::Runs
                | Overlay::Popup(_)
                | Overlay::SignIn(_),
            )
            | None => {}
        }
        self.overlay = Some(Overlay::Pager(Box::new(pager)));
    }

    /// Opens the threads pop-up over what is on screen, on the child's
    /// thread the pager shows, if it shows one.
    fn open_threads(&mut self) {
        let on_show = self
            .pager()
            .and_then(Pager::child_session)
            .map(str::to_string);
        let threads = self.list_threads(on_show.as_deref());
        self.push_overlay(Overlay::Threads(threads));
    }

    fn open_runs(&mut self) {
        if !matches!(self.overlay, Some(Overlay::Runs)) {
            self.push_overlay(Overlay::Runs);
            self.runs.opened();
        }
    }

    fn close_runs(&mut self) {
        if matches!(self.overlay, Some(Overlay::Runs)) {
            self.pop_overlay();
            self.runs.closed();
        }
    }

    fn carry_out_runs(&mut self, outcome: RunsOutcome) -> Option<Command> {
        let command = match outcome {
            RunsOutcome::None => None,
            RunsOutcome::Close => {
                self.close_runs();
                None
            }
            RunsOutcome::SetComposer(text) => {
                self.close_runs();
                self.set_composer_text(&text);
                None
            }
            RunsOutcome::Perform(action) => {
                self.runs.perform(action);
                None
            }
            RunsOutcome::Help => {
                self.push_overlay(Overlay::Help(Help::default()));
                None
            }
            RunsOutcome::NewRun => {
                self.runs
                    .open_new_run(self.agent.as_deref(), &self.footer.model);
                None
            }
            RunsOutcome::OpenEditor(text) => Some(Command::EditNewRun(text)),
        };
        self.schedule_frame();
        command
    }

    fn open_notices(&mut self) {
        self.push_overlay(Overlay::Notices(NoticeCenter::new(self.notices.store())));
        self.notices
            .change(NoticeChange::Read(self.notices.store().ids()));
    }

    fn file_notice(
        &mut self,
        source: NoticeSource,
        who: String,
        summary: String,
        body: String,
        next_step: Option<String>,
    ) {
        let received = self.wall().timestamp();
        self.notices
            .file(Notice::new(source, who, summary, body, received).with_next_step(next_step));
    }

    /// Files the notice for a step of a background run, as far as
    /// `runs.notifications` asks. A queued run is filed already read: it
    /// toasts but never waits in the unread count.
    fn file_run_notice(&mut self, hook: HookEvent, run: &RunRecord) {
        let (source, happened) = match hook {
            HookEvent::RunCompleted => (NoticeSource::Run, "finished"),
            HookEvent::RunFailed => (NoticeSource::RunFailed, "failed"),
            HookEvent::RunInterrupted => (NoticeSource::RunFailed, "was killed"),
            HookEvent::RunQueued => (NoticeSource::Run, "queued"),
            _ => return,
        };
        let wanted = match self.config.runs.notifications {
            RunNotifications::All => true,
            RunNotifications::Failures => source == NoticeSource::RunFailed,
            RunNotifications::Off => false,
        };
        if !wanted {
            return;
        }
        let who = run.label.clone().unwrap_or_else(|| run.group.clone());
        let summary = format!("Run {} {happened}", run.id);
        let received = self.wall().timestamp();
        self.notices.file(
            Notice::new(source, who, summary.clone(), summary, received)
                .with_read(hook == HookEvent::RunQueued),
        );
    }

    pub(crate) fn handle_msg(&mut self, msg: UiMsg) {
        if let Some(turn) = self.turn.as_mut()
            && matches!(
                msg,
                UiMsg::TextDelta(_)
                    | UiMsg::StreamDone
                    | UiMsg::AssistantText(_)
                    | UiMsg::ThinkingStarted
                    | UiMsg::ToolNarration { .. }
                    | UiMsg::Busy(Some(_))
            )
        {
            turn.requested = true;
        }
        match msg {
            UiMsg::TextDelta(delta) => self.transcript.stream_delta(&delta),
            UiMsg::StreamDone => self.close_stream(),
            UiMsg::AssistantText(text) => self.transcript.finish_stream(text),
            UiMsg::Notice { kind, text } => {
                self.transcript
                    .push_notice(self.notice_merge_from(), kind, text);
            }
            UiMsg::ToolNarration {
                call_id,
                name,
                args,
                line,
            } => {
                self.close_stream();
                // The todo panel shows what a todo call did; its row
                // would only repeat it.
                if !name.starts_with("todo__") {
                    self.transcript.push(Cell::tool(
                        call_id,
                        &name,
                        &args.join(" "),
                        line,
                        self.clock.now(),
                    ));
                }
            }
            UiMsg::ToolOutput { call_id, bytes } => self.transcript.append_tool_output(
                self.turn_first_cell(),
                self.turn.is_some(),
                call_id,
                &bytes,
            ),
            UiMsg::ToolStarted {
                call_id,
                name,
                args,
            } => self
                .transcript
                .tool_started(self.turn_first_cell(), call_id, name, args),
            UiMsg::ToolFinished {
                call_id,
                ok,
                error,
                duration_ms,
            } => {
                let now = self.clock.now();
                self.transcript.tool_finished(
                    self.turn_first_cell(),
                    now,
                    &call_id,
                    ok,
                    error,
                    duration_ms,
                );
                self.dismiss_prompts(|prompt| prompt.asked_by_call(&call_id));
            }
            UiMsg::ChildToolStarted {
                agent_id,
                node,
                call_id,
                name,
                args,
            } => {
                let now = self.clock.now();
                self.child_live
                    .tool_started(&agent_id, node, call_id, name, args, now);
                self.child_rows_changed(&agent_id);
            }
            UiMsg::ChildToolFinished {
                agent_id,
                node,
                call_id,
                name,
                args,
                ok,
                error,
                duration_ms,
            } => {
                let now = self.clock.now();
                let end = ToolEnd {
                    name,
                    args,
                    ok,
                    error,
                    duration_ms,
                };
                self.child_live
                    .tool_finished(&agent_id, node.as_deref(), &call_id, end, now);
                self.child_rows_changed(&agent_id);
            }
            UiMsg::ChildToolOutput {
                agent_id,
                node,
                call_id,
                chunk,
            } => {
                self.child_live
                    .tool_output(&agent_id, node.as_deref(), &call_id, &chunk);
                self.child_rows_changed(&agent_id);
            }
            UiMsg::ChildNode {
                agent_id,
                node_id,
                node_type,
                state,
            } => {
                let now = self.clock.now();
                self.child_live
                    .node(&agent_id, node_id, node_type, state, now);
                self.child_rows_changed(&agent_id);
            }
            UiMsg::JobStarted { job_id, tool } => self.transcript.start_row(
                self.turn_first_cell(),
                Cell::Job {
                    job_id,
                    tool,
                    row: TaskRow::new(JobStatus::Running {
                        since: self.clock.now(),
                    }),
                    cache: LineCache::default(),
                },
                "job__start",
            ),
            UiMsg::JobFinished {
                job_id,
                tool,
                ok,
                error,
                root,
            } => {
                // Filed for the root's jobs whether or not the transcript has a row
                // for the job; a child's job reports back to the child.
                if root {
                    let (source, body) = match (ok, &error) {
                        (true, _) => (NoticeSource::Job, format!("{tool} finished")),
                        (false, Some(error)) => {
                            (NoticeSource::JobFailed, format!("{tool} failed: {error}"))
                        }
                        (false, None) => (NoticeSource::JobFailed, format!("{tool} failed")),
                    };
                    self.file_notice(source, job_id.clone(), body.clone(), body, None);
                }
                self.transcript.set_job_status(
                    &job_id,
                    if ok {
                        JobStatus::Done
                    } else {
                        JobStatus::Failed(error.unwrap_or_default())
                    },
                );
                self.dismiss_prompts(|prompt| prompt.asked_by_job(&job_id));
            }
            UiMsg::JobCancelled { job_id } => {
                self.transcript
                    .set_job_status(&job_id, JobStatus::Cancelled);
                self.dismiss_prompts(|prompt| prompt.asked_by_job(&job_id));
            }
            UiMsg::AgentStarted {
                agent_id,
                name,
                session_id,
                parent_agent_id,
                parent_session_id,
            } => {
                self.prune_child_threads();
                let direct_child = parent_agent_id.is_none();
                self.child_live.agent_started(
                    agent_id.clone(),
                    name.clone(),
                    session_id,
                    parent_agent_id,
                    parent_session_id,
                    self.wall().with_timezone(&chrono::Utc),
                );
                self.child_rows_changed(&agent_id);
                // Only the root turn's own children get a row here; a
                // deeper agent is opened from the thread picker.
                if direct_child {
                    self.transcript.start_row(
                        self.turn_first_cell(),
                        Cell::Agent {
                            agent_id,
                            name,
                            row: TaskRow::new(AgentStatus::Running {
                                since: self.clock.now(),
                            }),
                            cache: LineCache::default(),
                        },
                        "agent__spawn",
                    );
                }
            }
            UiMsg::AgentFinished { agent_id, outcome } => {
                self.child_live
                    .agent_finished(&agent_id, &outcome, self.clock.now());
                let status = match outcome {
                    AgentOutcome::Completed => AgentStatus::Completed,
                    AgentOutcome::Failed(error) => AgentStatus::Failed(error),
                    AgentOutcome::Interrupted => AgentStatus::Interrupted,
                };
                self.transcript.set_agent_status(&agent_id, status);
                // Before the prune, which may forget the child and the
                // session that leads to it.
                self.child_rows_changed(&agent_id);
                self.prune_child_threads();
                self.dismiss_prompts(|prompt| prompt.asked_by_agent(&agent_id));
            }
            UiMsg::TodoUpdated(list) => self.set_todo_list(list),
            UiMsg::QueuedInputSent(text, images) => {
                // The cell is committed whether or not a held line matched:
                // the model received the text either way, and the strip may
                // already have let it go (an interrupt's drop, a swap).
                remove_sent(&mut self.queued, &text, &images);
                self.transcript
                    .push(Cell::user_mid_turn(plain_text(&text), images.len()))
            }
            UiMsg::Busy(message) => {
                if let Some(turn) = self.turn.as_mut() {
                    turn.busy = message;
                }
            }
            UiMsg::TurnDivider => {}
            UiMsg::ThinkingStarted => {
                if let Some(turn) = self.turn.as_mut() {
                    turn.thinking_since = Some(self.clock.now());
                }
            }
            UiMsg::ThinkingStopped => {
                if let Some(turn) = self.turn.as_mut() {
                    turn.thinking_since = None;
                }
            }
            UiMsg::ThinkingText(text) => self.transcript.stage_thinking(&text),
            UiMsg::UsageUpdated(right) => self.usage = right,
            UiMsg::ToolRunning(tool) => {
                if let Some(turn) = self.turn.as_mut() {
                    turn.tool = tool;
                }
            }
            UiMsg::Prompt { req, reply } => self.enqueue_prompt(*req, reply),
            UiMsg::PopupPrompt { run, req, reply } => self.popup_prompt(run, req, reply),
            UiMsg::LendTerminal(job) => self.lend_requests.push(job),
            UiMsg::Copy(text) => self.copy_requests.push(text),
            UiMsg::SignIn(sink::SignInMsg::Show(event, link)) => {
                if matches!(event, crate::client::oauth::SignInEvent::Opened { .. })
                    && !self.popup_open(PopupId::SignIn)
                {
                    self.open_popup(PopupId::SignIn, None);
                }
                if let Some(Popup::SignIn(state)) = self.open_popup_mut(PopupId::SignIn) {
                    state.show(event, link);
                }
            }
            // The loop copies the link itself; one drained with a turn's
            // last messages is copied as any other text.
            UiMsg::SignIn(sink::SignInMsg::Copy(url)) => self.copy_requests.push(url),
            UiMsg::ClipboardPasted(prepared) => self.paste_prepared(prepared),
            UiMsg::History(entries) => self.transcript.push_history(entries),
            UiMsg::ChildTranscriptFlushed { session_id } => {
                if !is_plain_session_id(&session_id) {
                    warn!("Ignored a flush of a child session with the id {session_id:?}");
                    self.schedule_frame();
                    return;
                }
                let reload = self
                    .pager_mut()
                    .and_then(|pager| pager.child_flushed(&session_id));
                if let Some(file) = reload {
                    self.read_open_child(session_id, file);
                }
            }
            UiMsg::ChildSessionRootResolved(root) => {
                // By value: a sessionless fork resolves its own Arc of the
                // same process-stamp root the App may already hold.
                let changed = self.child_root.as_deref() != Some(&*root);
                self.child_root = Some(root);
                if changed && let Some(threads) = self.threads_mut() {
                    let highlight = threads.highlight().to_string();
                    let listed = self.list_threads(Some(&highlight));
                    self.overlay = Some(Overlay::Threads(listed));
                }
            }
            UiMsg::ChildLoaded {
                session_id,
                generation,
                result,
            } => {
                if let Err(err) = &result {
                    warn!("Failed to read the session of child {session_id}: {err}");
                }
                if let Ok(entries) = &result {
                    self.child_live.fill_saved_output(&session_id, entries);
                }
                let again = self
                    .pager_mut()
                    .and_then(|pager| pager.set_child_entries(&session_id, generation, result));
                if let Some(file) = again {
                    self.read_open_child(session_id, file);
                }
            }
            UiMsg::PopupLoaded {
                id,
                generation,
                result,
            } => self.popup_loaded(id, generation, result),
            UiMsg::PopupDetailLoaded {
                id,
                key,
                generation,
                result,
            } => self.popup_detail_loaded(id, &key, generation, result),
            UiMsg::TaskCancelled { id, result } => {
                let (kind, text) = cancel_report(&id, &result);
                self.transcript
                    .push_notice(self.notice_merge_from(), kind, text);
            }
            UiMsg::CommandRan { line, result } => self.push_command_result(&line, result),
            UiMsg::MeshNotice {
                source,
                who,
                summary,
                body,
                next_step,
            } => {
                self.file_notice(source, who, summary, body, next_step);
                self.reload_popups_on(source);
            }
            UiMsg::Runs(msg) => self.runs.handle(msg),
            UiMsg::RunNotice { hook, run } => self.file_run_notice(hook, &run),
        }
        self.settle_popup_question();
        self.schedule_frame();
    }

    fn take_lend_requests(&mut self) -> Vec<LendJob> {
        std::mem::take(&mut self.lend_requests)
    }

    fn take_copy_requests(&mut self) -> Vec<String> {
        std::mem::take(&mut self.copy_requests)
    }

    /// Every turn state is dim and the idle hint is italic instead; the
    /// throbber in front of a turn state is neither, and no hint has its
    /// glyphs. The terminal backend only rewrites cells whose symbol or
    /// style changed, so a shared style would let a turn's first frame
    /// skip the letters it has in common with the hint and leave a torn
    /// word in the output stream. Modifiers survive `NO_COLOR`, so this
    /// holds there too. The idle hint is fitted to `width` columns. After
    /// Alt+O the row lists the pop-ups' letters even over a turn, since
    /// the next key goes to the leader alone.
    fn status_text(&self, width: u16) -> Option<Line<'static>> {
        if self.exiting {
            return Some(Line::from(Span::styled(
                "Leaving...",
                self.theme.status_runtime,
            )));
        }
        if self.leader_active() {
            return Some(Line::from(hint_spans(
                &leader_entries(usize::from(width)),
                usize::from(width),
                &self.theme,
            )));
        }
        let Some(turn) = self.turn.as_ref() else {
            if !self.prompts.is_empty() {
                return None;
            }
            let entries: Vec<&'static str> = match &self.overlay {
                // A pop-up takes the chords the idle hint names and
                // names its own keys instead.
                Some(Overlay::Popup(popup) | Overlay::SignIn(popup)) => {
                    let hint = match self.popup_load_failure(popup.id()) {
                        Some(_) => LOAD_FAILED_HINT,
                        None => popup.hint(width),
                    };
                    hint.split("  ").collect()
                }
                // The key help and the other panels over the transcript
                // take those chords too.
                _ if self.covers_transcript() => return None,
                _ => self.idle_entries(),
            };
            return Some(Line::from(hint_spans(
                &entries,
                usize::from(width),
                &self.theme,
            )));
        };
        let tick = self.tick();
        let elapsed = |since: Instant| elapsed_text(tick.elapsed(since));
        let state = if let Some(tool) = &turn.tool {
            format!(" Working . {} . {tool}", elapsed(turn.started))
        } else if let Some(since) = turn.thinking_since {
            format!(" Thinking for {}", elapsed(since))
        } else {
            format!(
                " {} . {}",
                turn.busy.as_deref().unwrap_or("Working"),
                elapsed(turn.started)
            )
        };
        let mut spans = vec![
            Span::styled(tick.frame(), self.theme.throbber),
            Span::styled(state, self.theme.status_runtime),
        ];
        if self.prompts.is_empty() && !self.covers_transcript() {
            spans.push(Span::styled("  Esc to interrupt", self.theme.status_key));
        }
        Some(Line::from(spans))
    }

    /// The idle hint's entries: `?` first when it opens the key help, and
    /// the notifications chord after the threads one while a notice is
    /// unread.
    fn idle_entries(&self) -> Vec<&'static str> {
        let status = if self.key_context().question_mark_opens_help() {
            IDLE_STATUS_WITH_HELP
        } else {
            IDLE_STATUS
        };
        let mut entries: Vec<&'static str> = status.split("  ").collect();
        if self.notices.store().unread() > 0
            && let Some(threads) = entries.iter().position(|entry| *entry == THREADS_HINT)
        {
            entries.insert(threads + 1, NOTICES_HINT);
        }
        entries
    }

    /// Whether the key help, a panel or a pop-up is open over the
    /// transcript, taking Esc and the panel chords.
    fn covers_transcript(&self) -> bool {
        matches!(
            self.overlay,
            Some(
                Overlay::Help(_)
                    | Overlay::Tasks(_)
                    | Overlay::Threads(_)
                    | Overlay::Todo(_)
                    | Overlay::Notices(_)
                    | Overlay::Popup(_)
                    | Overlay::SignIn(_)
                    | Overlay::Runs
            )
        )
    }

    fn bottom_pane_rows(&self, area: Rect) -> u16 {
        match self.prompts.front() {
            Some(prompt) => prompt.rows(area.width, area.height),
            None => self.composer.rows(area.width) + self.band_rows(area),
        }
    }

    /// The transcript's rows on `area` with no band open over the
    /// composer: what the greeting is centred in, so the completion list
    /// coming and going covers its bottom instead of moving it.
    fn resting_transcript_rows(&self, area: Rect) -> u16 {
        let bottom = match self.prompts.front() {
            Some(prompt) => prompt.rows(area.width, area.height),
            None => self.composer.rows(area.width),
        };
        area.height
            .saturating_sub(rule_rows(area.height, bottom) + 1 + bottom + 1)
    }

    /// The rows the band above the composer takes from the transcript:
    /// what the view asks for, or the queued-lines preview when no view
    /// is open, within what the frame can give once the composer, the
    /// fixed rows and the transcript's minimum have theirs.
    fn band_rows(&self, area: Rect) -> u16 {
        let room = area
            .height
            .saturating_sub(self.composer.rows(area.width) + FIXED_ROWS + TRANSCRIPT_MIN_ROWS);
        let wanted = match self.view {
            View::Composer => queued::preview_rows(&self.queued),
            _ => self.view.band_rows(),
        };
        wanted.min(room)
    }

    /// One frame from state; `frame.area()` is the only size consulted.
    pub(crate) fn render(&mut self, frame: &mut Frame) {
        let area = frame.area();
        self.frame_area = Some(area);
        self.renderer.tick = self.tick();
        // Like the roster below, the threads are listed afresh while they
        // are up, so statuses keep moving; the listing reads the child
        // sessions from disk, so a busy frame rate does not set its pace.
        let wall = self.wall();
        let now = self.clock.now();
        if let Some(Overlay::Threads(threads)) = &self.overlay
            && threads.listing_due(now, STATUS_TICK)
        {
            let (tree, note) = self.noted_thread_tree();
            if let Some(Overlay::Threads(threads)) = self.overlay.as_mut() {
                threads.refresh(tree, note, now);
            }
        }
        // Found through the fields, not through `layer`, so the pager can
        // be borrowed beside the transcript and the renderer.
        if let Some(pager) = shown_pager(&mut self.overlay, &mut self.overlay_stack) {
            let generation = self.transcript.generation();
            let (cells, revisions) = self.transcript.cells_for_layout();
            let text = pager.text(
                cells,
                revisions,
                generation,
                &mut self.child_live,
                area.width,
                &mut self.renderer,
            );
            pager.settle(&text, Pager::text_rows(area.height));
            frame.render_widget(
                PagerView {
                    pager,
                    text: &text,
                    theme: &self.theme,
                },
                area,
            );
            if let Some(selection) = self.selection.shown()
                && selection.region == Region::Pager
            {
                pager.paint_selection(
                    frame.buffer_mut(),
                    area,
                    selection.range(),
                    self.theme.selection,
                );
            }
            if let Some(Overlay::Threads(threads)) = self.overlay.as_mut() {
                let body = text_area(area);
                threads.set_area(body);
                frame.render_widget(
                    ThreadsPopup {
                        threads,
                        folds: &self.thread_folds,
                        theme: &self.theme,
                        now: wall.with_timezone(&chrono::Utc),
                        offset: *wall.offset(),
                    },
                    body,
                );
            }
            self.notices
                .draw_toast(frame.buffer_mut(), None, now, wall.timestamp(), &self.theme);
            return;
        }
        // The roster is read on every frame it is up: the tasks move on
        // whether or not the context is in hand.
        for overlay in on_screen(&mut self.overlay, &mut self.overlay_stack) {
            if let Overlay::Tasks(roster) = overlay {
                roster.refresh(
                    self.roster_sources
                        .rows(self.renderer.tick, wall.with_timezone(&chrono::Utc)),
                );
            }
        }
        if let Some(prompt) = self.prompts.front_mut() {
            prompt.layout_question(area.width, &mut self.renderer);
        }
        let bottom_rows = self.bottom_pane_rows(area);
        let [upper, rule, status, bottom, footer] = Layout::vertical([
            Constraint::Min(0),
            Constraint::Length(rule_rows(area.height, bottom_rows)),
            Constraint::Length(1),
            Constraint::Length(bottom_rows),
            Constraint::Length(1),
        ])
        .areas(area);
        if let Some(Overlay::Notices(center)) = self.overlay.as_mut() {
            center.lay_out(upper, self.notices.store(), &mut self.renderer);
        }
        // The regions' backgrounds go down first; the widgets over them set
        // only their foregrounds, so the fill shows through.
        for (region, surface) in [
            (upper, self.theme.surface_base),
            (rule, self.theme.surface_base),
            (status, self.theme.surface_chrome),
            (bottom, self.theme.surface_raised),
            (footer, self.theme.surface_chrome),
        ] {
            frame.buffer_mut().set_style(region, surface);
        }

        // The todo panel shares the transcript's rows: beside it on a
        // wide frame, in its place on a narrow one.
        let (transcript, todo) = match (self.todo.visible(), TodoPanel::width_beside(area.width)) {
            (false, _) => (upper, None),
            (true, Some(width)) => {
                let [transcript, todo] =
                    Layout::horizontal([Constraint::Min(0), Constraint::Length(width)])
                        .areas(upper);
                (transcript, Some(todo))
            }
            (true, None) => (Rect::ZERO, Some(upper)),
        };
        // With the todo panel in its place the transcript comes back at
        // the whole width, so that is what a table is fitted to meanwhile.
        let table_width = if transcript.width > 0 {
            transcript.width
        } else {
            upper.width
        };
        lend::set_table_width(table_width);
        let sweep = self.welcome_sweep_step();
        self.transcript.set_welcome_sweep(sweep);
        let view = self
            .transcript
            .view(transcript, &mut self.renderer)
            .centred_in(self.resting_transcript_rows(area));
        frame.render_widget(view, transcript);
        self.transcript
            .paint_user_prompts(frame.buffer_mut(), self.theme.user_prompt_tint);
        if let Some(selection) = self.selection.shown()
            && selection.region == Region::Transcript
        {
            self.transcript.paint_selection(
                frame.buffer_mut(),
                selection.range(),
                self.theme.selection,
            );
        }
        if let Some(todo) = todo {
            frame.render_widget(self.todo.view(&self.theme), todo);
        }
        for overlay in on_screen(&mut self.overlay, &mut self.overlay_stack) {
            match overlay {
                Overlay::Help(help) => frame.render_widget(help.view(&self.theme), upper),
                Overlay::Todo(popup) => {
                    frame.render_widget(popup.view(&self.todo, &self.theme), upper);
                }
                Overlay::Tasks(roster) => {
                    roster.set_area(upper);
                    frame.render_widget(
                        RosterPopup {
                            state: roster,
                            theme: &self.theme,
                            no_color: self.renderer.no_color,
                            now: wall.with_timezone(&chrono::Utc),
                            offset: *wall.offset(),
                        },
                        upper,
                    );
                }
                Overlay::Threads(threads) => {
                    threads.set_area(upper);
                    frame.render_widget(
                        ThreadsPopup {
                            threads,
                            folds: &self.thread_folds,
                            theme: &self.theme,
                            now: wall.with_timezone(&chrono::Utc),
                            offset: *wall.offset(),
                        },
                        upper,
                    );
                }
                Overlay::Pager(_) => {}
                Overlay::Notices(center) => frame.render_widget(
                    NoticeCenterView {
                        center,
                        store: self.notices.store(),
                        prefix: self.config.command_prefix,
                        wall: wall.timestamp(),
                        theme: &self.theme,
                    },
                    upper,
                ),
                Overlay::Popup(popup) | Overlay::SignIn(popup) => {
                    let id = popup.id();
                    match self
                        .popup_load_failures
                        .iter()
                        .find(|(failed, _)| *failed == id)
                    {
                        Some((_, reason)) => draw_load_failed(frame, upper, reason, &self.theme),
                        None => popup.render(frame, upper, &self.theme),
                    }
                    if let Some((opener, question)) = &self.popup_question
                        && *opener == id
                    {
                        question.render(frame, upper, &self.theme);
                    }
                }
                Overlay::Runs => frame.render_widget(
                    RunsView {
                        screen: &self.runs,
                        theme: &self.theme,
                        now: wall,
                    },
                    upper,
                ),
            }
        }
        // Over the transcript only, so it never covers the todo panel's
        // border, or over the runs screen while it is open.
        let toast_area = match self.layer() {
            Layer::Composer => Some(transcript),
            Layer::Overlay(OverlayKind::Runs) => Some(upper),
            _ => None,
        }
        .filter(|area| area.width >= TOAST_MIN_COLUMNS);
        self.notices.draw_toast(
            frame.buffer_mut(),
            toast_area,
            now,
            wall.timestamp(),
            &self.theme,
        );

        // A line between the transcript and the status row, so the
        // transcript's last line never reads as part of the hint under it.
        frame.render_widget(
            Block::new()
                .borders(Borders::TOP)
                .border_style(self.theme.rule),
            rule,
        );
        frame.render_widget(StatusStrip(self.status_text(status.width)), status);

        let modal_areas = match self.prompts.front_mut() {
            Some(prompt) => {
                self.composer_area = None;
                // Set on each frame rather than when the field opens, so
                // it follows a theme change as the composer's does.
                if let Some(field) = prompt.field.as_mut() {
                    field.set_selection_style(self.theme.selection);
                    // Dim as well as faded: a default reads as a hint,
                    // not an answer, on terminals that ignore the colour.
                    field.set_placeholder_style(self.theme.faded.add_modifier(Modifier::DIM));
                }
                let [_, origin, question, ..] = prompt.areas(bottom.intersection(area), area);
                prompt.settle_question(question);
                let locked =
                    !question_fully_shown(prompt, Some(area), Some(question), Some(origin));
                frame.render_widget(
                    PromptModal {
                        prompt,
                        theme: &self.theme,
                        context: self.context_label.as_deref(),
                        locked,
                    },
                    bottom,
                );
                Some((origin, question))
            }
            None => {
                let [band, field] = Layout::vertical([
                    Constraint::Length(self.band_rows(area)),
                    Constraint::Min(0),
                ])
                .areas(bottom);
                match &self.view {
                    View::Composer => frame.render_widget(
                        QueuedPreview {
                            queued: &self.queued,
                            theme: &self.theme,
                        },
                        band,
                    ),
                    View::Palette(palette) => frame.render_widget(
                        PaletteView {
                            state: palette,
                            theme: &self.theme,
                        },
                        band,
                    ),
                    View::HistorySearch(search) => frame.render_widget(SearchView(search), band),
                    View::Rewind(rewind) => frame.render_widget(RewindView(rewind), band),
                }
                let macro_names: Vec<&str> =
                    self.macros.iter().map(|(name, _)| name.as_str()).collect();
                let state = composer_state(
                    self.turn.is_some(),
                    !self.prompts.is_empty(),
                    self.composer.is_empty(),
                );
                frame.render_widget(
                    self.composer
                        .view(
                            self.config.command_prefix,
                            &macro_names,
                            &self.theme,
                            self.vi_mode == Some(ViMode::Normal),
                            state,
                            self.context_label.as_deref(),
                        )
                        .pasted_images(self.pasted_images.len())
                        .markdown(self.config.tui_composer_markdown),
                    field,
                );
                self.composer_area = Some(composer::text_rect(field));
                None
            }
        };
        self.origin_area = modal_areas.map(|(origin, _)| origin);
        self.question_area = modal_areas.map(|(_, question)| question);

        let right = footer_right(&self.usage);
        let budget = usize::from(footer.width).saturating_sub(right.width() + 1);
        // The notice field keeps its narrowest form's room before the
        // other fields have theirs. With no notice field the fields are
        // left whole and the bar clips them at its edge, as it always has.
        let fields_room = match self.notices.footer_min_width() {
            0 => FOOTER_ROOM_UNLIMITED,
            reserved => budget.saturating_sub(reserved),
        };
        let mesh = self.mesh.as_deref().and_then(mesh_footer_field);
        let mut left = self.footer.line(
            self.roster_sources.running_counts(),
            self.runs.footer_field(&self.theme),
            mesh,
            fields_room,
            &self.theme,
        );
        let room = budget.saturating_sub(left.width());
        left.spans
            .extend(self.notices.footer_spans(room, &self.theme));
        frame.render_widget(FooterBar { left, right }, footer);
    }

    /// Records the draw and asks for the next tick here, after the
    /// scheduler has forgotten the frame that was just drawn. While
    /// anything animates (a turn, a running row of the transcript while
    /// no child's thread covers it or of the child's thread on show, a
    /// running task in the tasks pop-up) the throbber's next frame is
    /// due; the running rows are counted as changed so that frame draws
    /// them anew. Otherwise an open tasks pop-up asks for its next read,
    /// and the footer counts tick while any task runs, unless the pager
    /// covers them: an agent reports finished before its join handle
    /// does, and nested spawns send no message. Nothing can spawn while
    /// the counts are zero and no turn runs, so idle stops there.
    /// A toast on screen asks, besides, for the frame where it fades or
    /// gives way.
    pub(crate) fn frame_drawn(&mut self) {
        self.frames.frame_drawn();
        let transcript_shown = self.pager().is_none_or(Pager::shows_root);
        let rows_run = transcript_shown && self.transcript.touch_running();
        let child_runs = self.touch_open_child_running();
        let tasks_run = self.roster_sources.running_counts() != (0, 0);
        let roster = matches!(
            (&self.overlay, self.overlay_stack.last()),
            (Some(Overlay::Tasks(_)), _) | (Some(Overlay::Threads(_)), Some(Overlay::Tasks(_)))
        );
        if self.turn.is_some() || rows_run || child_runs || (roster && tasks_run) {
            self.frames.schedule_frame_in(THROBBER_INTERVAL);
        } else if (self.welcome_sweep_from.is_some() || self.welcome_sweep_pending)
            && self.transcript.welcome_only()
            && self.pager().is_none()
        {
            self.frames.schedule_frame_in(WELCOME_SWEEP_INTERVAL);
        } else if roster
            || matches!(self.overlay, Some(Overlay::Threads(_)))
            || (self.pager().is_none() && tasks_run)
        {
            // The threads pop-up re-lists on its tick so its times and
            // states move, over whatever screen it was opened from.
            self.frames.schedule_frame_in(STATUS_TICK);
        }
        if let Some(wakeup) = self.notices.next_wakeup() {
            self.frames.schedule_frame_in(wakeup);
        }
    }
}

struct StatusStrip(Option<Line<'static>>);

impl Widget for StatusStrip {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let area = area.intersection(*buf.area());
        if area.is_empty() {
            return;
        }
        if let Some(text) = self.0 {
            Paragraph::new(text).render(area, buf);
        }
    }
}

struct FooterBar {
    left: Line<'static>,
    right: Line<'static>,
}

impl Widget for FooterBar {
    /// The right half is laid out first, so the left half is the one cut
    /// short.
    fn render(self, area: Rect, buf: &mut Buffer) {
        let area = area.intersection(*buf.area());
        if area.is_empty() {
            return;
        }
        let right_width = u16::try_from(self.right.width())
            .unwrap_or(u16::MAX)
            .min(area.width);
        let left_width = area.width.saturating_sub(right_width.saturating_add(1));
        Paragraph::new(self.left).render(
            Rect {
                width: left_width,
                ..area
            },
            buf,
        );
        Paragraph::new(self.right).render(
            Rect {
                x: area.right() - right_width,
                width: right_width,
                ..area
            },
            buf,
        );
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod hint_spans_tests {
    use super::*;

    fn texts(spans: &[Span<'_>]) -> Vec<String> {
        spans.iter().map(|span| span.content.to_string()).collect()
    }

    #[test]
    fn an_entry_without_an_equals_sign_styles_its_key_up_to_the_first_space() {
        let theme = Theme::fallback(false);
        let spans = hint_spans(&["↑↓ move", "a = agents"], 80, &theme); // debris-exempt
        assert_eq!(texts(&spans), ["↑↓", " move", "  ", "a", " = agents"]); // debris-exempt
        assert_eq!(spans[0].style, theme.hint_key);
        assert_eq!(spans[1].style, theme.hint_label);
        assert_eq!(spans[3].style, theme.hint_key);
    }

    /// The glyphs take one column each but three bytes, so a byte count
    /// would drop the second entry from a row it fits in.
    #[test]
    fn the_ladder_drops_whole_entries_by_display_width() {
        let theme = Theme::fallback(false);
        let entries = ["↑↓ move", "⇧Tab back"]; // debris-exempt
        let row = |width| texts(&hint_spans(&entries, width, &theme)).concat();
        assert_eq!(row(18), "↑↓ move  ⇧Tab back"); // debris-exempt
        assert_eq!(row(17), "↑↓ move"); // debris-exempt
        assert_eq!(row(6), "");
    }
}
