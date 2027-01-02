//! A confirmation asked over a pop-up.

use super::form::command_rows;
use super::frame::{HintLadder, hint_line, share_width};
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
use std::cell::Cell;
use unicode_width::UnicodeWidthStr;

const SELECTED_MARK: &str = "▸";
/// A radio menu's mark on the highlighted option and on each other one.
const RADIO_ON: &str = "●"; // debris-exempt: the glyph is drawn
const RADIO_OFF: &str = "○"; // debris-exempt: the glyph is drawn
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
/// The rows the highlighted option's note takes: a rule and the note.
const OPTION_NOTE_ROWS: usize = 2;
/// A menu's options a digit chooses and its numbers mark: the first nine.
const KEYED_OPTIONS: usize = 9;
/// The option rows a menu past `KEYED_OPTIONS` keeps above its option
/// note, scrolling the rest, before the note makes way for them.
const SCROLLED_OPTION_ROWS: usize = 3;
/// Where a name set by `Dialog::title_names` goes in the title.
const TITLE_SLOT: &str = "{}";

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
    width: Option<Width>,
}

#[derive(Debug, Clone, Copy)]
enum Width {
    /// At most this many columns.
    Columns(u16),
    /// The columns the box takes on a 120-column screen, kept as its share
    /// of any other.
    Share(u16),
}

/// What a dialog drawn as a menu shows beyond its options.
#[derive(Debug, Clone)]
struct Menu {
    /// A faded line under each option that has one.
    details: Vec<Option<String>>,
    /// Faded words after the options.
    note: Vec<String>,
    /// Words at the right end of each option's row that has them.
    asides: Vec<Option<String>>,
    /// The line under a rule after the options while each option that has
    /// one is highlighted: faded words, then words in the accent.
    option_notes: Vec<Option<(String, String)>>,
    /// Framed as any other dialog even with a dangerous option.
    plain_frame: bool,
    /// The options marked as radio buttons, the highlighted one filled,
    /// rather than numbered.
    radio: bool,
    /// Details and option notes too long for a row carried onto further
    /// rows, broken at spaces so a hyphenated name stays whole, rather than
    /// cut short.
    wrap_details: bool,
    /// Words of the body drawn in bold where they first stand as whole
    /// words.
    bold_span: Option<String>,
    /// The names filling the title's `{}` slots in turn, shortened to the
    /// width the box is drawn at.
    title_names: Vec<String>,
    /// The body drawn as a scrolling quote under a lead, set by `quoted`.
    quote: Option<Quote>,
}

/// A menu's body quoted under a lead, scrolled by the page keys when it
/// does not fit. The rows are laid out as the box is drawn, so what the
/// last frame showed is kept for the next key.
#[derive(Debug, Clone)]
struct Quote {
    lead: String,
    /// The first row in view.
    top: Cell<usize>,
    /// Rows in view in the last frame, what a page step moves by.
    page: Cell<usize>,
    /// Rows of the whole body in the last frame.
    total: Cell<usize>,
}

impl Quote {
    /// Each paragraph of `body` wrapped `width` columns wide, the lead
    /// before every row.
    fn lines(&self, body: &[String], width: u16) -> Vec<String> {
        let lead = u16::try_from(self.lead.width()).unwrap_or(u16::MAX);
        wrapped(body, width.saturating_sub(lead))
            .into_iter()
            .map(|line| format!("{}{line}", self.lead))
            .collect()
    }

