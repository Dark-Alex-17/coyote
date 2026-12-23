//! How the runs screen is drawn: a box over the transcript like the
//! notifications list, with the groups on the left and the selected group's
//! runs on the right, over the highlighted run's log or details. A narrow
//! box shows only the focused pane, under a strip naming the three. The
//! actions menu, the confirms and the new-run box are drawn over the
//! panes, centred.

use super::{
    Command, Dialog, LowerExtent, LowerMode, Menu, NewRun, Pane, RunsScreen, Target, submit_label,
};
use crate::function::jobs::JOB_KILL_GRACE;
use crate::runs::format::{
    MISSING, SEPARATOR, elapsed_text, fit_width, group_requester, started_text, status_text,
    strip_control, task_text,
};
use crate::runs::log::sanitize;
use crate::runs::model::{GroupStatus, GroupSummary, RunId, RunRecord, RunStatus};
use crate::tui::help::{MARGIN, fitting_hint};
use crate::tui::theme::{DIM, Theme};
use crate::tui::thread_tree::window_start;
use ansi_to_tui::IntoText;
use chrono::{DateTime, Local, Utc};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Widget};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const TITLE: &str = "Runs";
const SELECTED_MARK: &str = "▸";
const PARALLEL_MARK: &str = "∥";
const GROUPS_TITLE: &str = "GROUPS";
const ALL_GROUPS: &str = "all";
/// The groups pane's width, its right border included.
const GROUPS_COLUMNS: u16 = 25;
/// Under this width the runs table drops its agent and start columns.
const FULL_TABLE_MIN_COLUMNS: u16 = 90;
/// Under this width the box shows one pane at a time under a tab strip.
const SIDE_BY_SIDE_MIN_COLUMNS: u16 = 100;
/// The lower pane is left out when it would show fewer lines than this.
const LOWER_MIN_ROWS: u16 = 3;
const TASK_MIN_COLUMNS: usize = 12;
const NO_RUNS: &str = "No runs yet. Start one with: coyote runs submit -a <agent> \"<prompt>\"";
const NO_GROUP_RUNS: &str = "No runs in this group";
const NO_MATCHES: &str = "No runs match the filter";
const NO_LOG: &str = "No log yet";
const DETAILS_KEY_COLUMNS: usize = 10;

const HINTS: &[&str] = &[
    "j/k move  ^N/^P scroll  Tab pane  Enter log  Space actions  n new  / filter  ? keys  q/Esc close",
    "j/k move  Space actions  n new  / filter  ? keys  q/Esc close",
    "j/k  Space  ?  Esc",
];
/// Only a new run and closing do anything before the first run.
const EMPTY_HINTS: &[&str] = &["n new  q/Esc close", "Esc close"];
const FULL_LOG_HINTS: &[&str] = &[
    "j/k scroll  PgUp/PgDn page  f follow  Space actions  q/Esc back",
    "j/k scroll  f follow  Esc back",
];
const FILTER_HINTS: &[&str] = &[
    "type to filter  Up/Down move  Enter keep filter  Esc clear",
    "Enter keep  Esc clear",
];
const MENU_HINTS: &[&str] = &[
    "j/k choose  Enter do it  c to composer  Esc close",
    "Enter do it  c composer  Esc",
];
/// The menu's width, its borders included, when the box has room.
const MENU_COLUMNS: u16 = 58;
/// A group's menu is wider for its longer commands.
const GROUP_MENU_COLUMNS: u16 = 78;
const CONFIRM_COLUMNS: u16 = 58;
const NEW_RUN_COLUMNS: u16 = 96;
const NEW_RUN_TITLE: &str = "New run";
/// How many rows the new-run box's text wraps over.
const NEW_RUN_ROWS: usize = 3;
const NEW_RUN_NOTE: &str = "Ctrl+E edits in $EDITOR";
const NEW_RUN_HINTS: &[&str] = &[
    "Enter queue  Tab complete  Ctrl+E $EDITOR  Esc cancel",
    "Enter queue  Esc cancel",
];
/// Where an option's text starts in a menu row, after the mark and key.
const OPTION_TEXT_COLUMN: usize = 5;
/// Where every other dialog line starts.
const DIALOG_INDENT: &str = "  ";

/// The glyph and the style a run in `status` is drawn with, wherever the
/// TUI draws one.
pub(super) fn status_look(status: RunStatus, theme: &Theme) -> (&'static str, Style) {
    match status {
        RunStatus::Queued => ("◦", theme.faded),
        RunStatus::Waiting => ("◷", theme.faded),
        RunStatus::Stashed => ("-", theme.faded),
        RunStatus::Running => ("⠋", theme.thread_running.add_modifier(Modifier::BOLD)),
        RunStatus::Paused => ("⏸", theme.thread_running),
        RunStatus::Success => ("✓", theme.thread_completed),
        RunStatus::Failed
        | RunStatus::Killed
        | RunStatus::SpawnFailed
        | RunStatus::DependencyFailed => ("✗", theme.thread_failed),
    }
}

pub(in crate::tui) struct RunsView<'a> {
    pub(in crate::tui) screen: &'a RunsScreen,
    pub(in crate::tui) theme: &'a Theme,
    /// What running times count to and start times are shown in.
    pub(in crate::tui) now: DateTime<Local>,
}

