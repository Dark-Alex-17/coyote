//! The health checks `.mesh doctor` runs, on screen: this session's report
//! as a section a pane shows, and the read-only box that checks one person
//! or session.

use super::super::tree::printable;
use super::super::view::SessionId;
use super::{Body, DialogSpec, FlowBody, FlowStep, Modal, OpenModal, no_answer};
use crate::repl::mesh::{
    CheckStatus, CoreOutcome, DoctorReport, LOCAL_HEADING, NEXT_STEP, PERSON_HEADING, doctor_local,
    doctor_person, step_for, summary_line,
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
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Widget};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;
use unicode_width::UnicodeWidthStr;

/// The person check offers no options; its keys are its own.
pub(super) static SPEC: DialogSpec = DialogSpec {
    actions: || &[],
    on_answer: no_answer,
};

const LOCAL_TITLE: &str = "Health check";
const PERSON_HINT: &str = "h on a contact checks that one person.";
const NOT_YET: &str = "Press r to check.";
const CHECKING: &str = "Checking...";
const STEP_MARK: &str = "!";
const READ_ONLY: &str = "read-only";
const SAME_AS: &str = "Same as ";
const DOCTOR_LINE: &str = ".mesh doctor";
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

/// This session's checks, into `slot`.
pub(in crate::tui::popups::mesh) fn local_job(slot: Slot) -> PopupJob {
    core_job(move |cx| {
        Box::pin(async move {
            started(&slot);
            let report = doctor_local(&cx, cx.app.config.mesh.enabled).await;
            finished(&slot, Ok(report));
            Ok(CoreOutcome::empty())
        })
    })
}

/// The checks between this session and the one at `destination`, into
/// `slot`. A refusal is stored for the screen to show rather than failing
/// the job, which would put it on the status line.
pub(in crate::tui::popups::mesh) fn person_job(slot: Slot, destination: String) -> PopupJob {
    core_job(move |cx| {
        Box::pin(async move {
            started(&slot);
            let report = doctor_person(&cx, &destination)
                .await
                .map_err(|error| error.to_string());
            finished(&slot, report);
            Ok(CoreOutcome::empty())
        })
    })
}

/// One line of a report before it is wrapped.
enum Row {
    /// Text after a mark in its kind's colour, its later rows hung under
    /// the text.
    Marked(&'static str, BannerKind, String),
    Text(String),
}

/// The report's lines in the command's words, a step's `<who>` naming
/// `session`; one line instead while a check runs, before one has, or when
/// it was refused.
fn report_rows(health: &Health, session: Option<&str>) -> Vec<Row> {
    if health.running {
        return vec![Row::Text(CHECKING.to_string())];
    }
    let Some(checked) = &health.last else {
        return vec![Row::Text(NOT_YET.to_string())];
    };
    let report = match &checked.report {
        Ok(report) => report,
        Err(reason) => {
            let kind = BannerKind::Error;
            return vec![Row::Marked(kind.glyph(), kind, reason.clone())];
        }
    };
    let mut rows = Vec::new();
    for check in &report.checks {
        let kind = match check.status {
            CheckStatus::Ok => BannerKind::Ok,
            CheckStatus::Warn => BannerKind::Warn,
            CheckStatus::Fail => BannerKind::Error,
        };
        let text = format!("{}: {}", check.what, check.detail);
        rows.push(Row::Marked(kind.glyph(), kind, text));
        if let Some(step) = step_for(check, session) {
            let text = format!("{NEXT_STEP}{step}");
            rows.push(Row::Marked(STEP_MARK, BannerKind::Warn, text));
        }
    }
    rows.push(Row::Text(String::new()));
    rows.push(Row::Text(summary_line(report)));
    rows
}

/// This session's report as a section, with how long before `now` it was
/// checked at its right.
pub(in crate::tui::popups::mesh) fn local_section(
    slot: &Slot,
    now: SystemTime,
    theme: &Theme,
) -> Section {
    let health = lock(slot);
    let mut section = Section::new(LOCAL_TITLE);
    if let Some(checked) = health.last.as_ref().filter(|_| !health.running) {
        section = section
            .right(checked_ago(checked.at, now))
            .text(LOCAL_HEADING)
            .text("");
    }
    report_rows(&health, None)
        .into_iter()
        .fold(section, |section, row| match row {
            Row::Marked(mark, kind, text) => {
                section.bulleted(Span::styled(mark, kind.style(theme)), text, Style::new())
            }
            Row::Text(text) => section.text(text),
        })
        .text("")
        .text(PERSON_HINT)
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
}

impl PersonCheck {
    fn new(name: String, destination: String) -> Self {
        Self {
            name,
            destination,
            slot: Slot::default(),
        }
    }

