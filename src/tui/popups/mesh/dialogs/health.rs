//! The health checks `.mesh doctor` runs, on screen: this session's report
//! as a section a pane shows, and the read-only box that checks one person
//! or session.

use super::super::tree::printable;
use super::super::view::SessionId;
use super::{Body, DialogSpec, FlowBody, FlowStep, Modal, OpenModal, no_answer};
use crate::repl::mesh::{
    COMMANDS, CheckStatus, CoreOutcome, DoctorReport, LOCAL_HEADING, NEXT_STEP, PERSON_HEADING,
    doctor_local, doctor_person, step_for, summary_line,
};
use crate::tui::help::MARGIN;
use crate::tui::popups::kit::actions::command_line;
use crate::tui::popups::kit::detail::{BannerKind, Section};
use crate::tui::popups::kit::frame::{HintLadder, hint_line, share_width};
use crate::tui::popups::run::{PopupJob, core_job};
use crate::tui::popups::{PopupKey, PopupOutcome, RunResult};
use crate::tui::theme::Theme;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Widget};
use std::cell::Cell;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;
use unicode_width::UnicodeWidthStr;

/// The person check offers no options; its keys are its own.
pub(super) static SPEC: DialogSpec = DialogSpec {
    actions: || &[],
    on_answer: no_answer,
};

pub(super) const LOCAL_TITLE: &str = "Health check";
const PERSON_HINT: &str = "h on a contact checks that one person.";
/// Lines the hint up with the text after the check marks.
const HINT_INDENT: &str = "  ";
const NOT_YET: &str = "Press r to check.";
const CHECKING: &str = "Checking...";
const STEP_MARK: &str = "!";
const READ_ONLY: &str = "read-only";
const SAME_AS: &str = "Same as";
const RULE: &str = "┄"; // debris-exempt: the rule is drawn
const PERSON_HINTS: HintLadder = &[
    &["r run again", "c command to composer", "Esc close"],
    &["r run again", "Esc close"],
];
/// The columns the person check takes on a 120-column screen, kept as its
/// share of any other.
const PERSON_SHARE: u16 = 96;
/// The border and a blank inside it, on each side.
const CHROME: u16 = 4;

/// The last check and whether one is running: its job writes it, the screen
/// reads it.
pub(in crate::tui::popups::mesh) type Slot = Arc<Mutex<Health>>;

#[derive(Debug, Default)]
pub(in crate::tui::popups::mesh) struct Health {
    running: bool,
    last: Option<Checked>,
}

#[derive(Debug)]
struct Checked {
    at: SystemTime,
    /// The refusal's text when the check could not run.
    report: Result<DoctorReport, String>,
}

/// Never panics: a writer only ever stores whole values, so a poisoned lock
/// still holds a sound one.
fn lock(slot: &Slot) -> MutexGuard<'_, Health> {
    slot.lock().unwrap_or_else(PoisonError::into_inner)
}

fn started(slot: &Slot) {
    lock(slot).running = true;
}

fn finished(slot: &Slot, report: Result<DoctorReport, String>) {
    *lock(slot) = Health {
        running: false,
        last: Some(Checked {
            at: SystemTime::now(),
            report,
        }),
    };
}

/// A check that ended without storing a report, cancelled, failed or never
/// started because another run was in flight, stops showing as running.
pub(in crate::tui::popups::mesh) fn settled(slot: &Slot) {
    lock(slot).running = false;
}

/// This session's checks, into `slot`, which shows as running from here on
/// so a second ask before the job is first polled starts nothing.
pub(in crate::tui::popups::mesh) fn local_job(slot: Slot) -> PopupJob {
    started(&slot);
    core_job(move |cx| {
        Box::pin(async move {
            let report = doctor_local(&cx, cx.app.config.mesh.enabled).await;
            finished(&slot, Ok(report));
            Ok(CoreOutcome::empty())
        })
    })
}

/// The checks between this session and the one at `destination`, into
/// `slot`, which shows as running from here on as `local_job`'s does. A
/// refusal is stored for the screen to show rather than failing the job,
/// which would put it on the status line.
pub(in crate::tui::popups::mesh) fn person_job(slot: Slot, destination: String) -> PopupJob {
    started(&slot);
    core_job(move |cx| {
        Box::pin(async move {
            let report = doctor_person(&cx, &destination)
                .await
                .map_err(|error| error.to_string());
            finished(&slot, report);
            Ok(CoreOutcome::empty())
        })
    })
}

/// The report's lines in the command's words before they are wrapped, a
/// step's `<who>` naming `session`; one line instead while a check runs,
/// before one has, or when it was refused.
fn report_lines(health: &Health, session: Option<&str>, theme: &Theme) -> Vec<Line<'static>> {
    let (mut lines, summary) = report_parts(health, session, theme);
    if let Some(summary) = summary {
        lines.push(Line::default());
        lines.push(summary);
    }
    lines
}

/// The report's check and step lines, and its summary apart from them when
/// a report came in.
fn report_parts(
    health: &Health,
    session: Option<&str>,
    theme: &Theme,
) -> (Vec<Line<'static>>, Option<Line<'static>>) {
    if health.running {
        return (vec![Line::raw(CHECKING)], None);
    }
    let Some(checked) = &health.last else {
        return (vec![Line::raw(NOT_YET)], None);
    };
    let report = match &checked.report {
        Ok(report) => report,
        Err(reason) => {
            let mark = format!("{} ", BannerKind::Error.glyph());
            let refusal = Line::from(vec![Span::raw(mark), Span::raw(printable(reason))]);
            return (vec![refusal], None);
        }
    };
    let label = Style::new().add_modifier(Modifier::BOLD);
    let step_mark = BannerKind::Warn.style(theme);
    let step = step_mark.remove_modifier(Modifier::BOLD);
    let command = theme.your_turn.remove_modifier(Modifier::BOLD);
    let mut lines = Vec::new();
    for check in &report.checks {
        let kind = match check.status {
            CheckStatus::Ok => BannerKind::Ok,
            CheckStatus::Warn => BannerKind::Warn,
            CheckStatus::Fail => BannerKind::Error,
        };
        lines.push(Line::from(vec![
            Span::raw(format!("{} ", kind.glyph())),
            Span::styled(format!("{}:", check.what), label),
            Span::raw(format!(" {}", printable(&check.detail))),
        ]));
        if let Some(next) = step_for(check, session) {
            let mut spans = vec![Span::styled(format!("{STEP_MARK} "), step_mark)];
            spans.extend(code_spans(&format!("{NEXT_STEP}{next}"), step, command));
            lines.push(Line::from(spans));
        }
    }
    (lines, Some(Line::raw(summary_line(report))))
}