impl Widget for RunsView<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        self.screen.extent.take();
        self.screen.lower_dropped.set(false);
        let area = area.intersection(*buf.area()).inner(MARGIN);
        if area.is_empty() {
            return;
        }
        let screen = self.screen;
        let theme = self.theme;
        let hints = if screen.snapshot.runs.is_empty() {
            EMPTY_HINTS
        } else if screen.filtering {
            FILTER_HINTS
        } else if screen.full_log {
            FULL_LOG_HINTS
        } else {
            HINTS
        };
        let mut block = Block::bordered()
            .title(Span::styled(TITLE, theme.heading))
            .title_bottom(Line::styled(fitting_hint(area.width, hints), DIM));
        let room = usize::from(area.width.saturating_sub(2)).saturating_sub(TITLE.width() + 1);
        let title_right = match &screen.message {
            Some(message) => Some(message.clone()),
            None => counts_text(&screen.snapshot.runs),
        };
        if let Some(text) = title_right.map(|text| format!(" {text} "))
            && text.width() <= room
        {
            block = block.title(Line::styled(text, DIM).right_aligned());
        }
        let inner = block.inner(area);
        Clear.render(area, buf);
        buf.set_style(area, theme.surface_raised);
        block.render(area, buf);
        if inner.is_empty() {
            return;
        }
        self.render_panes(area.width, inner, buf);
        self.render_dialog(inner, buf);
    }
}

