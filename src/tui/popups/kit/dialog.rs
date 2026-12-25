//! A confirmation asked over a pop-up.

use super::frame::{HintLadder, hint_line};
use crate::tui::help::MARGIN;
use crate::tui::new_field;
use crate::tui::notices::cut;
use crate::tui::popups::PopupKey;
use crate::tui::theme::Theme;
use crate::tui::thread_tree::window_start;
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::Span;
use ratatui::widgets::{Block, Clear, Widget};
use ratatui_textarea::TextArea;
use unicode_width::UnicodeWidthStr;

const SELECTED_MARK: &str = "▸";
const CUT_MARK: &str = "…"; // debris-exempt: the glyph marks a body cut short
const RULE: &str = "┄"; // debris-exempt: the glyph draws the preview's rules
const CURSOR: &str = "▏"; // debris-exempt: the glyph is the typed field's cursor
const TYPE_LABEL: &str = "Type ";
/// The blanks between the token and the field typed into.
const FIELD_GAP: u16 = 3;
const WIDTH: u16 = 64;
/// A dialog with a preview section or a typed confirmation, which carry
/// longer lines.
const WIDE_WIDTH: u16 = 78;
/// The borders and a blank inside each of them.
const CHROME: u16 = 4;
/// Where an option's detail starts, under its label past the number.
const DETAIL_INDENT: &str = "    ";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DialogOption {
    pub(crate) label: String,
    pub(crate) danger: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DialogAnswer {
    /// The option at this index, in the order given.
    Chose(usize),
    Dismissed,
}

/// What an action would do, shown under a heading between two rules.
#[derive(Debug, Clone)]
struct Preview {
    heading: String,
    lines: Vec<String>,
}

impl Preview {
    /// A rule, the heading, the lines wrapped `width` columns wide and a
    /// rule, in at most `room` rows: the lines are cut, the last shown
    /// ending in a mark, and with no room for the rules and the heading
    /// the section is left out.
    fn rows(&self, width: u16, room: usize) -> Vec<Row<'static>> {
        if room < 3 {
            return Vec::new();
        }
        let mut lines = wrapped(&self.lines, width);
        cut_to(&mut lines, room - 3, width);
        let mut rows = vec![Row::Rule, Row::Heading(self.heading.clone())];
        rows.extend(lines.into_iter().map(Row::Text));
        rows.push(Row::Rule);
        rows
    }
}

/// A question with its options, the first of them selected unless the
/// dialog says otherwise. A dialog with a dangerous option is framed in
/// the error colour.
#[derive(Debug, Clone)]
pub(crate) struct Dialog {
    title: String,
    body: Vec<String>,
    preview: Option<Preview>,
    options: Vec<DialogOption>,
    selected: usize,
    hints: HintLadder<'static>,
    /// Boxed so a plain dialog stays small.
    menu: Option<Box<Menu>>,
    width: Option<u16>,
}

/// What a dialog drawn as a menu shows beyond its options.
#[derive(Debug, Clone)]
struct Menu {
    /// A faded line under each option that has one.
    details: Vec<Option<String>>,
    /// Faded words after the options.
    note: Vec<String>,
}

impl Dialog {
    pub(crate) fn new(
        title: impl Into<String>,
        body: Vec<String>,
        options: Vec<DialogOption>,
        hints: HintLadder<'static>,
    ) -> Self {
        Self {
            title: title.into(),
            body,
            preview: None,
            options,
            selected: 0,
            hints,
            menu: None,
            width: None,
        }
    }

    /// The dialog with a preview section between its body and its options.
    pub(crate) fn preview(mut self, heading: impl Into<String>, lines: Vec<String>) -> Self {
        self.preview = Some(Preview {
            heading: heading.into(),
            lines,
        });
        self
    }

    /// The dialog opening with the option at `index` selected, or the last
    /// one when `index` is past the end.
    pub(crate) fn selected(mut self, index: usize) -> Self {
        self.selected = index.min(self.options.len().saturating_sub(1));
        self
    }

    /// The dialog drawn as a menu: its options numbered from 1, each its
    /// digit's key, with no blank rows inside the border.
    pub(crate) fn menu(mut self) -> Self {
        self.drawn_as_menu();
        self
    }

    /// A faded line under the option at `index`, such as what it does or the
    /// command line it stands for; only a menu shows one.
    pub(crate) fn detail(mut self, index: usize, detail: impl Into<String>) -> Self {
        if let Some(slot) = self.drawn_as_menu().details.get_mut(index) {
            *slot = Some(detail.into());
        }
        self
    }

    /// Faded paragraphs after the options, a blank row above them; only a
    /// menu shows them.
    pub(crate) fn note(mut self, note: Vec<String>) -> Self {
        self.drawn_as_menu().note = note;
        self
    }

