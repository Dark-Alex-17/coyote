//! The highlighted row's detail: scrolling, collapsible sections and a
//! banner.

use super::actions::{ActionList, ActionListView};
use crate::tui::notices::cut;
use crate::tui::popups::PopupKey;
use crate::tui::theme::Theme;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;
use unicode_width::UnicodeWidthStr;

/// Columns a field's name takes, then a blank before its value.
const FIELD_KEY_COLUMNS: usize = 14;
/// The same in a ruled pane, whose field names are short labels.
const RULED_FIELD_KEY_COLUMNS: usize = 10;
const OPEN_MARK: &str = "▾";
const CLOSED_MARK: &str = "▸";
const TRACK: &str = "│";
const THUMB: &str = "┃";
const TITLE_RULE: &str = "─"; // debris-exempt: the rule is drawn
const DASHED_RULE: &str = "┄"; // debris-exempt: the rule is drawn
/// Between the entries of a pane's footer.
const FOOTER_GAP: &str = "   ";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BannerKind {
    Ok,
    Warn,
    Error,
}

impl BannerKind {
    pub(crate) fn glyph(self) -> &'static str {
        match self {
            BannerKind::Ok => "✓",
            BannerKind::Warn => "⚠",
            BannerKind::Error => "✗",
        }
    }

    pub(crate) fn style(self, theme: &Theme) -> Style {
        let colour = match self {
            BannerKind::Ok => theme.thread_completed,
            BannerKind::Warn => theme.thread_running,
            BannerKind::Error => theme.thread_failed,
        };
        colour.add_modifier(Modifier::BOLD)
    }
}

/// A result or a warning at the top of the pane: its first paragraph in
/// the kind's colour after its glyph, the rest under it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Banner {
    pub(crate) kind: BannerKind,
    pub(crate) paragraphs: Vec<String>,
}

#[derive(Debug, Clone)]
enum DetailLine {
    /// A name and its value in its style, the value wrapped beside the name.
    Field(String, String, Style),
    /// A name and its value in several styles, cut at the edge.
    FieldLine(String, Line<'static>),
    /// Plain text, wrapped.
    Text(String),
    /// Styled text, cut at the edge.
    Line(Line<'static>),
    /// Text in one style, wrapped, each row led by the same span.
    Wrapped(Span<'static>, String, Style),
    /// Text in one style, wrapped after a mark and a space, its later rows
    /// indented to sit under the text.
    Bulleted(Span<'static>, String, Style),
    /// Styled text, wrapped after a lead, its later rows indented to sit
    /// under the text.
    Hanging(Span<'static>, Line<'static>),
    /// A dashed rule across the pane.
    Rule,
}

#[derive(Debug, Clone)]
pub(crate) struct Section {
    heading: String,
    /// Shown at the right of the heading.
    right: Option<String>,
    collapsible: bool,
    open: bool,
    /// Body rows the pane needs before it lays the section out.
    needs_rows: usize,
    lines: Vec<DetailLine>,
}

impl Section {
    pub(crate) fn new(heading: impl Into<String>) -> Self {
        Self {
            heading: heading.into(),
            right: None,
            collapsible: false,
            open: true,
            needs_rows: 0,
            lines: Vec::new(),
        }
    }

    /// A section that starts closed and opens on Enter or Space.
    pub(crate) fn collapsible(heading: impl Into<String>) -> Self {
        Self {
            collapsible: true,
            open: false,
            ..Self::new(heading)
        }
    }

    pub(crate) fn right(mut self, text: impl Into<String>) -> Self {
        self.right = Some(text.into());
        self
    }

    /// Leaves the section out while the pane's body is shorter than
    /// `rows`, so what follows it still shows in a short pane.
    pub(crate) fn needs_rows(mut self, rows: usize) -> Self {
        self.needs_rows = rows;
        self
    }

    pub(crate) fn field(self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.field_styled(name, value, Style::new())
    }

    pub(crate) fn field_styled(
        mut self,
        name: impl Into<String>,
        value: impl Into<String>,
        style: Style,
    ) -> Self {
        self.lines
            .push(DetailLine::Field(name.into(), value.into(), style));
        self
    }

    pub(crate) fn field_line(mut self, name: impl Into<String>, value: Line<'static>) -> Self {
        self.lines.push(DetailLine::FieldLine(name.into(), value));
        self
    }

    pub(crate) fn text(mut self, text: impl Into<String>) -> Self {
        self.lines.push(DetailLine::Text(text.into()));
        self
    }

    pub(crate) fn line(mut self, line: Line<'static>) -> Self {
        self.lines.push(DetailLine::Line(line));
        self
    }

    pub(crate) fn wrapped(
        mut self,
        lead: Span<'static>,
        text: impl Into<String>,
        style: Style,
    ) -> Self {
        self.lines
            .push(DetailLine::Wrapped(lead, text.into(), style));
        self
    }

    pub(crate) fn bulleted(
        mut self,
        mark: Span<'static>,
        text: impl Into<String>,
        style: Style,
    ) -> Self {
        self.lines
            .push(DetailLine::Bulleted(mark, text.into(), style));
        self
    }

    pub(crate) fn hanging_line(mut self, lead: Span<'static>, value: Line<'static>) -> Self {
        self.lines.push(DetailLine::Hanging(lead, value));
        self
    }

    pub(crate) fn rule(mut self) -> Self {
        self.lines.push(DetailLine::Rule);
        self
    }
}

/// One row's detail: a header row that stays put, and under it the
/// subtitle, the banner and the sections, which scroll.
#[derive(Debug, Clone)]
pub(crate) struct DetailPane {
    title: String,
    title_style: Style,
    status: Option<Span<'static>>,
    subtitle: Option<String>,
    banner: Option<Banner>,
    sections: Vec<Section>,
    /// Laid out as `ruled` describes.
    ruled: bool,
    /// Key hints held at the foot of the pane, each a key and what it does.
    footer: &'static [&'static str],
    /// Footer entries drawn ahead of `footer` only while the pane lacks the
    /// keys.
    footer_until_focused: &'static [&'static str],
    /// Whether the pane has the keys, which shows the focused section.
    focused: bool,
    /// The collapsible section Enter opens or closes.
    focus: Option<usize>,
    /// Set when Enter or Space opens the focused section, so the next
    /// frame scrolls its heading to the top.
    reveal: bool,
    top: usize,
    /// Rows of the last frame drawn, what a page step moves by.
    page: usize,
    /// The last frame's length, so a scroll never runs past the end
    /// before the next frame clamps it.
    last_total: usize,
    /// The row each collapsible section's heading was on in the last
    /// frame, by section.
    heading_rows: Vec<(usize, usize)>,
}

impl DetailPane {
    pub(crate) fn new(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            title_style: Style::new().add_modifier(Modifier::BOLD),
            status: None,
            subtitle: None,
            banner: None,
            sections: Vec::new(),
            ruled: false,
            footer: &[],
            footer_until_focused: &[],
            focused: false,
            focus: None,
            reveal: false,
            top: 0,
            page: 0,
            last_total: 0,
            heading_rows: Vec::new(),
        }
    }

    pub(crate) fn status(mut self, status: Span<'static>) -> Self {
        self.status = Some(status);
        self
    }

    pub(crate) fn title_style(mut self, style: Style) -> Self {
        self.title_style = style;
        self
    }

    /// Draws a rule under the title, in the accent while the pane has the
    /// keys, keeps a blank column at either side, stacks the sections with
    /// no blank row between them or heading row for an unnamed one, and
    /// gives field names less room.
    pub(crate) fn ruled(mut self) -> Self {
        self.ruled = true;
        self
    }

    /// Holds `entries`, each a key, a blank and what it does, under a
    /// dashed rule at the foot of the pane, where scrolling leaves them.
    /// The footer is drawn only while the first entry fits the pane's width;
    /// the rest follow in order until one does not fit, and it and those
    /// after it are left off.
    pub(crate) fn footer(mut self, entries: &'static [&'static str]) -> Self {
        self.footer = entries;
        self
    }

