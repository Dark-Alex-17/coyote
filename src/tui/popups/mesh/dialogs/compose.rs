//! The dialog that writes a message to a person or a session.

use super::super::actions::{ActionSpec, Target};
use super::{DialogSpec, Modal, OpenModal, choosing, no_answer};

pub(super) static SPEC: DialogSpec = DialogSpec {
    actions,
    on_answer: no_answer,
};

pub(crate) fn actions() -> &'static [ActionSpec] {
    &[]
}

#[cfg_attr(not(test), expect(dead_code, reason = "TASK-1818: n opens it"))]
pub(crate) fn open(_target: &Target<'_>) -> OpenModal {
    choosing(Modal::Compose)
}
