//! A form of text, secret, select, radio, checkbox, list, several-line and
//! pick fields.

use super::frame::{HintLadder, hint_line, share_width};
use crate::tui::help::MARGIN;
use crate::tui::new_field;
use crate::tui::notices::cut;
use crate::tui::popups::PopupKey;
use crate::tui::theme::Theme;
use crate::tui::thread_tree::window_start;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::{Margin, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Widget};
use ratatui_textarea::{CursorMove, DataCursor, TextArea};
use std::cell::Cell;
use std::fmt;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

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
/// What each line of a form's warning starts with.
const WARNING_MARK: &str = "! ";
const THUMB: &str = "┃";
const RULE: &str = "┄"; // debris-exempt: the glyph draws the rule over a box's notes
/// A radio option's mark when chosen and when not, as a radio menu marks
/// its options.
const RADIO_ON: &str = "●"; // debris-exempt: the glyph is drawn
const RADIO_OFF: &str = "○"; // debris-exempt: the glyph is drawn
const CHECKED: &str = "[x]";
const UNCHECKED: &str = "[ ]";
/// A checkbox's mark, checked and not, when it is drawn as a square.
const SQUARE_CHECKED: &str = "■"; // debris-exempt: the glyph is drawn
const SQUARE_UNCHECKED: &str = "□"; // debris-exempt: the glyph is drawn
/// What a checkbox's value reads as, checked and not.
const YES: &str = "yes";
const NO: &str = "no";
/// The widest a form asked in a box grows, as wide as the rags and client-add forms.
const FORM_WIDTH: u16 = 76;
/// The columns a label takes in a form asked in a box, before its well.
const WELL_LABEL_WIDTH: u16 = 10;
/// The fewest blank columns between the longest label and the wells in a
/// box whose labels are fitted to their text.
const WELL_LABEL_GAP: u16 = 3;
/// The empty rows a several-line field shows past its text, and the most
/// rows it grows to.
const LINES_SPARE: usize = 2;
const LINES_MAX: usize = 8;
/// The borders and a blank inside each side.
const BOX_CHROME: u16 = 4;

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
    /// The keys a form asked in a box names while this field has the focus.
    keys: Option<HintLadder<'static>>,
    /// The rows of text a several-line field shows in a box, if fixed.
    rows: Option<usize>,
    /// Faded words at the right of a several-line field's label row in a box.
    label_tag: Option<String>,
    /// Faded words at the right end of a text field's well in a box.
    aside: Option<String>,
    /// Faded words at the right of each of a radio select's options in a box.
    option_asides: Vec<String>,
    /// Columns a note is set in from the left of a box.
    indent: u16,
    /// A checkbox drawn in a box with a square mark, its text in line with
    /// a radio option's.
    square: bool,
    /// A section title in a box is a faded question wrapped over its rows
    /// rather than a heading.
    faded: bool,
}

enum Kind {
    Section,
    Note(NoteLook),
    Text {
        input: Box<TextArea<'static>>,
        masked: bool,
    },
    Select {
        options: Vec<String>,
        chosen: usize,
    },
    /// A select drawn in a box as one row per option.
    Radio {
        options: Vec<String>,
        chosen: usize,
    },
    /// A checkbox, and whether it is checked.
    Check(bool),
    List(Vec<Item>),
    /// Several lines of text; Enter starts a new one.
    Lines(Box<TextArea<'static>>),
    /// One of a list of rows, found by typing what it says.
    Pick(Box<Pick>),
    /// A value the form carries for its caller and never draws.
    Hidden(String),
}

/// How a note is drawn in a box.
enum NoteLook {
    /// Its text, faded.
    Plain,
    /// Runs of text each drawn in its own ink, wrapped as one paragraph.
    Inked(Vec<(Ink, String)>),
    /// Its text in the warning colour, each row it wraps to marked.
    Warning,
    /// A dashed rule across the box.
    Rule,
    /// A blank row the box gives up when its rows would not fit.
    Gap,
}

/// What a run of an inked note, or a box's frame, is drawn in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ink {
    Text,
    Bold,
    Accent,
    Faded,
    Ok,
    Error,
}

impl Ink {
    fn style(self, theme: &Theme) -> Style {
        match self {
            Self::Text => Style::new(),
            Self::Bold => Style::new().add_modifier(Modifier::BOLD),
            Self::Accent => theme.your_turn,
            Self::Faded => theme.faded,
            Self::Ok => theme.thread_completed,
            Self::Error => theme.thread_failed,
        }
    }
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

/// The rows a pick field lists: what they are found and picked by, and
/// each drawn in the theme the form is drawn in.
pub(crate) trait PickRows: Send {
    fn count(&self) -> usize;
    /// What picking the row gives; `None` for a row that cannot be picked,
    /// which groups the deeper rows under it.
    fn key(&self, row: usize) -> Option<&str>;
    fn depth(&self, row: usize) -> u16;
    /// What typing finds the row by.
    fn search(&self, row: usize) -> &str;
    /// What the field shows once the row is picked, and faded words at its
    /// right.
    fn picked(&self, row: usize) -> (&str, Option<&str>);
    /// The row as listed, and the tag at its right edge.
    fn draw(&self, row: usize, theme: &Theme) -> (Line<'static>, Option<Span<'static>>);
}

struct Pick {
    query: TextArea<'static>,
    rows: Box<dyn PickRows>,
    highlighted: Option<usize>,
    picked: Option<usize>,
}

impl Pick {
    /// The rows the query finds, each with the rows it sits under.
    fn shown(&self) -> Vec<usize> {
        let query = self.query.lines().join(" ").trim().to_lowercase();
        let count = self.rows.count();
        let mut shown = vec![false; count];
        for at in 0..count {
            let found = self.rows.search(at).to_lowercase().contains(&query);
            if self.rows.key(at).is_none() || !found {
                continue;
            }
            shown[at] = true;
            let mut depth = self.rows.depth(at);
            for parent in (0..at).rev() {
                if self.rows.depth(parent) < depth {
                    shown[parent] = true;
                    depth = self.rows.depth(parent);
                }
            }
        }
        (0..count).filter(|&at| shown[at]).collect()
    }

    fn pickable(&self) -> Vec<usize> {
        self.shown()
            .into_iter()
            .filter(|&at| self.rows.key(at).is_some())
            .collect()
    }

    /// The highlight kept on its row while the query still shows it, else
    /// on the picked row while it is shown, else on the first.
    fn retarget(&mut self) {
        let pickable = self.pickable();
        let shown = |at: &usize| pickable.contains(at);
        self.highlighted = self
            .highlighted
            .filter(shown)
            .or_else(|| self.picked.filter(shown))
            .or_else(|| pickable.first().copied());
    }

    fn step(&mut self, forward: bool) {
        let pickable = self.pickable();
        let at = self
            .highlighted
            .and_then(|highlighted| pickable.iter().position(|&at| at == highlighted));
        let next = match (at, forward) {
            (Some(at), true) => (at + 1).min(pickable.len().saturating_sub(1)),
            (Some(at), false) => at.saturating_sub(1),
            (None, _) => 0,
        };
        self.highlighted = pickable.get(next).copied();
    }

