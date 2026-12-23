//! The dialog that asks before an action that cannot be undone runs.

use super::super::actions::ActionSpec;
use super::super::tree::RowKey;

pub(crate) fn actions() -> &'static [ActionSpec<Option<RowKey>>] {
    &[]
}
