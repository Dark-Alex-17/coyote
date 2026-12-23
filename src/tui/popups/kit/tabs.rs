//! A strip of tabs across the top of a pop-up's body, each with an optional count badge.

use crate::tui::popups::PopupKey;
use crate::tui::theme::Theme;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};

/// Which of `count` tabs is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Tabs {
    count: usize,
    active: usize,
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "TASK-1811: the mesh frame draws the strip")
)]
impl Tabs {
    pub(crate) fn new(count: usize) -> Self {
        Self { count, active: 0 }
    }

    pub(crate) fn active(&self) -> usize {
        self.active
    }

    /// Tab moves to the next tab and BackTab to the previous, both
    /// wrapping round; every other key is left to the rest of the pop-up.
    pub(crate) fn on_key(&mut self, key: PopupKey) -> bool {
        if self.count == 0 {
            return false;
        }
        self.active = match key {
            PopupKey::Tab => (self.active + 1) % self.count,
            PopupKey::BackTab => (self.active + self.count - 1) % self.count,
            _ => return false,
        };
        true
    }
}

/// The badge beside a tab's label for `count` items, none for zero.
pub(crate) fn badge_text(count: usize) -> Option<String> {
    (count > 0).then(|| format!("●{count}")) // debris-exempt: the dot is the badge
}

