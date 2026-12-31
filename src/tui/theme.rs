//! The UI's own colours: the plain REPL's where it shows the same thing
//! (the tool call line, the completion menu, the typed command), the
//! transcript theme's for the rest, and fixed named colours when no theme
//! is loaded. Under `NO_COLOR` every style keeps its attributes and loses
//! its colours.

use super::composer_markdown::Mark;
use crate::events::NoticeKind;
use crate::render::MarkdownRender;
use crate::utils::{tool_dim_color, tool_fn_color};
use ratatui::backend::FromCrossterm;
use ratatui::style::{Color, Modifier, Style};

pub(super) const DIM: Style = Style::new().add_modifier(Modifier::DIM);
const ITALIC: Style = Style::new().add_modifier(Modifier::ITALIC);
const BOLD: Style = Style::new().add_modifier(Modifier::BOLD);
/// The bright band of the welcome wordmark's startup sweep.
pub(super) const SWEEP_HIGHLIGHT: Color = Color::White;
const KNOWN_COMMAND: Color = Color::Green;
const UNKNOWN_COMMAND: Color = Color::Red;
const HEADING_FALLBACK: Color = Color::Yellow;
/// The separator rules: the brightest the terminal draws on each side of
/// the scale, in bold, so the regions they part read apart at a glance.
const RULE_DARK: Color = Color::White;
const RULE_LIGHT: Color = Color::Black;
/// The todo panel's own colours, kept apart from the hint and status
/// rows' so its items never read as either.
const TODO_OPEN: Color = Color::LightGreen;
const TODO_DONE: Color = Color::Gray;
/// The queued strip's header, apart from the footer's fields under it.
const QUEUED_HEADER: Color = Color::LightBlue;

type Rgb = (u8, u8, u8);

/// The regions' backgrounds and the faded text and separators drawn over
/// them.
struct Palette {
    base: Rgb,
    raised: Rgb,
    chrome: Rgb,
    faded: Rgb,
    selection: Rgb,
    separator: Rgb,
}

/// One blue-grey hue; the light palette mirrors the dark one's lightness.
const DARK_PALETTE: Palette = Palette {
    base: (0x1e, 0x22, 0x30),
    raised: (0x2a, 0x30, 0x42),
    chrome: (0x16, 0x19, 0x22),
    faded: (0x9a, 0xa5, 0xbf),
    selection: (0x3b, 0x4a, 0x6b),
    separator: (0x5c, 0x63, 0x70),
};
const LIGHT_PALETTE: Palette = Palette {
    base: (0xec, 0xef, 0xf5),
    raised: (0xdd, 0xe2, 0xec),
    chrome: (0xf6, 0xf7, 0xfa),
    faded: (0x56, 0x60, 0x7a),
    selection: (0xc5, 0xd3, 0xec),
    separator: (0x8a, 0x8f, 0x99),
};

/// The colours a sub-session's state is drawn in.
struct ThreadPalette {
    running: Rgb,
    completed: Rgb,
    failed: Rgb,
}

const DARK_THREADS: ThreadPalette = ThreadPalette {
    running: (0xff, 0xa6, 0x57),
    completed: (0x7e, 0xe7, 0x87),
    failed: (0xff, 0x7b, 0x72),
};
const LIGHT_THREADS: ThreadPalette = ThreadPalette {
    running: (0x9a, 0x4f, 0x00),
    completed: (0x11, 0x63, 0x29),
    failed: (0xb3, 0x26, 0x1e),
};

/// The composer's rules while it waits on the user, and the faded take
/// on them while the user drafts during a turn.
struct YourTurnPalette {
    accent: Rgb,
    soft: Rgb,
}

const DARK_YOUR_TURN: YourTurnPalette = YourTurnPalette {
    accent: (0x7a, 0xa2, 0xf7),
    soft: (0x4f, 0x63, 0x90),
};
const LIGHT_YOUR_TURN: YourTurnPalette = YourTurnPalette {
    accent: (0x2f, 0x5b, 0xb7),
    soft: (0x8a, 0xa0, 0xcc),
};

/// The title on the top rule of whichever box is waiting on the user.
pub(super) const YOUR_TURN_LABEL: &str = " your turn ";

/// Who the composer is waiting on, as its rules show it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ComposerState {
    /// No turn runs, or a question or approval waits on an answer.
    YourTurn,
    Working,
    /// A turn runs and the user is drafting the next line.
    TypingMidTurn,
}

pub(super) fn composer_state(
    turn_running: bool,
    prompt_pending: bool,
    composer_empty: bool,
) -> ComposerState {
    if !turn_running || prompt_pending {
        ComposerState::YourTurn
    } else if composer_empty {
        ComposerState::Working
    } else {
        ComposerState::TypingMidTurn
    }
}

/// A left-to-right blend between two colours, one per column; it has no
/// colour under `NO_COLOR`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Gradient {
    ends: Option<(Rgb, Rgb)>,
}

impl Gradient {
    pub(super) const PLAIN: Self = Self { ends: None };

