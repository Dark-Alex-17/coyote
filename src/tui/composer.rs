//! The composer: the field the user types into, drawn as a surface under a
//! rule that separates it from the status row. A typed command is painted
//! over the field after the textarea has drawn it, green when it names
//! something that would run and red when it does not, and so is every
//! `[Image #N]` that names a pasted image. The draft's markdown is
//! painted before either, its marks dimmed but left in place.

use super::composer_markdown::{Mark, is_fence, line_marks};
use super::context::context_title;
use super::keys::ViMotion;
use super::theme::{ComposerMarkdown, ComposerState, DIM, Theme};
use crate::config::CommandPrefix;
use crate::repl::{
    CommandSpan, classify_command, placeholder_ending_at, placeholder_starting_at,
    recorded_placeholder_indices,
};
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::{Block, Borders, Widget};
use ratatui_textarea::{CursorMove, DataCursor, TextArea, WrapMode};
use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// The rule's title while the vi layer is in normal mode.
pub(super) const NORMAL_TAG: &str = " NORMAL ";
/// Text rows the field shows, between the rules above and below them.
const MIN_ROWS: u16 = 3;
const MAX_ROWS: u16 = 8;
/// The rules that frame the field.
pub(super) const RULE_ROWS: u16 = 2;

fn placeholder(prefix: CommandPrefix) -> String {
    format!(
        "Type a prompt or a {}command; Enter sends",
        prefix.display()
    )
}

pub(super) struct Composer {
    textarea: TextArea<'static>,
    prefix: CommandPrefix,
    /// The theme's faded style, set each time the App builds a theme.
    placeholder_style: Style,
    /// The theme's selection style, set alongside the faded one.
    selection_style: Style,
    /// Whether a left-button press in the field started the selection
    /// the mouse is dragging.
    mouse_selecting: bool,
}

impl Composer {
    pub(super) fn new(prefix: CommandPrefix) -> Self {
        // The no-colour theme's selection, until the App sets its theme's.
        let selection_style = Style::new().add_modifier(Modifier::REVERSED);
        Self {
            textarea: Self::textarea(Vec::new(), prefix, DIM, selection_style),
            prefix,
            placeholder_style: DIM,
            selection_style,
            mouse_selecting: false,
        }
    }