impl RunsView<'_> {
    /// The full log, the focused pane alone when the box is `width`
    /// columns wide and narrow, or the three side by side.
    fn render_panes(&self, width: u16, inner: Rect, buf: &mut Buffer) {
        let screen = self.screen;
        let theme = self.theme;
        if screen.full_log {
            self.render_lower(inner, buf);
            return;
        }
        if width < SIDE_BY_SIDE_MIN_COLUMNS {
            self.render_narrow(inner, buf);
            return;
        }
        let groups_width = GROUPS_COLUMNS.min(inner.width / 2);
        let groups = Rect {
            width: groups_width,
            ..inner
        };
        let right = Rect {
            x: inner.x + groups_width,
            width: inner.width - groups_width,
            ..inner
        };
        let separator = Block::new()
            .borders(Borders::RIGHT)
            .border_style(theme.faded);
        let groups_inner = separator.inner(groups);
        separator.render(groups, buf);
        self.render_groups(groups_inner, buf);
        let lower_height = if screen.highlight.is_some() {
            (right.height / 2).saturating_sub(2)
        } else {
            0
        };
        if lower_height < LOWER_MIN_ROWS + 1 {
            screen.lower_dropped.set(true);
            self.render_runs(right, buf);
            return;
        }
        let runs = Rect {
            height: right.height - lower_height,
            ..right
        };
        let lower = Rect {
            y: runs.bottom(),
            height: lower_height,
            ..right
        };
        self.render_runs(runs, buf);
        self.render_lower(lower, buf);
    }

    /// The tab strip, a rule, and under them the focused pane alone.
    fn render_narrow(&self, inner: Rect, buf: &mut Buffer) {
        let theme = self.theme;
        let screen = self.screen;
        let lower_name = match screen.lower {
            LowerMode::Log => "LOG",
            LowerMode::Details => "DETAILS",
        };
        let mut x = inner.x + 1;
        for (pane, name) in [
            (Pane::Groups, GROUPS_TITLE),
            (Pane::Runs, "RUNS"),
            (Pane::Lower, lower_name),
        ] {
            let label = format!(" {name} ");
            let style = if pane == screen.focus {
                pane_title(true, theme).patch(theme.selection)
            } else {
                pane_title(false, theme)
            };
            let room = usize::from(inner.right().saturating_sub(x));
            x = buf.set_stringn(x, inner.y, &label, room, style).0 + 1;
        }
        if inner.height < 3 {
            return;
        }
        let rule = Rect {
            y: inner.y + 1,
            height: 1,
            ..inner
        };
        Block::new()
            .borders(Borders::TOP)
            .border_style(theme.faded)
            .render(rule, buf);
        let body = Rect {
            y: inner.y + 2,
            height: inner.height - 2,
            ..inner
        };
        match screen.focus {
            Pane::Groups => self.render_groups(body, buf),
            Pane::Runs => self.render_runs(body, buf),
            Pane::Lower => self.render_lower(body, buf),
        }
    }

    fn render_groups(&self, inner: Rect, buf: &mut Buffer) {
        let theme = self.theme;
        let focused = self.screen.focus == Pane::Groups;
        if inner.is_empty() {
            return;
        }
        buf.set_stringn(
            inner.x + 1,
            inner.y,
            GROUPS_TITLE,
            usize::from(inner.width.saturating_sub(1)),
            pane_title(focused, theme),
        );
        let summaries = self.screen.snapshot.group_summaries();
        let selected = self.screen.group_index();
        let rows = usize::from(inner.height.saturating_sub(1));
        let entries = std::iter::once(None).chain(summaries.iter().map(Some));
        for (index, (y, summary)) in (inner.y + 1..).zip(entries).enumerate().take(rows) {
            let row = Rect {
                y,
                height: 1,
                ..inner
            };
            let on = index == selected;
            if on {
                if focused {
                    buf.set_style(row, theme.selection);
                }
                buf.set_stringn(
                    row.x,
                    y,
                    SELECTED_MARK,
                    1,
                    theme.notice_frame.add_modifier(Modifier::BOLD),
                );
            }
            let (name, (state, state_style)) = match summary {
                None => (ALL_GROUPS.to_string(), all_state(&summaries, theme)),
                Some(summary) => (
                    format!(
                        "{} {}{PARALLEL_MARK}",
                        group_name(&summary.name, &self.screen.snapshot.runs),
                        summary.parallel
                    ),
                    group_state(summary, theme),
                ),
            };
            let state_width = u16::try_from(state.width()).unwrap_or(u16::MAX);
            let state_x = row.right().saturating_sub(state_width + 1);
            let name_x = row.x + 2;
            let name_room = usize::from(state_x.saturating_sub(name_x + 1));
            let name_style = if on {
                Style::new().add_modifier(Modifier::BOLD)
            } else {
                Style::new()
            };
            buf.set_stringn(
                name_x,
                y,
                fit_width(&name, name_room),
                name_room,
                name_style,
            );
            if state_x > name_x {
                buf.set_stringn(state_x, y, &state, state.width(), state_style);
            }
        }
    }

    fn render_runs(&self, area: Rect, buf: &mut Buffer) {
        let screen = self.screen;
        let theme = self.theme;
        let focused = screen.focus == Pane::Runs;
        let area = Rect {
            x: area.x + 1,
            width: area.width.saturating_sub(1),
            ..area
        };
        if area.height < 2 || area.width < 2 {
            return;
        }
        let (rows, hidden) = screen.rows();
        let width = usize::from(area.width);
        if screen.filtering || !screen.filter.is_empty() {
            self.render_filter(rows.len(), Rect { height: 1, ..area }, buf);
        } else {
            let header = match &screen.group {
                None => all_header(&screen.snapshot.runs),
                Some(name) => screen
                    .snapshot
                    .group_summaries()
                    .iter()
                    .find(|summary| &summary.name == name)
                    .map(|summary| group_header(summary, &screen.snapshot.runs))
                    .unwrap_or_else(|| strip_control(name)),
            };
            buf.set_stringn(
                area.x,
                area.y,
                fit_width(&header, width),
                width,
                theme.faded,
            );
        }

        let columns = columns(screen.group.is_none(), area.width);
        let mut x = area.x;
        for column in &columns {
            buf.set_stringn(
                x,
                area.y + 1,
                column.title,
                column.width,
                pane_title(focused, theme),
            );
            x = x.saturating_add(u16::try_from(column.width + 1).unwrap_or(u16::MAX));
        }

        let note = if rows.is_empty() {
            Some(match &screen.unreachable {
                Some(reason) => reason.clone(),
                None if screen.snapshot.runs.is_empty() => NO_RUNS.to_string(),
                None if !screen.filter.is_empty() => NO_MATCHES.to_string(),
                None => NO_GROUP_RUNS.to_string(),
            })
        } else {
            (hidden > 0).then(|| format!("+ {hidden} older finished runs"))
        };
        let table = Rect {
            y: area.y + 2,
            height: (area.height - 2).saturating_sub(u16::from(note.is_some())),
            ..area
        };
        let selected = screen
            .highlight
            .and_then(|id| rows.iter().position(|run| run.id == id));
        let top = window_start(selected.unwrap_or(0), usize::from(table.height));
        let row_rect = |y: u16| Rect {
            x: area.x - 1,
            y,
            width: area.width + 1,
            height: 1,
        };
        for (y, (index, run)) in (table.y..table.bottom()).zip(rows.iter().enumerate().skip(top)) {
            let on = selected == Some(index);
            if on {
                buf.set_style(
                    row_rect(y),
                    if focused {
                        theme.selection
                    } else {
                        theme.surface_base
                    },
                );
                buf.set_stringn(
                    area.x - 1,
                    y,
                    SELECTED_MARK,
                    1,
                    theme.notice_frame.add_modifier(Modifier::BOLD),
                );
            }
            self.render_row(run, &columns, on, Rect { y, ..table }, buf);
        }
        if let Some(note) = note {
            buf.set_stringn(
                area.x,
                table.bottom(),
                fit_width(&note, width),
                width,
                theme.faded,
            );
        }
    }

    fn render_row(
        &self,
        run: &RunRecord,
        columns: &[Column],
        selected: bool,
        row: Rect,
        buf: &mut Buffer,
    ) {
        let theme = self.theme;
        let mut x = row.x;
        for column in columns {
            if x >= row.right() {
                break;
            }
            let (text, style) = match column.cell {
                Cell::Id => (run.id.to_string(), Style::new()),
                Cell::Status => {
                    let (glyph, style) = status_look(run.status, theme);
                    (format!("{glyph} {}", status_text(run)), style)
                }
                Cell::Task => {
                    let style = if selected {
                        Style::new().add_modifier(Modifier::BOLD)
                    } else {
                        Style::new()
                    };
                    (task_text(run), style)
                }
                Cell::Group => (strip_control(&run.group), theme.faded),
                Cell::Agent => match &run.agent {
                    Some(agent) => (strip_control(agent), Style::new()),
                    None => (MISSING.to_string(), theme.faded),
                },
                Cell::Started => match run.started_at {
                    Some(started) => (started_text(started, &self.now), Style::new()),
                    None => (MISSING.to_string(), theme.faded),
                },
                Cell::Time => {
                    let text = elapsed_text(run, self.now.with_timezone(&Utc));
                    let style = if text == MISSING {
                        theme.faded
                    } else {
                        Style::new()
                    };
                    (text, style)
                }
            };
            let room = column.width.min(usize::from(row.right() - x));
            buf.set_stringn(x, row.y, fit_width(&text, room), room, style);
            x = x.saturating_add(u16::try_from(column.width + 1).unwrap_or(u16::MAX));
        }
    }

    /// The highlighted run's log or details under a rule naming the run.
    /// Each frame records the pane's size for the scroll keys.
    fn render_lower(&self, area: Rect, buf: &mut Buffer) {
        let screen = self.screen;
        let theme = self.theme;
        let Some(run) = screen
            .highlight
            .and_then(|id| screen.snapshot.runs.iter().find(|run| run.id == id))
        else {
            return;
        };
        if area.height < 2 || area.width < 4 {
            return;
        }
        let body = Rect {
            x: area.x + 1,
            y: area.y + 1,
            width: area.width - 2,
            height: area.height - 1,
        };
        let rows = usize::from(body.height);
        let lines = match screen.lower_mode() {
            LowerMode::Log => self
                .log_of(run.id)
                .iter()
                .map(|line| log_line(line))
                .collect(),
            LowerMode::Details => self.details_lines(run),
        };
        let total = lines.len();
        screen.extent.set(LowerExtent { total, rows });
        let bottom = total.saturating_sub(rows);
        let following = screen.lower_mode() == LowerMode::Log && screen.scroll.following;
        let top = if following {
            bottom
        } else {
            screen.scroll.top.min(bottom)
        };

        let (title, right, right_style) = match screen.lower_mode() {
            LowerMode::Details => (
                format!("run {}{SEPARATOR}details", run.id),
                "i log".to_string(),
                DIM,
            ),
            LowerMode::Log => {
                let mut title = format!("run {}{SEPARATOR}{}", run.id, task_text(run));
                if let Some(agent) = &run.agent {
                    title.push_str(SEPARATOR);
                    title.push_str(&strip_control(agent));
                }
                if following {
                    (title, "following".to_string(), theme.thread_completed)
                } else if total == 0 {
                    (title, "f follows".to_string(), DIM)
                } else {
                    let last = (top + rows).min(total);
                    let right = format!("lines {}-{last} of {total}{SEPARATOR}f follows", top + 1);
                    (title, right, DIM)
                }
            }
        };
        let right = format!(" {right} ");
        let room = usize::from(area.width).saturating_sub(right.width() + 4);
        Block::new()
            .borders(Borders::TOP)
            .border_style(theme.faded)
            .title(Line::styled(
                format!(" {} ", fit_width(&title, room)),
                pane_title(screen.focus == Pane::Lower || screen.full_log, theme),
            ))
            .title(Line::styled(right, right_style).right_aligned())
            .render(Rect { height: 1, ..area }, buf);

        if lines.is_empty() {
            buf.set_stringn(body.x, body.y, NO_LOG, usize::from(body.width), theme.faded);
        }
        for (y, line) in (body.y..body.bottom()).zip(lines.iter().skip(top)) {
            buf.set_line(body.x, y, line, body.width);
        }
    }

    /// The lines the feed last read from run `id`'s log, or none when it
    /// last read another run's.
    fn log_of(&self, id: RunId) -> &[String] {
        match &self.screen.log_tail {
            Some((shown, lines)) if *shown == id => lines,
            _ => &[],
        }
    }

    /// The fields `--run-show` prints for `run` except its prompt, one per
    /// line, and the last line of its log.
    fn details_lines(&self, run: &RunRecord) -> Vec<Line<'static>> {
        let theme = self.theme;
        let (glyph, status_style) = status_look(run.status, theme);
        let text = |value: Option<&str>| value.map_or_else(|| MISSING.to_string(), strip_control);
        let at = |time: Option<DateTime<Utc>>| {
            time.map_or_else(|| MISSING.to_string(), |time| started_text(time, &self.now))
        };
        let times = [
            ("created", at(Some(run.created_at))),
            ("started", at(run.started_at)),
            ("ended", at(run.ended_at)),
            ("time", elapsed_text(run, self.now.with_timezone(&Utc))),
        ]
        .map(|(key, value)| format!("{key} {value}"))
        .join(SEPARATOR);
        let after = if run.after.is_empty() {
            MISSING.to_string()
        } else {
            let ids: Vec<String> = run.after.iter().map(RunId::to_string).collect();
            ids.join(", ")
        };
        let agent = [
            text(run.agent.as_deref()),
            format!("group {}", strip_control(&run.group)),
            format!("model {}", text(run.model.as_deref())),
        ]
        .join(SEPARATOR);
        let mut fields = vec![
            (
                "status",
                format!("{glyph} {}", status_text(run)),
                status_style,
            ),
            ("task", task_text(run), Style::new()),
            ("agent", agent, Style::new()),
            (
                "cwd",
                strip_control(&run.cwd.display().to_string()),
                Style::new(),
            ),
            ("times", times, Style::new()),
            ("after", after, Style::new()),
            (
                "log",
                strip_control(&run.log_path.display().to_string()),
                Style::new(),
            ),
        ];
        if let Some(last) = self.log_of(run.id).last() {
            fields.push(("last line", sanitize(last, false), Style::new()));
        }
        fields
            .into_iter()
            .map(|(key, value, style)| {
                Line::from(vec![
                    Span::styled(format!("{key:<DETAILS_KEY_COLUMNS$} "), theme.faded),
                    Span::styled(value, style),
                ])
            })
            .collect()
    }

    /// `/ text`, with the cursor while typing, and how many of the group's
    /// rows match.
    fn render_filter(&self, matched: usize, row: Rect, buf: &mut Buffer) {
        let screen = self.screen;
        let theme = self.theme;
        let note = format!("{matched} of {}", screen.group_rows().0.len());
        let note_width = u16::try_from(note.width()).unwrap_or(u16::MAX);
        let mut spans = vec![
            Span::styled("/ ", theme.notice_frame.add_modifier(Modifier::BOLD)),
            Span::styled(
                strip_control(&screen.filter),
                Style::new().add_modifier(Modifier::BOLD),
            ),
        ];
        if screen.filtering {
            spans.push(Span::styled(
                " ",
                Style::new().add_modifier(Modifier::REVERSED),
            ));
        }
        buf.set_line(
            row.x,
            row.y,
            &Line::from(spans),
            row.width.saturating_sub(note_width + 2),
        );
        if row.width > note_width + 1 {
            buf.set_stringn(
                row.right() - note_width - 1,
                row.y,
                &note,
                note.width(),
                theme.faded,
            );
        }
    }

    fn render_dialog(&self, within: Rect, buf: &mut Buffer) {
        match &self.screen.dialog {
            Dialog::None => {}
            Dialog::Menu(menu) => self.render_menu(menu, within, buf),
            Dialog::Confirm { command, .. } => self.render_confirm(command, within, buf),
            Dialog::NewRun(new_run) => self.render_new_run(new_run, within, buf),
        }
    }

    /// The arguments after the fixed `.runs submit` label in a framed
    /// field, a line on what the box does, and the last error under them.
    fn render_new_run(&self, new_run: &NewRun, within: Rect, buf: &mut Buffer) {
        let theme = self.theme;
        let width = NEW_RUN_COLUMNS.min(within.width);
        let room = usize::from(width.saturating_sub(2));
        let field = room.saturating_sub(DIALOG_INDENT.len() * 2);
        let frame = theme.notice_frame;
        let label = format!("┌ {} ", submit_label());
        let note = format!(" {NEW_RUN_NOTE} ");
        let label_width = label.width();
        let mut top = vec![Span::raw(DIALOG_INDENT), Span::styled(label, frame)];
        match field.checked_sub(label_width + note.width() + 1) {
            Some(rule) => {
                top.push(Span::styled("─".repeat(rule), frame));
                top.push(Span::styled(note, theme.faded));
                top.push(Span::styled("┐", frame));
            }
            None => top.push(Span::styled(
                format!("{}┐", "─".repeat(field.saturating_sub(label_width + 1))),
                frame,
            )),
        }
        let mut lines = vec![Line::from(top)];
        let text_width = field.saturating_sub(4).max(1);
        for (row, caret) in field_rows(&new_run.text, new_run.cursor, text_width) {
            let mut spans = vec![Span::raw(DIALOG_INDENT), Span::styled("│ ", frame)];
            let used = row.width();
            match caret {
                Some(at) => {
                    let caret_end = at + row[at..].chars().next().map_or(0, char::len_utf8);
                    spans.push(Span::raw(row[..at].to_string()));
                    spans.push(Span::styled(
                        row[at..caret_end].to_string(),
                        Style::new().add_modifier(Modifier::REVERSED),
                    ));
                    spans.push(Span::raw(row[caret_end..].to_string()));
                }
                None => spans.push(Span::raw(row.clone())),
            }
            spans.push(Span::raw(" ".repeat(text_width.saturating_sub(used))));
            spans.push(Span::styled(" │", frame));
            lines.push(Line::from(spans));
        }
        lines.push(Line::from(vec![
            Span::raw(DIALOG_INDENT),
            Span::styled(format!("└{}┘", "─".repeat(field.saturating_sub(2))), frame),
        ]));
        lines.push(Line::default());
        let about = format!(
            "Same as typing {} ... in the composer. Long prompts: -f prompt.md.",
            submit_label()
        );
        let wrap_width = field.max(1);
        for piece in textwrap::wrap(&about, wrap_width) {
            lines.push(indented(piece.into_owned(), theme.faded, room));
        }
        if new_run.pending {
            lines.push(indented("Queueing...".to_string(), theme.faded, room));
        } else if let Some(error) = &new_run.error {
            for piece in textwrap::wrap(error, wrap_width) {
                lines.push(indented(piece.into_owned(), theme.thread_failed, room));
            }
        }
        let block = Block::bordered()
            .title(Span::styled(NEW_RUN_TITLE, theme.heading))
            .title_bottom(Line::styled(fitting_hint(width, NEW_RUN_HINTS), DIM));
        draw_dialog(within, width, block, &lines, theme, buf);
    }

    /// The rows of the menu, each with its key and `.runs` command, and
    /// under them the highlighted row's command in full.
    fn render_menu(&self, menu: &Menu, within: Rect, buf: &mut Buffer) {
        let theme = self.theme;
        let run = match &menu.target {
            Some(Target::Run(id)) => self.run(*id),
            _ => None,
        };
        let (title, right, width) = match &menu.target {
            Some(Target::Run(id)) => (
                format!("Run {id}"),
                run.map(|run| self.status_with_time(run)),
                MENU_COLUMNS,
            ),
            Some(Target::Group(name)) => (
                format!("Group {}", group_name(name, &self.screen.snapshot.runs)),
                self.summary(name)
                    .map(|summary| format!("parallel {}", summary.parallel)),
                GROUP_MENU_COLUMNS,
            ),
            None => ("All groups".to_string(), None, MENU_COLUMNS),
        };
        let width = width.min(within.width);
        let room = usize::from(width.saturating_sub(2));
        let mut lines = Vec::new();
        if let Some(run) = run {
            lines.push(indented(task_text(run), theme.faded, room));
            lines.push(Line::default());
        }
        for (index, command) in menu.commands.iter().enumerate() {
            lines.push(self.option_line(command, index == menu.selected, room));
        }
        lines.push(Line::styled("─".repeat(room), theme.faded));
        lines.push(command_row(&menu.chosen().line(), room, theme));
        let mut block = Block::bordered()
            .title(Span::styled(title, theme.heading))
            .title_bottom(Line::styled(fitting_hint(width, MENU_HINTS), DIM));
        if let Some(right) = right {
            block = block.title(Line::styled(format!(" {right} "), DIM).right_aligned());
        }
        draw_dialog(within, width, block, &lines, theme, buf);
    }

    /// One menu row: the mark when highlighted, the key, what it does and,
    /// right-aligned when there is room, its command. The row is padded to
    /// `width` so a highlight fills it.
    fn option_line(&self, command: &Command, selected: bool, width: usize) -> Line<'static> {
        let theme = self.theme;
        let danger = matches!(
            command,
            Command::Kill(_) | Command::Remove(_) | Command::GroupRemove(_)
        );
        let accent = if danger {
            theme.thread_failed
        } else {
            theme.notice_frame
        };
        let mut text_style = if danger {
            theme.thread_failed
        } else {
            Style::new()
        };
        if selected {
            text_style = text_style.add_modifier(Modifier::BOLD);
        }
        let mark = if selected { SELECTED_MARK } else { " " };
        let key = command.key().map(String::from).unwrap_or_default();
        let text = fit_width(
            &self.command_text(command),
            width.saturating_sub(OPTION_TEXT_COLUMN + 1),
        );
        let right = command.line();
        let used = OPTION_TEXT_COLUMN + text.width();
        let mut spans = vec![
            Span::styled(mark, theme.notice_frame.add_modifier(Modifier::BOLD)),
            Span::raw(" "),
            Span::styled(format!("{key:<1}"), accent.add_modifier(Modifier::BOLD)),
            Span::raw("  "),
            Span::styled(text, text_style),
        ];
        let gap = width.saturating_sub(used + right.width() + 1);
        if gap >= 2 {
            spans.push(Span::raw(" ".repeat(gap)));
            spans.push(Span::styled(right, theme.faded));
            spans.push(Span::raw(" "));
        } else {
            spans.push(Span::raw(" ".repeat(width.saturating_sub(used))));
        }
        let line = Line::from(spans);
        if selected {
            line.style(theme.selection)
        } else {
            line
        }
    }

    /// What a menu row says it does, for the target as it is now.
    fn command_text(&self, command: &Command) -> String {
        match command {
            Command::OpenLog(_) => "Open the full log".to_string(),
            Command::Details(_) => "Details".to_string(),
            Command::Start(Target::Run(id)) => {
                if self
                    .run(*id)
                    .is_some_and(|run| run.status == RunStatus::Paused)
                {
                    "Resume".to_string()
                } else {
                    "Start now".to_string()
                }
            }
            Command::Start(Target::Group(_)) => "Start the group".to_string(),
            Command::Pause(Target::Run(_)) => "Pause (freeze the process)".to_string(),
            Command::Pause(Target::Group(_)) => "Pause the group (no new runs start)".to_string(),
            Command::Kill(Target::Run(_)) => "Kill...".to_string(),
            Command::Kill(Target::Group(_)) => "Kill its running runs...".to_string(),
            Command::Rerun(_) => "Rerun (queue a copy)".to_string(),
            Command::Remove(_) => "Remove...".to_string(),
            Command::Stash(_) => "Stash (hold it back)".to_string(),
            Command::Enqueue(_) => "Enqueue (queue it again)".to_string(),
            Command::Clean(name) => {
                let finished = self.summary(name).map_or(0, |summary| summary.finished);
                format!("Clean {finished} finished runs...")
            }
            Command::GroupAdd => "New group...".to_string(),
            Command::GroupRemove(_) => "Remove group (only when empty)".to_string(),
            Command::Parallel { from, to, .. } => format!("Parallel {from} -> {to}"),
        }
    }

    /// Asks before a kill, a remove or a clean: what it acts on, what it
    /// does, and the command that does the same.
    fn render_confirm(&self, command: &Command, within: Rect, buf: &mut Buffer) {
        let theme = self.theme;
        let width = CONFIRM_COLUMNS.min(within.width);
        let room = usize::from(width.saturating_sub(2));
        let grace = JOB_KILL_GRACE.as_secs();
        let (title, hints, about) = match command {
            Command::Kill(Target::Run(id)) => (
                format!("Kill run {id}?"),
                KILL_HINTS,
                format!(
                    "Stops it now (SIGTERM, then SIGKILL after {grace} s). The log is kept; r reruns it later."
                ),
            ),
            Command::Kill(Target::Group(name)) => (
                format!(
                    "Kill the runs of group {}?",
                    group_name(name, &self.screen.snapshot.runs)
                ),
                KILL_HINTS,
                format!(
                    "Stops each of its running runs now (SIGTERM, then SIGKILL after {grace} s). The logs are kept."
                ),
            ),
            Command::Remove(id) => (
                format!("Remove run {id}?"),
                REMOVE_HINTS,
                "Deletes the run and its log.".to_string(),
            ),
            Command::Clean(name) => {
                let finished = self.summary(name).map_or(0, |summary| summary.finished);
                (
                    format!(
                        "Clean group {}?",
                        group_name(name, &self.screen.snapshot.runs)
                    ),
                    CLEAN_HINTS,
                    format!("Deletes its {finished} finished runs and their logs."),
                )
            }
            Command::GroupRemove(name) => (
                format!(
                    "Remove group {}?",
                    group_name(name, &self.screen.snapshot.runs)
                ),
                REMOVE_HINTS,
                "Deletes the group; only a group with no runs can go.".to_string(),
            ),
            _ => return,
        };
        let mut lines = match command {
            Command::Kill(Target::Run(id)) | Command::Remove(id) => self.run_lines(*id, room),
            Command::Kill(Target::Group(name))
            | Command::Clean(name)
            | Command::GroupRemove(name) => self
                .summary(name)
                .map(|summary| {
                    vec![indented(
                        group_header(&summary, &self.screen.snapshot.runs),
                        theme.faded,
                        room,
                    )]
                })
                .unwrap_or_default(),
            _ => Vec::new(),
        };
        lines.push(Line::default());
        let wrap_width = room.saturating_sub(DIALOG_INDENT.len() * 2).max(1);
        for piece in textwrap::wrap(&about, wrap_width) {
            lines.push(indented(piece.into_owned(), Style::new(), room));
        }
        lines.push(Line::default());
        lines.push(command_row(&command.line(), room, theme));
        let block = Block::bordered()
            .border_style(theme.thread_failed)
            .title(Span::styled(
                title,
                theme.thread_failed.add_modifier(Modifier::BOLD),
            ))
            .title_bottom(Line::styled(fitting_hint(width, hints), DIM));
        draw_dialog(within, width, block, &lines, theme, buf);
    }

    /// The run a confirm acts on: its task, its status and how long it has
    /// gone, and its group and agent.
    fn run_lines(&self, id: RunId, room: usize) -> Vec<Line<'static>> {
        let theme = self.theme;
        let Some(run) = self.run(id) else {
            return Vec::new();
        };
        let mut group = strip_control(&run.group);
        if let Some(agent) = &run.agent {
            group.push_str(SEPARATOR);
            group.push_str(&strip_control(agent));
        }
        vec![
            indented(
                task_text(run),
                Style::new().add_modifier(Modifier::BOLD),
                room,
            ),
            key_value(
                "status",
                self.status_with_time(run),
                status_look(run.status, theme).1,
                room,
                theme,
            ),
            key_value("group", group, Style::new(), room, theme),
        ]
    }

    /// `running 4m12s`, or the status alone before the run starts.
    fn status_with_time(&self, run: &RunRecord) -> String {
        match run.started_at {
            Some(_) => format!(
                "{} {}",
                status_text(run),
                elapsed_text(run, self.now.with_timezone(&Utc))
            ),
            None => status_text(run),
        }
    }

    fn run(&self, id: RunId) -> Option<&RunRecord> {
        self.screen.snapshot.runs.iter().find(|run| run.id == id)
    }

    fn summary(&self, name: &str) -> Option<GroupSummary> {
        self.screen
            .snapshot
            .group_summaries()
            .into_iter()
            .find(|summary| summary.name == name)
    }
}

