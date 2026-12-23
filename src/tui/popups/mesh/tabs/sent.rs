//! The Sent tab: the messages the user sent and what became of each.

use super::super::actions::ActionSpec;
use super::super::tree::RowKey;

pub(crate) fn actions() -> &'static [ActionSpec<Option<RowKey>>] {
    &[]
}