    /// The colour of `column` of `width`: the first column takes the
    /// left end, the last the right end. RGB goes through `markdown` so a
    /// terminal without truecolor gets a palette entry instead.
    pub(super) fn style_at(&self, column: usize, width: usize, markdown: &MarkdownRender) -> Style {
        let Some((from, to)) = self.ends else {
            return Style::new();
        };
        let last = width.saturating_sub(1).max(1);
        let column = column.min(last);
        let mix = |a: u8, b: u8| {
            let blended = (usize::from(a) * (last - column) + usize::from(b) * column) / last;
            u8::try_from(blended).unwrap_or(u8::MAX)
        };
        let colour = markdown.rgb_color(mix(from.0, to.0), mix(from.1, to.1), mix(from.2, to.2));
        Style::new().fg(Color::from_crossterm(colour))
    }
}

/// How a list's columns and its highlighted row are painted.
pub(super) struct RowStyles {
    pub(super) name: Style,
    pub(super) kind: Style,
    pub(super) description: Style,
    pub(super) highlight: Style,
}

pub(super) const PLAIN_ROWS: RowStyles = RowStyles {
    name: Style::new(),
    kind: DIM,
    description: DIM,
    highlight: Style::new().add_modifier(Modifier::REVERSED),
};

/// The completion popup in the REPL's colours: command names green as its
/// highlighter paints a known command, descriptions yellow and the
/// selected row green, bold and reversed as its completion menu draws them.
const PALETTE_ROWS: RowStyles = RowStyles {
    name: Style::new().fg(Color::Green),
    kind: Style::new().fg(Color::Cyan),
    description: Style::new().fg(Color::Yellow),
    highlight: Style::new()
        .fg(Color::Green)
        .add_modifier(Modifier::BOLD)
        .add_modifier(Modifier::REVERSED),
};

/// The UI's own fixed colours. `no_color` keeps the attributes and drops
/// the colour, which is what `NO_COLOR` asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ChromeKind {
    Notice(NoticeKind),
    Error,
}

pub(super) fn chrome_style(kind: ChromeKind, no_color: bool) -> Style {
    let (colour, style) = match kind {
        ChromeKind::Notice(NoticeKind::ToolWarning) => (Some(Color::Yellow), Style::new()),
        ChromeKind::Notice(NoticeKind::Routing) => (None, Style::new()),
        ChromeKind::Notice(_) => (None, DIM),
        ChromeKind::Error => (Some(Color::Red), Style::new()),
    };
    match colour {
        Some(colour) if !no_color => style.fg(colour),
        _ => style,
    }
}

/// A notice row's style: a warning or a routing line as the chrome draws
/// it, every other notice in `faded`.
pub(super) fn notice_style(kind: NoticeKind, faded: Style, no_color: bool) -> Style {
    match kind {
        NoticeKind::ToolWarning | NoticeKind::Routing => {
            chrome_style(ChromeKind::Notice(kind), no_color)
        }
        _ => faded,
    }
}

/// A tool row's header in the colours of the REPL's `Call <tool>` line:
/// the name as the REPL paints it, the arrow, arguments and state in its
/// muted colour, a failure in the error colour, a running row's throbber
/// in the status row's.
pub(super) struct ToolHeaderStyles {
    pub(super) muted: Style,
    pub(super) name: Style,
    pub(super) failed: Style,
    pub(super) throbber: Style,
}

impl ToolHeaderStyles {
    pub(super) fn new(markdown: &MarkdownRender, no_color: bool) -> Self {
        let paint = |style: Style, colour: Color| {
            if no_color { style } else { style.fg(colour) }
        };
        let tool_fn = from_repl(tool_fn_color(), markdown);
        Self {
            muted: paint(DIM, from_repl(tool_dim_color(), markdown)),
            name: paint(BOLD, tool_fn),
            failed: chrome_style(ChromeKind::Error, no_color),
            throbber: paint(Style::new(), tool_fn),
        }
    }
}

/// A REPL colour; RGB goes through `markdown` so a terminal without
/// truecolor gets a palette entry instead.
fn from_repl(colour: nu_ansi_term::Color, markdown: &MarkdownRender) -> Color {
    use nu_ansi_term::Color as Repl;
    match colour {
        Repl::Black => Color::Black,
        Repl::DarkGray => Color::DarkGray,
        Repl::Red => Color::Red,
        Repl::LightRed => Color::LightRed,
        Repl::Green => Color::Green,
        Repl::LightGreen => Color::LightGreen,
        Repl::Yellow => Color::Yellow,
        Repl::LightYellow => Color::LightYellow,
        Repl::Blue => Color::Blue,
        Repl::LightBlue => Color::LightBlue,
        Repl::Purple | Repl::Magenta => Color::Magenta,
        Repl::LightPurple | Repl::LightMagenta => Color::LightMagenta,
        Repl::Cyan => Color::Cyan,
        Repl::LightCyan => Color::LightCyan,
        // nu_ansi_term's White is SGR 37 and its LightGray SGR 97, the
        // other way round from ratatui's names.
        Repl::White => Color::Gray,
        Repl::LightGray => Color::White,
        Repl::Fixed(index) => Color::Indexed(index),
        Repl::Rgb(r, g, b) => Color::from_crossterm(markdown.rgb_color(r, g, b)),
        Repl::Default => Color::Reset,
    }
}

