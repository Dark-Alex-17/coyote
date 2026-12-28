//! A tab's filters over its list: the items each keeps, and the row over
//! the list naming each with its count.

use super::tabs::{Filter, Rows, TabSpec};
use super::tree::{self, Item, Tree};
use super::view::MeshView;
use super::views::draw_switch_hint;
use super::{Data, State};
use crate::tui::popups::PopupCx;
use crate::tui::theme::Theme;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Modifier;

impl State {
    pub(super) fn filters(&self) -> &'static [Filter] {
        self.spec().filters
    }

    /// The people the shown filter keeps items for; none for a tab with no
    /// filters or one that lays out its own tree.
    pub(super) fn filtered_tree(&self, data: &Data) -> Option<Tree> {
        let Rows::ByPerson {
            only_with_items, ..
        } = &self.spec().rows
        else {
            return None;
        };
        let filter = self.filters().get(self.filter)?;
        let items = kept(&data.view, self.spec(), filter);
        Some(tree::people(
            &data.view,
            &items,
            *only_with_items,
            data.read_at,
        ))
    }

    /// Shows the filter at `at` with the reading pane closed, the list
    /// rebuilt to the items it keeps.
    pub(super) fn show_filter(&mut self, at: usize, cx: &PopupCx) {
        self.clear_status();
        self.filter = at;
        self.hub.get_mut().set_detail_open(false);
        *self.pane.get_mut() = None;
        self.rebuild();
        self.on_context(cx);
    }

    /// Draws each of the tab's filters with its count on the top row of
    /// `header`, over the list.
    pub(super) fn draw_filters(&self, header: Rect, buf: &mut Buffer, theme: &Theme) {
        if let Some(data) = &self.view {
            let counts = counts(&data.view, self.spec(), self.filters());
            draw(header, buf, &counts, self.filter, theme);
        }
    }
}

/// The items `spec` lists under people that `filter` keeps; none for a tab
/// that lays out its own tree.
fn kept(view: &MeshView, spec: &TabSpec, filter: &Filter) -> Vec<Item> {
    match &spec.rows {
        Rows::ByPerson { items, .. } => items(view)
            .into_iter()
            .filter(|item| (filter.keeps)(view, &item.key))
            .collect(),
        Rows::Tree(_) => Vec::new(),
    }
}

/// Each of `filters` by its label, with how many items it keeps.
fn counts(view: &MeshView, spec: &TabSpec, filters: &[Filter]) -> Vec<(&'static str, usize)> {
    filters
        .iter()
        .map(|filter| (filter.label, kept(view, spec, filter).len()))
        .collect()
}

/// Draws each filter's label and count on the top row of `header`, over
/// the list, the one at `shown` in the accent, and the keys that switch
/// among them at the right edge.
fn draw(header: Rect, buf: &mut Buffer, counts: &[(&str, usize)], shown: usize, theme: &Theme) {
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
    if counts.len() > 1 {
        draw_switch_hint(header, buf, x, counts.len(), theme);
    }
}
