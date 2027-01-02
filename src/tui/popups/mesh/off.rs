//! What the area shows in place of its tabs while the mesh is off, and the
//! dialogs its keys open over it.

use super::dialogs::health::{Slot, local_job, local_section, settled};
use super::dialogs::network::open_find;
use super::dialogs::settings::open_settings;
use super::dialogs::{Body, FlowBody, FlowStep, Modal, OpenModal};
use super::view::{LocalFacts, diagnose};
use super::{State, glyphs};
use crate::repl::mesh::{COMMANDS, OFF_LINE_LEAD, OFF_LINE_OFF, OFF_LINE_SCOPE, OFF_LINE_TAIL};
use crate::tui::help::MARGIN;
use crate::tui::popups::kit::actions::command_line;
use crate::tui::popups::kit::detail::{Banner, BannerKind, DetailPane, DetailView};
use crate::tui::popups::kit::frame::{HintLadder, hint_line, share_width};
use crate::tui::popups::{PopupCx, PopupKey, PopupOutcome, RunResult};
use crate::tui::theme::Theme;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Widget};
use std::cell::RefCell;
use std::sync::Arc;
use std::time::SystemTime;

/// The line `j` leaves the screen to run.
pub(super) const JOIN: &str = ".mesh on";
const SETTINGS: &str = "change the mesh settings (the Me ▸ Settings form; it writes config.yaml)"; // debris-exempt: the glyph is drawn
const LOCAL_HINTS: HintLadder = &[&["r run again", "Esc close"]];
/// The columns the report takes on a 120-column screen, kept as its share
/// of any other.
const LOCAL_SHARE: u16 = 96;
/// The border and a blank inside it, on each side.
const CHROME: u16 = 4;

/// Draws the mesh-off page in `inner`, the frame's whole inner rows below
/// the tab strip: a heading over a rule, what being off means, the ways on
/// and where first-time setup lives. With `enabled_in_config` the first
/// line is the health check's instead, since config.yaml starts the mesh.
/// When the rows run short the blank rows between the parts go first, then
/// the trailing parenthetical of the bullet wrapped to the most rows, one
/// at a time, so the setup line stays; past that the bottom is cut.
pub(super) fn render(inner: Rect, buf: &mut Buffer, enabled_in_config: bool, theme: &Theme) {
    let x = inner.x + 2;
    let room = inner.right().saturating_sub(x);
    let bold = Style::new().add_modifier(Modifier::BOLD);
    let code = theme.your_turn.remove_modifier(Modifier::BOLD);
    let spans = |text: &str, style| code_spans(text, style, code);
    let bullet = format!("{} ", glyphs::BULLET);
    let first = hanging(
        Vec::new(),
        &spans(&lead(enabled_in_config), Style::new()),
        room,
    );
    let bullet_lines = |key: &'static str, text: &str| {
        let lead = vec![
            Span::styled(bullet.clone(), theme.your_turn),
            Span::styled(key, bold),
            Span::raw(" "),
        ];
        hanging(lead, &spans(text, Style::new()), room)
    };
    let mut ways: Vec<Way> = ways_on()
        .into_iter()
        .map(|(key, text)| Way {
            key,
            lines: bullet_lines(key, &text),
            shorter: without_aside(&text).map(str::to_string),
        })
        .collect();
    let setup = format!(
        "First time? `{}` walks you through it.",
        command_words("", "setup")
    );
    let under_keys = vec![Span::raw(" ".repeat(Span::raw(bullet.as_str()).width()))];
    let last = hanging(under_keys, &spans(&setup, theme.faded), room);
    let heading = Line::styled(format!("{OFF_LINE_LEAD}{OFF_LINE_OFF}"), bold);
    buf.set_line(x, inner.y, &heading, room);
    if inner.height > 1 {
        let rule = "─".repeat(usize::from(inner.width)); // debris-exempt: the rule is drawn
        buf.set_string(inner.x, inner.y + 1, rule, theme.separator);
    }
    let top = inner.y.saturating_add(2).min(inner.bottom());
    let rows = usize::from(inner.bottom() - top);
    let filled = |ways: &[Way]| {
        first.len() + ways.iter().map(|way| way.lines.len()).sum::<usize>() + last.len()
    };
    while filled(&ways) > rows {
        // `max_by_key` keeps the last of equals, so walking backwards picks
        // the first bullet on a tie.
        let Some(longest) = ways
            .iter_mut()
            .rev()
            .filter(|way| way.shorter.is_some())
            .max_by_key(|way| way.lines.len())
        else {
            break;
        };
        if let Some(body) = longest.shorter.take() {
            longest.lines = bullet_lines(longest.key, &body);
        }
    }
    let blank = filled(&ways) + 2 <= rows;
    let mut lines = first;
    lines.extend(blank.then(Line::default));
    lines.extend(ways.into_iter().flat_map(|way| way.lines));
    lines.extend(blank.then(Line::default));
    lines.extend(last);
    for (y, line) in (top..inner.bottom()).zip(&lines) {
        buf.set_line(x, y, line, room);
    }
}