    /// Leads the footer with `entries` while the pane lacks the keys, for
    /// hints such as how to give it them.
    pub(crate) fn footer_until_focused(mut self, entries: &'static [&'static str]) -> Self {
        self.footer_until_focused = entries;
        self
    }

    fn footer_entries(&self) -> Vec<&'static str> {
        let leading = if self.focused {
            &[][..]
        } else {
            self.footer_until_focused
        };
        leading.iter().chain(self.footer).copied().collect()
    }

    pub(crate) fn subtitle(mut self, subtitle: impl Into<String>) -> Self {
        self.subtitle = Some(subtitle.into());
        self
    }

    pub(crate) fn section(mut self, section: Section) -> Self {
        if self.focus.is_none() && section.collapsible {
            self.focus = Some(self.sections.len());
        }
        self.sections.push(section);
        self
    }

    pub(crate) fn set_banner(&mut self, banner: Option<Banner>) {
        self.banner = banner;
    }

    pub(crate) fn set_focused(&mut self, focused: bool) {
        self.focused = focused;
    }

    /// The heading of the collapsible section Enter acts on, and whether
    /// it is open.
    pub(crate) fn focused_section(&self) -> Option<(&str, bool)> {
        let section = self.sections.get(self.focus?)?;
        Some((&section.heading, section.open))
    }

    /// Opens the sections `previous` had open and scrolls to where it was,
    /// for a pane built again for the same row; a pane whose sections are
    /// headed or folded otherwise starts over.
    ///
    /// The caller must pass a pane built for the same row: two rows whose
    /// panes share a shape would otherwise share their folds and scroll.
    pub(crate) fn resume_from(&mut self, previous: &DetailPane) {
        let same_shape = previous.sections.len() == self.sections.len()
            && self
                .sections
                .iter()
                .zip(&previous.sections)
                .all(|(section, before)| {
                    section.heading == before.heading && section.collapsible == before.collapsible
                });
        if !same_shape {
            return;
        }
        for (section, before) in self.sections.iter_mut().zip(&previous.sections) {
            section.open = before.open;
        }
        self.focus = previous.focus;
        self.reveal = previous.reveal;
        self.top = previous.top;
        self.page = previous.page;
        self.last_total = previous.last_total;
        self.heading_rows.clone_from(&previous.heading_rows);
    }

    /// Up and Down step between the collapsible sections, scrolling
    /// instead while the next one is out of view; the page keys scroll;
    /// Enter and Space open or close the focused section.
    pub(crate) fn on_key(&mut self, key: PopupKey) -> bool {
        match key {
            PopupKey::Down => self.step_down(),
            PopupKey::Up => self.step_up(),
            PopupKey::PageDown => self.scroll(self.page_step()),
            PopupKey::PageUp => self.scroll(-self.page_step()),
            PopupKey::Enter | PopupKey::Space => return self.toggle(),
            _ => return false,
        }
        true
    }

    /// Opens or closes the focused collapsible section.
    pub(crate) fn toggle(&mut self) -> bool {
        let Some(section) = self.focus.and_then(|index| self.sections.get_mut(index)) else {
            return false;
        };
        section.open = !section.open;
        self.reveal = section.open;
        true
    }

    fn step_down(&mut self) {
        let next = self.focus.and_then(|focus| {
            (focus + 1..self.sections.len()).find(|&index| self.sections[index].collapsible)
        });
        match next {
            Some(index)
                if self
                    .heading_row(index)
                    .is_none_or(|row| row < self.top + self.page) =>
            {
                self.focus = Some(index);
            }
            _ => self.scroll(1),
        }
    }

    fn step_up(&mut self) {
        let previous = self.focus.and_then(|focus| {
            (0..focus)
                .rev()
                .find(|&index| self.sections[index].collapsible)
        });
        match previous {
            Some(index) if self.heading_row(index).is_none_or(|row| row >= self.top) => {
                self.focus = Some(index);
            }
            _ => self.scroll(-1),
        }
    }

    fn heading_row(&self, section: usize) -> Option<usize> {
        self.heading_rows
            .iter()
            .find(|(index, _)| *index == section)
            .map(|(_, row)| *row)
    }

    fn page_step(&self) -> isize {
        isize::try_from(self.page.saturating_sub(1).max(1)).unwrap_or(isize::MAX)
    }

    fn scroll(&mut self, delta: isize) {
        self.top = self.top.saturating_add_signed(delta).min(self.bottom());
    }

    /// The highest `top` that still fills the last frame; before any
    /// frame there is no bound yet.
    fn bottom(&self) -> usize {
        if self.page == 0 {
            return usize::MAX;
        }
        self.last_total.saturating_sub(self.page)
    }

    /// Everything under the header row laid out `width` columns wide for a
    /// body `rows` tall, and the row of each collapsible section's heading.
    fn lay_out(
        &self,
        width: u16,
        rows: usize,
        theme: &Theme,
    ) -> (Vec<Line<'static>>, Vec<(usize, usize)>) {
        let width = usize::from(width);
        let mut lines = Vec::new();
        let mut headings = Vec::new();
        if let Some(subtitle) = &self.subtitle {
            lines.extend(
                wrap(subtitle, width)
                    .into_iter()
                    .map(|piece| Line::styled(piece, theme.faded)),
            );
        }
        if let Some(banner) = &self.banner {
            let banner = banner_lines(banner, width, theme);
            if !banner.is_empty() {
                lines.push(Line::default());
                lines.extend(banner);
            }
        }
        for (index, section) in self.sections.iter().enumerate() {
            if rows < section.needs_rows {
                continue;
            }
            if !self.ruled {
                lines.push(Line::default());
            }
            if section.collapsible {
                headings.push((index, lines.len()));
            }
            if !self.ruled || section.collapsible || !section.heading.is_empty() {
                let style = if self.ruled {
                    theme.faded.add_modifier(Modifier::BOLD)
                } else {
                    theme.heading
                };
                lines.push(heading_line(section, width, style, theme));
            }
            if !section.open {
                continue;
            }
            let name_columns = if self.ruled {
                RULED_FIELD_KEY_COLUMNS
            } else {
                FIELD_KEY_COLUMNS
            };
            for line in &section.lines {
                match line {
                    DetailLine::Field(name, value, style) => {
                        lines.extend(field_lines(name, value, *style, name_columns, width, theme));
                    }
                    DetailLine::FieldLine(name, value) => {
                        let mut line = field_name(name, name_columns, theme);
                        line.spans.extend(value.spans.iter().cloned());
                        lines.push(line);
                    }
                    DetailLine::Text(text) => {
                        lines.extend(wrap(text, width).into_iter().map(Line::raw))
                    }
                    DetailLine::Line(line) => lines.push(line.clone()),
                    DetailLine::Wrapped(lead, text, style) => lines.extend(
                        wrap(text, width.saturating_sub(lead.width()))
                            .into_iter()
                            .map(|piece| {
                                Line::from(vec![lead.clone(), Span::styled(piece, *style)])
                            }),
                    ),
                    DetailLine::Bulleted(mark, text, style) => {
                        let indent = mark.width() + 1;
                        lines.extend(
                            wrap(text, width.saturating_sub(indent))
                                .into_iter()
                                .enumerate()
                                .map(|(row, piece)| {
                                    let lead = if row == 0 {
                                        vec![mark.clone(), Span::raw(" ")]
                                    } else {
                                        vec![Span::raw(" ".repeat(indent))]
                                    };
                                    Line::from([lead, vec![Span::styled(piece, *style)]].concat())
                                }),
                        );
                    }
                    DetailLine::Hanging(lead, value) => {
                        let indent = lead.width();
                        lines.extend(
                            wrap_spans(value, width.saturating_sub(indent))
                                .into_iter()
                                .enumerate()
                                .map(|(row, spans)| {
                                    let lead = if row == 0 {
                                        lead.clone()
                                    } else {
                                        Span::raw(" ".repeat(indent))
                                    };
                                    Line::from([vec![lead], spans].concat())
                                }),
                        );
                    }
                    DetailLine::Rule => {
                        lines.push(Line::styled(DASHED_RULE.repeat(width), theme.separator));
                    }
                }
            }
        }
        (lines, headings)
    }
}

