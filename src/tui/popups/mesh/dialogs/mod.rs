//! The dialogs the mesh area opens over its tabs, one module each.

pub(super) mod answer;
pub(super) mod compose;
pub(super) mod confirm;

use super::DIALOG_HINTS;
use super::actions::{ActionSpec, Target};
use crate::tui::popups::PopupOutcome;
use crate::tui::popups::kit::dialog::{Dialog, DialogOption, TypedConfirm};
use crate::tui::popups::kit::form::FormState;

/// A dialog open over the tab, which takes the keys until it closes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Modal {
    Answer,
    Compose,
    Confirm,
}

impl Modal {
    pub(super) fn title(self) -> &'static str {
        match self {
            Modal::Answer => "Answer",
            Modal::Compose => "New message",
            Modal::Confirm => "Run this?",
        }
    }

    pub(super) fn spec(self) -> &'static DialogSpec {
        match self {
            Modal::Answer => &answer::SPEC,
            Modal::Compose => &compose::SPEC,
            Modal::Confirm => &confirm::SPEC,
        }
    }
}

/// What a dialog offers and what its answers do, one static per dialog.
pub(super) struct DialogSpec {
    pub(super) actions: fn() -> &'static [ActionSpec],
    /// What an answer does that no action of the dialog's table and no
    /// outcome held for a yes stands for.
    pub(super) on_answer: fn(Answer, &Target<'_>) -> PopupOutcome,
}

/// The dialog open over the tab and the outcome confirming it releases.
pub(super) struct OpenModal {
    pub(super) kind: Modal,
    pub(super) body: Body,
    pub(super) on_yes: Option<PopupOutcome>,
}

/// What the dialog asks with: options to choose from, a token to type or
/// a form to fill.
pub(super) enum Body {
    Choice(Dialog),
    #[cfg_attr(not(test), expect(dead_code, reason = "TASK-1821: confirm opens it"))]
    Typed(Box<TypedConfirm>),
    #[expect(dead_code, reason = "TASK-1818: the compose dialog opens it")]
    Form(Box<FormState>),
}

/// How the human closed a dialog.
pub(super) enum Answer {
    /// The option at this index.
    Chose(usize),
    /// The token, typed exactly.
    #[expect(dead_code, reason = "TASK-1821: the confirm dialog reads the token")]
    Typed(String),
    /// The form, once every required field is filled.
    #[expect(dead_code, reason = "TASK-1818: the compose dialog reads the form")]
    Submitted(Box<FormState>),
    Dismissed,
}

/// A dialog of `kind` that offers each action of its table as an option.
fn choosing(kind: Modal) -> OpenModal {
    let options = (kind.spec().actions)()
        .iter()
        .map(|spec| DialogOption {
            label: spec.label.to_string(),
            danger: spec.danger,
        })
        .collect();
    OpenModal {
        kind,
        body: Body::Choice(Dialog::new(kind.title(), Vec::new(), options, DIALOG_HINTS)),
        on_yes: None,
    }
}

fn no_answer(_answer: Answer, _target: &Target<'_>) -> PopupOutcome {
    PopupOutcome::None
}
