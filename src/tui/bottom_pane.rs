//! What the bottom pane shows besides the composer. The composer is always
//! there; a view is a band of rows that sits on top of it: the command
//! palette, the history search, the rewind picker. The prompt modal is not
//! a view: a question outranks all of them and closes whatever is open.

use super::UI_PALETTE_COMMANDS;
use super::cells::{Cell, RewindBarrier};
use super::history::ComposerHistory;
use super::theme::{DIM, PLAIN_ROWS, RowStyles, Theme};
use crate::config::{CommandPrefix, RequestContext, StateFlags};
use crate::repl::{command_candidates, macro_candidates, split_line};
use crate::utils::fuzzy_filter;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use unicode_width::UnicodeWidthStr;

/// Rows a band takes from the transcript at most, its header included.
pub(super) const BAND_MAX_ROWS: u16 = 8;
const NO_MATCHES: &str = "(no matches)";
const SEARCH_LABEL: &str = "history: ";
const REWIND_HEADER: &str = "Rewind to (Enter = choose  Esc = close)";

pub(super) enum View {
    Composer,
    Palette(PaletteState),
    HistorySearch(SearchState),
    Rewind(RewindState),
}

impl View {
    /// The rows the view asks the transcript for; the frame may give
    /// fewer.
    pub(super) fn band_rows(&self) -> u16 {
        match self {
            View::Composer => 0,
            View::Palette(palette) => palette.band_rows(),
            View::HistorySearch(search) => search.band_rows(),
            View::Rewind(rewind) => rewind.band_rows(),
        }
    }
}

/// Clamps a list's highlight moved by `delta` rows to its rows.
pub(super) fn step_highlight(highlight: usize, delta: i32, len: usize) -> usize {
    let last = len.saturating_sub(1);
    let moved = highlight as i64 + i64::from(delta);
    usize::try_from(moved.max(0)).unwrap_or(last).min(last)
}

/// A multi-line entry shows its first line, scrubbed of escape
/// sequences, and how much follows.
pub(super) fn first_line(text: &str) -> (String, String) {
    let mut lines = text.lines();
    let first = super::render::plain_text(lines.next().unwrap_or_default());
    let rest = lines.count();
    let tail = match rest {
        0 => String::new(),
        1 => "+1 line".to_string(),
        n => format!("+{n} lines"),
    };
    (first, tail)
}

pub(super) fn rows_within_cap(len: usize) -> u16 {
    u16::try_from(len)
        .unwrap_or(BAND_MAX_ROWS)
        .min(BAND_MAX_ROWS)
}

/// What the palette needs from the context to list commands while the
/// context is away on a turn: the completer reads these live, the
/// palette reads the copy taken when the context was last in hand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PaletteSnapshot {
    pub(super) state: StateFlags,
    pub(super) model_has_reasoning: bool,
}

impl PaletteSnapshot {
    pub(super) const EMPTY: Self = Self {
        state: StateFlags::empty(),
        model_has_reasoning: false,
    };

    pub(super) fn from_ctx(ctx: &RequestContext) -> Self {
        Self {
            state: ctx.state(),
            model_has_reasoning: !ctx.current_model().reasoning_levels().is_empty(),
        }
    }
}

/// The `.mesh` argument lists as they stood when the context was last in
/// hand, so the palette can offer them while it is away on a turn.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct MeshArgumentCache(HashMap<Vec<String>, Vec<(String, Option<String>)>>);

impl MeshArgumentCache {
    pub(super) fn from_ctx(ctx: &RequestContext) -> Self {
        Self(ctx.mesh_completion_table())
    }

    /// The rows `repl_complete` gives `.mesh` for `args`, the last of
    /// them the token being typed; nothing for a list the table does not
    /// hold.
    fn rows(&self, args: &[&str]) -> Vec<(String, Option<String>, Option<&'static str>)> {
        let Some((typed, before)) = args.split_last() else {
            return Vec::new();
        };
        let key: Vec<String> = before.iter().map(|word| word.to_string()).collect();
        let values = self
            .0
            .get(&key)
            .into_iter()
            .flatten()
            .map(|(value, description)| (value.clone(), description.clone(), None))
            .collect();
        fuzzy_filter(values, |v| v.0.as_str(), typed)
    }
}

