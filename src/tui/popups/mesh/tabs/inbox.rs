//! The Inbox tab: the messages and replies that reached the user.

use super::super::actions::ActionSpec;
use super::super::glyphs;
use super::super::tree::{Item, RowKey, Tone, printable};
use super::super::view::MeshView;
use super::{Rows, TabSpec, requests};

pub(super) static SPEC: TabSpec = TabSpec {
    actions,
    rows: Rows::ByPerson {
        items,
        only_with_items: true,
    },
    on_enter: requests::on_enter,
    ..TabSpec::EMPTY
};

pub(crate) fn actions() -> &'static [ActionSpec] {
    &[]
}

/// What reached the user, then what waits on them.
fn items(view: &MeshView) -> Vec<Item> {
    view.received
        .iter()
        .map(|received| Item {
            key: RowKey::Received(received.id.clone()),
            session: received.from.clone(),
            at: received.at,
            new: received.new,
            glyph: glyphs::received(received.kind),
            text: printable(&received.text),
            tone: Tone::Text,
            tag: received
                .envoy_reply
                .is_some()
                .then_some(("envoy replied", Tone::Envoy)),
            model_unread: received.model_unread,
        })
        .chain(requests::items(view))
        .collect()
}
