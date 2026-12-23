//! A form of text, secret, select and list fields.

use crate::tui::new_field;
use crate::tui::notices::cut;
use crate::tui::popups::PopupKey;
use crate::tui::theme::Theme;
use crate::tui::thread_tree::window_start;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::{Margin, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::widgets::Widget;
use ratatui_textarea::TextArea;
use std::cell::Cell;
use std::fmt;
use unicode_width::UnicodeWidthStr;

/// The columns a label gets before the value column, unless the form
/// sets its own.
const LABEL_WIDTH: u16 = 18;
const REQUIRED: &str = "Required.";
const REQUIRED_MARK: &str = " *";
const ADD: &str = "+ add";
const MARK: &str = "▸";
const CURSOR: &str = "▏";
const ERROR: &str = "✗ ";
const ERROR_INDENT: &str = "  ";
const OK: &str = "✓ ";
const WARN: &str = "⚠ ";
const THUMB: &str = "┃";

/// One entry of a form: an input, or a section heading or a note drawn
/// between the inputs.
pub(crate) struct Field {
    label: String,
    kind: Kind,
    required: bool,
    locked: bool,
    placeholder: Option<String>,
    help: Option<String>,
    error: Option<String>,
}

enum Kind {
    Section,
    Note,
    Text {
        input: Box<TextArea<'static>>,
        masked: bool,
    },
    Select {
        options: Vec<String>,
        chosen: usize,
    },
    List(Vec<Item>),
}

struct Item {
    input: TextArea<'static>,
    tag: Option<Tag>,
}

impl Item {
    fn new(text: &str) -> Self {
        Self {
            input: input(false, text),
            tag: None,
        }
    }
}

/// A mark at the right of a list item, such as whether the secret it
/// names is in the vault.
pub(crate) enum Tag {
    Ok(String),
    Warn(String),
}

/// What an input holds; a select gives its chosen option as text, a
/// secret field its text as a `Secret` and a list leaves out its empty
/// items.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Value {
    Text(String),
    Secret(Secret),
    Items(Vec<String>),
}

/// A secret field's text, printed by `Debug` as `***` so a log line or a
/// failed assertion does not show it.
#[derive(PartialEq, Eq)]
pub(crate) struct Secret(String);

impl Secret {
    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("***")
    }
}

fn input(masked: bool, text: &str) -> TextArea<'static> {
    let mut input = new_field(masked);
    input.insert_str(text);
    input
}

impl Field {
    fn new(label: &str, kind: Kind) -> Self {
        Self {
            label: label.to_string(),
            kind,
            required: false,
            locked: false,
            placeholder: None,
            help: None,
            error: None,
        }
    }

    pub(crate) fn section(title: &str) -> Self {
        Self::new(title, Kind::Section)
    }

    pub(crate) fn note(text: &str) -> Self {
        Self::new(text, Kind::Note)
    }

    pub(crate) fn text(label: &str, value: &str) -> Self {
        Self::text_kind(label, value, false)
    }

    /// A text field drawn with a `*` per character.
    pub(crate) fn secret(label: &str, value: &str) -> Self {
        Self::text_kind(label, value, true)
    }

    fn text_kind(label: &str, value: &str, masked: bool) -> Self {
        let input = Box::new(input(masked, value));
        Self::new(label, Kind::Text { input, masked })
    }

    /// A choice of `options`, starting on the one at `chosen`, or on the
    /// last when `chosen` is past it. With no options it shows and gives
    /// an empty value.
    pub(crate) fn select(label: &str, options: &[&str], chosen: usize) -> Self {
        let chosen = chosen.min(options.len().saturating_sub(1));
        let options = options.iter().map(|option| option.to_string()).collect();
        Self::new(label, Kind::Select { options, chosen })
    }

    /// Repeatable items, followed by a row that adds one.
    pub(crate) fn list(label: &str, items: &[&str]) -> Self {
        Self::new(
            label,
            Kind::List(items.iter().map(|item| Item::new(item)).collect()),
        )
    }

    pub(crate) fn required(mut self) -> Self {
        self.required = true;
        self
    }

    /// Shown faded and skipped by the focus, so it cannot be changed.
    pub(crate) fn locked(mut self) -> Self {
        self.locked = true;
        self
    }

    /// Shown faded while the field is empty.
    pub(crate) fn placeholder(mut self, text: &str) -> Self {
        self.placeholder = Some(text.to_string());
        self
    }

    pub(crate) fn help(mut self, text: &str) -> Self {
        self.help = Some(text.to_string());
        self
    }

    /// Marks a list's item at `item`.
    pub(crate) fn tag(mut self, item: usize, tag: Tag) -> Self {
        if let Kind::List(items) = &mut self.kind
            && let Some(item) = items.get_mut(item)
        {
            item.tag = Some(tag);
        }
        self
    }

    fn is_input(&self) -> bool {
        !matches!(self.kind, Kind::Section | Kind::Note)
    }

    /// How many places in it the focus can be: one per list item plus
    /// the add row, one for any other input.
    fn stops(&self) -> usize {
        match &self.kind {
            _ if self.locked => 0,
            Kind::Section | Kind::Note => 0,
            Kind::List(items) => items.len() + 1,
            Kind::Text { .. } | Kind::Select { .. } => 1,
        }
    }

    fn is_empty(&self) -> bool {
        match &self.kind {
            Kind::Text { input, .. } => input.is_empty(),
            Kind::List(items) => items.iter().all(|item| item.input.is_empty()),
            Kind::Section | Kind::Note | Kind::Select { .. } => false,
        }
    }
}

/// A place the focus can be: a field, and in a list the item, where the
/// slot after the last item is the add row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stop {
    field: usize,
    slot: usize,
}

/// A row of the laid-out form, before it is windowed to the area.
enum Row {
    Blank,
    Banner { text: String, first: bool },
    Section(usize),
    Note(String),
    Value(Stop),
    Error { text: String, first: bool },
    Help(String),
}

fn wrapped(text: &str, width: usize) -> Vec<String> {
    textwrap::wrap(text, width.max(1))
        .into_iter()
        .map(|line| line.into_owned())
        .collect()
}