/// Where the palette's argument rows come from: the context itself, or
/// the `.mesh` lists cached from it while it is away.
pub(super) enum ArgumentSource<'a> {
    Live(&'a RequestContext),
    Cached(&'a MeshArgumentCache),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PaletteRow {
    /// The text that replaces the typed token when the row is accepted.
    pub(super) value: String,
    /// What the value names (`agent`, `session`, ...), when known.
    pub(super) kind: Option<&'static str>,
    pub(super) description: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PaletteState {
    pub(super) rows: Vec<PaletteRow>,
    pub(super) highlight: Option<usize>,
    /// The bytes of the composer's line an accepted row replaces: the
    /// whole command for a command row, the last word for an argument.
    pub(super) token_range: Range<usize>,
}

impl PaletteState {
    /// `build_from` with the context's argument rows, or with none
    /// without it.
    #[cfg(test)]
    pub(super) fn build(
        line: &str,
        prefix: CommandPrefix,
        snapshot: PaletteSnapshot,
        macros: &[(String, String)],
        ctx: Option<&RequestContext>,
    ) -> Option<Self> {
        let empty = MeshArgumentCache::default();
        let arguments = ctx.map_or(ArgumentSource::Cached(&empty), ArgumentSource::Live);
        Self::build_from(line, prefix, snapshot, macros, arguments)
    }

    /// The rows for a composer line, or None when the line is not a
    /// command under `prefix` or nothing matches it. Argument rows come
    /// from the context, so a line typed mid-turn gets command and macro
    /// rows, plus the `.mesh` arguments cached from the context.
    /// `.prompt` arguments are never offered: listing them blocks on an
    /// MCP round trip. A leading `:::` token opens a fence and is skipped,
    /// as the completer skips it. Once the first token is a command on its
    /// own and a space follows it, the palette is at the argument
    /// position: the command rows are not offered again, and the group's
    /// sub-verbs (`.info tools` after `.info `) come as argument rows.
    pub(super) fn build_from(
        line: &str,
        prefix: CommandPrefix,
        snapshot: PaletteSnapshot,
        macros: &[(String, String)],
        arguments: ArgumentSource<'_>,
    ) -> Option<Self> {
        let mut parts = split_line(line);
        if parts.first().is_some_and(|(token, _)| *token == ":::") {
            parts.remove(0);
        }
        let (typed_cmd, cmd_start) = *parts.first()?;
        let cmd = prefix.normalize(typed_cmd)?;
        let cmd = cmd.as_ref();
        let sigil = typed_cmd.chars().next()?;
        if cmd == ".prompt" && parts.len() > 1 {
            return None;
        }
        let with_sigil = |name: &str| format!("{sigil}{}", &name[1..]);
        let candidates =
            |filter: &str| command_candidates(snapshot.state, snapshot.model_has_reasoning, filter);
        let at_arguments =
            parts.len() > 1 && candidates(cmd).iter().any(|command| command.name() == cmd);

        let mut rows = Vec::new();
        let mut token_range = if at_arguments {
            parts[parts.len() - 1].1..line.len()
        } else {
            cmd_start..line.len()
        };
        if parts.len() > 1 {
            let args: Vec<&str> = parts.iter().skip(1).map(|(v, _)| *v).collect();
            let completions = match arguments {
                ArgumentSource::Live(ctx) => ctx.repl_complete(cmd, &args, &line[parts[1].1..]),
                ArgumentSource::Cached(cache) if cmd == ".mesh" => cache.rows(&args),
                ArgumentSource::Cached(_) => Vec::new(),
            };
            rows.extend(
                completions
                    .into_iter()
                    .map(|(value, description, kind)| PaletteRow {
                        value,
                        kind,
                        description: description.unwrap_or_default(),
                    }),
            );
            if !rows.is_empty() {
                token_range = parts[parts.len() - 1].1..line.len();
            }
        }

        let command_filter = std::iter::once(cmd)
            .chain(parts.iter().skip(1).take(1).map(|(v, _)| *v))
            .collect::<Vec<&str>>()
            .join(" ");
        if rows.is_empty() && at_arguments && parts.len() == 2 {
            let group = format!("{cmd} ");
            rows.extend(
                candidates(&command_filter)
                    .into_iter()
                    .filter_map(|command| {
                        let verb = command.name().strip_prefix(group.as_str())?;
                        Some(PaletteRow {
                            value: format!("{verb} "),
                            kind: None,
                            description: command.description().to_string(),
                        })
                    }),
            );
        } else if rows.is_empty() && !at_arguments {
            rows.extend(
                candidates(&command_filter)
                    .into_iter()
                    .map(|command| PaletteRow {
                        value: format!("{} ", with_sigil(command.name())),
                        kind: None,
                        description: command.description().to_string(),
                    }),
            );
            let ui_commands = macro_candidates(
                UI_PALETTE_COMMANDS
                    .iter()
                    .filter(|(name, _)| !macros.iter().any(|(macro_name, _)| macro_name == name))
                    .map(|(name, description)| (name.to_string(), *description))
                    .collect(),
                &command_filter,
            );
            rows.extend(
                ui_commands
                    .into_iter()
                    .map(|(name, description)| PaletteRow {
                        value: format!("{} ", with_sigil(&name)),
                        kind: None,
                        description: description.to_string(),
                    }),
            );
            rows.sort_by(|a, b| a.value.cmp(&b.value));
            let macros = macro_candidates(
                macros
                    .iter()
                    .map(|(name, description)| (name.clone(), description.as_str()))
                    .collect(),
                &command_filter,
            );
            rows.extend(macros.into_iter().map(|(name, description)| PaletteRow {
                value: format!("{} ", with_sigil(&name)),
                kind: None,
                description: description.to_string(),
            }));
        }

        let mut seen = HashSet::new();
        rows.retain(|row| seen.insert(row.value.clone()));
        (!rows.is_empty()).then_some(Self {
            rows,
            highlight: None,
            token_range,
        })
    }

    /// Moves the highlight by `delta` rows. From no highlight a step down
    /// lands on the first row; a step up from the first row clears it,
    /// so Enter submits again.
    pub(super) fn move_highlight(&mut self, delta: i32) {
        let last = self.rows.len().saturating_sub(1);
        self.highlight = match self.highlight {
            None if delta > 0 => Some(0),
            None => None,
            Some(index) => {
                let moved = index as i64 + i64::from(delta);
                if moved < 0 {
                    None
                } else {
                    Some(usize::try_from(moved).unwrap_or(last).min(last))
                }
            }
        };
    }

    pub(super) fn highlighted(&self) -> Option<&PaletteRow> {
        self.highlight.and_then(|index| self.rows.get(index))
    }

    /// `line` with the highlighted row in the typed token's place; None
    /// without a highlight, or when `line` is no longer the one the
    /// range was measured on.
    pub(super) fn accept(&self, line: &str) -> Option<String> {
        let row = self.highlighted()?;
        let Range { start, end } = self.token_range;
        if start > end {
            return None;
        }
        let mut text = String::with_capacity(line.len() + row.value.len());
        text.push_str(line.get(..start)?);
        text.push_str(&row.value);
        text.push_str(line.get(end..)?);
        Some(text)
    }

    /// Rows the band asks for: one per row up to the cap, the last of
    /// them given over to the count of what is hidden.
    pub(super) fn band_rows(&self) -> u16 {
        rows_within_cap(self.rows.len())
    }
}

/// The Ctrl+R band: a filter line over the history entries containing
/// it, newest first. The highlight starts on the newest match, so Enter
/// straight after Ctrl+R recalls the last line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SearchState {
    pub(super) filter: String,
    pub(super) matches: Vec<String>,
    pub(super) highlight: usize,
}

impl SearchState {
    pub(super) fn new(history: &ComposerHistory) -> Self {
        let mut search = Self {
            filter: String::new(),
            matches: Vec::new(),
            highlight: 0,
        };
        search.refilter(history);
        search
    }

    pub(super) fn push_char(&mut self, c: char, history: &ComposerHistory) {
        self.filter.push(c);
        self.refilter(history);
    }

    pub(super) fn pop_char(&mut self, history: &ComposerHistory) {
        self.filter.pop();
        self.refilter(history);
    }

    fn refilter(&mut self, history: &ComposerHistory) {
        self.matches = history
            .search(&self.filter)
            .into_iter()
            .map(str::to_string)
            .collect();
        self.highlight = 0;
    }

    pub(super) fn move_highlight(&mut self, delta: i32) {
        self.highlight = step_highlight(self.highlight, delta, self.matches.len());
    }

    pub(super) fn highlighted(&self) -> Option<&str> {
        self.matches.get(self.highlight).map(String::as_str)
    }

    /// The filter line plus the matches, or the one row saying there
    /// are none.
    pub(super) fn band_rows(&self) -> u16 {
        1 + rows_within_cap(self.matches.len().max(1)).min(BAND_MAX_ROWS - 1)
    }
}

/// One exchange the rewind picker can go back to: the cell that opened
/// it and the first line of the prompt that did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RewindRow {
    pub(super) opener: usize,
    pub(super) title: String,
}

/// What the picker chose: its rows down to the highlighted one, newest
/// first, one per exchange to take back. The last row's opener is where
/// the transcript goes back to and its title what the composer gets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RewindTarget {
    pub(super) rows: Vec<RewindRow>,
}

/// The Esc-Esc band: this run's exchanges, newest first; choosing the
/// k-th row takes the k newest back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RewindState {
    pub(super) rows: Vec<RewindRow>,
    pub(super) highlight: usize,
}

impl RewindState {
    /// None when no cell opened an exchange, so there is nothing to go
    /// back to. The rows stop at the newest command cell committed as a
    /// barrier (a macro turn, a session swap): nothing at or below it can
    /// be offered as a countable step back. The barrier that cut the list
    /// short comes back with the rows.
    pub(super) fn from_cells(
        cells: &[Cell],
        prefix: CommandPrefix,
    ) -> (Option<Self>, Option<RewindBarrier>) {
        let mut barrier = None;
        let rows: Vec<RewindRow> = cells
            .iter()
            .enumerate()
            .rev()
            .take_while(|(_, cell)| {
                if let Cell::Command {
                    rewind_barrier: Some(found),
                    ..
                } = cell
                {
                    barrier = Some(*found);
                }
                barrier.is_none()
            })
            .filter(|(_, cell)| super::opens_exchange(cell, prefix))
            .map(|(opener, cell)| {
                let text = match cell {
                    Cell::User { text, .. } => text.as_str(),
                    Cell::Steer { header, .. } => header.as_str(),
                    Cell::Command { name, .. } => name.as_str(),
                    _ => "",
                };
                RewindRow {
                    opener,
                    title: text.to_string(),
                }
            })
            .collect();
        (
            (!rows.is_empty()).then_some(Self { rows, highlight: 0 }),
            barrier,
        )
    }

    pub(super) fn move_highlight(&mut self, delta: i32) {
        self.highlight = step_highlight(self.highlight, delta, self.rows.len());
    }

    /// The highlighted row and every newer one; None with no rows.
    pub(super) fn chosen(&self) -> Option<RewindTarget> {
        self.rows.get(..=self.highlight).map(|rows| RewindTarget {
            rows: rows.to_vec(),
        })
    }

    pub(super) fn band_rows(&self) -> u16 {
        1 + rows_within_cap(self.rows.len()).min(BAND_MAX_ROWS - 1)
    }
}

/// Draws a list's rows: the first column padded to its widest entry,
/// the second dim after it, the highlighted row reversed.
pub(super) fn render_rows(
    rows: &[(&str, &str)],
    highlight: Option<usize>,
    area: Rect,
    buf: &mut Buffer,
) {
    let rows: Vec<(&str, &str, &str)> = rows
        .iter()
        .map(|&(name, description)| (name, "", description))
        .collect();
    render_columns(&rows, &PLAIN_ROWS, highlight, area, buf);
}