    /// `lines` in at most `room` rows: all of them, a blank under them when
    /// there is room, or else the rows in view and a row saying which they
    /// are and how to see the rest.
    fn rows(&self, lines: Vec<String>, room: usize) -> Vec<Row<'static>> {
        let total = lines.len();
        self.total.set(total);
        if total <= room {
            self.page.set(total);
            self.top.set(0);
            let mut rows: Vec<Row> = lines.into_iter().map(Row::Text).collect();
            if total < room {
                rows.push(Row::Text(String::new()));
            }
            return rows;
        }
        let page = if room >= 2 { room - 1 } else { room };
        self.page.set(page);
        let top = self.top.get().min(self.bottom());
        self.top.set(top);
        let mut rows: Vec<Row> = lines
            .into_iter()
            .skip(top)
            .take(page)
            .map(Row::Text)
            .collect();
        if page < room {
            let keys = match (top > 0, top + page < total) {
                (true, true) => "PgUp/PgDn for more",
                (false, _) => "PgDn for more",
                (true, false) => "PgUp for more",
            };
            rows.push(Row::Note(format!(
                "Lines {}-{} of {total}, {keys}",
                top + 1,
                top + page
            )));
        }
        rows
    }

    /// Moves the rows in view by `pages` pages, a page keeping one row of
    /// the last in view.
    fn scroll(&self, pages: isize) {
        let step = isize::try_from(self.page.get().saturating_sub(1).max(1)).unwrap_or(isize::MAX);
        let top = self
            .top
            .get()
            .saturating_add_signed(pages.saturating_mul(step));
        self.top.set(top.min(self.bottom()));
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

    /// The dialog drawn as a menu: its first nine options numbered from 1,
    /// each its digit's key, any further one chosen by arrows and Enter
    /// alone, with no blank rows inside the border.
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

    /// Faded words at the right end of the option at `index`'s row, such as
    /// the flags it adds to a command; only a menu shows them.
    pub(crate) fn aside(mut self, index: usize, aside: impl Into<String>) -> Self {
        if let Some(slot) = self.drawn_as_menu().asides.get_mut(index) {
            *slot = Some(aside.into());
        }
        self
    }

    /// A line under a dashed rule after the options, shown while the option
    /// at `index` is highlighted: `lead` faded, then `text` in the accent,
    /// such as the command line the option stands for. Only a menu shows
    /// it, and only with room left once every option is shown, or past nine
    /// options once a few of them are.
    pub(crate) fn option_note(
        mut self,
        index: usize,
        lead: impl Into<String>,
        text: impl Into<String>,
    ) -> Self {
        if let Some(slot) = self.drawn_as_menu().option_notes.get_mut(index) {
            *slot = Some((lead.into(), text.into()));
        }
        self
    }

    /// The menu framed as any other dialog, its dangerous options still in
    /// the error colour: for a menu where danger is one choice among many.
    pub(crate) fn plain_frame(mut self) -> Self {
        self.drawn_as_menu().plain_frame = true;
        self
    }

    /// The menu's options marked as radio buttons, the highlighted one
    /// filled, in place of their numbers; the first nine's digits still
    /// choose them.
    pub(crate) fn radio(mut self) -> Self {
        self.drawn_as_menu().radio = true;
        self
    }

    /// The menu's details and option notes wrapped onto further rows where
    /// a row cannot hold them; the note's rows are those of the tallest
    /// note, so the box keeps its height as the highlight moves.
    pub(crate) fn wrap_details(mut self) -> Self {
        self.drawn_as_menu().wrap_details = true;
        self
    }

    fn drawn_as_menu(&mut self) -> &mut Menu {
        let options = self.options.len();
        self.menu.get_or_insert_with(|| {
            Box::new(Menu {
                details: vec![None; options],
                note: Vec::new(),
                asides: vec![None; options],
                option_notes: vec![None; options],
                plain_frame: false,
                radio: false,
                wrap_details: false,
                bold_span: None,
                title_names: Vec::new(),
                quote: None,
            })
        })
    }

    /// At most `width` columns wide, for a dialog whose lines are longer.
    pub(crate) fn width(mut self, width: u16) -> Self {
        self.width = Some(Width::Columns(width));
        self
    }

    /// As wide as `reference` columns are of a 120-column screen, in the
    /// same share of the screen it is drawn over.
    pub(crate) fn width_share(mut self, reference: u16) -> Self {
        self.width = Some(Width::Share(reference));
        self
    }

    /// Draws `span` in bold where it first stands as whole words in the
    /// body, such as the name the question is about; only a menu shows it.
    pub(crate) fn bold_span(mut self, span: impl Into<String>) -> Self {
        self.drawn_as_menu().bold_span = Some(span.into());
        self
    }

    /// Fills each `{}` in the title with the next of `names` once the box's
    /// width is known, shortening the names only where the whole title
    /// cannot fit and never the title's own words; only a menu fills them.
    pub(crate) fn title_names(mut self, names: Vec<String>) -> Self {
        self.drawn_as_menu().title_names = names;
        self
    }

    /// The menu's body quoted: each paragraph starts a row, every row
    /// wrapped to the box with `lead` before it, the note left out first
    /// when the whole body does not fit, and what still does not fit
    /// scrolled by PgUp and PgDn under a row saying where the view stands,
    /// rather than cut short. A quoted menu shows no preview.
    pub(crate) fn quoted(mut self, lead: impl Into<String>) -> Self {
        self.drawn_as_menu().quote = Some(Quote {
            lead: lead.into(),
            top: Cell::new(0),
            page: Cell::new(0),
            total: Cell::new(0),
        });
        self
    }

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
            PopupKey::PageDown => self.scroll_quote(1),
            PopupKey::PageUp => self.scroll_quote(-1),
            _ => {}
        }
        None
    }

    fn scroll_quote(&self, pages: isize) {
        if let Some(quote) = self.menu.as_ref().and_then(|menu| menu.quote.as_ref()) {
            quote.scroll(pages);
        }
    }

    fn danger(&self) -> bool {
        let plain = self.menu.as_ref().is_some_and(|menu| menu.plain_frame);
        !plain && self.options.iter().any(|option| option.danger)
    }

    fn highlighted_note(&self) -> Option<(&str, &str)> {
        let menu = self.menu.as_ref()?;
        let (lead, text) = menu.option_notes.get(self.selected)?.as_ref()?;
        Some((lead, text))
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
    /// to keep the selected one shown. A quoted body scrolls rather than
    /// being cut, and the note makes way for it.
    fn menu_rows<'a>(&'a self, menu: &'a Menu, width: u16, height: usize) -> Vec<Row<'a>> {
        let mut note: Vec<Row> = Vec::new();
        if !menu.note.is_empty() {
            note.push(Row::Text(String::new()));
            note.extend(wrapped(&menu.note, width).into_iter().map(Row::Note));
        }
        let detail_width = usize::from(width).saturating_sub(DETAIL_INDENT.len());
        let detail_rows: Vec<Vec<String>> = menu
            .details
            .iter()
            .map(|detail| match detail {
                Some(detail) if menu.wrap_details => command_rows(detail, detail_width),
                Some(detail) => vec![detail.clone()],
                None => Vec::new(),
            })
            .collect();
        let with_details = self.options.len() + detail_rows.iter().map(Vec::len).sum::<usize>();
        let details = with_details <= height;
        let quoted = menu
            .quote
            .as_ref()
            .map(|quote| (quote, quote.lines(&self.body, width)));
        let quote_rows = quoted.as_ref().map_or(0, |(_, lines)| lines.len() + 1);
        if with_details + note.len() + quote_rows > height {
            note.clear();
        }
        let options = self.options.len().min(height);
        let mut tail: Vec<Row> = Vec::new();
        for (index, (option, detail)) in self
            .options
            .iter()
            .zip(&detail_rows)
            .enumerate()
            .skip(window_start(self.selected, options))
            .take(options)
        {
            tail.push(Row::Option(option, index == self.selected));
            if details {
                tail.extend(
                    detail
                        .iter()
                        .map(|piece| Row::Note(format!("{DETAIL_INDENT}{piece}"))),
                );
            }
        }
        tail.extend(note);
        let room = height - tail.len();
        let mut rows = match quoted {
            Some((quote, lines)) => quote.rows(lines, room),
            None => lead_rows(
                &self.body,
                self.preview.as_ref(),
                !self.options.is_empty(),
                width,
                room,
            ),
        };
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
            (Some(Width::Share(reference)), _) => share_width(reference, upper.width),
            (Some(Width::Columns(width)), _) => width,
            (None, Some(_)) => WIDE_WIDTH,
            (None, None) => WIDTH,
        };
        let framing = Framing {
            title: &dialog.title,
            hints: dialog.hints,
            danger: dialog.danger(),
            width,
            menu: dialog.menu.is_some(),
            radio: dialog.menu.as_ref().is_some_and(|menu| menu.radio),
            options: &dialog.options,
            asides: dialog.menu.as_ref().map_or(&[], |menu| &menu.asides),
            option_notes: dialog.menu.as_ref().map_or(&[], |menu| &menu.option_notes),
            wrap_notes: dialog.menu.as_ref().is_some_and(|menu| menu.wrap_details),
            option_note: dialog.highlighted_note(),
            bold_span: dialog
                .menu
                .as_ref()
                .and_then(|menu| menu.bold_span.as_deref()),
            title_names: dialog.menu.as_ref().map_or(&[], |menu| &menu.title_names),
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
            radio: false,
            options: &[],
            asides: &[],
            option_notes: &[],
            wrap_notes: false,
            option_note: None,
            bold_span: None,
            title_names: &[],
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
    /// The menu's options marked as radio buttons rather than numbered.
    radio: bool,
    /// The options the rows show, which `asides` follows index for index.
    options: &'a [DialogOption],
    asides: &'a [Option<String>],
    /// Every option's note: any one keeps the note's rows under the options
    /// whichever is highlighted, so the box keeps its height.
    option_notes: &'a [Option<(String, String)>],
    /// The note wrapped onto as many rows as the tallest note takes.
    wrap_notes: bool,
    /// Drawn under a rule after the rows when there is room for it.
    option_note: Option<(&'a str, &'a str)>,
    /// Drawn in bold where it first stands as whole words in a text row.
    bold_span: Option<&'a str>,
    /// The names filling the title's `{}` slots.
    title_names: &'a [String],
}

impl Framing<'_> {
    /// The option's number from 1, whichever rows the window shows.
    fn number(&self, option: &DialogOption) -> usize {
        self.options
            .iter()
            .position(|shown| std::ptr::eq(shown, option))
            .map_or(0, |index| index + 1)
    }

    fn aside(&self, option: &DialogOption) -> Option<&str> {
        let index = self
            .options
            .iter()
            .position(|shown| std::ptr::eq(shown, option))?;
        self.asides.get(index)?.as_deref()
    }
}