/// What a key did to a form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FormEvent {
    /// Ctrl+S: save what the form holds.
    Submit,
    /// The form used the key.
    Taken,
    /// The form had no use for the key, as with Esc or an action letter.
    Unused,
}

/// A form's fields, the one with the focus and the banner over them.
pub(crate) struct FormState {
    fields: Vec<Field>,
    focus: Option<Stop>,
    banner: Option<String>,
    label_width: u16,
    /// The first row shown while no input has the focus, as in a form
    /// of locked fields only; with the focus, the focus places the rows.
    scroll: usize,
    /// The rows and the highest first row of the last frame drawn, what
    /// a scroll moves by and stops at.
    page: Cell<usize>,
    bottom: Cell<usize>,
}

impl FormState {
    /// The focus starts on the first field that takes it.
    pub(crate) fn new(fields: Vec<Field>) -> Self {
        let mut state = Self {
            fields,
            focus: None,
            banner: None,
            label_width: LABEL_WIDTH,
            scroll: 0,
            page: Cell::new(0),
            bottom: Cell::new(0),
        };
        state.focus = state.stops().first().copied();
        state
    }

    pub(crate) fn label_width(mut self, width: u16) -> Self {
        self.label_width = width;
        self
    }

    /// An error over the whole form, drawn above the first field.
    pub(crate) fn set_banner(&mut self, banner: Option<String>) {
        self.banner = banner;
    }

    /// The error under the input labelled `label`; editing it clears it.
    pub(crate) fn set_error(&mut self, label: &str, error: Option<String>) {
        if let Some(field) = self
            .fields
            .iter_mut()
            .find(|field| field.is_input() && field.label == label)
        {
            field.error = error;
        }
    }

    /// Marks each item of the list labelled `label` with what `tag` makes
    /// of its text, so the marks follow an edit without a rebuild.
    pub(crate) fn set_tags(&mut self, label: &str, tag: impl Fn(&str) -> Option<Tag>) {
        let Some(Kind::List(items)) = self
            .fields
            .iter_mut()
            .find(|field| field.label == label)
            .map(|field| &mut field.kind)
        else {
            return;
        };
        for item in items {
            item.tag = tag(&item.input.lines().join("\n"));
        }
    }

    /// Replaces the notes that end the form with `notes`.
    pub(crate) fn set_notes(&mut self, notes: &[String]) {
        let kept = self
            .fields
            .iter()
            .rposition(|field| !matches!(field.kind, Kind::Note))
            .map_or(0, |at| at + 1);
        self.fields.truncate(kept);
        self.fields
            .extend(notes.iter().map(|note| Field::note(note)));
    }

    /// Applies a key; `false` when the form has no use for it, as with
    /// Esc or an action letter. Tab and Down move to the next input,
    /// wrapping at the end; sections, notes and locked fields are
    /// passed over. Delete on a list item removes the item.
    /// With no input to focus, the moving and page keys scroll instead.
    pub(crate) fn handle(&mut self, key: PopupKey) -> bool {
        if self.focus.is_none() {
            return self.scroll(key);
        }
        match key {
            PopupKey::Tab | PopupKey::Down => self.step(true),
            PopupKey::BackTab | PopupKey::Up => self.step(false),
            PopupKey::Left => self.turn(false),
            PopupKey::Right => self.turn(true),
            PopupKey::Enter => self.enter(),
            PopupKey::Space => self.type_key(KeyEvent::from(KeyCode::Char(' '))),
            PopupKey::Text(key) => {
                (key.code == KeyCode::Delete && self.remove_item()) || self.type_key(key)
            }
            PopupKey::Act(_)
            | PopupKey::PageUp
            | PopupKey::PageDown
            | PopupKey::Filter
            | PopupKey::Esc => false,
        }
    }

