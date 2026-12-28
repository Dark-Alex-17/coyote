//! A list of grouped rows with a highlight and a `/` filter.

use crate::tui::notices::cut;
use crate::tui::popups::PopupKey;
use crate::tui::theme::Theme;
use crate::tui::thread_tree::window_start;
use crate::utils::fuzzy_filter;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;
use std::collections::HashSet;
use unicode_width::UnicodeWidthStr;

const SELECTED_MARK: &str = "▸";
/// The selection mark and a blank before the first column.
const MARK_COLUMNS: u16 = 2;
const FLEX_MIN_COLUMNS: u16 = 4;
const FILTER_EMPTY: &str = "/ type to filter";
const FILTER_CURSOR: &str = "▏";
const NO_MATCHES: &str = "No matches";
const GROUP_LEAD: &str = "──";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ColumnWidth {
    Fixed(u16),
    /// Whatever the fixed columns leave.
    Flex,
    /// Each row's cell, so a row with an empty cell gives the room to the
    /// flex column.
    Fit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Column {
    label: &'static str,
    width: ColumnWidth,
    right_aligned: bool,
    /// The narrowest list that still shows the column.
    min_list_width: u16,
}

impl Column {
    pub(crate) const fn fixed(label: &'static str, width: u16) -> Self {
        Self {
            label,
            width: ColumnWidth::Fixed(width),
            right_aligned: false,
            min_list_width: 0,
        }
    }

    pub(crate) const fn flex(label: &'static str) -> Self {
        Self {
            label,
            width: ColumnWidth::Flex,
            right_aligned: false,
            min_list_width: 0,
        }
    }

    /// A right-aligned column as wide as each row's cell, capped at half
    /// the list, with a blank before the cell so a cut cell beside it
    /// keeps two blanks from it. A labelled header sizes it to the widest
    /// cell shown.
    pub(crate) const fn fit(label: &'static str) -> Self {
        Self {
            label,
            width: ColumnWidth::Fit,
            right_aligned: true,
            min_list_width: 0,
        }
    }

    pub(crate) const fn right_aligned(self) -> Self {
        Self {
            right_aligned: true,
            ..self
        }
    }

    /// Drops the column, label, cells and width, from a list narrower
    /// than `list_width` columns.
    pub(crate) const fn hidden_below(self, list_width: u16) -> Self {
        Self {
            min_list_width: list_width,
            ..self
        }
    }

    /// The columns a cell `width` wide takes with its separator; an empty
    /// fit cell takes none, so the flex cell runs on to the list edge.
    fn span(&self, width: u16) -> u16 {
        match (self.width, width) {
            (ColumnWidth::Fit, 0) => 0,
            _ => width + 1,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) enum ListItem {
    /// A heading over the rows after it, hidden when the filter leaves
    /// none of them.
    Group(String),
    Row(ListRow),
    Styled(StyledRow),
}

#[derive(Debug, Clone)]
pub(crate) struct ListRow {
    /// What the row is known by: the filter matches it and the selection
    /// follows it across reloads.
    pub(crate) key: String,
    /// One per column; a cell without a style of its own takes the row's.
    pub(crate) cells: Vec<Span<'static>>,
    pub(crate) faded: bool,
}

/// A row whose cells each carry several styles, for rows that colour
/// their marks apart from their text.
#[derive(Debug, Clone)]
pub(crate) struct StyledRow {
    /// What the row is known by, as in `ListRow`.
    pub(crate) key: String,
    /// One per column.
    pub(crate) cells: Vec<Line<'static>>,
}

/// The list's rows, its selection and its filter.
#[derive(Debug)]
pub(crate) struct FilterList {
    columns: Vec<Column>,
    items: Vec<ListItem>,
    footer: Option<Line<'static>>,
    /// Drawn faded in place of the rows while there are none and no filter.
    empty: Option<&'static str>,
    query: String,
    filtering: bool,
    /// Whether a filter lists its matches best first, without the groups.
    ranked: bool,
    compact: bool,
    selected: Option<String>,
    /// Rows of the last frame drawn, what a page step moves by.
    page: usize,
}

impl FilterList {
    pub(crate) fn new(columns: Vec<Column>) -> Self {
        Self {
            columns,
            items: Vec::new(),
            footer: None,
            empty: None,
            query: String::new(),
            filtering: false,
            ranked: false,
            compact: false,
            selected: None,
            page: 0,
        }
    }

    /// Lists a filter's matches in `fuzzy_filter`'s order, best first, with
    /// no group headings; with no filter the rows keep their order.
    pub(crate) fn ranked(mut self) -> Self {
        self.ranked = true;
        self
    }

    /// Draws the selection mark in the accent colour in a one-column
    /// gutter, and runs the last column to the list's right edge.
    pub(crate) fn compact(mut self) -> Self {
        self.compact = true;
        self
    }

    fn mark_columns(&self) -> u16 {
        if self.compact { 1 } else { MARK_COLUMNS }
    }

    fn mark_style(&self, theme: &Theme) -> Style {
        if self.compact {
            theme.your_turn
        } else {
            theme.option_highlight
        }
    }

    /// Replaces the rows, keeping the selection on its row if it is still
    /// listed and moving it to the first row shown if not.
    pub(crate) fn set_items(&mut self, items: Vec<ListItem>) {
        self.items = items;
        self.selected = self.selected_key().map(str::to_string);
    }

    pub(crate) fn set_footer(&mut self, footer: Line<'static>) {
        self.footer = Some(footer);
    }

    pub(crate) fn set_empty(&mut self, empty: &'static str) {
        self.empty = Some(empty);
    }

    /// Narrows the list to the rows whose key matches `query` and selects
    /// the first of them.
    pub(crate) fn set_query(&mut self, query: String) {
        self.query = query;
        self.selected = self.shown_keys().into_iter().next().map(str::to_string);
    }

    /// Whether the filter has the keys, so letters type into it.
    pub(crate) fn filtering(&self) -> bool {
        self.filtering
    }

    pub(crate) fn selected_key(&self) -> Option<&str> {
        let keys = self.shown_keys();
        let index = self.selected_index(&keys)?;
        Some(keys[index])
    }

    /// Moves the selection to the row `key` names; one not shown leaves
    /// the selection on the first row shown.
    pub(crate) fn select(&mut self, key: &str) {
        self.selected = Some(key.to_string());
    }

    /// Takes the keys it has a use for: moving, and while the filter has
    /// the keys, typing into it. Esc leaves the filter and clears it, so
    /// it is not taken once there is no filter to clear.
    pub(crate) fn on_key(&mut self, key: PopupKey) -> bool {
        match key {
            PopupKey::Up => self.move_by(-1),
            PopupKey::Down => self.move_by(1),
            PopupKey::PageUp => self.move_by(-self.page_step()),
            PopupKey::PageDown => self.move_by(self.page_step()),
            PopupKey::Filter if !self.filtering => self.filtering = true,
            PopupKey::Enter if self.filtering => self.filtering = false,
            PopupKey::Esc if self.filtering || !self.query.is_empty() => {
                self.filtering = false;
                self.set_query(String::new());
            }
            PopupKey::Text(event) if self.filtering => return self.type_key(event),
            _ => return false,
        }
        true
    }

    fn type_key(&mut self, event: KeyEvent) -> bool {
        let mut query = self.query.clone();
        let chord = event
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        match event.code {
            KeyCode::Char(c) if !chord => query.push(c),
            KeyCode::Backspace => {
                query.pop();
            }
            _ => return false,
        }
        self.set_query(query);
        true
    }

    fn page_step(&self) -> isize {
        isize::try_from(self.page.saturating_sub(1).max(1)).unwrap_or(isize::MAX)
    }

    fn move_by(&mut self, delta: isize) {
        let keys = self.shown_keys();
        let Some(index) = self.selected_index(&keys) else {
            return;
        };
        let moved = index.saturating_add_signed(delta).min(keys.len() - 1);
        self.selected = Some(keys[moved].to_string());
    }

    fn selected_index(&self, keys: &[&str]) -> Option<usize> {
        if keys.is_empty() {
            return None;
        }
        Some(
            self.selected
                .as_deref()
                .and_then(|selected| keys.iter().position(|key| *key == selected))
                .unwrap_or(0),
        )
    }

    fn rows(&self) -> impl Iterator<Item = &ListItem> {
        self.items.iter().filter(|item| row_key(item).is_some())
    }

    /// The keys of the rows the filter lets through.
    fn matches(&self) -> Option<HashSet<&str>> {
        if self.query.is_empty() {
            return None;
        }
        let rows: Vec<&ListItem> = self.rows().collect();
        Some(
            fuzzy_filter(rows, |item| item_key(item), &self.query)
                .into_iter()
                .map(item_key)
                .collect(),
        )
    }

    /// The items shown, in their order: the rows the filter lets through
    /// and the groups that still have one of them, or in a ranked list the
    /// matching rows alone, best first.
    fn shown(&self) -> Vec<&ListItem> {
        if self.ranked && !self.query.is_empty() {
            let rows = self.rows().collect();
            return fuzzy_filter(rows, |item| item_key(item), &self.query);
        }
        let matches = self.matches();
        let mut shown = Vec::new();
        let mut group = None;
        for item in &self.items {
            match row_key(item) {
                None => group = Some(item),
                Some(key) => {
                    if matches.as_ref().is_some_and(|keys| !keys.contains(key)) {
                        continue;
                    }
                    shown.extend(group.take());
                    shown.push(item);
                }
            }
        }
        shown
    }

    fn shown_keys(&self) -> Vec<&str> {
        self.shown().into_iter().filter_map(row_key).collect()
    }

    /// Each column's width in a list `width` columns wide, `None` for a
    /// column hidden at that width. `cell_columns` gives the width of the
    /// cell a `Fit` column, by index, is sized to.
    fn widths(&self, width: u16, cell_columns: impl Fn(usize) -> u16) -> Vec<Option<u16>> {
        let shown = |column: &Column| width >= column.min_list_width;
        let sized: Vec<Option<u16>> = self
            .columns
            .iter()
            .enumerate()
            .map(|(index, column)| match column.width {
                ColumnWidth::Fixed(width) => Some(width),
                ColumnWidth::Flex => None,
                ColumnWidth::Fit => Some(match cell_columns(index).min(width / 2) {
                    0 => 0,
                    cell => cell + 1,
                }),
            })
            .collect();
        let fixed: u16 = self
            .columns
            .iter()
            .zip(&sized)
            .filter(|(column, _)| shown(column))
            .filter_map(|(column, sized)| sized.map(|width| column.span(width)))
            .sum();
        let trailing = u16::from(!self.compact);
        let flex = width
            .saturating_sub(self.mark_columns() + fixed + trailing)
            .max(FLEX_MIN_COLUMNS);
        self.columns
            .iter()
            .zip(sized)
            .map(|(column, sized)| shown(column).then_some(sized.unwrap_or(flex)))
            .collect()
    }
}

pub(crate) struct FilterListView<'a> {
    pub(crate) list: &'a mut FilterList,
    pub(crate) theme: &'a Theme,
}

impl Widget for FilterListView<'_> {
    /// From the top: the filter while there is one, the column labels, the
    /// rows with the selection kept in view, and the footer on the last
    /// row with a blank above it.
    fn render(self, area: Rect, buf: &mut Buffer) {
        let area = area.intersection(*buf.area());
        if area.is_empty() {
            return;
        }
        let list = self.list;
        let theme = self.theme;
        let mut rows = area;
        if list.filtering || !list.query.is_empty() {
            draw_filter(buf, take_row(&mut rows), list, theme);
        }
        if list.columns.iter().any(|column| !column.label.is_empty()) {
            let shown = list.shown();
            let widths = list.widths(area.width, |column| {
                shown
                    .iter()
                    .map(|item| cell_columns(item, column))
                    .max()
                    .unwrap_or(0)
            });
            draw_header(buf, take_row(&mut rows), list, &widths, theme);
        }
        if let Some(footer) = &list.footer
            && rows.height >= 2
        {
            buf.set_line(rows.x, rows.bottom() - 1, footer, rows.width);
            rows.height -= 2;
        }
        let height = usize::from(rows.height);
        list.page = height;
        let shown = list.shown();
        let keys = list.shown_keys();
        let Some(selected) = list.selected_index(&keys) else {
            let note = if !list.query.is_empty() {
                Some(NO_MATCHES)
            } else {
                list.empty.filter(|_| shown.is_empty())
            };
            if let Some(note) = note
                && !rows.is_empty()
            {
                let mark = list.mark_columns();
                buf.set_stringn(
                    rows.x + mark,
                    rows.y,
                    note,
                    usize::from(rows.width.saturating_sub(mark)),
                    theme.faded,
                );
            }
            return;
        };
        let selected_line = shown
            .iter()
            .position(|item| row_key(item) == Some(keys[selected]))
            .unwrap_or(0);
        let top = window_start(selected_line, height);
        for (y, (index, item)) in (rows.y..).zip(shown.iter().enumerate().skip(top).take(height)) {
            let line = Rect {
                y,
                height: 1,
                ..rows
            };
            let widths = list.widths(area.width, |column| cell_columns(item, column));
            match item {
                ListItem::Group(label) => draw_group(buf, line, label, theme),
                ListItem::Row(row) => {
                    let selected = index == selected_line;
                    let cells = row.cells.iter().map(|cell| {
                        let style = if row.faded {
                            theme.faded.patch(cell.style)
                        } else {
                            cell.style
                        };
                        Line::from(Span::styled(cell.content.clone(), style))
                    });
                    draw_row(buf, line, cells, list, &widths, selected, theme);
                }
                ListItem::Styled(row) => {
                    let selected = index == selected_line;
                    let cells = row.cells.iter().cloned();
                    draw_row(buf, line, cells, list, &widths, selected, theme);
                }
            }
        }
        list.selected = Some(keys[selected].to_string());
    }
}

/// The first row of `area`, which loses it.
fn take_row(area: &mut Rect) -> Rect {
    let row = Rect { height: 1, ..*area };
    if area.height > 0 {
        area.y += 1;
        area.height -= 1;
    }
    row
}

fn item_key(item: &ListItem) -> &str {
    match item {
        ListItem::Row(row) => &row.key,
        ListItem::Styled(row) => &row.key,
        ListItem::Group(label) => label,
    }
}

/// The key of a row, `None` for a group heading.
fn row_key(item: &ListItem) -> Option<&str> {
    match item {
        ListItem::Row(_) | ListItem::Styled(_) => Some(item_key(item)),
        ListItem::Group(_) => None,
    }
}

/// How wide the item's cell in `column` is, 0 for a group heading.
fn cell_columns(item: &ListItem, column: usize) -> u16 {
    let width = match item {
        ListItem::Row(row) => row.cells.get(column).map_or(0, Span::width),
        ListItem::Styled(row) => row.cells.get(column).map_or(0, Line::width),
        ListItem::Group(_) => 0,
    };
    u16::try_from(width).unwrap_or(u16::MAX)
}

/// `/ query` with the count of matching rows at the right, or a prompt
/// while the filter is still empty.
fn draw_filter(buf: &mut Buffer, area: Rect, list: &FilterList, theme: &Theme) {
    let width = usize::from(area.width);
    if list.query.is_empty() {
        buf.set_stringn(area.x, area.y, FILTER_EMPTY, width, theme.faded);
        return;
    }
    let text = cut(&format!("/ {}", list.query), width.saturating_sub(1));
    let (end, _) = buf.set_stringn(area.x, area.y, &text, width, theme.option_highlight);
    if list.filtering {
        buf.set_stringn(end, area.y, FILTER_CURSOR, 1, theme.option_highlight);
    }
    let count = format!("{} of {}", list.shown_keys().len(), list.rows().count());
    let count_x = area.right().saturating_sub(columns_of(&count));
    if count_x > end + 1 {
        buf.set_stringn(count_x, area.y, &count, count.width(), theme.faded);
    }
}

fn draw_header(
    buf: &mut Buffer,
    area: Rect,
    list: &FilterList,
    widths: &[Option<u16>],
    theme: &Theme,
) {
    let style = theme.faded.add_modifier(Modifier::BOLD);
    let mut x = area.x + list.mark_columns();
    for (column, width) in list.columns.iter().zip(widths) {
        let Some(width) = *width else { continue };
        draw_cell(
            buf,
            x,
            area,
            column.label,
            width,
            column.right_aligned,
            style,
        );
        x = x.saturating_add(column.span(width));
    }
}

/// `── label ───` across the row.
fn draw_group(buf: &mut Buffer, area: Rect, label: &str, theme: &Theme) {
    let width = usize::from(area.width);
    buf.set_stringn(area.x, area.y, "─".repeat(width), width, theme.faded);
    let label = cut(
        &format!(" {label} "),
        width.saturating_sub(GROUP_LEAD.width()),
    );
    buf.set_stringn(
        area.x + columns_of(GROUP_LEAD),
        area.y,
        label,
        width,
        theme.faded.add_modifier(Modifier::BOLD),
    );
}

fn draw_row(
    buf: &mut Buffer,
    area: Rect,
    cells: impl Iterator<Item = Line<'static>>,
    list: &FilterList,
    widths: &[Option<u16>],
    selected: bool,
    theme: &Theme,
) {
    if selected {
        buf.set_style(area, theme.selection);
        buf.set_stringn(area.x, area.y, SELECTED_MARK, 1, list.mark_style(theme));
    }
    let mut x = area.x + list.mark_columns();
    for ((cell, column), width) in cells.zip(&list.columns).zip(widths) {
        let Some(width) = *width else { continue };
        draw_line_cell(buf, x, area, &cell, width, column.right_aligned);
        x = x.saturating_add(column.span(width));
    }
}

fn draw_cell(
    buf: &mut Buffer,
    x: u16,
    row: Rect,
    text: &str,
    width: u16,
    right_aligned: bool,
    style: Style,
) {
    if x >= row.right() {
        return;
    }
    let width = width.min(row.right() - x);
    let text = cut(text, usize::from(width));
    let pad = if right_aligned {
        width.saturating_sub(columns_of(&text))
    } else {
        0
    };
    buf.set_stringn(x + pad, row.y, text, usize::from(width - pad), style);
}

/// `draw_cell` for a cell of several styles, each piece kept in its own.
fn draw_line_cell(
    buf: &mut Buffer,
    x: u16,
    row: Rect,
    line: &Line<'static>,
    width: u16,
    right_aligned: bool,
) {
    if x >= row.right() {
        return;
    }
    let width = width.min(row.right() - x);
    let line = cut_line(line, usize::from(width));
    let pad = if right_aligned {
        width.saturating_sub(u16::try_from(line.width()).unwrap_or(u16::MAX))
    } else {
        0
    };
    buf.set_line(x + pad, row.y, &line, width - pad);
}

/// `line` cut as `cut` cuts text, the ellipsis taking the style of the
/// piece it ends.
fn cut_line(line: &Line<'static>, width: usize) -> Line<'static> {
    let text: String = line
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    let kept = cut(&text, width);
    if kept == text {
        return line.clone();
    }
    let mut chars = kept.chars();
    let ellipsis = chars.next_back();
    let mut left = chars.count();
    let mut spans = Vec::new();
    for span in &line.spans {
        let take = span.content.chars().count().min(left);
        left -= take;
        let piece: String = span.content.chars().take(take).collect();
        spans.push(Span::styled(piece, span.style));
        if left == 0 {
            spans.extend(ellipsis.map(|c| Span::styled(c.to_string(), span.style)));
            break;
        }
    }
    Line::from(spans).style(line.style)
}

fn columns_of(text: &str) -> u16 {
    u16::try_from(text.width()).unwrap_or(u16::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn servers() -> FilterList {
        let row = |name: &str| {
            ListItem::Row(ListRow {
                key: name.to_string(),
                cells: vec![Span::raw(name.to_string())],
                faded: false,
            })
        };
        let mut list = FilterList::new(vec![Column::flex("Server")]);
        list.set_items(vec![
            ListItem::Group("Enabled here".to_string()),
            row("filesystem"),
            row("docs-search"),
            row("github"),
            ListItem::Group("Not enabled".to_string()),
            row("sqlite"),
            row("notes"),
            row("browser"),
        ]);
        list
    }

    fn lines(list: &mut FilterList) -> Vec<String> {
        let area = Rect::new(0, 0, 40, 10);
        let mut buf = Buffer::empty(area);
        FilterListView {
            list,
            theme: &Theme::fallback(true),
        }
        .render(area, &mut buf);
        (0..area.height)
            .map(|y| {
                let line: String = (0..area.width).map(|x| buf[(x, y)].symbol()).collect();
                line.trim_end().to_string()
            })
            .collect()
    }

    fn type_text(list: &mut FilterList, text: &str) {
        for c in text.chars() {
            let key = KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
            assert!(list.on_key(PopupKey::Text(key)));
        }
    }

    /// The row as it shows on screen, a double-width symbol taking the
    /// cell it hides as well.
    fn shown_row(buf: &Buffer, y: u16) -> String {
        let mut line = String::new();
        let mut x = 0;
        while x < buf.area.width {
            let symbol = buf[(x, y)].symbol();
            line.push_str(symbol);
            x += columns_of(symbol).max(1);
        }
        line.trim_end().to_string()
    }

    #[test]
    fn double_width_cells_stay_inside_their_columns() {
        let row = |cells: [&str; 3]| {
            ListItem::Row(ListRow {
                key: cells[0].to_string(),
                cells: cells.map(|cell| Span::raw(cell.to_string())).to_vec(),
                faded: false,
            })
        };
        let mut list = FilterList::new(vec![
            Column::fixed("Name", 5),
            Column::fixed("Size", 6).right_aligned(),
            Column::flex("Note"),
        ]);
        list.set_items(vec![
            row(["日本語テキスト", "数据库表", "ok"]),
            row(["a日本", "数据", "x"]),
            row(["aテスト", "表", "y"]),
        ]);
        let area = Rect::new(0, 0, 30, 4);
        let mut buf = Buffer::empty(area);
        FilterListView {
            list: &mut list,
            theme: &Theme::fallback(true),
        }
        .render(area, &mut buf);

        assert_eq!(
            (0..area.height)
                .map(|y| shown_row(&buf, y))
                .collect::<Vec<_>>(),
            [
                "  Name    Size Note",
                "▸ 日本…  数据… ok", // debris-exempt: the ellipsis marks a cut cell
                "  a日本   数据 x",
                "  aテ…      表 y", // debris-exempt: the ellipsis marks a cut cell
            ]
        );
        for y in 1..area.height {
            for x in [7, 14] {
                assert_eq!(buf[(x, y)].symbol(), " ", "column edge {x} on row {y}");
            }
        }
        assert_eq!(buf[(6, 1)].symbol(), "…"); // debris-exempt: the ellipsis marks a cut cell
        assert_eq!(buf[(13, 1)].symbol(), "…"); // debris-exempt: the ellipsis marks a cut cell
    }

    #[test]
    fn a_column_hidden_below_a_width_gives_its_room_to_the_flex_column() {
        let mut list = FilterList::new(vec![
            Column::flex("Name"),
            Column::fixed("Size", 4).hidden_below(30),
            Column::fixed("Note", 4),
        ]);
        list.set_items(vec![ListItem::Row(ListRow {
            key: "alpha".to_string(),
            cells: ["alpha", "1234", "ok"]
                .map(|cell| Span::raw(cell.to_string()))
                .to_vec(),
            faded: false,
        })]);
        let mut shown_at = |width: u16| {
            let area = Rect::new(0, 0, width, 2);
            let mut buf = Buffer::empty(area);
            FilterListView {
                list: &mut list,
                theme: &Theme::fallback(true),
            }
            .render(area, &mut buf);
            (0..area.height)
                .map(|y| shown_row(&buf, y))
                .collect::<Vec<_>>()
        };

        assert_eq!(
            shown_at(30),
            [
                "  Name              Size Note",
                "▸ alpha             1234 ok",
            ]
        );
        assert_eq!(
            shown_at(29),
            ["  Name                  Note", "▸ alpha                 ok"]
        );
    }

    #[test]
    fn a_styled_row_is_drawn_piece_by_piece_and_filtered_like_a_row() {
        use ratatui::style::Color;
        let mark = Style::new().fg(Color::Green);
        let name = Style::new().add_modifier(Modifier::BOLD);
        let tag = Style::new().fg(Color::Red);
        let mut list = FilterList::new(vec![
            Column::fixed("Name", 9),
            Column::flex("Tag").right_aligned(),
        ]);
        list.set_items(vec![
            ListItem::Group("Fruit".to_string()),
            ListItem::Styled(StyledRow {
                key: "crabapple".to_string(),
                cells: vec![
                    Line::from(vec![
                        Span::styled("* ", mark),
                        Span::styled("crabapple", name),
                    ]),
                    Line::from(Span::styled("ripe", tag)),
                ],
            }),
            ListItem::Row(ListRow {
                key: "pear".to_string(),
                cells: vec![Span::raw("pear"), Span::raw("hard")],
                faded: false,
            }),
        ]);
        let area = Rect::new(0, 0, 20, 4);
        let mut buf = Buffer::empty(area);
        FilterListView {
            list: &mut list,
            theme: &Theme::fallback(true),
        }
        .render(area, &mut buf);

        assert_eq!(
            (0..area.height)
                .map(|y| shown_row(&buf, y))
                .collect::<Vec<_>>(),
            [
                "  Name          Tag",
                "── Fruit ───────────", // debris-exempt: the rule is drawn
                "▸ * crabap…    ripe",  // debris-exempt: the ellipsis marks a cut cell
                "  pear         hard",
            ]
        );
        assert_eq!(buf[(2, 2)].fg, Color::Green);
        assert!(buf[(4, 2)].modifier.contains(Modifier::BOLD));
        assert!(
            buf[(10, 2)].modifier.contains(Modifier::BOLD),
            "the ellipsis"
        );
        assert_eq!(buf[(15, 2)].fg, Color::Red);
        assert_eq!(list.selected_key(), Some("crabapple"));

        assert!(list.on_key(PopupKey::Filter));
        type_text(&mut list, "pea");
        assert_eq!(list.selected_key(), Some("pear"));
    }

    #[test]
    fn a_compact_list_has_a_one_column_gutter_and_runs_to_its_right_edge() {
        let row = |cells: [&str; 2]| {
            ListItem::Row(ListRow {
                key: cells[0].to_string(),
                cells: cells.map(|cell| Span::raw(cell.to_string())).to_vec(),
                faded: false,
            })
        };
        let columns = || {
            vec![
                Column::flex("Name"),
                Column::fixed("Age", 4).right_aligned(),
            ]
        };
        let theme = Theme::fallback(false);
        assert_ne!(theme.your_turn.fg, theme.option_highlight.fg);
        let draw = |list: &mut FilterList| {
            list.set_items(vec![row(["alpha", "40m"]), row(["beta", "2h"])]);
            let area = Rect::new(0, 0, 20, 3);
            let mut buf = Buffer::empty(area);
            FilterListView {
                list,
                theme: &theme,
            }
            .render(area, &mut buf);
            buf
        };

        let buf = draw(&mut FilterList::new(columns()).compact());
        assert_eq!(
            (0..3).map(|y| shown_row(&buf, y)).collect::<Vec<_>>(),
            [
                " Name            Age",
                "▸alpha           40m", // debris-exempt: the cursor glyph is drawn
                " beta             2h"
            ]
        );
        assert_eq!(Some(buf[(0, 1)].fg), theme.your_turn.fg);

        let buf = draw(&mut FilterList::new(columns()));
        assert_eq!(
            (0..3).map(|y| shown_row(&buf, y)).collect::<Vec<_>>(),
            [
                "  Name          Age",
                "▸ alpha         40m", // debris-exempt: the cursor glyph is drawn
                "  beta           2h"
            ]
        );
        assert_eq!(Some(buf[(0, 1)].fg), theme.option_highlight.fg);
    }

    /// Each row's flex cell stops two blanks short of that row's own fit
    /// cell, runs on through an empty one, and a fit cell wider than half
    /// the list is cut there.
    #[test]
    fn a_fit_column_is_sized_to_each_rows_cell() {
        let row = |cells: [&str; 2]| {
            ListItem::Row(ListRow {
                key: cells[0].to_string(),
                cells: cells.map(|cell| Span::raw(cell.to_string())).to_vec(),
                faded: false,
            })
        };
        let mut list = FilterList::new(vec![Column::flex(""), Column::fit("")]).compact();
        list.set_items(vec![
            row(["a long label that is cut", "tag 1m"]),
            row(["a tag-less row runs past the tag cell", ""]),
            row(["short", "a tag wider than half the list"]),
        ]);
        let area = Rect::new(0, 0, 30, 3);
        let mut buf = Buffer::empty(area);
        FilterListView {
            list: &mut list,
            theme: &Theme::fallback(true),
        }
        .render(area, &mut buf);

        assert_eq!(
            (0..area.height)
                .map(|y| shown_row(&buf, y))
                .collect::<Vec<_>>(),
            [
                "▸a long label that is…  tag 1m", // debris-exempt: the cursor and the ellipsis are drawn
                " a tag-less row runs past the…", // debris-exempt: the ellipsis marks a cut cell
                " short        a tag wider tha…", // debris-exempt: the ellipsis marks a cut cell
            ]
        );
    }

    #[test]
    fn the_filter_ignores_control_and_alt_chords() {
        let mut list = servers();
        list.on_key(PopupKey::Filter);
        type_text(&mut list, "git");
        for modifiers in [KeyModifiers::CONTROL, KeyModifiers::ALT] {
            let chord = KeyEvent::new(KeyCode::Char('h'), modifiers);
            assert!(!list.on_key(PopupKey::Text(chord)));
        }
        assert_eq!(list.query, "git");
        assert_eq!(list.selected_key(), Some("github"));
    }

    #[test]
    fn the_filter_narrows_the_rows_and_highlights_the_first_match() {
        let mut list = servers();
        assert_eq!(list.selected_key(), Some("filesystem"));
        assert!(list.on_key(PopupKey::Filter));
        assert!(list.filtering());
        type_text(&mut list, "er");

        assert_eq!(list.selected_key(), Some("docs-search"));
        assert_eq!(
            lines(&mut list)[..6],
            [
                "/ er▏                             2 of 6",
                "  Server",
                "── Enabled here ────────────────────────",
                "▸ docs-search",
                "── Not enabled ─────────────────────────",
                "  browser",
            ]
        );

        assert!(list.on_key(PopupKey::Down));
        assert_eq!(list.selected_key(), Some("browser"));
        assert!(list.on_key(PopupKey::Esc));
        assert!(!list.filtering());
        assert_eq!(list.selected_key(), Some("filesystem"));
        assert_eq!(
            lines(&mut list)[1],
            "── Enabled here ────────────────────────"
        );
        assert!(!list.on_key(PopupKey::Esc));
    }

    /// Enter hands the keys back to the list and keeps the filter; a
    /// filter nothing matches says so.
    #[test]
    fn a_kept_filter_moves_through_its_matches_only() {
        let mut list = servers();
        list.on_key(PopupKey::Filter);
        type_text(&mut list, "zz");
        assert_eq!(list.selected_key(), None);
        assert_eq!(lines(&mut list)[2], "  No matches");

        let backspace = KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE);
        list.on_key(PopupKey::Text(backspace));
        list.on_key(PopupKey::Text(backspace));
        type_text(&mut list, "o");
        assert!(list.on_key(PopupKey::Enter));
        assert!(!list.filtering());
        assert!(!list.on_key(PopupKey::Text(backspace)));
        let first = list.selected_key().map(str::to_string);
        assert!(list.on_key(PopupKey::PageDown));
        assert_ne!(list.selected_key().map(str::to_string), first);
        assert_eq!(
            lines(&mut list)[0],
            "/ o                               3 of 6"
        );
    }

    #[test]
    fn a_reload_keeps_the_selection_on_its_row() {
        let row = |name: &str| {
            ListItem::Row(ListRow {
                key: name.to_string(),
                cells: vec![Span::raw(name.to_string())],
                faded: false,
            })
        };
        let mut list = servers();
        list.on_key(PopupKey::Down);
        list.on_key(PopupKey::Down);
        assert_eq!(list.selected_key(), Some("github"));

        list.set_items(vec![row("sqlite"), row("github"), row("filesystem")]);
        assert_eq!(list.selected_key(), Some("github"));

        list.set_items(vec![row("sqlite"), row("filesystem")]);
        assert_eq!(list.selected_key(), Some("sqlite"));

        list.set_items(vec![row("github"), row("sqlite"), row("filesystem")]);
        assert_eq!(list.selected_key(), Some("sqlite"));
    }

    /// A ranked list shows a filter's matches best first and drops the
    /// group headings; moving follows that order, and clearing the filter
    /// brings the groups back.
    #[test]
    fn a_ranked_filter_lists_the_best_match_first_without_groups() {
        let row = |name: &str| {
            ListItem::Row(ListRow {
                key: name.to_string(),
                cells: vec![Span::raw(name.to_string())],
                faded: false,
            })
        };
        let mut list = FilterList::new(vec![Column::flex("Model")]).ranked();
        list.set_items(vec![
            ListItem::Group("gemini".to_string()),
            row("gemini:fast-light-ash"),
            row("gemini:gemini-2.5-pro"),
            ListItem::Group("local".to_string()),
            row("local:flash"),
        ]);
        list.on_key(PopupKey::Filter);
        type_text(&mut list, "flash");

        assert_eq!(list.selected_key(), Some("local:flash"));
        assert_eq!(
            lines(&mut list)[..4],
            [
                "/ flash▏                          2 of 3",
                "  Model",
                "▸ local:flash",
                "  gemini:fast-light-ash",
            ]
        );
        assert!(list.on_key(PopupKey::Down));
        assert_eq!(list.selected_key(), Some("gemini:fast-light-ash"));
        assert!(list.on_key(PopupKey::Down));
        assert_eq!(list.selected_key(), Some("gemini:fast-light-ash"));

        assert!(list.on_key(PopupKey::Esc));
        assert_eq!(
            lines(&mut list)[1],
            "── gemini ──────────────────────────────"
        );
        assert_eq!(list.selected_key(), Some("gemini:fast-light-ash"));
    }
}
