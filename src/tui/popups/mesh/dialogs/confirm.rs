//! The dialog that asks before an action that cannot be undone runs.

use super::super::actions::ActionSpec;

pub(crate) fn actions() -> &'static [ActionSpec<()>] {
    &[]
}