const KILL_HINTS: &[&str] = &[
    "y kill  n/Esc cancel  c to composer",
    "y kill  n/Esc cancel",
];
const REMOVE_HINTS: &[&str] = &[
    "y remove  n/Esc cancel  c to composer",
    "y remove  n/Esc cancel",
];
const CLEAN_HINTS: &[&str] = &[
    "y clean  n/Esc cancel  c to composer",
    "y clean  n/Esc cancel",
];

/// Draws `lines` in `block`, `width` columns wide and as tall as the lines,
/// centred in `within` over whatever is there.
fn draw_dialog(
    within: Rect,
    width: u16,
    block: Block,
    lines: &[Line],
    theme: &Theme,
    buf: &mut Buffer,
) {
    let height = u16::try_from(lines.len() + 2)
        .unwrap_or(u16::MAX)
        .min(within.height);
    let width = width.min(within.width);
    if width < 3 || height < 3 {
        return;
    }
    let area = Rect {
        x: within.x + (within.width - width) / 2,
        y: within.y + (within.height - height) / 2,
        width,
        height,
    };
    let inner = block.inner(area);
    Clear.render(area, buf);
    buf.set_style(area, theme.surface_raised);
    block.render(area, buf);
    for (y, line) in (inner.y..inner.bottom()).zip(lines) {
        buf.set_line(inner.x, y, line, inner.width);
    }
}

