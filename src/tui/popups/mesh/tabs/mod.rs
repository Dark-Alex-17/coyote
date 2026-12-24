//! The mesh area's tabs, one module each.

pub(super) mod contacts;
pub(super) mod files;
pub(super) mod inbox;
pub(super) mod me;
pub(super) mod requests;
pub(super) mod sent;
pub(super) mod shares;

use super::Tab;
use super::actions::{ActionSpec, Target};
use super::dialogs::OpenModal;
use super::tree::{Item, RowKey, Tree};
use super::view::MeshView;
use crate::tui::popups::kit::detail::DetailPane;
use crate::tui::popups::{PopupCx, PopupOutcome};
use crate::tui::theme::Theme;
use std::time::SystemTime;

/// What the frame asks a tab for, one static per tab.
pub(super) struct TabSpec {
    pub(super) actions: fn() -> &'static [ActionSpec],
    pub(super) rows: Rows,
    /// The reading pane for a row, read against the time the view was read;
    /// `None` shows the row's text alone. The theme colours its spans by
    /// tone, through the frame's `tone_style`.
    pub(super) detail: fn(&MeshView, &RowKey, SystemTime, &Theme) -> Option<DetailPane>,
    /// The dialog Enter opens on a row with nothing to fold.
    pub(super) on_enter: fn(&Target<'_>) -> Option<OpenModal>,
    pub(super) on_tick: fn(&MeshView, &PopupCx) -> PopupOutcome,
    /// The action menu drawn as a titled box holding only the actions shown;
    /// `None` lists every action across the foot of the body.
    pub(super) menu: Option<MenuSpec>,
    pub(super) header: Option<&'static str>,
    /// The rows folded the first time the tab is shown.
    pub(super) folded: &'static [RowKey],
}

/// How a tab's action menu is drawn for the highlighted row.
pub(super) struct MenuSpec {
    pub(super) title: fn(&Target<'_>) -> String,
    /// Whether `spec` is offered for the row at all; one left out is not
    /// listed and its key does nothing there.
    pub(super) shown: fn(&Target<'_>, &ActionSpec, &PopupCx) -> bool,
}

/// How a tab builds its tree.
pub(super) enum Rows {
    /// The items the tab lists under the sessions they came from or went to;
    /// `only_with_items` leaves out the sessions with none.
    ByPerson {
        items: fn(&MeshView) -> Vec<Item>,
        only_with_items: bool,
    },
    /// The whole tree, ages read against the time the view was read, for a tab
    /// not grouped by person.
    Tree(fn(&MeshView, SystemTime) -> Tree),
}

impl TabSpec {
    /// A tab that lists every session, no items, and adds nothing to the frame.
    pub(super) const EMPTY: TabSpec = TabSpec {
        actions: || &[],
        rows: Rows::ByPerson {
            items: |_| Vec::new(),
            only_with_items: false,
        },
        detail: |_, _, _, _| None,
        on_enter: |_| None,
        on_tick: |_, _| PopupOutcome::None,
        menu: None,
        header: None,
        folded: &[],
    };
}

pub(super) fn spec(tab: Tab) -> &'static TabSpec {
    match tab {
        Tab::Inbox => &inbox::SPEC,
        Tab::Sent => &sent::SPEC,
        Tab::Requests => &requests::SPEC,
        Tab::Contacts => &contacts::SPEC,
        Tab::Files => &files::SPEC,
        Tab::Shares => &shares::SPEC,
        Tab::Me => &me::SPEC,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_tab_is_served_by_its_own_module() {
        let specs: [(Tab, &TabSpec); 7] = [
            (Tab::Inbox, &inbox::SPEC),
            (Tab::Sent, &sent::SPEC),
            (Tab::Requests, &requests::SPEC),
            (Tab::Contacts, &contacts::SPEC),
            (Tab::Files, &files::SPEC),
            (Tab::Shares, &shares::SPEC),
            (Tab::Me, &me::SPEC),
        ];
        for (tab, own) in specs {
            assert!(std::ptr::eq(spec(tab), own), "{tab:?}");
        }
    }
}