/// A markdown theme colour, or `fallback` where no theme gave one.
fn from_markdown(colour: crossterm::style::Color, fallback: Color) -> Color {
    match colour {
        crossterm::style::Color::Reset => fallback,
        colour => Color::from_crossterm(colour),
    }
}

/// The markdown theme's heading colour, or the UI's own where it has none.
pub(super) fn heading_color(markdown: &MarkdownRender) -> Color {
    from_markdown(markdown.heading_color(), HEADING_FALLBACK)
}

/// How the composer paints the markdown in a draft, in the colours the
/// transcript shows the same markdown in, or the UI's own where the theme
/// gives none.
#[derive(Clone, Copy)]
pub(super) struct ComposerMarkdown {
    /// Inline code and the text inside a fenced block.
    pub(super) code: Style,
    pub(super) bold: Style,
    pub(super) italic: Style,
    pub(super) heading: Style,
    /// The marks themselves: backticks, `**`, `#`, a link's brackets
    /// and its address.
    pub(super) marker: Style,
    pub(super) link: Style,
    pub(super) list: Style,
}

impl ComposerMarkdown {
    fn new(markdown: &MarkdownRender, heading: Style, list_fallback: Color) -> Self {
        let tint = |style: Style, colour: Color| {
            if colour == Color::Reset {
                style
            } else {
                style.fg(colour)
            }
        };
        let themed = |colour: crossterm::style::Color, fallback: Color| {
            tint(Style::new(), from_markdown(colour, fallback))
        };
        Self {
            code: themed(markdown.inline_code_color(), Color::Yellow),
            bold: BOLD.patch(themed(markdown.bold_color(), Color::Reset)),
            italic: ITALIC.patch(themed(markdown.italic_color(), Color::Reset)),
            heading,
            marker: DIM,
            link: themed(markdown.link_color(), Color::Cyan),
            list: DIM.patch(themed(markdown.list_bullet_color(), list_fallback)),
        }
    }

    /// The style text marked `mark` is painted in.
    pub(super) fn style(&self, mark: Mark) -> Style {
        match mark {
            Mark::Code => self.code,
            Mark::Bold => self.bold,
            Mark::Italic => self.italic,
            Mark::Heading => self.heading,
            Mark::Marker => self.marker,
            Mark::Link => self.link,
            Mark::List => self.list,
        }
    }
}

/// Every style the chrome draws with, built with the renderer so a theme
/// change or a `NO_COLOR` switch reaches both.
pub(super) struct Theme {
    /// Every separator rule: the one between the transcript and the status
    /// row, and the composer's two while a turn runs with no draft.
    pub(super) rule: Style,
    /// The rules of the box waiting on the user; bold like `rule` under
    /// `NO_COLOR`.
    pub(super) your_turn: Style,
    /// The composer's rules while the user drafts during a turn.
    pub(super) your_turn_soft: Style,
    /// Drawn like `hint_label` in colour; bold instead of dim under
    /// `NO_COLOR`, so a key still stands apart from its label.
    pub(super) hint_key: Style,
    pub(super) hint_label: Style,
    /// What a turn is doing, on the status row.
    pub(super) status_runtime: Style,
    /// The frame that turns in front of it while it runs.
    pub(super) throbber: Style,
    /// The key that interrupts it, beside it.
    pub(super) status_key: Style,
    pub(super) footer_field: Style,
    pub(super) footer_separator: Style,
    pub(super) queued_header: Style,
    pub(super) queued_text: Style,
    pub(super) todo_done: Style,
    pub(super) todo_open: Style,
    /// Struck through, so a removed item reads as dropped, not done.
    pub(super) todo_removed: Style,
    /// The key help's title and section headings, and the todo goal.
    pub(super) heading: Style,
    /// A pop-up's title, in the text colour whatever its border's.
    pub(super) title: Style,
    /// A question's text where its markdown sets no colour of its own,
    /// in the REPL's question colour.
    pub(super) question: Style,
    /// The option under a question's cursor.
    pub(super) option_highlight: Style,
    /// The caret in a pop-up's text field.
    pub(super) cursor: Style,
    pub(super) known_command: Style,
    pub(super) unknown_command: Style,
    pub(super) palette: RowStyles,
    /// The background of the transcript and the rule under it.
    pub(super) surface_base: Style,
    /// The background of the composer, the bands above it, a question
    /// and the pop-ups.
    pub(super) surface_raised: Style,
    /// The background of the status row, the footer and the pager's title
    /// and hint rows.
    pub(super) surface_chrome: Style,
    /// Text that steps back from what is around it; dim under `NO_COLOR`.
    pub(super) faded: Style,
    /// The thin rules and dividers inside a pop-up's body, quieter than
    /// `rule`.
    pub(super) separator: Style,
    /// The background across every row of a user's line, the composer's
    /// own, so the line reads as typed there.
    pub(super) user_prompt_tint: Style,
    /// The bar at the left of each of those rows, in the your-turn colour.
    pub(super) user_prompt_bar: Style,
    /// An `[Image #N]` that names a pasted image, in the your-turn colour
    /// so it reads apart from typed text.
    pub(super) image_placeholder: Style,
    /// The draft's markdown; `None` under `NO_COLOR`, which paints none.
    pub(super) composer_markdown: Option<ComposerMarkdown>,
    /// A sub-session's name and state in the thread pop-up, by state; a
    /// cancelled or crashed one is drawn as failed.
    pub(super) thread_running: Style,
    pub(super) thread_completed: Style,
    pub(super) thread_failed: Style,
    /// A notice's kind wherever it is drawn: the toast, the list row and
    /// the opened notice. A request waiting on the user, a finished job or
    /// a mesh event (and a kind this version does not know), a message or
    /// a reply, a failed job; mail syncs and connection changes
    /// (`Propagation`, `Relay`) are drawn in `faded`.
    pub(super) notice_attention: Style,
    pub(super) notice_event: Style,
    pub(super) notice_message: Style,
    pub(super) notice_failed: Style,
    /// The notification list's selection mark and the opened notice's
    /// border.
    pub(super) notice_frame: Style,
    /// The dot that marks notices waiting on an answer, in the toast and
    /// the footer.
    pub(super) notice_needs_you: Style,
    /// Text selected with the mouse; reversed under `NO_COLOR`.
    pub(super) selection: Style,
    /// The welcome wordmark's colours, from the running thread colour on
    /// the left to the failed one on the right.
    pub(super) accent: Gradient,
}