fn indented(text: String, style: Style, room: usize) -> Line<'static> {
    let width = room.saturating_sub(DIALOG_INDENT.len());
    Line::from(vec![
        Span::raw(DIALOG_INDENT),
        Span::styled(fit_width(&text, width), style),
    ])
}

/// `text` cut into rows `width` columns wide, each with the byte offset of
/// the cursor's cell when it holds it, as the `NEW_RUN_ROWS` rows that end
/// with the cursor's row or start the text. A cursor at the end sits on a
/// space after the text.
fn field_rows(text: &str, cursor: usize, width: usize) -> Vec<(String, Option<usize>)> {
    let mut rows: Vec<(String, Option<usize>)> = vec![(String::new(), None)];
    let mut used = 0;
    let mut cursor_row = 0;
    for (at, c) in text.char_indices().chain([(text.len(), ' ')]) {
        let cells = c.width().unwrap_or(0);
        if used > 0 && used + cells > width {
            rows.push((String::new(), None));
            used = 0;
        }
        let index = rows.len() - 1;
        let row = &mut rows[index];
        if at == cursor {
            row.1 = Some(row.0.len());
            cursor_row = index;
        }
        row.0.push(c);
        used += cells;
    }
    let first = (cursor_row + 1).saturating_sub(NEW_RUN_ROWS);
    let mut shown: Vec<_> = rows.into_iter().skip(first).take(NEW_RUN_ROWS).collect();
    shown.resize(NEW_RUN_ROWS, (String::new(), None));
    shown
}

