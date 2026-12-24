//! The Sent tab: the messages the user sent and what became of each.

use super::super::actions::ActionSpec;
use super::super::glyphs;
use super::super::tree::{Item, RowKey, Tone, printable};
use super::super::view::{MeshView, SentState};
use super::{Rows, TabSpec};

pub(super) static SPEC: TabSpec = TabSpec {
    actions,
    rows: Rows::ByPerson {
        items,
        only_with_items: true,
    },
    ..TabSpec::EMPTY
};

pub(crate) fn actions() -> &'static [ActionSpec] {
    &[]
}

fn items(view: &MeshView) -> Vec<Item> {
    view.sent
        .iter()
        .map(|sent| Item {
            key: RowKey::Sent(sent.id.clone()),
            session: sent.to.clone(),
            at: sent.at,
            new: false,
            glyph: glyphs::sent(sent.kind),
            text: printable(&sent.text),
            tone: Tone::Text,
            tag: Some(match sent.state {
                SentState::Open => ("open", Tone::Faded),
                SentState::Escalated => ("asked their human", Tone::Faded),
                SentState::Answered => ("answered", Tone::Envoy),
            }),
            model_unread: false,
        })
        .collect()
}