impl Theme {
    pub(super) fn new(markdown: &MarkdownRender, no_color: bool, light: bool) -> Self {
        let paint = |style: Style, colour: Color| {
            if no_color { style } else { style.fg(colour) }
        };
        let heading = heading_color(markdown);
        let tool_fn = from_repl(tool_fn_color(), markdown);
        let palette = if light { &LIGHT_PALETTE } else { &DARK_PALETTE };
        let rgb = |(r, g, b): Rgb| Color::from_crossterm(markdown.rgb_color(r, g, b));
        let surface = |colour: Rgb| {
            if no_color {
                Style::new()
            } else {
                Style::new().bg(rgb(colour))
            }
        };
        let faded = if no_color {
            DIM
        } else {
            Style::new().fg(rgb(palette.faded))
        };
        let threads = if light { &LIGHT_THREADS } else { &DARK_THREADS };
        let your_turn = if light {
            &LIGHT_YOUR_TURN
        } else {
            &DARK_YOUR_TURN
        };
        let thread = |colour: Rgb| {
            if no_color {
                Style::new()
            } else {
                Style::new().fg(rgb(colour))
            }
        };
        Self {
            rule: paint(BOLD, if light { RULE_LIGHT } else { RULE_DARK }),
            your_turn: paint(BOLD, rgb(your_turn.accent)),
            your_turn_soft: paint(BOLD, rgb(your_turn.soft)),
            hint_key: if no_color {
                ITALIC.add_modifier(Modifier::BOLD)
            } else {
                ITALIC.patch(faded)
            },
            hint_label: ITALIC.patch(faded),
            status_runtime: paint(DIM, tool_fn),
            throbber: paint(Style::new(), tool_fn),
            status_key: paint(DIM, rgb(your_turn.soft)),
            footer_field: faded,
            footer_separator: if no_color {
                DIM
            } else {
                Style::new().fg(rgb(palette.separator))
            },
            queued_header: paint(Style::new(), QUEUED_HEADER),
            queued_text: faded,
            todo_done: paint(DIM, TODO_DONE),
            todo_open: paint(Style::new(), TODO_OPEN),
            todo_removed: paint(DIM.add_modifier(Modifier::CROSSED_OUT), TODO_DONE),
            heading: paint(BOLD, heading),
            title: paint(BOLD, Color::Reset),
            question: paint(Style::new(), heading),
            option_highlight: paint(BOLD, rgb(your_turn.accent)),
            cursor: thread(your_turn.accent),
            known_command: paint(BOLD, KNOWN_COMMAND),
            unknown_command: paint(BOLD, UNKNOWN_COMMAND),
            palette: if no_color { PLAIN_ROWS } else { PALETTE_ROWS },
            surface_base: surface(palette.base),
            surface_raised: surface(palette.raised),
            surface_chrome: surface(palette.chrome),
            faded,
            separator: thread(palette.separator),
            user_prompt_tint: surface(palette.raised),
            user_prompt_bar: thread(your_turn.accent),
            image_placeholder: paint(Style::new(), rgb(your_turn.accent)),
            composer_markdown: (!no_color).then(|| {
                ComposerMarkdown::new(markdown, paint(BOLD, heading), rgb(your_turn.accent))
            }),
            thread_running: thread(threads.running),
            thread_completed: thread(threads.completed),
            thread_failed: thread(threads.failed),
            notice_attention: thread(threads.running),
            notice_event: thread(threads.completed),
            notice_message: thread(your_turn.accent),
            notice_failed: thread(threads.failed),
            notice_frame: thread(your_turn.accent),
            notice_needs_you: paint(BOLD, rgb(threads.running)),
            selection: if no_color {
                Style::new().add_modifier(Modifier::REVERSED)
            } else {
                Style::new().bg(rgb(palette.selection))
            },
            accent: if no_color {
                Gradient::PLAIN
            } else {
                Gradient {
                    ends: Some((threads.running, threads.failed)),
                }
            },
        }
    }