/// `text` in `style`, each span the command put between backticks in `code`
/// instead, the backticks dropped.
fn code_spans(text: &str, style: Style, code: Style) -> Vec<Span<'static>> {
    text.split('`')
        .enumerate()
        .filter(|(_, piece)| !piece.is_empty())
        .map(|(at, piece)| {
            let style = if at % 2 == 1 { code } else { style };
            Span::styled(piece.to_string(), style)
        })
        .collect()
}

/// This session's report as a section, with how long before `now` it was
/// checked at its right. Its lines wrap back to the left edge, as the
/// person check's do.
pub(in crate::tui::popups::mesh) fn local_section(
    slot: &Slot,
    now: SystemTime,
    theme: &Theme,
) -> Section {
    let health = lock(slot);
    let flush = |section: Section, line| section.hanging_line(Span::raw(""), line);
    let mut section = Section::new(LOCAL_TITLE);
    if let Some(checked) = health.last.as_ref().filter(|_| !health.running) {
        section = section.right(checked_ago(checked.at, now));
        let heading = Line::from(Span::styled(LOCAL_HEADING, theme.title));
        section = flush(section, heading).text("");
    }
    report_lines(&health, None, theme)
        .into_iter()
        .fold(section, flush)
        .text("")
        .hanging_line(
            Span::raw(HINT_INDENT),
            Line::from(Span::styled(PERSON_HINT, theme.faded)),
        )
        .rule()
}

fn checked_ago(at: SystemTime, now: SystemTime) -> String {
    let secs = now.duration_since(at).map_or(0, |age| age.as_secs());
    let ago = match secs {
        0..60 => format!("{secs}s"),
        60..3_600 => format!("{}m", secs / 60),
        3_600..86_400 => format!("{}h", secs / 3_600),
        _ => format!("{}d", secs / 86_400),
    };
    format!("checked {ago} ago")
}

/// The words that name `.mesh doctor`, as its usage line in the command
/// table spells them before its arguments.
fn doctor_words() -> String {
    let usage = COMMANDS
        .iter()
        .find(|spec| spec.group.is_empty() && spec.verb == "doctor")
        .map_or("", |spec| spec.usage);
    usage
        .split_whitespace()
        .take_while(|word| !word.starts_with(['[', '<']))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The read-only box over the tab that checks the session at `destination`,
/// called `name`, and the outcome that starts the check.
pub(in crate::tui::popups::mesh) fn open_person(
    name: String,
    destination: String,
) -> (OpenModal, PopupOutcome) {
    let check = PersonCheck::new(name, destination);
    let start = PopupOutcome::Run(check.job());
    let open = OpenModal {
        kind: Modal::Health,
        body: Body::Flow(Box::new(check)),
        on_yes: None,
        row: None,
    };
    (open, start)
}

/// The read-only box with the checks between this session and one other.
struct PersonCheck {
    /// The peer's name as it came, cleaned only when drawn.
    name: String,
    destination: String,
    slot: Slot,
    /// The first row in view when the rows do not fit.
    top: Cell<usize>,
    /// Rows in view in the last frame, what a page step moves by.
    page: Cell<usize>,
    /// Rows of the whole body in the last frame.
    total: Cell<usize>,
}

/// The person check's rows, wrapped, kept apart by how readily they give
/// way when the box is short.
struct PersonRows {
    checks: Vec<Line<'static>>,
    summary: Vec<Line<'static>>,
    rule: Line<'static>,
    same_as: Vec<Line<'static>>,
}

impl PersonRows {
    /// The rows for at most `room` of them: the blank before the summary
    /// goes first, then the rule. The checks, steps, summary and `Same as`
    /// stay even when they alone overflow `room`.
    fn fitted(self, room: usize) -> Vec<Line<'static>> {
        let Self {
            mut checks,
            summary,
            rule,
            same_as,
        } = self;
        let kept = checks.len() + summary.len() + same_as.len();
        if !summary.is_empty() && kept + 2 <= room {
            checks.push(Line::default());
        }
        checks.extend(summary);
        if kept < room {
            checks.push(rule);
        }
        checks.extend(same_as);
        checks
    }
}

impl PersonCheck {
    fn new(name: String, destination: String) -> Self {
        Self {
            name,
            destination,
            slot: Slot::default(),
            top: Cell::new(0),
            page: Cell::new(0),
            total: Cell::new(0),
        }
    }

    fn job(&self) -> PopupJob {
        person_job(Arc::clone(&self.slot), self.destination.clone())
    }

    /// The command that runs the same checks, naming the session by its
    /// short hash, which the REPL takes whatever the session is called.
    fn command(&self) -> String {
        let session = SessionId::new(&self.destination);
        command_line(&format!("{} {}", doctor_words(), session.short()))
    }

    fn rows(&self, width: usize, theme: &Theme) -> PersonRows {
        let (checks, summary) = report_parts(&lock(&self.slot), Some(&self.destination), theme);
        let wrap = |line: &Line<'static>| wrap_line(line, width);
        let same_as = Line::from(vec![
            Span::styled(SAME_AS, theme.faded),
            Span::raw(" "),
            Span::styled(
                self.command(),
                theme.your_turn.remove_modifier(Modifier::BOLD),
            ),
        ]);
        PersonRows {
            checks: checks.iter().flat_map(wrap).collect(),
            summary: summary.iter().flat_map(wrap).collect(),
            rule: Line::styled(RULE.repeat(width), theme.separator),
            same_as: wrap(&same_as),
        }
    }