/// Draws rows of name, kind and description, each column padded to its
/// widest entry; the kind column is left out when no row has one.
/// Given fewer rows than the list has, the band keeps the highlight in
/// view and ends with how many rows are hidden above and below it.
fn render_columns(
    rows: &[(&str, &str, &str)],
    styles: &RowStyles,
    highlight: Option<usize>,
    area: Rect,
    buf: &mut Buffer,
) {
    let area = area.intersection(*buf.area());
    if area.is_empty() {
        return;
    }
    let height = usize::from(area.height);
    let clipped = rows.len() > height;
    let shown = if clipped { height - 1 } else { rows.len() };
    let start = highlight.map_or(0, |index| index.saturating_sub(shown.saturating_sub(1)));
    let visible = &rows[start..(start + shown).min(rows.len())];
    let name_width = visible
        .iter()
        .map(|(name, _, _)| name.width())
        .max()
        .unwrap_or(0);
    // Over every row, not the window, so scrolling does not move the
    // kind column in or out.
    let kind_width = rows
        .iter()
        .map(|(_, kind, _)| kind.width())
        .max()
        .unwrap_or(0);
    for (offset, (name, kind, description)) in visible.iter().enumerate() {
        let y = area.y + u16::try_from(offset).unwrap_or(u16::MAX);
        let line_area = Rect::new(area.x, y, area.width, 1);
        // `{:<n$}` pads by characters; a wide glyph takes two columns.
        let pad = name_width.saturating_sub(name.width());
        let mut spans = vec![
            Span::styled(format!("{name}{:pad$}", ""), styles.name),
            Span::raw("  "),
        ];
        if kind_width > 0 {
            let pad = kind_width.saturating_sub(kind.width());
            spans.push(Span::styled(format!("{kind}{:pad$}", ""), styles.kind));
            spans.push(Span::raw("  "));
        }
        spans.push(Span::styled(*description, styles.description));
        Paragraph::new(Line::from(spans)).render(line_area, buf);
        if highlight == Some(start + offset) {
            buf.set_style(line_area, styles.highlight);
        }
    }
    if clipped {
        let above = start;
        let below = rows.len() - (start + visible.len());
        let y = area.y + u16::try_from(shown).unwrap_or(u16::MAX);
        if let Some(label) = hidden_label(above, below) {
            Paragraph::new(Line::from(Span::styled(label, DIM)))
                .render(Rect::new(area.x, y, area.width, 1), buf);
        }
    }
}

/// The last row of a clipped band: `(+3 above, +2 more)`, a side with
/// nothing hidden left out, None when nothing is.
fn hidden_label(above: usize, below: usize) -> Option<String> {
    let parts: Vec<String> = [(above, "above"), (below, "more")]
        .into_iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, side)| format!("+{count} {side}"))
        .collect();
    (!parts.is_empty()).then(|| format!("({})", parts.join(", ")))
}

/// A one-row header over the rows under it; the rest of the area is
/// what is left for them.
pub(super) fn render_header(line: Line<'_>, area: Rect, buf: &mut Buffer) -> Rect {
    let area = area.intersection(*buf.area());
    if area.is_empty() {
        return area;
    }
    Paragraph::new(line).render(Rect::new(area.x, area.y, area.width, 1), buf);
    Rect::new(area.x, area.y + 1, area.width, area.height - 1)
}

/// The palette's band: `name` padded to a column, then the kind when a
/// row has one, then the description, in the theme's palette colours.
pub(super) struct PaletteView<'a> {
    pub(super) state: &'a PaletteState,
    pub(super) theme: &'a Theme,
}

impl Widget for PaletteView<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let rows: Vec<(&str, &str, &str)> = self
            .state
            .rows
            .iter()
            .map(|row| {
                (
                    row.value.trim_end(),
                    row.kind.unwrap_or_default(),
                    row.description.as_str(),
                )
            })
            .collect();
        render_columns(&rows, &self.theme.palette, self.state.highlight, area, buf);
    }
}

/// The search band: the filter line, then the matches' first lines.
pub(super) struct SearchView<'a>(pub(super) &'a SearchState);

impl Widget for SearchView<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let header = Line::from(vec![
            Span::styled(SEARCH_LABEL, DIM),
            Span::raw(self.0.filter.as_str()),
        ]);
        let rows_area = render_header(header, area, buf);
        if self.0.matches.is_empty() {
            render_rows(&[(NO_MATCHES, "")], None, rows_area, buf);
            buf.set_style(rows_area.intersection(*buf.area()), DIM);
            return;
        }
        let titles: Vec<(String, String)> = self.0.matches.iter().map(|m| first_line(m)).collect();
        let rows: Vec<(&str, &str)> = titles
            .iter()
            .map(|(first, tail)| (first.as_str(), tail.as_str()))
            .collect();
        render_rows(&rows, Some(self.0.highlight), rows_area, buf);
    }
}

/// The rewind band: a header saying what the rows are, then the
/// exchanges' first lines, newest first.
pub(super) struct RewindView<'a>(pub(super) &'a RewindState);