    /// The composer's rule style in `state`, and the label its top rule
    /// carries.
    pub(super) fn composer_rule(&self, state: ComposerState) -> (Style, Option<&'static str>) {
        match state {
            ComposerState::YourTurn => (self.your_turn, Some(YOUR_TURN_LABEL)),
            ComposerState::Working => (self.rule, None),
            ComposerState::TypingMidTurn => (self.your_turn_soft, None),
        }
    }
}

#[cfg(test)]
impl Theme {
    /// The theme a config without a markdown theme gets.
    pub(super) fn fallback(no_color: bool) -> Self {
        let renderer = super::Renderer::new(crate::render::RenderOptions::default())
            .expect("a plain renderer");
        Self::new(renderer.markdown_render(), no_color, false)
    }

    /// The colour each design token is drawn in, by the field that carries
    /// it; `None` under `NO_COLOR`. Ordinary text is drawn unstyled, so
    /// `Text` is the terminal's own foreground under every theme.
    pub(super) fn tokens(&self) -> [(Token, Option<Color>); 13] {
        [
            (Token::Base, self.surface_base.bg),
            (Token::Raised, self.surface_raised.bg),
            (Token::Chrome, self.surface_chrome.bg),
            (Token::Text, Some(Color::Reset)),
            (Token::Faded, self.faded.fg),
            (Token::Selection, self.selection.bg),
            (Token::Accent, self.your_turn.fg),
            (Token::Soft, self.your_turn_soft.fg),
            (Token::Orange, self.thread_running.fg),
            (Token::Green, self.thread_completed.fg),
            (Token::Red, self.thread_failed.fg),
            (Token::Rule, self.rule.fg),
            (Token::Separator, self.separator.fg),
        ]
    }
}