    /// `lines` in at most `room` rows: all of them, or else the rows in
    /// view and a row saying which they are and how to see the rest, as a
    /// kit dialog's quote does.
    fn in_view(&self, lines: Vec<Line<'static>>, room: usize, theme: &Theme) -> Vec<Line<'static>> {
        let total = lines.len();
        self.total.set(total);
        if total <= room {
            self.page.set(total);
            self.top.set(0);
            return lines;
        }
        let page = if room >= 2 { room - 1 } else { room };
        self.page.set(page);
        let top = self.top.get().min(self.bottom());
        self.top.set(top);
        let mut shown: Vec<Line<'static>> = lines.into_iter().skip(top).take(page).collect();
        if page < room {
            let keys = match (top > 0, top + page < total) {
                (true, true) => "PgUp/PgDn for more",
                (false, _) => "PgDn for more",
                (true, false) => "PgUp for more",
            };
            let note = format!("Lines {}-{} of {total}, {keys}", top + 1, top + page);
            shown.push(Line::styled(note, theme.faded));
        }
        shown
    }

    /// Moves the rows in view by `rows`, no further than the last frame
    /// allows.
    fn scroll(&self, rows: isize) {
        let top = self.top.get().saturating_add_signed(rows);
        self.top.set(top.min(self.bottom()));
    }

    /// A page step, keeping one row of the last page in view.
    fn page_step(&self) -> isize {
        isize::try_from(self.page.get().saturating_sub(1).max(1)).unwrap_or(isize::MAX)
    }

    /// The highest `top` that still fills the last frame; before any frame
    /// there is no bound yet.
    fn bottom(&self) -> usize {
        if self.page.get() == 0 {
            return usize::MAX;
        }
        self.total.get().saturating_sub(self.page.get())
    }
}

impl FlowBody for PersonCheck {
    /// `r` checks again, leaving the box open; `c` closes it with the
    /// command in the composer, and Esc closes it. The arrows and page keys
    /// scroll a box too short for its rows.
    fn on_key(&mut self, key: PopupKey) -> FlowStep {
        match key {
            PopupKey::Act('r') if lock(&self.slot).running => FlowStep::Stay,
            PopupKey::Act('r') => FlowStep::Run(PopupOutcome::Run(self.job())),
            PopupKey::Act('c') => FlowStep::Close(PopupOutcome::ToComposer(self.command())),
            PopupKey::Esc => FlowStep::Close(PopupOutcome::None),
            PopupKey::Up => {
                self.scroll(-1);
                FlowStep::Stay
            }
            PopupKey::Down => {
                self.scroll(1);
                FlowStep::Stay
            }
            PopupKey::PageUp => {
                self.scroll(-self.page_step());
                FlowStep::Stay
            }
            PopupKey::PageDown => {
                self.scroll(self.page_step());
                FlowStep::Stay
            }
            _ => FlowStep::Stay,
        }
    }

    /// A check that ended without storing a report, cancelled, failed or
    /// never started because another run was in flight, stops showing as
    /// running.
    fn on_result(&mut self, _result: &RunResult) -> FlowStep {
        settled(&self.slot);
        FlowStep::Stay
    }

