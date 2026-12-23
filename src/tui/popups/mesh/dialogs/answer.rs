//! The dialog that answers a question the user's envoy passed on.

use super::super::actions::ActionSpec;
use super::super::tree::RowKey;

pub(crate) fn actions() -> &'static [ActionSpec<Option<RowKey>>] {
    &[]
}