/// Centres a box at most `framing.width` wide in `upper` and draws the
/// rows `rows` lays out for the text width and the rows that fit, then the
/// option note while every option, or past nine a few of them, still fits
/// above it.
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
    let fits = usize::from(room.height - chrome_rows);
    let note_lines = |lead: &str, text: &str| {
        command_rows(text, usize::from(text_width).saturating_sub(lead.width()))
    };
    let note_rows = if framing.wrap_notes {
        let tallest = framing.option_notes.iter().flatten();
        1 + tallest
            .map(|(lead, text)| note_lines(lead, text).len())
            .max()
            .unwrap_or(0)
    } else {
        OPTION_NOTE_ROWS
    };
    let options_above_note = match framing.options.len() {
        options if options > KEYED_OPTIONS => SCROLLED_OPTION_ROWS,
        options => options,
    };
    let noted =
        framing.option_notes.iter().any(Option::is_some) && fits >= options_above_note + note_rows;
    let note_rows = if noted { note_rows } else { 0 };
    let rows = rows(text_width, fits - note_rows);
    let height = u16::try_from(rows.len() + note_rows).unwrap_or(u16::MAX) + chrome_rows;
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
            format!(
                " {} ",
                fit_title(framing.title, framing.title_names, usize::from(text_width))
            ),
            theme.title.patch(frame_style),
        ))
        .title_bottom(hint_line(framing.hints, width, theme));
    buf.set_style(area, theme.surface_raised);
    block.render(area, buf);
    let x = area.x + 2;
    let room = usize::from(text_width);
    let mut bold = framing.bold_span;
    for (y, row) in (area.y + 1 + inset..area.bottom() - 1).zip(&rows) {
        let line = Rect::new(x, y, text_width, 1);
        match row {
            Row::Text(text) => {
                buf.set_stringn(x, y, text, room, Style::new());
                if let Some((at, span)) =
                    bold.and_then(|span| Some((whole_word(text, span)?, span)))
                {
                    bold = None;
                    let before = text[..at].width();
                    let from = x.saturating_add(u16::try_from(before).unwrap_or(u16::MAX));
                    let left = room.saturating_sub(before);
                    let style = Style::new().add_modifier(Modifier::BOLD);
                    buf.set_stringn(from, y, span, left, style);
                }
            }
            Row::Rule => {
                buf.set_stringn(x, y, RULE.repeat(room), room, theme.separator);
            }
            Row::Heading(text) => {
                let style = theme.faded.add_modifier(Modifier::BOLD);
                buf.set_stringn(x, y, cut(text, room), room, style);
            }
            Row::Option(option, selected) if framing.menu => {
                let inner = Rect::new(area.x + 1, y, area.width - 2, 1);
                let marks = OptionMarks {
                    number: framing.number(option),
                    selected: *selected,
                    radio: framing.radio,
                    aside: framing.aside(option),
                };
                draw_menu_option(buf, inner, option, &marks, theme);
            }
            Row::Option(option, selected) => draw_option(buf, line, option, *selected, theme),
            Row::Type { token, input } => draw_typed(buf, line, token, input, theme),
            Row::Note(text) => {
                buf.set_stringn(x, y, cut(text, room), room, theme.faded);
            }
        }
    }
    if noted {
        let y = area.bottom() - 1 - inset - u16::try_from(note_rows).unwrap_or(u16::MAX);
        buf.set_stringn(x, y, RULE.repeat(room), room, theme.separator);
        if let Some((lead, text)) = framing.option_note {
            let (after, _) = buf.set_stringn(x, y + 1, lead, room, theme.faded);
            let left = usize::from(text_width.saturating_sub(after - x));
            if framing.wrap_notes {
                let lines = note_lines(lead, text).into_iter().take(note_rows - 1);
                for (y, line) in (y + 1..).zip(lines) {
                    buf.set_stringn(after, y, line, left, theme.your_turn);
                }
            } else {
                buf.set_stringn(after, y + 1, cut(text, left), left, theme.your_turn);
            }
        }
    }
}

