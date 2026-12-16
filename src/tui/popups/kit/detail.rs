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
const OPEN_MARK: &str = "▾";
const CLOSED_MARK: &str = "▸";
const TRACK: &str = "│";
const THUMB: &str = "┃";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BannerKind {
    Ok,
    Warn,
    Error,
}

impl BannerKind {
    fn glyph(self) -> &'static str {
        match self {
            BannerKind::Ok => "✓",
            BannerKind::Warn => "⚠",
            BannerKind::Error => "✗",
        }
    }

    fn style(self, theme: &Theme) -> Style {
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
    /// A name and its value, the value wrapped beside the name.
    Field(String, String),
    /// Plain text, wrapped.
    Text(String),
    /// Styled text, cut at the edge.
    Line(Line<'static>),
}

#[derive(Debug, Clone)]
pub(crate) struct Section {
    heading: String,
    /// Shown at the right of the heading.
    right: Option<String>,
    collapsible: bool,
    open: bool,
    lines: Vec<DetailLine>,
}

impl Section {
    pub(crate) fn new(heading: impl Into<String>) -> Self {
        Self {
            heading: heading.into(),
            right: None,
            collapsible: false,
            open: true,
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

    pub(crate) fn field(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.lines
            .push(DetailLine::Field(name.into(), value.into()));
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
}

/// One row's detail: a header row that stays put, and under it the
/// subtitle, the banner and the sections, which scroll.
#[derive(Debug, Clone)]
pub(crate) struct DetailPane {
    title: String,
    status: Option<Span<'static>>,
    subtitle: Option<String>,
    banner: Option<Banner>,
    sections: Vec<Section>,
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
            status: None,
            subtitle: None,
            banner: None,
            sections: Vec::new(),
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

    fn toggle(&mut self) -> bool {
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

    /// Everything under the header row laid out `width` columns wide, and
    /// the row of each collapsible section's heading.
    fn lay_out(&self, width: u16, theme: &Theme) -> (Vec<Line<'static>>, Vec<(usize, usize)>) {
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
            lines.push(Line::default());
            if section.collapsible {
                headings.push((index, lines.len()));
            }
            lines.push(heading_line(section, width, theme));
            if !section.open {
                continue;
            }
            for line in &section.lines {
                match line {
                    DetailLine::Field(name, value) => {
                        lines.extend(field_lines(name, value, width, theme));
                    }
                    DetailLine::Text(text) => {
                        lines.extend(wrap(text, width).into_iter().map(Line::raw))
                    }
                    DetailLine::Line(line) => lines.push(line.clone()),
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
fn heading_line(section: &Section, width: usize, theme: &Theme) -> Line<'static> {
    let heading = if section.collapsible {
        let mark = if section.open { OPEN_MARK } else { CLOSED_MARK };
        format!("{mark} {}", section.heading)
    } else {
        section.heading.clone()
    };
    let heading = cut(&heading, width);
    let mut spans = vec![Span::styled(heading.clone(), theme.heading)];
    if let Some(right) = &section.right {
        let room = width.saturating_sub(heading.width());
        if right.width() < room {
            spans.push(Span::raw(" ".repeat(room - right.width())));
            spans.push(Span::styled(right.clone(), theme.faded));
        }
    }
    Line::from(spans)
}

fn field_lines(name: &str, value: &str, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let room = width.saturating_sub(FIELD_KEY_COLUMNS + 1);
    let mut lines = Vec::new();
    for (index, piece) in wrap(value, room).into_iter().enumerate() {
        let name = if index == 0 {
            cut(name, FIELD_KEY_COLUMNS)
        } else {
            String::new()
        };
        let pad = FIELD_KEY_COLUMNS + 1 - name.width();
        lines.push(Line::from(vec![
            Span::styled(name, theme.faded),
            Span::raw(" ".repeat(pad)),
            Span::raw(piece),
        ]));
    }
    lines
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
        draw_header(buf, Rect { width, ..area }, pane);
        let body = Rect {
            y: area.y + 1,
            width,
            height: area.height.saturating_sub(1 + actions_rows),
            ..area
        };
        let (lines, headings) = pane.lay_out(width, theme);
        let rows = usize::from(body.height);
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
                    y: body.bottom(),
                    height: actions_rows,
                    ..body
                },
                buf,
            );
        }
    }
}

/// The title in bold, and the status at the far edge when both fit.
fn draw_header(buf: &mut Buffer, area: Rect, pane: &DetailPane) {
    let width = usize::from(area.width);
    let title = cut(&pane.title, width);
    let title_style = Style::new().add_modifier(Modifier::BOLD);
    let (end, _) = buf.set_stringn(area.x, area.y, &title, width, title_style);
    if let Some(status) = &pane.status {
        let status_width = u16::try_from(status.width()).unwrap_or(u16::MAX);
        let status_x = area.right().saturating_sub(status_width);
        if status_x > end {
            buf.set_span(status_x, area.y, status, status_width);
        }
    }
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
}
