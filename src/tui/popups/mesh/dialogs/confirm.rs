//! The dialog that asks before an action that cannot be undone runs.

use super::super::actions::ActionSpec;
use super::super::{CANCEL, DIALOG_HINTS};
use super::{Body, DialogSpec, Modal, OpenModal, no_answer};
use crate::tui::popups::PopupOutcome;
use crate::tui::popups::kit::dialog::{Dialog, DialogOption};

pub(super) static SPEC: DialogSpec = DialogSpec {
    actions,
    on_answer: no_answer,
};

pub(crate) fn actions() -> &'static [ActionSpec] {
    &[]
}

/// Asks yes or no before `on_yes`, showing the command line the action
/// stands for, if it has one.
pub(crate) fn open(command: Option<String>, on_yes: PopupOutcome) -> OpenModal {
    let kind = Modal::Confirm;
    let options = vec![
        DialogOption {
            label: kind.title().to_string(),
            danger: true,
        },
        DialogOption {
            label: CANCEL.to_string(),
            danger: false,
        },
    ];
    OpenModal {
        kind,
        body: Body::Choice(Dialog::new(
            kind.title(),
            command.into_iter().collect(),
            options,
            DIALOG_HINTS,
        )),
        on_yes: Some(on_yes),
    }
}
