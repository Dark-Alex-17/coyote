//! The mesh area's tabs, one module each.

pub(super) mod contacts;
pub(super) mod files;
pub(super) mod inbox;
pub(super) mod me;
pub(super) mod requests;
pub(super) mod sent;
pub(super) mod shares;
pub(super) mod steers;
pub(super) mod tasks_here;
pub(super) mod tasks_sent;

use super::actions::{ActionSpec, Target};
use super::dialogs::OpenModal;
use super::tree::{Item, RowKey, Tone, Tree};
use super::view::MeshView;
use super::{LIST_COLUMNS, ON_HINTS, Tab};
use crate::tui::popups::kit::detail::DetailPane;
use crate::tui::popups::kit::frame::HintLadder;
use crate::tui::popups::run::CoreJob;
use crate::tui::popups::{PopupCx, PopupOutcome};
use ratatui::style::Style;
use std::time::SystemTime;

/// What the frame asks a tab for, one static per tab.
pub(super) struct TabSpec {
    pub(super) actions: fn() -> &'static [ActionSpec],
    pub(super) rows: Rows,
    /// The frame's hint row while the list has the keys.
    pub(super) hints: HintLadder<'static>,
    /// The frame's hint row for the highlighted row while the list has the
    /// keys, in place of `hints`.
    pub(super) row_hints: fn(&Target<'_>) -> Option<HintLadder<'static>>,
    /// The tab a key on the highlighted row switches to.
    pub(super) shows: fn(&Target<'_>, char) -> Option<Tab>,
    /// The reading pane for the highlighted row, its pieces coloured by the
    /// style the area gives each `Tone`; `None` shows the row's text alone.
    pub(super) detail: fn(&Target<'_>, &dyn Fn(Tone) -> Style) -> Option<DetailPane>,
    /// The key `load_detail` takes for what the highlighted row's pane waits
    /// on, while the view does not hold it yet.
    pub(super) detail_key: fn(&Target<'_>) -> Option<String>,
    /// What Enter does on a row with nothing to fold, besides giving the
    /// reading pane the keys.
    pub(super) on_enter: fn(&Target<'_>) -> Option<Enter>,
    pub(super) on_tick: fn(&MeshView, &PopupCx) -> PopupOutcome,
    /// The action menu's title and the actions it holds; `None` holds every
    /// action under the default title.
    pub(super) menu: Option<MenuSpec>,
    pub(super) header: Option<&'static str>,
    /// What the list says while it has no rows, in place of them.
    pub(super) empty: &'static str,
    /// The rows folded the first time the tab is shown.
    pub(super) folded: &'static [RowKey],
    /// The list's width beside the reading pane while the tab is shown.
    pub(super) list_columns: u16,
    /// The filters the tab's list offers, in digit order, the first shown when
    /// the tab is; none for a tab that lists everything.
    pub(super) filters: &'static [Filter],
    /// The count the strip shows beside the tab: what is new or waits on the
    /// user.
    pub(super) badge: fn(&MeshView) -> usize,
    /// Drops what a finished job may have made stale in the view; true when
    /// the panes must count afresh.
    pub(super) after_result: fn(&mut MeshView) -> bool,
    /// A job's successful result opens whole in the status dialog at once,
    /// for a tab whose jobs exist to show what they return.
    pub(super) opens_result: bool,
}

/// How a tab's action menu is drawn for the highlighted row.
pub(super) struct MenuSpec {
    pub(super) title: fn(&Target<'_>) -> String,
    /// Whether `spec` is offered for the row at all; one left out is not
    /// listed and its key does nothing there.
    pub(super) shown: fn(&Target<'_>, &ActionSpec, &PopupCx) -> bool,
    /// Whether `spec` starts a group the menu sets apart with a rule.
    pub(super) rule_above: fn(&ActionSpec) -> bool,
}

/// One choice of which of a tab's items its list shows, picked by its
/// digit key, counted and named in the list's heading.
pub(super) struct Filter {
    pub(super) label: &'static str,
    pub(super) keeps: fn(&MeshView, &RowKey) -> bool,
}

pub(super) enum Enter {
    /// Opens a dialog over the tab.
    Modal(OpenModal),
    /// Runs a core, as a table action's job runs.
    Run(CoreJob),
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
        hints: ON_HINTS,
        row_hints: |_| None,
        shows: |_, _| None,
        detail: |_, _| None,
        detail_key: |_| None,
        on_enter: |_| None,
        on_tick: |_, _| PopupOutcome::None,
        menu: None,
        header: None,
        empty: "Nothing here yet.",
        folded: &[],
        list_columns: LIST_COLUMNS,
        filters: &[],
        badge: |_| 0,
        after_result: |_| false,
        opens_result: false,
    };
}

pub(super) fn spec(tab: Tab) -> &'static TabSpec {
    match tab {
        Tab::Inbox => &inbox::SPEC,
        Tab::Sent => &sent::SPEC,
        Tab::Requests => &requests::SPEC,
        Tab::Contacts => &contacts::SPEC,
        Tab::Files => &files::SPEC,
        Tab::Downloaded => &files::DOWNLOADED,
        Tab::Shares => &shares::SPEC,
        Tab::Me => &me::SPEC,
        Tab::Steers => &steers::SPEC,
        Tab::TasksSent => &tasks_sent::SPEC,
        Tab::TasksHere => &tasks_here::SPEC,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_tab_is_served_by_its_own_module() {
        let specs: [(Tab, &TabSpec); 9] = [
            (Tab::Inbox, &inbox::SPEC),
            (Tab::Sent, &sent::SPEC),
            (Tab::Requests, &requests::SPEC),
            (Tab::Contacts, &contacts::SPEC),
            (Tab::Files, &files::SPEC),
            (Tab::Shares, &shares::SPEC),
            (Tab::Me, &me::SPEC),
            (Tab::TasksSent, &tasks_sent::SPEC),
            (Tab::TasksHere, &tasks_here::SPEC),
        ];
        for (tab, own) in specs {
            assert!(std::ptr::eq(spec(tab), own), "{tab:?}");
        }
    }
}