/// One key's bullet as drawn, and its text without the trailing
/// parenthetical while that can still go.
struct Way {
    key: &'static str,
    lines: Vec<Line<'static>>,
    shorter: Option<String>,
}

/// `text` without a closing ` (...)`, when it ends in one.
fn without_aside(text: &str) -> Option<&str> {
    text.strip_suffix(')')
        .and_then(|open| open.rfind(" ("))
        .map(|at| &text[..at])
}

/// What `.mesh off` says of this session, or, while config.yaml starts the
/// mesh, the health check's finding and its next step.
fn lead(enabled_in_config: bool) -> String {
    let off = || format!("{OFF_LINE_LEAD}{OFF_LINE_OFF}{OFF_LINE_SCOPE}{OFF_LINE_TAIL}");
    if !enabled_in_config {
        return off();
    }
    let facts = LocalFacts {
        enabled_in_config: true,
        node: None,
    };
    diagnose(&facts)
        .checks
        .into_iter()
        .next()
        .map_or_else(off, |check| {
            let detail = capitalized(&check.detail);
            match check.next_step {
                Some(step) => format!("{detail}; {step}."),
                None => format!("{detail}."),
            }
        })
}

fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

/// Each key of the page and what it does, the commands it stands for in
/// backticks.
fn ways_on() -> [(&'static str, String); 4] {
    [
        (
            "j",
            format!("join for this session only (same as `{JOIN}`; config.yaml is not changed)"),
        ),
        ("S", SETTINGS.to_string()),
        (
            "p",
            format!(
                "find public nodes, to reach sessions beyond this network (same as `{}`)",
                command_words("network", "find")
            ),
        ),
        (
            "h",
            format!("health check (same as `{}`)", command_words("", "doctor")),
        ),
    ]
}

/// The words that name `.mesh <group> <verb>`, as its usage line in the
/// command table spells them before its arguments.
fn command_words(group: &str, verb: &str) -> String {
    let usage = COMMANDS
        .iter()
        .find(|spec| spec.group == group && spec.verb == verb)
        .map_or("", |spec| spec.usage);
    usage
        .split_whitespace()
        .take_while(|word| !word.starts_with(['[', '<']))
        .collect::<Vec<_>>()
        .join(" ")
}

/// `text` in `style`, each command it puts between backticks spelled in the
/// live prefix and drawn in `code`, the backticks dropped.
fn code_spans(text: &str, style: Style, code: Style) -> Vec<Span<'static>> {
    text.split('`')
        .enumerate()
        .filter(|(_, piece)| !piece.is_empty())
        .map(|(at, piece)| match at % 2 {
            1 => Span::styled(command_line(piece), code),
            _ => Span::styled(piece.to_string(), style),
        })
        .collect()
}

/// `text` wrapped to `room` columns after `lead`, its later rows indented
/// past the lead.
fn hanging(lead: Vec<Span<'static>>, text: &[Span<'static>], room: u16) -> Vec<Line<'static>> {
    let indent: usize = lead.iter().map(Span::width).sum();
    let rows = wrap_words(text, usize::from(room).saturating_sub(indent).max(1));
    let mut lead = Some(lead);
    rows.into_iter()
        .map(|row| {
            let head = lead
                .take()
                .unwrap_or_else(|| vec![Span::raw(" ".repeat(indent))]);
            Line::from([head, row].concat())
        })
        .collect()
}