    fn drawn_as_menu(&mut self) -> &mut Menu {
        let options = self.options.len();
        debug_assert!(options <= 9, "a menu's options are keyed by one digit each");
        self.menu.get_or_insert_with(|| {
            Box::new(Menu {
                details: vec![None; options],
                note: Vec::new(),
            })
        })
    }

    /// At most `width` columns wide, for a dialog whose lines are longer.
    pub(crate) fn width(mut self, width: u16) -> Self {
        self.width = Some(width);
        self
    }

    /// The index of the option the highlight is on.
    pub(crate) fn highlighted(&self) -> usize {
        self.selected
    }

    pub(crate) fn on_key(&mut self, key: PopupKey) -> Option<DialogAnswer> {
        match key {
            PopupKey::Up => self.selected = self.selected.saturating_sub(1),
            PopupKey::Down => {
                self.selected = (self.selected + 1).min(self.options.len().saturating_sub(1));
            }
            PopupKey::Enter if !self.options.is_empty() => {
                return Some(DialogAnswer::Chose(self.selected));
            }
            PopupKey::Act(c) if self.menu.is_some() => {
                let index = c.to_digit(10).and_then(|digit| usize::try_from(digit).ok());
                if let Some(index) =
                    index.filter(|&index| (1..=self.options.len()).contains(&index))
                {
                    return Some(DialogAnswer::Chose(index - 1));
                }
            }
            PopupKey::Esc => return Some(DialogAnswer::Dismissed),
            _ => {}
        }
        None
    }

    fn danger(&self) -> bool {
        self.options.iter().any(|option| option.danger)
    }

    /// The body and any preview section `width` columns wide, then a row
    /// per option, at most `height` rows of them. The body is cut before
    /// the section and the section before any option, and options that do
    /// not fit are windowed to keep the selected one shown.
    fn rows(&self, width: u16, height: usize) -> Vec<Row<'_>> {
        if let Some(menu) = &self.menu {
            return self.menu_rows(menu, width, height);
        }
        let options = self.options.len().min(height);
        let mut rows = lead_rows(
            &self.body,
            self.preview.as_ref(),
            options > 0,
            width,
            height - options,
        );
        let first = window_start(self.selected, options);
        rows.extend(
            self.options
                .iter()
                .enumerate()
                .skip(first)
                .take(options)
                .map(|(index, option)| Row::Option(option, index == self.selected)),
        );
        rows
    }

    /// The body, each option with its detail under it, then the note, in at
    /// most `height` rows. The body is cut first, then the note and then the
    /// details are left out, and options that still do not fit are windowed
    /// to keep the selected one shown.
    fn menu_rows<'a>(&'a self, menu: &'a Menu, width: u16, height: usize) -> Vec<Row<'a>> {
        let mut note: Vec<Row> = Vec::new();
        if !menu.note.is_empty() {
            note.push(Row::Text(String::new()));
            note.extend(wrapped(&menu.note, width).into_iter().map(Row::Note));
        }
        let with_details = self.options.len() + menu.details.iter().flatten().count();
        let details = with_details <= height;
        if with_details + note.len() > height {
            note.clear();
        }
        let options = self.options.len().min(height);
        let mut tail: Vec<Row> = Vec::new();
        for (index, (option, detail)) in self
            .options
            .iter()
            .zip(&menu.details)
            .enumerate()
            .skip(window_start(self.selected, options))
            .take(options)
        {
            tail.push(Row::Option(option, index == self.selected));
            if let Some(detail) = detail.as_ref().filter(|_| details) {
                tail.push(Row::Note(format!("{DETAIL_INDENT}{detail}")));
            }
        }
        tail.extend(note);
        let room = height - tail.len();
        let mut rows = lead_rows(
            &self.body,
            self.preview.as_ref(),
            !self.options.is_empty(),
            width,
            room,
        );
        rows.extend(tail);
        rows
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TypedAnswer {
    /// The token, typed exactly.
    Confirmed(String),
    Dismissed,
}

/// A dangerous action confirmed by typing its token: Enter answers only
/// once the field holds the token exactly. Always framed in the error
/// colour.
#[derive(Debug, Clone)]
pub(crate) struct TypedConfirm {
    title: String,
    body: Vec<String>,
    preview: Option<Preview>,
    token: String,
    /// A faded line under the field, such as the command line that does
    /// the same.
    note: Option<String>,
    input: TextArea<'static>,
    hints: HintLadder<'static>,
}

impl TypedConfirm {
    pub(crate) fn new(
        title: impl Into<String>,
        body: Vec<String>,
        token: impl Into<String>,
        hints: HintLadder<'static>,
    ) -> Self {
        Self {
            title: title.into(),
            body,
            preview: None,
            token: token.into(),
            note: None,
            input: new_field(false),
            hints,
        }
    }

    /// The dialog with a preview section between its body and the field.
    pub(crate) fn preview(mut self, heading: impl Into<String>, lines: Vec<String>) -> Self {
        self.preview = Some(Preview {
            heading: heading.into(),
            lines,
        });
        self
    }

    pub(crate) fn note(mut self, note: impl Into<String>) -> Self {
        self.note = Some(note.into());
        self
    }

    /// Letters may come as actions and a blank as Space; each is typed
    /// into the field like any other text key.
    pub(crate) fn on_key(&mut self, key: PopupKey) -> Option<TypedAnswer> {
        let typed = match key {
            PopupKey::Enter => {
                let matches = self.input.lines().join("\n") == self.token;
                return matches.then(|| TypedAnswer::Confirmed(self.token.clone()));
            }
            PopupKey::Esc => return Some(TypedAnswer::Dismissed),
            PopupKey::Act(c) => KeyEvent::from(KeyCode::Char(c)),
            PopupKey::Space => KeyEvent::from(KeyCode::Char(' ')),
            PopupKey::Left => KeyEvent::from(KeyCode::Left),
            PopupKey::Right => KeyEvent::from(KeyCode::Right),
            PopupKey::Text(key) => key,
            _ => return None,
        };
        self.input.input(typed);
        None
    }

    /// The body and any preview section `width` columns wide, then the
    /// field's row and the note, at most `height` rows of them. The body
    /// is cut first, then the section, then the note; the field's row is
    /// always kept.
    fn rows(&self, width: u16, height: usize) -> Vec<Row<'_>> {
        let note = self.note.as_ref().filter(|_| height >= 2);
        let tail = 1 + usize::from(note.is_some());
        let mut rows = lead_rows(
            &self.body,
            self.preview.as_ref(),
            true,
            width,
            height - tail,
        );
        rows.push(Row::Type {
            token: &self.token,
            input: &self.input,
        });
        rows.extend(note.map(|note| Row::Note(note.clone())));
        rows
    }
}

