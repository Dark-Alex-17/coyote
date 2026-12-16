//! How the runs screen is drawn: a box over the transcript like the
//! notifications list, with the groups on the left and the selected group's
//! runs on the right.

use super::{Pane, RunsScreen};
use crate::runs::format::{
    MISSING, SEPARATOR, elapsed_text, fit_width, started_text, status_text, strip_control,
    task_text,
};
use crate::runs::model::{GroupStatus, GroupSummary, RunRecord, RunStatus};
use crate::tui::help::{MARGIN, fitting_hint};
use crate::tui::theme::{DIM, Theme};
use crate::tui::thread_tree::window_start;
use chrono::{DateTime, Local, Utc};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Widget};
use unicode_width::UnicodeWidthStr;

const TITLE: &str = "Runs";
const SELECTED_MARK: &str = "▸";
const PARALLEL_MARK: &str = "∥";
const GROUPS_TITLE: &str = "GROUPS";
const ALL_GROUPS: &str = "all";
/// The groups pane's width, its right border included.
const GROUPS_COLUMNS: u16 = 25;
/// Under this width the runs table drops its agent and start columns.
const FULL_TABLE_MIN_COLUMNS: u16 = 90;
const TASK_MIN_COLUMNS: usize = 12;
const NO_RUNS: &str = "No runs yet. Start one with: coyote --run -a <agent> \"<prompt>\"";
const NO_GROUP_RUNS: &str = "No runs in this group";

const HINTS: &[&str] = &["j/k move  Tab pane  q/Esc close", "j/k  Tab  Esc"];
/// Only closing does anything before the first run.
const EMPTY_HINTS: &[&str] = &["q/Esc close", "Esc close"];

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
        let area = area.intersection(*buf.area()).inner(MARGIN);
        if area.is_empty() {
            return;
        }
        let screen = self.screen;
        let theme = self.theme;
        let hints = if screen.snapshot.runs.is_empty() {
            EMPTY_HINTS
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
        let groups_width = GROUPS_COLUMNS.min(inner.width / 2);
        let groups = Rect {
            width: groups_width,
            ..inner
        };
        let runs = Rect {
            x: inner.x + groups_width,
            width: inner.width - groups_width,
            ..inner
        };
        self.render_groups(groups, buf);
        self.render_runs(runs, buf);
    }
}

impl RunsView<'_> {
    fn render_groups(&self, area: Rect, buf: &mut Buffer) {
        let theme = self.theme;
        let focused = self.screen.focus == Pane::Groups;
        let block = Block::new()
            .borders(Borders::RIGHT)
            .border_style(theme.faded);
        let inner = block.inner(area);
        block.render(area, buf);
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
                        strip_control(&summary.name),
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
        let summaries = screen.snapshot.group_summaries();
        let header = match &screen.group {
            None => all_header(&screen.snapshot.runs),
            Some(name) => summaries
                .iter()
                .find(|summary| &summary.name == name)
                .map(group_header)
                .unwrap_or_else(|| strip_control(name)),
        };
        let width = usize::from(area.width);
        buf.set_stringn(
            area.x,
            area.y,
            fit_width(&header, width),
            width,
            theme.faded,
        );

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

        let (rows, hidden) = screen.rows();
        let note = if rows.is_empty() {
            Some(match &screen.unreachable {
                Some(reason) => reason.clone(),
                None if screen.snapshot.runs.is_empty() => NO_RUNS.to_string(),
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

/// `3 running . 1 paused . 3 waiting` for the title, leaving out what is
/// zero; None when nothing is active.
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

/// `reviews . parallel 3 . running . 2 running, 1 queued, 136 finished`, or
/// `idle` in place of the state and counts when the group has no runs.
fn group_header(summary: &GroupSummary) -> String {
    let mut parts = vec![
        strip_control(&summary.name),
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
