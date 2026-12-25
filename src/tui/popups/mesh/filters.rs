//! A tab's filters over its list: the items each keeps, and the row over
//! the list naming each with its count.

use super::tabs::{Filter, Rows, TabSpec};
use super::tree::Item;
use super::view::MeshView;
use crate::tui::theme::Theme;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Modifier;

const NOTHING_KEPT: &str = "Nothing to show";

/// The items `spec` lists under people that `filter` keeps; none for a tab
/// that lays out its own tree.
pub(super) fn kept(view: &MeshView, spec: &TabSpec, filter: &Filter) -> Vec<Item> {
    match &spec.rows {
        Rows::ByPerson { items, .. } => items(view)
            .into_iter()
            .filter(|item| (filter.keeps)(view, &item.key))
            .collect(),
        Rows::Tree(_) => Vec::new(),
    }
}

/// Each of `filters` by its label, with how many items it keeps.
pub(super) fn counts(
    view: &MeshView,
    spec: &TabSpec,
    filters: &[Filter],
) -> Vec<(&'static str, usize)> {
    filters
        .iter()
        .map(|filter| (filter.label, kept(view, spec, filter).len()))
        .collect()
}

/// Draws each filter's label and count on the top row of `header`, over
/// the list, the one at `shown` in the accent. When the one shown keeps
/// nothing, says so under the header, above `bottom`, as the list draws
/// no text of its own for an empty tree.
pub(super) fn draw(
    header: Rect,
    bottom: u16,
    buf: &mut Buffer,
    counts: &[(&str, usize)],
    shown: usize,
    theme: &Theme,
) {
    let right = header.right();
    let mut x = header.x + 2;
    for (at, (label, count)) in counts.iter().enumerate() {
        let style = if at == shown {
            theme.your_turn.add_modifier(Modifier::BOLD)
        } else {
            theme.faded
        };
        let room = usize::from(right.saturating_sub(x));
        x = buf
            .set_stringn(x, header.y, format!("{label} {count}"), room, style)
            .0
            + 3;
    }
    if counts.get(shown).is_some_and(|(_, count)| *count == 0) && header.bottom() < bottom {
        let room = usize::from(header.width.saturating_sub(2));
        buf.set_stringn(
            header.x + 2,
            header.bottom(),
            NOTHING_KEPT,
            room,
            theme.faded,
        );
    }
}