    /// Picks the highlighted row, if a row is, and empties the query.
    fn pick(&mut self) -> bool {
        let Some(highlighted) = self.highlighted else {
            return false;
        };
        self.picked = Some(highlighted);
        self.query = input(false, "");
        true
    }
}

/// A mark at the right of a list item, such as whether the secret it
/// names is in the vault.
pub(crate) enum Tag {
    Ok(String),
    Warn(String),
}

/// What an input holds; a select gives its chosen option as text, a
/// checkbox `yes` or `no`, a secret field its text as a `Secret` and a
/// list leaves out its empty items.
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
            keys: None,
            rows: None,
            label_tag: None,
            aside: None,
            option_asides: Vec::new(),
            indent: 0,
            square: false,
            faded: false,
        }
    }

    pub(crate) fn section(title: &str) -> Self {
        Self::new(title, Kind::Section)
    }

    pub(crate) fn note(text: &str) -> Self {
        Self::new(text, Kind::Note(NoteLook::Plain))
    }

    /// A note of `runs`, each in its own ink, wrapped in a box as one
    /// paragraph; a form outside a box draws its text as a plain note.
    pub(crate) fn inked_note(runs: &[(Ink, &str)]) -> Self {
        let text: String = runs.iter().map(|(_, run)| *run).collect();
        let runs = runs
            .iter()
            .map(|(ink, run)| (*ink, run.to_string()))
            .collect();
        Self::new(&text, Kind::Note(NoteLook::Inked(runs)))
    }

    /// A paragraph drawn in a box in the warning colour where it stands
    /// among the fields, each row it wraps to after the warning mark.
    pub(crate) fn warning_note(text: &str) -> Self {
        Self::new(text, Kind::Note(NoteLook::Warning))
    }

    /// A dashed rule across a box, between the fields it stands among.
    pub(crate) fn rule() -> Self {
        Self::new("", Kind::Note(NoteLook::Rule))
    }

    /// A blank row between the fields it stands among, which a box too
    /// short for its rows drops, the first of them first.
    pub(crate) fn gap() -> Self {
        Self::new("", Kind::Note(NoteLook::Gap))
    }

    /// A value read back with `FormState::value` that takes no row and no
    /// focus, for what the caller needs when the form is submitted.
    pub(crate) fn hidden(label: &str, value: &str) -> Self {
        Self::new(label, Kind::Hidden(value.to_string()))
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

    /// A checkbox labelled `label`; its value reads as the text `yes` when
    /// checked and `no` when not, and `FormState::checked` gives it as a
    /// `bool`.
    pub(crate) fn check(label: &str, checked: bool) -> Self {
        Self::new(label, Kind::Check(checked))
    }

    /// Repeatable items, followed by a row that adds one.
    pub(crate) fn list(label: &str, items: &[&str]) -> Self {
        Self::new(
            label,
            Kind::List(items.iter().map(|item| Item::new(item)).collect()),
        )
    }

    /// Text of several lines, Enter starting each new one.
    pub(crate) fn lines(label: &str, value: &str) -> Self {
        Self::new(label, Kind::Lines(Box::new(input(false, value))))
    }

    pub(crate) fn pick(label: &str, rows: Box<dyn PickRows>, picked: Option<&str>) -> Self {
        let picked =
            picked.and_then(|key| (0..rows.count()).find(|&row| rows.key(row) == Some(key)));
        let mut pick = Pick {
            query: input(false, ""),
            rows,
            highlighted: None,
            picked,
        };
        pick.retarget();
        Self::new(label, Kind::Pick(Box::new(pick)))
    }

    pub(crate) fn required(mut self) -> Self {
        self.required = true;
        self
    }

    /// A select drawn in a box as a radio group, one row per option under
    /// no label of its own, so a section above it asks the question.
    pub(crate) fn radio(mut self) -> Self {
        self.kind = match self.kind {
            Kind::Select { options, chosen } => Kind::Radio { options, chosen },
            kind => kind,
        };
        self
    }

    /// Faded words at the right of a radio select's options in a box, one
    /// per option in their order.
    pub(crate) fn option_asides(mut self, asides: &[&str]) -> Self {
        self.option_asides = asides.iter().map(|aside| aside.to_string()).collect();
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

    /// The keys a form asked in a box names while this field has the focus,
    /// in place of the form's own.
    pub(crate) fn keys(mut self, keys: HintLadder<'static>) -> Self {
        self.keys = Some(keys);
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

    /// A several-line field asked in a box shows `rows` rows of text,
    /// scrolling past them, rather than growing with its text.
    pub(crate) fn rows(mut self, rows: usize) -> Self {
        self.rows = Some(rows.max(1));
        self
    }

    /// Faded words at the right of a several-line field's label row, when
    /// the form is asked in a box.
    pub(crate) fn label_tag(mut self, tag: &str) -> Self {
        self.label_tag = Some(tag.to_string());
        self
    }

    /// Faded words at the right end of a text field's well or a checkbox's
    /// row, such as what a value of it means, when the form is asked in a
    /// box.
    pub(crate) fn aside(mut self, aside: &str) -> Self {
        self.aside = Some(aside.to_string());
        self
    }

    /// Sets a note `columns` in from the left of a box, wrapping it that
    /// much narrower.
    pub(crate) fn indent(mut self, columns: u16) -> Self {
        self.indent = columns;
        self
    }

    /// A checkbox drawn in a box as a filled or an empty square, its text
    /// in the column a radio option's text starts in.
    pub(crate) fn square(mut self) -> Self {
        self.square = true;
        self
    }

    /// Draws a section title in a box faded and wrapped to the box, as a
    /// question put to the reader rather than a heading cut at the border.
    pub(crate) fn faded(mut self) -> Self {
        self.faded = true;
        self
    }

    fn is_input(&self) -> bool {
        !matches!(self.kind, Kind::Section | Kind::Note(_) | Kind::Hidden(_))
    }

    /// How many places in it the focus can be: one per list item plus
    /// the add row, one for any other input.
    fn stops(&self) -> usize {
        match &self.kind {
            _ if self.locked => 0,
            Kind::Section | Kind::Note(_) | Kind::Hidden(_) => 0,
            Kind::List(items) => items.len() + 1,
            Kind::Text { .. }
            | Kind::Select { .. }
            | Kind::Radio { .. }
            | Kind::Check(_)
            | Kind::Lines(_)
            | Kind::Pick(_) => 1,
        }
    }

    fn is_empty(&self) -> bool {
        match &self.kind {
            Kind::Text { input, .. } | Kind::Lines(input) => input.is_empty(),
            Kind::List(items) => items.iter().all(|item| item.input.is_empty()),
            Kind::Pick(pick) => pick.picked.is_none(),
            Kind::Section
            | Kind::Note(_)
            | Kind::Select { .. }
            | Kind::Radio { .. }
            | Kind::Check(_)
            | Kind::Hidden(_) => false,
        }
    }

    /// A radio option's or a checkbox's mark, and the columns from the
    /// start of its row to its text; `None` for any other kind.
    fn choice_mark(&self, option: usize) -> Option<(&'static str, u16)> {
        let (mark, gap) = match &self.kind {
            Kind::Radio { chosen, .. } if option == *chosen => (RADIO_ON, 2),
            Kind::Radio { .. } => (RADIO_OFF, 2),
            Kind::Check(true) if self.square => (SQUARE_CHECKED, 2),
            Kind::Check(false) if self.square => (SQUARE_UNCHECKED, 2),
            Kind::Check(true) => (CHECKED, 1),
            Kind::Check(false) => (UNCHECKED, 1),
            _ => return None,
        };
        let width = u16::try_from(mark.width()).unwrap_or(u16::MAX);
        Some((mark, width.saturating_add(1 + gap)))
    }

    /// The rows a note drawn as `look` takes in a box `width` columns wide,
    /// set in by its indent.
    fn note_rows(&self, look: &NoteLook, width: u16) -> Vec<WellRow> {
        let room = usize::from(width.saturating_sub(self.indent));
        let indent = " ".repeat(usize::from(self.indent));
        match look {
            NoteLook::Plain => wrapped(&self.label, room)
                .into_iter()
                .map(|line| WellRow::Note(format!("{indent}{line}")))
                .collect(),
            NoteLook::Inked(runs) => wrap_runs(runs, room)
                .into_iter()
                .map(|mut line| {
                    line.insert(0, (Ink::Text, indent.clone()));
                    WellRow::Inked(line)
                })
                .collect(),
            NoteLook::Warning => wrapped(&self.label, room.saturating_sub(WARNING_MARK.width()))
                .into_iter()
                .map(WellRow::Warning)
                .collect(),
            NoteLook::Rule => vec![WellRow::Rule],
            NoteLook::Gap => vec![WellRow::Gap],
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

/// `runs` wrapped as `wrapped` wraps their text, each row keeping the ink
/// of the runs its text came from, as the detail pane wraps its spans.
fn wrap_runs(runs: &[(Ink, String)], width: usize) -> Vec<Vec<(Ink, String)>> {
    let text: String = runs.iter().map(|(_, run)| run.as_str()).collect();
    let mut ends = Vec::new();
    let mut end = 0;
    for (ink, run) in runs {
        end += run.len();
        ends.push((end, *ink));
    }
    let mut cursor = 0;
    wrapped(&text, width)
        .into_iter()
        .map(|piece| {
            let found = text[cursor..].find(&piece);
            debug_assert!(found.is_some(), "wrapped row {piece:?} is not in {text:?}");
            let start = cursor + found.unwrap_or(0);
            let stop = start + piece.len();
            cursor = stop;
            let mut from = start;
            let mut line = Vec::new();
            for &(end, ink) in &ends {
                if end <= from {
                    continue;
                }
                let to = end.min(stop);
                if to <= from {
                    break;
                }
                line.push((ink, text[from..to].to_string()));
                from = to;
            }
            line
        })
        .collect()
}

/// `text` in rows `width` wide, broken only at spaces so a flag such as
/// `--max-per-hour` stays whole; a word wider than a row is still split.
pub(super) fn command_rows(text: &str, width: usize) -> Vec<String> {
    let options = textwrap::Options::new(width.max(1))
        .word_separator(textwrap::WordSeparator::AsciiSpace)
        .word_splitter(textwrap::WordSplitter::NoHyphenation);
    textwrap::wrap(text, &options)
        .into_iter()
        .map(|line| line.into_owned())
        .collect()
}

/// A row of a several-line field's text as a box shows it: the line it is
/// part of and the characters of that line it holds, `start..end`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Wrapped {
    line: usize,
    start: usize,
    end: usize,
}

/// `lines` broken into rows `width` columns wide, after the last space that
/// fits where a row has one; a space that would overflow ends its row.
/// Width 0 leaves each line whole.
fn soft_wrap(lines: &[String], width: usize) -> Vec<Wrapped> {
    let mut rows = Vec::new();
    for (line, text) in lines.iter().enumerate() {
        let chars: Vec<char> = text.chars().collect();
        if width == 0 {
            rows.push(Wrapped {
                line,
                start: 0,
                end: chars.len(),
            });
            continue;
        }
        let (mut start, mut used, mut space) = (0, 0, None);
        for (at, &c) in chars.iter().enumerate() {
            let cols = c.width().unwrap_or(0);
            if used + cols > width && at > start {
                let end = match space {
                    _ if c == ' ' => at + 1,
                    Some(space) => space + 1,
                    None => at,
                };
                rows.push(Wrapped { line, start, end });
                start = end;
                space = None;
                if end > at {
                    used = 0;
                    continue;
                }
                used = chars[end..at].iter().filter_map(|c| c.width()).sum();
            }
            if c == ' ' {
                space = Some(at);
            }
            used += cols;
        }
        rows.push(Wrapped {
            line,
            start,
            end: chars.len(),
        });
    }
    rows
}

/// The row of `rows` the cursor at `(line, col)` is drawn on; a cursor
/// where a row breaks starts the next.
fn cursor_row(rows: &[Wrapped], DataCursor(line, col): DataCursor) -> usize {
    rows.iter()
        .rposition(|row| row.line == line && row.start <= col)
        .unwrap_or(0)
}

/// What a key did to a form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FormEvent {
    /// Ctrl+S, or Enter in a form that saves on it: save what the form holds.
    Submit,
    /// Enter picked a row of a pick field, and the focus moved on.
    Picked,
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
    /// The label column in a box is fitted to the longest label rather than
    /// fixed.
    fit_well_labels: bool,
    /// The blank columns after the longest label in a box whose labels are
    /// fitted, in place of a gap that grows with the box.
    well_label_gap: Option<u16>,
    /// No blank row after each input in a box.
    compact: bool,
    /// A fitted label column keeps the fewest gap however wide the box.
    tight_well_gap: bool,
    /// In a box, a text well sits directly on the text well or note after it.
    adjacent_wells: bool,
    /// In a box, a text well's aside too wide to sit beside its value takes
    /// rows of its own under the well.
    wrap_asides: bool,
    /// In a box, an input's error is wrapped onto as many rows as it takes
    /// instead of cut at the box's edge.
    wrap_errors: bool,
    /// In a box, the dialog's warning stays over the rows that scroll.
    pin_warning: bool,
    /// In a box, the focus on the last input shows the rows after it too.
    last_field_shows_notes: bool,
    /// Enter saves as Ctrl+S does.
    submit_on_enter: bool,
    /// The first row shown while no input has the focus, as in a form
    /// of locked fields only; with the focus, the focus places the rows.
    scroll: usize,
    /// The rows and the highest first row of the last frame drawn, what
    /// a scroll moves by and stops at.
    page: Cell<usize>,
    bottom: Cell<usize>,
    /// The columns a several-line field's rows wrap at in the last box
    /// drawn, what Up and Down move by; 0 before a box is drawn.
    wrap: Cell<usize>,
}

impl FormState {
    /// The focus starts on the first field that takes it.
    pub(crate) fn new(fields: Vec<Field>) -> Self {
        let mut state = Self {
            fields,
            focus: None,
            banner: None,
            label_width: LABEL_WIDTH,
            fit_well_labels: false,
            well_label_gap: None,
            compact: false,
            tight_well_gap: false,
            adjacent_wells: false,
            wrap_asides: false,
            wrap_errors: false,
            pin_warning: false,
            last_field_shows_notes: false,
            submit_on_enter: false,
            scroll: 0,
            page: Cell::new(0),
            bottom: Cell::new(0),
            wrap: Cell::new(0),
        };
        state.focus = state.stops().first().copied();
        state
    }

    /// The form with no input focused until `focus_input` gives one the
    /// focus, so it opens at its top.
    pub(crate) fn unfocused(mut self) -> Self {
        self.focus = None;
        self
    }

    /// Whether an input has the focus.
    pub(crate) fn has_focus(&self) -> bool {
        self.focus.is_some()
    }

    /// Gives the input labelled `label` the focus.
    pub(crate) fn focus_input(&mut self, label: &str) {
        if let Some(field) = self.input_at(label) {
            self.focus_field(field);
        }
    }

    pub(crate) fn label_width(mut self, width: u16) -> Self {
        self.label_width = width;
        self
    }

    /// In a box, the wells start past the longest label by an eighth of the
    /// room the label leaves, at least three columns, so they line up and
    /// the gap grows with the box.
    pub(crate) fn fit_well_labels(mut self) -> Self {
        self.fit_well_labels = true;
        self
    }

    /// In a box, the wells start `gap` columns past the longest label
    /// whatever the box's width.
    pub(crate) fn well_label_gap(mut self, gap: u16) -> Self {
        self.fit_well_labels = true;
        self.well_label_gap = Some(gap);
        self
    }

    /// In a box, each input follows the one before with no blank row
    /// between; a blank note puts one back where the form wants a gap.
    pub(crate) fn compact(mut self) -> Self {
        self.compact = true;
        self
    }

    /// Fits the label column as `fit_well_labels` does but with the gap
    /// held at its fewest three columns, for a form whose wells carry long
    /// asides.
    pub(crate) fn tight_well_labels(mut self) -> Self {
        self.fit_well_labels = true;
        self.tight_well_gap = true;
        self
    }

    /// In a box, no blank row parts a text well from a text well or a note
    /// right after it, so a run of wells reads as one group.
    pub(crate) fn adjacent_wells(mut self) -> Self {
        self.adjacent_wells = true;
        self
    }

    /// In a box, a text well's aside that does not fit beside its value is
    /// wrapped onto faded rows under the well instead of left out.
    pub(crate) fn wrap_asides(mut self) -> Self {
        self.wrap_asides = true;
        self
    }

    /// In a box, an input's error is wrapped under its value, later rows
    /// indented past the error mark, so a long refusal is read in full.
    pub(crate) fn wrap_errors(mut self) -> Self {
        self.wrap_errors = true;
        self
    }

    /// In a box, the dialog's warning and the blank after it are drawn
    /// fixed at the top and only the rows under them scroll, so the
    /// warning stays in view wherever the focus is.
    pub(crate) fn pin_warning(mut self) -> Self {
        self.pin_warning = true;
        self
    }

    /// In a box, the focus on the last input scrolls to the notes after it,
    /// as an unboxed form does, so a closing note can be read.
    pub(crate) fn last_field_shows_notes(mut self) -> Self {
        self.last_field_shows_notes = true;
        self
    }

    /// Enter saves as Ctrl+S does, for a form of one text field that has no
    /// next field to move to.
    pub(crate) fn submit_on_enter(mut self) -> Self {
        self.submit_on_enter = true;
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
            .rposition(|field| !matches!(field.kind, Kind::Note(_)))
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
        if let Some(taken) = self.own_key(key) {
            return taken;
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
    pub(crate) fn on_key(&mut self, key: PopupKey) -> FormEvent {
        match key {
            PopupKey::Text(event)
                if event.code == KeyCode::Char('s')
                    && event.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                FormEvent::Submit
            }
            PopupKey::Enter if self.submit_on_enter => FormEvent::Submit,
            PopupKey::Enter if self.focused_pick().is_some_and(|pick| pick.pick()) => {
                self.step(true);
                FormEvent::Picked
            }
            key if self.handle(key) => FormEvent::Taken,
            _ => FormEvent::Unused,
        }
    }

    /// The keys the focused field names, if it names its own.
    pub(crate) fn keys(&self) -> Option<HintLadder<'static>> {
        self.focus.and_then(|stop| self.fields[stop.field].keys)
    }

    /// The form with the focus on the input labelled `label`.
    pub(crate) fn focused(mut self, label: &str) -> Self {
        if let Some(field) = self.input_at(label) {
            self.focus_field(field);
        }
        self
    }

    /// Empties the input labelled `label`, a pick field's pick included,
    /// and gives it the focus.
    pub(crate) fn clear(&mut self, label: &str) {
        let Some(field) = self.input_at(label) else {
            return;
        };
        match &mut self.fields[field].kind {
            Kind::Text {
                input: text,
                masked,
            } => **text = input(*masked, ""),
            Kind::Lines(text) => **text = input(false, ""),
            Kind::List(items) => items.clear(),
            Kind::Check(checked) => *checked = false,
            Kind::Pick(pick) => {
                pick.picked = None;
                pick.highlighted = None;
                pick.query = input(false, "");
                pick.retarget();
            }
            Kind::Section
            | Kind::Note(_)
            | Kind::Select { .. }
            | Kind::Radio { .. }
            | Kind::Hidden(_) => {}
        }
        self.focus_field(field);
    }

    fn input_at(&self, label: &str) -> Option<usize> {
        self.fields
            .iter()
            .position(|field| field.is_input() && field.label == label)
    }

    fn focused_pick(&mut self) -> Option<&mut Pick> {
        let stop = self.focus?;
        match &mut self.fields[stop.field].kind {
            Kind::Pick(pick) => Some(pick),
            _ => None,
        }
    }

    /// The keys a several-line, pick, radio or checkbox field takes for
    /// itself: in the lines, Enter starts a new one and Up and Down move
    /// between the rows they wrap to; in a pick, Up and Down move the
    /// highlight and Enter picks; Space chooses a radio's next option,
    /// cycling, and toggles a checkbox, whether it comes as a key or as
    /// typed in a pane that types.
    fn own_key(&mut self, key: PopupKey) -> Option<bool> {
        let stop = self.focus?;
        let code = match (&mut self.fields[stop.field].kind, key) {
            (Kind::Lines(_), PopupKey::Enter) => KeyCode::Enter,
            (Kind::Lines(input), PopupKey::Up | PopupKey::Down) => {
                move_row(input, self.wrap.get(), key == PopupKey::Down);
                return Some(true);
            }
            (Kind::Pick(pick), PopupKey::Up | PopupKey::Down) => {
                pick.step(key == PopupKey::Down);
                return Some(true);
            }
            (Kind::Pick(pick), PopupKey::Enter) => {
                if pick.pick() {
                    self.step(true);
                }
                return Some(true);
            }
            (Kind::Radio { .. } | Kind::Check(_), PopupKey::Space) => return Some(self.turn(true)),
            (Kind::Radio { .. } | Kind::Check(_), PopupKey::Text(event))
                if event.code == KeyCode::Char(' ') && event.modifiers == KeyModifiers::NONE =>
            {
                return Some(self.turn(true));
            }
            _ => return None,
        };
        Some(self.type_key(KeyEvent::from(code)))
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

    /// What the input or hidden value labelled `label` holds.
    pub(crate) fn value(&self, label: &str) -> Option<Value> {
        let field = self.fields.iter().find(|field| {
            (field.is_input() || matches!(field.kind, Kind::Hidden(_))) && field.label == label
        })?;
        match &field.kind {
            Kind::Section | Kind::Note(_) => None,
            Kind::Hidden(value) => Some(Value::Text(value.clone())),
            Kind::Check(checked) => Some(Value::Text(if *checked { YES } else { NO }.to_string())),
            Kind::Text { input, masked } => {
                let text = input.lines().join("\n");
                Some(if *masked {
                    Value::Secret(Secret(text))
                } else {
                    Value::Text(text)
                })
            }
            Kind::Select { options, chosen } | Kind::Radio { options, chosen } => Some(
                Value::Text(options.get(*chosen).cloned().unwrap_or_default()),
            ),
            Kind::List(items) => Some(Value::Items(
                items
                    .iter()
                    .filter(|item| !item.input.is_empty())
                    .map(|item| item.input.lines().join("\n"))
                    .collect(),
            )),
            Kind::Lines(input) => Some(Value::Text(input.lines().join("\n"))),
            Kind::Pick(pick) => Some(Value::Text(
                pick.picked
                    .and_then(|at| pick.rows.key(at))
                    .map(str::to_string)
                    .unwrap_or_default(),
            )),
        }
    }

    /// The text the field labelled `label` holds; empty when it is missing,
    /// masked or a list.
    pub(crate) fn text(&self, label: &str) -> String {
        match self.value(label) {
            Some(Value::Text(text)) => text,
            _ => String::new(),
        }
    }

    /// Whether the checkbox labelled `label` is checked; `None` when there
    /// is no checkbox so labelled.
    pub(crate) fn checked(&self, label: &str) -> Option<bool> {
        self.fields.iter().find_map(|field| match field.kind {
            Kind::Check(checked) if field.label == label => Some(checked),
            _ => None,
        })
    }

    /// Every checkbox's state in field order, for checkboxes whose labels
    /// may repeat and so cannot be told apart by `checked`.
    pub(crate) fn checks(&self) -> Vec<bool> {
        self.fields
            .iter()
            .filter_map(|field| match field.kind {
                Kind::Check(checked) => Some(checked),
                _ => None,
            })
            .collect()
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

    /// Left and Right: a select's or radio's previous or next option, a
    /// checkbox toggled, or the cursor of a text field.
    fn turn(&mut self, forward: bool) -> bool {
        let Some(stop) = self.focus else {
            return false;
        };
        match &mut self.fields[stop.field].kind {
            Kind::Select { options, chosen } | Kind::Radio { options, chosen } => {
                let count = options.len();
                if count == 0 {
                    return false;
                }
                *chosen = (*chosen + if forward { 1 } else { count - 1 }) % count;
                true
            }
            Kind::Check(checked) => {
                *checked = !*checked;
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
            Kind::Text { input, .. } | Kind::Lines(input) => input,
            Kind::Pick(pick) => {
                if pick.query.input(key) {
                    pick.picked = None;
                    pick.retarget();
                    *error = None;
                }
                return true;
            }
            Kind::List(items) => {
                if stop.slot == items.len() {
                    if !matches!(key.code, KeyCode::Char(_)) {
                        return false;
                    }
                    items.push(Item::new(""));
                }
                &mut items[stop.slot].input
            }
            Kind::Section
            | Kind::Note(_)
            | Kind::Select { .. }
            | Kind::Radio { .. }
            | Kind::Check(_)
            | Kind::Hidden(_) => return false,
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
                Kind::Note(_) => {
                    rows.extend(wrapped(&entry.label, width).into_iter().map(Row::Note));
                }
                Kind::Hidden(_) => {}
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
            buf.set_stringn(marker_x, line.y, MARK, MARK.width(), theme.your_turn);
        }
        let x = self.value_x(line);
        let room = usize::from(line.right().saturating_sub(x));
        let style = if field.locked {
            theme.faded
        } else {
            Style::new()
        };
        match &field.kind {
            Kind::Section | Kind::Note(_) | Kind::Hidden(_) => {}
            Kind::Text { input, .. } | Kind::Lines(input) => {
                let placeholder = field.placeholder.as_deref();
                self.draw_input(input, placeholder, focused, style, (x, line.y, room), buf);
            }
            Kind::Pick(pick) => match pick.picked.filter(|_| !focused) {
                Some(at) => {
                    let (label, _) = pick.rows.picked(at);
                    buf.set_stringn(x, line.y, cut(label, room), room, style);
                }
                None => {
                    let placeholder = field.placeholder.as_deref();
                    self.draw_input(
                        &pick.query,
                        placeholder,
                        focused,
                        style,
                        (x, line.y, room),
                        buf,
                    );
                }
            },
            Kind::Select { options, chosen } | Kind::Radio { options, chosen } => {
                let option = options.get(*chosen).map_or("", String::as_str);
                let text = format!("‹ {option} ›"); // debris-exempt: the select's brackets
                buf.set_stringn(x, line.y, cut(&text, room), room, style);
            }
            Kind::Check(checked) => {
                let mark = if *checked { CHECKED } else { UNCHECKED };
                buf.set_stringn(x, line.y, mark, room, style);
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
            theme.your_turn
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
        let (x, _) = buf.set_stringn(x, y, CURSOR, room, self.theme.cursor);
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

    /// A row of a form asked in a box, `line` the text width inside its
    /// border and blank.
    fn draw_well_row(&self, row: &WellRow, line: Rect, buf: &mut Buffer) {
        let room = usize::from(line.width);
        match row {
            WellRow::Blank | WellRow::Gap => {}
            WellRow::Section(field) => {
                let title = &self.state.fields[*field].label;
                buf.set_stringn(line.x, line.y, title, room, self.theme.heading);
            }
            WellRow::Note(text) => {
                buf.set_stringn(line.x, line.y, text, room, self.theme.faded);
            }
            WellRow::Inked(runs) => {
                let mut x = line.x;
                for (ink, run) in runs {
                    let room = usize::from(line.right().saturating_sub(x));
                    (x, _) = buf.set_stringn(x, line.y, run, room, ink.style(self.theme));
                }
            }
            WellRow::Rule => {
                buf.set_stringn(
                    line.x,
                    line.y,
                    RULE.repeat(room),
                    room,
                    self.theme.separator,
                );
            }
            WellRow::Error(text) => {
                let x = line
                    .x
                    .saturating_add(self.state.well_label_column(line.width).saturating_add(1))
                    .min(line.right());
                let room = usize::from(line.right() - x);
                buf.set_stringn(x, line.y, text, room, self.error_style());
            }
            WellRow::Aside(text) => {
                let x = line
                    .x
                    .saturating_add(self.state.well_label_column(line.width).saturating_add(1))
                    .min(line.right());
                let room = usize::from(line.right() - x);
                buf.set_stringn(x, line.y, text, room, self.theme.faded);
            }
            WellRow::Warning(text) => {
                let (x, _) = buf.set_stringn(
                    line.x,
                    line.y,
                    WARNING_MARK,
                    room,
                    self.theme.thread_running,
                );
                let room = usize::from(line.right().saturating_sub(x));
                buf.set_stringn(x, line.y, text, room, self.theme.thread_running);
            }
            WellRow::Accent { lead, text } => {
                let (x, _) = buf.set_stringn(line.x, line.y, lead, room, self.theme.faded);
                let room = usize::from(line.right().saturating_sub(x));
                buf.set_stringn(x, line.y, cut(text, room), room, self.theme.your_turn);
            }
            WellRow::AccentMore { indent, text } => {
                let x = line
                    .x
                    .saturating_add(u16::try_from(*indent).unwrap_or(u16::MAX))
                    .min(line.right());
                let room = usize::from(line.right() - x);
                buf.set_stringn(x, line.y, cut(text, room), room, self.theme.your_turn);
            }
            WellRow::Label(field) => self.draw_lines_label(*field, line, buf),
            WellRow::Value(field) => self.draw_well_value(*field, line, buf),
            WellRow::Line { field, row: at } => self.draw_well_line(*field, *at, line, buf),
            WellRow::Pick { field, row } => self.draw_pick_row(*field, *row, line, buf),
            WellRow::Choice(choice) => self.draw_choice_row(choice, line, buf),
        }
    }

    fn is_focused(&self, field: usize) -> bool {
        self.state.focus.is_some_and(|stop| stop.field == field)
    }

    /// A several-line field's label over its well, its tag at the right.
    fn draw_lines_label(&self, field: usize, line: Rect, buf: &mut Buffer) {
        let mut label = line;
        if let Some(tag) = &self.state.fields[field].label_tag {
            let width = u16::try_from(tag.width()).unwrap_or(u16::MAX);
            let x = line.right().saturating_sub(width).max(line.x);
            buf.set_stringn(
                x,
                line.y,
                tag,
                usize::from(line.right() - x),
                self.theme.faded,
            );
            label.width = x.saturating_sub(line.x + 1);
        }
        self.draw_well_label(field, label, buf);
    }

    fn draw_well_label(&self, field: usize, line: Rect, buf: &mut Buffer) {
        let style = if self.is_focused(field) {
            self.theme.your_turn
        } else {
            self.theme.faded
        };
        let label = &self.state.fields[field].label;
        let room = usize::from(line.width);
        buf.set_stringn(line.x, line.y, cut(label, room), room, style);
    }

    /// The label, then the value in a well to the row's end, with a pick
    /// field's faded words at the well's right. A text field's aside takes
    /// its room from the value's, and is left out of a well too narrow for
    /// both.
    fn draw_well_value(&self, field: usize, line: Rect, buf: &mut Buffer) {
        let label_width = self.state.well_label_column(line.width).min(line.width);
        let label = Rect::new(line.x, line.y, label_width.saturating_sub(1), 1);
        self.draw_well_label(field, label, buf);
        let well = Rect::new(line.x + label_width, line.y, line.width - label_width, 1);
        if well.width < 2 {
            return;
        }
        buf.set_style(well, self.theme.surface_base);
        let entry = &self.state.fields[field];
        let focused = self.is_focused(field);
        let value = Style::new().add_modifier(Modifier::BOLD);
        let placeholder = entry.placeholder.as_deref();
        let at = (well.x + 1, line.y, usize::from(well.width - 2));
        let room = at.2;
        let right = match &entry.kind {
            Kind::Text { input, .. } | Kind::Lines(input) => {
                let aside = entry
                    .aside
                    .as_deref()
                    .filter(|aside| aside.width() + 1 < room);
                let room = room - aside.map_or(0, |aside| aside.width() + 1);
                self.draw_input(input, placeholder, focused, value, (at.0, at.1, room), buf);
                aside
            }
            Kind::Select { options, chosen } => {
                let option = options.get(*chosen).map_or("", String::as_str);
                let text = format!("‹ {option} ›"); // debris-exempt: the select's brackets
                buf.set_stringn(at.0, at.1, cut(&text, room), room, value);
                None
            }
            Kind::List(items) => {
                let text = items
                    .iter()
                    .map(|item| item.input.lines().join(" "))
                    .collect::<Vec<_>>()
                    .join(", ");
                buf.set_stringn(at.0, at.1, cut(&text, room), room, value);
                None
            }
            Kind::Pick(pick) => match pick.picked.filter(|_| !focused) {
                Some(picked) => {
                    let (label, note) = pick.rows.picked(picked);
                    buf.set_stringn(at.0, at.1, cut(label, room), room, value);
                    note
                }
                None => {
                    self.draw_input(&pick.query, None, focused, value, at, buf);
                    placeholder
                }
            },
            Kind::Section
            | Kind::Note(_)
            | Kind::Hidden(_)
            | Kind::Radio { .. }
            | Kind::Check(_) => None,
        };
        if let Some(right) = right {
            let width = u16::try_from(right.width()).unwrap_or(u16::MAX);
            let x = well.right().saturating_sub(width + 1).max(at.0);
            let room = usize::from(well.right() - x);
            buf.set_stringn(x, line.y, right, room, self.theme.faded);
        }
    }

    /// The row `at` of a several-line field's wrapped text in a well across
    /// the row, with the cursor on its row while the field has the focus.
    fn draw_well_line(&self, field: usize, at: usize, line: Rect, buf: &mut Buffer) {
        let Kind::Lines(input) = &self.state.fields[field].kind else {
            return;
        };
        buf.set_style(line, self.theme.surface_base);
        let rows = soft_wrap(input.lines(), self.state.wrap.get());
        let Some(shown) = rows.get(at) else {
            return;
        };
        let x = line.x + 1;
        let room = usize::from(line.width.saturating_sub(2));
        let text: String = input.lines()[shown.line]
            .chars()
            .take(shown.end)
            .skip(shown.start)
            .collect();
        let cursor = input.cursor();
        if !self.is_focused(field) || cursor_row(&rows, cursor) != at {
            buf.set_stringn(x, line.y, cut(&text, room), room, Style::new());
            return;
        }
        let split = text
            .char_indices()
            .nth(cursor.1 - shown.start)
            .map_or(text.len(), |(at, _)| at);
        let (before, after) = text.split_at(split);
        let (x, _) = buf.set_stringn(x, line.y, before, room, Style::new());
        let room = room.saturating_sub(before.width());
        let (x, _) = buf.set_stringn(x, line.y, CURSOR, room, self.theme.cursor);
        let room = room.saturating_sub(CURSOR.width());
        buf.set_stringn(x, line.y, after, room, Style::new());
    }

    /// A row an open pick field lists, indented to its depth, its tag at
    /// the right; the highlight spans the box from border to border.
    fn draw_pick_row(&self, field: usize, row: usize, line: Rect, buf: &mut Buffer) {
        let Kind::Pick(pick) = &self.state.fields[field].kind else {
            return;
        };
        if pick.highlighted == Some(row) {
            let band = Rect::new(line.x.saturating_sub(1), line.y, line.width + 2, 1);
            buf.set_style(band, self.theme.selection);
            buf.set_stringn(band.x, line.y, MARK, 1, self.theme.your_turn);
        }
        let (text, tag) = pick.rows.draw(row, self.theme);
        let x = line
            .x
            .saturating_add(pick.rows.depth(row) * 2)
            .min(line.right());
        let mut end = line.right();
        if let Some(tag) = &tag {
            let width = u16::try_from(tag.width()).unwrap_or(u16::MAX);
            end = line.right().saturating_sub(width).max(x);
            buf.set_span(end, line.y, tag, line.right() - end);
        }
        buf.set_line(x, line.y, &text, end.saturating_sub(x + 1));
    }

    /// A row of a radio option or a checkbox: on its first, the focus mark
    /// in the blank by the border and the option's mark, then its text and
    /// its aside against the right edge.
    fn draw_choice_row(&self, choice: &ChoiceRow, line: Rect, buf: &mut Buffer) {
        let entry = &self.state.fields[choice.field];
        let Some((mark, indent)) = entry.choice_mark(choice.option) else {
            return;
        };
        let room = |x: u16| usize::from(line.right().saturating_sub(x));
        let (mark_style, text_style) = if entry.locked {
            (self.theme.faded, self.theme.faded)
        } else {
            (self.theme.your_turn, Style::new())
        };
        if choice.first {
            let marked = match &entry.kind {
                Kind::Radio { chosen, .. } => *chosen == choice.option,
                _ => true,
            };
            if marked && self.is_focused(choice.field) {
                let x = line.x.saturating_sub(1);
                buf.set_stringn(x, line.y, MARK, 1, self.theme.your_turn);
            }
            let x = line.x.saturating_add(1);
            buf.set_stringn(x, line.y, mark, room(x), mark_style);
        }
        let x = line.x.saturating_add(indent);
        buf.set_stringn(x, line.y, &choice.text, room(x), text_style);
        if let Some(aside) = &choice.aside {
            let width = u16::try_from(aside.width()).unwrap_or(u16::MAX);
            let aside_x = line.right().saturating_sub(width).max(x);
            let room = room(aside_x);
            buf.set_stringn(aside_x, line.y, cut(aside, room), room, self.theme.faded);
        }
    }
}

/// A form asked in a box of its own over a screen, as a dialog is asked.
pub(crate) struct FormDialog {
    pub(crate) state: FormState,
    title: String,
    /// Faded words at the right of the top border, such as whom the form
    /// writes to.
    note: String,
    /// The keys named while the focused field names none of its own.
    hints: HintLadder<'static>,
    rule_above_notes: bool,
    /// A note after the form's own, made from what the form holds each
    /// time the box is drawn.
    live_note: Option<LiveNote>,
    /// Notes after the live note, inked or plain, made from what the form
    /// holds each time the box is drawn.
    live_notes: Option<LiveNotes>,
    /// The columns the box takes on a 120-column screen, kept as its share
    /// of any other; without it the box grows to `FORM_WIDTH`.
    width_share: Option<u16>,
    /// Paragraphs over the fields in the warning colour, each line marked,
    /// the box framed in the same colour while there are any.
    warning: Vec<String>,
    /// The line under a dashed rule that ends the box: faded words, then
    /// words in the accent.
    accent_note: Option<(String, String)>,
    /// The frame's ink while the box has no warning; without one the
    /// frame is drawn in the text colour.
    frame_ink: Option<Ink>,
    /// Sits one row above centre, as a menu dialog does.
    above_centre: bool,
}

type LiveNote = Box<dyn Fn(&FormState) -> String + Send>;
type LiveNotes = Box<dyn Fn(&FormState) -> Vec<Field> + Send>;

impl FormDialog {
    pub(crate) fn new(
        title: impl Into<String>,
        note: impl Into<String>,
        state: FormState,
        hints: HintLadder<'static>,
    ) -> Self {
        Self {
            state,
            title: title.into(),
            note: note.into(),
            hints,
            rule_above_notes: false,
            live_note: None,
            live_notes: None,
            width_share: None,
            warning: Vec::new(),
            accent_note: None,
            frame_ink: None,
            above_centre: false,
        }
    }

    pub(crate) fn rule_above_notes(mut self) -> Self {
        self.rule_above_notes = true;
        self
    }

    pub(crate) fn live_note(
        mut self,
        note: impl Fn(&FormState) -> String + Send + 'static,
    ) -> Self {
        self.live_note = Some(Box::new(note));
        self
    }

    /// Notes the box draws after its fields, as `notes` makes them from
    /// what the form holds each time the box is drawn, so a note can take
    /// an ink from what it says.
    pub(crate) fn live_notes(
        mut self,
        notes: impl Fn(&FormState) -> Vec<Field> + Send + 'static,
    ) -> Self {
        self.live_notes = Some(Box::new(notes));
        self
    }

    /// Draws the frame in `ink` while the box has no warning.
    pub(crate) fn frame_ink(mut self, ink: Ink) -> Self {
        self.frame_ink = Some(ink);
        self
    }

    /// As wide as `reference` columns are of a 120-column screen, in the
    /// same share of the screen it is drawn over, for a form whose lines are
    /// longer.
    pub(crate) fn width_share(mut self, reference: u16) -> Self {
        self.width_share = Some(reference);
        self
    }

    /// One row above centre, for a form asked in place of a menu dialog.
    pub(crate) fn above_centre(mut self) -> Self {
        self.above_centre = true;
        self
    }

    /// Opens the box with `warning`'s paragraphs, each wrapped after the
    /// warning mark in the warning colour, which also colours the frame.
    pub(crate) fn set_warning(&mut self, warning: Vec<String>) {
        self.warning = warning;
    }

    /// Ends the box with a dashed rule over `lead` faded and `text` in the
    /// accent, such as the command line the form stands for. Text too long
    /// for its row wraps onto rows indented under its start.
    pub(crate) fn set_accent_note(&mut self, lead: impl Into<String>, text: impl Into<String>) {
        self.accent_note = Some((lead.into(), text.into()));
    }

    /// The warning's wrapped lines and a blank after them, or no rows while
    /// there is no warning.
    fn warning_rows(&self, width: u16) -> Vec<WellRow> {
        if self.warning.is_empty() {
            return Vec::new();
        }
        let room = usize::from(width).saturating_sub(WARNING_MARK.width());
        let mut rows: Vec<WellRow> = self
            .warning
            .iter()
            .flat_map(|paragraph| wrapped(paragraph, room))
            .map(WellRow::Warning)
            .collect();
        rows.push(WellRow::Blank);
        rows
    }

    /// `rows` after the warning and a blank unless the warning is pinned,
    /// with the live note after them, the rule over the notes they end with
    /// and the accent note last. The blank after the warning goes when the
    /// rows would not fit in `height`, so a short box gives up that gap
    /// before its last rows, and then each gap field in turn while they
    /// still would not.
    fn with_notes(&self, mut rows: Vec<WellRow>, width: u16, height: usize) -> Vec<WellRow> {
        let mut warning_gap = None;
        if !self.state.pin_warning && !self.warning.is_empty() {
            let warning = self.warning_rows(width);
            warning_gap = Some(warning.len() - 1);
            rows.splice(0..0, warning);
        }
        if let Some(note) = &self.live_note {
            let text = note(&self.state);
            rows.extend(
                wrapped(&text, usize::from(width))
                    .into_iter()
                    .map(WellRow::Note),
            );
        }
        if let Some(notes) = &self.live_notes {
            for note in notes(&self.state) {
                if let Kind::Note(look) = &note.kind {
                    rows.extend(note.note_rows(look, width));
                }
            }
        }
        let notes = rows
            .iter()
            .rev()
            .take_while(|row| matches!(row, WellRow::Note(_)))
            .count();
        if self.rule_above_notes && notes > 0 {
            rows.insert(rows.len() - notes, WellRow::Rule);
        }
        if let Some((lead, text)) = &self.accent_note {
            let indent = lead.width();
            let mut lines =
                command_rows(text, usize::from(width).saturating_sub(indent)).into_iter();
            rows.push(WellRow::Rule);
            rows.push(WellRow::Accent {
                lead: lead.clone(),
                text: lines.next().unwrap_or_default(),
            });
            rows.extend(lines.map(|text| WellRow::AccentMore { indent, text }));
        }
        if let Some(gap) = warning_gap.filter(|_| rows.len() > height) {
            rows.remove(gap);
        }
        while rows.len() > height {
            let Some(gap) = rows.iter().position(|row| matches!(row, WellRow::Gap)) else {
                break;
            };
            rows.remove(gap);
        }
        rows
    }
}

/// A row of a form asked in a box.
enum WellRow {
    Blank,
    /// A blank row of a gap field.
    Gap,
    Section(usize),
    Note(String),
    /// A row of an inked note, each run in its ink.
    Inked(Vec<(Ink, String)>),
    Rule,
    /// A line of the warning, drawn after its mark.
    Warning(String),
    /// The accent note: `lead` faded, then `text` in the accent.
    Accent {
        /// Words that introduce the note, such as "Same as ".
        lead: String,
        /// The first row of what the note stands for.
        text: String,
    },
    /// A further row of the accent note's text, `indent` columns in so it
    /// lines up under the first.
    AccentMore {
        indent: usize,
        text: String,
    },
    /// A field's label, and its value in a well beside it.
    Value(usize),
    /// A several-line field's label, over its well.
    Label(usize),
    /// A row of a several-line field's well, showing its text's wrapped
    /// row `row`.
    Line {
        field: usize,
        row: usize,
    },
    /// A row an open pick field lists.
    Pick {
        field: usize,
        row: usize,
    },
    /// A row of a radio option or a checkbox.
    Choice(ChoiceRow),
    Error(String),
    /// A row of a text well's aside under the well, under `wrap_asides`.
    Aside(String),
}

/// A row of a radio option, or of a checkbox as its only option: the text
/// wrapped to the row, its mark drawn on the first, and the aside on the
/// row it fits beside the text or on a row of its own.
struct ChoiceRow {
    field: usize,
    option: usize,
    first: bool,
    text: String,
    aside: Option<String>,
}

/// The rows of an option whose text starts `indent` columns into a row
/// `width` wide; text wraps, and an aside that does not fit beside the
/// last row of text drops to a row of its own.
fn choice_rows(
    field: usize,
    option: usize,
    text: &str,
    aside: Option<&str>,
    indent: u16,
    width: u16,
) -> Vec<WellRow> {
    let room = usize::from(width.saturating_sub(indent));
    let lines = wrapped(text, room);
    let beside = aside.is_some_and(|aside| {
        lines
            .last()
            .is_some_and(|last| last.width() + 1 + aside.width() <= room)
    });
    let mut rows: Vec<ChoiceRow> = lines
        .into_iter()
        .enumerate()
        .map(|(at, text)| ChoiceRow {
            field,
            option,
            first: at == 0,
            text,
            aside: None,
        })
        .collect();
    match (aside, rows.last_mut()) {
        (Some(aside), Some(last)) if beside => last.aside = Some(aside.to_string()),
        (Some(aside), _) => rows.push(ChoiceRow {
            field,
            option,
            first: false,
            text: String::new(),
            aside: Some(aside.to_string()),
        }),
        (None, _) => {}
    }
    rows.into_iter().map(WellRow::Choice).collect()
}

impl FormState {
    /// The columns before the wells in a box whose text is `text_width`
    /// wide: the labels drawn beside a well and the gap after them.
    fn well_label_column(&self, text_width: u16) -> u16 {
        if !self.fit_well_labels {
            return WELL_LABEL_WIDTH;
        }
        let longest = self
            .fields
            .iter()
            .filter(|entry| {
                entry.is_input()
                    && !matches!(
                        entry.kind,
                        Kind::Lines(_) | Kind::Radio { .. } | Kind::Check(_)
                    )
            })
            .map(|entry| entry.label.width())
            .max()
            .unwrap_or(0);
        let longest = u16::try_from(longest).unwrap_or(u16::MAX);
        let gap = if self.tight_well_gap {
            WELL_LABEL_GAP
        } else {
            self.well_label_gap
                .unwrap_or_else(|| (text_width.saturating_sub(longest) / 8).max(WELL_LABEL_GAP))
        };
        longest.saturating_add(gap)
    }

    /// Lays the form out as a box shows it, `width` columns wide: each
    /// input a blank row from the next unless the form is compact or
    /// `adjacent_wells` joins them, an error under its input's value,
    /// wrapped under `wrap_errors`, a focused pick field with the rows its
    /// query finds under it instead, as many as fit under the field in
    /// `height` rows and with the highlighted one among them, and a radio
    /// or checkbox as the rows of its options without its label.
    fn well_rows(&self, width: u16, height: usize) -> Vec<WellRow> {
        let mut rows = Vec::new();
        for (field, entry) in self.fields.iter().enumerate() {
            let focused = self.focus.is_some_and(|stop| stop.field == field);
            match &entry.kind {
                Kind::Section if entry.faded => rows.extend(
                    command_rows(&entry.label, usize::from(width))
                        .into_iter()
                        .map(WellRow::Note),
                ),
                Kind::Section => rows.push(WellRow::Section(field)),
                Kind::Hidden(_) => {}
                Kind::Note(look) => rows.extend(entry.note_rows(look, width)),
                Kind::Lines(input) => {
                    rows.push(WellRow::Label(field));
                    let (first, count) = self.lines_window(input, entry.rows);
                    rows.extend((first..first + count).map(|row| WellRow::Line { field, row }));
                }
                Kind::Radio { options, .. } => {
                    // A radio with no options still holds a focus stop, so it
                    // draws one empty option, as a select draws an empty well.
                    let blank = [String::new()];
                    let options = if options.is_empty() {
                        &blank[..]
                    } else {
                        options
                    };
                    for (option, text) in options.iter().enumerate() {
                        let aside = entry
                            .option_asides
                            .get(option)
                            .map(String::as_str)
                            .filter(|aside| !aside.is_empty());
                        let indent = entry.choice_mark(option).map_or(0, |(_, indent)| indent);
                        rows.extend(choice_rows(field, option, text, aside, indent, width));
                    }
                }
                Kind::Check(_) => {
                    let indent = entry.choice_mark(0).map_or(0, |(_, indent)| indent);
                    let aside = entry.aside.as_deref();
                    rows.extend(choice_rows(field, 0, &entry.label, aside, indent, width));
                }
                Kind::Pick(pick) if focused => {
                    rows.push(WellRow::Value(field));
                    let shown = pick.shown();
                    let room = height.saturating_sub(1).max(1);
                    let at = pick
                        .highlighted
                        .and_then(|highlighted| shown.iter().position(|&row| row == highlighted))
                        .unwrap_or(0);
                    rows.extend(
                        shown
                            .into_iter()
                            .skip(window_start(at, room))
                            .take(room)
                            .map(|row| WellRow::Pick { field, row }),
                    );
                }
                Kind::Text { .. } => {
                    rows.push(WellRow::Value(field));
                    rows.extend(self.aside_rows(entry, width));
                }
                _ => rows.push(WellRow::Value(field)),
            }
            if let Some(error) = &entry.error {
                rows.extend(self.error_rows(error, width));
            }
            let open_pick = focused && matches!(entry.kind, Kind::Pick(_));
            if entry.is_input() && !open_pick && !self.compact && !self.joins_next(field) {
                rows.push(WellRow::Blank);
            }
        }
        rows
    }

    /// The rows of an input's error: one the draw cuts at the box's edge,
    /// or under `wrap_errors` the error wrapped to the room right of the
    /// label column.
    fn error_rows(&self, error: &str, width: u16) -> Vec<WellRow> {
        if !self.wrap_errors {
            return vec![WellRow::Error(format!("{ERROR}{error}"))];
        }
        let column = self.well_label_column(width).saturating_add(1);
        let room = usize::from(width.saturating_sub(column)).saturating_sub(ERROR.width());
        wrapped(error, room)
            .into_iter()
            .enumerate()
            .map(|(at, line)| {
                let prefix = if at == 0 { ERROR } else { ERROR_INDENT };
                WellRow::Error(format!("{prefix}{line}"))
            })
            .collect()
    }

    /// Under `wrap_asides`, the rows of a text well's aside that does not
    /// fit beside its value, wrapped to the well; none while it fits, as
    /// `draw_well_value` then draws it beside the value.
    fn aside_rows(&self, entry: &Field, width: u16) -> Vec<WellRow> {
        let well = width.saturating_sub(self.well_label_column(width));
        let room = usize::from(well.saturating_sub(2));
        match entry.aside.as_deref() {
            Some(aside) if self.wrap_asides && aside.width() + 1 >= room => {
                command_rows(aside, room)
                    .into_iter()
                    .map(WellRow::Aside)
                    .collect()
            }
            _ => Vec::new(),
        }
    }

    /// Whether `field` is a text well drawn directly on the next shown
    /// field, under `adjacent_wells`; a well showing an error keeps the
    /// blank so the error is not read as the next well's.
    fn joins_next(&self, field: usize) -> bool {
        let is_text = |entry: &Field| matches!(entry.kind, Kind::Text { .. });
        let entry = &self.fields[field];
        self.adjacent_wells
            && is_text(entry)
            && entry.error.is_none()
            && self.fields[field + 1..]
                .iter()
                .find(|next| !matches!(next.kind, Kind::Hidden(_)))
                .is_some_and(|next| is_text(next) || matches!(next.kind, Kind::Note(_)))
    }

    /// The first of `rows` shown in `height` rows: far enough down to show
    /// the focused field from its label to its cursor's line or its pick
    /// highlight or a radio's or checkbox's last row, and the aside and
    /// error under it; on the last input of a form whose last field shows
    /// its notes, every row after it too.
    fn well_top(&self, rows: &[WellRow], height: usize) -> usize {
        let Some(focus) = self.focus else {
            return 0;
        };
        let field = focus.field;
        let Some(start) = rows.iter().position(|row| match row {
            WellRow::Value(at) | WellRow::Label(at) => *at == field,
            WellRow::Choice(choice) => choice.field == field,
            _ => false,
        }) else {
            return 0;
        };
        let (cursor, highlighted) = match &self.fields[field].kind {
            Kind::Lines(input) => {
                let rows = soft_wrap(input.lines(), self.wrap.get());
                (Some(cursor_row(&rows, input.cursor())), None)
            }
            Kind::Pick(pick) => (None, pick.highlighted),
            _ => (None, None),
        };
        let anchor = rows
            .iter()
            .rposition(|row| match row {
                WellRow::Line { field: at, row } => *at == field && Some(*row) == cursor,
                WellRow::Pick { field: at, row } => *at == field && Some(*row) == highlighted,
                WellRow::Choice(choice) => choice.field == field,
                _ => false,
            })
            .unwrap_or(start);
        let errors = rows[anchor + 1..]
            .iter()
            .take_while(|row| matches!(row, WellRow::Aside(_) | WellRow::Error(_)))
            .count();
        let end = if self.last_field_shows_notes && self.stops().last() == Some(&focus) {
            rows.len() - 1
        } else {
            anchor + errors
        };
        let bottom = rows.len().saturating_sub(height);
        window_start(end, height)
            .min(start)
            .min(bottom)
            .max(window_start(anchor, height))
    }

    /// The first wrapped row a several-line field's well shows and how many
    /// rows it has: `fixed`, else two past the text up to `LINES_MAX`,
    /// keeping the cursor's row in view.
    fn lines_window(&self, input: &TextArea, fixed: Option<usize>) -> (usize, usize) {
        let rows = soft_wrap(input.lines(), self.wrap.get());
        let used = if input.is_empty() { 0 } else { rows.len() };
        let count = fixed.unwrap_or((used + LINES_SPARE).min(LINES_MAX));
        let cursor = cursor_row(&rows, input.cursor());
        (window_start(cursor, count), count)
    }
}

/// The columns a several-line field's text wraps at in a box whose text is
/// `text_width` wide: its well's blank each side and a column for the
/// cursor after a full row.
fn wrap_width(text_width: u16) -> usize {
    usize::from(text_width)
        .saturating_sub(2 + CURSOR.width())
        .max(1)
}

/// Moves the cursor of `input`, wrapped at `width`, to the row above or
/// below, as near its column as that row allows; past the first or last
/// row it stays.
fn move_row(input: &mut TextArea, width: usize, down: bool) {
    let rows = soft_wrap(input.lines(), width);
    let DataCursor(line, col) = input.cursor();
    let at = cursor_row(&rows, input.cursor());
    let Some(next) = (if down {
        Some(at + 1)
    } else {
        at.checked_sub(1)
    }) else {
        return;
    };
    let Some(&target) = rows.get(next) else {
        return;
    };
    let offset: usize = input.lines()[line]
        .chars()
        .take(col)
        .skip(rows[at].start)
        .filter_map(|c| c.width())
        .sum();
    let mut used = 0;
    let mut to = target.start;
    for c in input.lines()[target.line]
        .chars()
        .take(target.end)
        .skip(target.start)
    {
        used += c.width().unwrap_or(0);
        if used > offset {
            break;
        }
        to += 1;
    }
    let breaks = rows
        .get(next + 1)
        .is_some_and(|after| after.line == target.line);
    if breaks && to == target.end && to > target.start {
        to -= 1;
    }
    let jump = |at: usize| u16::try_from(at).unwrap_or(u16::MAX);
    input.move_cursor(CursorMove::Jump(jump(target.line), jump(to)));
}

/// The form dialog centred in `upper`, the screen above the status line,
/// as tall as its rows need and a row clear of the top where it can be, on
/// a band of the chrome surface a column wider on each side.
pub(crate) struct FormDialogView<'a> {
    pub(crate) dialog: &'a FormDialog,
    pub(crate) theme: &'a Theme,
}

impl Widget for FormDialogView<'_> {
    fn render(self, upper: Rect, buf: &mut Buffer) {
        let dialog = self.dialog;
        let theme = self.theme;
        let room = upper.inner(MARGIN).intersection(*buf.area());
        let width = dialog
            .width_share
            .map_or(FORM_WIDTH, |reference| share_width(reference, upper.width))
            .min(room.width.saturating_sub(2));
        if width <= BOX_CHROME || room.height < 3 {
            return;
        }
        let text_width = width - BOX_CHROME;
        dialog.state.wrap.set(wrap_width(text_width));
        let pinned = if dialog.state.pin_warning {
            dialog.warning_rows(text_width)
        } else {
            Vec::new()
        };
        let inner = usize::from(room.height - 2).saturating_sub(pinned.len());
        let rows = dialog.with_notes(dialog.state.well_rows(text_width, inner), text_width, inner);
        let height = u16::try_from(pinned.len() + rows.len())
            .unwrap_or(u16::MAX)
            .saturating_add(2)
            .min(room.height);
        let scrolled = usize::from(height - 2).saturating_sub(pinned.len());
        let top = dialog.state.well_top(&rows, scrolled);
        let spare = room.height - height;
        // Above centre only by a row the room has spare, never out of it.
        let below = (spare / 2)
            .max(1)
            .min(spare)
            .saturating_sub(u16::from(dialog.above_centre));
        let area = Rect {
            x: upper.x + (upper.width - width) / 2,
            y: room.y + below,
            width,
            height,
        };
        let band = Rect {
            x: area.x.saturating_sub(1),
            width: area.width + 2,
            ..area
        }
        .intersection(room);
        Clear.render(band, buf);
        buf.set_style(band, theme.surface_chrome);
        let hints = dialog.state.keys().unwrap_or(dialog.hints);
        let frame_style = match dialog.frame_ink {
            _ if !dialog.warning.is_empty() => theme.thread_running,
            Some(ink) => ink.style(theme),
            None => Style::new(),
        };
        let mut block = Block::bordered()
            .border_style(frame_style)
            .title(Span::styled(format!(" {} ", dialog.title), theme.title))
            .title_bottom(hint_line(hints, width, theme));
        if !dialog.note.is_empty() {
            block = block
                .title(Line::styled(format!(" {} ", dialog.note), theme.faded).right_aligned());
        }
        buf.set_style(area, theme.surface_raised);
        block.render(area, buf);
        let view = FormView {
            state: &dialog.state,
            theme,
        };
        let x = area.x + 2;
        for (y, row) in (area.y + 1..area.bottom() - 1).zip(pinned.iter().chain(&rows[top..])) {
            view.draw_well_row(row, Rect::new(x, y, text_width, 1), buf);
        }
    }
}

/// The rows of the box titled `title` in a whole screen drawn into
/// `buffer`, checked to sit where a form dialog sits in the screen above
/// the first rule across its width, the area the TUI draws pop-ups in.
/// For pop-ups' tests that draw a form at several terminal sizes.
#[cfg(test)]
pub(crate) fn assert_placed_as_a_form(buffer: &Buffer, title: &str) -> Vec<String> {
    let screen = buffer.area;
    let rule = screen
        .rows()
        .position(|row| row.positions().all(|at| buffer[at].symbol() == "─")) // debris-exempt: the drawn rule
        .unwrap_or_else(|| panic!("no rule across the screen"));
    let upper = Rect {
        height: u16::try_from(rule).unwrap_or(u16::MAX),
        ..screen
    };
    let room = upper.inner(MARGIN);
    let area = boxed(buffer, title);
    assert_eq!(
        area.intersection(room),
        area,
        "{area:?} spills out of {room:?}"
    );
    assert_eq!(
        area.width,
        FORM_WIDTH.min(room.width - 2),
        "{area:?} in {room:?}"
    );
    assert!(
        (area.x - room.x).abs_diff(room.right() - area.right()) <= 1,
        "{area:?} is not centred in {room:?}"
    );
    let spare = room.height - area.height;
    assert_eq!(
        area.y - room.y,
        (spare / 2).max(1).min(spare),
        "{area:?} in {room:?}"
    );
    area.rows()
        .map(|row| row.positions().map(|at| buffer[at].symbol()).collect())
        .collect()
}

/// The box in `buffer` whose top border starts with `title`: from its top
/// left corner to the first top right one after it and down to the bottom
/// left one under it.
#[cfg(test)]
fn boxed(buffer: &Buffer, title: &str) -> Rect {
    use ratatui::layout::Position;
    let area = buffer.area;
    let shows = |x: u16, y: u16, text: &str| {
        (x..).zip(text.chars()).all(|(x, c)| {
            buffer
                .cell((x, y))
                .is_some_and(|cell| cell.symbol().chars().eq([c]))
        })
    };
    let corner = format!("┌ {title} "); // debris-exempt: the box's drawn corner
    let Position { x, y } = area
        .positions()
        .find(|at| shows(at.x, at.y, &corner))
        .unwrap_or_else(|| panic!("no box titled {title}"));
    let right = (x + 1..area.right())
        .find(|&at| shows(at, y, "┐")) // debris-exempt: the box's drawn corner
        .unwrap_or_else(|| panic!("the box titled {title} has no right corner"));
    let bottom = (y + 1..area.bottom())
        .find(|&at| shows(x, at, "└")) // debris-exempt: the box's drawn corner
        .unwrap_or_else(|| panic!("the box titled {title} has no bottom"));
    Rect::new(x, y, right + 1 - x, bottom + 1 - y)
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
    fn a_hidden_value_is_read_back_but_takes_no_row_and_no_focus() {
        let state = FormState::new(vec![Field::hidden("Id", "q3"), Field::text("Name", "Ada")]);
        assert_eq!(state.value("Id"), Some(Value::Text("q3".to_string())));
        assert_eq!(focused(&state), ("Name", 0));
        assert!(matches!(
            state.rows(60)[..],
            [Row::Value(Stop { field: 1, .. })]
        ));
        assert!(matches!(
            state.well_rows(60, 10)[..],
            [WellRow::Value(1), WellRow::Blank]
        ));
    }

    #[test]
    fn wrap_asides_puts_an_aside_too_wide_for_its_well_on_rows_under_it() {
        let fields = || {
            vec![
                Field::text("Port", "80").aside("tcp"),
                Field::text("Name", "Ada").aside("What should others call you here?"),
                Field::section("Which desk should the lead sit at today?").faded(),
            ]
        };
        let mut state = FormState::new(fields()).wrap_asides();
        state.focus = Some(Stop { field: 1, slot: 0 });
        let rows = state.well_rows(30, 20);
        assert!(matches!(
            rows[..],
            [
                WellRow::Value(0),
                WellRow::Blank,
                WellRow::Value(1),
                WellRow::Aside(_),
                WellRow::Aside(_),
                WellRow::Blank,
                WellRow::Note(_),
                WellRow::Note(_),
            ]
        ));
        assert_eq!(state.well_top(&rows, 3), 2);
        assert!(matches!(
            FormState::new(fields()).well_rows(30, 20)[..],
            [
                WellRow::Value(0),
                WellRow::Blank,
                WellRow::Value(1),
                WellRow::Blank,
                WellRow::Note(_),
                WellRow::Note(_),
            ]
        ));
    }

    #[test]
    fn wrap_errors_wraps_an_error_under_its_well_and_keeps_all_of_it_shown() {
        let error = "must be an absolute path, as the config check refuses a relative one";
        let field = || {
            let mut state = FormState::new(vec![Field::text("Inbox", "in")]);
            state.set_error("Inbox", Some(error.to_string()));
            state
        };
        let state = field().wrap_errors();
        let rows = state.well_rows(40, 20);
        let errors: Vec<&str> = rows
            .iter()
            .filter_map(|row| match row {
                WellRow::Error(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(errors.len() > 1, "{errors:?}");
        assert!(errors[0].starts_with(ERROR));
        assert!(
            errors[1..]
                .iter()
                .all(|line| line.starts_with(ERROR_INDENT) && !line.starts_with(ERROR))
        );
        let words: Vec<&str> = errors
            .iter()
            .flat_map(|line| line.trim_start_matches(ERROR).split_whitespace())
            .collect();
        assert_eq!(words.join(" "), error);
        let height = errors.len() + 1;
        let top = state.well_top(&rows, height);
        assert_eq!(top, 0, "the value and every error row fit in {height} rows");
        assert!(matches!(
            field().well_rows(40, 20)[..],
            [WellRow::Value(0), WellRow::Error(ref text), WellRow::Blank]
                if *text == format!("{ERROR}{error}")
        ));
    }

    #[test]
    fn adjacent_wells_drop_the_blank_between_text_wells_and_before_a_note() {
        let fields = || {
            vec![
                Field::text("Name", "Ada"),
                Field::text("Role", "lead"),
                Field::section("Desk"),
                Field::text("Floor", "4"),
                Field::check("Join", true),
                Field::text("Port", "80"),
                Field::note("Saved on Ctrl+S"),
            ]
        };
        assert!(matches!(
            FormState::new(fields()).adjacent_wells().well_rows(60, 20)[..],
            [
                WellRow::Value(0),
                WellRow::Value(1),
                WellRow::Blank,
                WellRow::Section(_),
                WellRow::Value(3),
                WellRow::Blank,
                WellRow::Choice(_),
                WellRow::Blank,
                WellRow::Value(5),
                WellRow::Note(_),
            ]
        ));
        assert!(matches!(
            FormState::new(fields()).well_rows(60, 20)[..],
            [
                WellRow::Value(0),
                WellRow::Blank,
                WellRow::Value(1),
                WellRow::Blank,
                WellRow::Section(_),
                WellRow::Value(3),
                WellRow::Blank,
                WellRow::Choice(_),
                WellRow::Blank,
                WellRow::Value(5),
                WellRow::Blank,
                WellRow::Note(_),
            ]
        ));
    }

    #[test]
    fn text_reads_a_text_or_hidden_field_and_is_empty_for_the_rest() {
        let state = FormState::new(vec![
            Field::hidden("Id", "q3"),
            Field::text("Name", "Ada"),
            Field::secret("Token", "s3cret"),
            Field::list("Arguments", &["--db"]),
        ]);
        assert_eq!(state.text("Id"), "q3");
        assert_eq!(state.text("Name"), "Ada");
        assert_eq!(state.text("Token"), "");
        assert_eq!(state.text("Arguments"), "");
        assert_eq!(state.text("Missing"), "");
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
            ("▸", theme.your_turn), // debris-exempt
            ("▏", theme.cursor),    // debris-exempt
            ("┃", theme.option_highlight),
            ("Name", theme.your_turn),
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

    struct Numbered(Vec<String>);

    impl PickRows for Numbered {
        fn count(&self) -> usize {
            self.0.len()
        }

        fn key(&self, row: usize) -> Option<&str> {
            Some(&self.0[row])
        }

        fn depth(&self, _row: usize) -> u16 {
            0
        }

        fn search(&self, row: usize) -> &str {
            &self.0[row]
        }

        fn picked(&self, row: usize) -> (&str, Option<&str>) {
            (&self.0[row], None)
        }

        fn draw(&self, row: usize, _theme: &Theme) -> (Line<'static>, Option<Span<'static>>) {
            (Line::from(self.0[row].clone()), None)
        }
    }

    fn numbered(count: usize) -> Box<dyn PickRows> {
        Box::new(Numbered(
            (0..count).map(|row| format!("peer {row:02}")).collect(),
        ))
    }

    fn draw_dialog(state: FormState, width: u16, height: u16) -> Terminal<TestBackend> {
        draw_box(
            &FormDialog::new("Write", "", state, &[&["Esc cancel"]]),
            width,
            height,
        )
    }

    fn draw_box(dialog: &FormDialog, width: u16, height: u16) -> Terminal<TestBackend> {
        let theme = Theme::fallback(false);
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| {
                let view = FormDialogView {
                    dialog,
                    theme: &theme,
                };
                frame.render_widget(view, frame.area());
            })
            .unwrap();
        terminal
    }

    #[test]
    fn a_short_box_keeps_the_focused_field_in_view() {
        let mut fields: Vec<Field> = (0..8)
            .map(|at| Field::text(&format!("Field {at}"), ""))
            .collect();
        fields.push(Field::lines("Message", "last words"));
        let mut state = FormState::new(fields);
        focus(&mut state, "Message", 0);

        let shown = text(&draw_dialog(state, 60, 12));

        assert!(shown.contains("Message"), "{shown}");
        assert!(shown.contains("last words"), "{shown}");
    }

    #[test]
    fn a_short_box_keeps_the_pick_highlight_in_view() {
        let mut state = FormState::new(vec![Field::pick("To", numbered(30), None)]);
        for _ in 0..20 {
            assert!(state.handle(PopupKey::Down));
        }
        let Kind::Pick(pick) = &state.fields[0].kind else {
            unreachable!("the only field is a pick");
        };
        let highlighted = pick.rows.search(pick.highlighted.unwrap()).to_string();

        let shown = text(&draw_dialog(state, 60, 12));

        assert!(shown.contains("To"), "{shown}");
        assert!(shown.contains(&highlighted), "{highlighted} in {shown}");
    }

    #[test]
    fn a_tiny_terminal_draws_the_dialog_without_panicking() {
        for width in 1..24 {
            for height in 1..10 {
                let mut pick = FormState::new(vec![Field::pick("To", numbered(12), None)]);
                assert!(pick.handle(PopupKey::Down));
                draw_dialog(pick, width, height);
                let lines = FormState::new(vec![
                    Field::text("Subject", "hi"),
                    Field::lines("Message", "one\ntwo\nthree"),
                ]);
                draw_dialog(lines, width, height);
                let choices = FormState::new(vec![
                    Field::select("Pick", &["one", "two"], 1)
                        .radio()
                        .option_asides(&["first", "second"]),
                    Field::check("Join?", true).aside("enabled"),
                ]);
                draw_dialog(choices, width, height);
            }
        }
    }

    const LONG_LINE: &str = "one two three four five six seven eight nine ten";

    fn message_box(fields: Vec<Field>) -> FormDialog {
        FormDialog::new("Write", "", FormState::new(fields), &[&["Esc cancel"]])
    }

    fn rows_of(terminal: &Terminal<TestBackend>) -> Vec<String> {
        text(terminal)
            .lines()
            .map(|row| row.trim_matches('"').to_string())
            .collect()
    }

    #[test]
    fn a_long_line_wraps_in_the_box_with_the_cursor_on_its_last_row() {
        let mut dialog = message_box(vec![Field::lines("Message", "")]);
        type_text(&mut dialog.state, LONG_LINE);

        let rows = rows_of(&draw_box(&dialog, 40, 12));

        let first = rows
            .iter()
            .position(|row| row.contains("one two three four five six"))
            .unwrap_or_else(|| panic!("{rows:#?}"));
        assert!(!rows[first].contains("seven"), "{rows:#?}");
        assert!(
            rows[first + 1].contains(&format!("seven eight nine ten{CURSOR}")),
            "{rows:#?}"
        );
        assert_eq!(
            dialog.state.value("Message"),
            Some(Value::Text(LONG_LINE.to_string()))
        );
    }

    #[test]
    fn up_and_down_move_by_wrapped_row_and_keep_the_column() {
        let mut dialog = message_box(vec![Field::lines("Message", "")]);
        type_text(&mut dialog.state, LONG_LINE);
        draw_box(&dialog, 40, 12);

        assert!(dialog.state.handle(PopupKey::Up));
        type_text(&mut dialog.state, "X");
        assert!(dialog.state.handle(key(KeyCode::Home)));
        assert!(dialog.state.handle(PopupKey::Down));
        type_text(&mut dialog.state, "Y");

        assert_eq!(
            dialog.state.value("Message"),
            Some(Value::Text(
                "one two three four fXive six Yseven eight nine ten".to_string()
            ))
        );
    }

    #[test]
    fn soft_wrap_breaks_after_a_space_and_splits_a_word_too_long_for_a_row() {
        let lines = [
            "aaa bbb ccc".to_string(),
            String::new(),
            "abcdefgh".to_string(),
        ];
        let rows: Vec<(usize, usize, usize)> = soft_wrap(&lines, 5)
            .into_iter()
            .map(|row| (row.line, row.start, row.end))
            .collect();
        assert_eq!(
            rows,
            [
                (0, 0, 4),
                (0, 4, 8),
                (0, 8, 11),
                (1, 0, 0),
                (2, 0, 5),
                (2, 5, 8)
            ]
        );
    }

    #[test]
    fn a_box_is_centred_with_fixed_rows_a_tag_and_a_ruled_live_note() {
        let lines = Field::lines("Message", "").rows(3).label_tag("Markdown");
        let mut dialog = message_box(vec![lines])
            .rule_above_notes()
            .live_note(|state| match state.value("Message") {
                Some(Value::Text(text)) => format!("Says {}", text.replace('\n', " ")),
                _ => String::new(),
            });
        type_text(&mut dialog.state, "one");
        for line in ["two", "three", "four", "five"] {
            assert!(dialog.state.handle(PopupKey::Enter));
            type_text(&mut dialog.state, line);
        }

        let rows = rows_of(&draw_box(&dialog, 80, 24));

        let top = rows
            .iter()
            .position(|row| row.contains("┌ Write")) // debris-exempt: the box's drawn corner
            .unwrap_or_else(|| panic!("{rows:#?}"));
        assert_eq!(top, 7, "{rows:#?}");
        assert_eq!(rows[top].find('┌'), Some(2), "{rows:#?}"); // debris-exempt: the box's drawn corner
        assert_eq!(rows[top].chars().position(|c| c == '┐'), Some(77)); // debris-exempt: the box's drawn corner
        assert!(rows[top + 1].contains("Message"), "{rows:#?}");
        assert!(
            rows[top + 1].trim_end().ends_with("Markdown │"), // debris-exempt: the box's drawn border
            "{rows:#?}"
        );
        assert!(rows[top + 2].contains("three"), "{rows:#?}");
        assert!(
            rows[top + 4].contains(&format!("five{CURSOR}")),
            "{rows:#?}"
        );
        assert!(rows[top + 6].contains(&RULE.repeat(72)), "{rows:#?}");
        assert!(
            rows[top + 7].contains("Says one two three four five"),
            "{rows:#?}"
        );
        assert!(rows[top + 8].contains('└'), "{rows:#?}"); // debris-exempt: the box's drawn corner
    }

    #[test]
    fn a_fixed_text_area_scrolls_inside_a_box_cut_to_a_short_terminal() {
        let mut fields: Vec<Field> = ["To", "About", "When"].map(Field::note).into();
        fields.push(Field::lines("Message", "").rows(4));
        let mut dialog = message_box(fields);
        type_text(&mut dialog.state, "one");
        for line in ["two", "three", "four"] {
            assert!(dialog.state.handle(PopupKey::Enter));
            type_text(&mut dialog.state, line);
        }

        let rows = rows_of(&draw_box(&dialog, 80, 10));

        let top = rows
            .iter()
            .position(|row| row.contains("┌ Write")) // debris-exempt: the box's drawn corner
            .unwrap_or_else(|| panic!("{rows:#?}"));
        let bottom = rows
            .iter()
            .position(|row| row.contains('└')) // debris-exempt: the box's drawn corner
            .unwrap_or_else(|| panic!("{rows:#?}"));
        assert_eq!((top, bottom), (1, 8), "{rows:#?}");
        assert!(
            rows[top..bottom]
                .iter()
                .any(|row| row.contains(&format!("four{CURSOR}"))),
            "{rows:#?}"
        );
    }

    /// A wide box with a warning over its one field, which saves on Enter,
    /// and the command it stands for under a rule at its foot.
    fn warned_box(submit_on_enter: bool) -> FormDialog {
        let field = Field::text("At most", "")
            .placeholder("6 per hour")
            .aside("0 = no limit");
        let mut state = FormState::new(vec![field]).fit_well_labels();
        if submit_on_enter {
            state = state.submit_on_enter();
        }
        let mut dialog = FormDialog::new("Grant", "", state, &[&["Esc cancel"]]).width_share(84);
        dialog.set_warning(vec!["This lets Bea steer.".to_string()]);
        dialog.set_accent_note("Same as ", ".grant bea");
        dialog
    }

    #[test]
    fn a_warned_box_marks_its_warning_and_ends_on_its_accent_note() {
        const SIDE: char = '│'; // debris-exempt: the box's drawn border
        const TOP_LEFT: char = '┌'; // debris-exempt: the box's drawn corner
        const TOP_RIGHT: char = '┐'; // debris-exempt: the box's drawn corner
        const BOTTOM_LEFT: char = '└'; // debris-exempt: the box's drawn corner
        let theme = crate::tui::tests::grid::dark_truecolor_theme();
        let dialog = warned_box(true);
        let mut terminal = Terminal::new(TestBackend::new(120, 36)).unwrap();
        terminal
            .draw(|frame| {
                let view = FormDialogView {
                    dialog: &dialog,
                    theme: &theme,
                };
                frame.render_widget(view, frame.area());
            })
            .unwrap();
        let buf = terminal.backend().buffer();
        let rows = rows_of(&terminal);
        let top = rows
            .iter()
            .position(|row| row.contains(&format!("{TOP_LEFT} Grant")))
            .unwrap_or_else(|| panic!("{rows:#?}"));
        let row = |at: usize| rows[at].chars().collect::<Vec<_>>();
        assert_eq!(row(top)[18], TOP_LEFT, "{rows:#?}");
        assert_eq!(row(top)[101], TOP_RIGHT, "{rows:#?}");
        let warn = theme.thread_running.fg.unwrap();
        assert_eq!(buf[(18, u16::try_from(top).unwrap())].fg, warn);

        let y = |at: usize| u16::try_from(at).unwrap();
        assert!(
            rows[top + 1].contains("! This lets Bea steer."),
            "{rows:#?}"
        );
        assert_eq!(buf[(20, y(top + 1))].fg, warn);
        assert_eq!(buf[(22, y(top + 1))].fg, warn);
        assert!(
            rows[top + 2].trim_matches([' ', SIDE]).is_empty(),
            "{rows:#?}"
        );

        let field = &rows[top + 3];
        assert!(field.contains("At most"), "{rows:#?}");
        assert_eq!(
            row(top + 3)[38..48].iter().collect::<String>(),
            "6 per hour"
        );
        let noted = format!("0 = no limit  {SIDE}");
        assert!(field.trim_end().ends_with(&noted), "{rows:#?}");
        assert_eq!(
            row(top + 3)[87..99].iter().collect::<String>(),
            "0 = no limit"
        );
        assert_eq!(buf[(87, y(top + 3))].fg, theme.faded.fg.unwrap());

        let foot = top + 5;
        assert!(rows[foot].contains(&RULE.repeat(80)), "{rows:#?}");
        assert!(rows[foot + 1].contains("Same as .grant bea"), "{rows:#?}");
        assert_eq!(buf[(20, y(foot + 1))].fg, theme.faded.fg.unwrap());
        assert_eq!(buf[(28, y(foot + 1))].fg, theme.your_turn.fg.unwrap());
        assert!(rows[foot + 2].contains(BOTTOM_LEFT), "{rows:#?}");
    }

    #[test]
    fn an_accent_note_too_long_for_its_row_wraps_under_its_start() {
        const SIDE: char = '│'; // debris-exempt: the box's drawn border
        const BOTTOM_LEFT: char = '└'; // debris-exempt: the box's drawn corner
        let mut dialog = warned_box(true);
        let words = (0..20).map(|n| format!("word{n}")).collect::<Vec<_>>();
        let text = format!(".grant {}", words.join(" "));
        dialog.set_accent_note("Same as ", text.clone());

        let terminal = draw_box(&dialog, 120, 36);
        let rows = rows_of(&terminal);

        let first = rows
            .iter()
            .position(|row| row.contains("Same as .grant"))
            .unwrap_or_else(|| panic!("{rows:#?}"));
        let start = rows[first].chars().position(|c| c == '.').unwrap();
        let more = rows[first + 1].chars().collect::<Vec<_>>();
        assert!(more[start - 1] == ' ' && more[start] != ' ', "{rows:#?}");
        let tail = |at: usize| {
            let cells = rows[at].chars().skip(start).collect::<String>();
            cells.trim_end_matches([' ', SIDE]).to_string()
        };
        let joined = format!("{} {}", tail(first), tail(first + 1));
        assert_eq!(joined, text, "{rows:#?}");
        let y = u16::try_from(first + 1).unwrap();
        let x = u16::try_from(start).unwrap();
        let buf = terminal.backend().buffer();
        assert_eq!(buf[(x, y)].fg, Theme::fallback(false).your_turn.fg.unwrap());
        assert!(rows[first + 2].contains(BOTTOM_LEFT), "{rows:#?}");
    }

    #[test]
    fn a_short_warned_box_drops_the_gap_under_its_warning_not_its_accent_note() {
        const SIDE: char = '│'; // debris-exempt: the box's drawn border
        const BOTTOM_LEFT: char = '└'; // debris-exempt: the box's drawn corner
        let dialog = warned_box(true);
        let shown = |height: u16| {
            let rows = rows_of(&draw_box(&dialog, 120, height));
            let top = rows
                .iter()
                .position(|row| row.contains("! This lets Bea steer."))
                .unwrap_or_else(|| panic!("{rows:#?}"));
            rows[top..]
                .iter()
                .map(|row| row.trim().trim_matches(SIDE).trim().to_string())
                .take_while(|row| !row.starts_with(BOTTOM_LEFT))
                .collect::<Vec<_>>()
        };

        let roomy = shown(10);
        assert!(
            roomy[1].is_empty() && roomy[2].starts_with("At most"),
            "{roomy:#?}"
        );
        let short = shown(9);
        assert!(short[1].starts_with("At most"), "{short:#?}");
        assert_eq!(short.last().unwrap(), "Same as .grant bea", "{short:#?}");
        assert!(short[short.len() - 2].starts_with(RULE), "{short:#?}");
    }

    #[test]
    fn a_pinned_warning_stays_over_a_scrolled_box_and_an_unpinned_one_scrolls_away() {
        const BOTTOM_LEFT: char = '└'; // debris-exempt: the box's drawn corner
        let labels: Vec<String> = (0..12).map(|at| format!("Field {at}")).collect();
        let shown = |pinned: bool| {
            let fields = labels.iter().map(|label| Field::text(label, "")).collect();
            let mut state = FormState::new(fields).focused("Field 11");
            if pinned {
                state = state.pin_warning();
            }
            let mut dialog = FormDialog::new("Grant", "", state, &[&["Esc cancel"]]);
            dialog.set_warning(vec!["This lets Bea steer.".to_string()]);
            rows_of(&draw_box(&dialog, 120, 16))
        };

        let rows = shown(true);
        let box_rows: Vec<&str> = rows
            .iter()
            .map(|row| row.trim().trim_matches('│').trim()) // debris-exempt: the box's drawn border
            .skip_while(|row| !row.starts_with('┌')) // debris-exempt: the box's drawn corner
            .skip(1)
            .take_while(|row| !row.starts_with(BOTTOM_LEFT))
            .collect();
        assert_eq!(box_rows[0], "! This lets Bea steer.", "{rows:#?}");
        assert!(box_rows[1].is_empty(), "{rows:#?}");
        assert!(!box_rows[2].starts_with("Field 0"), "{rows:#?}");
        assert!(
            box_rows.last().unwrap().starts_with("Field 11"),
            "{rows:#?}"
        );

        let rows = shown(false);
        assert!(
            !rows.iter().any(|row| row.contains("This lets Bea steer.")),
            "{rows:#?}"
        );
        assert!(rows.iter().any(|row| row.contains("Field 11")), "{rows:#?}");
    }

    #[test]
    fn the_last_field_scrolls_to_the_note_after_it_only_when_it_shows_its_notes() {
        let shown = |shows_notes: bool| {
            let mut fields: Vec<Field> = (0..12)
                .map(|at| Field::text(&format!("Field {at}"), ""))
                .collect();
            fields.push(Field::note("Ctrl+S saves."));
            let mut state = FormState::new(fields).focused("Field 11");
            if shows_notes {
                state = state.last_field_shows_notes();
            }
            let dialog = FormDialog::new("Grant", "", state, &[&["Esc cancel"]]);
            rows_of(&draw_box(&dialog, 120, 16))
        };

        let rows = shown(true);
        assert!(
            rows.iter().any(|row| row.contains("Ctrl+S saves.")),
            "{rows:#?}"
        );
        let rows = shown(false);
        assert!(
            !rows.iter().any(|row| row.contains("Ctrl+S saves.")),
            "{rows:#?}"
        );
    }

    #[test]
    fn enter_saves_only_a_form_that_saves_on_it() {
        assert_eq!(
            warned_box(true).state.on_key(PopupKey::Enter),
            FormEvent::Submit
        );
        assert_eq!(
            warned_box(false).state.on_key(PopupKey::Enter),
            FormEvent::Taken
        );
    }

    #[test]
    fn a_long_value_stops_short_of_its_aside() {
        let mut dialog = warned_box(true);
        type_text(&mut dialog.state, &"9".repeat(100));

        let rows = rows_of(&draw_box(&dialog, 120, 36));

        let field = rows
            .iter()
            .find(|row| row.contains("At most"))
            .unwrap_or_else(|| panic!("{rows:#?}"));
        let cells = field.chars().collect::<Vec<_>>();
        assert_eq!(cells[87..99].iter().collect::<String>(), "0 = no limit");
        assert_eq!(cells[86], ' ', "{rows:#?}");
        let typed = cells[38..86].iter().collect::<String>();
        assert_eq!(typed, format!("{}{CURSOR}", "9".repeat(47)), "{rows:#?}");
    }

    #[test]
    fn an_aside_too_wide_for_its_well_is_left_out() {
        let field = Field::text("At most", "5").aside("0 = no limit");
        let state = FormState::new(vec![field]).fit_well_labels();
        let dialog = FormDialog::new("Grant", "", state, &[&["Esc cancel"]]).width_share(84);

        let rows = rows_of(&draw_box(&dialog, 32, 20));

        assert!(rows.iter().any(|row| row.contains("At most")), "{rows:#?}");
        assert!(!rows.iter().any(|row| row.contains("limit")), "{rows:#?}");
    }

    #[test]
    fn a_box_draws_with_labels_fitted_at_either_extreme_of_label_length() {
        for label in [String::new(), "label ".repeat(40)] {
            let mut state = FormState::new(vec![Field::text(&label, "5")]).fit_well_labels();
            state.set_error(&label, Some("Too many".to_string()));
            let dialog = FormDialog::new("Grant", "", state, &[&["Esc cancel"]]);

            let rows = rows_of(&draw_box(&dialog, 80, 20));

            assert!(rows.iter().any(|row| row.contains(" Grant ")), "{rows:#?}");
        }
    }

    /// The column a row's `needle` starts at.
    fn column_of(rows: &[String], needle: &str) -> usize {
        rows.iter()
            .find_map(|row| row.find(needle).map(|at| row[..at].chars().count()))
            .unwrap_or_else(|| panic!("no {needle} in {rows:#?}"))
    }

    #[test]
    fn fitted_labels_line_the_wells_up_past_the_longest_with_a_gap_that_grows_with_the_box() {
        let form = || {
            let state = FormState::new(vec![
                Field::text("Name", "ann"),
                Field::text("Longest label", "bea"),
            ])
            .fit_well_labels();
            FormDialog::new("Grant", "", state, &[&["Esc cancel"]]).width_share(84)
        };
        let wells = |width: u16, height: u16| {
            let rows = rows_of(&draw_box(&form(), width, height));
            let label = column_of(&rows, "Longest label");
            let ann = column_of(&rows, "ann");
            assert_eq!(column_of(&rows, "bea"), ann, "{rows:#?}");
            ann - label
        };
        let reference = wells(120, 36);
        assert_eq!(reference, 13 + (80 - 13) / 8 + 1);
        assert!(wells(80, 24) > 13 + usize::from(WELL_LABEL_GAP));
        assert!(wells(80, 24) < reference);
        assert!(wells(160, 48) > reference);
    }

    #[test]
    fn tight_labels_keep_the_wells_the_fewest_gap_past_the_longest_at_every_width() {
        for (width, height) in [(80, 24), (120, 36), (160, 48)] {
            let state = FormState::new(vec![
                Field::text("Name", "ann"),
                Field::text("Longest label", "bea"),
            ])
            .tight_well_labels();
            let dialog = FormDialog::new("Grant", "", state, &[&["Esc cancel"]]).width_share(84);
            let rows = rows_of(&draw_box(&dialog, width, height));
            assert_eq!(
                column_of(&rows, "bea") - column_of(&rows, "Longest label"),
                13 + usize::from(WELL_LABEL_GAP) + 1,
                "{rows:#?}"
            );
        }
    }

    #[test]
    fn a_box_sized_by_share_keeps_its_share_of_the_screen_within_the_room() {
        let box_width = |dialog: &FormDialog, width: u16, height: u16| {
            boxed(draw_box(dialog, width, height).backend().buffer(), "Grant").width
        };
        let shared = warned_box(true);
        assert_eq!(box_width(&shared, 120, 36), 84);
        assert_eq!(box_width(&shared, 160, 48), 112);
        assert_eq!(box_width(&shared, 80, 24), 76);
        let plain = FormDialog::new(
            "Grant",
            "",
            FormState::new(vec![Field::text("At most", "")]),
            &[&["Esc cancel"]],
        );
        assert_eq!(box_width(&plain, 160, 48), FORM_WIDTH);
    }

    #[test]
    fn a_box_asked_above_centre_sits_one_row_higher() {
        let theme = crate::tui::tests::grid::dark_truecolor_theme();
        let top_of = |dialog: &FormDialog| {
            let mut terminal = Terminal::new(TestBackend::new(120, 36)).unwrap();
            terminal
                .draw(|frame| {
                    let view = FormDialogView {
                        dialog,
                        theme: &theme,
                    };
                    frame.render_widget(view, frame.area());
                })
                .unwrap();
            let rows = rows_of(&terminal);
            rows.iter()
                .position(|row| row.contains(" Grant "))
                .unwrap_or_else(|| panic!("{rows:#?}"))
        };
        let centred = top_of(&warned_box(true));
        assert_eq!(top_of(&warned_box(true).above_centre()), centred - 1);
    }

    #[test]
    fn a_box_asked_above_centre_with_no_row_to_spare_stays_in_the_room() {
        let dialog = warned_box(true).above_centre();
        let terminal = draw_box(&dialog, 120, 10);
        let area = boxed(terminal.backend().buffer(), "Grant");
        assert_eq!((area.y, area.height), (1, 8));
    }

    #[test]
    fn an_indented_note_in_a_box_starts_further_in_and_wraps_narrower() {
        let theme = crate::tui::tests::grid::dark_truecolor_theme();
        let text = (1..=20)
            .map(|n| format!("w{n:02}"))
            .collect::<Vec<_>>()
            .join(" ");
        let drawn = |indent: u16| {
            let state = FormState::new(vec![
                Field::text("At most", ""),
                Field::note(&text).indent(indent),
            ]);
            let dialog = FormDialog::new("Grant", "", state, &[&["Esc cancel"]]).width_share(84);
            let mut terminal = Terminal::new(TestBackend::new(120, 36)).unwrap();
            terminal
                .draw(|frame| {
                    let view = FormDialogView {
                        dialog: &dialog,
                        theme: &theme,
                    };
                    frame.render_widget(view, frame.area());
                })
                .unwrap();
            rows_of(&terminal)
        };
        let column = |rows: &[String], needle: &str| {
            rows.iter()
                .find_map(|row| row.find(needle).map(|at| row[..at].chars().count()))
                .unwrap_or_else(|| panic!("no {needle} in {rows:#?}"))
        };

        let flush = drawn(0);
        assert!(flush.iter().any(|row| row.contains(&text)), "{flush:#?}");
        let indented = drawn(2);
        let start = column(&indented, "w01");
        assert_eq!(start, column(&flush, "w01") + 2);
        let last = indented
            .iter()
            .find(|row| row.contains("w20"))
            .unwrap_or_else(|| panic!("{indented:#?}"));
        assert!(!last.contains("w01"), "{indented:#?}");
        assert_eq!(column(std::slice::from_ref(last), "w"), start);
    }

    const JOIN: &str = "Join the mesh whenever Coyote starts?";
    const DEFAULT_RNSD: &str = "The default one";
    const NAMED_RNSD: &str = "One with its own name";
    const TCP_RNSD: &str = "One listening on a local TCP port";

    fn choice_fields() -> Vec<Field> {
        vec![
            Field::section("Which rnsd should Coyote use?"),
            Field::select("rnsd", &[DEFAULT_RNSD, NAMED_RNSD, TCP_RNSD], 0)
                .radio()
                .option_asides(&["rnsd.instance: default", "rnsd.instance", "rnsd.port"]),
            Field::check(JOIN, true).aside("enabled"),
            Field::text("Name", "ann"),
        ]
    }

    fn choice_box() -> FormDialog {
        let state = FormState::new(choice_fields());
        FormDialog::new("Mesh settings", "", state, &[&["Esc cancel"]]).width_share(112)
    }

    /// The cells of the first row holding `needle`, from the box's left
    /// border on.
    fn boxed_row(rows: &[String], needle: &str) -> Vec<char> {
        const SIDE: char = '│'; // debris-exempt: the box's drawn border
        let row = rows
            .iter()
            .find(|row| row.contains(needle))
            .unwrap_or_else(|| panic!("no {needle} in {rows:#?}"));
        row.chars().skip_while(|&c| c != SIDE).collect()
    }

    #[test]
    fn a_radio_and_a_checkbox_draw_a_row_per_option_with_their_asides() {
        let dialog = choice_box();
        let terminal = draw_box(&dialog, 120, 36);
        insta::assert_snapshot!("radio_and_check_120x36", text(&terminal));
        let rows = rows_of(&terminal);
        let chosen = boxed_row(&rows, DEFAULT_RNSD);
        assert_eq!(chosen[1..6].iter().collect::<String>(), "▸ ●  ");
        let chosen = chosen.iter().collect::<String>();
        assert!(chosen.contains(&format!("●  {DEFAULT_RNSD} ")), "{rows:#?}");
        assert!(
            chosen.trim_end().ends_with("rnsd.instance: default │"), // debris-exempt: the box's drawn border
            "{rows:#?}"
        );
        let other = boxed_row(&rows, NAMED_RNSD);
        assert_eq!(other[1..6].iter().collect::<String>(), "  ○  ");
        let check = boxed_row(&rows, JOIN).iter().collect::<String>();
        assert!(check.starts_with(&format!("│  [x] {JOIN} ")), "{rows:#?}"); // debris-exempt: the box's drawn border
        assert!(check.trim_end().ends_with("enabled │"), "{rows:#?}"); // debris-exempt: the box's drawn border

        let terminal = draw_box(&dialog, 80, 24);
        insta::assert_snapshot!("radio_and_check_80x24", text(&terminal));
        let rows = rows_of(&terminal);
        for (option, aside) in [
            (DEFAULT_RNSD, "rnsd.instance: default"),
            (TCP_RNSD, "rnsd.port"),
        ] {
            let row = boxed_row(&rows, option).iter().collect::<String>();
            assert!(row.contains(aside), "{rows:#?}");
        }
    }

    #[test]
    fn space_and_left_and_right_change_the_radio_choice() {
        let mut state = FormState::new(choice_fields());
        assert_eq!(focused(&state), ("rnsd", 0));

        assert!(state.handle(PopupKey::Space));
        assert_eq!(state.text("rnsd"), NAMED_RNSD);
        assert!(state.handle(PopupKey::Right));
        assert_eq!(state.text("rnsd"), TCP_RNSD);
        assert!(state.handle(PopupKey::Space));
        assert_eq!(state.text("rnsd"), DEFAULT_RNSD);
        assert!(state.handle(PopupKey::Left));
        assert_eq!(state.value("rnsd"), Some(Value::Text(TCP_RNSD.to_string())));
        assert_eq!(focused(&state), ("rnsd", 0));
        assert!(state.handle(key(KeyCode::Char(' '))));
        assert_eq!(state.text("rnsd"), DEFAULT_RNSD);

        let mut select = FormState::new(vec![Field::select("Transport", &["stdio", "http"], 0)]);
        assert!(!select.handle(PopupKey::Space));
        assert_eq!(select.text("Transport"), "stdio");
    }

    #[test]
    fn space_and_left_and_right_toggle_a_checkbox_read_back_as_yes_or_no() {
        let mut state = FormState::new(choice_fields()).focused(JOIN);
        assert_eq!(state.checked(JOIN), Some(true));
        assert_eq!(state.text(JOIN), "yes");

        assert!(state.handle(PopupKey::Space));
        assert_eq!(state.checked(JOIN), Some(false));
        assert_eq!(state.value(JOIN), Some(Value::Text("no".to_string())));
        assert!(state.handle(PopupKey::Right));
        assert_eq!(state.checked(JOIN), Some(true));
        assert!(state.handle(PopupKey::Left));
        assert_eq!(state.checked(JOIN), Some(false));
        assert_eq!(state.checked("rnsd"), None);

        let rows = rows_of(&draw_dialog(state, 120, 36));
        let check = boxed_row(&rows, JOIN).iter().collect::<String>();
        assert!(check.starts_with(&format!("│▸ [ ] {JOIN}")), "{rows:#?}"); // debris-exempt: the box's drawn border
    }

    #[test]
    fn a_square_checkbox_draws_its_text_in_the_radio_column() {
        const LEAVE: &str = "Leave the mesh when Coyote quits?";
        let mut fields = choice_fields();
        fields.truncate(2);
        fields.push(Field::check(JOIN, true).square());
        fields.push(Field::check(LEAVE, false).square());
        let state = FormState::new(fields).compact().focused(JOIN);
        let dialog =
            FormDialog::new("Mesh settings", "", state, &[&["Esc cancel"]]).width_share(112);

        let terminal = draw_box(&dialog, 120, 36);
        insta::assert_snapshot!("square_check_120x36", text(&terminal));
        let rows = rows_of(&terminal);
        let radio = boxed_row(&rows, NAMED_RNSD);
        let checked = boxed_row(&rows, JOIN);
        let unchecked = boxed_row(&rows, LEAVE);
        assert_eq!(checked[1..6].iter().collect::<String>(), "▸ ■  "); // debris-exempt: the drawn mark
        assert_eq!(unchecked[1..6].iter().collect::<String>(), "  □  "); // debris-exempt: the drawn mark
        let column = |row: &[char], text: &str| {
            let row: String = row.iter().collect();
            row.find(text).map(|at| row[..at].chars().count())
        };
        assert_eq!(column(&radio, NAMED_RNSD), column(&checked, JOIN));
        let join = rows.iter().position(|row| row.contains(JOIN));
        let leave = rows.iter().position(|row| row.contains(LEAVE));
        assert_eq!(join.map(|at| at + 1), leave, "{rows:#?}");

        let terminal = draw_box(&dialog, 80, 24);
        insta::assert_snapshot!("square_check_80x24", text(&terminal));
        let rows = rows_of(&terminal);
        let unchecked = boxed_row(&rows, LEAVE);
        assert_eq!(unchecked[1..6].iter().collect::<String>(), "  □  "); // debris-exempt: the drawn mark
    }

    #[test]
    fn a_square_checkbox_toggles_and_reads_back_as_any_checkbox() {
        let mut state = FormState::new(vec![Field::check(JOIN, false).square()]);
        assert!(state.handle(PopupKey::Space));
        assert_eq!(state.checked(JOIN), Some(true));
        assert_eq!(state.text(JOIN), "yes");

        let rows = rows_of(&draw_dialog(state, 120, 36));
        let check = boxed_row(&rows, JOIN).iter().collect::<String>();
        assert!(check.starts_with(&format!("│▸ ■  {JOIN}")), "{rows:#?}"); // debris-exempt: the box's drawn border and mark
    }

    #[test]
    fn checkboxes_sharing_a_label_read_back_by_position() {
        let mut state = FormState::new(vec![
            Field::note("Peers"),
            Field::check(JOIN, false),
            Field::check(JOIN, false),
        ]);
        assert!(state.handle(PopupKey::Down));
        assert!(state.handle(PopupKey::Space));
        assert_eq!(state.checks(), vec![false, true]);
        assert_eq!(state.checked(JOIN), Some(false));
    }

    #[test]
    fn tab_moves_past_a_radio_and_a_checkbox_like_any_input() {
        let mut state = FormState::new(choice_fields());
        assert_eq!(focused(&state), ("rnsd", 0));
        assert!(state.handle(PopupKey::Tab));
        assert_eq!(focused(&state), (JOIN, 0));
        assert!(state.handle(PopupKey::Down));
        assert_eq!(focused(&state), ("Name", 0));
        assert!(state.handle(PopupKey::Tab));
        assert_eq!(focused(&state), ("rnsd", 0));
        assert!(state.handle(PopupKey::BackTab));
        assert_eq!(focused(&state), ("Name", 0));
        assert_eq!(state.text("rnsd"), DEFAULT_RNSD);
        assert_eq!(state.checked(JOIN), Some(true));
    }

    #[test]
    fn a_radio_with_no_options_draws_one_empty_row_to_hold_its_focus() {
        let state = FormState::new(vec![
            Field::select("Network", &[], 0).radio(),
            Field::check(JOIN, true),
        ]);
        assert_eq!(focused(&state), ("Network", 0));
        assert_eq!(state.text("Network"), "");
        let dialog = FormDialog::new("Mesh settings", "", state, &[&["Esc cancel"]]);

        let terminal = draw_box(&dialog, 80, 24);

        insta::assert_snapshot!("radio_without_options_80x24", text(&terminal));
        let rows = rows_of(&terminal);
        let empty = boxed_row(&rows, "▸");
        assert_eq!(empty[1..6].iter().collect::<String>(), "▸ ●  ");
        assert!(
            empty[6..].iter().all(|&c| c == ' ' || c == '│'), // debris-exempt: the box's drawn border
            "{rows:#?}"
        );
        let check = boxed_row(&rows, JOIN).iter().collect::<String>();
        assert!(check.starts_with(&format!("│  [x] {JOIN}")), "{rows:#?}"); // debris-exempt: the box's drawn border
    }

    #[test]
    fn long_option_text_wraps_under_its_start_and_its_aside_drops_below() {
        let long = "One listening on a local TCP port that another program opened first";
        let label = "Join the mesh whenever Coyote starts, and again after it wakes";
        let state = FormState::new(vec![
            Field::select("rnsd", &[DEFAULT_RNSD, long], 1)
                .radio()
                .option_asides(&["", "rnsd.port: 37428"]),
            Field::check(label, false),
        ]);
        let dialog = FormDialog::new("Mesh settings", "", state, &[&["Esc cancel"]]);

        let rows = rows_of(&draw_box(&dialog, 40, 24));

        let wrapped_text = |first: &str, end: &str| {
            let start = column_of(&rows, first);
            let at = rows.iter().position(|row| row.contains(first)).unwrap();
            let lines: Vec<String> = rows[at..]
                .iter()
                .map(|row| {
                    let cells = row.chars().collect::<Vec<_>>();
                    assert_eq!(cells[start - 1], ' ', "{rows:#?}");
                    let text = cells[start..].iter().collect::<String>();
                    text.trim_end_matches([' ', '│']).to_string() // debris-exempt: the box's drawn border
                })
                .take_while(|text| !text.is_empty() && !text.starts_with(' '))
                .collect();
            assert!(lines.len() > 1, "{rows:#?}");
            assert!(lines.last().unwrap().ends_with(end), "{rows:#?}");
            lines
        };
        let option = wrapped_text("One listening", "first");
        assert_eq!(option.join(" "), long);
        assert_eq!(
            boxed_row(&rows, "One listening")[1..6]
                .iter()
                .collect::<String>(),
            "▸ ●  "
        );
        let aside = boxed_row(&rows, "rnsd.port").iter().collect::<String>();
        assert!(
            aside.trim_end().ends_with("rnsd.port: 37428 │"),
            "{rows:#?}"
        ); // debris-exempt: the box's drawn border
        assert!(!aside.contains("first"), "{rows:#?}");

        let check = wrapped_text("Join the mesh", "wakes");
        assert_eq!(check.join(" "), label);
        assert_eq!(
            boxed_row(&rows, "Join the mesh")[1..6]
                .iter()
                .collect::<String>(),
            "  [ ]"
        );
    }

    /// The column where `text` starts on the row of `rows` that holds it,
    /// and that row.
    fn found(rows: &[String], text: &str) -> (u16, u16) {
        let at = rows
            .iter()
            .position(|row| row.contains(text))
            .unwrap_or_else(|| panic!("no {text:?} in {rows:#?}"));
        let byte = rows[at].find(text).unwrap();
        let x = rows[at][..byte].chars().count();
        (u16::try_from(x).unwrap(), u16::try_from(at).unwrap())
    }

    #[test]
    fn inked_and_warning_notes_and_a_rule_draw_in_order_among_the_fields() {
        let theme = crate::tui::tests::grid::dark_truecolor_theme();
        let state = FormState::new(vec![
            Field::inked_note(&[
                (Ink::Text, "Send them "),
                (Ink::Bold, "this code"),
                (Ink::Text, " or run "),
                (Ink::Accent, ".mesh on"),
            ]),
            Field::warning_note("Share it only with them."),
            Field::note("Faded words.").indent(2),
            Field::rule(),
            Field::text("Reply", ""),
        ]);
        let dialog = FormDialog::new("Ready", "", state, &[&["Esc done"]]).frame_ink(Ink::Ok);
        let mut terminal = Terminal::new(TestBackend::new(120, 36)).unwrap();
        terminal
            .draw(|frame| {
                let view = FormDialogView {
                    dialog: &dialog,
                    theme: &theme,
                };
                frame.render_widget(view, frame.area());
            })
            .unwrap();
        let buf = terminal.backend().buffer();
        let rows = rows_of(&terminal);
        let fg = |(x, y): (u16, u16)| buf[(x, y)].fg;

        let (left, top) = found(&rows, "Ready");
        assert_eq!(fg((left - 2, top)), theme.thread_completed.fg.unwrap());
        let send = found(&rows, "Send them this code or run .mesh on");
        assert_eq!(send.1, top + 1);
        assert_ne!(fg(send), theme.faded.fg.unwrap());
        let bold = found(&rows, "this code");
        assert!(buf[bold].modifier.contains(Modifier::BOLD));
        assert_eq!(fg(found(&rows, ".mesh on")), theme.your_turn.fg.unwrap());
        let warning = found(&rows, "! Share it only with them.");
        assert_eq!(warning, (send.0, top + 2));
        assert_eq!(fg(warning), theme.thread_running.fg.unwrap());
        assert_eq!(found(&rows, "Faded words."), (send.0 + 2, top + 3));
        assert_eq!(found(&rows, RULE).1, top + 4);
        assert_eq!(found(&rows, "Reply").1, top + 5);
    }

    #[test]
    fn an_inked_note_keeps_each_runs_ink_across_the_rows_it_wraps_to() {
        let runs = [
            (Ink::Text, "one two ".to_string()),
            (Ink::Error, "three four".to_string()),
        ];
        assert_eq!(
            wrap_runs(&runs, 13),
            vec![
                vec![
                    (Ink::Text, "one two ".to_string()),
                    (Ink::Error, "three".to_string())
                ],
                vec![(Ink::Error, "four".to_string())],
            ]
        );
    }

    #[test]
    fn a_compact_form_with_a_set_label_gap_stacks_its_inputs_and_notes() {
        let state = FormState::new(vec![
            Field::text("Label", "Sam"),
            Field::text("Expires after", "24h"),
        ])
        .well_label_gap(2)
        .compact();
        let dialog = FormDialog::new("Invite", "", state, &[&["Esc cancel"]]).live_notes(|state| {
            vec![
                Field::inked_note(&[(Ink::Ok, &format!("Label is {}", state.text("Label")))]),
                Field::note("After."),
            ]
        });
        let terminal = draw_box(&dialog, 120, 36);
        let buf = terminal.backend().buffer();
        let rows = rows_of(&terminal);
        let (label, top) = found(&rows, "Label ");
        let expires = found(&rows, "Expires after");
        assert_eq!(expires, (label, top + 1));
        let value = "Expires after".len() + 2;
        assert_eq!(
            found(&rows, "24h").0,
            label + u16::try_from(value).unwrap() + 1
        );
        let note = found(&rows, "Label is Sam");
        assert_eq!(note, (label, top + 2));
        let ok = Theme::fallback(false).thread_completed.fg.unwrap();
        assert_eq!(buf[note].fg, ok);
        assert_eq!(found(&rows, "After."), (label, top + 3));
    }

    #[test]
    fn a_box_gives_up_its_gaps_first_first_only_while_its_rows_do_not_fit() {
        let state = FormState::new(vec![
            Field::note("Head"),
            Field::gap(),
            Field::note("Code"),
            Field::gap(),
            Field::text("Reply", ""),
        ])
        .compact();
        let dialog = FormDialog::new("Ready", "", state, &[&["Esc done"]]);
        let gaps = |height: usize| -> Vec<bool> {
            dialog
                .with_notes(dialog.state.well_rows(40, height), 40, height)
                .iter()
                .map(|row| matches!(row, WellRow::Gap))
                .collect()
        };
        assert_eq!(gaps(5), [false, true, false, true, false]);
        assert_eq!(gaps(4), [false, false, true, false]);
        assert_eq!(gaps(2), [false, false, false]);
    }

    #[test]
    fn an_unfocused_form_opens_at_its_top_until_an_input_takes_the_focus() {
        let mut fields: Vec<Field> = (0..8)
            .map(|at| Field::note(&format!("Line {at}")))
            .collect();
        fields.push(Field::text("Reply", ""));
        let state = FormState::new(fields).compact().unfocused();
        assert!(!state.has_focus());
        let mut dialog = FormDialog::new("Ready", "", state, &[&["Esc done"]]);
        let rows = rows_of(&draw_box(&dialog, 60, 8));
        assert!(rows.iter().any(|row| row.contains("Line 0")), "{rows:#?}");
        assert!(!rows.iter().any(|row| row.contains("Reply")), "{rows:#?}");

        dialog.state.focus_input("Reply");
        assert_eq!(focused(&dialog.state), ("Reply", 0));
        let rows = rows_of(&draw_box(&dialog, 60, 8));
        assert!(!rows.iter().any(|row| row.contains("Line 0")), "{rows:#?}");
        assert!(rows.iter().any(|row| row.contains("Reply")), "{rows:#?}");
    }
}