    fn job(&self) -> PopupJob {
        person_job(Arc::clone(&self.slot), self.destination.clone())
    }

    /// The command that runs the same checks, naming the session by its
    /// short hash, which the REPL takes whatever the session is called.
    fn command(&self) -> String {
        let session = SessionId::new(&self.destination);
        command_line(&format!("{DOCTOR_LINE} {}", session.short()))
    }

    fn lines(&self, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let rows = report_rows(&lock(&self.slot), Some(&self.destination));
        let mut lines: Vec<Line<'static>> = rows
            .into_iter()
            .flat_map(|row| row_lines(row, width, theme))
            .collect();
        lines.push(Line::styled(RULE.repeat(width), theme.separator));
        let same_as = format!("{SAME_AS}{}", self.command());
        lines.extend(wrap(&same_as, width).into_iter().map(Line::raw));
        lines
    }
}

impl FlowBody for PersonCheck {
    /// `r` checks again, leaving the box open; `c` closes it with the
    /// command in the composer, and Esc closes it.
    fn on_key(&mut self, key: PopupKey) -> FlowStep {
        match key {
            PopupKey::Act('r') => FlowStep::Run(PopupOutcome::Run(self.job())),
            PopupKey::Act('c') => FlowStep::Close(PopupOutcome::ToComposer(self.command())),
            PopupKey::Esc => FlowStep::Close(PopupOutcome::None),
            _ => FlowStep::Stay,
        }
    }

    /// A check that ended without storing a report, cancelled or failed,
    /// stops showing as running.
    fn on_result(&mut self, _result: &RunResult) -> FlowStep {
        lock(&self.slot).running = false;
        FlowStep::Stay
    }