/// `template` with each `{}` filled by the next of `names`, the names
/// sharing what `room` leaves after the template's own words: the shortest
/// takes all it needs from an even share, so only a name longer than what
/// remains for it is cut.
fn fit_title(template: &str, names: &[String], room: usize) -> String {
    if names.is_empty() {
        return template.to_string();
    }
    let words: Vec<&str> = template.split(TITLE_SLOT).collect();
    let mut left = room.saturating_sub(words.iter().map(|word| word.width()).sum());
    let mut shortest_first: Vec<usize> = (0..names.len()).collect();
    shortest_first.sort_by_key(|&at| names[at].width());
    let mut widths = vec![0; names.len()];
    for (taken, &at) in shortest_first.iter().enumerate() {
        let share = left / (names.len() - taken);
        widths[at] = names[at].width().min(share);
        left -= widths[at];
    }
    let mut title = String::new();
    for (at, word) in words.iter().enumerate() {
        if at > 0 {
            match names.get(at - 1) {
                Some(name) => title.push_str(&cut(name, widths[at - 1])),
                None => title.push_str(TITLE_SLOT),
            }
        }
        title.push_str(word);
    }
    title
}

/// Where `span` first stands in `text` as whole words, not inside a
/// longer word.
fn whole_word(text: &str, span: &str) -> Option<usize> {
    if span.is_empty() {
        return None;
    }
    text.match_indices(span).map(|(at, _)| at).find(|&at| {
        let before = text[..at].chars().next_back();
        let after = text[at + span.len()..].chars().next();
        !before.is_some_and(char::is_alphanumeric) && !after.is_some_and(char::is_alphanumeric)
    })
}

fn draw_option(buf: &mut Buffer, area: Rect, option: &DialogOption, selected: bool, theme: &Theme) {
    let mut style = if option.danger {
        theme.thread_failed
    } else {
        Style::new()
    };
    if selected {
        buf.set_style(area, theme.selection);
        buf.set_stringn(area.x, area.y, SELECTED_MARK, 1, theme.your_turn);
        style = style.add_modifier(Modifier::BOLD);
    }
    let room = usize::from(area.width.saturating_sub(2));
    buf.set_stringn(area.x + 2, area.y, cut(&option.label, room), room, style);
}

/// What a menu's option row shows besides its label.
struct OptionMarks<'a> {
    number: usize,
    selected: bool,
    radio: bool,
    aside: Option<&'a str>,
}