/// `paragraphs` wrapped `width` columns wide.
fn wrapped(paragraphs: &[String], width: u16) -> Vec<String> {
    paragraphs
        .iter()
        .flat_map(|paragraph| textwrap::wrap(paragraph, usize::from(width.max(1))))
        .map(|piece| piece.into_owned())
        .collect()
}

/// Keeps at most `room` of `lines`, the last kept ending in a mark when
/// any are dropped.
fn cut_to(lines: &mut Vec<String>, room: usize, width: u16) {
    if lines.len() <= room {
        return;
    }
    lines.truncate(room);
    if let Some(last) = lines.last_mut() {
        let mut marked = cut(last, usize::from(width).saturating_sub(1));
        if !marked.ends_with(CUT_MARK) {
            marked.push_str(CUT_MARK);
        }
        *last = marked;
    }
}

/// The body wrapped `width` columns wide, then the preview section, in at
/// most `room` rows; the body is cut before the section. With no section
/// shown, a blank parts the body from what `follows` when there is room.
fn lead_rows(
    body: &[String],
    preview: Option<&Preview>,
    follows: bool,
    width: u16,
    room: usize,
) -> Vec<Row<'static>> {
    let section = preview.map_or_else(Vec::new, |preview| preview.rows(width, room));
    let body_room = room - section.len();
    let mut lines = wrapped(body, width);
    let separated = section.is_empty() && !lines.is_empty() && follows && body_room >= 2;
    cut_to(&mut lines, body_room - usize::from(separated), width);
    let mut rows: Vec<Row> = lines.into_iter().map(Row::Text).collect();
    rows.extend(section);
    if separated {
        rows.push(Row::Text(String::new()));
    }
    rows
}

enum Row<'a> {
    Text(String),
    Rule,
    Heading(String),
    /// An option and whether it is the selected one.
    Option(&'a DialogOption, bool),
    Type {
        token: &'a str,
        input: &'a TextArea<'static>,
    },
    Note(String),
}

/// The dialog centred in `upper`, the screen above the status line, on a
/// band of the chrome surface a column wider on each side.
pub(crate) struct DialogView<'a> {
    pub(crate) dialog: &'a Dialog,
    pub(crate) theme: &'a Theme,
}

impl Widget for DialogView<'_> {
    fn render(self, upper: Rect, buf: &mut Buffer) {
        let dialog = self.dialog;
        let width = match (dialog.width, &dialog.preview) {
            (Some(width), _) => width,
            (None, Some(_)) => WIDE_WIDTH,
            (None, None) => WIDTH,
        };
        let framing = Framing {
            title: &dialog.title,
            hints: dialog.hints,
            danger: dialog.danger(),
            width,
            menu: dialog.menu.is_some(),
        };
        render_frame(upper, buf, self.theme, &framing, |width, height| {
            dialog.rows(width, height)
        });
    }
}

/// The typed confirmation placed as `DialogView` places a dialog.
pub(crate) struct TypedConfirmView<'a> {
    pub(crate) confirm: &'a TypedConfirm,
    pub(crate) theme: &'a Theme,
}