impl Widget for RewindView<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let rows_area = render_header(Line::from(Span::styled(REWIND_HEADER, DIM)), area, buf);
        let titles: Vec<(String, String)> = self
            .0
            .rows
            .iter()
            .map(|row| first_line(&row.title))
            .collect();
        let rows: Vec<(&str, &str)> = titles
            .iter()
            .map(|(first, tail)| (first.as_str(), tail.as_str()))
            .collect();
        render_rows(&rows, Some(self.0.highlight), rows_area, buf);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AppConfig, AppState, WorkingMode};
    use crate::repl::ReplCompleter;
    use crate::testing::TestConfigDirGuard;
    use parking_lot::RwLock;
    use ratatui::style::{Color, Modifier};
    use serial_test::serial;
    use std::sync::Arc;

    fn rows(values: &[&str]) -> PaletteState {
        PaletteState {
            rows: values
                .iter()
                .map(|value| PaletteRow {
                    value: format!("{value} "),
                    kind: None,
                    description: format!("about {value}"),
                })
                .collect(),
            highlight: None,
            token_range: 0..2,
        }
    }

    /// A name with wide glyphs is padded by the columns it takes, so the
    /// descriptions after it line up with the ASCII rows'.
    #[test]
    fn rows_line_up_by_display_width() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 20, 2));
        render_rows(
            &[("\u{4e2d}\u{6587}", "wide"), ("abcdef", "ascii")],
            None,
            Rect::new(0, 0, 20, 2),
            &mut buf,
        );
        let column = |y: u16, symbol: &str| {
            (0..20)
                .find(|&x| buf[(x, y)].symbol() == symbol)
                .unwrap_or_else(|| panic!("{symbol} is not on row {y}"))
        };
        assert_eq!(column(0, "w"), 8);
        assert_eq!(column(1, "a"), 0);
        assert_eq!(column(1, "s"), 9);
    }

    fn ctx_with(prefix: CommandPrefix, function_calling: bool) -> RequestContext {
        let mut app = AppState::test_default();
        app.config = Arc::new(AppConfig {
            command_prefix: prefix,
            function_calling_support: function_calling,
            ..Default::default()
        });
        RequestContext::new(Arc::new(app), WorkingMode::Repl)
    }

    fn completer_names(ctx: RequestContext, line: &str) -> HashSet<String> {
        completer_candidates(ctx, line)
            .into_iter()
            .map(|(name, _)| name)
            .collect()
    }

    /// The completer's suggestions for `line` as name and description.
    fn completer_candidates(ctx: RequestContext, line: &str) -> Vec<(String, String)> {
        let mut completer = ReplCompleter::new(Arc::new(RwLock::new(ctx)));
        completer
            .suggestions_for(line, line.len())
            .into_iter()
            .map(|s| {
                (
                    s.value.trim_end().to_string(),
                    s.description.unwrap_or_default(),
                )
            })
            .collect()
    }

    fn palette_for(ctx: &RequestContext, line: &str) -> Option<PaletteState> {
        let macros: Vec<(String, String)> = ctx
            .visible_macro_completions()
            .into_iter()
            .map(|(name, description)| (name, description.unwrap_or_default()))
            .collect();
        PaletteState::build(
            line,
            ctx.command_prefix(),
            PaletteSnapshot::from_ctx(ctx),
            &macros,
            Some(ctx),
        )
    }

    fn palette_names(ctx: &RequestContext, line: &str) -> HashSet<String> {
        palette_for(ctx, line)
            .map(|palette| {
                palette
                    .rows
                    .into_iter()
                    .map(|row| row.value.trim_end().to_string())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn ui_rows(sigil: &str) -> HashSet<String> {
        UI_PALETTE_COMMANDS
            .iter()
            .map(|(name, _)| format!("{sigil}{name}"))
            .collect()
    }

    /// The palette offers the rustyline completer's command names for the
    /// bare sigil and the TUI's own palette commands, under every prefix
    /// and with and without function calling in the state, and nothing
    /// for a sigil the prefix refuses. The verbs whose prompts go through
    /// the prompter (`.rag`, `.vault`, `.install`, `.uninstall`, `.update`)
    /// are listed like every other. Both sides read the same context,
    /// with one enabled macro seeded so the macro rows are compared too.
    #[test]
    #[serial]
    fn palette_rows_match_the_completer_for_a_bare_sigil() {
        let _guard = TestConfigDirGuard::new("palette-bare-sigil");
        let path = crate::config::paths::macro_file("seeded-macro-k4q");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "isolated: false\nsteps:\n  - \".info\"\n").unwrap();
        for prefix in [
            CommandPrefix::Dot,
            CommandPrefix::Slash,
            CommandPrefix::Both,
        ] {
            for function_calling in [false, true] {
                for sigil in [".", "/"] {
                    let ctx = ctx_with(prefix, function_calling);
                    let palette = palette_names(&ctx, sigil);
                    let mut expected = completer_names(ctx, sigil);
                    if prefix.accepts(sigil.chars().next().unwrap()) {
                        expected.extend(ui_rows(sigil));
                    }
                    assert_eq!(
                        palette, expected,
                        "{prefix} fc={function_calling} {sigil:?}"
                    );
                    if prefix.accepts(sigil.chars().next().unwrap()) {
                        assert!(
                            palette.contains(&format!("{sigil}seeded-macro-k4q")),
                            "{prefix} {sigil:?}: {palette:?}"
                        );
                        for verb in ["rag", "vault", "install", "uninstall", "update"] {
                            assert!(
                                palette.contains(&format!("{sigil}{verb}")),
                                "{prefix} {sigil:?} lists {verb}: {palette:?}"
                            );
                        }
                    } else {
                        assert!(palette.is_empty(), "{prefix} {sigil:?}");
                    }
                }
            }
        }
    }

    /// Under each prefix and the sigils it accepts, every command the
    /// completer offers for the bare sigil is a palette row with the same
    /// description once its name is typed (as `<sigil>name`, or by verb
    /// alone once the space puts the palette at a group's sub-verbs), every
    /// command row the palette lists bare or while a name is typed is a
    /// completer candidate or one of the TUI's own palette commands, and the
    /// bare band's rows hidden above, shown and hidden below add up to the
    /// completer's count plus those.
    #[test]
    #[serial]
    fn every_completer_command_is_a_palette_row_once_its_name_is_typed() {
        let _guard = TestConfigDirGuard::new("palette-typed-names");
        let path = crate::config::paths::macro_file("seeded-macro-t7n");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "isolated: false\nsteps:\n  - \".info\"\n").unwrap();
        for (prefix, sigil) in [
            (CommandPrefix::Slash, "/"),
            (CommandPrefix::Both, "/"),
            (CommandPrefix::Both, "."),
            (CommandPrefix::Dot, "."),
        ] {
            for function_calling in [false, true] {
                let ctx = ctx_with(prefix, function_calling);
                let listed = completer_candidates(ctx_with(prefix, function_calling), sigil);
                assert!(!listed.is_empty(), "{prefix} {sigil:?}");
                let names: HashSet<&str> = listed.iter().map(|(name, _)| name.as_str()).collect();
                let mut strangers = Vec::new();
                let mut note_strangers = |palette: &PaletteState| {
                    strangers.extend(
                        palette
                            .rows
                            .iter()
                            .map(|row| row.value.trim_end().to_string())
                            .filter(|value| {
                                value.starts_with(sigil) && !names.contains(value.as_str())
                            }),
                    );
                };

                let bare = palette_for(&ctx, sigil).expect("the bare sigil lists rows");
                note_strangers(&bare);
                let (_, lines) = rendered(&bare, bare.band_rows());
                let hidden = |side: &str| -> usize {
                    lines
                        .iter()
                        .filter_map(|line| line.strip_prefix('(')?.strip_suffix(')'))
                        .flat_map(|label| label.split(", "))
                        .find_map(|part| part.strip_prefix('+')?.strip_suffix(side)?.parse().ok())
                        .unwrap_or(0)
                };
                let (above, below) = (hidden(" above"), hidden(" more"));
                let shown = lines.iter().filter(|line| line.starts_with(sigil)).count();
                assert_eq!(
                    above + shown + below,
                    listed.len() + UI_PALETTE_COMMANDS.len(),
                    "{prefix} fc={function_calling} {sigil:?}: {lines:?}"
                );

                let mut missing = Vec::new();
                for (name, description) in &listed {
                    let verb = name.split_once(' ').map(|(_, verb)| verb);
                    let palette = palette_for(&ctx, name);
                    let offered = palette.as_ref().is_some_and(|palette| {
                        palette.rows.iter().any(|row| {
                            let value = row.value.trim_end();
                            (value == name || Some(value) == verb)
                                && row.description == *description
                        })
                    });
                    if !offered {
                        missing.push(name.clone());
                    }
                    if let Some(palette) = &palette {
                        note_strangers(palette);
                    }
                }
                assert!(
                    missing.is_empty(),
                    "{prefix} fc={function_calling} {sigil:?}: typing these names offers no row \
                     for them: {missing:?}"
                );
                strangers.sort();
                strangers.dedup();
                let mut ui_only: Vec<String> = ui_rows(sigil).into_iter().collect();
                ui_only.sort();
                assert_eq!(
                    strangers, ui_only,
                    "{prefix} fc={function_calling} {sigil:?}: the palette lists rows the \
                     completer does not offer"
                );
            }
        }
    }

    /// The verbs whose prompts go through the prompter (`rag`, `vault`,
    /// `install`, `uninstall`, `update`) are offered by the palette for
    /// their typed heads with and without function calling, a role or an
    /// agent, except `rag`, which the command table withholds while an
    /// agent is active. Typing `ses` offering `session` is the control.
    #[test]
    fn formerly_hidden_verbs_are_rows_for_their_heads_in_every_state() {
        const HEADS: [(&str, &str); 5] = [
            ("ra", "rag"),
            ("va", "vault"),
            ("ins", "install"),
            ("unin", "uninstall"),
            ("upd", "update"),
        ];
        let states = [
            StateFlags::empty(),
            StateFlags::FUNCTION_CALLING,
            StateFlags::ROLE,
            StateFlags::ROLE | StateFlags::FUNCTION_CALLING,
            StateFlags::AGENT | StateFlags::FUNCTION_CALLING,
        ];
        for (prefix, sigil) in [(CommandPrefix::Slash, '/'), (CommandPrefix::Dot, '.')] {
            for state in states {
                let snapshot = PaletteSnapshot {
                    state,
                    model_has_reasoning: false,
                };
                let offers = |head: &str, verb: &str| {
                    PaletteState::build(&format!("{sigil}{head}"), prefix, snapshot, &[], None)
                        .is_some_and(|palette| {
                            palette
                                .rows
                                .iter()
                                .any(|row| row.value.trim_end() == format!("{sigil}{verb}"))
                        })
                };
                assert!(offers("ses", "session"), "{prefix} {state:?}");
                for (head, verb) in HEADS {
                    let expected = !(state.contains(StateFlags::AGENT) && verb == "rag");
                    assert_eq!(
                        offers(head, verb),
                        expected,
                        "{prefix} {state:?}: `{sigil}{head}` and {verb}"
                    );
                }
            }
        }
    }

    /// Both surfaces list the built-in commands A-Z and then the macros
    /// A-Z, for the bare sigil and for a typed prefix. The palette's own
    /// commands sort in among the built-in ones.
    #[test]
    #[serial]
    fn commands_then_macros_are_each_listed_by_name() {
        let _guard = TestConfigDirGuard::new("palette-order");
        for name in ["zz-order-macro", "ab-order-macro", "se-order-macro"] {
            let path = crate::config::paths::macro_file(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "isolated: false\nsteps:\n  - \".info\"\n").unwrap();
        }
        let ordered = |line: &str| -> (Vec<String>, Vec<String>) {
            let ctx = ctx_with(CommandPrefix::Dot, true);
            let macros: Vec<(String, String)> = ctx
                .visible_macro_completions()
                .into_iter()
                .map(|(name, description)| (name, description.unwrap_or_default()))
                .collect();
            let palette = PaletteState::build(
                line,
                ctx.command_prefix(),
                PaletteSnapshot::from_ctx(&ctx),
                &macros,
                Some(&ctx),
            )
            .expect("rows")
            .rows
            .into_iter()
            .map(|row| row.value.trim_end().to_string())
            .collect();
            let mut completer = ReplCompleter::new(Arc::new(RwLock::new(ctx)));
            let completer = completer
                .suggestions_for(line, line.len())
                .into_iter()
                .map(|s| s.value.trim_end().to_string())
                .collect();
            (palette, completer)
        };
        for (line, macros) in [
            (
                ".",
                vec![".ab-order-macro", ".se-order-macro", ".zz-order-macro"],
            ),
            (".se", vec![".se-order-macro"]),
        ] {
            let (palette, completer) = ordered(line);
            let ui = ui_rows(".");
            let repl: Vec<String> = palette
                .iter()
                .filter(|row| !ui.contains(*row))
                .cloned()
                .collect();
            assert_eq!(repl, completer, "{line:?}");
            let split = palette.len() - macros.len();
            let (commands, tail) = palette.split_at(split);
            assert_eq!(tail, macros.as_slice(), "{line:?}: {palette:?}");
            assert!(commands.len() > 1, "{line:?}: {palette:?}");
            let mut sorted = commands.to_vec();
            sorted.sort();
            assert_eq!(commands, sorted.as_slice(), "{line:?}");
            assert!(
                commands.iter().all(|c| !c.ends_with("-order-macro")),
                "{line:?}: {palette:?}"
            );
        }
    }

    /// A session or an agent cannot be seated on a bare test context
    /// without a config directory, so those states are pinned at the
    /// shared table: the palette's command rows under a snapshot of the
    /// state are the table's candidates for it and the TUI's own palette
    /// commands.
    #[test]
    fn palette_command_rows_are_the_shared_table_for_every_state() {
        let states = [
            StateFlags::empty(),
            StateFlags::SESSION,
            StateFlags::AGENT,
            StateFlags::FUNCTION_CALLING | StateFlags::SKILLS_ENABLED,
        ];
        for state in states {
            for prefix in [
                CommandPrefix::Dot,
                CommandPrefix::Slash,
                CommandPrefix::Both,
            ] {
                let sigil = prefix.display().to_string();
                let snapshot = PaletteSnapshot {
                    state,
                    model_has_reasoning: false,
                };
                let palette: HashSet<String> =
                    PaletteState::build(&sigil, prefix, snapshot, &[], None)
                        .expect("every state has commands")
                        .rows
                        .into_iter()
                        .map(|row| row.value.trim_end()[1..].to_string())
                        .collect();
                let mut table: HashSet<String> = command_candidates(state, false, ".")
                    .into_iter()
                    .map(|command| command.name()[1..].to_string())
                    .collect();
                table.extend(UI_PALETTE_COMMANDS.iter().map(|(name, _)| name.to_string()));
                assert_eq!(palette, table, "{state:?} {prefix}");
            }
        }
    }

    #[test]
    fn mcp_sub_verbs_match_the_completer() {
        for prefix in [CommandPrefix::Dot, CommandPrefix::Both] {
            let ctx = ctx_with(prefix, false);
            let palette = palette_names(&ctx, ".mcp ");
            assert!(palette.contains(".mcp auth"), "{palette:?}");
            assert_eq!(palette, completer_names(ctx_with(prefix, false), ".mcp "));
        }
        let ctx = ctx_with(CommandPrefix::Slash, false);
        let palette = palette_names(&ctx, "/mcp ");
        assert!(palette.contains("/mcp enable"), "{palette:?}");
        assert_eq!(
            palette,
            completer_names(ctx_with(CommandPrefix::Slash, false), "/mcp ")
        );
    }

    #[test]
    fn a_full_command_followed_by_a_space_has_no_command_rows() {
        let ctx = ctx_with(CommandPrefix::Dot, false);
        assert!(palette_names(&ctx, ".help ").is_empty());
        let set = palette_names(&ctx, ".set ");
        assert!(set.contains("highlight"), "{set:?}");
    }

    /// Function calling is in the state of a default context, and `.agent`
    /// is still offered: once it is complete, a space moves the palette
    /// to its argument, the agent names.
    #[test]
    #[serial]
    fn the_palette_offers_agent_and_then_its_agents() {
        let _guard = TestConfigDirGuard::new("palette-agent");
        let agent_dir = crate::config::paths::agent_data_dir("palette-agent-x");
        std::fs::create_dir_all(&agent_dir).unwrap();
        let ctx = ctx_with(CommandPrefix::Slash, true);
        assert!(ctx.state().contains(StateFlags::FUNCTION_CALLING));

        let names = palette_names(&ctx, "/ag");
        assert!(names.contains("/agent"), "{names:?}");

        let snapshot = PaletteSnapshot::from_ctx(&ctx);
        let agents =
            PaletteState::build("/agent ", CommandPrefix::Slash, snapshot, &[], Some(&ctx))
                .expect("the agents are rows");
        assert_eq!(agents.token_range, 7..7);
        assert!(
            agents
                .rows
                .iter()
                .any(|row| row.value == "palette-agent-x" && row.kind.is_none()),
            "{agents:?}"
        );
        assert!(agents.rows.iter().all(|row| !row.value.starts_with('/')));
        assert!(
            PaletteState::build("/agent ", CommandPrefix::Slash, snapshot, &[], None).is_none(),
            "at the argument position no command rows come back"
        );
    }

    #[test]
    fn the_palette_offers_the_oauth_clients_after_authenticate() {
        let mut app = AppState::test_default();
        app.config = Arc::new(AppConfig {
            clients: serde_yaml::from_str(
                "- type: claude\n  name: work\n  auth: oauth\n- type: claude\n  name: keyed\n",
            )
            .unwrap(),
            ..Default::default()
        });
        let ctx = RequestContext::new(Arc::new(app), WorkingMode::Repl);

        let palette = palette_for(&ctx, ".authenticate ").expect("the clients are rows");

        let values: Vec<&str> = palette.rows.iter().map(|row| row.value.as_str()).collect();
        assert_eq!(values, ["work"]);
        assert_eq!(palette.token_range, 14..14);
    }

    /// `.keys` is the TUI's own command, not the REPL's, so the palette
    /// built from the REPL's table does not offer it, while a prefix of a
    /// REPL command still finds that command. A macro named `keys` takes
    /// the line from the key help, so the palette lists it as it lists
    /// every macro.
    #[test]
    fn the_palette_offers_dot_keys_only_as_a_macro() {
        for prefix in [CommandPrefix::Dot, CommandPrefix::Both] {
            let ctx = ctx_with(prefix, true);
            for line in [".", ".k", ".ke", ".keys"] {
                let names = palette_names(&ctx, line);
                assert!(!names.contains(".keys"), "{prefix} {line:?}: {names:?}");
            }
            let help = palette_names(&ctx, ".he");
            assert!(help.contains(".help"), "{prefix}: {help:?}");

            let macros = [("keys".to_string(), "my keys".to_string())];
            let rows: Vec<String> =
                PaletteState::build(".k", prefix, PaletteSnapshot::from_ctx(&ctx), &macros, None)
                    .expect("the macro is a row")
                    .rows
                    .into_iter()
                    .map(|row| row.value.trim_end().to_string())
                    .collect();
            assert!(rows.contains(&".keys".to_string()), "{prefix}: {rows:?}");
        }
    }

    /// `.notifications` is the TUI's own command, so the palette offers it
    /// beside the REPL's commands while the REPL's completer does not. A
    /// macro named `notifications` takes the line, and its row is the only
    /// one.
    #[test]
    fn the_palette_offers_dot_notifications_unless_a_macro_takes_it() {
        for (prefix, sigil) in [
            (CommandPrefix::Dot, "."),
            (CommandPrefix::Both, "."),
            (CommandPrefix::Slash, "/"),
        ] {
            let name = format!("{sigil}notifications");
            for typed in ["", "no", "notif", "notifications"] {
                let line = format!("{sigil}{typed}");
                let names = palette_names(&ctx_with(prefix, true), &line);
                assert!(names.contains(&name), "{prefix} {line:?}: {names:?}");
                let completer = completer_names(ctx_with(prefix, true), &line);
                assert!(!completer.contains(&name), "{prefix} {line:?}");
            }

            let ctx = ctx_with(prefix, true);
            let macros = [("notifications".to_string(), "my notifications".to_string())];
            let line = format!("{sigil}notif");
            let palette = PaletteState::build(
                &line,
                prefix,
                PaletteSnapshot::from_ctx(&ctx),
                &macros,
                None,
            )
            .expect("the macro is a row");
            let rows: Vec<&PaletteRow> = palette
                .rows
                .iter()
                .filter(|row| row.value.trim_end() == name)
                .collect();
            assert_eq!(rows.len(), 1, "{prefix}: {rows:?}");
            assert_eq!(rows[0].description, "my notifications");
        }
    }

    /// `.info` is a command and the head of a group: with a space after
    /// it the group's verbs are argument rows replacing the second token,
    /// not command rows replacing the line. A third token is past them.
    #[test]
    fn a_complete_command_offers_its_group_verbs_as_arguments() {
        let ctx = ctx_with(CommandPrefix::Dot, false);
        let snapshot = PaletteSnapshot::from_ctx(&ctx);
        let info = PaletteState::build(".info ", CommandPrefix::Dot, snapshot, &[], Some(&ctx))
            .expect("the group's verbs are rows");
        assert!(
            info.rows.iter().any(|row| row.value == "mcp-server "),
            "{info:?}"
        );
        assert!(info.rows.iter().all(|row| !row.value.starts_with('.')));
        assert_eq!(info.token_range, 6..6);
        assert_eq!(
            info.rows
                .iter()
                .map(|row| &row.value)
                .collect::<HashSet<_>>(),
            PaletteState::build(".info ", CommandPrefix::Dot, snapshot, &[], None)
                .expect("the verbs need no context")
                .rows
                .iter()
                .map(|row| &row.value)
                .collect::<HashSet<_>>()
        );
        let typed = PaletteState::build(".info mc", CommandPrefix::Dot, snapshot, &[], None)
            .expect("a typed verb narrows them");
        assert_eq!(typed.token_range, 6..8);
        assert_eq!(typed.rows[0].value, "mcp-server ");
        assert!(
            PaletteState::build(
                ".info mcp-server srv ",
                CommandPrefix::Dot,
                snapshot,
                &[],
                Some(&ctx)
            )
            .is_none()
        );
        assert!(PaletteState::build(".help ", CommandPrefix::Dot, snapshot, &[], None).is_none());
    }

    #[test]
    fn prompt_arguments_are_not_offered() {
        let ctx = ctx_with(CommandPrefix::Dot, false);
        assert!(
            PaletteState::build(
                ".prompt ",
                CommandPrefix::Dot,
                PaletteSnapshot::from_ctx(&ctx),
                &[],
                Some(&ctx)
            )
            .is_none()
        );
    }

    #[test]
    fn mid_turn_rows_come_from_the_snapshot_and_the_cached_macros() {
        let macros = vec![("mymacro".to_string(), "mine".to_string())];
        let snapshot = PaletteSnapshot::EMPTY;
        let away = PaletteState::build(".mymac", CommandPrefix::Dot, snapshot, &macros, None)
            .expect("the cached macro is a row");
        assert_eq!(away.rows[0].value, ".mymacro ");
        assert_eq!(away.rows[0].description, "mine");

        let ctx = ctx_with(CommandPrefix::Dot, false);
        let snapshot = PaletteSnapshot::from_ctx(&ctx);
        let cache = MeshArgumentCache::from_ctx(&ctx);
        let away = |line: &str| {
            PaletteState::build_from(
                line,
                CommandPrefix::Dot,
                snapshot,
                &[],
                ArgumentSource::Cached(&cache),
            )
        };
        for line in [
            ".mesh ",
            ".mesh status",
            ".mesh people ",
            ".mesh session ",
            ".mesh status ",
            ".mesh access trust ",
            ".mesh access revoke --stale --d",
            ".mesh envoy brief ",
        ] {
            let live = PaletteState::build(line, CommandPrefix::Dot, snapshot, &[], Some(&ctx))
                .expect("the live line has rows");
            assert_eq!(away(line), Some(live), "{line:?}");
        }
        assert_eq!(away(".mesh session ").unwrap().rows[0].value, "name ");
        assert!(
            away(".role ").is_none(),
            "only `.mesh` arguments are cached"
        );
    }

    /// A fence opened on the command line (`::: .he`) gets the rows the
    /// bare line gets, and accepting one replaces the token after the
    /// fence, not the fence.
    #[test]
    fn a_leading_fence_token_is_skipped_like_the_completer_does() {
        let snapshot = PaletteSnapshot::EMPTY;
        let bare = PaletteState::build(".he", CommandPrefix::Dot, snapshot, &[], None)
            .expect("the bare line has rows");
        let fenced = PaletteState::build("::: .he", CommandPrefix::Dot, snapshot, &[], None)
            .expect("the fenced line has rows");
        assert!(
            bare.rows.iter().any(|row| row.value == ".help "),
            "{bare:?}"
        );
        assert_eq!(fenced.rows, bare.rows);
        assert_eq!(fenced.token_range, 4..7);
        assert_eq!(bare.token_range, 0..3);
        assert!(PaletteState::build(":::", CommandPrefix::Dot, snapshot, &[], None).is_none());
    }

    #[test]
    fn highlight_moves_between_none_and_the_rows() {
        let mut palette = rows(&[".a", ".b", ".c"]);
        palette.move_highlight(-1);
        assert_eq!(palette.highlight, None);
        palette.move_highlight(1);
        assert_eq!(palette.highlight, Some(0));
        palette.move_highlight(-1);
        assert_eq!(palette.highlight, None);
        palette.move_highlight(1);
        palette.move_highlight(1);
        palette.move_highlight(1);
        palette.move_highlight(1);
        assert_eq!(palette.highlight, Some(2));
    }

    #[test]
    fn accept_replaces_the_token_range() {
        let mut palette = rows(&[".agent", ".alias"]);
        assert_eq!(palette.accept(".a"), None);
        palette.move_highlight(1);
        assert_eq!(palette.accept(".a").as_deref(), Some(".agent "));
        palette.move_highlight(1);
        assert_eq!(palette.accept(".a").as_deref(), Some(".alias "));
        palette.token_range = 6..7;
        palette.rows[1] = PaletteRow {
            value: "coder".to_string(),
            kind: None,
            description: String::new(),
        };
        assert_eq!(palette.accept(".role c").as_deref(), Some(".role coder"));
    }

    #[test]
    fn accept_refuses_a_range_the_line_no_longer_has() {
        let mut palette = rows(&[".info"]);
        palette.move_highlight(1);
        palette.token_range = 0..3;
        assert_eq!(palette.accept(".i"), None);
        palette.token_range = 2..3;
        assert_eq!(palette.accept(".\u{e9}"), None, "inside a multi-byte char");
        // An inverted range is the case under test; spelled as a struct so
        // the lint for an accidental one does not fire.
        palette.token_range = std::ops::Range { start: 2, end: 1 };
        assert_eq!(palette.accept(".info"), None);
    }

    fn rendered_with(palette: &PaletteState, height: u16, no_color: bool) -> (Buffer, Vec<String>) {
        let area = Rect::new(0, 0, 30, height);
        let mut buf = Buffer::empty(area);
        PaletteView {
            state: palette,
            theme: &Theme::fallback(no_color),
        }
        .render(area, &mut buf);
        let lines = buffer_lines(&buf, 30, height);
        (buf, lines)
    }

    fn rendered(palette: &PaletteState, height: u16) -> (Buffer, Vec<String>) {
        rendered_with(palette, height, false)
    }

    #[test]
    fn rows_pad_the_name_column_in_the_repl_colours() {
        let mut palette = rows(&[".a", ".bbb"]);
        palette.move_highlight(1);
        palette.move_highlight(1);
        assert_eq!(palette.highlight, Some(1));
        let (buf, lines) = rendered(&palette, 2);
        assert_eq!(lines, vec![".a    about .a", ".bbb  about .bbb"]);
        let name = &buf[(0, 0)];
        assert_eq!(name.fg, Color::Green);
        assert!(name.modifier.is_empty(), "{:?}", name.modifier);
        let description = &buf[(6, 0)];
        assert_eq!(description.fg, Color::Yellow);
        assert!(
            description.modifier.is_empty(),
            "{:?}",
            description.modifier
        );
        for x in [0, 6, 29] {
            let selected = &buf[(x, 1)];
            assert_eq!(selected.fg, Color::Green, "column {x}");
            assert!(
                selected
                    .modifier
                    .contains(Modifier::BOLD | Modifier::REVERSED),
                "column {x}: {:?}",
                selected.modifier
            );
        }
    }

    #[test]
    fn no_color_rows_keep_the_dim_description_and_reversed_highlight() {
        let mut palette = rows(&[".a", ".bbb"]);
        palette.move_highlight(1);
        let (buf, _) = rendered_with(&palette, 2, true);
        assert_eq!(buf[(0, 1)].fg, Color::Reset);
        assert_eq!(buf[(6, 1)].fg, Color::Reset);
        assert!(buf[(6, 1)].modifier.contains(Modifier::DIM));
        assert!(!buf[(0, 1)].modifier.contains(Modifier::DIM));
        assert!(buf[(0, 0)].modifier.contains(Modifier::REVERSED));
        assert!(buf[(29, 0)].modifier.contains(Modifier::REVERSED));
        assert!(!buf[(0, 1)].modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn a_kind_column_sits_between_the_value_and_the_description() {
        let mut palette = rows(&["helper", "model=", "x"]);
        palette.rows[0].kind = Some("session");
        palette.rows[1].kind = Some("variable");
        let (buf, lines) = rendered(&palette, 3);
        assert_eq!(
            lines,
            vec![
                "helper  session   about helper",
                "model=  variable  about model=",
                "x                 about x",
            ]
        );
        assert_eq!(buf[(8, 0)].fg, Color::Cyan);
        assert_eq!(buf[(8, 1)].fg, Color::Cyan);
        assert_eq!(buf[(18, 0)].fg, Color::Yellow);
        assert_eq!(buf[(0, 0)].fg, Color::Green);

        let (_, lines) = rendered(&rows(&["helper"]), 1);
        assert_eq!(lines, vec!["helper  about helper"]);
    }

    #[test]
    fn the_kind_column_holds_still_while_scrolling_past_rows_without_one() {
        let names: Vec<String> = (0..12).map(|i| format!(".c{i:02}")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let mut palette = rows(&names);
        palette.rows[11].kind = Some("variable");
        let (_, lines) = rendered(&palette, 4);
        assert_eq!(lines[0], ".c00            about .c00");
        for _ in 0..12 {
            palette.move_highlight(1);
        }
        let (_, lines) = rendered(&palette, 4);
        assert_eq!(lines[1], ".c10            about .c10");
        assert_eq!(lines[2], ".c11  variable  about .c11");
    }

    /// `.session` and `.role` list one kind of thing, so their rows carry
    /// no kind and the band shows the value then the description.
    #[test]
    #[serial]
    fn single_kind_argument_lists_show_no_kind_column() {
        let _guard = TestConfigDirGuard::new("palette-single-kind");
        let ctx = ctx_with(CommandPrefix::Slash, true);
        let session = ctx.session_file_for("plain", crate::config::SessionScope::Global);
        std::fs::create_dir_all(session.parent().unwrap()).unwrap();
        std::fs::write(&session, "model: x\nmessages: []\n").unwrap();
        let snapshot = PaletteSnapshot::from_ctx(&ctx);
        let sessions =
            PaletteState::build("/session ", CommandPrefix::Slash, snapshot, &[], Some(&ctx))
                .expect("the sessions are rows");
        let (_, lines) = rendered(&sessions, 1);
        assert_eq!(lines, vec!["plain  global"]);

        let roles = PaletteState::build("/role ", CommandPrefix::Slash, snapshot, &[], Some(&ctx))
            .expect("the roles are rows");
        assert!(roles.rows.iter().all(|row| row.kind.is_none()), "{roles:?}");
        let (_, lines) = rendered(&roles, 2);
        assert_eq!(lines[0], roles.rows[0].value.trim_end());
    }

    #[test]
    fn a_clipped_band_ends_with_the_hidden_count_and_follows_the_highlight() {
        let names: Vec<String> = (0..12).map(|i| format!(".c{i:02}")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let mut palette = rows(&names);
        assert_eq!(palette.band_rows(), BAND_MAX_ROWS);
        let (_, lines) = rendered(&palette, 4);
        assert_eq!(lines[0], ".c00  about .c00");
        assert_eq!(lines[2], ".c02  about .c02");
        assert_eq!(lines[3], "(+9 more)");
        for _ in 0..6 {
            palette.move_highlight(1);
        }
        let (buf, lines) = rendered(&palette, 4);
        assert_eq!(lines[0], ".c03  about .c03");
        assert_eq!(lines[2], ".c05  about .c05");
        assert!(buf[(0, 2)].modifier.contains(Modifier::REVERSED));
        assert_eq!(lines[3], "(+3 above, +6 more)");
        for _ in 0..6 {
            palette.move_highlight(1);
        }
        let (_, lines) = rendered(&palette, 4);
        assert_eq!(lines[2], ".c11  about .c11");
        assert_eq!(lines[3], "(+9 above)");

        let (_, lines) = rendered(&rows(&names[..3]), 4);
        assert_eq!(lines[2], ".c02  about .c02");
        assert_eq!(lines[3], "");
    }

    #[test]
    fn the_hidden_label_drops_a_side_with_nothing_hidden() {
        assert_eq!(hidden_label(0, 0), None);
        assert_eq!(hidden_label(0, 2).as_deref(), Some("(+2 more)"));
        assert_eq!(hidden_label(3, 0).as_deref(), Some("(+3 above)"));
        assert_eq!(hidden_label(3, 2).as_deref(), Some("(+3 above, +2 more)"));
    }

    fn history(entries: &[&str]) -> ComposerHistory {
        let mut history = ComposerHistory::default();
        for entry in entries {
            history.push(entry);
        }
        history
    }

    fn buffer_lines(buf: &Buffer, width: u16, height: u16) -> Vec<String> {
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    #[test]
    fn the_search_opens_on_every_entry_newest_first_and_narrows_as_typed() {
        let history = history(&["git status", "cargo test", "git log"]);
        let mut search = SearchState::new(&history);
        assert_eq!(search.matches, ["git log", "cargo test", "git status"]);
        assert_eq!(search.highlight, 0);
        assert_eq!(search.highlighted(), Some("git log"));
        search.move_highlight(1);
        search.push_char('g', &history);
        search.push_char('i', &history);
        assert_eq!(search.filter, "gi");
        assert_eq!(search.matches, ["git log", "git status"]);
        assert_eq!(
            search.highlight, 0,
            "a new filter starts at the newest match"
        );
        search.move_highlight(5);
        assert_eq!(search.highlighted(), Some("git status"));
        search.move_highlight(-5);
        assert_eq!(search.highlighted(), Some("git log"));
        search.push_char('z', &history);
        assert!(search.matches.is_empty());
        assert_eq!(search.highlighted(), None);
        assert_eq!(search.band_rows(), 2);
        search.pop_char(&history);
        assert_eq!(search.matches.len(), 2);
        assert_eq!(search.band_rows(), 3);
    }

    #[test]
    fn the_search_band_shows_the_filter_over_the_first_lines() {
        let history = history(&["one", "two\nmore\nlines"]);
        let mut search = SearchState::new(&history);
        search.push_char('o', &history);
        let area = Rect::new(0, 0, 30, 3);
        let mut buf = Buffer::empty(area);
        SearchView(&search).render(area, &mut buf);
        assert_eq!(
            buffer_lines(&buf, 30, 3),
            ["history: o", "two  +2 lines", "one"]
        );
        assert!(buf[(0, 0)].modifier.contains(Modifier::DIM));
        assert!(buf[(0, 1)].modifier.contains(Modifier::REVERSED));
        assert!(!buf[(0, 2)].modifier.contains(Modifier::REVERSED));

        search.push_char('q', &history);
        let mut buf = Buffer::empty(area);
        SearchView(&search).render(area, &mut buf);
        assert_eq!(buffer_lines(&buf, 30, 3), ["history: oq", NO_MATCHES, ""]);
        assert!(buf[(0, 1)].modifier.contains(Modifier::DIM));
    }

    #[test]
    fn a_clipped_search_band_counts_the_matches_hidden_on_each_side() {
        let history = history(&["e0", "e1", "e2", "e3", "e4", "e5"]);
        let mut search = SearchState::new(&history);
        let area = Rect::new(0, 0, 30, 4);
        let lines = |search: &SearchState| {
            let mut buf = Buffer::empty(area);
            SearchView(search).render(area, &mut buf);
            buffer_lines(&buf, 30, 4)
        };
        assert_eq!(lines(&search), ["history:", "e5", "e4", "(+4 more)"]);
        search.move_highlight(3);
        assert_eq!(
            lines(&search),
            ["history:", "e3", "e2", "(+2 above, +2 more)"]
        );
        search.move_highlight(2);
        assert_eq!(lines(&search), ["history:", "e1", "e0", "(+4 above)"]);
    }

    fn opened(mut cell: Cell) -> Cell {
        match &mut cell {
            Cell::User { opened, .. }
            | Cell::Command { opened, .. }
            | Cell::Steer { opened, .. } => *opened = true,
            _ => {}
        }
        cell
    }

    /// A command cell as `end_turn` commits it when the line was a
    /// barrier.
    fn barrier(mut cell: Cell, kind: RewindBarrier) -> Cell {
        if let Cell::Command { rewind_barrier, .. } = &mut cell {
            *rewind_barrier = Some(kind);
        }
        cell
    }

    #[test]
    fn the_rewind_rows_are_the_openers_newest_first() {
        let cells = [
            opened(Cell::user("first question\nwith detail")),
            Cell::assistant("answer".to_string(), true),
            Cell::user("failed before the request"),
            opened(Cell::command(".file notes.md")),
            Cell::command(".info"),
            opened(Cell::command(".regenerate")),
            opened(Cell::user("third")),
        ];
        assert_eq!(
            RewindState::from_cells(&cells[1..3], CommandPrefix::Dot),
            (None, None)
        );
        let (rewind, stopped) = RewindState::from_cells(&cells, CommandPrefix::Dot);
        assert_eq!(stopped, None);
        let mut rewind = rewind.unwrap();
        let titles: Vec<(usize, &str)> = rewind
            .rows
            .iter()
            .map(|row| (row.opener, row.title.as_str()))
            .collect();
        assert_eq!(
            titles,
            [
                (6, "third"),
                (3, ".file notes.md"),
                (0, "first question\nwith detail"),
            ]
        );
        let chosen = |rewind: &RewindState| rewind.chosen().unwrap().rows.len();
        assert_eq!(chosen(&rewind), 1);
        rewind.move_highlight(1);
        assert_eq!(chosen(&rewind), 2);
        assert_eq!(
            rewind.chosen().unwrap().rows.last().map(|row| row.opener),
            Some(3)
        );
        rewind.move_highlight(9);
        assert_eq!(chosen(&rewind), 3);
        rewind.move_highlight(-9);
        assert_eq!(chosen(&rewind), 1);
        assert_eq!(rewind.band_rows(), 4);

        let area = Rect::new(0, 0, 50, 4);
        let mut buf = Buffer::empty(area);
        RewindView(&rewind).render(area, &mut buf);
        assert_eq!(
            buffer_lines(&buf, 50, 4),
            [
                REWIND_HEADER,
                "third",
                ".file notes.md",
                "first question  +1 line",
            ]
        );
        assert!(buf[(0, 1)].modifier.contains(Modifier::REVERSED));
    }

    /// The barrier is the cell's own record of its commit, so a macro
    /// disabled since still stops the picker at the turn it ran.
    #[test]
    fn the_picker_stops_at_the_newest_barrier_cell() {
        let cells = [
            opened(Cell::user("first")),
            Cell::assistant("answer".to_string(), true),
            barrier(opened(Cell::command(".deploy prod")), RewindBarrier::Macro),
            Cell::assistant("done".to_string(), true),
            opened(Cell::user("third")),
        ];
        let (rewind, stopped) = RewindState::from_cells(&cells, CommandPrefix::Dot);
        assert_eq!(stopped, Some(RewindBarrier::Macro));
        let openers: Vec<usize> = rewind.unwrap().rows.iter().map(|row| row.opener).collect();
        assert_eq!(openers, [4]);
        let (rewind, stopped) = RewindState::from_cells(&cells[2..4], CommandPrefix::Dot);
        assert!(rewind.is_none());
        assert_eq!(stopped, Some(RewindBarrier::Macro));

        let (rewind, stopped) = RewindState::from_cells(&cells[..2], CommandPrefix::Dot);
        assert_eq!(stopped, None);
        assert_eq!(rewind.unwrap().rows.len(), 1);

        // A session swap never opened an exchange, so it is no row; it
        // still stops the walk.
        let swapped = [
            opened(Cell::user("first")),
            barrier(Cell::command(".session other"), RewindBarrier::Session),
            opened(Cell::user("third")),
        ];
        let (rewind, stopped) = RewindState::from_cells(&swapped, CommandPrefix::Dot);
        assert_eq!(stopped, Some(RewindBarrier::Session));
        let openers: Vec<usize> = rewind.unwrap().rows.iter().map(|row| row.opener).collect();
        assert_eq!(openers, [2]);

        let toggle = [
            opened(Cell::user("first")),
            opened(Cell::command(".macro enable deploy")),
            opened(Cell::user("third")),
        ];
        let (rewind, stopped) = RewindState::from_cells(&toggle, CommandPrefix::Dot);
        assert_eq!(stopped, None);
        let openers: Vec<usize> = rewind.unwrap().rows.iter().map(|row| row.opener).collect();
        assert_eq!(openers, [2, 1, 0]);
    }

    /// A line handed to the model mid-turn belongs to the running turn's
    /// exchange: no row of its own and nothing that stops the walk.
    #[test]
    fn a_mid_turn_line_is_neither_a_row_nor_a_barrier() {
        let cells = [
            opened(Cell::user("first")),
            Cell::user_mid_turn("follow-up".to_string(), 0),
            Cell::assistant("answer".to_string(), true),
            opened(Cell::user("third")),
        ];
        let (rewind, stopped) = RewindState::from_cells(&cells, CommandPrefix::Dot);
        assert_eq!(stopped, None);
        let rewind = rewind.unwrap();
        let titles: Vec<(usize, &str)> = rewind
            .rows
            .iter()
            .map(|row| (row.opener, row.title.as_str()))
            .collect();
        assert_eq!(titles, [(3, "third"), (0, "first")]);
    }

    #[test]
    fn band_rows_stay_within_the_cap_with_their_header() {
        let names: Vec<String> = (0..20).map(|i| format!("entry {i}")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let search = SearchState::new(&history(&names));
        assert_eq!(search.band_rows(), BAND_MAX_ROWS);
        let cells: Vec<Cell> = names.iter().map(|name| opened(Cell::user(name))).collect();
        let (rewind, _) = RewindState::from_cells(&cells, CommandPrefix::Dot);
        let rewind = rewind.unwrap();
        assert_eq!(rewind.band_rows(), BAND_MAX_ROWS);
        assert_eq!(View::Composer.band_rows(), 0);
        assert_eq!(View::Rewind(rewind).band_rows(), BAND_MAX_ROWS);
    }
}