fn key_value(key: &str, value: String, style: Style, room: usize, theme: &Theme) -> Line<'static> {
    let width = room.saturating_sub(DIALOG_INDENT.len() + DETAILS_KEY_COLUMNS + 1);
    Line::from(vec![
        Span::raw(DIALOG_INDENT),
        Span::styled(format!("{key:<DETAILS_KEY_COLUMNS$} "), theme.faded),
        Span::styled(fit_width(&value, width), style),
    ])
}

/// `Command: .runs kill 51`, the last line of a menu or a confirm.
fn command_row(line: &str, room: usize, theme: &Theme) -> Line<'static> {
    const LABEL: &str = "Command: ";
    let width = room.saturating_sub(DIALOG_INDENT.len() + LABEL.len());
    Line::from(vec![
        Span::raw(DIALOG_INDENT),
        Span::styled(LABEL, theme.faded),
        Span::raw(fit_width(line, width)),
    ])
}

/// One log line, already through `sanitize`, with its SGR colours as
/// styles. Each line is parsed alone, so a colour left on at its end stops
/// there. Concealed text is shown, and a reset background shows the pane's.
fn log_line(text: &str) -> Line<'static> {
    let clean = |style: Style| {
        let mut style = style.remove_modifier(Modifier::HIDDEN);
        if style.bg == Some(Color::Reset) {
            style.bg = None;
        }
        style
    };
    match text.into_text() {
        Ok(parsed) => {
            let mut line = parsed.lines.into_iter().next().unwrap_or_default();
            line.style = clean(line.style);
            for span in &mut line.spans {
                span.style = clean(span.style);
            }
            line
        }
        Err(_) => Line::raw(sanitize(text, false)),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cell {
    Id,
    Status,
    Task,
    Group,
    Agent,
    Started,
    Time,
}

struct Column {
    title: &'static str,
    cell: Cell,
    width: usize,
}

/// The table's columns for a runs pane `width` columns wide: the task takes
/// what the others leave, and the group column shows only when every
/// group's runs are listed.
fn columns(all_groups: bool, width: u16) -> Vec<Column> {
    let full = width >= FULL_TABLE_MIN_COLUMNS;
    let fixed: Vec<(&'static str, Cell, usize)> = [
        Some(("ID", Cell::Id, 4)),
        Some(("STATUS", Cell::Status, 13)),
        Some(("TASK", Cell::Task, 0)),
        all_groups.then_some(("GROUP", Cell::Group, 9)),
        full.then_some(("AGENT", Cell::Agent, 12)),
        full.then_some(("STARTED", Cell::Started, 12)),
        Some(("TIME", Cell::Time, 8)),
    ]
    .into_iter()
    .flatten()
    .collect();
    let taken: usize = fixed.iter().map(|(_, _, width)| width + 1).sum();
    let task = usize::from(width)
        .saturating_sub(taken)
        .max(TASK_MIN_COLUMNS);
    fixed
        .into_iter()
        .map(|(title, cell, width)| Column {
            title,
            cell,
            width: if cell == Cell::Task { task } else { width },
        })
        .collect()
}

fn pane_title(focused: bool, theme: &Theme) -> Style {
    let style = if focused { theme.heading } else { theme.faded };
    style.add_modifier(Modifier::BOLD)
}

/// How many runs are running, paused, not started and finished.
struct StageCounts {
    running: usize,
    paused: usize,
    waiting: usize,
    finished: usize,
}

impl StageCounts {
    fn of(runs: &[RunRecord]) -> Self {
        let mut counts = Self {
            running: 0,
            paused: 0,
            waiting: 0,
            finished: 0,
        };
        for run in runs {
            if run.status.is_finished() {
                counts.finished += 1;
            } else if run.status == RunStatus::Paused {
                counts.paused += 1;
            } else if run.status == RunStatus::Running {
                counts.running += 1;
            } else {
                counts.waiting += 1;
            }
        }
        counts
    }

    fn active_parts(&self) -> Vec<String> {
        [
            (self.running, "running"),
            (self.paused, "paused"),
            (self.waiting, "waiting"),
        ]
        .into_iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, word)| format!("{count} {word}"))
        .collect()
    }
}