    fn textarea(
        lines: Vec<String>,
        prefix: CommandPrefix,
        placeholder_style: Style,
        selection_style: Style,
    ) -> TextArea<'static> {
        let mut textarea = TextArea::new(lines);
        textarea.set_cursor_line_style(Style::new());
        textarea.set_wrap_mode(WrapMode::WordOrGlyph);
        textarea.set_placeholder_text(placeholder(prefix));
        textarea.set_placeholder_style(placeholder_style);
        textarea.set_selection_style(selection_style);
        textarea
    }

    pub(super) fn set_placeholder_style(&mut self, style: Style) {
        self.placeholder_style = style;
        self.textarea.set_placeholder_style(style);
    }

    pub(super) fn set_selection_style(&mut self, style: Style) {
        self.selection_style = style;
        self.textarea.set_selection_style(style);
    }

    pub(super) fn set_command_prefix(&mut self, prefix: CommandPrefix) {
        self.prefix = prefix;
        self.textarea.set_placeholder_text(placeholder(prefix));
    }

    pub(super) fn text(&self) -> String {
        self.textarea.lines().join("\n")
    }

    /// Replaces the draft and puts the cursor after its last character.
    pub(super) fn set_text(&mut self, text: &str) {
        self.textarea = Self::textarea(
            text.split('\n').map(str::to_string).collect(),
            self.prefix,
            self.placeholder_style,
            self.selection_style,
        );
        self.textarea.move_cursor(CursorMove::Bottom);
        self.textarea.move_cursor(CursorMove::End);
        self.mouse_selecting = false;
    }

    /// Like `set_text`, but a draft ending in an empty `""` gets the cursor
    /// between the quotes, where the argument to type goes.
    pub(super) fn set_text_to_fill_in(&mut self, text: &str) {
        self.set_text(text);
        if text.ends_with("\"\"") {
            self.textarea.move_cursor(CursorMove::Back);
        }
    }

    pub(super) fn clear(&mut self) {
        self.textarea = Self::textarea(
            Vec::new(),
            self.prefix,
            self.placeholder_style,
            self.selection_style,
        );
        self.mouse_selecting = false;
    }

    pub(super) fn is_empty(&self) -> bool {
        self.textarea.is_empty()
    }

    pub(super) fn lines(&self) -> &[String] {
        self.textarea.lines()
    }

    /// Lines here are the draft's own: a long line soft-wrapped over
    /// several rows counts as one, as it does for the key map's one-line
    /// test.
    pub(super) fn cursor_on_first_line(&self) -> bool {
        self.textarea.cursor().0 == 0
    }

    pub(super) fn cursor_on_last_line(&self) -> bool {
        self.textarea.cursor().0 + 1 >= self.textarea.lines().len()
    }

    /// Puts the cursor before the draft's first character.
    pub(super) fn move_cursor_to_start(&mut self) {
        self.textarea.move_cursor(CursorMove::Top);
        self.textarea.move_cursor(CursorMove::Head);
    }

    pub(super) fn input(&mut self, key: KeyEvent) {
        self.textarea.input(key);
    }

    /// Removes a whole `[Image #N]` naming one of the `pasted` images, as
    /// the REPL does: Backspace the one ending at the cursor, Delete the
    /// one starting there. False, with nothing changed, for any other key,
    /// with no such placeholder there, or while text is selected, since a
    /// selection is what the key then deletes.
    pub(super) fn delete_placeholder(&mut self, key: KeyEvent, pasted: usize) -> bool {
        if !key.modifiers.is_empty() || self.textarea.is_selecting() {
            return false;
        }
        let cursor = self.textarea.cursor();
        let line = &self.textarea.lines()[cursor.0];
        let at = line
            .char_indices()
            .nth(cursor.1)
            .map_or(line.len(), |(at, _)| at);
        let span = match key.code {
            KeyCode::Backspace => placeholder_ending_at(line, at, pasted),
            KeyCode::Delete => placeholder_starting_at(line, at, pasted),
            _ => None,
        };
        let Some(span) = span else {
            return false;
        };
        let chars = line[span].chars().count();
        if key.code == KeyCode::Backspace {
            for _ in 0..chars {
                self.textarea.move_cursor(CursorMove::Back);
            }
        }
        self.textarea.delete_str(chars);
        true
    }

    pub(super) fn insert_str(&mut self, text: &str) {
        self.textarea.insert_str(text);
    }

    pub(super) fn insert_newline(&mut self) {
        self.textarea.insert_newline();
    }

    pub(super) fn delete_line_by_head(&mut self) {
        self.textarea.delete_line_by_head();
    }

    pub(super) fn undo(&mut self) {
        self.textarea.undo();
    }

    /// The cursor's column and the count of characters on its line.
    fn cursor_in_line(&self) -> (usize, usize) {
        let cursor = self.textarea.cursor();
        (cursor.1, self.textarea.lines()[cursor.0].chars().count())
    }

    /// Normal mode's cursor sits on a character; the textarea's own end
    /// column, one past the last, is pulled back onto it.
    fn clamp_normal_cursor(&mut self) {
        let (col, len) = self.cursor_in_line();
        if len > 0 && col == len {
            self.textarea.move_cursor(CursorMove::Back);
        }
    }

    /// A normal-mode motion: `l` and `$` stop on the last character
    /// instead of the column after it, and `j`/`k` landing on a shorter
    /// line are pulled back onto its last character. A mouse selection
    /// is dropped first: the textarea would grow it as if Shift were held.
    pub(super) fn move_cursor(&mut self, motion: ViMotion) {
        self.cancel_selection();
        match motion {
            ViMotion::Forward => {
                let (col, len) = self.cursor_in_line();
                if col + 1 < len {
                    self.textarea.move_cursor(CursorMove::Forward);
                }
            }
            ViMotion::End | ViMotion::Down | ViMotion::Up => {
                self.textarea.move_cursor(Self::cursor_move(motion));
                self.clamp_normal_cursor();
            }
            other => self.textarea.move_cursor(Self::cursor_move(other)),
        }
    }

    /// Where `a` and `A` start inserting: after the current character or
    /// after the last one, never on the next line. A mouse selection is
    /// dropped first: the textarea would grow it as if Shift were held.
    pub(super) fn move_cursor_to_append(&mut self, motion: ViMotion) {
        self.cancel_selection();
        match motion {
            ViMotion::Forward => {
                let (col, len) = self.cursor_in_line();
                if col < len {
                    self.textarea.move_cursor(CursorMove::Forward);
                }
            }
            other => self.textarea.move_cursor(Self::cursor_move(other)),
        }
    }

    fn cursor_move(motion: ViMotion) -> CursorMove {
        match motion {
            ViMotion::Back => CursorMove::Back,
            ViMotion::Down => CursorMove::Down,
            ViMotion::Up => CursorMove::Up,
            ViMotion::Forward => CursorMove::Forward,
            ViMotion::WordForward => CursorMove::WordForward,
            ViMotion::WordBack => CursorMove::WordBack,
            ViMotion::Head => CursorMove::Head,
            ViMotion::End => CursorMove::End,
        }
    }

    /// Normal mode's `x`: the character under the cursor, or the last
    /// one when the cursor sits past it; an empty line keeps its break.
    /// A mouse selection is dropped first, or the textarea would delete
    /// all of it.
    pub(super) fn delete_next_char(&mut self) {
        self.cancel_selection();
        if self.cursor_in_line().1 == 0 {
            return;
        }
        self.clamp_normal_cursor();
        self.textarea.delete_next_char();
        self.clamp_normal_cursor();
    }

    /// Deletes the cursor's line and the line break after it, so the
    /// lines below move up; the last line takes the break before it
    /// instead, leaving the cursor at the head of the new last line. A
    /// mouse selection is dropped first, or the textarea would delete all
    /// of it.
    pub(super) fn delete_line(&mut self) {
        self.cancel_selection();
        let row = self.textarea.cursor().0;
        let last = row + 1 == self.textarea.lines().len();
        self.textarea.move_cursor(CursorMove::Head);
        // On an empty line the end-of-line delete would take the break
        // itself and the char delete below would eat into the next line.
        if !self.textarea.lines()[row].is_empty() {
            self.textarea.delete_line_by_end();
        }
        if last {
            self.textarea.delete_char();
            self.textarea.move_cursor(CursorMove::Head);
        } else {
            self.textarea.delete_next_char();
        }
    }

    /// Whether a mouse press in the field started a selection the button
    /// has not let go of yet.
    pub(super) fn mouse_selecting(&self) -> bool {
        self.mouse_selecting
    }

    /// A left-button press at screen cell `(column, row)`: moves the
    /// cursor to the character drawn there and starts a selection from
    /// it. `area` is where the field's text was last drawn.
    pub(super) fn press_at(&mut self, area: Rect, column: u16, row: u16) {
        self.textarea.cancel_selection();
        self.jump_to(area, column, row);
        self.textarea.start_selection();
        self.mouse_selecting = true;
    }

    /// A left-button drag to `(column, row)`: moves the selection's head
    /// there.
    pub(super) fn drag_to(&mut self, area: Rect, column: u16, row: u16) {
        self.jump_to(area, column, row);
    }

    /// The left button let go: the selected text, or None after a plain
    /// click, which leaves no selection behind to grow under the arrows.
    pub(super) fn release_mouse(&mut self) -> Option<String> {
        self.mouse_selecting = false;
        let text = self.selected_text();
        if text.is_none() {
            self.textarea.cancel_selection();
        }
        text
    }

    fn jump_to(&mut self, area: Rect, column: u16, row: u16) {
        let (top_row, top_col) = self.textarea.scroll_offset();
        let DataCursor(line, at) = self.textarea.screen_to_data(
            usize::from(top_row) + usize::from(row.saturating_sub(area.y)),
            usize::from(top_col) + usize::from(column.saturating_sub(area.x)),
        );
        let clamp = |n: usize| u16::try_from(n).unwrap_or(u16::MAX);
        self.textarea
            .move_cursor(CursorMove::Jump(clamp(line), clamp(at)));
    }

    pub(super) fn cancel_selection(&mut self) {
        self.textarea.cancel_selection();
        self.mouse_selecting = false;
    }

    /// Whether any text is selected.
    pub(super) fn has_selection(&self) -> bool {
        self.textarea
            .selection_range()
            .is_some_and(|(start, end)| start != end)
    }

    /// The text the selection covers, None when there is no selection or
    /// it is empty. Read from the lines rather than through the
    /// textarea's own copy, which would drop the highlight.
    pub(super) fn selected_text(&self) -> Option<String> {
        let (start, end) = self
            .textarea
            .selection_range()
            .filter(|(start, end)| start != end)?;
        let lines = self.textarea.lines();
        let text = (start.0..=end.0)
            .map(|index| {
                let line = &lines[index];
                let from = if index == start.0 {
                    byte_offset(line, start.1)
                } else {
                    0
                };
                let to = if index == end.0 {
                    byte_offset(line, end.1)
                } else {
                    line.len()
                };
                &line[from..to]
            })
            .collect::<Vec<_>>()
            .join("\n");
        Some(text)
    }

    /// Rows the field takes in a frame `width` wide: its text rows as
    /// they wrap, following the draft between the bounds, plus the rules
    /// above and below them.
    pub(super) fn rows(&self, width: u16) -> u16 {
        u16::try_from(wrapped_rows(self.textarea.lines(), width, None))
            .unwrap_or(MAX_ROWS)
            .clamp(MIN_ROWS, MAX_ROWS)
            + RULE_ROWS
    }

    pub(super) fn view<'a>(
        &'a self,
        prefix: CommandPrefix,
        extra_known: &[&str],
        theme: &'a Theme,
        vi_normal: bool,
        state: ComposerState,
        context: Option<&'a str>,
    ) -> ComposerView<'a> {
        let first_line = self.textarea.lines().first().map(String::as_str);
        ComposerView {
            composer: self,
            command: first_line.and_then(|line| classify_command(line, prefix, extra_known)),
            theme,
            vi_normal,
            state,
            context,
            pasted: 0,
            markdown: false,
        }
    }
}

/// Columns a tab advances to the next stop, as the field draws it.
const TAB_LEN: usize = 4;

/// Screen rows `lines` take in a field `width` wide, packed as the field
/// packs them: the Unicode word-boundary chunks of a line fill a row while
/// they fit, a chunk wider than a whole row is broken between graphemes,
/// and whatever follows a broken chunk starts a row of its own. A masked
/// field draws every character as `mask`.
pub(super) fn wrapped_rows(lines: &[String], width: u16, mask: Option<char>) -> usize {
    let width = usize::from(width.max(1));
    lines.iter().map(|line| line_rows(line, width, mask)).sum()
}

/// The column `text` ends at when it starts at column `at`.
fn width_to(text: &str, at: usize, mask: Option<char>) -> usize {
    let cell = |c: char| {
        if c.is_control() {
            0
        } else {
            c.width().unwrap_or(0)
        }
    };
    text.chars().fold(at, |at, c| match mask {
        Some(mask) => at + cell(mask),
        None if c == '\t' => at + TAB_LEN - at % TAB_LEN,
        None => at + cell(c),
    })
}