impl Widget for TypedConfirmView<'_> {
    fn render(self, upper: Rect, buf: &mut Buffer) {
        let confirm = self.confirm;
        let framing = Framing {
            title: &confirm.title,
            hints: confirm.hints,
            danger: true,
            width: WIDE_WIDTH,
            menu: false,
        };
        render_frame(upper, buf, self.theme, &framing, |width, height| {
            confirm.rows(width, height)
        });
    }
}

struct Framing<'a> {
    title: &'a str,
    hints: HintLadder<'static>,
    danger: bool,
    width: u16,
    /// No blank rows inside the border, and the options numbered.
    menu: bool,
}

/// Centres a box at most `framing.width` wide in `upper` and draws the
/// rows `rows` lays out for the text width and the rows that fit.
fn render_frame<'a>(
    upper: Rect,
    buf: &mut Buffer,
    theme: &Theme,
    framing: &Framing,
    rows: impl FnOnce(u16, usize) -> Vec<Row<'a>>,
) {
    let room = upper.inner(MARGIN).intersection(*buf.area());
    let width = framing.width.min(room.width.saturating_sub(2));
    let inset = u16::from(!framing.menu);
    let chrome_rows = 2 + 2 * inset;
    if width <= CHROME || room.height <= chrome_rows {
        return;
    }
    let text_width = width - CHROME;
    let rows = rows(text_width, usize::from(room.height - chrome_rows));
    let height = u16::try_from(rows.len()).unwrap_or(u16::MAX) + chrome_rows;
    // A menu sits one row above centre, its hint row clear of the area's foot.
    let top = room.y - u16::from(framing.menu);
    let area = Rect {
        x: upper.x + (upper.width - width) / 2,
        y: top
            + ((room.height - height) / 2)
                .max(1)
                .min(room.height - height),
        width,
        height,
    };
    let band = Rect {
        x: area.x - 1,
        width: area.width + 2,
        ..area
    }
    .intersection(room);
    Clear.render(band, buf);
    buf.set_style(band, theme.surface_chrome);
    let frame_style = if framing.danger {
        theme.thread_failed
    } else {
        Style::new()
    };
    let block = Block::bordered()
        .border_style(frame_style)
        .title(Span::styled(
            format!(" {} ", framing.title),
            theme.heading.patch(frame_style),
        ))
        .title_bottom(hint_line(framing.hints, width, theme));
    buf.set_style(area, theme.surface_raised);
    block.render(area, buf);
    let x = area.x + 2;
    let room = usize::from(text_width);
    let mut number = 0;
    for (y, row) in (area.y + 1 + inset..area.bottom() - 1).zip(&rows) {
        let line = Rect::new(x, y, text_width, 1);
        match row {
            Row::Text(text) => {
                buf.set_stringn(x, y, text, room, Style::new());
            }
            Row::Rule => {
                buf.set_stringn(x, y, RULE.repeat(room), room, theme.separator);
            }
            Row::Heading(text) => {
                buf.set_stringn(x, y, cut(text, room), room, theme.heading);
            }
            Row::Option(option, selected) if framing.menu => {
                number += 1;
                let inner = Rect::new(area.x + 1, y, area.width - 2, 1);
                draw_menu_option(buf, inner, number, option, *selected, theme);
            }
            Row::Option(option, selected) => draw_option(buf, line, option, *selected, theme),
            Row::Type { token, input } => draw_typed(buf, line, token, input, theme),
            Row::Note(text) => {
                buf.set_stringn(x, y, cut(text, room), room, theme.faded);
            }
        }
    }
}

fn draw_option(buf: &mut Buffer, area: Rect, option: &DialogOption, selected: bool, theme: &Theme) {
    let mut style = if option.danger {
        theme.thread_failed
    } else {
        Style::new()
    };
    if selected {
        buf.set_style(area, theme.selection);
        buf.set_stringn(area.x, area.y, SELECTED_MARK, 1, theme.option_highlight);
        style = style.add_modifier(Modifier::BOLD);
    }
    let room = usize::from(area.width.saturating_sub(2));
    buf.set_stringn(area.x + 2, area.y, cut(&option.label, room), room, style);
}

/// A menu's option across the whole inside of the frame: the mark in the
/// blank by the border, then its number and its label.
fn draw_menu_option(
    buf: &mut Buffer,
    inner: Rect,
    number: usize,
    option: &DialogOption,
    selected: bool,
    theme: &Theme,
) {
    let mut style = if option.danger {
        theme.thread_failed
    } else {
        Style::new()
    };
    if selected {
        buf.set_style(inner, theme.selection);
        buf.set_stringn(inner.x, inner.y, SELECTED_MARK, 1, theme.option_highlight);
        style = style.add_modifier(Modifier::BOLD);
    }
    let room = |x: u16| usize::from(inner.right().saturating_sub(x));
    let number_x = inner.x + 2;
    buf.set_stringn(
        number_x,
        inner.y,
        number.to_string(),
        room(number_x),
        theme.option_highlight,
    );
    let label_x = number_x + 3;
    let label = cut(&option.label, room(label_x).saturating_sub(1));
    buf.set_stringn(label_x, inner.y, label, room(label_x), style);
}