    /// Centres the box in `area`, as tall as its wrapped lines and no
    /// taller than the area.
    fn render(&self, area: Rect, buf: &mut Buffer, theme: &Theme) {
        let room = area.inner(MARGIN).intersection(*buf.area());
        let width = share_width(PERSON_SHARE, area.width).min(room.width);
        if width <= CHROME || room.height <= 2 {
            return;
        }
        let text_width = width - CHROME;
        let lines = self.lines(usize::from(text_width), theme);
        let height = u16::try_from(lines.len())
            .unwrap_or(u16::MAX)
            .saturating_add(2)
            .min(room.height);
        let frame = Rect {
            x: room.x + (room.width - width) / 2,
            y: room.y + (room.height - height) / 2,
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
        Clear.render(frame, buf);
        buf.set_style(frame, theme.surface_raised);
        block.render(frame, buf);
        for (y, line) in (frame.y + 1..frame.bottom() - 1).zip(&lines) {
            buf.set_line(frame.x + 2, y, line, text_width);
        }
    }
}

fn row_lines(row: Row, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    match row {
        Row::Text(text) => wrap(&text, width).into_iter().map(Line::raw).collect(),
        Row::Marked(mark, kind, text) => {
            let indent = mark.width() + 1;
            wrap(&text, width.saturating_sub(indent))
                .into_iter()
                .enumerate()
                .map(|(at, piece)| {
                    let lead = if at == 0 {
                        Span::styled(format!("{mark} "), kind.style(theme))
                    } else {
                        Span::raw(" ".repeat(indent))
                    };
                    Line::from(vec![lead, Span::raw(piece)])
                })
                .collect()
        }
    }
}

fn wrap(text: &str, width: usize) -> Vec<String> {
    textwrap::wrap(text, width.max(1))
        .into_iter()
        .map(|piece| piece.into_owned())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::super::Tab;
    use super::super::super::fixtures;
    use super::super::super::test_support::{CX, open_on, press, state_of};
    use super::super::super::tests::hint_keys;
    use super::*;
    use crate::config::AppState;
    use crate::prompt::ScriptedPrompter;
    use crate::repl::mesh::{Check, CoreCx, MESH_OFF};
    use crate::tui::popups::kit::detail::{DetailPane, DetailView};
    use crate::tui::tests::Harness;
    use crate::tui::tests::grid::{dark_truecolor_theme, token_grid};
    use crate::utils::create_abort_signal;
    use crossterm::event::KeyCode;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::style::Modifier;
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
                    Some("ask them to trust you with .mesh access ask <who>"),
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
                    Some("add one to mesh.propagation_nodes"),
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
        command_line(".mesh doctor c41d77a0")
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

    fn on_contacts(width: u16, height: u16) -> Harness {
        let mut harness = open_on(width, height, fixtures::view());
        press(&mut harness, KeyCode::Tab);
        press(&mut harness, KeyCode::Tab);
        assert_eq!(state_of(&mut harness).tab, Tab::Contacts);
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
            for essential in [
                format!("{PERSON_HEADING}Bea:"),
                "Summary: 0 failed, 3 to look at, 3 passed.".to_string(),
                "r run again".to_string(),
            ] {
                assert!(screen.contains(&essential), "{width}x{height}: {screen}");
            }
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
        assert!(screen.contains(NOT_YET), "{screen}");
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
    fn each_mark_takes_its_kinds_colour_and_a_step_only_follows_a_check_with_one() {
        let theme = dark_truecolor_theme();
        let check = checked_bea(Ok(bea_report()));
        let buf = drawn(&check, 120, 36, &theme);
        let expected = [
            (BannerKind::Ok.glyph(), theme.thread_completed, 3),
            (BannerKind::Warn.glyph(), theme.thread_running, 3),
            (STEP_MARK, theme.thread_running, 2),
        ];
        for (mark, style, count) in expected {
            let cells: Vec<_> = buf
                .content
                .iter()
                .filter(|cell| cell.symbol() == mark)
                .collect();
            assert_eq!(cells.len(), count, "{mark}");
            for cell in cells {
                assert_eq!(cell.fg, style.fg.unwrap(), "{mark}");
                assert!(cell.modifier.contains(Modifier::BOLD), "{mark}");
            }
        }
        assert!(
            !buf.content
                .iter()
                .any(|cell| cell.symbol() == BannerKind::Error.glyph())
        );
    }

    #[test]
    fn a_failed_check_takes_the_failure_colour() {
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
        assert_eq!(mark.fg, theme.thread_failed.fg.unwrap());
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
        started(&check.slot);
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
        started(&check.slot);
        check.on_result(&RunResult {
            output: String::new(),
            error: None,
            cancelled: true,
        });
        let words = spaced(&screen(&drawn(&check, 120, 36, &theme)));
        assert!(!words.contains(CHECKING), "{words}");
        assert!(words.contains("Summary: 0 failed"), "{words}");
    }

    fn local_screen(slot: &Slot, now: SystemTime, width: u16, height: u16) -> String {
        let theme = Theme::fallback(false);
        let area = Rect::new(0, 0, width, height);
        let mut buf = Buffer::empty(area);
        let mut pane = DetailPane::new("Me").section(local_section(slot, now, &theme));
        DetailView {
            pane: &mut pane,
            actions: None,
            theme: &theme,
        }
        .render(area, &mut buf);
        screen(&buf)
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
    fn the_local_report_before_and_during_a_check_says_so_and_no_time() {
        let slot = Slot::default();
        let now = SystemTime::now();
        let words = spaced(&local_screen(&slot, now, 120, 36));
        assert!(words.contains(NOT_YET), "{words}");
        assert!(!words.contains("checked"), "{words}");
        started(&slot);
        let words = spaced(&local_screen(&slot, now, 120, 36));
        assert!(words.contains(CHECKING), "{words}");
        assert!(!words.contains(LOCAL_HEADING), "{words}");
    }

    #[tokio::test]
    #[serial]
    async fn the_local_job_with_the_mesh_off_reports_how_to_join() {
        for (enabled, detail, step) in [
            (
                false,
                "the mesh is off",
                "join with `.mesh on`, or set `mesh.enabled`",
            ),
            (
                true,
                "the mesh is set to start but is not running in this session",
                "run `.mesh on`",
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