/// Draws `tabs`, each a label and its badge count, with `active` picked
/// out, on the top row of `area` and a rule under them, and gives back
/// the rows below at the same x and width. `area` is the frame's whole
/// inner row, so the rule runs border to border; the strip keeps the
/// body's blank first column itself. Tabs past the right edge are cut,
/// never wrapped.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "TASK-1811: the mesh frame draws the strip")
)]
pub(crate) fn tab_strip(
    area: Rect,
    buf: &mut Buffer,
    tabs: &[(&str, usize)],
    active: usize,
    theme: &Theme,
) -> Rect {
    let right = area.right();
    let mut put = |x: u16, text: &str, style: Style| {
        let room = usize::from(right.saturating_sub(x));
        buf.set_stringn(x, area.y, text, room, style).0
    };
    let mut active_span = None;
    if area.height > 0 {
        let mut x = area.x.saturating_add(1);
        for (i, &(label, count)) in tabs.iter().enumerate() {
            if x >= right {
                break;
            }
            let (pad, label_style) = if i == active {
                let pad = theme.selection.add_modifier(Modifier::BOLD);
                (pad, pad)
            } else {
                (Style::new(), theme.faded)
            };
            let start = x;
            x = put(x, " ", pad);
            x = put(x, label, label_style);
            if let Some(badge) = badge_text(count) {
                x = put(x, " ", pad);
                x = put(x, &badge, pad.patch(theme.notice_needs_you));
            }
            x = put(x, " ", pad);
            if i == active {
                active_span = Some((start, x));
            }
            x = x.saturating_add(1);
        }
    }
    if area.height > 1 {
        let y = area.y + 1;
        let rule = "─".repeat(usize::from(area.width)); // debris-exempt: the rule is drawn
        buf.set_string(area.x, y, rule, theme.separator);
        if let Some((start, end)) = active_span {
            let under = "─".repeat(usize::from(end - start)); // debris-exempt: the rule is drawn
            buf.set_string(start, y, under, theme.your_turn);
        }
    }
    let used = area.height.min(2);
    Rect {
        y: area.y + used,
        height: area.height - used,
        ..area
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::RenderOptions;
    use crate::tui::Renderer;
    use crate::tui::popups::kit::frame::{HintLadder, HubFrame, hub_frame};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::style::Color;

    const TABS: &[(&str, usize)] = &[
        ("Inbox", 4),
        ("Requests", 3),
        ("Contacts", 0),
        ("Files", 0),
        ("Me", 0),
    ];
    const HINTS: HintLadder = &[&["Tab next tab", "Esc close"]];
    const FRAME: HubFrame = HubFrame {
        title: "Mail",
        command: "/mail",
        hints: HINTS,
    };
    /// Rows under the pop-up's area: the hint row, the composer and the
    /// status line of the screen it is drawn over.
    const BELOW_UPPER: u16 = 8;
    /// The letter of each of `Theme::tokens`, in its order.
    const TOKEN_LETTERS: &str = "bRctfSasogrup";

    /// The theme whose tokens all have distinct colours, so a token grid
    /// tells them apart.
    fn dark_truecolor_theme() -> Theme {
        let options = RenderOptions {
            truecolor: true,
            ..RenderOptions::default()
        };
        let renderer = Renderer::new(options).expect("a plain renderer");
        Theme::new(renderer.markdown_render(), false, false)
    }

    /// One row of `buf` per line, each non-blank cell the letter of the
    /// token its foreground is drawn in, or `?` for none.
    fn token_grid(buf: &Buffer, theme: &Theme) -> String {
        let tokens = theme.tokens();
        let area = buf.area;
        (area.top()..area.bottom())
            .map(|y| {
                (area.left()..area.right())
                    .map(|x| {
                        let cell = &buf[(x, y)];
                        if cell.symbol() == " " {
                            return ' ';
                        }
                        tokens
                            .iter()
                            .zip(TOKEN_LETTERS.chars())
                            .find(|((_, colour), _)| *colour == Some(cell.fg))
                            .map_or('?', |(_, letter)| letter)
                    })
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn draw(active: usize, width: u16, height: u16, theme: &Theme) -> Terminal<TestBackend> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| {
                let upper = Rect {
                    height: height - BELOW_UPPER,
                    ..frame.area()
                };
                let buf = frame.buffer_mut();
                let body = hub_frame(upper, buf, &FRAME, theme);
                let inner_row = Rect {
                    x: body.x - 1,
                    width: body.width + 1,
                    ..body
                };
                tab_strip(inner_row, buf, TABS, active, theme);
            })
            .unwrap();
        terminal
    }

    fn strip(tabs: &[(&str, usize)], active: usize, width: u16, theme: &Theme) -> Buffer {
        let mut buf = Buffer::empty(Rect::new(0, 0, width + 4, 3));
        tab_strip(Rect::new(0, 0, width, 3), &mut buf, tabs, active, theme);
        buf
    }

    fn row(buf: &Buffer, y: u16) -> String {
        (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect()
    }

    #[test]
    fn tab_and_backtab_cycle_and_wrap() {
        let mut tabs = Tabs::new(3);
        assert_eq!(tabs.active(), 0);
        assert!(tabs.on_key(PopupKey::Tab));
        assert_eq!(tabs.active(), 1);
        assert!(tabs.on_key(PopupKey::Tab));
        assert!(tabs.on_key(PopupKey::Tab));
        assert_eq!(tabs.active(), 0);
        assert!(tabs.on_key(PopupKey::BackTab));
        assert_eq!(tabs.active(), 2);
        assert!(tabs.on_key(PopupKey::BackTab));
        assert_eq!(tabs.active(), 1);
    }

    #[test]
    fn other_keys_leave_the_tab_alone() {
        let mut tabs = Tabs::new(3);
        assert!(tabs.on_key(PopupKey::Tab));
        for key in [
            PopupKey::Up,
            PopupKey::Down,
            PopupKey::Left,
            PopupKey::Right,
            PopupKey::Enter,
            PopupKey::Esc,
            PopupKey::Act('x'),
        ] {
            assert!(!tabs.on_key(key));
            assert_eq!(tabs.active(), 1);
        }
        let mut none = Tabs::new(0);
        assert!(!none.on_key(PopupKey::Tab));
        assert!(!none.on_key(PopupKey::BackTab));
        assert_eq!(none.active(), 0);
    }

    #[test]
    fn a_badge_shows_a_nonzero_count_only() {
        assert_eq!(badge_text(0), None);
        assert_eq!(badge_text(4).as_deref(), Some("●4")); // debris-exempt: the dot is the badge
        assert_eq!(badge_text(12).as_deref(), Some("●12")); // debris-exempt: the dot is the badge
    }

    #[test]
    fn tabs_lay_out_after_badges_of_one_and_two_digits() {
        let theme = Theme::fallback(true);
        let buf = strip(&[("A", 9), ("B", 12), ("C", 0)], 0, 24, &theme);
        assert_eq!(row(&buf, 0).trim_end(), "  A ●9   B ●12   C"); // debris-exempt: the dot is the badge
        assert_eq!(buf[(13, 0)].symbol(), "2");
        assert_eq!(buf[(17, 0)].symbol(), "C");
    }

    #[test]
    fn the_active_tab_is_underlined_across_exactly_its_cells() {
        let theme = dark_truecolor_theme();
        for (active, span) in [(0, 1..11), (1, 12..25), (2, 26..36)] {
            let buf = strip(TABS, active, 60, &theme);
            for x in 0..60 {
                let (cell, label) = (&buf[(x, 1)], &buf[(x, 0)]);
                assert_eq!(cell.symbol(), "─", "column {x}"); // debris-exempt: the rule is drawn
                if span.contains(&x) {
                    assert_eq!(cell.fg, theme.your_turn.fg.unwrap(), "column {x}");
                    assert_eq!(label.bg, theme.selection.bg.unwrap(), "column {x}");
                    assert!(label.modifier.contains(Modifier::BOLD), "column {x}");
                } else {
                    assert_eq!(cell.fg, theme.separator.fg.unwrap(), "column {x}");
                    assert_ne!(label.bg, theme.selection.bg.unwrap(), "column {x}");
                }
            }
        }
    }

    #[test]
    fn labels_badges_and_gaps_take_their_theme_styles() {
        let theme = dark_truecolor_theme();
        let buf = strip(TABS, 0, 60, &theme);
        assert_eq!(buf[(2, 0)].symbol(), "I");
        assert_eq!(buf[(2, 0)].fg, Color::Reset);
        assert_eq!(buf[(8, 0)].fg, theme.notice_needs_you.fg.unwrap());
        assert!(buf[(8, 0)].modifier.contains(Modifier::BOLD));
        assert_eq!(buf[(8, 0)].bg, theme.selection.bg.unwrap());
        assert_eq!(buf[(13, 0)].symbol(), "R");
        assert_eq!(buf[(13, 0)].fg, theme.faded.fg.unwrap());
        assert_eq!(buf[(22, 0)].fg, theme.notice_needs_you.fg.unwrap());
        assert_eq!(buf[(11, 0)].bg, Color::Reset);
        assert_eq!(buf[(27, 0)].symbol(), "C");
        assert_eq!(buf[(34, 0)].symbol(), "s");
    }

    #[test]
    fn a_narrow_strip_is_cut_at_its_edge_and_never_wraps() {
        let theme = Theme::fallback(true);
        for width in 0..40 {
            for active in [0, 1, 4] {
                let buf = strip(TABS, active, width, &theme);
                let blank = |y| (width..width + 4).all(|x| buf[(x, y)].symbol() == " ");
                assert!(blank(0) && blank(1), "width {width}");
                assert_eq!(row(&buf, 2).trim(), "", "width {width}");
            }
        }
        let buf = strip(TABS, 0, 7, &theme);
        assert_eq!(row(&buf, 0), "  Inbox    ");
        let mut tiny = Buffer::empty(Rect::new(0, 0, 4, 1));
        let below = tab_strip(Rect::new(0, 0, 4, 1), &mut tiny, TABS, 0, &theme);
        assert_eq!(below, Rect::new(0, 1, 4, 0));
    }

    #[test]
    fn the_rows_below_the_strip_are_given_back() {
        let theme = Theme::fallback(true);
        let mut buf = Buffer::empty(Rect::new(0, 0, 30, 10));
        let below = tab_strip(Rect::new(2, 1, 26, 8), &mut buf, TABS, 0, &theme);
        assert_eq!(below, Rect::new(2, 3, 26, 6));
    }

    #[test]
    fn the_strip_sits_across_the_top_of_the_frame() {
        let text_theme = Theme::fallback(true);
        let grid_theme = dark_truecolor_theme();
        for (active, state) in [(0, "first"), (1, "second")] {
            for (width, height) in [(120, 36), (80, 24)] {
                let terminal = draw(active, width, height, &text_theme);
                insta::assert_snapshot!(
                    format!("strip_{state}_active_{width}x{height}"),
                    terminal.backend().to_string()
                );
                let terminal = draw(active, width, height, &grid_theme);
                insta::assert_snapshot!(
                    format!("strip_{state}_active_grid_{width}x{height}"),
                    token_grid(terminal.backend().buffer(), &grid_theme)
                );
            }
        }
    }
}
