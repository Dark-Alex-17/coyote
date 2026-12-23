//! The dialogs the mesh area opens over its tabs, one module each.

pub(super) mod answer;
pub(super) mod compose;
pub(super) mod confirm;

use super::actions::ActionSpec;
use super::tree::RowKey;

/// A dialog open over the tab, which takes the keys until it closes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Modal {
    Answer,
    #[expect(dead_code, reason = "TASK-1818: n opens it")]
    Compose,
    Confirm,
}

impl Modal {
    pub(super) fn title(self) -> &'static str {
        match self {
            Modal::Answer => "Answer",
            Modal::Compose => "New message",
            Modal::Confirm => "Run this?",
        }
    }

    pub(super) fn actions(self) -> &'static [ActionSpec<Option<RowKey>>] {
        match self {
            Modal::Answer => answer::actions(),
            Modal::Compose => compose::actions(),
            Modal::Confirm => confirm::actions(),
        }
    }
}