fn line_rows(line: &str, width: usize, mask: Option<char>) -> usize {
    let chunks: Vec<&str> = line.split_word_bounds().collect();
    let mut rows = 0;
    let mut used = 0;
    let mut open = false;
    let mut i = 0;
    while i < chunks.len() {
        let chunk = chunks[i];
        let span = width_to(chunk, used, mask) - used;
        if used + span <= width {
            used += span;
            open = true;
            i += 1;
            continue;
        }
        if open {
            rows += 1;
            used = 0;
            open = false;
            continue;
        }
        rows += grapheme_rows(chunk, width, mask);
        i += 1;
    }
    (rows + usize::from(open)).max(1)
}

/// Rows a chunk wider than a row takes once broken between graphemes,
/// each row taking graphemes while they fit and at least one.
fn grapheme_rows(chunk: &str, width: usize, mask: Option<char>) -> usize {
    let graphemes: Vec<&str> = chunk.graphemes(true).collect();
    let mut rows = 0;
    let mut i = 0;
    while i < graphemes.len() {
        let mut used = 0;
        let mut taken = 0;
        for grapheme in &graphemes[i..] {
            let next = width_to(grapheme, used, mask);
            if taken > 0 && next > width {
                break;
            }
            taken += 1;
            used = next;
            if used > width {
                break;
            }
        }
        i += taken;
        rows += 1;
    }
    rows
}

pub(super) struct ComposerView<'a> {
    composer: &'a Composer,
    command: Option<CommandSpan>,
    theme: &'a Theme,
    vi_normal: bool,
    state: ComposerState,
    context: Option<&'a str>,
    pasted: usize,
    markdown: bool,
}

impl ComposerView<'_> {
    /// Paints the `[Image #N]` placeholders that name one of the `pasted`
    /// images.
    pub(super) fn pasted_images(mut self, pasted: usize) -> Self {
        self.pasted = pasted;
        self
    }

    /// Colours the draft's markdown, unless the theme has no colours.
    pub(super) fn markdown(mut self, markdown: bool) -> Self {
        self.markdown = markdown;
        self
    }

    /// Repaints the command's cells on the first text row. The textarea
    /// has just drawn, so its scroll offset is the one the row was laid
    /// out with; a draft scrolled past its first line shows no command.
    fn paint_command(&self, span: &CommandSpan, inner: Rect, buf: &mut Buffer) {
        let textarea = &self.composer.textarea;
        let (top_row, top_col) = textarea.scroll_offset();
        if top_row > 0 {
            return;
        }
        let Some(line) = textarea.lines().first() else {
            return;
        };
        let start = line[..span.range.start].width();
        let end = start + line[span.range.clone()].width();
        let visible = |column: usize| {
            u16::try_from(column.saturating_sub(usize::from(top_col)))
                .unwrap_or(u16::MAX)
                .min(inner.width)
        };
        let (start, end) = (visible(start), visible(end));
        if end <= start {
            return;
        }
        let style = if span.known {
            self.theme.known_command
        } else {
            self.theme.unknown_command
        };
        buf.set_style(Rect::new(inner.x + start, inner.y, end - start, 1), style);
    }

    /// Repaints the cells of each placeholder naming a pasted image, on
    /// every text row in view, after the textarea has drawn and scrolled.
    /// A cell past the end of a row maps onto the next row's first
    /// character, so only cells before the row's end are painted. Only the
    /// part of each line in view is searched, so a long draft or a long
    /// pasted line costs no more per draw.
    fn paint_placeholders(&self, inner: Rect, buf: &mut Buffer) {
        let textarea = &self.composer.textarea;
        let lines = textarea.lines();
        let (top_row, top_col) = textarea.scroll_offset();
        let last_in_view = textarea.screen_to_data(
            (usize::from(top_row) + usize::from(inner.height)).saturating_sub(1),
            usize::MAX,
        );
        let mut previous_start = None;
        let mut named: Option<(usize, bool, Vec<Range<usize>>)> = None;
        for y in 0..inner.height {
            let row = usize::from(top_row) + usize::from(y);
            // A row past the draft's last clamps onto that last row, as in
            // `paint_markdown`.
            let start = textarea.screen_to_data(row, usize::from(top_col));
            if previous_start == Some(start) {
                break;
            }
            previous_start = Some(start);
            let DataCursor(line, row_start) = start;
            if named.as_ref().is_none_or(|(at, _, _)| *at != line) {
                let text = &lines[line];
                let from = byte_offset(text, row_start);
                let to = match last_in_view {
                    DataCursor(last, at) if last == line => byte_offset(text, at),
                    _ => text.len(),
                };
                let window = placeholder_window(text, from, to);
                let window_start = row_start - text[window.start..from].chars().count();
                let chars = |at: usize| window_start + text[window.start..at].chars().count();
                let spans = recorded_placeholder_indices(&text[window.clone()], self.pasted)
                    .map(|(span, _)| window.start + span.start..window.start + span.end)
                    .map(|span| chars(span.start)..chars(span.end))
                    .collect();
                let narrow = text.is_ascii() && !text.contains('\t');
                named = Some((line, narrow, spans));
            }
            let Some((_, narrow, spans)) = named.as_ref().filter(|(_, _, spans)| !spans.is_empty())
            else {
                continue;
            };
            let row_end = textarea.screen_to_data(row, usize::MAX).1;
            for x in 0..inner.width {
                // As in `paint_markdown`, a line of one-cell characters
                // steps along instead of walking the row for each cell.
                let DataCursor(at_line, at) = if *narrow {
                    DataCursor(line, row_start + usize::from(x))
                } else {
                    textarea.screen_to_data(row, usize::from(top_col) + usize::from(x))
                };
                if at_line == line && at < row_end && spans.iter().any(|span| span.contains(&at)) {
                    buf[(inner.x + x, inner.y + y)].set_style(self.theme.image_placeholder);
                }
            }
        }
    }

    /// Repaints each text cell in view with the markdown construct its
    /// character belongs to, leaving a command's line, the selection and
    /// the cursor as the textarea drew them. Only the source lines in view are
    /// tokenized; whether the first of them sits in a fenced block comes
    /// from counting the fence lines above it.
    fn paint_markdown(&self, inner: Rect, buf: &mut Buffer) {
        let Some(styles) = self
            .theme
            .composer_markdown
            .as_ref()
            .filter(|_| self.markdown)
        else {
            return;
        };
        let textarea = &self.composer.textarea;
        let lines = textarea.lines();
        let (top_row, top_col) = textarea.scroll_offset();
        let first = textarea.screen_to_data(usize::from(top_row), 0).0;
        let mut in_fence = lines[..first].iter().filter(|line| is_fence(line)).count() % 2 == 1;
        let mut marks: Vec<Vec<Option<Mark>>> = Vec::new();
        let selection = textarea.selection_range();
        let selected =
            |at: (usize, usize)| selection.is_some_and(|(start, end)| start <= at && at < end);
        let DataCursor(cursor_line, cursor_at) = textarea.cursor();
        let mut previous_start = None;
        let mut narrow_line = None;
        for y in 0..inner.height {
            let row = usize::from(top_row) + usize::from(y);
            // A row past the draft's last clamps onto that last row, and
            // every real row starts after the one above it, so a repeated
            // start is the end of the draft. Counting the wrapped rows
            // instead would walk every line on each keystroke.
            let start = textarea.screen_to_data(row, usize::from(top_col));
            if previous_start == Some(start) {
                break;
            }
            previous_start = Some(start);
            let DataCursor(line, row_start) = start;
            while first + marks.len() <= line {
                let source = &lines[first + marks.len()];
                marks.push(line_marks(source, in_fence));
                in_fence ^= is_fence(source);
            }
            if (line == 0 && self.command.is_some()) || marks[line - first].is_empty() {
                continue;
            }
            // Each lookup walks the row from its start, so a line whose
            // characters are all one cell wide steps along instead.
            let narrow = match narrow_line {
                Some((at, narrow)) if at == line => narrow,
                _ => {
                    let narrow = lines[line].is_ascii() && !lines[line].contains('\t');
                    narrow_line = Some((line, narrow));
                    narrow
                }
            };
            let row_end = textarea.screen_to_data(row, usize::MAX).1;
            for x in 0..inner.width {
                let at = if narrow {
                    row_start + usize::from(x)
                } else {
                    textarea
                        .screen_to_data(row, usize::from(top_col) + usize::from(x))
                        .1
                };
                if at >= row_end || selected((line, at)) || (line, at) == (cursor_line, cursor_at) {
                    continue;
                }
                if let Some(mark) = marks[line - first].get(at).copied().flatten() {
                    buf[(inner.x + x, inner.y + y)].set_style(mark_style(styles, mark));
                }
            }
        }
    }
}