/// The design palette's colours, each drawn by a `Theme` field.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Token {
    Base,
    Raised,
    Chrome,
    Text,
    Faded,
    Selection,
    Accent,
    Soft,
    Orange,
    Green,
    Red,
    Rule,
    Separator,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::RenderOptions;

    fn renderer(truecolor: bool) -> super::super::Renderer {
        let options = RenderOptions {
            truecolor,
            ..RenderOptions::default()
        };
        super::super::Renderer::new(options).expect("a plain renderer")
    }

    #[test]
    fn an_rgb_repl_colour_becomes_a_palette_entry_without_truecolor() {
        let rgb = nu_ansi_term::Color::Rgb(122, 120, 111);
        let plain = renderer(false);
        assert!(matches!(
            from_repl(rgb, plain.markdown_render()),
            Color::Indexed(_)
        ));
        let truecolor = renderer(true);
        assert_eq!(
            from_repl(rgb, truecolor.markdown_render()),
            Color::Rgb(122, 120, 111)
        );
        let fixed = nu_ansi_term::Color::Fixed(243);
        assert_eq!(
            from_repl(fixed, plain.markdown_render()),
            Color::Indexed(243)
        );
    }

    /// The surfaces and the faded text take the palette of the theme's
    /// side, and a terminal without truecolor gets palette entries.
    #[test]
    fn the_surfaces_follow_the_palette_only_under_truecolor() {
        let rgb = |(r, g, b): Rgb| Color::Rgb(r, g, b);
        for (light, palette) in [(false, &DARK_PALETTE), (true, &LIGHT_PALETTE)] {
            let truecolor = renderer(true);
            let theme = Theme::new(truecolor.markdown_render(), false, light);
            assert_eq!(theme.surface_base, Style::new().bg(rgb(palette.base)));
            assert_eq!(theme.surface_raised, Style::new().bg(rgb(palette.raised)));
            assert_eq!(theme.surface_chrome, Style::new().bg(rgb(palette.chrome)));
            assert_eq!(theme.faded, Style::new().fg(rgb(palette.faded)));
            assert_eq!(theme.selection, Style::new().bg(rgb(palette.selection)));
            assert_eq!(theme.user_prompt_tint, theme.surface_raised);
            let plain = renderer(false);
            let theme = Theme::new(plain.markdown_render(), false, light);
            for style in [
                theme.surface_base,
                theme.surface_raised,
                theme.surface_chrome,
                theme.user_prompt_tint,
            ] {
                assert!(matches!(style.bg, Some(Color::Indexed(_))), "{style:?}");
            }
            assert!(matches!(theme.faded.fg, Some(Color::Indexed(_))));
        }
    }

    /// Every design token takes its side's value, and none at all under
    /// `NO_COLOR` except text, which is the terminal's foreground always.
    #[test]
    fn every_token_takes_its_sides_colour_and_only_text_under_no_color() {
        let rgb = Color::from_u32;
        let dark = [
            rgb(0x1e2230),
            rgb(0x2a3042),
            rgb(0x161922),
            Color::Reset,
            rgb(0x9aa5bf),
            rgb(0x3b4a6b),
            rgb(0x7aa2f7),
            rgb(0x4f6390),
            rgb(0xffa657),
            rgb(0x7ee787),
            rgb(0xff7b72),
            Color::White,
            rgb(0x5c6370),
        ];
        let light = [
            rgb(0xeceff5),
            rgb(0xdde2ec),
            rgb(0xf6f7fa),
            Color::Reset,
            rgb(0x56607a),
            rgb(0xc5d3ec),
            rgb(0x2f5bb7),
            rgb(0x8aa0cc),
            rgb(0x9a4f00),
            rgb(0x116329),
            rgb(0xb3261e),
            Color::Black,
            rgb(0x8a8f99),
        ];
        let truecolor = renderer(true);
        for (is_light, wanted) in [(false, dark), (true, light)] {
            let theme = Theme::new(truecolor.markdown_render(), false, is_light);
            for ((token, colour), wanted) in theme.tokens().into_iter().zip(wanted) {
                assert_eq!(colour, Some(wanted), "{token:?}");
            }
            let plain = Theme::new(truecolor.markdown_render(), true, is_light);
            for (token, colour) in plain.tokens() {
                let wanted = (token == Token::Text).then_some(Color::Reset);
                assert_eq!(colour, wanted, "{token:?}");
            }
        }
    }

    /// The pop-up kit and the chrome's titles, option marks, hint rows
    /// and footer draw only in the design palette's colours.
    #[test]
    fn the_kit_and_chrome_styles_draw_in_token_colours() {
        let truecolor = renderer(true);
        for light in [false, true] {
            let theme = Theme::new(truecolor.markdown_render(), false, light);
            let tokens: Vec<Color> = theme.tokens().into_iter().filter_map(|(_, c)| c).collect();
            let styles = [
                ("your_turn", theme.your_turn),
                ("title", theme.title),
                ("cursor", theme.cursor),
                ("status_key", theme.status_key),
                ("option_highlight", theme.option_highlight),
                ("hint_key", theme.hint_key),
                ("hint_label", theme.hint_label),
                ("footer_field", theme.footer_field),
                ("footer_separator", theme.footer_separator),
                ("faded", theme.faded),
                ("separator", theme.separator),
                ("danger option mark", theme.thread_failed),
            ];
            for (name, style) in styles {
                if let Some(fg) = style.fg {
                    assert!(tokens.contains(&fg), "{name}: {fg:?} is no token's colour");
                }
            }
        }
    }

    /// The thread states take their side's colours, and none at all
    /// under `NO_COLOR`.
    #[test]
    fn thread_states_take_their_sides_colours_and_none_under_no_color() {
        let rgb = |(r, g, b): Rgb| Color::Rgb(r, g, b);
        let truecolor = renderer(true);
        for (light, threads) in [(false, &DARK_THREADS), (true, &LIGHT_THREADS)] {
            let theme = Theme::new(truecolor.markdown_render(), false, light);
            assert_eq!(theme.thread_running, Style::new().fg(rgb(threads.running)));
            assert_eq!(
                theme.thread_completed,
                Style::new().fg(rgb(threads.completed))
            );
            assert_eq!(theme.thread_failed, Style::new().fg(rgb(threads.failed)));
            assert_eq!(theme.notice_failed, theme.thread_failed);
            let plain = Theme::new(truecolor.markdown_render(), true, light);
            for style in [
                plain.thread_running,
                plain.thread_completed,
                plain.thread_failed,
            ] {
                assert_eq!(style, Style::new());
            }
        }
    }

    /// WCAG 2 relative luminance.
    fn luminance((r, g, b): Rgb) -> f64 {
        let linear = |channel: u8| {
            let c = f64::from(channel) / 255.0;
            if c <= 0.039_28 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b)
    }

    fn contrast(a: Rgb, b: Rgb) -> f64 {
        let (a, b) = (luminance(a), luminance(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    /// Faded text stays readable at the WCAG AA ratio for body text on
    /// the surfaces it is drawn on.
    #[test]
    fn faded_text_meets_the_aa_contrast_on_the_base_and_the_raised_surface() {
        for palette in [&DARK_PALETTE, &LIGHT_PALETTE] {
            for surface in [palette.base, palette.raised] {
                let ratio = contrast(palette.faded, surface);
                assert!(
                    ratio >= 4.5,
                    "{:?} on {surface:?}: {ratio:.2}",
                    palette.faded
                );
            }
        }
    }

    /// The bar at the left of a user's line stands out from the tinted
    /// row it is drawn on at the WCAG ratio for graphics.
    #[test]
    fn the_user_prompt_bar_meets_the_graphics_contrast_on_its_tint() {
        for (palette, your_turn) in [
            (&DARK_PALETTE, &DARK_YOUR_TURN),
            (&LIGHT_PALETTE, &LIGHT_YOUR_TURN),
        ] {
            let ratio = contrast(your_turn.accent, palette.raised);
            assert!(ratio >= 3.0, "{:?}: {ratio:.2}", your_turn.accent);
        }
    }

    /// A pasted image's placeholder is body text in the your-turn colour,
    /// so it holds the AA ratio on the surfaces a line is drawn on.
    #[test]
    fn the_image_placeholder_meets_the_aa_contrast_on_the_base_and_the_raised_surface() {
        for (palette, your_turn) in [
            (&DARK_PALETTE, &DARK_YOUR_TURN),
            (&LIGHT_PALETTE, &LIGHT_YOUR_TURN),
        ] {
            for surface in [palette.base, palette.raised] {
                let ratio = contrast(your_turn.accent, surface);
                assert!(
                    ratio >= 4.5,
                    "{:?} on {surface:?}: {ratio:.2}",
                    your_turn.accent
                );
            }
        }
    }

    /// With no markdown theme loaded the chrome still has colours, and
    /// `NO_COLOR` takes every one of them while the attributes stay.
    #[test]
    fn no_color_drops_every_colour_and_keeps_the_attributes() {
        let coloured = Theme::fallback(false);
        let plain = Theme::fallback(true);
        assert_eq!(coloured.rule, BOLD.fg(RULE_DARK));
        assert_eq!(coloured.heading.fg, Some(HEADING_FALLBACK));
        let pairs = [
            (coloured.rule, plain.rule),
            (coloured.your_turn, plain.your_turn),
            (coloured.your_turn_soft, plain.your_turn_soft),
            (coloured.status_runtime, plain.status_runtime),
            (coloured.throbber, plain.throbber),
            (coloured.status_key, plain.status_key),
            (coloured.queued_header, plain.queued_header),
            (coloured.todo_done, plain.todo_done),
            (coloured.todo_open, plain.todo_open),
            (coloured.todo_removed, plain.todo_removed),
            (coloured.heading, plain.heading),
            (coloured.title, plain.title),
            (coloured.question, plain.question),
            (coloured.option_highlight, plain.option_highlight),
            (coloured.cursor, plain.cursor),
            (coloured.known_command, plain.known_command),
            (coloured.unknown_command, plain.unknown_command),
            (coloured.user_prompt_tint, plain.user_prompt_tint),
            (coloured.user_prompt_bar, plain.user_prompt_bar),
            (coloured.image_placeholder, plain.image_placeholder),
            (coloured.notice_attention, plain.notice_attention),
            (coloured.notice_event, plain.notice_event),
            (coloured.notice_message, plain.notice_message),
            (coloured.notice_failed, plain.notice_failed),
            (coloured.notice_frame, plain.notice_frame),
            (coloured.notice_needs_you, plain.notice_needs_you),
        ];
        for (coloured, plain) in pairs {
            assert_eq!((plain.fg, plain.bg), (None, None), "{plain:?}");
            assert_eq!(plain.add_modifier, coloured.add_modifier, "{coloured:?}");
        }
        assert!(coloured.faded.fg.is_some());
        assert_eq!(coloured.faded.add_modifier, Modifier::empty());
        assert_eq!(coloured.hint_label, ITALIC.fg(coloured.faded.fg.unwrap()));
        assert_eq!(coloured.hint_key, coloured.hint_label);
        assert_eq!(coloured.queued_text, coloured.faded);
        assert_eq!(coloured.footer_field, coloured.faded);
        assert_eq!(coloured.footer_separator.fg, coloured.separator.fg);
        assert_eq!(coloured.footer_separator.add_modifier, Modifier::empty());
        assert_eq!(plain.faded, DIM);
        assert_eq!(plain.hint_label, ITALIC.add_modifier(Modifier::DIM));
        assert_eq!(plain.hint_key, ITALIC.add_modifier(Modifier::BOLD));
        assert_eq!(plain.queued_text, DIM);
        assert_eq!(plain.footer_field, DIM);
        assert_eq!(plain.footer_separator, DIM);
        for surface in [
            coloured.surface_base,
            coloured.surface_raised,
            coloured.surface_chrome,
        ] {
            assert!(surface.bg.is_some(), "{surface:?}");
        }
        for surface in [
            plain.surface_base,
            plain.surface_raised,
            plain.surface_chrome,
        ] {
            assert_eq!(surface, Style::new());
        }
        assert_eq!(plain.accent, Gradient::PLAIN);
        assert_eq!(plain.your_turn, plain.rule);
        assert_eq!(plain.your_turn_soft, plain.rule);
        assert!(coloured.user_prompt_tint.bg.is_some());
        assert!(coloured.user_prompt_bar.fg.is_some());
        assert_eq!(plain.user_prompt_tint, Style::new());
        assert_eq!(plain.user_prompt_bar, Style::new());
        assert!(coloured.image_placeholder.fg.is_some());
        assert_eq!(plain.image_placeholder, Style::new());
        for notice in [
            coloured.notice_attention,
            coloured.notice_event,
            coloured.notice_message,
            coloured.notice_failed,
            coloured.notice_frame,
            coloured.notice_needs_you,
        ] {
            assert!(notice.fg.is_some(), "{notice:?}");
        }
        assert_eq!(plain.notice_needs_you, BOLD);
        assert_eq!(coloured.notice_failed, coloured.thread_failed);
        assert_eq!(plain.notice_failed, plain.thread_failed);
    }

    #[test]
    fn a_removed_todo_is_struck_through_with_or_without_colour() {
        for no_color in [false, true] {
            let removed = Theme::fallback(no_color).todo_removed;
            assert!(
                removed.add_modifier.contains(Modifier::CROSSED_OUT),
                "{removed:?}"
            );
        }
    }

    /// The box waits on the user whenever no turn runs or a question is
    /// up; during a turn the draft alone decides between the two others.
    #[test]
    fn the_composer_state_covers_every_combination() {
        use ComposerState::{TypingMidTurn, Working, YourTurn};
        let cases = [
            ((false, false, false), YourTurn),
            ((false, false, true), YourTurn),
            ((false, true, false), YourTurn),
            ((false, true, true), YourTurn),
            ((true, true, false), YourTurn),
            ((true, true, true), YourTurn),
            ((true, false, true), Working),
            ((true, false, false), TypingMidTurn),
        ];
        for ((turn_running, prompt_pending, composer_empty), expected) in cases {
            assert_eq!(
                composer_state(turn_running, prompt_pending, composer_empty),
                expected,
                "turn {turn_running}, prompt {prompt_pending}, empty {composer_empty}"
            );
        }
    }

    /// Each state's rule takes its token, and only waiting on the user
    /// carries the label, with or without colour.
    #[test]
    fn each_composer_state_maps_to_its_rule_and_label() {
        for no_color in [false, true] {
            let theme = Theme::fallback(no_color);
            assert_eq!(
                theme.composer_rule(ComposerState::YourTurn),
                (theme.your_turn, Some(YOUR_TURN_LABEL))
            );
            assert_eq!(
                theme.composer_rule(ComposerState::Working),
                (theme.rule, None)
            );
            assert_eq!(
                theme.composer_rule(ComposerState::TypingMidTurn),
                (theme.your_turn_soft, None)
            );
        }
    }

    /// The your-turn tokens take their side's colours in bold.
    #[test]
    fn the_your_turn_tokens_take_their_sides_colours() {
        let rgb = |(r, g, b): Rgb| Color::Rgb(r, g, b);
        let truecolor = renderer(true);
        for (light, palette) in [(false, &DARK_YOUR_TURN), (true, &LIGHT_YOUR_TURN)] {
            let theme = Theme::new(truecolor.markdown_render(), false, light);
            assert_eq!(theme.your_turn, BOLD.fg(rgb(palette.accent)));
            assert_eq!(theme.your_turn_soft, BOLD.fg(rgb(palette.soft)));
            assert_eq!(theme.user_prompt_bar, Style::new().fg(rgb(palette.accent)));
            assert_eq!(
                theme.image_placeholder,
                Style::new().fg(rgb(palette.accent))
            );
        }
    }

    /// The accent runs from the running thread colour to the failed one,
    /// blending in between, per theme side; a terminal without truecolor
    /// gets palette entries.
    #[test]
    fn the_accent_blends_from_running_to_failed() {
        let rgb = |(r, g, b): Rgb| Some(Color::Rgb(r, g, b));
        let truecolor = renderer(true);
        let markdown = truecolor.markdown_render();
        for (light, threads) in [(false, &DARK_THREADS), (true, &LIGHT_THREADS)] {
            let accent = Theme::new(markdown, false, light).accent;
            assert_eq!(accent.style_at(0, 50, markdown).fg, rgb(threads.running));
            assert_eq!(accent.style_at(49, 50, markdown).fg, rgb(threads.failed));
            let middle = accent.style_at(25, 50, markdown).fg;
            assert_ne!(middle, rgb(threads.running));
            assert_ne!(middle, rgb(threads.failed));
        }
        let plain = renderer(false);
        let accent = Theme::new(plain.markdown_render(), false, false).accent;
        assert!(matches!(
            accent.style_at(10, 50, plain.markdown_render()).fg,
            Some(Color::Indexed(_))
        ));
        assert_eq!(Gradient::PLAIN.style_at(10, 50, markdown), Style::new());
    }
}