    /// Centres the box in `area` a row above the middle, as the boxed
    /// actions sit, as tall as its wrapped lines and no taller than the area,
    /// with a blank column either side, as a kit dialog has. The rows are
    /// fitted to the area on every frame, so a resize never leaves the view
    /// past the end.
    fn render(&self, area: Rect, buf: &mut Buffer, theme: &Theme) {
        let room = area.inner(MARGIN).intersection(*buf.area());
        let width = share_width(PERSON_SHARE, area.width).min(room.width);
        if width <= CHROME || room.height <= 2 {
            return;
        }
        let text_width = width - CHROME;
        let rows = usize::from(room.height - 2);
        let fitted = self.rows(usize::from(text_width), theme).fitted(rows);
        let lines = self.in_view(fitted, rows, theme);
        let height = u16::try_from(lines.len())
            .unwrap_or(u16::MAX)
            .saturating_add(2);
        let frame = Rect {
            x: room.x + (room.width - width) / 2,
            y: room.y + ((room.height - height) / 2).saturating_sub(1),
            width,
            height,
        };
        let title = format!(" {PERSON_HEADING}{}: ", printable(&self.name));
        let note = format!(" {READ_ONLY} ");
        let fits_note = title.width() + note.width() + 2 <= usize::from(width);
        let mut block = Block::bordered()
            .title(Span::styled(title, theme.title))
            .title_bottom(hint_line(PERSON_HINTS, width, theme));
        if fits_note {
            block = block.title(Line::styled(note, theme.faded).right_aligned());
        }
        let band = Rect {
            x: frame.x.saturating_sub(1),
            width: frame.width + 2,
            ..frame
        }
        .intersection(*buf.area());
        Clear.render(band, buf);
        buf.set_style(band, theme.surface_raised);
        block.render(frame, buf);
        for (y, line) in (frame.y + 1..frame.bottom() - 1).zip(&lines) {
            buf.set_line(frame.x + 2, y, line, text_width);
        }
    }
}

/// `line` wrapped at `width` back to the left edge, each row keeping the
/// styles of the spans its text came from.
fn wrap_line(line: &Line<'static>, width: usize) -> Vec<Line<'static>> {
    let text: String = line
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    let mut cursor = 0;
    textwrap::wrap(&text, width.max(1))
        .into_iter()
        .map(|piece| {
            let start = cursor + text[cursor..].find(piece.as_ref()).unwrap_or(0);
            let stop = start + piece.len();
            cursor = stop;
            let mut end = 0;
            let spans: Vec<Span<'static>> = line
                .spans
                .iter()
                .filter_map(|span| {
                    let from = end.max(start);
                    end += span.content.len();
                    let to = end.min(stop);
                    (from < to).then(|| Span::styled(text[from..to].to_string(), span.style))
                })
                .collect();
            Line::from(spans)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::super::fixtures::{self, user_id};
    use super::super::super::test_support::{CX, open_on, press, select, state_of};
    use super::super::super::tests::hint_keys;
    use super::super::super::view::Standing;
    use super::super::super::{RowKey, Tab};
    use super::*;
    use crate::config::AppState;
    use crate::prompt::ScriptedPrompter;
    use crate::repl::mesh::{Check, CoreCx, MESH_OFF};
    use crate::tui::popups::kit::detail::{DetailPane, DetailView};
    use crate::tui::popups::run::ANOTHER_RUN;
    use crate::tui::tests::Harness;
    use crate::tui::tests::grid::{dark_truecolor_theme, token_grid};
    use crate::utils::create_abort_signal;
    use crossterm::event::KeyCode;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Cell;
    use ratatui::style::Color;
    use serial_test::serial;
    use std::time::Duration;

    const BEA: &str = "c41d77a0e5b2f19c03d8a6e7f4b21c90";
    const SIZES: [(u16, u16); 3] = [(80, 24), (120, 36), (160, 48)];
    const CUT_MARK: &str = "…"; // debris-exempt: the mark a cut line would end in

    fn check(
        status: CheckStatus,
        what: &'static str,
        detail: &str,
        next_step: Option<&'static str>,
    ) -> Check {
        Check {
            status,
            what,
            detail: detail.to_string(),
            next_step,
        }
    }

    fn bea_report() -> DoctorReport {
        DoctorReport {
            checks: vec![
                check(CheckStatus::Ok, "trust", "you trust them", None),
                check(
                    CheckStatus::Warn,
                    "last seen",
                    "they said they were leaving; last seen 2h ago",
                    None,
                ),
                check(
                    CheckStatus::Ok,
                    "Coyote version",
                    "your versions of Coyote can talk to each other",
                    None,
                ),
                check(
                    CheckStatus::Warn,
                    "reachable",
                    "no route to them is known right now",
                    Some("wait until they are seen online, then check again"),
                ),
                check(
                    CheckStatus::Ok,
                    "last connection",
                    "no request to them has failed since the mesh came on",
                    None,
                ),
                check(
                    CheckStatus::Warn,
                    "did they refuse you",
                    "they refused or did not answer a request for their status card; \
                     they may not have trusted you yet",
                    Some("ask them to trust you with `.mesh access ask <who>`"),
                ),
            ],
        }
    }

    fn local_report() -> DoctorReport {
        DoctorReport {
            checks: vec![
                check(
                    CheckStatus::Ok,
                    "mesh on",
                    "the mesh is on in this session",
                    None,
                ),
                check(
                    CheckStatus::Ok,
                    "connection to the mesh service",
                    "connected to the mesh service",
                    None,
                ),
                check(
                    CheckStatus::Ok,
                    "what the mesh service last reported",
                    "2 other machines on this network",
                    None,
                ),
                check(
                    CheckStatus::Ok,
                    "wider network",
                    "connected through 'Air Barcelona Node'",
                    None,
                ),
                check(CheckStatus::Ok, "sessions seen", "4 sessions seen", None),
                check(
                    CheckStatus::Warn,
                    "mailbox server",
                    "no mailbox server seen; messages to people who are offline can't be \
                     held for them",
                    Some("add one to `mesh.propagation_nodes`"),
                ),
            ],
        }
    }

    fn checked_bea(report: Result<DoctorReport, String>) -> PersonCheck {
        let check = PersonCheck::new("Bea".to_string(), BEA.to_string());
        finished(&check.slot, report);
        check
    }

    fn drawn(check: &PersonCheck, width: u16, height: u16, theme: &Theme) -> Buffer {
        let area = Rect::new(0, 0, width, height);
        let mut buf = Buffer::empty(area);
        check.render(area, &mut buf, theme);
        buf
    }

    fn screen(buf: &Buffer) -> String {
        let area = buf.area;
        (area.top()..area.bottom())
            .map(|y| {
                let row: String = (area.left()..area.right())
                    .map(|x| buf[(x, y)].symbol())
                    .collect();
                row.trim_end().to_string()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The cells of the first row that shows `text`, one per character.
    fn cells_of(buf: &Buffer, text: &str) -> Vec<Cell> {
        let area = buf.area;
        (area.top()..area.bottom())
            .find_map(|y| {
                let row: Vec<&Cell> = (area.left()..area.right()).map(|x| &buf[(x, y)]).collect();
                let symbols: String = row.iter().map(|cell| cell.symbol()).collect();
                let skip = symbols[..symbols.find(text)?].chars().count();
                let shown = row[skip..skip + text.chars().count()].iter();
                Some(shown.map(|cell| (*cell).clone()).collect())
            })
            .unwrap_or_else(|| panic!("{text} is not drawn"))
    }

    fn bold(cell: &Cell) -> bool {
        cell.modifier.contains(Modifier::BOLD)
    }

    /// The screen's words one space apart, the box's sides dropped, so a
    /// line wrapped over rows reads whole.
    fn spaced(screen: &str) -> String {
        screen
            .replace('│', " ") // debris-exempt: the box's drawn side
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn doctor_line() -> String {
        command_line(&format!("{} c41d77a0", doctor_words()))
    }

    async fn run(job: PopupJob, app: &AppState) {
        let PopupJob::Core(core) = job else {
            panic!("the check runs no core");
        };
        let abort = create_abort_signal();
        let prompter = ScriptedPrompter::refusing();
        let outcome = core(CoreCx {
            app,
            abort: &abort,
            prompter: &prompter,
        })
        .await
        .unwrap();
        assert_eq!(outcome.text.plain(), "");
    }

    fn done() -> RunResult {
        RunResult {
            output: String::new(),
            error: None,
            cancelled: false,
        }
    }

    /// Contacts with Bea's row selected.
    fn on_contacts(width: u16, height: u16) -> Harness {
        let mut harness = open_on(width, height, fixtures::view());
        press(&mut harness, KeyCode::Tab);
        press(&mut harness, KeyCode::Tab);
        assert_eq!(state_of(&mut harness).tab, Tab::Contacts);
        let bea = RowKey::User {
            standing: Standing::Trusted,
            id: user_id("Bea"),
        };
        select(state_of(&mut harness), &bea);
        harness
    }

    /// Contacts with the check of Bea open over it, `report` already in.
    fn checking_bea_over_contacts(
        width: u16,
        height: u16,
        report: Result<DoctorReport, String>,
    ) -> Harness {
        let mut harness = on_contacts(width, height);
        let open = OpenModal {
            kind: Modal::Health,
            body: Body::Flow(Box::new(checked_bea(report))),
            on_yes: None,
            row: None,
        };
        state_of(&mut harness).show_modal(open, &CX);
        harness.draw();
        harness
    }

    /// The whole terminal as a grid of colour tokens, drawn in the theme whose
    /// tokens are all told apart.
    fn token_screen(harness: &mut Harness, width: u16, height: u16) -> String {
        let theme = dark_truecolor_theme();
        harness.app.set_no_color(false);
        harness.app.set_theme(dark_truecolor_theme());
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| harness.app.render(frame)).unwrap();
        token_grid(terminal.backend().buffer(), &theme)
    }

    #[test]
    fn the_person_check_over_contacts_snapshots() {
        for (width, height) in SIZES {
            let mut harness = checking_bea_over_contacts(width, height, Ok(bea_report()));
            let screen = harness.draw();
            let plain = resized(&mut harness, width, height);
            assert_whole_check(&plain, &format!("{width}x{height}"));
            assert!(!plain.contains("for more"), "{width}x{height}: {plain}");
            insta::assert_snapshot!(
                format!("health_person_over_contacts_{width}x{height}"),
                screen
            );
        }
        let mut harness = checking_bea_over_contacts(120, 36, Ok(bea_report()));
        insta::assert_snapshot!(
            "health_person_over_contacts_tokens_120x36",
            token_screen(&mut harness, 120, 36)
        );
    }

    /// Every row the check must never lose is on `screen`.
    fn assert_whole_check(screen: &str, size: &str) {
        let words = spaced(&inside_the_box(screen));
        for essential in [
            format!("{PERSON_HEADING}Bea:"),
            "Summary: 0 failed, 3 to look at, 3 passed.".to_string(),
            format!("Same as {}", doctor_line()),
            "r run again".to_string(),
        ] {
            assert!(words.contains(&essential), "{size}: {screen}");
        }
        for shown in bea_report().checks {
            assert!(words.contains(&shown.detail), "{size}: {screen}");
        }
        for step in [
            "! next step: wait until they are seen online, then check again",
            "! next step: ask them to trust you with .mesh access ask c41d77a0",
        ] {
            assert!(words.contains(step), "{size}: {screen}");
        }
    }

    /// The rows of the check's box, top and bottom borders included, cut to
    /// its columns so the screen behind it does not run into its lines.
    fn inside_the_box(screen: &str) -> String {
        let rows: Vec<Vec<char>> = screen.lines().map(|row| row.chars().collect()).collect();
        let top = rows
            .iter()
            .position(|row| String::from_iter(row).contains(PERSON_HEADING))
            .unwrap_or_else(|| panic!("no check box in {screen}"));
        let left = rows[top].iter().position(|&c| c == '┌').unwrap(); // debris-exempt: the box's drawn corner
        let right = rows[top].iter().rposition(|&c| c == '┐').unwrap(); // debris-exempt: the box's drawn corner
        let mut cut = Vec::new();
        for row in &rows[top..] {
            cut.push(String::from_iter(&row[left..=right]));
            let bottom = row[left] == '└'; // debris-exempt: the box's drawn corner
            if bottom {
                break;
            }
        }
        cut.join("\n")
    }

    fn resized(harness: &mut Harness, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| harness.app.render(frame)).unwrap();
        screen(terminal.backend().buffer())
    }

    /// The first and last rows in view and the rows in all, from the note
    /// under a scrolled check.
    fn lines_in_view(screen: &str) -> (usize, usize, usize) {
        let note = screen
            .split("Lines ")
            .nth(1)
            .and_then(|rest| rest.split(',').next())
            .unwrap_or_else(|| panic!("no rows note in {screen}"));
        let (shown, total) = note.split_once(" of ").unwrap();
        let (top, last) = shown.split_once('-').unwrap();
        (
            top.parse().unwrap(),
            last.parse().unwrap(),
            total.parse().unwrap(),
        )
    }

    #[test]
    fn a_short_screen_scrolls_the_person_check_to_its_summary_and_keeps_its_place_on_resize() {
        let mut harness = checking_bea_over_contacts(80, 16, Ok(bea_report()));
        let first = resized(&mut harness, 80, 16);
        assert!(first.contains("Lines 1-"), "{first}");
        assert!(first.contains("PgDn for more"), "{first}");
        assert!(!first.contains("Summary:"), "{first}");
        let mut seen = spaced(&first);
        let mut screen = first;
        for _ in 0..20 {
            if screen.contains("PgUp for more") && !screen.contains("PgDn") {
                break;
            }
            press(&mut harness, KeyCode::Down);
            screen = resized(&mut harness, 80, 16);
            seen.push(' ');
            seen.push_str(&spaced(&screen));
        }
        for essential in [
            "Summary: 0 failed, 3 to look at, 3 passed.".to_string(),
            format!("Same as {}", doctor_line()),
        ] {
            assert!(screen.contains(&essential), "{screen}");
        }
        for shown in bea_report().checks {
            assert!(seen.contains(shown.what), "{} in {seen}", shown.what);
        }
        let taller = resized(&mut harness, 80, 19);
        assert!(taller.contains(SAME_AS), "{taller}");
        let (top, last, total) = lines_in_view(&taller);
        assert_eq!(last, total, "{taller}");
        let shorter = resized(&mut harness, 80, 16);
        let (kept, last, _) = lines_in_view(&shorter);
        assert_eq!(kept, top, "{shorter}");
        assert!(last < total, "{shorter}");
        press(&mut harness, KeyCode::PageUp);
        let back = resized(&mut harness, 80, 16);
        assert!(lines_in_view(&back).0 < top, "{back}");
        let whole = resized(&mut harness, 80, 24);
        assert_whole_check(&whole, "80x24");
        assert!(!whole.contains("for more"), "{whole}");
    }

    #[test]
    fn the_person_check_keeps_its_place_as_the_terminal_resizes() {
        let mut harness = checking_bea_over_contacts(120, 36, Ok(bea_report()));
        for (width, height) in [(120, 36), (80, 24), (160, 48), (120, 36)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal.draw(|frame| harness.app.render(frame)).unwrap();
            let screen = screen(terminal.backend().buffer());
            for essential in [
                format!("{PERSON_HEADING}Bea:"),
                "Summary: 0 failed, 3 to look at, 3 passed.".to_string(),
                "r run again".to_string(),
                "Esc close".to_string(),
            ] {
                assert!(screen.contains(&essential), "{width}x{height}: {screen}");
            }
        }
    }

    #[test]
    fn every_key_the_person_check_names_does_what_it_says_over_contacts() {
        for key in hint_keys(PERSON_HINTS) {
            let mut harness = checking_bea_over_contacts(120, 36, Ok(bea_report()));
            let state = state_of(&mut harness);
            match key {
                "r" => {
                    let outcome = state.on_key(PopupKey::Act('r'), &CX);
                    assert!(matches!(outcome, PopupOutcome::Run(PopupJob::Core(_))));
                    assert!(state.modal.is_some());
                }
                "c" => {
                    let outcome = state.on_key(PopupKey::Act('c'), &CX);
                    assert!(
                        matches!(outcome, PopupOutcome::ToComposer(line) if line == doctor_line())
                    );
                    assert!(state.modal.is_none());
                }
                "Esc" => {
                    let outcome = state.on_key(PopupKey::Esc, &CX);
                    assert!(matches!(outcome, PopupOutcome::None));
                    assert!(state.modal.is_none());
                }
                key => panic!("no test presses {key}"),
            }
        }
        let mut harness = checking_bea_over_contacts(120, 36, Ok(bea_report()));
        let state = state_of(&mut harness);
        assert!(matches!(
            state.on_key(PopupKey::Act('x'), &CX),
            PopupOutcome::None
        ));
        assert!(state.modal.is_some());
    }

    #[tokio::test]
    #[serial]
    async fn opening_the_check_starts_it_and_its_result_shows_in_the_box() {
        let mut harness = on_contacts(120, 36);
        let (open, start) = open_person("Bea".to_string(), BEA.to_string());
        state_of(&mut harness).show_modal(open, &CX);
        let screen = harness.draw();
        assert!(screen.contains(CHECKING), "{screen}");
        assert!(!screen.contains(NOT_YET), "{screen}");
        let PopupOutcome::Run(job) = start else {
            panic!("opening the check starts nothing");
        };
        let app = AppState::test_with(|config| config.mesh.enabled = false);
        run(job, &app).await;
        let state = state_of(&mut harness);
        state.on_result(done());
        assert!(state.modal.is_some());
        assert_eq!(state.banner, None);
        let screen = harness.draw();
        let refusal = format!("{} {MESH_OFF}", BannerKind::Error.glyph());
        assert!(screen.contains(&refusal), "{screen}");
        assert!(!screen.contains("Summary:"), "{screen}");
    }

    #[test]
    fn r_right_after_opening_the_check_starts_no_second_one() {
        let mut harness = on_contacts(120, 36);
        let (open, _start) = open_person("Bea".to_string(), BEA.to_string());
        let state = state_of(&mut harness);
        state.show_modal(open, &CX);
        assert!(matches!(
            state.on_key(PopupKey::Act('r'), &CX),
            PopupOutcome::None
        ));
        assert!(state.modal.is_some());
    }

    #[test]
    fn a_check_blocked_by_another_run_stops_showing_as_running_over_contacts() {
        let mut harness = on_contacts(120, 36);
        let (open, _start) = open_person("Bea".to_string(), BEA.to_string());
        state_of(&mut harness).show_modal(open, &CX);
        let screen = harness.draw();
        assert!(screen.contains(CHECKING), "{screen}");
        let state = state_of(&mut harness);
        state.on_result(RunResult {
            output: String::new(),
            error: Some(ANOTHER_RUN.to_string()),
            cancelled: false,
        });
        assert!(state.modal.is_some());
        let screen = harness.draw();
        assert!(!screen.contains(CHECKING), "{screen}");
        assert!(screen.contains(NOT_YET), "{screen}");
        let state = state_of(&mut harness);
        assert!(matches!(
            state.on_key(PopupKey::Act('r'), &CX),
            PopupOutcome::Run(PopupJob::Core(_))
        ));
    }

    #[test]
    fn a_hostile_name_never_reaches_the_screen_raw() {
        let mut harness = on_contacts(120, 36);
        let name = format!("Bea{HOSTILE}\nCole");
        let open = OpenModal {
            kind: Modal::Health,
            body: Body::Flow(Box::new(PersonCheck::new(name, BEA.to_string()))),
            on_yes: None,
            row: None,
        };
        state_of(&mut harness).show_modal(open, &CX);
        harness.draw();
        let screen = resized(&mut harness, 120, 36);
        assert_no_hostile_text(&screen, "title");
        assert!(
            screen.contains(&format!("{PERSON_HEADING}Bea[31m Cole:")),
            "{screen}"
        );
    }

    #[test]
    fn the_person_check_keeps_its_title_every_check_summary_and_keys_at_every_size() {
        let theme = Theme::fallback(false);
        let check = checked_bea(Ok(bea_report()));
        for (width, height) in SIZES {
            let screen = screen(&drawn(&check, width, height, &theme));
            let words = spaced(&screen);
            for essential in [
                format!("{PERSON_HEADING}Bea:"),
                "Summary: 0 failed, 3 to look at, 3 passed.".to_string(),
                format!("Same as {}", doctor_line()),
                "r run again".to_string(),
                "Esc close".to_string(),
            ] {
                assert!(words.contains(&essential), "{width}x{height}: {screen}");
            }
            for shown in bea_report().checks {
                let kind = match shown.status {
                    CheckStatus::Ok => BannerKind::Ok,
                    CheckStatus::Warn => BannerKind::Warn,
                    CheckStatus::Fail => BannerKind::Error,
                };
                let line = format!("{} {}: {}", kind.glyph(), shown.what, shown.detail);
                assert!(
                    words.contains(&line),
                    "{width}x{height}: {line} in {screen}"
                );
            }
            for step in [
                "! next step: wait until they are seen online, then check again",
                "! next step: ask them to trust you with .mesh access ask c41d77a0",
            ] {
                assert!(words.contains(step), "{width}x{height}: {screen}");
            }
            assert!(!screen.contains(CUT_MARK), "{width}x{height}: {screen}");
        }
    }

    #[test]
    fn marks_are_plain_text_and_a_step_only_follows_a_check_with_one_in_the_warning_colour() {
        let theme = dark_truecolor_theme();
        let check = checked_bea(Ok(bea_report()));
        let buf = drawn(&check, 120, 36, &theme);
        let text = Color::Reset;
        let warn = theme.thread_running.fg.unwrap();
        let expected = [
            (BannerKind::Ok.glyph(), text, false, 3),
            (BannerKind::Warn.glyph(), text, false, 3),
            (STEP_MARK, warn, true, 2),
        ];
        for (mark, fg, bold, count) in expected {
            let cells: Vec<_> = buf
                .content
                .iter()
                .filter(|cell| cell.symbol() == mark)
                .collect();
            assert_eq!(cells.len(), count, "{mark}");
            for cell in cells {
                assert_eq!(cell.fg, fg, "{mark}");
                assert_eq!(cell.modifier.contains(Modifier::BOLD), bold, "{mark}");
            }
        }
        assert!(
            !buf.content
                .iter()
                .any(|cell| cell.symbol() == BannerKind::Error.glyph())
        );
    }

    #[test]
    fn a_label_is_bold_a_step_is_in_the_warning_colour_and_its_command_in_the_accent() {
        let theme = dark_truecolor_theme();
        let check = checked_bea(Ok(bea_report()));
        let buf = drawn(&check, 120, 36, &theme);
        let cells = |text: &str| cells_of(&buf, text);
        let accent = theme.your_turn.fg.unwrap();
        let warn = theme.thread_running.fg.unwrap();
        assert!(cells("reachable:").iter().all(bold));
        assert!(!cells(" no route to them").iter().any(bold));
        let step = cells("next step: ask them to trust you with ");
        assert!(step.iter().all(|cell| cell.fg == warn && !bold(cell)));
        let command = cells(".mesh access ask c41d77a0");
        assert!(command.iter().all(|cell| cell.fg == accent && !bold(cell)));
        assert!(!screen(&buf).contains('`'));
        assert!(
            cells("Same as")
                .iter()
                .all(|cell| Some(cell.fg) == theme.faded.fg)
        );
        let same = cells(".mesh doctor c41d77a0");
        assert!(same.iter().all(|cell| cell.fg == accent));
    }

    #[test]
    fn a_failed_check_is_marked_as_failed() {
        let theme = dark_truecolor_theme();
        let report = DoctorReport {
            checks: vec![check(
                CheckStatus::Fail,
                "mesh on",
                "the mesh is off",
                Some("join with `.mesh on`, or set `mesh.enabled`"),
            )],
        };
        let check = checked_bea(Ok(report));
        let buf = drawn(&check, 120, 36, &theme);
        let mark = buf
            .content
            .iter()
            .find(|cell| cell.symbol() == BannerKind::Error.glyph())
            .expect("the failure is marked");
        assert_eq!(mark.fg, Color::Reset);
        let words = spaced(&screen(&buf));
        assert!(
            words.contains("Summary: 1 failed, 0 to look at, 0 passed."),
            "{words}"
        );
    }

    #[test]
    fn a_check_of_this_session_shows_the_own_session_refusal() {
        let refusal =
            "c41d77a0 is this session's own hash; a session cannot message or ask itself.";
        let check = checked_bea(Err(refusal.to_string()));
        let words = spaced(&screen(&drawn(&check, 80, 24, &Theme::fallback(false))));
        let refusal = format!("{} {refusal}", BannerKind::Error.glyph());
        assert!(words.contains(&refusal), "{words}");
    }

    #[test]
    fn the_box_says_when_no_check_has_run_and_while_one_runs() {
        let theme = Theme::fallback(false);
        let mut check = PersonCheck::new("Bea".to_string(), BEA.to_string());
        let words = spaced(&screen(&drawn(&check, 120, 36, &theme)));
        assert!(words.contains(NOT_YET), "{words}");
        assert!(matches!(check.on_key(PopupKey::Act('r')), FlowStep::Run(_)));
        let words = spaced(&screen(&drawn(&check, 120, 36, &theme)));
        assert!(words.contains(CHECKING), "{words}");
        assert!(!words.contains(NOT_YET), "{words}");
        finished(&check.slot, Ok(bea_report()));
        assert!(matches!(check.on_result(&done()), FlowStep::Stay));
        let words = spaced(&screen(&drawn(&check, 120, 36, &theme)));
        assert!(words.contains("Summary: 0 failed"), "{words}");
    }

    #[test]
    fn a_cancelled_check_stops_showing_as_running() {
        let theme = Theme::fallback(false);
        let mut check = checked_bea(Ok(bea_report()));
        assert!(matches!(check.on_key(PopupKey::Act('r')), FlowStep::Run(_)));
        check.on_result(&RunResult {
            output: String::new(),
            error: None,
            cancelled: true,
        });
        let words = spaced(&screen(&drawn(&check, 120, 36, &theme)));
        assert!(!words.contains(CHECKING), "{words}");
        assert!(words.contains("Summary: 0 failed"), "{words}");
        assert!(matches!(check.on_key(PopupKey::Act('r')), FlowStep::Run(_)));
    }

    #[test]
    fn r_twice_starts_one_check_until_a_failed_result_comes_back() {
        let mut check = checked_bea(Ok(bea_report()));
        assert!(matches!(
            check.on_key(PopupKey::Act('r')),
            FlowStep::Run(PopupOutcome::Run(PopupJob::Core(_)))
        ));
        assert!(matches!(check.on_key(PopupKey::Act('r')), FlowStep::Stay));
        check.on_result(&RunResult {
            output: String::new(),
            error: Some("the mesh service went away".to_string()),
            cancelled: false,
        });
        assert!(matches!(
            check.on_key(PopupKey::Act('r')),
            FlowStep::Run(PopupOutcome::Run(PopupJob::Core(_)))
        ));
    }

    fn local_drawn(slot: &Slot, now: SystemTime, width: u16, height: u16, theme: &Theme) -> Buffer {
        let area = Rect::new(0, 0, width, height);
        let mut buf = Buffer::empty(area);
        let mut pane = DetailPane::new("Me").section(local_section(slot, now, theme));
        DetailView {
            pane: &mut pane,
            actions: None,
            theme,
        }
        .render(area, &mut buf);
        buf
    }

    fn local_screen(slot: &Slot, now: SystemTime, width: u16, height: u16) -> String {
        screen(&local_drawn(
            slot,
            now,
            width,
            height,
            &Theme::fallback(false),
        ))
    }

    fn checked_at(slot: &Slot) -> SystemTime {
        lock(slot).last.as_ref().unwrap().at
    }

    #[test]
    fn the_local_report_lays_out_the_commands_heading_checks_and_summary_at_every_size() {
        let slot = Slot::default();
        finished(&slot, Ok(local_report()));
        let now = checked_at(&slot) + Duration::from_secs(3);
        for (width, height) in SIZES {
            let screen = local_screen(&slot, now, width, height);
            let words = spaced(&screen);
            let wider = format!(
                "{} wider network: connected through 'Air Barcelona Node'",
                BannerKind::Ok.glyph()
            );
            for essential in [
                "Health check checked 3s ago",
                LOCAL_HEADING,
                &wider,
                "! next step: add one to mesh.propagation_nodes",
                "Summary: 0 failed, 1 to look at, 5 passed.",
                PERSON_HINT,
            ] {
                assert!(words.contains(essential), "{width}x{height}: {screen}");
            }
            assert!(!screen.contains(CUT_MARK), "{width}x{height}: {screen}");
            insta::assert_snapshot!(format!("health_local_{width}x{height}"), screen);
        }
    }

    #[test]
    fn the_local_report_draws_marks_plain_labels_bold_and_steps_in_the_warning_colour() {
        let slot = Slot::default();
        finished(&slot, Ok(local_report()));
        let now = checked_at(&slot);
        let theme = dark_truecolor_theme();
        let buf = local_drawn(&slot, now, 120, 36, &theme);
        let cells = |text: &str| cells_of(&buf, text);
        assert!(cells(LOCAL_HEADING).iter().all(bold));
        assert!(
            cells("checked 0s ago")
                .iter()
                .all(|cell| Some(cell.fg) == theme.faded.fg)
        );
        let mark = &cells(BannerKind::Warn.glyph())[0];
        assert!(mark.fg == Color::Reset && !bold(mark));
        assert!(cells("mailbox server:").iter().all(bold));
        assert!(
            cells("!")
                .iter()
                .all(|cell| Some(cell.fg) == theme.thread_running.fg && bold(cell))
        );
        let command = cells("mesh.propagation_nodes");
        assert!(
            command
                .iter()
                .all(|cell| Some(cell.fg) == theme.your_turn.fg)
        );
        let hint = format!("{HINT_INDENT}{PERSON_HINT}");
        let hint = cells(&hint);
        assert!(
            hint[HINT_INDENT.len()..]
                .iter()
                .all(|cell| Some(cell.fg) == theme.faded.fg)
        );
    }

    #[test]
    fn the_local_report_before_and_during_a_check_says_so_and_no_time() {
        let slot = Slot::default();
        let now = SystemTime::now();
        let words = spaced(&local_screen(&slot, now, 120, 36));
        assert!(words.contains(NOT_YET), "{words}");
        assert!(!words.contains("checked"), "{words}");
        let _job = local_job(Arc::clone(&slot));
        let words = spaced(&local_screen(&slot, now, 120, 36));
        assert!(words.contains(CHECKING), "{words}");
        assert!(!words.contains(LOCAL_HEADING), "{words}");
    }

    #[test]
    fn a_cancelled_local_check_stops_showing_as_running() {
        let slot = Slot::default();
        let now = SystemTime::now();
        let _job = local_job(Arc::clone(&slot));
        settled(&slot);
        let words = spaced(&local_screen(&slot, now, 120, 36));
        assert!(!words.contains(CHECKING), "{words}");
        assert!(words.contains(NOT_YET), "{words}");
    }

    /// An escape sequence, a bell, a bidi override and a zero-width space.
    const HOSTILE: &str = "\u{1b}[31m\u{7}\u{202e}\u{200b}";

    fn hostile_report() -> DoctorReport {
        DoctorReport {
            checks: vec![check(
                CheckStatus::Ok,
                "route",
                &format!("connected through {HOSTILE}relay"),
                None,
            )],
        }
    }

    fn assert_no_hostile_text(screen: &str, at: &str) {
        for ch in HOSTILE.chars().filter(|ch| !ch.is_ascii_graphic()) {
            assert!(
                !screen.contains(ch),
                "{at}: {ch:?} reached the screen:\n{screen:?}"
            );
        }
    }

    #[test]
    fn peer_text_in_a_check_or_a_refusal_never_reaches_the_screen_raw() {
        let theme = Theme::fallback(false);
        let refusal = format!("{HOSTILE}bea refused");
        for (report, shown) in [
            (Ok(hostile_report()), "relay"),
            (Err(refusal), "bea refused"),
        ] {
            let check = checked_bea(report.clone());
            let boxed = screen(&drawn(&check, 120, 36, &theme));
            assert!(boxed.contains(shown), "{boxed}");
            assert_no_hostile_text(&boxed, "box");
            let slot = Slot::default();
            finished(&slot, report);
            let section = local_screen(&slot, SystemTime::now(), 120, 36);
            assert!(section.contains(shown), "{section}");
            assert_no_hostile_text(&section, "section");
        }
    }

    #[test]
    fn the_command_the_check_names_is_the_doctor_command_in_the_table() {
        let doctor = COMMANDS
            .iter()
            .find(|spec| spec.verb == "doctor")
            .expect("the table has the doctor command");
        let head = [".mesh", doctor.group, doctor.verb]
            .into_iter()
            .filter(|word| !word.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(doctor_words(), head);
        assert!(
            doctor.usage.starts_with(&format!("{head} ")),
            "{}",
            doctor.usage
        );
    }

    #[tokio::test]
    #[serial]
    async fn the_local_job_with_the_mesh_off_reports_how_to_join() {
        for (enabled, detail, step) in [
            (
                false,
                "the mesh is off",
                "join with .mesh on, or set mesh.enabled",
            ),
            (
                true,
                "the mesh is set to start but is not running in this session",
                "run .mesh on",
            ),
        ] {
            let app = AppState::test_with(|config| config.mesh.enabled = enabled);
            let slot = Slot::default();
            run(local_job(Arc::clone(&slot)), &app).await;
            let words = spaced(&local_screen(&slot, SystemTime::now(), 120, 36));
            let failed = format!("{} mesh on: {detail}", BannerKind::Error.glyph());
            assert!(words.contains(&failed), "{enabled}: {words}");
            assert!(
                words.contains(&format!("! next step: {step}")),
                "{enabled}: {words}"
            );
            assert!(
                words.contains("Summary: 1 failed, 0 to look at, 0 passed."),
                "{words}"
            );
        }
    }

    #[test]
    fn the_time_since_a_check_is_in_its_largest_whole_unit() {
        let at = SystemTime::UNIX_EPOCH;
        for (secs, said) in [
            (3, "checked 3s ago"),
            (125, "checked 2m ago"),
            (7_300, "checked 2h ago"),
            (200_000, "checked 2d ago"),
        ] {
            assert_eq!(checked_ago(at, at + Duration::from_secs(secs)), said);
        }
        assert_eq!(
            checked_ago(at + Duration::from_secs(5), at),
            "checked 0s ago"
        );
    }
}