/// The byte offset of the character at `chars` in `text`, or its length
/// past the last character.
fn byte_offset(text: &str, chars: usize) -> usize {
    if text.is_ascii() {
        return chars.min(text.len());
    }
    text.char_indices()
        .nth(chars)
        .map_or(text.len(), |(at, _)| at)
}

/// Widens the bytes `from..to` of `text` so that it holds every
/// `[Image #N]` placeholder overlapping them. A placeholder is ASCII, so
/// it reaches at most past its digits and the eight bytes of `[Image #`
/// before them, and past `Image #`, its digits and `]` after. A wider
/// window is harmless: the placeholder pattern has no anchors, so a match
/// inside the window is one in the whole line.
fn placeholder_window(text: &str, from: usize, to: usize) -> Range<usize> {
    const LEAD: usize = "[Image #".len();
    let bytes = text.as_bytes();
    let digits_before = bytes[..from]
        .iter()
        .rev()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    let mut start = (from - digits_before).saturating_sub(LEAD);
    while !text.is_char_boundary(start) {
        start -= 1;
    }
    let mut end = (to + LEAD).min(text.len());
    end += bytes[end..]
        .iter()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    end = (end + 1).min(text.len());
    while !text.is_char_boundary(end) {
        end += 1;
    }
    start..end
}

fn mark_style(styles: &ComposerMarkdown, mark: Mark) -> Style {
    match mark {
        Mark::Code => styles.code,
        Mark::Bold => styles.bold,
        Mark::Italic => styles.italic,
        Mark::Heading => styles.heading,
        Mark::Marker => styles.marker,
        Mark::Link => styles.link,
        Mark::List => styles.list,
    }
}

/// The field's rules, above and below its text.
fn rules() -> Block<'static> {
    Block::new().borders(Borders::TOP | Borders::BOTTOM)
}

/// Where the field draws its text inside `area`, between the rules.
pub(super) fn text_rect(area: Rect) -> Rect {
    rules().inner(area)
}

