//! A tab's filters over its list: the items each keeps, and the row over
//! the list naming each with its count.

use super::tabs::{self, Filter, Rows, TabSpec};
use super::tree::{self, Item, Tree};
use super::view::MeshView;
use super::{Data, State};
use crate::tui::popups::PopupCx;
use crate::tui::theme::Theme;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Modifier;

const NOTHING_KEPT: &str = "Nothing to show";

impl State {
    pub(super) fn filters(&self) -> &'static [Filter] {
        tabs::filters(self.tab)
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

    /// Whether the digit `c` picks one of the tab's filters, while the list
    /// has the keys and no menu is open.
    pub(super) fn picks_filter(&self, c: char) -> bool {
        self.filter_for(c).is_some()
    }

    /// Shows the filter the digit `c` picks, the list rebuilt to the items
    /// it keeps.
    pub(super) fn show_filter(&mut self, c: char, cx: &PopupCx) {
        let Some(at) = self.filter_for(c) else {
            return;
        };
        self.filter = at;
        *self.pane.get_mut() = None;
        self.rebuild();
        self.on_context(cx);
    }

    fn filter_for(&self, c: char) -> Option<usize> {
        if self.menu || self.hub.borrow().detail_open() {
            return None;
        }
        let at = usize::try_from(c.to_digit(10)?.checked_sub(1)?).ok()?;
        (at < self.filters().len()).then_some(at)
    }

    /// Draws each of the tab's filters with its count on the top row of
    /// `header`, over the list that ends above `bottom`.
    pub(super) fn draw_filters(&self, header: Rect, bottom: u16, buf: &mut Buffer, theme: &Theme) {
        if let Some(data) = &self.view {
            let counts = counts(&data.view, self.spec(), self.filters());
            draw(header, bottom, buf, &counts, self.filter, theme);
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
/// the list, the one at `shown` in the accent. When the one shown keeps
/// nothing, says so under the header, above `bottom`, as the list draws
/// no text of its own for an empty tree.
fn draw(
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
