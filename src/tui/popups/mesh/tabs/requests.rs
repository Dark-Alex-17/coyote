//! The Requests tab: the contact and access requests waiting on the user.

use super::super::actions::{ActionSpec, Target};
use super::super::dialogs::answer;
use super::super::glyphs;
use super::super::tree::{Item, RowKey, Tone, printable};
use super::super::view::{MeshView, RequestKind};
use super::{Enter, Rows, TabSpec};

pub(super) static SPEC: TabSpec = TabSpec {
    actions,
    rows: Rows::ByPerson {
        items,
        only_with_items: true,
    },
    on_enter,
    ..TabSpec::EMPTY
};

pub(crate) fn actions() -> &'static [ActionSpec] {
    &[]
}

/// Every request waits on the user, so each is new and needs them.
pub(super) fn items(view: &MeshView) -> Vec<Item> {
    view.requests
        .iter()
        .map(|request| Item {
            key: RowKey::Request(request.key.clone()),
            session: request.from.clone(),
            at: request.at,
            new: true,
            glyph: glyphs::request(&request.kind),
            text: printable(&match &request.kind {
                RequestKind::Question { envoy_question, .. } => envoy_question.clone(),
                RequestKind::Files { paths, .. } => paths.join(", "),
                RequestKind::Contact { intro } => intro.clone().unwrap_or_default(),
            }),
            tone: Tone::Attention,
            tag: Some(("needs you", Tone::Attention)),
            model_unread: false,
        })
        .collect()
}

/// Enter on a question the user's envoy passed on opens the dialog that answers it.
pub(super) fn on_enter(target: &Target<'_>) -> Option<Enter> {
    let Some(RowKey::Request(key)) = target.key else {
        return None;
    };
    let request = target.view.request(key)?;
    matches!(request.kind, RequestKind::Question { .. }).then(|| Enter::Modal(answer::open(target)))
}