/// `Type <token>`, then the field on its own background to the end of
/// `area`, the cursor kept in view by dropping text from the left.
fn draw_typed(buf: &mut Buffer, area: Rect, token: &str, input: &TextArea, theme: &Theme) {
    let room = |x: u16| usize::from(area.right().saturating_sub(x));
    let (x, _) = buf.set_stringn(area.x, area.y, TYPE_LABEL, room(area.x), Style::new());
    let (x, _) = buf.set_stringn(x, area.y, token, room(x), theme.heading);
    let x = x.saturating_add(FIELD_GAP).min(area.right());
    let field = Rect::new(x, area.y, area.right() - x, 1);
    if field.is_empty() {
        return;
    }
    buf.set_style(field, theme.surface_base);
    let (row, col) = (input.cursor().0, input.cursor().1);
    let text = input.lines().get(row).map_or("", String::as_str);
    let split = text
        .char_indices()
        .nth(col)
        .map_or(text.len(), |(at, _)| at);
    let (mut before, after) = text.split_at(split);
    while before.width() + CURSOR.width() > room(x) {
        let mut chars = before.chars();
        if chars.next().is_none() {
            break;
        }
        before = chars.as_str();
    }
    let (x, _) = buf.set_stringn(x, area.y, before, room(x), Style::new());
    let (x, _) = buf.set_stringn(x, area.y, CURSOR, room(x), theme.option_highlight);
    buf.set_stringn(x, area.y, after, room(x), Style::new());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::popups::kit::frame::{HubFrame, hub_frame};
    use crate::tui::popups::kit::list::{Column, FilterList, FilterListView, ListItem, ListRow};
    use crate::tui::tests::grid::dark_truecolor_theme;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::text::Line;

    const MOVE: &str = "↑↓ move"; // debris-exempt: the arrows are the keys
    const CHOOSE: &str = "↑↓ choose"; // debris-exempt: the arrows are the keys
    const HUB_HINTS: HintLadder = &[
        &[
            MOVE,
            "/ filter",
            "Enter open",
            "c to composer",
            "? keys",
            "Esc close",
        ],
        &[MOVE, "Enter open", "? keys", "Esc close"],
    ];
    const DIALOG_HINTS: HintLadder = &[&[CHOOSE, "Enter confirm", "Esc keep"]];
    const TYPED_HINTS: HintLadder = &[&["Enter purge (when it matches)", "Esc keep"]];
    const TOKEN: &str = "purge-github-token";
    /// Rows under the pop-up's area: the hint row, the composer and the
    /// status line of the screen it is drawn over.
    const BELOW_UPPER: u16 = 8;

    fn vault() -> FilterList {
        let secret = |name: &str, used_by: &str| {
            ListItem::Row(ListRow {
                key: name.to_string(),
                cells: vec![Span::raw(name.to_string()), Span::raw(used_by.to_string())],
                faded: false,
            })
        };
        let mut list = FilterList::new(vec![Column::fixed("Secret", 22), Column::flex("Used by")]);
        list.set_items(vec![
            secret("ANTHROPIC_API_KEY", "client 'claude'"),
            secret("DOCS_TOKEN", "MCP 'docs-search' (header)"),
            secret("GITHUB_TOKEN", "nothing"),
            secret("OPENAI_API_KEY", "client 'openai'"),
        ]);
        list.set_footer(Line::raw("4 secrets · local vault"));
        list.on_key(PopupKey::Down);
        list
    }

    fn delete_docs_token() -> Dialog {
        Dialog::new(
            "Delete 'DOCS_TOKEN'?",
            vec![
                "MCP server 'docs-search' refers to it ({{DOCS_TOKEN}} in a header) and won't start without it."
                    .to_string(),
            ],
            vec![
                DialogOption {
                    label: "Keep it".to_string(),
                    danger: false,
                },
                DialogOption {
                    label: "Delete 'DOCS_TOKEN'".to_string(),
                    danger: true,
                },
            ],
            DIALOG_HINTS,
        )
    }

    fn purge_body() -> Vec<String> {
        vec![
            "This removes 'GITHUB_TOKEN' from the local vault for good, with every earlier value kept for it. Nothing brings it back."
                .to_string(),
        ]
    }

    fn purge_preview() -> (&'static str, Vec<String>) {
        (
            "What it removes (same as --dry-run):",
            vec![
                "- the secret 'GITHUB_TOKEN'".to_string(),
                "- its history: 3 earlier values".to_string(),
            ],
        )
    }

    fn purge_github_token() -> Dialog {
        let (heading, lines) = purge_preview();
        Dialog::new(
            "Purge 'GITHUB_TOKEN'?",
            purge_body(),
            vec![
                DialogOption {
                    label: "Keep it".to_string(),
                    danger: false,
                },
                DialogOption {
                    label: "Purge 'GITHUB_TOKEN'".to_string(),
                    danger: true,
                },
            ],
            DIALOG_HINTS,
        )
        .preview(heading, lines)
    }

    fn typed_purge() -> TypedConfirm {
        let (heading, lines) = purge_preview();
        TypedConfirm::new("Purge 'GITHUB_TOKEN'?", purge_body(), TOKEN, TYPED_HINTS)
            .preview(heading, lines)
            .note("Same as /vault purge GITHUB_TOKEN --confirm purge-github-token")
    }

    fn type_text(confirm: &mut TypedConfirm, text: &str) {
        for c in text.chars() {
            assert_eq!(confirm.on_key(PopupKey::Act(c)), None);
        }
    }

    fn draw(list: &mut FilterList, dialog: &Dialog, width: u16, height: u16) -> String {
        draw_over(list, width, height, |upper, buf, theme| {
            DialogView { dialog, theme }.render(upper, buf);
        })
    }

    fn draw_typed_over(
        list: &mut FilterList,
        confirm: &TypedConfirm,
        width: u16,
        height: u16,
    ) -> String {
        draw_over(list, width, height, |upper, buf, theme| {
            TypedConfirmView { confirm, theme }.render(upper, buf);
        })
    }

    fn draw_over(
        list: &mut FilterList,
        width: u16,
        height: u16,
        pop_up: impl FnOnce(Rect, &mut Buffer, &Theme),
    ) -> String {
        let theme = Theme::fallback(true);
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| {
                let upper = Rect {
                    height: height - BELOW_UPPER,
                    ..frame.area()
                };
                let buf = frame.buffer_mut();
                let frame = HubFrame {
                    title: "Vault",
                    command: "/vault · Alt+O v",
                    hints: HUB_HINTS,
                };
                let body = hub_frame(upper, buf, &frame, &theme);
                let list_area = Rect {
                    width: body.width - 1,
                    ..body
                };
                FilterListView {
                    list,
                    theme: &theme,
                }
                .render(list_area, buf);
                pop_up(upper, buf, &theme);
            })
            .unwrap();
        terminal.backend().to_string()
    }

    fn screen_of(buf: &Buffer) -> String {
        let area = buf.area;
        (area.top()..area.bottom())
            .map(|y| {
                (area.left()..area.right())
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Each row as its text, a rule as `RULE`, a heading after `# `, an
    /// option after `> `, and the field's row as what is typed in it.
    fn described(rows: Vec<Row>) -> Vec<String> {
        rows.into_iter()
            .map(|row| match row {
                Row::Text(text) | Row::Note(text) => text,
                Row::Rule => RULE.to_string(),
                Row::Heading(text) => format!("# {text}"),
                Row::Option(option, _) => format!("> {}", option.label),
                Row::Type { token, input } => format!("Type {token} [{}]", input.lines()[0]),
            })
            .collect()
    }

    #[test]
    fn a_confirmation_sits_over_the_list_with_keep_selected() {
        let mut list = vault();
        let dialog = delete_docs_token();
        insta::assert_snapshot!("vault_delete_120x36", draw(&mut list, &dialog, 120, 36));
        insta::assert_snapshot!("vault_delete_80x24", draw(&mut list, &dialog, 80, 24));
    }

    #[test]
    fn a_short_screen_cuts_the_body_and_keeps_every_option() {
        let mut dialog = delete_docs_token();
        dialog.body = vec!["The header stays in the server's config.".repeat(8)];
        dialog.on_key(PopupKey::Down);
        let area = Rect::new(0, 0, 80, 12);
        let mut buf = Buffer::empty(area);
        DialogView {
            dialog: &dialog,
            theme: &Theme::fallback(true),
        }
        .render(area, &mut buf);
        let screen: String = (0..area.height)
            .flat_map(|y| (0..area.width).map(move |x| (x, y)))
            .map(|cell| buf[cell].symbol())
            .collect();
        assert!(screen.contains("Keep it"));
        assert!(screen.contains("▸ Delete 'DOCS_TOKEN'"));
        assert!(screen.contains(CUT_MARK), "{screen}");
    }

    #[test]
    fn a_cut_body_ends_in_the_mark_and_a_whole_one_does_not() {
        let mut dialog = delete_docs_token();
        dialog.body = (1..=6).map(|n| format!("Line {n}.")).collect();
        let texts = |height| -> Vec<String> {
            dialog
                .rows(40, height)
                .into_iter()
                .filter_map(|row| match row {
                    Row::Text(text) => Some(text),
                    _ => None,
                })
                .collect()
        };
        let cut_third = format!("Line 3.{CUT_MARK}");
        assert_eq!(texts(6), ["Line 1.", "Line 2.", cut_third.as_str(), ""]);
        assert_eq!(
            texts(9),
            [
                "Line 1.", "Line 2.", "Line 3.", "Line 4.", "Line 5.", "Line 6.", ""
            ]
        );
    }

    #[test]
    fn the_keys_choose_an_option_or_dismiss_the_dialog() {
        let mut dialog = delete_docs_token();
        assert_eq!(dialog.on_key(PopupKey::Up), None);
        assert_eq!(dialog.on_key(PopupKey::Enter), Some(DialogAnswer::Chose(0)));
        assert_eq!(dialog.on_key(PopupKey::Down), None);
        assert_eq!(dialog.on_key(PopupKey::Down), None);
        assert_eq!(dialog.on_key(PopupKey::Enter), Some(DialogAnswer::Chose(1)));
        assert_eq!(dialog.on_key(PopupKey::Act('y')), None);
        assert_eq!(dialog.on_key(PopupKey::Esc), Some(DialogAnswer::Dismissed));
    }

    #[test]
    fn a_dialog_opens_on_the_option_it_selects_clamped_to_the_last() {
        let mut dialog = delete_docs_token().selected(1);
        assert_eq!(dialog.on_key(PopupKey::Enter), Some(DialogAnswer::Chose(1)));
        let mut dialog = delete_docs_token().selected(7);
        assert_eq!(dialog.on_key(PopupKey::Enter), Some(DialogAnswer::Chose(1)));
        assert_eq!(dialog.on_key(PopupKey::Up), None);
        assert_eq!(dialog.on_key(PopupKey::Enter), Some(DialogAnswer::Chose(0)));
    }

    fn three_way_menu() -> Dialog {
        let option = |label: &str| DialogOption {
            label: label.to_string(),
            danger: false,
        };
        Dialog::new(
            "Send it?",
            vec!["To Ann over the mesh.".to_string()],
            vec![option("Send"), option("Edit"), option("Cancel")],
            DIALOG_HINTS,
        )
        .menu()
        .detail(0, "send detail")
        .detail(1, "edit detail")
        .detail(2, "cancel detail")
        .note(vec!["The note.".to_string()])
    }

    #[test]
    fn a_menu_digit_chooses_its_option_and_others_do_nothing() {
        for digit in 1..=3 {
            let mut menu = three_way_menu();
            let key = PopupKey::Act(char::from_digit(digit, 10).unwrap());
            let index = usize::try_from(digit).unwrap() - 1;
            assert_eq!(menu.on_key(key), Some(DialogAnswer::Chose(index)));
        }
        let mut menu = three_way_menu();
        assert_eq!(menu.on_key(PopupKey::Act('0')), None);
        assert_eq!(menu.on_key(PopupKey::Act('4')), None);
        let mut plain = delete_docs_token();
        assert_eq!(plain.on_key(PopupKey::Act('1')), None);
    }

    #[test]
    fn a_short_menu_drops_the_note_then_the_details_before_any_option() {
        let menu = three_way_menu().selected(2);
        let shown = |height| described(menu.rows(40, height));
        let details = [
            "> Send",
            "    send detail",
            "> Edit",
            "    edit detail",
            "> Cancel",
            "    cancel detail",
        ];
        assert_eq!(shown(8), [&details[..], &["", "The note."]].concat());
        assert_eq!(shown(6), details);
        assert_eq!(
            shown(4),
            ["To Ann over the mesh.", "> Send", "> Edit", "> Cancel"]
        );
        assert_eq!(shown(2), ["> Edit", "> Cancel"]);
    }

    #[test]
    fn a_preview_sits_over_the_list_between_the_body_and_the_options() {
        let mut list = vault();
        let dialog = purge_github_token();
        insta::assert_snapshot!(
            "vault_purge_preview_120x36",
            draw(&mut list, &dialog, 120, 36)
        );
        insta::assert_snapshot!(
            "vault_purge_preview_80x24",
            draw(&mut list, &dialog, 80, 24)
        );
    }

    #[test]
    fn a_partly_typed_token_sits_over_the_list() {
        let mut list = vault();
        let mut confirm = typed_purge();
        type_text(&mut confirm, "purge-git");
        insta::assert_snapshot!(
            "vault_purge_typed_partial_120x36",
            draw_typed_over(&mut list, &confirm, 120, 36)
        );
        insta::assert_snapshot!(
            "vault_purge_typed_partial_80x24",
            draw_typed_over(&mut list, &confirm, 80, 24)
        );
    }

    #[test]
    fn the_preview_is_ruled_off_between_the_body_and_the_options() {
        let mut dialog = purge_github_token();
        dialog.body = vec!["Gone for good.".to_string()];
        assert_eq!(
            described(dialog.rows(60, 20)),
            [
                "Gone for good.",
                RULE,
                "# What it removes (same as --dry-run):",
                "- the secret 'GITHUB_TOKEN'",
                "- its history: 3 earlier values",
                RULE,
                "> Keep it",
                "> Purge 'GITHUB_TOKEN'",
            ]
        );
        let mut confirm = typed_purge();
        confirm.body = vec!["Gone for good.".to_string()];
        type_text(&mut confirm, "purge");
        assert_eq!(
            described(confirm.rows(60, 20))[5..],
            [
                RULE,
                "Type purge-github-token [purge]",
                "Same as /vault purge GITHUB_TOKEN --confirm purge-github-token",
            ]
        );
    }

    #[test]
    fn the_body_is_cut_before_the_preview_and_the_field_is_always_kept() {
        let mut dialog = purge_github_token();
        dialog.body = (1..=6).map(|n| format!("Line {n}.")).collect();
        let cut_second = format!("Line 2.{CUT_MARK}");
        assert_eq!(
            described(dialog.rows(60, 9))[..3],
            ["Line 1.", cut_second.as_str(), RULE]
        );
        let mut confirm = typed_purge();
        confirm.body = vec!["The secret stays gone.".repeat(12)];
        let area = Rect::new(0, 0, 80, 12);
        let mut buf = Buffer::empty(area);
        TypedConfirmView {
            confirm: &confirm,
            theme: &Theme::fallback(true),
        }
        .render(area, &mut buf);
        let screen = screen_of(&buf);
        assert!(screen.contains("Type purge-github-token"), "{screen}");
        assert!(screen.contains("Same as /vault purge"), "{screen}");
        assert!(screen.contains(CUT_MARK), "{screen}");
        assert_eq!(
            described(confirm.rows(60, 1)),
            ["Type purge-github-token []"]
        );
    }

    #[test]
    fn enter_confirms_only_the_token_typed_exactly() {
        let mut confirm = typed_purge();
        assert_eq!(confirm.on_key(PopupKey::Enter), None);
        type_text(&mut confirm, "purge-git");
        assert_eq!(confirm.on_key(PopupKey::Enter), None);
        let mut wrong_case = typed_purge();
        type_text(&mut wrong_case, "Purge-GitHub-Token");
        assert_eq!(wrong_case.on_key(PopupKey::Enter), None);
        let mut extra = typed_purge();
        type_text(&mut extra, TOKEN);
        assert_eq!(extra.on_key(PopupKey::Space), None);
        assert_eq!(extra.on_key(PopupKey::Enter), None);
        type_text(&mut confirm, "hub-token");
        assert_eq!(
            confirm.on_key(PopupKey::Enter),
            Some(TypedAnswer::Confirmed(TOKEN.to_string()))
        );
    }

    #[test]
    fn backspace_then_retyping_confirms_and_esc_dismisses() {
        let mut confirm = typed_purge();
        type_text(&mut confirm, "purge-github-tokem");
        assert_eq!(confirm.on_key(PopupKey::Enter), None);
        let backspace = PopupKey::Text(KeyEvent::from(KeyCode::Backspace));
        assert_eq!(confirm.on_key(backspace), None);
        type_text(&mut confirm, "n");
        assert_eq!(
            confirm.on_key(PopupKey::Enter),
            Some(TypedAnswer::Confirmed(TOKEN.to_string()))
        );
        assert_eq!(confirm.on_key(PopupKey::Esc), Some(TypedAnswer::Dismissed));
    }

    #[test]
    fn a_typed_confirmation_is_framed_as_dangerous_with_its_own_field() {
        let theme = dark_truecolor_theme();
        let confirm = typed_purge();
        let area = Rect::new(0, 0, 120, 28);
        let mut buf = Buffer::empty(area);
        TypedConfirmView {
            confirm: &confirm,
            theme: &theme,
        }
        .render(area, &mut buf);
        let screen = screen_of(&buf);
        let (y, _) = (0u16..)
            .zip(screen.lines())
            .find(|(_, row)| row.contains("Type purge-github-token"))
            .expect("the field's row is drawn");
        let border = (0..area.width)
            .find(|&x| buf[(x, y)].symbol() == "│")
            .expect("the frame's left border");
        assert_eq!(buf[(border, y)].fg, theme.thread_failed.fg.unwrap());
        let text_x = border + 2;
        let label = u16::try_from(format!("{TYPE_LABEL}{TOKEN}").len()).unwrap();
        let field_x = text_x + label + FIELD_GAP;
        assert_eq!(buf[(field_x, y)].bg, theme.surface_base.bg.unwrap());
        assert_ne!(buf[(field_x - 1, y)].bg, buf[(field_x, y)].bg);
    }
}
