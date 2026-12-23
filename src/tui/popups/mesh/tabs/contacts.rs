//! The Contacts tab: the people the user knows, by how far they are trusted.

use super::super::actions::ActionSpec;
use super::super::tree::RowKey;
use crate::tui::popups::{PopupCx, PopupOutcome};

pub(crate) fn actions() -> &'static [ActionSpec<Option<RowKey>>] {
    &[]
}

/// What the area does on a refresh tick.
pub(crate) fn on_tick(_cx: &PopupCx) -> PopupOutcome {
    PopupOutcome::None
}
