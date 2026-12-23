//! The dialog that writes a message to a person or a session.

use super::super::actions::ActionSpec;
use super::super::tree::RowKey;

pub(crate) fn actions() -> &'static [ActionSpec<Option<RowKey>>] {
    &[]
}