/// A menu's option across the whole inside of the frame: the mark in the
/// blank by the border, then its number or radio mark and its label, and
/// its aside against the text's right edge, the label cut short of it.
fn draw_menu_option(
    buf: &mut Buffer,
    inner: Rect,
    option: &DialogOption,
    marks: &OptionMarks,
    theme: &Theme,
) {
    let &OptionMarks {
        number,
        selected,
        radio,
        aside,
    } = marks;
    let mut style = if option.danger {
        theme.thread_failed
    } else {
        Style::new()
    };
    if selected {
        buf.set_style(inner, theme.selection);
        buf.set_stringn(inner.x, inner.y, SELECTED_MARK, 1, theme.your_turn);
        style = style.add_modifier(Modifier::BOLD);
    }
    let mark_style = if option.danger && !radio {
        theme.thread_failed.add_modifier(Modifier::BOLD)
    } else {
        theme.your_turn
    };
    let room = |x: u16| usize::from(inner.right().saturating_sub(x));
    let number_x = inner.x + 2;
    let mark = match (radio, selected) {
        (false, _) if number <= KEYED_OPTIONS => number.to_string(),
        (false, _) => String::new(),
        (true, true) => RADIO_ON.to_string(),
        (true, false) => RADIO_OFF.to_string(),
    };
    buf.set_stringn(number_x, inner.y, mark, room(number_x), mark_style);
    let label_x = number_x + 3;
    let text_end = inner.right().saturating_sub(1);
    let aside = aside.map(|aside| {
        let width = u16::try_from(aside.width()).unwrap_or(u16::MAX);
        (aside, text_end.saturating_sub(width).max(label_x))
    });
    let aside = aside.filter(|&(_, aside_x)| aside_x < text_end);
    let aside_x = aside.map_or(text_end, |(_, aside_x)| aside_x);
    if let Some((aside, aside_x)) = aside {
        let left = usize::from(text_end.saturating_sub(aside_x));
        buf.set_stringn(aside_x, inner.y, aside, left, theme.faded);
    }
    let label_room = match aside {
        Some(_) => usize::from(aside_x.saturating_sub(label_x)).saturating_sub(1),
        None => room(label_x).saturating_sub(1),
    };
    let label = cut(&option.label, label_room);
    buf.set_stringn(label_x, inner.y, label, label_room, style);
}

