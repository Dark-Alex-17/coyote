//! The Files tab: the files people offer the user and the ones fetched from them.

use super::super::actions::ActionSpec;
use super::super::tree::{self, Tree};
use super::super::view::MeshView;
use super::{Rows, TabSpec};
use std::time::SystemTime;

pub(super) static SPEC: TabSpec = TabSpec {
    actions,
    rows: Rows::Tree(tree),
    ..TabSpec::EMPTY
};

pub(crate) fn actions() -> &'static [ActionSpec] {
    &[]
}

fn tree(view: &MeshView, now: SystemTime) -> Tree {
    tree::people(view, &[], false, now)
}