/// The non-zero running, paused and waiting counts joined by `SEPARATOR`,
/// for the title; None when nothing is active.
fn counts_text(runs: &[RunRecord]) -> Option<String> {
    let parts = StageCounts::of(runs).active_parts();
    (!parts.is_empty()).then(|| parts.join(SEPARATOR))
}

fn all_header(runs: &[RunRecord]) -> String {
    let counts = StageCounts::of(runs);
    let mut parts = vec!["all groups".to_string()];
    parts.extend(counts.active_parts());
    if counts.finished > 0 {
        parts.push(format!("{} finished", counts.finished));
    }
    parts.join(SEPARATOR)
}

/// The name, `parallel N`, the state and the running, queued and finished
/// counts joined by `SEPARATOR`, or `idle` in place of the state and counts
/// when the group has no runs.
fn group_header(summary: &GroupSummary, runs: &[RunRecord]) -> String {
    let mut parts = vec![
        group_name(&summary.name, runs),
        format!("parallel {}", summary.parallel),
    ];
    if summary.running + summary.queued + summary.finished == 0 {
        parts.push("idle".to_string());
    } else {
        parts.push(summary.status.as_str().to_string());
        parts.push(format!(
            "{} running, {} queued, {} finished",
            summary.running, summary.queued, summary.finished
        ));
    }
    parts.join(SEPARATOR)
}