/// `Type <token>`, then the field on its own background to the end of
/// `area`, the cursor kept in view by dropping text from the left.
fn draw_typed(buf: &mut Buffer, area: Rect, token: &str, input: &TextArea, theme: &Theme) {
    let room = |x: u16| usize::from(area.right().saturating_sub(x));
    let (x, _) = buf.set_stringn(area.x, area.y, TYPE_LABEL, room(area.x), theme.your_turn);
    let (x, _) = buf.set_stringn(x, area.y, token, room(x), theme.your_turn);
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
    let (x, _) = buf.set_stringn(x, area.y, CURSOR, room(x), theme.cursor);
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

    fn quoted(lines: Vec<String>) -> Dialog {
        let mut dialog = delete_docs_token().menu().quoted("| ");
        dialog.body = lines;
        dialog
    }

    fn numbered(lines: usize) -> Vec<String> {
        (1..=lines).map(|n| format!("Line {n}.")).collect()
    }

    #[test]
    fn a_quoted_body_wraps_under_its_lead_and_keeps_its_blank_lines() {
        let dialog = quoted(vec![
            "one two three four".to_string(),
            String::new(),
            "five".to_string(),
        ]);
        assert_eq!(
            described(dialog.rows(12, 20)),
            [
                "| one two",
                "| three four",
                "| ",
                "| five",
                "",
                "> Keep it",
                "> Delete 'DOCS_TOKEN'"
            ]
        );
    }

    #[test]
    fn a_quoted_body_too_long_pages_under_where_it_stands_and_is_never_cut() {
        let dialog = quoted(numbered(10));
        let shown = |dialog: &Dialog| {
            let rows = described(dialog.rows(40, 6));
            assert!(!rows.iter().any(|row| row.contains(CUT_MARK)), "{rows:?}");
            assert_eq!(rows[4..], ["> Keep it", "> Delete 'DOCS_TOKEN'"]);
            rows[..4].to_vec()
        };
        assert_eq!(
            shown(&dialog),
            [
                "| Line 1.",
                "| Line 2.",
                "| Line 3.",
                "Lines 1-3 of 10, PgDn for more"
            ]
        );
        let mut dialog = dialog;
        dialog.on_key(PopupKey::PageDown);
        assert_eq!(
            shown(&dialog),
            [
                "| Line 3.",
                "| Line 4.",
                "| Line 5.",
                "Lines 3-5 of 10, PgUp/PgDn for more"
            ]
        );
        for _ in 0..10 {
            dialog.on_key(PopupKey::PageDown);
        }
        assert_eq!(
            shown(&dialog),
            [
                "| Line 8.",
                "| Line 9.",
                "| Line 10.",
                "Lines 8-10 of 10, PgUp for more"
            ]
        );
        for _ in 0..10 {
            dialog.on_key(PopupKey::PageUp);
        }
        assert_eq!(shown(&dialog)[0], "| Line 1.");
    }

    #[test]
    fn a_quoted_body_takes_the_notes_rows_before_it_would_page() {
        let dialog = quoted(numbered(3)).note(vec!["Same as /vault delete".to_string()]);
        assert_eq!(
            described(dialog.rows(40, 6)),
            [
                "| Line 1.",
                "| Line 2.",
                "| Line 3.",
                "",
                "> Keep it",
                "> Delete 'DOCS_TOKEN'"
            ]
        );
        assert_eq!(
            described(dialog.rows(40, 8))[4..],
            [
                "> Keep it",
                "> Delete 'DOCS_TOKEN'",
                "",
                "Same as /vault delete"
            ]
        );
    }

    #[test]
    fn the_page_keys_leave_a_dialog_that_quotes_nothing_as_it_was() {
        let mut dialog = delete_docs_token();
        dialog.body = numbered(6);
        let before = described(dialog.rows(40, 6));
        assert_eq!(dialog.on_key(PopupKey::PageDown), None);
        assert_eq!(dialog.on_key(PopupKey::PageUp), None);
        assert_eq!(described(dialog.rows(40, 6)), before);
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

    fn noted_menu() -> Dialog {
        let option = |label: &str| DialogOption {
            label: label.to_string(),
            danger: false,
        };
        Dialog::new(
            "Share it?",
            vec!["With Ann.".to_string()],
            vec![option("Once"), option("Always"), option("Never")],
            DIALOG_HINTS,
        )
        .menu()
        .aside(0, "--once")
        .aside(2, "/share refuse")
        .option_note(0, "Same as ", "/share grant --once")
        .option_note(1, "Same as ", "/share grant --always")
    }

    fn drawn_menu(dialog: &Dialog, theme: &Theme) -> Buffer {
        let area = Rect::new(0, 0, 80, 20);
        let mut buf = Buffer::empty(area);
        DialogView { dialog, theme }.render(area, &mut buf);
        buf
    }

    /// The column and row where `text` starts on screen.
    fn found(buf: &Buffer, text: &str) -> Option<(u16, u16)> {
        screen_of(buf).lines().zip(0u16..).find_map(|(row, y)| {
            let at = row.find(text)?;
            Some((u16::try_from(row[..at].chars().count()).unwrap(), y))
        })
    }

    #[test]
    fn a_menus_asides_end_at_the_text_edge_in_the_faded_colour() {
        let theme = dark_truecolor_theme();
        let buf = drawn_menu(&noted_menu(), &theme);
        for aside in ["--once", "/share refuse"] {
            let (x, y) = found(&buf, aside).unwrap_or_else(|| panic!("{aside} is not drawn"));
            let end = x + u16::try_from(aside.len()).unwrap();
            assert_eq!(buf[(end, y)].symbol(), " ", "{aside}");
            assert_eq!(buf[(end + 1, y)].symbol(), "│", "{aside}"); // debris-exempt: the border is drawn
            assert_eq!(buf[(x, y)].fg, theme.faded.fg.unwrap(), "{aside}");
        }
    }

    #[test]
    fn the_note_under_the_options_follows_the_highlight() {
        let theme = dark_truecolor_theme();
        let mut menu = noted_menu();
        let buf = drawn_menu(&menu, &theme);
        let (x, y) = found(&buf, "/share grant --once").expect("the first option's note");
        assert_eq!(buf[(x, y)].fg, theme.your_turn.fg.unwrap());
        let (lead, _) = found(&buf, "Same as").unwrap();
        assert_eq!(buf[(lead, y)].fg, theme.faded.fg.unwrap());
        assert_eq!(buf[(lead, y - 1)].symbol(), RULE);
        let noted_box = box_rows(&buf);

        menu.on_key(PopupKey::Down);
        let buf = drawn_menu(&menu, &theme);
        assert!(found(&buf, "/share grant --always").is_some());
        assert!(found(&buf, "/share grant --once").is_none());

        menu.on_key(PopupKey::Down);
        let buf = drawn_menu(&menu, &theme);
        assert!(found(&buf, "Same as").is_none());
        assert_eq!(box_rows(&buf), noted_box);
        assert_eq!(buf[(lead, y - 1)].symbol(), RULE);
    }

    fn box_rows(buf: &Buffer) -> (usize, usize) {
        let screen = screen_of(buf);
        let row_of = |corner: char| screen.lines().position(|row| row.contains(corner));
        (row_of('┌').unwrap(), row_of('└').unwrap()) // debris-exempt: drawn corners
    }

    #[test]
    fn wrapped_details_and_notes_carry_on_under_themselves_and_keep_the_box_height() {
        let detail = "a detail far too long for one row of a box this narrow, so it goes on";
        let note = "/share grant --once --for-everyone-who-asks --until-revoked --quietly";
        let mut menu = noted_menu()
            .detail(0, detail)
            .option_note(0, "Same as ", note)
            .wrap_details();
        let theme = dark_truecolor_theme();
        let buf = drawn_menu(&menu, &theme);
        let screen = screen_of(&buf);
        assert!(!screen.contains(CUT_MARK), "{screen}");
        let (detail_x, detail_y) = found(&buf, "a detail far").unwrap();
        let (more_x, _) = found(&buf, "so it goes on").unwrap();
        assert_eq!(more_x, detail_x);
        assert!(found(&buf, "so it goes on").unwrap().1 > detail_y);
        let (note_x, note_y) = found(&buf, "/share grant --once").unwrap();
        let (rest_x, rest_y) = found(&buf, "--until-revoked --quietly").unwrap();
        assert_eq!((rest_x, rest_y), (note_x, note_y + 1));
        assert_eq!(buf[(rest_x, rest_y)].fg, theme.your_turn.fg.unwrap());
        let wrapped_box = box_rows(&buf);

        menu.on_key(PopupKey::Down);
        let buf = drawn_menu(&menu, &theme);
        assert!(found(&buf, "/share grant --always").is_some());
        assert_eq!(box_rows(&buf), wrapped_box);
    }

    #[test]
    fn a_menu_too_short_for_the_note_keeps_every_option() {
        let menu = noted_menu();
        let area = Rect::new(0, 0, 80, 8);
        let mut buf = Buffer::empty(area);
        DialogView {
            dialog: &menu,
            theme: &Theme::fallback(true),
        }
        .render(area, &mut buf);
        for label in ["Once", "Always", "Never"] {
            assert!(found(&buf, label).is_some(), "{label}");
        }
        assert!(found(&buf, "Same as").is_none());
    }

    const TWELVE: [&str; 12] = [
        "Ann", "Ben", "Cat", "Dan", "Eve", "Fay", "Gus", "Hal", "Ivy", "Jon", "Kim", "Lou",
    ];

    fn twelve_way_menu() -> Dialog {
        let options = TWELVE
            .iter()
            .map(|label| DialogOption {
                label: (*label).to_string(),
                danger: false,
            })
            .collect();
        let mut menu = Dialog::new(
            "Pick one",
            vec!["Whose?".to_string()],
            options,
            DIALOG_HINTS,
        )
        .menu();
        for (index, label) in TWELVE.iter().enumerate() {
            menu = menu.option_note(index, "Same as ", format!("/pick {label}"));
        }
        menu
    }

    fn drawn_at(dialog: &Dialog, theme: &Theme, height: u16) -> Buffer {
        let area = Rect::new(0, 0, 80, height);
        let mut buf = Buffer::empty(area);
        DialogView { dialog, theme }.render(area, &mut buf);
        buf
    }

    #[test]
    fn a_menu_past_nine_numbers_only_its_first_nine() {
        let theme = dark_truecolor_theme();
        let buf = drawn_at(&twelve_way_menu(), &theme, 30);
        for (index, label) in TWELVE.iter().enumerate() {
            let (x, y) = found(&buf, label).unwrap_or_else(|| panic!("{label} is not drawn"));
            let number = buf[(x - 3, y)].symbol().to_string() + buf[(x - 2, y)].symbol();
            let expected = if index < 9 {
                format!("{} ", index + 1)
            } else {
                "  ".to_string()
            };
            assert_eq!(number, expected, "{label}");
        }
        assert!(found(&buf, "Same as /pick Ann").is_some());
    }

    #[test]
    fn a_menu_past_nine_takes_digits_for_the_first_nine_only() {
        for digit in 1..=9 {
            let mut menu = twelve_way_menu();
            let key = PopupKey::Act(char::from_digit(digit, 10).unwrap());
            let index = usize::try_from(digit).unwrap() - 1;
            assert_eq!(menu.on_key(key), Some(DialogAnswer::Chose(index)));
        }
        let mut menu = twelve_way_menu().selected(9);
        assert_eq!(menu.on_key(PopupKey::Act('0')), None);
        assert_eq!(menu.on_key(PopupKey::Enter), Some(DialogAnswer::Chose(9)));
    }

    #[test]
    fn arrows_and_enter_reach_a_menus_options_past_nine() {
        let mut menu = twelve_way_menu();
        for _ in 0..20 {
            assert_eq!(menu.on_key(PopupKey::Down), None);
        }
        assert_eq!(menu.on_key(PopupKey::Enter), Some(DialogAnswer::Chose(11)));
        assert_eq!(menu.on_key(PopupKey::Up), None);
        assert_eq!(menu.on_key(PopupKey::Enter), Some(DialogAnswer::Chose(10)));
    }

    #[test]
    fn a_short_menu_past_nine_scrolls_to_keep_the_highlight_and_its_note() {
        let theme = dark_truecolor_theme();
        let mut menu = twelve_way_menu();
        for _ in 0..TWELVE.len() {
            let buf = drawn_at(&menu, &theme, 12);
            let label = TWELVE[menu.highlighted()];
            let (x, y) = found(&buf, label).unwrap_or_else(|| panic!("{label} is not drawn"));
            assert_eq!(buf[(x - 5, y)].symbol(), SELECTED_MARK, "{label}");
            let note = format!("Same as /pick {label}");
            assert!(found(&buf, &note).is_some(), "{note}");
            menu.on_key(PopupKey::Down);
        }
        let buf = drawn_at(&menu, &theme, 12);
        assert!(found(&buf, "Ann").is_none());
    }

    #[test]
    fn a_menus_note_past_nine_follows_the_highlight_in_a_box_that_keeps_its_rows() {
        let theme = dark_truecolor_theme();
        let mut menu = twelve_way_menu().selected(9);
        let buf = drawn_at(&menu, &theme, 30);
        let (x, y) = found(&buf, "/pick Jon").expect("the tenth option's note");
        assert_eq!(buf[(x, y)].fg, theme.your_turn.fg.unwrap());
        let noted_box = box_rows(&buf);

        menu.on_key(PopupKey::Down);
        let buf = drawn_at(&menu, &theme, 30);
        assert!(found(&buf, "/pick Kim").is_some());
        assert!(found(&buf, "/pick Jon").is_none());
        assert_eq!(box_rows(&buf), noted_box);
    }

    #[test]
    fn a_narrow_menu_with_asides_draws_without_panicking() {
        let menu = noted_menu();
        for width in 1..=14 {
            let area = Rect::new(0, 0, width, 12);
            let mut buf = Buffer::empty(area);
            DialogView {
                dialog: &menu,
                theme: &Theme::fallback(true),
            }
            .render(area, &mut buf);
        }
    }

    #[test]
    fn a_plain_framed_menu_keeps_its_border_calm_and_its_danger_red() {
        let theme = dark_truecolor_theme();
        let options = vec![
            DialogOption {
                label: "Keep".to_string(),
                danger: false,
            },
            DialogOption {
                label: "Drop".to_string(),
                danger: true,
            },
        ];
        let menu = Dialog::new("Sure?", Vec::new(), options, DIALOG_HINTS).menu();
        let red = theme.thread_failed.fg.unwrap();
        let corner = |buf: &Buffer| {
            let (x, y) = found(buf, "Sure?").unwrap();
            buf[(x - 2, y)].fg
        };
        assert_eq!(corner(&drawn_menu(&menu, &theme)), red);
        let plain = drawn_menu(&menu.plain_frame(), &theme);
        assert_ne!(corner(&plain), red);
        let (x, y) = found(&plain, "Drop").unwrap();
        assert_eq!(plain[(x, y)].fg, red);
    }

    #[test]
    fn a_dialog_sized_by_share_keeps_its_share_of_the_screen_within_the_room() {
        let theme = dark_truecolor_theme();
        let box_width = |dialog: &Dialog, width: u16, height: u16| {
            let area = Rect::new(0, 0, width, height);
            let mut buf = Buffer::empty(area);
            DialogView {
                dialog,
                theme: &theme,
            }
            .render(area, &mut buf);
            let (x, y) = found(&buf, "Send it?").unwrap();
            let right = (x..width).find(|&at| buf[(at, y)].symbol() == "┐").unwrap(); // debris-exempt: the box's drawn corner
            right + 1 - (x - 2)
        };
        let shared = three_way_menu().width_share(80);
        assert_eq!(box_width(&shared, 120, 36), 80);
        assert_eq!(box_width(&shared, 160, 48), 106);
        assert_eq!(box_width(&shared, 80, 24), 76);
        let fixed = three_way_menu().width(60);
        assert_eq!(box_width(&fixed, 160, 48), 60);
        assert_eq!(box_width(&fixed.width_share(80), 160, 48), 106);
    }

    #[test]
    fn a_bold_span_is_bold_only_where_it_first_stands_as_whole_words() {
        let theme = dark_truecolor_theme();
        let dialog = Dialog::new(
            "Send it?",
            vec!["Ann reviews review now and review later.".to_string()],
            vec![DialogOption {
                label: "Send".to_string(),
                danger: false,
            }],
            DIALOG_HINTS,
        )
        .menu()
        .bold_span("review");
        let buf = drawn_menu(&dialog, &theme);
        let bold = |x: u16, y: u16| buf[(x, y)].modifier.contains(Modifier::BOLD);
        let (x, y) = found(&buf, "Ann reviews").unwrap();
        let word = |at: usize| x + u16::try_from(at).unwrap();
        assert!(!bold(word(4), y), "inside a longer word");
        assert!((12..18).all(|at| bold(word(at), y)));
        assert!(!bold(word(18), y));
        assert!(!bold(word(27), y), "past its first stand");
        assert!(!bold(x, y));
    }

    #[test]
    fn a_bold_span_found_nowhere_leaves_the_body_plain() {
        assert_eq!(whole_word("reviews and previews", "review"), None);
        assert_eq!(whole_word("a review", ""), None);
        assert_eq!(whole_word("(review)", "review"), Some(1));
    }

    #[test]
    fn title_names_are_whole_with_room_and_only_the_longer_is_cut_without() {
        let names = ["a-rather-long-name".to_string(), "Bo".to_string()];
        let template = "Keep {} ({}) out";
        assert_eq!(
            fit_title(template, &names, 40),
            "Keep a-rather-long-name (Bo) out"
        );
        assert_eq!(fit_title(template, &names, 20), "Keep a-rat… (Bo) out"); // debris-exempt: the drawn cut mark
        assert_eq!(fit_title(template, &names, 16), "Keep a… (Bo) out"); // debris-exempt: the drawn cut mark
        assert_eq!(fit_title(template, &[], 4), template);
    }

    #[test]
    fn a_menu_fills_its_title_names_at_the_width_it_is_drawn() {
        let theme = dark_truecolor_theme();
        let dialog = Dialog::new(
            "Keep {} out",
            Vec::new(),
            vec![DialogOption {
                label: "Keep".to_string(),
                danger: false,
            }],
            DIALOG_HINTS,
        )
        .menu()
        .title_names(vec!["review".to_string()]);
        let buf = drawn_menu(&dialog, &theme);
        assert!(found(&buf, " Keep review out ").is_some());
    }

    #[test]
    fn a_radio_menu_fills_the_mark_of_the_highlighted_option_only() {
        let theme = dark_truecolor_theme();
        let mut menu = three_way_menu().radio();
        let marks = |menu: &Dialog| {
            let buf = drawn_menu(menu, &theme);
            ["Send", "Edit", "Cancel"].map(|label| {
                let (x, y) = found(&buf, &format!("{label}  ")).unwrap();
                buf[(x - 3, y)].symbol().to_string()
            })
        };
        assert_eq!(marks(&menu), [RADIO_ON, RADIO_OFF, RADIO_OFF]);
        menu.on_key(PopupKey::Down);
        assert_eq!(marks(&menu), [RADIO_OFF, RADIO_ON, RADIO_OFF]);
        let radios = drawn_menu(&menu, &theme);
        let (x, y) = found(&radios, "Edit  ").unwrap();
        assert_eq!(radios[(x - 5, y)].symbol(), SELECTED_MARK);
        for mark in [x - 5, x - 3] {
            assert_eq!(radios[(mark, y)].fg, theme.your_turn.fg.unwrap());
        }
        assert_eq!(
            menu.on_key(PopupKey::Act('3')),
            Some(DialogAnswer::Chose(2))
        );

        let numbered = drawn_menu(&three_way_menu(), &theme);
        let (x, y) = found(&numbered, "Edit").unwrap();
        assert_eq!(numbered[(x - 3, y)].symbol(), "2");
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