impl Widget for ComposerView<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let area = area.intersection(*buf.area());
        if area.is_empty() {
            return;
        }
        let (style, label) = self.theme.composer_rule(self.state);
        let mut rule = rules().border_style(style);
        let lead = self.vi_normal.then_some(NORMAL_TAG);
        if let Some(lead) = lead {
            rule = rule.title(lead);
        }
        let taken: Vec<&str> = lead.into_iter().chain(label).collect();
        if let Some(title) = self
            .context
            .and_then(|context| context_title(context, area.width, &taken))
        {
            rule = rule.title(Line::styled(title, self.theme.your_turn));
        }
        if let Some(label) = label {
            rule = rule.title(Line::styled(label, style).right_aligned());
        }
        let inner = text_rect(area);
        rule.render(area, buf);
        if inner.is_empty() {
            return;
        }
        (&self.composer.textarea).render(inner, buf);
        self.paint_markdown(inner, buf);
        if let Some(span) = &self.command {
            self.paint_command(span, inner, buf);
        }
        self.paint_placeholders(inner, buf);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::theme::YOUR_TURN_LABEL;
    use ratatui::style::{Color, Modifier};
    use ratatui::symbols::line::HORIZONTAL;

    const AREA: Rect = Rect::new(0, 0, 20, 5);
    const KNOWN_COLOR: Color = Color::Green;
    const UNKNOWN_COLOR: Color = Color::Red;

    fn render(text: &str, prefix: CommandPrefix, extra_known: &[&str], no_color: bool) -> Buffer {
        render_in(text, prefix, extra_known, no_color, ComposerState::Working)
    }

    fn render_in(
        text: &str,
        prefix: CommandPrefix,
        extra_known: &[&str],
        no_color: bool,
        state: ComposerState,
    ) -> Buffer {
        let theme = Theme::fallback(no_color);
        let mut composer = Composer::new(prefix);
        composer.set_placeholder_style(theme.faded);
        composer.set_selection_style(theme.selection);
        composer.set_text(text);
        let mut buf = Buffer::empty(AREA);
        composer
            .view(prefix, extra_known, &theme, false, state, None)
            .render(AREA, &mut buf);
        buf
    }

    /// The foreground and bold flag of each cell on the first text row.
    fn first_row(buf: &Buffer) -> Vec<(Color, bool)> {
        (0..AREA.width)
            .map(|x| {
                let cell = &buf[(x, 1)];
                (cell.fg, cell.modifier.contains(Modifier::BOLD))
            })
            .collect()
    }

    fn painted(buf: &Buffer, columns: usize, colour: Color) -> bool {
        let row = first_row(buf);
        row[..columns].iter().all(|cell| *cell == (colour, true))
            && row[columns..].iter().all(|cell| !cell.1)
    }

    #[test]
    fn a_known_command_is_green_and_its_arguments_plain() {
        let buf = render(".info x", CommandPrefix::Dot, &[], false);
        assert!(painted(&buf, 5, KNOWN_COLOR), "{:?}", first_row(&buf));
        let buf = render("/info x", CommandPrefix::Slash, &[], false);
        assert!(painted(&buf, 5, KNOWN_COLOR), "{:?}", first_row(&buf));
        let buf = render(".help", CommandPrefix::Both, &[], false);
        assert!(painted(&buf, 5, KNOWN_COLOR), "{:?}", first_row(&buf));
    }

    #[test]
    fn an_unknown_command_is_red() {
        let buf = render(".nosuch", CommandPrefix::Dot, &[], false);
        assert!(painted(&buf, 7, UNKNOWN_COLOR), "{:?}", first_row(&buf));
        let buf = render(".infox", CommandPrefix::Dot, &[], false);
        assert!(painted(&buf, 6, UNKNOWN_COLOR), "{:?}", first_row(&buf));
    }

    #[test]
    fn a_macro_name_counts_as_known() {
        let buf = render(".mymacro", CommandPrefix::Dot, &["mymacro"], false);
        assert!(painted(&buf, 8, KNOWN_COLOR), "{:?}", first_row(&buf));
    }

    #[test]
    fn the_placeholder_names_the_configured_sigil() {
        let composer = Composer::new(CommandPrefix::Dot);
        assert_eq!(
            composer.textarea.placeholder_text(),
            "Type a prompt or a .command; Enter sends"
        );
        let mut composer = Composer::new(CommandPrefix::Slash);
        assert_eq!(
            composer.textarea.placeholder_text(),
            "Type a prompt or a /command; Enter sends"
        );
        composer.set_text("draft");
        composer.clear();
        assert!(composer.textarea.placeholder_text().contains("/command"));
        composer.set_command_prefix(CommandPrefix::Both);
        assert!(composer.textarea.placeholder_text().contains(".command"));
    }

    #[test]
    fn the_placeholder_is_faded_with_and_without_colour() {
        for no_color in [false, true] {
            let faded = Theme::fallback(no_color).faded;
            let buf = render("", CommandPrefix::Dot, &[], no_color);
            let row: String = (1..AREA.width).map(|x| buf[(x, 1)].symbol()).collect();
            assert!(row.starts_with("Type a prompt"), "{no_color}: {row:?}");
            assert!(
                (1..5).all(|x| buf[(x, 1)].modifier.contains(Modifier::DIM) == no_color),
                "{no_color}: {:?}",
                first_row(&buf)
            );
            assert_eq!(buf[(1, 1)].fg, faded.fg.unwrap_or(Color::Reset));
        }
    }

    #[test]
    fn the_rules_frame_the_field() {
        let buf = render("hi", CommandPrefix::Dot, &[], false);
        for y in [0, AREA.height - 1] {
            assert_eq!(buf[(0, y)].symbol(), HORIZONTAL);
            assert_eq!(buf[(19, y)].symbol(), HORIZONTAL);
            assert!(buf[(0, y)].modifier.contains(Modifier::BOLD));
            assert!(!buf[(0, y)].modifier.contains(Modifier::DIM));
        }
    }

    #[test]
    fn no_color_keeps_the_rule_and_bold_but_paints_nothing() {
        let buf = render(".info x", CommandPrefix::Dot, &[], true);
        assert_eq!(buf[(0, 0)].symbol(), HORIZONTAL);
        assert!(painted(&buf, 5, Color::Reset), "{:?}", first_row(&buf));
        assert!((0..AREA.height).all(|y| (0..AREA.width).all(|x| buf[(x, y)].bg == Color::Reset)));
    }

    #[test]
    fn a_draft_scrolled_past_its_first_line_shows_no_command() {
        let mut composer = Composer::new(CommandPrefix::Dot);
        composer.set_text(&[".info x", "a", "b", "c", "d", "e"].join("\n"));
        let mut buf = Buffer::empty(AREA);
        composer
            .view(
                CommandPrefix::Dot,
                &[],
                &Theme::fallback(false),
                false,
                ComposerState::Working,
                None,
            )
            .render(AREA, &mut buf);
        assert!(composer.textarea.scroll_offset().0 > 0);
        assert!(first_row(&buf).iter().all(|cell| !cell.1));
    }

    #[test]
    fn normal_mode_titles_the_rule() {
        let composer = Composer::new(CommandPrefix::Dot);
        let mut buf = Buffer::empty(AREA);
        composer
            .view(
                CommandPrefix::Dot,
                &[],
                &Theme::fallback(false),
                true,
                ComposerState::Working,
                None,
            )
            .render(AREA, &mut buf);
        let top: String = (0..AREA.width).map(|x| buf[(x, 0)].symbol()).collect();
        assert!(top.contains(NORMAL_TAG), "{top:?}");
        assert_eq!(buf[(AREA.width - 1, 0)].symbol(), HORIZONTAL);
    }

    /// Waiting on the user, the top rule carries the label at its right
    /// end, the NORMAL tag staying on the left, and both rules take the
    /// accent; the label stays under `NO_COLOR`.
    #[test]
    fn your_turn_labels_the_top_rule_and_paints_the_rules() {
        for no_color in [false, true] {
            let theme = Theme::fallback(no_color);
            let composer = Composer::new(CommandPrefix::Dot);
            let mut buf = Buffer::empty(AREA);
            composer
                .view(
                    CommandPrefix::Dot,
                    &[],
                    &theme,
                    true,
                    ComposerState::YourTurn,
                    None,
                )
                .render(AREA, &mut buf);
            let top: String = (0..AREA.width).map(|x| buf[(x, 0)].symbol()).collect();
            assert!(top.starts_with(NORMAL_TAG), "{top:?}");
            assert!(top.ends_with(YOUR_TURN_LABEL), "{top:?}");
            let accent = theme.your_turn.fg.unwrap_or(Color::Reset);
            for (x, y) in [(AREA.width - 2, 0), (0, AREA.height - 1)] {
                assert_eq!(buf[(x, y)].fg, accent, "{no_color}: ({x}, {y})");
                assert!(buf[(x, y)].modifier.contains(Modifier::BOLD));
            }
        }
    }

    /// Drafting during a turn fades the accent and drops the label.
    #[test]
    fn typing_mid_turn_takes_the_soft_accent_without_a_label() {
        let buf = render_in(
            "hi",
            CommandPrefix::Dot,
            &[],
            false,
            ComposerState::TypingMidTurn,
        );
        let soft = Theme::fallback(false).your_turn_soft.fg;
        let top: String = (0..AREA.width).map(|x| buf[(x, 0)].symbol()).collect();
        assert_eq!(top, HORIZONTAL.repeat(usize::from(AREA.width)));
        for y in [0, AREA.height - 1] {
            assert_eq!(Some(buf[(0, y)].fg), soft);
        }
    }

    /// The context sits after the NORMAL tag in the accent, and on a rule
    /// too narrow for all three loses its start rather than covering the
    /// label at the right end.
    #[test]
    fn the_context_label_gives_way_to_the_other_titles() {
        let theme = Theme::fallback(false);
        let composer = Composer::new(CommandPrefix::Dot);
        let area = Rect::new(0, 0, 30, 5);
        let mut buf = Buffer::empty(area);
        composer
            .view(
                CommandPrefix::Dot,
                &[],
                &theme,
                true,
                ComposerState::YourTurn,
                Some("architect > coyote-tui"),
            )
            .render(area, &mut buf);
        let top: String = (0..area.width).map(|x| buf[(x, 0)].symbol()).collect();
        let expected = format!("{NORMAL_TAG}{HORIZONTAL} ...-tui {HORIZONTAL}{YOUR_TURN_LABEL}");
        assert_eq!(top, expected);
        let at = u16::try_from(NORMAL_TAG.len() + 2).unwrap();
        assert_eq!(Some(buf[(at, 0)].fg), theme.your_turn.fg);
    }

    #[test]
    fn the_vi_edits_move_and_delete_in_the_draft() {
        let mut composer = Composer::new(CommandPrefix::Dot);
        composer.set_text("one two\nthree");
        composer.move_cursor(ViMotion::Up);
        composer.move_cursor(ViMotion::Head);
        composer.move_cursor(ViMotion::WordForward);
        composer.delete_next_char();
        assert_eq!(composer.text(), "one wo\nthree");
        composer.move_cursor(ViMotion::End);
        composer.move_cursor(ViMotion::Back);
        composer.delete_next_char();
        assert_eq!(composer.text(), "one o\nthree");
        composer.delete_line();
        assert_eq!(composer.text(), "three");
        composer.delete_line();
        assert_eq!(composer.text(), "");
        composer.set_text("a b");
        composer.move_cursor(ViMotion::Head);
        composer.move_cursor(ViMotion::Forward);
        composer.delete_next_char();
        assert_eq!(composer.text(), "ab");
        composer.move_cursor(ViMotion::WordBack);
        composer.delete_next_char();
        assert_eq!(composer.text(), "b");
    }

    #[test]
    fn dollar_lands_on_the_last_character_so_x_deletes_it() {
        let mut composer = Composer::new(CommandPrefix::Dot);
        composer.set_text("one two");
        composer.move_cursor(ViMotion::Head);
        composer.move_cursor(ViMotion::End);
        assert_eq!(composer.textarea.cursor(), (0, 6));
        composer.delete_next_char();
        assert_eq!(composer.text(), "one tw");
        assert_eq!(composer.textarea.cursor(), (0, 5));
    }

    /// Dropping the draft or its selection also ends a drag in progress,
    /// so the latch never outlives the selection it tracks.
    #[test]
    fn the_mouse_latch_ends_with_the_selection_or_the_draft() {
        let resets: [fn(&mut Composer); 6] = [
            Composer::cancel_selection,
            Composer::clear,
            |composer| composer.set_text("other"),
            Composer::delete_next_char,
            Composer::delete_line,
            |composer| composer.move_cursor(ViMotion::Forward),
        ];
        for reset in resets {
            let mut composer = Composer::new(CommandPrefix::Dot);
            composer.set_text("draft");
            composer.press_at(AREA, 0, 0);
            assert!(composer.mouse_selecting());
            reset(&mut composer);
            assert!(!composer.mouse_selecting());
        }
    }

    #[test]
    fn l_stops_on_the_last_character() {
        let mut composer = Composer::new(CommandPrefix::Dot);
        composer.set_text("ab\ncd");
        composer.move_cursor(ViMotion::Up);
        composer.move_cursor(ViMotion::Head);
        for _ in 0..3 {
            composer.move_cursor(ViMotion::Forward);
        }
        assert_eq!(composer.textarea.cursor(), (0, 1));
    }

    #[test]
    fn j_and_k_onto_a_shorter_line_land_on_its_last_character() {
        let mut composer = Composer::new(CommandPrefix::Dot);
        composer.set_text("one two\nab\nthree four");
        composer.move_cursor(ViMotion::Up);
        composer.move_cursor(ViMotion::Up);
        composer.move_cursor(ViMotion::End);
        assert_eq!(composer.textarea.cursor(), (0, 6));
        composer.move_cursor(ViMotion::Down);
        assert_eq!(composer.textarea.cursor(), (1, 1));
        composer.move_cursor(ViMotion::Down);
        composer.move_cursor(ViMotion::End);
        composer.move_cursor(ViMotion::Up);
        assert_eq!(composer.textarea.cursor(), (1, 1));
    }

    #[test]
    fn a_at_the_last_character_appends_on_the_same_line() {
        let mut composer = Composer::new(CommandPrefix::Dot);
        composer.set_text("ab\ncd");
        composer.move_cursor(ViMotion::Up);
        composer.move_cursor(ViMotion::End);
        composer.move_cursor_to_append(ViMotion::Forward);
        composer.insert_str("X");
        assert_eq!(composer.text(), "abX\ncd");
        // Past the end already (the column insert mode left behind).
        composer.move_cursor_to_append(ViMotion::Forward);
        composer.insert_str("Y");
        assert_eq!(composer.text(), "abXY\ncd");
    }

    #[test]
    fn x_at_the_end_of_a_line_deletes_the_last_character_and_keeps_the_lines() {
        let mut composer = Composer::new(CommandPrefix::Dot);
        composer.set_text("ab\ncd");
        // Past the end, as insert mode leaves the cursor; `k` would clamp.
        composer.textarea.move_cursor(CursorMove::Up);
        assert_eq!(composer.textarea.cursor(), (0, 2));
        composer.delete_next_char();
        assert_eq!(composer.text(), "a\ncd");
        assert_eq!(composer.textarea.cursor(), (0, 0));
    }

    #[test]
    fn x_on_an_empty_line_is_a_no_op() {
        let mut composer = Composer::new(CommandPrefix::Dot);
        composer.set_text("\ncd");
        composer.move_cursor(ViMotion::Up);
        composer.delete_next_char();
        assert_eq!(composer.text(), "\ncd");
        assert_eq!(composer.textarea.cursor(), (0, 0));
    }

    #[test]
    fn deleting_a_line_takes_only_that_line() {
        let mut composer = Composer::new(CommandPrefix::Dot);
        composer.set_text("one\n\nthree");
        composer.move_cursor(ViMotion::Up);
        composer.delete_line();
        assert_eq!(composer.text(), "one\nthree", "an empty middle line");

        composer.set_text("one\n");
        composer.delete_line();
        assert_eq!(composer.text(), "one", "an empty last line");
        assert_eq!(composer.textarea.cursor(), (0, 0));

        composer.set_text("one\ntwo\nthree");
        composer.move_cursor(ViMotion::Up);
        composer.delete_line();
        assert_eq!(composer.text(), "one\nthree", "a middle line with text");

        composer.set_text("one\ntwo");
        composer.delete_line();
        assert_eq!(composer.text(), "one", "the last line with text");
    }

    #[test]
    fn the_rows_follow_the_draft_between_the_bounds_plus_the_rules() {
        let mut composer = Composer::new(CommandPrefix::Dot);
        assert_eq!(composer.rows(80), MIN_ROWS + RULE_ROWS);
        composer.set_text(&["x"; 5].join("\n"));
        assert_eq!(composer.rows(80), 5 + RULE_ROWS);
        composer.set_text(&["x"; 20].join("\n"));
        assert_eq!(composer.rows(80), MAX_ROWS + RULE_ROWS);
    }

    /// A line wider than the field wraps onto rows of its own, which the
    /// field grows to show, a word too long for a row broken across it.
    #[test]
    fn a_long_line_wraps_and_the_field_grows_with_it() {
        let mut composer = Composer::new(CommandPrefix::Dot);
        let text = "alpha bravo charlie delta echo foxtrot golf hotel india juliet";
        composer.set_text(text);
        assert_eq!(composer.rows(20), 4 + RULE_ROWS);
        let area = Rect::new(0, 0, 20, composer.rows(20));
        let mut buf = Buffer::empty(area);
        composer
            .view(
                CommandPrefix::Dot,
                &[],
                &Theme::fallback(false),
                false,
                ComposerState::Working,
                None,
            )
            .render(area, &mut buf);
        let row = |y: u16| -> String { (0..20).map(|x| buf[(x, y)].symbol()).collect() };
        assert_eq!(row(0), HORIZONTAL.repeat(20));
        assert_eq!(row(1).trim_end(), "alpha bravo charlie");
        assert_eq!(row(2).trim_end(), "delta echo foxtrot");
        assert_eq!(row(4).trim_end(), "juliet");
        assert_eq!(row(area.height - 1), HORIZONTAL.repeat(20));
        assert_eq!(composer.text(), text, "wrapping changed the draft");

        composer.set_text(&"x".repeat(45));
        assert_eq!(
            wrapped_rows(composer.lines(), 20, None),
            3,
            "a word wider than the row is broken across rows"
        );
    }

    /// The count follows the field's packing where it differs from plain
    /// word wrapping: a space is a chunk that takes a row of its own when
    /// nothing else fits, what follows a broken word starts a row, and a
    /// path breaks at its punctuation rather than filling every row.
    #[test]
    fn the_row_count_packs_like_the_field() {
        let rows = |line: &str| wrapped_rows(&[line.to_string()], 20, None);
        assert_eq!(rows(&"a".repeat(20)), 1, "a word that fills the row");
        assert_eq!(rows(&format!("{} {}", "a".repeat(20), "b".repeat(20))), 3);
        assert_eq!(rows(&format!("{} y", "x".repeat(25))), 3);
        assert_eq!(rows("\tx"), 1);
        assert_eq!(rows(""), 1);
        let path = "aaaaaaaaaaaa/bbbbbbbbbbbb/cccccccccccc/dddddddddddd/eeeeeeeeeeee";
        assert_eq!(rows(path), 5, "a path packs at full width");
        assert_eq!(
            wrapped_rows(&["\u{4e2d}".repeat(10)], 20, Some('*')),
            1,
            "a masked field draws one mask per character"
        );
    }

    /// The count is the rows the field actually draws, for each kind of
    /// line the packing treats differently.
    #[test]
    fn the_row_count_matches_the_rows_the_field_draws() {
        let lines = [
            "alpha bravo charlie delta echo foxtrot golf hotel india juliet",
            "aaaaaaaaaaaa/bbbbbbbbbbbb/cccccccccccc/dddddddddddd/eeeeeeeeeeee",
            "https://example.com/some/long-path/with.dots?and=query&more=stuff",
            "xxxxxxxxxxxxxxxxxxxxxxxxx y",
            "\u{4e2d}\u{6587}\u{5b57}\u{4e2d}\u{6587}\u{5b57}\u{4e2d}\u{6587}\u{5b57}\u{4e2d}\u{6587}",
        ];
        for line in lines {
            let mut composer = Composer::new(CommandPrefix::Dot);
            composer.set_text(line);
            let area = Rect::new(0, 0, 20, 14);
            let mut buf = Buffer::empty(area);
            composer
                .view(
                    CommandPrefix::Dot,
                    &[],
                    &Theme::fallback(true),
                    false,
                    ComposerState::Working,
                    None,
                )
                .render(area, &mut buf);
            let drawn = (1..area.height - 1)
                .filter(|y| (0..20).any(|x| !buf[(x, *y)].symbol().trim().is_empty()))
                .count();
            assert_eq!(wrapped_rows(composer.lines(), 20, None), drawn, "{line:?}");
        }
    }

    fn render_pasted(text: &str, pasted: usize, area: Rect, no_color: bool) -> Buffer {
        let theme = Theme::fallback(no_color);
        let mut composer = Composer::new(CommandPrefix::Dot);
        composer.set_text(text);
        let mut buf = Buffer::empty(area);
        composer
            .view(
                CommandPrefix::Dot,
                &[],
                &theme,
                false,
                ComposerState::YourTurn,
                None,
            )
            .pasted_images(pasted)
            .render(area, &mut buf);
        buf
    }

    /// The symbols of each text row's cells painted in the placeholder
    /// colour.
    fn placeholder_cells(buf: &Buffer) -> Vec<String> {
        let colour = Theme::fallback(false).image_placeholder.fg.unwrap();
        let area = buf.area;
        (1..area.height - 1)
            .map(|y| {
                (0..area.width)
                    .filter(|&x| buf[(x, y)].fg == colour)
                    .map(|x| buf[(x, y)].symbol())
                    .collect()
            })
            .collect()
    }

    #[test]
    fn a_placeholder_naming_a_pasted_image_is_painted_and_a_typed_one_is_not() {
        let area = Rect::new(0, 0, 40, 5);
        let buf = render_pasted("see [Image #1] and [Image #9]", 1, area, false);
        assert_eq!(placeholder_cells(&buf), ["[Image #1]", "", ""]);
        let accent = &buf[(4, 1)];
        assert!(!accent.modifier.contains(Modifier::BOLD), "{accent:?}");
        let buf = render_pasted("see [Image #1]", 0, area, false);
        assert_eq!(placeholder_cells(&buf), ["", "", ""]);
    }

    /// A placeholder broken over two rows is painted on both, and the
    /// cells past the end of the first row stay plain.
    #[test]
    fn a_wrapped_placeholder_is_painted_on_each_of_its_rows() {
        let buf = render_pasted("abcdefghijklmnopq [Image #1]", 1, AREA, false);
        assert_eq!(placeholder_cells(&buf), ["[", "Image #1]", ""]);
    }

    #[test]
    fn a_scrolled_draft_paints_the_placeholder_on_the_row_it_shows_on() {
        let text = ["a", "b", "c", "d", "see [Image #1]"].join("\n");
        let buf = render_pasted(&text, 1, AREA, false);
        assert_eq!(placeholder_cells(&buf), ["", "", "[Image #1]"]);
        let symbols: String = (0..AREA.width).map(|x| buf[(x, 3)].symbol()).collect();
        assert!(symbols.starts_with("see [Image #1]"), "{symbols:?}");
    }

    #[test]
    fn no_color_paints_no_placeholder() {
        let text = "see [Image #1]";
        assert_eq!(
            render_pasted(text, 1, AREA, true),
            render_pasted(text, 0, AREA, true)
        );
    }

    const MARKDOWN: &str =
        "# Title\n- item `code`\n**bold** *it*\n[site](x.io)\n```sh\nls **x**\n```";
    const MARKDOWN_AREA: Rect = Rect::new(0, 0, 30, 9);

    fn render_markdown_in(composer: &Composer, area: Rect, no_color: bool, on: bool) -> Buffer {
        let theme = Theme::fallback(no_color);
        let mut buf = Buffer::empty(area);
        composer
            .view(
                CommandPrefix::Dot,
                &[],
                &theme,
                false,
                ComposerState::Working,
                None,
            )
            .pasted_images(1)
            .markdown(on)
            .render(area, &mut buf);
        buf
    }

    fn render_markdown(text: &str, area: Rect, no_color: bool, on: bool) -> Buffer {
        let mut composer = Composer::new(CommandPrefix::Dot);
        composer.set_text(text);
        render_markdown_in(&composer, area, no_color, on)
    }

    /// The symbols on row `y` drawn in exactly `style`'s colour and
    /// attributes.
    fn in_style(buf: &Buffer, y: u16, style: Style) -> String {
        (0..buf.area.width)
            .map(|x| &buf[(x, y)])
            .filter(|cell| {
                cell.fg == style.fg.unwrap_or(Color::Reset) && cell.modifier == style.add_modifier
            })
            .map(|cell| cell.symbol())
            .collect()
    }

    #[test]
    fn each_markdown_construct_takes_its_colour_and_its_marks_are_dimmed() {
        let theme = Theme::fallback(false);
        let styles = theme.composer_markdown.as_ref().unwrap();
        let buf = render_markdown(MARKDOWN, MARKDOWN_AREA, false, true);
        assert_eq!(in_style(&buf, 1, styles.marker), "#");
        assert_eq!(in_style(&buf, 1, styles.heading), " Title");
        assert_eq!(in_style(&buf, 2, styles.list), "-");
        assert_eq!(in_style(&buf, 2, styles.code), "code");
        assert_eq!(in_style(&buf, 2, styles.marker), "``");
        assert_eq!(in_style(&buf, 3, styles.bold), "bold");
        assert_eq!(in_style(&buf, 3, styles.italic), "it");
        assert_eq!(in_style(&buf, 3, styles.marker), "******");
        assert_eq!(in_style(&buf, 4, styles.link), "site");
        assert_eq!(in_style(&buf, 4, styles.marker), "[](x.io)");
        assert_eq!(in_style(&buf, 5, styles.marker), "```");
        assert_eq!(in_style(&buf, 5, styles.code), "sh");
        assert_eq!(in_style(&buf, 6, styles.code), "ls **x**");
        assert_eq!(in_style(&buf, 7, styles.marker), "```");

        let mut composer = Composer::new(CommandPrefix::Dot);
        composer.set_text(MARKDOWN);
        composer.textarea.move_cursor(CursorMove::Top);
        composer.textarea.move_cursor(CursorMove::Head);
        let buf = render_markdown_in(&composer, MARKDOWN_AREA, false, true);
        let cursor = &buf[(0, 1)];
        assert_eq!(cursor.symbol(), "#");
        assert_eq!(cursor.modifier, Modifier::REVERSED, "{cursor:?}");
    }

    #[test]
    fn a_line_with_a_wide_glyph_marks_the_cells_after_it() {
        let styles = Theme::fallback(false).composer_markdown.unwrap();
        let buf = render_markdown("\u{4e16}\u{754c} **bold** `c`", AREA, false, true);
        assert_eq!(in_style(&buf, 1, styles.bold), "bold");
        assert_eq!(in_style(&buf, 1, styles.code), "c");
    }

    /// The fence state of the first line in view comes from the lines
    /// scrolled out above it.
    #[test]
    fn a_fence_opened_above_the_view_still_codes_the_lines_in_it() {
        let styles = Theme::fallback(false).composer_markdown.unwrap();
        let text = ["```", "a", "b", "c", "d", "**e**"].join("\n");
        let buf = render_markdown(&text, AREA, false, true);
        assert_eq!(in_style(&buf, 3, styles.code), "**e**");
    }

    #[test]
    fn a_command_line_keeps_its_command_styling() {
        let text = ".info **x** `y`";
        let buf = render_markdown(text, AREA, false, true);
        assert_eq!(buf, render_markdown(text, AREA, false, false));
        assert!(painted(&buf, 5, KNOWN_COLOR), "{:?}", first_row(&buf));
    }

    #[test]
    fn a_placeholder_inside_bold_keeps_the_image_colour() {
        let buf = render_markdown("**see [Image #1]**", AREA, false, true);
        assert_eq!(placeholder_cells(&buf)[0], "[Image #1]");
        let styles = Theme::fallback(false).composer_markdown.unwrap();
        assert_eq!(in_style(&buf, 1, styles.marker), "****");
    }

    #[test]
    fn no_color_and_the_setting_off_draw_the_draft_plain() {
        assert_eq!(
            render_markdown(MARKDOWN, MARKDOWN_AREA, true, true),
            render_markdown(MARKDOWN, MARKDOWN_AREA, true, false)
        );
        let buf = render_markdown(MARKDOWN, MARKDOWN_AREA, false, false);
        let inner = MARKDOWN_AREA.height - 1;
        for y in 1..inner {
            for x in 0..MARKDOWN_AREA.width {
                let cell = &buf[(x, y)];
                assert_eq!(cell.fg, Color::Reset, "({x}, {y})");
                assert!(
                    (cell.modifier - Modifier::REVERSED).is_empty(),
                    "({x}, {y}): {cell:?}"
                );
            }
        }
    }

    #[test]
    fn selected_text_keeps_the_selection_style() {
        let mut composer = Composer::new(CommandPrefix::Dot);
        composer.set_text("**bold** rest");
        composer.textarea.start_selection();
        composer.textarea.move_cursor(CursorMove::Head);
        let buf = render_markdown_in(&composer, AREA, false, true);
        let row: Vec<Modifier> = (0..13).map(|x| buf[(x, 1)].modifier).collect();
        assert!(
            row.iter()
                .all(|modifier| !modifier.intersects(Modifier::BOLD | Modifier::DIM)),
            "{row:?}"
        );
    }

    const MARKED_LINE: &str = "- some **bold** text with `code` and a [link](https://example.com)";

    /// The fastest of twenty draws of the whole composer, with the
    /// markdown pass and one pasted image as asked, so a busy test
    /// machine does not decide the result.
    fn fastest_draw(composer: &Composer, markdown: bool, images: usize) -> std::time::Duration {
        let theme = Theme::fallback(false);
        let area = Rect::new(0, 0, 80, MAX_ROWS + RULE_ROWS);
        let mut buf = Buffer::empty(area);
        (0..20)
            .map(|_| {
                let started = std::time::Instant::now();
                composer
                    .view(
                        CommandPrefix::Dot,
                        &[],
                        &theme,
                        false,
                        ComposerState::Working,
                        None,
                    )
                    .pasted_images(images)
                    .markdown(markdown)
                    .render(area, &mut buf);
                started.elapsed()
            })
            .min()
            .unwrap()
    }

    /// Draws the whole composer over `draft` with one pasted image named
    /// at its end, markdown on, with the cursor at the draft's end and
    /// then at its start, and checks each draw fits inside the
    /// scheduler's shortest gap between two draws.
    fn assert_the_composer_draws_in_a_frame(draft: &str) {
        let mut composer = Composer::new(CommandPrefix::Dot);
        composer.set_text(&format!("{draft} [Image #1]"));
        for motion in [CursorMove::Bottom, CursorMove::Top] {
            composer.textarea.move_cursor(motion);
            let fastest = fastest_draw(&composer, true, 1);
            assert!(
                fastest < crate::tui::events::MIN_FRAME_INTERVAL,
                "{motion:?}: the draw took {fastest:?}"
            );
        }
    }

    /// The markdown pass tokenizes only the lines in view plus one scan
    /// of the line starts above them, so a long draft under a command
    /// line still draws in a frame.
    #[test]
    fn a_two_thousand_line_draft_draws_in_a_frame() {
        let draft = format!(".info\n{}", vec![MARKED_LINE; 2000].join("\n"));
        assert_the_composer_draws_in_a_frame(&draft);
    }

    /// A line past the marking limit, such as a pasted blob, is left
    /// unmarked, so on a single line of about 200 KB the markdown pass
    /// and painting one placeholder add less than half a frame to the
    /// text field's own draw, and the whole draw stays well under the
    /// scheduler's budget. Both draws run the placeholder search, so the
    /// difference cannot see its cost; the search over the view's window
    /// is timed on its own against a ceiling a whole-line scan exceeds.
    /// The text field's wrapping of such a line is not this code's to
    /// bound.
    #[test]
    fn a_two_hundred_kilobyte_line_adds_little_to_the_draw() {
        let blob = MARKED_LINE.repeat(200 * 1024 / MARKED_LINE.len());
        let text = format!("{blob} [Image #1]");
        let mut composer = Composer::new(CommandPrefix::Dot);
        composer.set_text(&text);
        for motion in [CursorMove::Bottom, CursorMove::Top] {
            composer.textarea.move_cursor(motion);
            let plain = fastest_draw(&composer, false, 0);
            let marked = fastest_draw(&composer, true, 1);
            assert!(
                marked.saturating_sub(plain) < crate::tui::events::MIN_FRAME_INTERVAL / 2,
                "{motion:?}: plain {plain:?}, with the passes {marked:?}"
            );
            assert!(
                marked < 50 * crate::tui::events::MIN_FRAME_INTERVAL,
                "{motion:?}: the draw with the passes took {marked:?}"
            );
        }

        let view = 80 * usize::from(MAX_ROWS);
        for (from, to, found) in [(text.len() - view, text.len(), 1), (0, view, 0)] {
            let fastest = (0..20)
                .map(|_| {
                    let started = std::time::Instant::now();
                    let window = placeholder_window(&text, from, to);
                    let spans = recorded_placeholder_indices(&text[window], 1).count();
                    (started.elapsed(), spans)
                })
                .min()
                .unwrap();
            assert_eq!(fastest.1, found, "the window over {from}..{to}");
            assert!(
                fastest.0 < std::time::Duration::from_millis(2),
                "searching the window over {from}..{to} took {:?}",
                fastest.0
            );
        }
    }

    /// A view edge falling anywhere inside a placeholder, in its digits or
    /// in the text around them, still leaves the whole placeholder in the
    /// searched window.
    #[test]
    fn the_placeholder_window_holds_a_placeholder_cut_by_the_view() {
        let text = "\u{4e16}ab [Image #123] cd\u{754c}";
        let placeholder = text.find('[').unwrap()..text.find(']').unwrap() + 1;
        for edge in placeholder.clone() {
            let before = placeholder_window(text, edge, text.len() - 3);
            let after = placeholder_window(text, 3, edge);
            for window in [before, after] {
                assert!(
                    window.start <= placeholder.start && placeholder.end <= window.end,
                    "{edge}: {window:?}"
                );
            }
        }
    }
}