fn wrap(text: &str, width: usize) -> Vec<String> {
    textwrap::wrap(text, width.max(1))
        .into_iter()
        .map(|piece| piece.into_owned())
        .collect()
}

/// `line` wrapped as `wrap` wraps its text, each row keeping the styles of
/// the spans its text came from.
fn wrap_spans(line: &Line<'static>, width: usize) -> Vec<Vec<Span<'static>>> {
    let text: String = line
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    let mut ends = Vec::new();
    let mut end = 0;
    for span in &line.spans {
        end += span.content.len();
        ends.push((end, span.style));
    }
    let mut cursor = 0;
    wrap(&text, width)
        .into_iter()
        .map(|piece| {
            let start = cursor + text[cursor..].find(&piece).unwrap_or(0);
            let stop = start + piece.len();
            cursor = stop;
            let mut from = start;
            let mut spans = Vec::new();
            for &(end, style) in &ends {
                if end <= from {
                    continue;
                }
                let to = end.min(stop);
                if to <= from {
                    break;
                }
                spans.push(Span::styled(text[from..to].to_string(), style));
                from = to;
            }
            spans
        })
        .collect()
}

fn banner_lines(banner: &Banner, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let style = banner.kind.style(theme);
    let mut lines = Vec::new();
    for (index, paragraph) in banner.paragraphs.iter().enumerate() {
        let text_style = if index == 0 { style } else { Style::new() };
        for piece in wrap(paragraph, width.saturating_sub(2)) {
            let lead = if lines.is_empty() {
                format!("{} ", banner.kind.glyph())
            } else {
                "  ".to_string()
            };
            lines.push(Line::from(vec![
                Span::styled(lead, style),
                Span::styled(piece, text_style),
            ]));
        }
    }
    lines
}

/// The heading, led by its open or closed mark when it folds, with its
/// right-hand text at the far edge when both fit.
fn heading_line(section: &Section, width: usize, style: Style, theme: &Theme) -> Line<'static> {
    let heading = if section.collapsible {
        let mark = if section.open { OPEN_MARK } else { CLOSED_MARK };
        format!("{mark} {}", section.heading)
    } else {
        section.heading.clone()
    };
    let heading = cut(&heading, width);
    let mut spans = vec![Span::styled(heading.clone(), style)];
    if let Some(right) = &section.right {
        let room = width.saturating_sub(heading.width());
        if right.width() < room {
            spans.push(Span::raw(" ".repeat(room - right.width())));
            spans.push(Span::styled(right.clone(), theme.faded));
        }
    }
    Line::from(spans)
}

