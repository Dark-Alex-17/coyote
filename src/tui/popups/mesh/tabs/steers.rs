//! The Steers view: the steers settled in the last seven days.

use super::{Rows, TabSpec};

pub(super) static SPEC: TabSpec = TabSpec {
    rows: Rows::ByPerson {
        items: |_| Vec::new(),
        only_with_items: true,
    },
    ..TabSpec::EMPTY
};