/// The group's name, then its requester in parentheses when worker runs fill it.
fn group_name(name: &str, runs: &[RunRecord]) -> String {
    let stripped = strip_control(name);
    match group_requester(runs, name) {
        Some(requester) => format!("{stripped} ({requester})"),
        None => stripped,
    }
}

/// The `all` row's state: how many runs every group has going.
fn all_state(summaries: &[GroupSummary], theme: &Theme) -> (String, Style) {
    let running: usize = summaries.iter().map(|summary| summary.running).sum();
    if running == 0 {
        return ("idle".to_string(), theme.faded);
    }
    let (glyph, style) = status_look(RunStatus::Running, theme);
    (format!("{running} {glyph}"), style)
}

/// A group row's state: paused, its running runs against its limit, its
/// queue, or idle.
fn group_state(summary: &GroupSummary, theme: &Theme) -> (String, Style) {
    if summary.status == GroupStatus::Paused {
        let (glyph, style) = status_look(RunStatus::Paused, theme);
        return (format!("{glyph} paused"), style);
    }
    if summary.running > 0 {
        let (glyph, style) = status_look(RunStatus::Running, theme);
        return (
            format!("{}/{} {glyph}", summary.running, summary.parallel),
            style,
        );
    }
    if summary.queued > 0 {
        return (format!("{} queued", summary.queued), theme.faded);
    }
    ("idle".to_string(), theme.faded)
}