/// `text` broken between words into rows of at most `width` columns, each
/// word keeping the styles of the spans it came from. A word wider than
/// `width` takes a row of its own.
fn wrap_words(text: &[Span<'static>], width: usize) -> Vec<Vec<Span<'static>>> {
    let mut words: Vec<Vec<Span<'static>>> = vec![Vec::new()];
    for span in text {
        for (at, piece) in span.content.split(' ').enumerate() {
            if at > 0 {
                words.push(Vec::new());
            }
            if !piece.is_empty()
                && let Some(word) = words.last_mut()
            {
                word.push(Span::styled(piece.to_string(), span.style));
            }
        }
    }
    let mut rows = Vec::new();
    let mut row: Vec<Span<'static>> = Vec::new();
    let mut used = 0;
    for word in words.into_iter().filter(|word| !word.is_empty()) {
        let word_width: usize = word.iter().map(Span::width).sum();
        if used > 0 && used + 1 + word_width > width {
            rows.push(std::mem::take(&mut row));
            used = 0;
        }
        if used > 0 {
            row.push(Span::raw(" "));
            used += 1;
        }
        used += word_width;
        row.extend(word);
    }
    if !row.is_empty() {
        rows.push(row);
    }
    rows
}

impl State {
    /// Opens this session's health check over the page and hands back the
    /// job that runs it.
    pub(super) fn open_local_check(&mut self, cx: &PopupCx) -> PopupOutcome {
        let check = LocalCheck::default();
        let start = PopupOutcome::Run(local_job(Arc::clone(&check.slot)));
        let open = OpenModal {
            kind: Modal::Health,
            body: Body::Flow(Box::new(check)),
            on_yes: None,
            row: None,
        };
        self.show_modal(open, cx);
        start
    }

    /// Opens the settings form over the page, or shows on the status line
    /// why config.yaml cannot be edited, as `.mesh setup` refuses.
    pub(super) fn open_settings_form(&mut self, cx: &PopupCx) {
        match open_settings() {
            Ok(open) => self.show_modal(open, cx),
            Err(reason) => self.show_status(Some(Banner {
                kind: BannerKind::Error,
                paragraphs: vec![reason],
            })),
        }
    }

    /// Opens the public-node finder over the page and hands back the job
    /// that looks the entries up.
    pub(super) fn open_public_find(&mut self, cx: &PopupCx) -> PopupOutcome {
        let (open, lookup) = open_find();
        self.show_modal(open, cx);
        lookup
    }
}

/// This session's health check in a box over the page.
#[derive(Default)]
struct LocalCheck {
    slot: Slot,
    /// The pane last drawn, whose scroll the next frame keeps.
    pane: RefCell<Option<DetailPane>>,
}

impl FlowBody for LocalCheck {
    /// `r` checks again and Esc closes the box; the arrows and page keys
    /// scroll a report taller than it.
    fn on_key(&mut self, key: PopupKey) -> FlowStep {
        match key {
            PopupKey::Act('r') => {
                FlowStep::Run(PopupOutcome::Run(local_job(Arc::clone(&self.slot))))
            }
            PopupKey::Esc => FlowStep::Close(PopupOutcome::None),
            key => {
                if let Some(pane) = self.pane.get_mut() {
                    pane.on_key(key);
                }
                FlowStep::Stay
            }
        }
    }

    /// A check that ended without storing a report, cancelled, failed or
    /// never started because another run was in flight, stops showing as
    /// running.
    fn on_result(&mut self, _result: &RunResult) -> FlowStep {
        settled(&self.slot);
        FlowStep::Stay
    }

    /// Centres the box in `area` over three quarters of its rows, with a
    /// blank column either side; the report scrolls inside it.
    fn render(&self, area: Rect, buf: &mut Buffer, theme: &Theme) {
        let room = area.inner(MARGIN).intersection(*buf.area());
        let width = share_width(LOCAL_SHARE, area.width).min(room.width);
        let height = room.height - room.height / 4;
        if width <= CHROME || height <= 2 {
            return;
        }
        let frame = Rect {
            x: room.x + (room.width - width) / 2,
            y: room.y + (room.height - height) / 2,
            width,
            height,
        };
        let band = Rect {
            x: frame.x.saturating_sub(1),
            width: frame.width + 2,
            ..frame
        }
        .intersection(*buf.area());
        Clear.render(band, buf);
        buf.set_style(band, theme.surface_raised);
        Block::bordered()
            .title_bottom(hint_line(LOCAL_HINTS, width, theme))
            .render(frame, buf);
        let mut pane = DetailPane::new(String::new()).section(local_section(
            &self.slot,
            SystemTime::now(),
            theme,
        ));
        if let Some(before) = &*self.pane.borrow() {
            pane.resume_from(before);
        }
        let inside = Rect {
            x: frame.x + 2,
            y: frame.y + 1,
            width: frame.width - 3,
            height: frame.height - 2,
        };
        DetailView {
            pane: &mut pane,
            actions: None,
            theme,
        }
        .render(inside, buf);
        *self.pane.borrow_mut() = Some(pane);
    }
}