fn field_lines(
    name: &str,
    value: &str,
    style: Style,
    name_columns: usize,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let room = width.saturating_sub(name_columns + 1);
    let mut lines = Vec::new();
    for (index, piece) in wrap(value, room).into_iter().enumerate() {
        let mut line = field_name(if index == 0 { name } else { "" }, name_columns, theme);
        line.spans.push(Span::styled(piece, style));
        lines.push(line);
    }
    lines
}

/// A field's name, faded and padded to where its value starts.
fn field_name(name: &str, name_columns: usize, theme: &Theme) -> Line<'static> {
    let name = cut(name, name_columns);
    let pad = name_columns + 1 - name.width();
    Line::from(vec![
        Span::styled(name, theme.faded),
        Span::raw(" ".repeat(pad)),
    ])
}

/// The pane in its area, whose last column is kept for the scroll bar,
/// with the row's actions, if any, at the bottom.
pub(crate) struct DetailView<'a> {
    pub(crate) pane: &'a mut DetailPane,
    pub(crate) actions: Option<&'a ActionList>,
    pub(crate) theme: &'a Theme,
}

impl Widget for DetailView<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let area = area.intersection(*buf.area());
        if area.width < 2 || area.is_empty() {
            return;
        }
        let pane = self.pane;
        let theme = self.theme;
        let width = area.width - 1;
        let actions_rows = self
            .actions
            .map_or(0, |actions| actions.height(width))
            .min(area.height.saturating_sub(2));
        let content = if pane.ruled {
            Rect {
                x: area.x + 1,
                width: width.saturating_sub(2),
                ..area
            }
        } else {
            Rect { width, ..area }
        };
        draw_header(buf, content, pane);
        let mut header_rows = 1;
        if pane.ruled && area.height > 1 {
            let style = if pane.focused {
                theme.your_turn
            } else {
                theme.separator
            };
            let rule = TITLE_RULE.repeat(usize::from(area.width));
            buf.set_string(area.x, area.y + 1, rule, style);
            header_rows = 2;
        }
        let footer = pane.footer_entries();
        let footer_fits = footer
            .first()
            .is_some_and(|entry| entry.width() <= usize::from(content.width));
        let footer_rows = if footer_fits && area.height > header_rows + actions_rows + 2 {
            2
        } else {
            0
        };
        let body = Rect {
            y: area.y + header_rows,
            height: area
                .height
                .saturating_sub(header_rows + actions_rows + footer_rows),
            ..content
        };
        if footer_rows > 0 {
            draw_footer(buf, body, &footer, theme);
        }
        let rows = usize::from(body.height);
        let (lines, headings) = pane.lay_out(content.width, rows, theme);
        pane.page = rows;
        pane.last_total = lines.len();
        pane.heading_rows = headings;
        if std::mem::take(&mut pane.reveal)
            && let Some(row) = pane.focus.and_then(|focus| pane.heading_row(focus))
        {
            pane.top = row;
        }
        pane.top = pane.top.min(pane.bottom());
        if body.height == 0 {
            return;
        }
        let focused_row = pane
            .focus
            .filter(|_| pane.focused)
            .and_then(|focus| pane.heading_row(focus));
        for (y, (row, line)) in (body.y..).zip(lines.iter().enumerate().skip(pane.top).take(rows)) {
            if focused_row == Some(row) {
                buf.set_style(
                    Rect {
                        y,
                        height: 1,
                        ..body
                    },
                    theme.selection,
                );
            }
            buf.set_line(body.x, y, line, body.width);
        }
        if lines.len() > rows {
            draw_scroll_bar(buf, area.right() - 1, body, pane.top, lines.len(), theme);
        }
        if let Some(actions) = self.actions {
            ActionListView { actions, theme }.render(
                Rect {
                    y: body.bottom() + footer_rows,
                    height: actions_rows,
                    ..body
                },
                buf,
            );
        }
    }
}

