//! The dialog that answers a question the user's envoy passed on.

use super::super::actions::{ActionSpec, Target};
use super::{DialogSpec, Modal, OpenModal, choosing, no_answer};

pub(super) static SPEC: DialogSpec = DialogSpec {
    actions,
    on_answer: no_answer,
};

pub(crate) fn actions() -> &'static [ActionSpec] {
    &[]
}

pub(crate) fn open(_target: &Target<'_>) -> OpenModal {
    choosing(Modal::Answer)
}
