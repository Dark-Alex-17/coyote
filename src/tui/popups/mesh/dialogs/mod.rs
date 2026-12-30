//! The dialogs the mesh area opens over its tabs, one module each.

pub(super) mod answer;
pub(super) mod compose;
pub(super) mod confirm;
pub(super) mod grant;
pub(super) mod steer;

use super::DIALOG_HINTS;
use super::actions::{ActionSpec, Target};
use super::tree::RowKey;
use crate::config::AppState;
use crate::tui::popups::kit::dialog::{Dialog, DialogOption, TypedConfirm};
use crate::tui::popups::kit::form::FormDialog;
use crate::tui::popups::{PopupKey, PopupOutcome};

/// A dialog open over the tab, which takes the keys until it closes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Modal {
    Answer,
    Compose,
    /// The ways forward when the session a message is for is not trusted.
    Untrusted,
    Confirm,
    /// How to answer a session's request for files.
    Grant,
    /// Letting every session of a person steer the working model.
    SteerGrant,
    /// Keeping one session out of steering.
    KeepOut,
}

impl Modal {
    pub(super) fn title(self) -> &'static str {
        match self {
            Modal::Answer => "Answer",
            Modal::Compose => "New message",
            Modal::Untrusted => "Not trusted",
            Modal::Confirm => "Run this?",
            Modal::Grant => "Grant files",
            Modal::SteerGrant => "Grant steering",
            Modal::KeepOut => "Keep out of steering",
        }
    }

    pub(super) fn spec(self) -> &'static DialogSpec {
        match self {
            Modal::Answer => &answer::SPEC,
            Modal::Compose => &compose::SPEC,
            Modal::Untrusted => &compose::UNTRUSTED,
            Modal::Confirm => &confirm::SPEC,
            Modal::Grant => &grant::SPEC,
            Modal::SteerGrant => &steer::GRANT,
            Modal::KeepOut => &steer::KEEP_OUT,
        }
    }

    /// What the dialog's form does beyond taking the keys typed into it;
    /// `None` for a dialog whose form only takes them.
    pub(super) fn form_edits(self) -> Option<&'static FormEdits> {
        match self {
            Modal::SteerGrant => Some(&steer::GRANT_EDITS),
            Modal::Answer
            | Modal::Compose
            | Modal::Untrusted
            | Modal::Confirm
            | Modal::Grant
            | Modal::KeepOut => None,
        }
    }
}

/// What a dialog offers and what its answers do, one static per dialog.
pub(super) struct DialogSpec {
    pub(super) actions: fn() -> &'static [ActionSpec],
    /// What an answer does that no action of the dialog's table and no
    /// outcome held for a yes stands for, given the dialog set aside under
    /// this one, if any.
    pub(super) on_answer: fn(Answer, &Target<'_>, Option<Box<OpenModal>>) -> Next,
}

/// The keys a dialog's form leaves to the dialog and what the dialog
/// redraws as the form changes.
pub(super) struct FormEdits {
    /// The outcome of a key the dialog takes before its form sees it, as a
    /// letter that names one of its keys; `None` leaves the key to the form.
    pub(super) key: fn(&FormDialog, PopupKey) -> Option<PopupOutcome>,
    /// Rebuilds what the form shows from what it holds, after each key it
    /// takes, given the app the view was read from.
    pub(super) changed: fn(&mut FormDialog, &AppState),
}

/// The dialog open over the tab and the outcome confirming it releases.
pub(super) struct OpenModal {
    pub(super) kind: Modal,
    pub(super) body: Body,
    pub(super) on_yes: Option<PopupOutcome>,
    /// The row the dialog's answers act on, whatever is highlighted by
    /// then; `None` for one that acts on the highlighted row. Boxed to keep
    /// `tabs::Enter` within clippy's variant size limit.
    pub(super) row: Option<Box<RowKey>>,
}

/// What the dialog asks with: options to choose from, a token to type or
/// a form to fill.
pub(super) enum Body {
    Choice(Dialog),
    Typed(Box<TypedConfirm>),
    Form(Box<FormDialog>),
}

/// How the human closed a dialog, or what they asked of it.
pub(super) enum Answer {
    /// The option at this index.
    Chose(usize),
    /// The token, typed exactly.
    Typed(String),
    /// The form, once every required field is filled.
    Submitted(Box<FormDialog>),
    /// The form, once a row of one of its pick fields was picked.
    Picked(Box<FormDialog>),
    /// `c` on the option at this index: the command line it stands for, to
    /// the composer. The dialog stays open unless the answer leads elsewhere.
    Command(usize),
    Dismissed,
}

/// What an answer leads to: the outcome the area hands on, the dialog it
/// opens next and the one it sets aside under that, to open again later.
pub(super) struct Next {
    pub(super) outcome: PopupOutcome,
    pub(super) open: Option<OpenModal>,
    pub(super) aside: Option<Box<OpenModal>>,
}

impl Next {
    pub(super) fn outcome(outcome: PopupOutcome) -> Self {
        Self {
            outcome,
            open: None,
            aside: None,
        }
    }

    pub(super) fn open(open: OpenModal) -> Self {
        Self {
            open: Some(open),
            ..Self::outcome(PopupOutcome::None)
        }
    }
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
        row: None,
    }
}

fn no_answer(_answer: Answer, _target: &Target<'_>, _aside: Option<Box<OpenModal>>) -> Next {
    Next::outcome(PopupOutcome::None)
}
