//! The Shares tab: what the user shares and who may fetch it.

use super::super::actions::ActionSpec;
use super::super::tree::RowKey;

pub(crate) fn actions() -> &'static [ActionSpec<Option<RowKey>>] {
    &[]
}