    /// Applies a key as `handle` does, except Ctrl+S, which asks to save.
    /// The form checks nothing on it; the caller validates with `submit`.
    #[cfg_attr(not(test), expect(dead_code, reason = "TASK-1818: compose uses it"))]
    pub(crate) fn on_key(&mut self, key: PopupKey) -> FormEvent {
        match key {
            PopupKey::Text(event)
                if event.code == KeyCode::Char('s')
                    && event.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                FormEvent::Submit
            }
            key if self.handle(key) => FormEvent::Taken,
            _ => FormEvent::Unused,
        }
    }

    /// Whether every required field is filled. If one is not, the first
    /// empty one takes the focus and shows an error. Locked fields are
    /// not the user's to fill, so they never fail it.
    pub(crate) fn submit(&mut self) -> bool {
        let Some(field) = self
            .fields
            .iter()
            .position(|field| field.required && !field.locked && field.is_empty())
        else {
            return true;
        };
        self.fields[field].error = Some(REQUIRED.to_string());
        self.focus_field(field);
        false
    }

    /// Adds `field` after the others and gives it the focus, as for a
    /// question that follows from an answer.
    pub(crate) fn append(&mut self, field: Field) {
        self.fields.push(field);
        self.focus_field(self.fields.len() - 1);
    }

    /// Removes the focused list item, moving the focus to the row after
    /// it; `false` when the focus is not on an item. `handle` calls it
    /// for Delete.
    pub(crate) fn remove_item(&mut self) -> bool {
        let Some(stop) = self.focus else {
            return false;
        };
        let Kind::List(items) = &mut self.fields[stop.field].kind else {
            return false;
        };
        if stop.slot >= items.len() {
            return false;
        }
        items.remove(stop.slot);
        true
    }

    /// What the input labelled `label` holds.
    pub(crate) fn value(&self, label: &str) -> Option<Value> {
        let field = self
            .fields
            .iter()
            .find(|field| field.is_input() && field.label == label)?;
        match &field.kind {
            Kind::Section | Kind::Note => None,
            Kind::Text { input, masked } => {
                let text = input.lines().join("\n");
                Some(if *masked {
                    Value::Secret(Secret(text))
                } else {
                    Value::Text(text)
                })
            }
            Kind::Select { options, chosen } => Some(Value::Text(
                options.get(*chosen).cloned().unwrap_or_default(),
            )),
            Kind::List(items) => Some(Value::Items(
                items
                    .iter()
                    .filter(|item| !item.input.is_empty())
                    .map(|item| item.input.lines().join("\n"))
                    .collect(),
            )),
        }
    }

    /// The rows shown out of all of them, as `1-22/25`, when the form
    /// does not fit `area`, the area `FormView` is rendered into; the
    /// caller puts it in the frame's title.
    pub(crate) fn scroll_range(&self, area: Rect) -> Option<String> {
        let body = area.inner(Margin::new(1, 1));
        let rows = self.rows(body.width);
        let height = usize::from(body.height);
        if rows.len() <= height {
            return None;
        }
        let top = self.top(&rows, height);
        Some(format!("{}-{}/{}", top + 1, top + height, rows.len()))
    }

    fn stops(&self) -> Vec<Stop> {
        self.fields
            .iter()
            .enumerate()
            .flat_map(|(field, entry)| (0..entry.stops()).map(move |slot| Stop { field, slot }))
            .collect()
    }

    fn focus_field(&mut self, field: usize) {
        if let Some(stop) = self.stops().into_iter().find(|stop| stop.field == field) {
            self.focus = Some(stop);
        }
    }

    fn scroll(&mut self, key: PopupKey) -> bool {
        let page = isize::try_from(self.page.get().saturating_sub(1).max(1)).unwrap_or(isize::MAX);
        let delta = match key {
            PopupKey::Tab | PopupKey::Down => 1,
            PopupKey::BackTab | PopupKey::Up => -1,
            PopupKey::PageDown => page,
            PopupKey::PageUp => -page,
            _ => return false,
        };
        self.scroll = self
            .scroll
            .saturating_add_signed(delta)
            .min(self.bottom.get());
        true
    }

    fn step(&mut self, forward: bool) -> bool {
        let stops = self.stops();
        let Some(at) = self
            .focus
            .and_then(|focus| stops.iter().position(|stop| *stop == focus))
        else {
            return false;
        };
        let next = if forward {
            at + 1
        } else {
            at + stops.len() - 1
        };
        self.focus = Some(stops[next % stops.len()]);
        true
    }

    /// Left and Right: a select's previous or next option, or the cursor
    /// of a text field.
    fn turn(&mut self, forward: bool) -> bool {
        let Some(stop) = self.focus else {
            return false;
        };
        match &mut self.fields[stop.field].kind {
            Kind::Select { options, chosen } => {
                let count = options.len();
                if count == 0 {
                    return false;
                }
                *chosen = (*chosen + if forward { 1 } else { count - 1 }) % count;
                true
            }
            _ => {
                let code = if forward {
                    KeyCode::Right
                } else {
                    KeyCode::Left
                };
                self.type_key(KeyEvent::from(code))
            }
        }
    }

    /// Enter adds an item on a list's add row; on any other input it
    /// moves on as Tab does.
    fn enter(&mut self) -> bool {
        let Some(stop) = self.focus else {
            return false;
        };
        match &mut self.fields[stop.field].kind {
            Kind::List(items) if stop.slot == items.len() => {
                items.push(Item::new(""));
                true
            }
            _ => self.step(true),
        }
    }

    /// A key for the focused input's text. A character typed on a list's
    /// add row starts a new item.
    fn type_key(&mut self, key: KeyEvent) -> bool {
        let Some(stop) = self.focus else {
            return false;
        };
        let Field { kind, error, .. } = &mut self.fields[stop.field];
        let input = match kind {
            Kind::Text { input, .. } => input,
            Kind::List(items) => {
                if stop.slot == items.len() {
                    if !matches!(key.code, KeyCode::Char(_)) {
                        return false;
                    }
                    items.push(Item::new(""));
                }
                &mut items[stop.slot].input
            }
            Kind::Section | Kind::Note | Kind::Select { .. } => return false,
        };
        if input.input(key) {
            *error = None;
        }
        true
    }

    /// Lays the form out `width` columns wide: the banner, then each
    /// field with a blank row between fields, a section after a blank
    /// row, and a field's error and help lines under its value.
    fn rows(&self, width: u16) -> Vec<Row> {
        let width = usize::from(width);
        let room = width.saturating_sub(usize::from(self.label_width) + 2);
        let mut rows = Vec::new();
        if let Some(banner) = &self.banner {
            let lines = wrapped(banner, width.saturating_sub(ERROR.width()));
            rows.extend(lines.into_iter().enumerate().map(|(at, text)| Row::Banner {
                text,
                first: at == 0,
            }));
            rows.push(Row::Blank);
        }
        for (field, entry) in self.fields.iter().enumerate() {
            match &entry.kind {
                Kind::Section => {
                    if rows.last().is_some_and(|row| !matches!(row, Row::Blank)) {
                        rows.push(Row::Blank);
                    }
                    rows.push(Row::Section(field));
                }
                Kind::Note => rows.extend(wrapped(&entry.label, width).into_iter().map(Row::Note)),
                kind => {
                    if rows
                        .last()
                        .is_some_and(|row| !matches!(row, Row::Blank | Row::Section(_)))
                    {
                        rows.push(Row::Blank);
                    }
                    let slots = match kind {
                        Kind::List(items) => items.len() + 1,
                        _ => 1,
                    };
                    rows.extend((0..slots).map(|slot| Row::Value(Stop { field, slot })));
                    if let Some(error) = &entry.error {
                        let lines = wrapped(error, room.saturating_sub(ERROR.width()));
                        rows.extend(lines.into_iter().enumerate().map(|(at, text)| Row::Error {
                            text,
                            first: at == 0,
                        }));
                    }
                    if let Some(help) = &entry.help {
                        rows.extend(wrapped(help, room).into_iter().map(Row::Help));
                    }
                }
            }
        }
        rows
    }

    /// The first row shown in `height` rows: far enough down to show the
    /// focused input with its error and help lines, and on the last input
    /// the notes after it too. With no focus, where the form is scrolled.
    fn top(&self, rows: &[Row], height: usize) -> usize {
        let bottom = rows.len().saturating_sub(height);
        let Some(focus) = self.focus else {
            return self.scroll.min(bottom);
        };
        let Some(start) = rows
            .iter()
            .position(|row| matches!(row, Row::Value(stop) if *stop == focus))
        else {
            return 0;
        };
        let end = if self.stops().last() == Some(&focus) {
            rows.len()
        } else {
            let under = rows[start + 1..]
                .iter()
                .take_while(|row| matches!(row, Row::Error { .. } | Row::Help(_)))
                .count();
            start + 1 + under
        };
        window_start(end - 1, height).min(start).min(bottom)
    }
}

