//! What the area shows in place of its tabs while the mesh is off.

use super::glyphs;
use crate::tui::popups::kit::actions::command_line;
use crate::tui::theme::Theme;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

/// The line `j` leaves the screen to run.
pub(super) const JOIN: &str = ".mesh on";

/// Draws the mesh-off page in `inner`, the frame's whole inner rows below
/// the tab strip: a heading over a rule, what being off means, and the one
/// way on.
pub(super) fn render(inner: Rect, buf: &mut Buffer, theme: &Theme) {
    let x = inner.x + 2;
    let room = inner.right().saturating_sub(x);
    let mut put = |dy: u16, line: Line| {
        if dy < inner.height {
            buf.set_line(x, inner.y + dy, &line, room);
        }
    };
    put(
        0,
        Line::styled(
            "You're not on the mesh",
            Style::new().add_modifier(Modifier::BOLD),
        ),
    );
    put(
        2,
        Line::raw("This session isn't connected to other sessions right now."),
    );
    put(
        4,
        Line::from(vec![
            Span::styled(format!("{} ", glyphs::BULLET), theme.your_turn),
            Span::styled("j", theme.hint_key),
            Span::raw(format!(
                " join for this session only (same as {}; config.yaml is not changed)",
                command_line(JOIN)
            )),
        ]),
    );
    if inner.height > 1 {
        let rule = "─".repeat(usize::from(inner.width)); // debris-exempt: the rule is drawn
        buf.set_string(inner.x, inner.y + 1, rule, theme.separator);
    }
}