/// The title in its style, and the status at the far edge when both fit.
fn draw_header(buf: &mut Buffer, area: Rect, pane: &DetailPane) {
    let width = usize::from(area.width);
    let title = cut(&pane.title, width);
    let (end, _) = buf.set_stringn(area.x, area.y, &title, width, pane.title_style);
    if let Some(status) = &pane.status {
        let status_width = u16::try_from(status.width()).unwrap_or(u16::MAX);
        let status_x = area.right().saturating_sub(status_width);
        if status_x > end {
            buf.set_span(status_x, area.y, status, status_width);
        }
    }
}

/// A dashed rule on the row under `body`, then the footer's entries, each
/// key in the accent and what it does faded, as many as fit whole.
fn draw_footer(buf: &mut Buffer, body: Rect, entries: &[&str], theme: &Theme) {
    let width = usize::from(body.width);
    let y = body.bottom();
    buf.set_string(body.x, y, DASHED_RULE.repeat(width), theme.separator);
    let mut spans = Vec::new();
    let mut used = 0;
    for entry in entries {
        let gap = if spans.is_empty() { "" } else { FOOTER_GAP };
        if used + gap.width() + entry.width() > width {
            break;
        }
        used += gap.width() + entry.width();
        let (key, label) = entry.split_at(entry.find(' ').unwrap_or(entry.len()));
        spans.push(Span::raw(gap));
        spans.push(Span::styled(
            key.to_string(),
            theme.your_turn.add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled(label.to_string(), theme.faded));
    }
    buf.set_line(body.x, y + 1, &Line::from(spans), body.width);
}

/// A track down the body's rows with a thumb as tall, and as far down,
/// as the part of `total` rows in view from `top`.
fn draw_scroll_bar(buf: &mut Buffer, x: u16, body: Rect, top: usize, total: usize, theme: &Theme) {
    let rows = usize::from(body.height);
    let thumb = (rows * rows / total).max(1);
    let thumb_top = (top * (rows - thumb) / (total - rows).max(1)).min(rows - thumb);
    for (index, y) in (body.top()..body.bottom()).enumerate() {
        let (symbol, style) = if (thumb_top..thumb_top + thumb).contains(&index) {
            (THUMB, theme.option_highlight)
        } else {
            (TRACK, theme.faded)
        };
        buf.set_string(x, y, symbol, style);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::popups::kit::actions::Action;

    fn pane() -> DetailPane {
        let long = (1..=10).fold(Section::collapsible("Tools (10)"), |section, n| {
            section.text(format!("tool_{n}"))
        });
        DetailPane::new("filesystem")
            .status(Span::raw("● running"))
            .subtitle("stdio · user config")
            .section(Section::new("Server").field("command", "mcp-fs --root ~/notes"))
            .section(long)
            .section(Section::collapsible("Prompts (2)").text("summarise"))
    }

    fn lines(pane: &mut DetailPane, height: u16) -> Vec<String> {
        let area = Rect::new(0, 0, 32, height);
        let mut buf = Buffer::empty(area);
        DetailView {
            pane,
            actions: None,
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

    #[test]
    fn a_short_detail_shows_whole_without_a_scroll_bar() {
        let mut pane = pane();
        assert_eq!(
            lines(&mut pane, 12),
            [
                "filesystem            ● running",
                "stdio · user config",
                "",
                "Server",
                "command        mcp-fs --root ~/",
                "               notes",
                "",
                "▸ Tools (10)",
                "",
                "▸ Prompts (2)",
                "",
                "",
            ]
        );
    }

    /// Down scrolls while the next heading is out of view, then moves to
    /// it; Enter opens and closes the focused section, and an opened
    /// section scrolls to the top as far as the end allows.
    #[test]
    fn the_keys_open_sections_and_scroll_to_the_next_one() {
        let mut pane = pane();
        pane.set_focused(true);
        lines(&mut pane, 8);
        assert_eq!(pane.focused_section(), Some(("Tools (10)", false)));
        assert!(pane.on_key(PopupKey::Enter));
        assert_eq!(pane.focused_section(), Some(("Tools (10)", true)));
        let opened = lines(&mut pane, 8);
        assert_eq!(opened[1], "▾ Tools (10)                   │");
        assert_eq!(opened[3], "tool_2                         ┃");

        for _ in 0..7 {
            assert!(pane.on_key(PopupKey::Down));
        }
        let scrolled = lines(&mut pane, 8);
        assert_eq!(scrolled[7], "▸ Prompts (2)                  ┃");
        assert_eq!(scrolled[1], "tool_6                         │");
        assert!(pane.on_key(PopupKey::Enter));
        assert_eq!(lines(&mut pane, 8)[6], "▾ Prompts (2)                  ┃");

        assert!(pane.on_key(PopupKey::PageUp));
        assert!(pane.on_key(PopupKey::PageUp));
        assert!(pane.on_key(PopupKey::Up));
        assert!(pane.on_key(PopupKey::Enter));
        let closed = lines(&mut pane, 8);
        assert!(
            closed.iter().any(|line| line.starts_with("▸ Tools (10)")),
            "{closed:#?}"
        );
        assert!(!pane.on_key(PopupKey::Left));
    }

    #[test]
    fn a_pane_with_actions_keeps_a_body_row_in_a_short_box() {
        let actions = ActionList::new(
            ["a", "b", "c", "d", "e", "f", "g"]
                .into_iter()
                .map(|key| Action::new(key, "act"))
                .collect(),
        );
        for height in 1..=4 {
            let area = Rect::new(0, 0, 32, height);
            let mut buf = Buffer::empty(area);
            let mut pane = pane();
            DetailView {
                pane: &mut pane,
                actions: Some(&actions),
                theme: &Theme::fallback(true),
            }
            .render(area, &mut buf);
            let first: String = (0..area.width).map(|x| buf[(x, 0)].symbol()).collect();
            assert!(first.starts_with("filesystem"), "{first}");
            if height > 1 {
                let second: String = (0..area.width).map(|x| buf[(x, 1)].symbol()).collect();
                assert!(second.starts_with("stdio"), "{second}");
            }
        }
    }

    #[test]
    fn a_banner_leads_with_its_glyph_and_hangs_its_paragraphs() {
        let mut pane = DetailPane::new("sqlite");
        pane.set_banner(Some(Banner {
            kind: BannerKind::Error,
            paragraphs: vec![
                "MCP server 'sqlite' needs a secret that is not in the vault.".to_string(),
                "Press v to add it.".to_string(),
            ],
        }));
        assert_eq!(
            lines(&mut pane, 7)[..6],
            [
                "sqlite",
                "",
                "✗ MCP server 'sqlite' needs",
                "  a secret that is not in the",
                "  vault.",
                "  Press v to add it.",
            ]
        );
    }

    #[test]
    fn a_banner_without_paragraphs_takes_no_row() {
        let mut pane = DetailPane::new("sqlite").section(Section::new("Server"));
        pane.set_banner(Some(Banner {
            kind: BannerKind::Ok,
            paragraphs: Vec::new(),
        }));
        assert_eq!(lines(&mut pane, 4)[..3], ["sqlite", "", "Server"]);
    }

    #[test]
    fn wrapped_text_repeats_its_lead_on_every_row_it_wraps_to() {
        let mut pane = DetailPane::new("note").section(Section::new("Said").wrapped(
            Span::raw("> "),
            "the quick brown fox jumps over the lazy dog",
            Style::new(),
        ));
        assert_eq!(
            lines(&mut pane, 7)[3..6],
            ["> the quick brown fox jumps", "> over the lazy dog", ""]
        );
    }

    #[test]
    fn bulleted_text_hangs_its_later_rows_under_the_text() {
        let mut pane = DetailPane::new("note").section(Section::new("Said").bulleted(
            Span::raw("•"),
            "the quick brown fox jumps over the lazy dog",
            Style::new(),
        ));
        assert_eq!(
            lines(&mut pane, 7)[3..6],
            ["• the quick brown fox jumps", "  over the lazy dog", ""]
        );
    }

    #[test]
    fn a_hanging_line_keeps_its_styles_and_hangs_its_later_rows_under_the_text() {
        let bold = Style::new().add_modifier(Modifier::BOLD);
        let value = Line::from(vec![
            Span::styled("On", bold),
            Span::raw(" the quick brown fox jumps over the lazy dog"),
        ]);
        let mut pane = DetailPane::new("note")
            .section(Section::new("Said").hanging_line(Span::raw("Name  "), value));
        assert_eq!(
            lines(&mut pane, 7)[3..6],
            [
                "Name  On the quick brown fox",
                "      jumps over the lazy dog",
                ""
            ]
        );
        let buf = coloured(&mut pane, Rect::new(0, 0, 32, 7));
        assert!(buf[(6, 3)].modifier.contains(Modifier::BOLD));
        assert!(!buf[(9, 3)].modifier.contains(Modifier::BOLD));
    }

    fn coloured(pane: &mut DetailPane, area: Rect) -> Buffer {
        let mut buf = Buffer::empty(area);
        DetailView {
            pane,
            actions: None,
            theme: &Theme::fallback(false),
        }
        .render(area, &mut buf);
        buf
    }

    #[test]
    fn each_banner_kind_takes_its_glyph_and_colour() {
        let theme = Theme::fallback(false);
        let kinds = [
            (BannerKind::Ok, "✓", theme.thread_completed),
            (BannerKind::Warn, "⚠", theme.thread_running),
            (BannerKind::Error, "✗", theme.thread_failed),
        ];
        for (kind, glyph, style) in kinds {
            let mut pane = DetailPane::new("sqlite");
            pane.set_banner(Some(Banner {
                kind,
                paragraphs: vec!["Connected.".to_string()],
            }));
            let buf = coloured(&mut pane, Rect::new(0, 0, 32, 4));
            for x in [0, 2] {
                let cell = &buf[(x, 2)];
                assert_eq!(cell.fg, style.fg.unwrap(), "{kind:?} column {x}");
                assert!(
                    cell.modifier.contains(Modifier::BOLD),
                    "{kind:?} column {x}"
                );
            }
            assert_eq!(buf[(0, 2)].symbol(), glyph);
        }
        assert_ne!(theme.thread_completed.fg, theme.thread_running.fg);
        assert_ne!(theme.thread_running.fg, theme.thread_failed.fg);
        assert_ne!(theme.thread_completed.fg, theme.thread_failed.fg);
    }

    #[test]
    fn the_focused_heading_takes_the_selection_only_while_the_pane_is_focused() {
        let theme = Theme::fallback(false);
        let area = Rect::new(0, 0, 32, 12);
        let heading_y = 7;
        let mut pane = pane();
        pane.set_focused(true);
        let focused = coloured(&mut pane, area);
        assert_eq!(focused[(0, heading_y)].symbol(), "▸");
        for x in [0, 20] {
            assert_eq!(focused[(x, heading_y)].bg, theme.selection.bg.unwrap());
        }
        assert_ne!(focused[(0, heading_y + 2)].bg, theme.selection.bg.unwrap());

        pane.set_focused(false);
        let unfocused = coloured(&mut pane, area);
        for x in [0, 20] {
            assert_ne!(unfocused[(x, heading_y)].bg, theme.selection.bg.unwrap());
        }
    }

    fn ruled() -> DetailPane {
        DetailPane::new("note")
            .status(Span::raw("now"))
            .ruled()
            .section(Section::new("").field("From", "ana"))
            .section(Section::collapsible("More").text("hidden"))
            .section(Section::new("").rule().text("said"))
    }

    #[test]
    fn a_ruled_pane_rules_its_title_and_stacks_its_sections_in_a_margin() {
        let mut pane = ruled();
        assert_eq!(
            lines(&mut pane, 8)[..6],
            [
                format!("{:<27}now", " note"),
                "─".repeat(32),
                " From       ana".to_string(),
                " ▸ More".to_string(),
                format!(" {}", "┄".repeat(29)),
                " said".to_string(),
            ]
        );
    }

    #[test]
    fn the_rule_under_a_ruled_title_takes_the_accent_while_the_pane_has_the_keys() {
        let theme = Theme::fallback(false);
        let area = Rect::new(0, 0, 32, 8);
        let mut pane = ruled();
        assert_eq!(
            coloured(&mut pane, area)[(5, 1)].fg,
            theme.separator.fg.unwrap()
        );
        pane.set_focused(true);
        assert_eq!(
            coloured(&mut pane, area)[(5, 1)].fg,
            theme.your_turn.fg.unwrap()
        );
    }

    #[test]
    fn a_footer_stays_at_the_foot_under_a_dashed_rule_with_whole_entries() {
        let theme = Theme::fallback(false);
        let body = (1..=12).fold(Section::new("Body"), |section, n| {
            section.text(format!("line {n}"))
        });
        let mut pane = DetailPane::new("note")
            .footer(&["Enter open", "d details"])
            .section(body);
        let rows = lines(&mut pane, 8);
        assert_eq!(rows[6], "┄".repeat(31));
        assert_eq!(rows[7], "Enter open   d details");
        assert!(pane.on_key(PopupKey::PageDown));
        assert_eq!(lines(&mut pane, 8)[7], "Enter open   d details");

        let buf = coloured(&mut pane, Rect::new(0, 0, 16, 8));
        let footer: String = (0..16).map(|x| buf[(x, 7)].symbol()).collect();
        assert_eq!(footer.trim_end(), "Enter open");
        assert_eq!(buf[(0, 7)].fg, theme.your_turn.fg.unwrap());
        assert_eq!(buf[(6, 7)].fg, theme.faded.fg.unwrap());
    }

    #[test]
    fn styled_fields_and_the_title_take_the_styles_they_are_given() {
        let theme = Theme::fallback(false);
        let mut pane = DetailPane::new("note")
            .title_style(theme.thread_running)
            .section(
                Section::new("Who")
                    .field_styled("status", "waiting", theme.thread_completed)
                    .field_line(
                        "from",
                        Line::from(vec![
                            Span::styled("ana", theme.your_turn),
                            Span::styled(" here", theme.faded),
                        ]),
                    ),
            );
        let buf = coloured(&mut pane, Rect::new(0, 0, 32, 6));
        assert_eq!(buf[(0, 0)].fg, theme.thread_running.fg.unwrap());
        let value = u16::try_from(FIELD_KEY_COLUMNS + 1).unwrap();
        assert_eq!(buf[(value, 3)].fg, theme.thread_completed.fg.unwrap());
        assert_eq!(buf[(value, 4)].fg, theme.your_turn.fg.unwrap());
        assert_eq!(buf[(value + 4, 4)].fg, theme.faded.fg.unwrap());
    }

    /// A pane built again for the same row opens what was open and
    /// scrolls to where the last one was; one shaped otherwise starts over.
    #[test]
    fn a_rebuilt_pane_resumes_where_the_last_one_was() {
        let mut first = pane();
        lines(&mut first, 8);
        assert!(first.toggle());
        lines(&mut first, 8);
        assert!(first.on_key(PopupKey::PageDown));
        let shown = lines(&mut first, 8);

        let mut again = pane();
        again.resume_from(&first);
        assert_eq!(again.focused_section(), Some(("Tools (10)", true)));
        assert_eq!(lines(&mut again, 8), shown);

        let mut other = DetailPane::new("filesystem").section(Section::collapsible("Tools (10)"));
        other.resume_from(&first);
        assert_eq!(other.focused_section(), Some(("Tools (10)", false)));
    }

    #[test]
    fn a_pane_with_as_many_sections_headed_otherwise_starts_over() {
        let mut first = pane();
        lines(&mut first, 8);
        assert!(first.toggle());
        lines(&mut first, 8);
        assert!(first.on_key(PopupKey::PageDown));
        lines(&mut first, 8);

        let mut other = DetailPane::new("filesystem")
            .section(Section::new("Server"))
            .section(Section::collapsible("Resources (10)"))
            .section(Section::collapsible("Prompts (2)"));
        other.resume_from(&first);
        assert_eq!(other.focused_section(), Some(("Resources (10)", false)));
        assert_eq!(other.top, 0);
        assert!(
            other
                .sections
                .iter()
                .all(|section| !section.collapsible || !section.open)
        );
    }

    #[test]
    fn footer_entries_until_focused_lead_the_footer_only_while_unfocused() {
        let mut pane = DetailPane::new("note")
            .footer(&["d details"])
            .footer_until_focused(&["Enter focus"])
            .section(Section::new("Body").text("line"));
        assert_eq!(lines(&mut pane, 6)[5], "Enter focus   d details");
        pane.set_focused(true);
        assert_eq!(lines(&mut pane, 6)[5], "d details");
    }

    #[test]
    fn a_footer_with_no_room_leaves_its_rows_to_the_body() {
        let footed = |entries: &'static [&'static str], rows: usize| {
            DetailPane::new("note").ruled().footer(entries).section(
                (1..=rows).fold(Section::new(""), |section, n| {
                    section.text(format!("line {n}"))
                }),
            )
        };
        let mut short = footed(&["Enter open"], 2);
        assert_eq!(lines(&mut short, 4)[2..], [" line 1", " line 2"]);

        let mut wide = footed(&["Enter open and read every word of it in full"], 4);
        assert_eq!(
            lines(&mut wide, 6)[2..],
            [" line 1", " line 2", " line 3", " line 4"]
        );

        let mut roomy = footed(&["Enter open"], 1);
        assert_eq!(
            lines(&mut roomy, 5)[2..],
            [
                " line 1".to_string(),
                format!(" {}", "┄".repeat(29)),
                " Enter open".to_string(),
            ]
        );
    }

    #[test]
    fn a_section_that_needs_rows_is_left_out_of_a_shorter_body() {
        let pane = || {
            DetailPane::new("note")
                .ruled()
                .section(Section::new("").field("From", "ana"))
                .section(Section::new("").field("To", "bo").needs_rows(4))
                .section(Section::new("").text("said"))
        };
        assert_eq!(
            lines(&mut pane(), 6)[2..],
            [" From       ana", " To         bo", " said", ""]
        );
        assert_eq!(lines(&mut pane(), 5)[2..], [" From       ana", " said", ""]);
    }
}