/// Draws a form into the area inside its frame, and a scroll thumb on
/// the column just right of that area, the frame's right border.
pub(crate) struct FormView<'a> {
    pub(crate) state: &'a FormState,
    pub(crate) theme: &'a Theme,
}

impl Widget for FormView<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let body = area.inner(Margin::new(1, 1)).intersection(*buf.area());
        if body.is_empty() {
            return;
        }
        let rows = self.state.rows(body.width);
        let height = usize::from(body.height);
        self.state.page.set(height);
        self.state.bottom.set(rows.len().saturating_sub(height));
        let top = self.state.top(&rows, height);
        for (row, y) in rows.iter().skip(top).take(height).zip(body.y..) {
            self.draw_row(row, Rect::new(body.x, y, body.width, 1), buf);
        }
        if rows.len() > height {
            let thumb = (height * height / rows.len()).max(1);
            let at = top * (height - thumb) / (rows.len() - height);
            for y in (body.y..body.bottom()).skip(at).take(thumb) {
                if let Some(cell) = buf.cell_mut((area.right(), y)) {
                    cell.set_symbol(THUMB)
                        .set_style(self.theme.option_highlight);
                }
            }
        }
    }
}

impl FormView<'_> {
    fn error_style(&self) -> Style {
        self.theme.thread_failed.add_modifier(Modifier::BOLD)
    }

    fn value_x(&self, line: Rect) -> u16 {
        line.x
            .saturating_add(self.state.label_width)
            .saturating_add(2)
    }

    fn draw_row(&self, row: &Row, line: Rect, buf: &mut Buffer) {
        let width = usize::from(line.width);
        let value_x = self.value_x(line);
        let room = usize::from(line.right().saturating_sub(value_x));
        match row {
            Row::Blank => {}
            Row::Banner { text, first } => {
                let prefix = if *first { ERROR } else { ERROR_INDENT };
                let text = format!("{prefix}{text}");
                buf.set_stringn(line.x, line.y, text, width, self.error_style());
            }
            Row::Section(field) => {
                let title = &self.state.fields[*field].label;
                buf.set_stringn(line.x, line.y, title, width, self.theme.heading);
            }
            Row::Note(text) => {
                buf.set_stringn(line.x, line.y, text, width, self.theme.faded);
            }
            Row::Error { text, first } => {
                let prefix = if *first { ERROR } else { ERROR_INDENT };
                let text = format!("{prefix}{text}");
                buf.set_stringn(value_x, line.y, text, room, self.error_style());
            }
            Row::Help(text) => {
                buf.set_stringn(value_x, line.y, text, room, self.theme.faded);
            }
            Row::Value(stop) => self.draw_value(*stop, line, buf),
        }
    }

    fn draw_value(&self, stop: Stop, line: Rect, buf: &mut Buffer) {
        let theme = self.theme;
        let field = &self.state.fields[stop.field];
        let focus = self.state.focus;
        if stop.slot == 0 {
            let focused = focus.is_some_and(|focus| focus.field == stop.field);
            self.draw_label(field, focused, line, buf);
        }
        let focused = focus == Some(stop);
        if focused {
            let marker_x = line.x.saturating_add(self.state.label_width);
            buf.set_stringn(marker_x, line.y, MARK, MARK.width(), theme.option_highlight);
        }
        let x = self.value_x(line);
        let room = usize::from(line.right().saturating_sub(x));
        let style = if field.locked {
            theme.faded
        } else {
            Style::new()
        };
        match &field.kind {
            Kind::Section | Kind::Note => {}
            Kind::Text { input, .. } => {
                let placeholder = field.placeholder.as_deref();
                self.draw_input(input, placeholder, focused, style, (x, line.y, room), buf);
            }
            Kind::Select { options, chosen } => {
                let option = options.get(*chosen).map_or("", String::as_str);
                let text = format!("‹ {option} ›"); // debris-exempt: the select's brackets
                buf.set_stringn(x, line.y, cut(&text, room), room, style);
            }
            Kind::List(items) => match items.get(stop.slot) {
                Some(item) => {
                    let mut room = room;
                    if let Some(tag) = &item.tag {
                        let (text, tag_style) = match tag {
                            Tag::Ok(text) => (format!("{OK}{text}"), theme.thread_completed),
                            Tag::Warn(text) => (
                                format!("{WARN}{text}"),
                                theme.thread_running.add_modifier(Modifier::BOLD),
                            ),
                        };
                        let tag_width = u16::try_from(text.width()).unwrap_or(u16::MAX);
                        let tag_x = line
                            .right()
                            .saturating_sub(tag_width.saturating_add(1))
                            .max(x);
                        buf.set_stringn(tag_x, line.y, &text, room, tag_style);
                        room = usize::from(tag_x.saturating_sub(x + 1));
                    }
                    self.draw_input(&item.input, None, focused, style, (x, line.y, room), buf);
                }
                None => {
                    buf.set_stringn(x, line.y, ADD, room, theme.faded);
                }
            },
        }
    }

    /// The label, cut to leave a column before the value column, and a
    /// `*` after it on a required field.
    fn draw_label(&self, field: &Field, focused: bool, line: Rect, buf: &mut Buffer) {
        let theme = self.theme;
        let mark = if field.required { REQUIRED_MARK } else { "" };
        let room = usize::from(self.state.label_width)
            .saturating_sub(mark.width() + 1)
            .min(usize::from(line.width));
        let style = if focused {
            theme.option_highlight
        } else if field.locked {
            theme.faded
        } else {
            Style::new()
        };
        let (x, _) = buf.set_stringn(line.x, line.y, cut(&field.label, room), room, style);
        if field.required {
            let required = theme.thread_running.add_modifier(Modifier::BOLD);
            let room = usize::from(line.right().saturating_sub(x));
            buf.set_stringn(x, line.y, mark, room, required);
        }
    }

    /// A text input's line. The focused one shows the cursor and keeps
    /// it in view, dropping text from the left as needed.
    fn draw_input(
        &self,
        input: &TextArea<'static>,
        placeholder: Option<&str>,
        focused: bool,
        style: Style,
        (x, y, room): (u16, u16, usize),
        buf: &mut Buffer,
    ) {
        let faded = self.theme.faded;
        let (row, col) = (input.cursor().0, input.cursor().1);
        let line = input.lines().get(row).map_or("", String::as_str);
        let shown: String = match input.mask_char() {
            Some(mask) => line.chars().map(|_| mask).collect(),
            None => line.to_string(),
        };
        if !focused {
            match placeholder {
                Some(placeholder) if shown.is_empty() => {
                    buf.set_stringn(x, y, cut(placeholder, room), room, faded);
                }
                _ => {
                    buf.set_stringn(x, y, cut(&shown, room), room, style);
                }
            }
            return;
        }
        let split = shown
            .char_indices()
            .nth(col)
            .map_or(shown.len(), |(at, _)| at);
        let (mut before, after) = shown.split_at(split);
        while before.width() + CURSOR.width() > room {
            let mut chars = before.chars();
            if chars.next().is_none() {
                break;
            }
            before = chars.as_str();
        }
        let (x, _) = buf.set_stringn(x, y, before, room, style);
        let room = room.saturating_sub(before.width());
        let (x, _) = buf.set_stringn(x, y, CURSOR, room, self.theme.option_highlight);
        let room = room.saturating_sub(CURSOR.width());
        match placeholder {
            Some(placeholder) if shown.is_empty() => {
                buf.set_stringn(x, y, placeholder, room, faded);
            }
            _ => {
                buf.set_stringn(x, y, after, room, style);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::text::Line;
    use ratatui::widgets::Block;

    const TRANSPORT_HELP: &str = "←→ stdio / http / sse. Sets which fields follow."; // debris-exempt: the arrow keys it names
    const MCP_HINT: &str = "Tab next  ⇧Tab back  Ctrl+S save  Esc cancel"; // debris-exempt: the Shift key glyph

    /// The frame a test draws a form in, as the pop-up that owns the form
    /// would: a title, the command and the scroll range on the right of
    /// the top border, and the keys on the bottom one.
    struct Fixture {
        title: &'static str,
        command: &'static str,
        hint: &'static str,
        width: u16,
    }

    const MCP_ADD: Fixture = Fixture {
        title: "Add an MCP server",
        command: "/mcp add",
        hint: MCP_HINT,
        width: 76,
    };

    const MCP_ADD_STDIO: Fixture = Fixture {
        hint: "Tab next  ⇧Tab back  Del remove item  Ctrl+S save  Esc cancel", // debris-exempt: the Shift key glyph
        ..MCP_ADD
    };

    const VAULT_ADD: Fixture = Fixture {
        title: "Add a secret",
        command: ".vault add",
        hint: "Tab next  Ctrl+S save  Esc cancel",
        width: 64,
    };

    const AGENT_VARIABLES: Fixture = Fixture {
        title: "Start writer: new session",
        command: ".agent writer …", // debris-exempt: the title's ellipsis
        hint: "Tab next  ⇧Tab back  Ctrl+S start  Esc back", // debris-exempt: the Shift key glyph
        width: 76,
    };

    /// The frame sized as the screens size it: as tall as the form up to
    /// ten rows short of the terminal, one row below the top.
    fn draw(
        state: &FormState,
        fixture: &Fixture,
        width: u16,
        height: u16,
        no_color: bool,
    ) -> Terminal<TestBackend> {
        let box_width = fixture.width.min(width - 4);
        let rows = u16::try_from(state.rows(box_width - 4).len()).unwrap();
        let popup = Rect::new(
            (width - box_width) / 2,
            1,
            box_width,
            (rows + 4).min(height - 10),
        );
        let inner = Block::bordered().inner(popup);
        let right: Vec<String> = [Some(fixture.command.to_string()), state.scroll_range(inner)]
            .into_iter()
            .flatten()
            .map(|text| format!(" {text} "))
            .collect();
        let block = Block::bordered()
            .title(format!(" {} ", fixture.title))
            .title(Line::from(right.join("─")).right_aligned())
            .title_bottom(format!(" {} ", fixture.hint));
        let theme = Theme::fallback(no_color);
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| {
                frame.render_widget(block, popup);
                frame.render_widget(
                    FormView {
                        state,
                        theme: &theme,
                    },
                    inner,
                );
            })
            .unwrap();
        terminal
    }

    fn text(terminal: &Terminal<TestBackend>) -> String {
        terminal.backend().to_string()
    }

    fn focus(state: &mut FormState, label: &str, slot: usize) {
        let field = state
            .fields
            .iter()
            .position(|field| field.is_input() && field.label == label)
            .unwrap();
        state.focus = Some(Stop { field, slot });
    }

    fn focused(state: &FormState) -> (&str, usize) {
        let stop = state.focus.unwrap();
        (state.fields[stop.field].label.as_str(), stop.slot)
    }

    fn key(code: KeyCode) -> PopupKey {
        PopupKey::Text(KeyEvent::from(code))
    }

    fn type_text(state: &mut FormState, text: &str) {
        for c in text.chars() {
            assert!(state.handle(key(KeyCode::Char(c))));
        }
    }

    fn mcp_add_stdio() -> FormState {
        let mut state = FormState::new(vec![
            Field::section("Server"),
            Field::text("Name", "sqlite").required(),
            Field::select("Transport", &["stdio", "http", "sse"], 0).help(TRANSPORT_HELP),
            Field::select(
                "Save to",
                &[
                    "user · ~/.config/coyote/mcp.json",
                    "workspace · .coyote/mcp.json",
                ],
                0,
            ),
            Field::section("Command"),
            Field::text("Command", "mcp-sqlite").required(),
            Field::list("Arguments", &["--db", "{{SQLITE_DB_PATH}}"])
                .tag(1, Tag::Warn("not in vault".to_string())),
            Field::text("Working dir", "").placeholder("(current directory)"),
            Field::list("Environment", &["LOG_LEVEL=info"]),
            Field::note(
                "On save, coyote asks for 'SQLITE_DB_PATH' and adds it to the vault. \
                 Restart coyote to load the server.",
            ),
        ]);
        focus(&mut state, "Arguments", 1);
        state
    }

    fn mcp_add_http() -> FormState {
        let mut state = FormState::new(vec![
            Field::section("Server"),
            Field::text("Name", "docs search").required(),
            Field::select("Transport", &["stdio", "http", "sse"], 1).help(TRANSPORT_HELP),
            Field::select(
                "Save to",
                &[
                    "user · ~/.config/coyote/mcp.json",
                    "workspace · .coyote/mcp.json",
                ],
                1,
            ),
            Field::section("Connection"),
            Field::text("URL", "https://mcp.example.com/docs").required(),
            Field::list("Headers", &["Authorization: Bearer {{DOCS_TOKEN}}"])
                .tag(0, Tag::Ok("in vault".to_string())),
            Field::section("OAuth (optional)"),
            Field::text("Client ID", "").placeholder("(dynamic registration)"),
            Field::secret("Client secret", "").placeholder("{{NAME}} or blank"),
            Field::text("Callback port", "").placeholder("(any free port)"),
            Field::text("Redirect host", "").placeholder("127.0.0.1"),
        ]);
        state.set_error(
            "Name",
            Some("Use only letters, digits, - and _.".to_string()),
        );
        state
    }

    fn vault_add() -> FormState {
        let mut state = FormState::new(vec![
            Field::text("Name", "OPENAI_API_KEY").required(),
            Field::secret("Value", "sk-xxxxxxxxx").required(),
        ])
        .label_width(10);
        state.set_error(
            "Name",
            Some("Already in the vault. Saving replaces its value.".to_string()),
        );
        focus(&mut state, "Value", 0);
        state
    }

    fn agent_variables() -> FormState {
        let mut state = FormState::new(vec![
            Field::text("Session name", "spring-launch").placeholder("(none: don't save)"),
            Field::section("Variables"),
            Field::text("audience", "").required(),
            Field::text("tone", "friendly").help("default friendly"),
            Field::text("max_words", "800").help("default 800"),
            Field::text("output_dir", "~/drafts").help("default ~/drafts"),
            Field::text("language", "en").help("default en"),
            Field::text("brand_voice", "")
                .placeholder("(blank)")
                .help("Optional. Style notes to follow."),
            Field::text("references", "")
                .placeholder("(blank)")
                .help("Optional. Links to draw from."),
            Field::text("deadline", "")
                .placeholder("(blank)")
                .help("Optional."),
        ]);
        state.set_banner(Some("1 required variable is empty: 'audience'".to_string()));
        assert!(!state.submit());
        state.set_error(
            "audience",
            Some("Required: who the piece is for.".to_string()),
        );
        state
    }

    /// A stdio server's form: sections, a list with a tagged and focused
    /// item, a placeholder and notes, all in view at 120x36.
    #[test]
    fn the_stdio_server_form_lays_out_its_fields() {
        let state = mcp_add_stdio();
        let terminal = draw(&state, &MCP_ADD_STDIO, 120, 36, true);
        insta::assert_snapshot!("mcp_add_stdio_120x36", text(&terminal));
        assert!(!text(&terminal).contains('┃'));
        let terminal = draw(&state, &MCP_ADD_STDIO, 80, 24, true);
        insta::assert_snapshot!("mcp_add_stdio_80x24", text(&terminal));
    }

    /// An http server's form scrolled to its top: the focused name with
    /// its error, the range in the title and the thumb on the border.
    #[test]
    fn the_http_server_form_scrolls_with_a_range_and_a_thumb() {
        let state = mcp_add_http();
        let terminal = draw(&state, &MCP_ADD, 120, 36, true);
        insta::assert_snapshot!("mcp_add_http_120x36", text(&terminal));
        assert!(text(&terminal).contains(" /mcp add ─ 1-22/23 ┐"));
        assert!(text(&terminal).contains('┃'));
        let terminal = draw(&state, &MCP_ADD, 80, 24, true);
        insta::assert_snapshot!("mcp_add_http_80x24", text(&terminal));
    }

    /// The same form with the focus further down, so the window and the
    /// thumb start below the top.
    #[test]
    fn the_http_server_form_scrolls_to_a_focused_field_mid_form() {
        let mut state = mcp_add_http();
        focus(&mut state, "Redirect host", 0);
        let terminal = draw(&state, &MCP_ADD, 120, 36, true);
        insta::assert_snapshot!("mcp_add_http_scrolled_120x36", text(&terminal));
        assert!(text(&terminal).contains(" /mcp add ─ 2-23/23 ┐"));
        let terminal = draw(&state, &MCP_ADD, 80, 24, true);
        insta::assert_snapshot!("mcp_add_http_scrolled_80x24", text(&terminal));
        assert!(text(&terminal).contains(" /mcp add ─ 14-23/23 ┐"));
    }

    #[test]
    fn the_secret_form_masks_its_value_and_wraps_its_error() {
        let state = vault_add();
        let terminal = draw(&state, &VAULT_ADD, 120, 36, true);
        insta::assert_snapshot!("vault_add_120x36", text(&terminal));
        assert!(text(&terminal).contains("▸ ************▏"));
        let terminal = draw(&state, &VAULT_ADD, 80, 24, true);
        insta::assert_snapshot!("vault_add_80x24", text(&terminal));
        let Some(Value::Secret(secret)) = state.value("Value") else {
            panic!("the value field is not a secret");
        };
        assert_eq!(secret.expose(), "sk-xxxxxxxxx");
    }

    #[test]
    fn a_secret_value_does_not_show_in_debug_output() {
        let state = vault_add();
        let debug = format!("{:?}", state.value("Value"));
        assert!(!debug.contains("sk-xxxxxxxxx"), "{debug}");
        assert_eq!(debug, "Some(Secret(***))");
    }

    /// The banner sits over the fields, and saving with the required
    /// variable empty focused it.
    #[test]
    fn the_variables_form_shows_its_banner_and_the_empty_required_field() {
        let state = agent_variables();
        assert_eq!(focused(&state), ("audience", 0));
        let terminal = draw(&state, &AGENT_VARIABLES, 120, 36, true);
        insta::assert_snapshot!("agent_variables_120x36", text(&terminal));
        assert!(text(&terminal).contains("─ 1-22/28 ┐"));
        let terminal = draw(&state, &AGENT_VARIABLES, 80, 24, true);
        insta::assert_snapshot!("agent_variables_80x24", text(&terminal));
    }

    /// Tab and Down go to the next input and Shift+Tab and Up to the one
    /// before, past sections, notes and locked fields, through each list
    /// item and its add row, wrapping at both ends.
    #[test]
    fn tab_and_back_tab_move_between_inputs_and_wrap() {
        let mut state = FormState::new(vec![
            Field::section("Server"),
            Field::text("Name", ""),
            Field::text("Scope", "user").locked(),
            Field::note("A note."),
            Field::select("Transport", &["stdio", "http"], 0),
            Field::list("Arguments", &["--db"]),
        ]);
        assert_eq!(focused(&state), ("Name", 0));
        let forward = [
            ("Transport", 0),
            ("Arguments", 0),
            ("Arguments", 1),
            ("Name", 0),
        ];
        for expected in forward {
            assert!(state.handle(PopupKey::Tab));
            assert_eq!(focused(&state), expected);
        }
        assert!(state.handle(PopupKey::BackTab));
        assert_eq!(focused(&state), ("Arguments", 1));
        assert!(state.handle(PopupKey::Up));
        assert_eq!(focused(&state), ("Arguments", 0));
        assert!(state.handle(PopupKey::Down));
        assert_eq!(focused(&state), ("Arguments", 1));
        assert!(!state.handle(PopupKey::Esc));
        assert!(!state.handle(PopupKey::Act('d')));
    }

    #[test]
    fn saving_with_an_empty_required_field_focuses_it_and_shows_its_error() {
        let mut state = FormState::new(vec![
            Field::text("Name", "docs").required(),
            Field::secret("Value", "").required(),
            Field::text("Region", ""),
        ]);
        focus(&mut state, "Region", 0);
        assert!(!state.submit());
        assert_eq!(focused(&state), ("Value", 0));
        let terminal = draw(&state, &VAULT_ADD, 80, 24, true);
        assert!(text(&terminal).contains("✗ Required."));

        type_text(&mut state, "s");
        let terminal = draw(&state, &VAULT_ADD, 80, 24, true);
        assert!(!text(&terminal).contains("Required."));
        assert!(state.submit());
    }

    #[test]
    fn a_locked_required_field_does_not_block_saving() {
        let mut state = FormState::new(vec![
            Field::text("Scope", "").required().locked(),
            Field::text("Name", "docs").required(),
        ]);
        assert!(state.submit());
        assert_eq!(focused(&state), ("Name", 0));
    }

    #[test]
    fn a_banner_over_a_leading_section_leaves_one_blank_row() {
        let mut state = FormState::new(vec![
            Field::section("Variables"),
            Field::text("audience", ""),
        ]);
        state.set_banner(Some("1 required variable is empty".to_string()));
        let rows = state.rows(60);
        assert!(matches!(rows[0], Row::Banner { .. }));
        assert!(matches!(rows[1], Row::Blank));
        assert!(matches!(rows[2], Row::Section(0)));
    }

    #[test]
    fn a_select_starts_on_its_last_option_when_chosen_is_past_it() {
        let mut state = FormState::new(vec![Field::select("Transport", &["stdio", "http"], 5)]);
        assert_eq!(
            state.value("Transport"),
            Some(Value::Text("http".to_string()))
        );
        assert!(state.handle(PopupKey::Right));
        assert_eq!(
            state.value("Transport"),
            Some(Value::Text("stdio".to_string()))
        );
    }

    #[test]
    fn a_select_without_options_shows_and_gives_an_empty_value() {
        let mut state = FormState::new(vec![Field::select("Model", &[], 3)]);
        assert!(!state.handle(PopupKey::Right));
        assert!(!state.handle(PopupKey::Left));
        assert_eq!(state.value("Model"), Some(Value::Text(String::new())));
        let terminal = draw(&state, &VAULT_ADD, 80, 24, true);
        assert!(text(&terminal).contains("Model             ▸ ‹  ›")); // debris-exempt: the select's brackets
    }

    #[test]
    fn an_appended_field_appears_last_and_takes_focus() {
        let mut state = FormState::new(vec![
            Field::text("Name", "docs"),
            Field::note("Saved to the vault."),
        ]);
        state.append(Field::text("Region", "").help("Where it runs."));
        assert_eq!(focused(&state), ("Region", 0));
        let rows = state.rows(60);
        assert!(matches!(rows.last(), Some(Row::Help(text)) if text == "Where it runs."));
        let terminal = draw(&state, &VAULT_ADD, 80, 24, true);
        let screen = text(&terminal);
        let region = screen.find("Region").unwrap();
        assert!(screen.find("Saved to the vault.").unwrap() < region);
        assert!(screen[region..].starts_with("Region            ▸ ▏"));
    }

    #[test]
    fn keys_edit_the_focused_input() {
        let mut state = FormState::new(vec![
            Field::secret("Value", ""),
            Field::select("Transport", &["stdio", "http", "sse"], 0),
            Field::list("Arguments", &["--db"]),
        ])
        .label_width(10);
        type_text(&mut state, "sk-1");
        assert!(state.handle(PopupKey::Left));
        let terminal = draw(&state, &VAULT_ADD, 80, 24, true);
        assert!(text(&terminal).contains("▸ ***▏*"));
        let Some(Value::Secret(secret)) = state.value("Value") else {
            panic!("the value field is not a secret");
        };
        assert_eq!(secret.expose(), "sk-1");

        assert!(state.handle(PopupKey::Tab));
        assert!(state.handle(PopupKey::Right));
        assert_eq!(
            state.value("Transport"),
            Some(Value::Text("http".to_string()))
        );
        assert!(state.handle(PopupKey::Left));
        assert!(state.handle(PopupKey::Left));
        assert_eq!(
            state.value("Transport"),
            Some(Value::Text("sse".to_string()))
        );
    }

    /// Ctrl+S asks to save without touching the text; a plain 's' is typed
    /// like any other letter.
    #[test]
    fn ctrl_s_submits_and_other_keys_are_taken_or_left() {
        let mut state = FormState::new(vec![Field::text("Name", "")]);
        let ctrl_s = PopupKey::Text(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
        assert_eq!(state.on_key(ctrl_s), FormEvent::Submit);
        assert_eq!(state.value("Name"), Some(Value::Text(String::new())));

        assert_eq!(state.on_key(key(KeyCode::Char('s'))), FormEvent::Taken);
        assert_eq!(state.on_key(key(KeyCode::Char('x'))), FormEvent::Taken);
        assert_eq!(state.value("Name"), Some(Value::Text("sx".to_string())));
        assert_eq!(state.on_key(PopupKey::Esc), FormEvent::Unused);
    }

    /// Enter or a typed character on the add row starts an item that
    /// takes the typing; removing an item moves the focus to the next row.
    #[test]
    fn a_list_adds_and_removes_items() {
        let mut state = FormState::new(vec![Field::list("Arguments", &["--db"])]);
        assert!(state.handle(PopupKey::Tab));
        assert_eq!(focused(&state), ("Arguments", 1));
        assert!(!state.remove_item());
        assert!(state.handle(PopupKey::Enter));
        type_text(&mut state, "a");
        assert!(state.handle(PopupKey::Tab));
        assert_eq!(focused(&state), ("Arguments", 2));
        type_text(&mut state, "b");
        assert_eq!(
            state.value("Arguments"),
            Some(Value::Items(vec!["--db".into(), "a".into(), "b".into()]))
        );

        focus(&mut state, "Arguments", 1);
        assert!(state.remove_item());
        assert_eq!(focused(&state), ("Arguments", 1));
        assert_eq!(
            state.value("Arguments"),
            Some(Value::Items(vec!["--db".into(), "b".into()]))
        );

        assert!(state.handle(key(KeyCode::Delete)));
        assert_eq!(
            state.value("Arguments"),
            Some(Value::Items(vec!["--db".into()]))
        );
        assert_eq!(focused(&state), ("Arguments", 1));
        assert!(!state.handle(key(KeyCode::Delete)));
    }

    #[test]
    fn set_tags_marks_items_from_their_text() {
        let mut state = FormState::new(vec![Field::list("Arguments", &["--db", "{{A}}"])]);
        state.set_tags("Arguments", |text| {
            text.contains("{{")
                .then(|| Tag::Warn("missing".to_string()))
        });
        let Kind::List(items) = &state.fields[0].kind else {
            panic!("not a list");
        };
        assert!(items[0].tag.is_none());
        assert!(matches!(&items[1].tag, Some(Tag::Warn(text)) if text == "missing"));
    }

    #[test]
    fn set_notes_replaces_the_notes_that_end_the_form() {
        let mut state = FormState::new(vec![
            Field::note("Above"),
            Field::text("Name", ""),
            Field::note("Old one"),
            Field::note("Old two"),
        ]);
        state.set_notes(&["New".to_string()]);
        let labels: Vec<&str> = state.fields.iter().map(|f| f.label.as_str()).collect();
        assert_eq!(labels, ["Above", "Name", "New"]);
        assert_eq!(focused(&state), ("Name", 0));
    }

    /// With the last input focused the window reaches the end, so the
    /// notes after it are in view.
    #[test]
    fn the_last_input_scrolls_the_notes_after_it_into_view() {
        let mut state = mcp_add_stdio();
        let terminal = draw(&state, &MCP_ADD_STDIO, 80, 24, true);
        assert!(!text(&terminal).contains("Restart coyote"));
        focus(&mut state, "Environment", 1);
        let terminal = draw(&state, &MCP_ADD_STDIO, 80, 24, true);
        assert!(text(&terminal).contains("Restart coyote to load the server."));
        assert!(text(&terminal).contains("─ 12-21/21 ┐"));
    }

    /// The style of the first cell where `needle` is drawn.
    fn style_at(terminal: &Terminal<TestBackend>, needle: &str) -> Style {
        let buffer = terminal.backend().buffer();
        let area = buffer.area;
        for y in area.top()..area.bottom() {
            for x in area.left()..area.right() {
                let matches = needle
                    .chars()
                    .zip(x..area.right())
                    .all(|(c, at)| buffer[(at, y)].symbol() == c.to_string());
                if matches && x + u16::try_from(needle.chars().count()).unwrap() <= area.right() {
                    return buffer[(x, y)].style();
                }
            }
        }
        panic!("{needle:?} is not drawn");
    }

    #[test]
    fn each_part_takes_its_colour_role() {
        let theme = Theme::fallback(false);
        let terminal = draw(&mcp_add_http(), &MCP_ADD, 120, 36, false);
        let roles = [
            ("▸", theme.option_highlight),
            ("▏", theme.option_highlight),
            ("┃", theme.option_highlight),
            ("Name", theme.option_highlight),
            ("✗ Use only", theme.thread_failed),
            ("*", theme.thread_running),
            ("Sets which", theme.faded),
            ("(dynamic", theme.faded),
            ("+ add", theme.faded),
            ("Connection", theme.heading),
            ("✓ in vault", theme.thread_completed),
        ];
        for (needle, role) in roles {
            let fg = style_at(&terminal, needle).fg;
            assert!(fg.is_some(), "{needle:?} has no colour");
            assert_eq!(fg, role.fg, "{needle:?}");
        }
    }
}
