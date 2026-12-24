//! The line the owner is told when a peer's steer is handed to the model.

use crate::mesh::capped_peer_text;
use crate::mesh::message::PEER_LINE_MAX_CHARS;
use crate::mesh::node::MeshSlot;
use crate::mesh::pending::InboundRecord;
use crate::mesh::request::short;

const UNTITLED: &str = "(untitled steer)";

/// Who sent a steer and its title, never its text or parts: the proposal content is the
/// peer's words for the model, which the owner reads in the inbox.
#[derive(Debug, Clone)]
pub(crate) struct SteerNotice {
    /// The sender as the mesh labels it to the owner.
    pub(crate) peer: String,
    pub(crate) title: String,
}

impl SteerNotice {
    /// Every route that hands a steer to the model builds the owner's notice here, so
    /// they all cap and name an untitled steer alike.
    pub(crate) fn of(slot: &MeshSlot, record: &InboundRecord) -> Self {
        let title = record
            .steer
            .as_ref()
            .and_then(|steer| steer.proposal.title.as_deref());
        Self::capped(
            &slot.who(&record.peer_identity, &record.peer_destination),
            title,
            &record.peer_destination,
        )
    }

    fn capped(peer: &str, title: Option<&str>, destination: &str) -> Self {
        let peer = capped_peer_text(peer, PEER_LINE_MAX_CHARS)
            .map_or_else(|| short(destination).to_string(), |peer| peer.text);
        let title = title
            .and_then(|title| capped_peer_text(title, PEER_LINE_MAX_CHARS))
            .map_or_else(|| UNTITLED.to_string(), |title| title.text);
        Self { peer, title }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::CUT_MARKER;
    use crate::mesh::Rfc3339;
    use crate::mesh::pending::{EscalationClass, SteerMark, SteerProposal};
    use crate::mesh::steering::SteerHandle;
    use std::time::SystemTime;

    fn steer(title: Option<&str>) -> InboundRecord {
        let (identity, destination) = ("ab".repeat(16), "cd".repeat(16));
        InboundRecord {
            id: "m-1".to_string(),
            peer_identity: identity.clone(),
            peer_destination: destination.clone(),
            received_at: Rfc3339::at(SystemTime::now()),
            class: EscalationClass::Proposal,
            steer: Some(SteerMark {
                handle: SteerHandle::mint(&identity, &destination, "m-1").unwrap(),
                proposal: SteerProposal {
                    title: title.map(str::to_string),
                    content: "proposal-content-probe\nmore".to_string(),
                    fields: None,
                    parts: Vec::new(),
                    files_withheld: 0,
                },
                turn_begun: false,
                delivered: false,
                opening_failed: false,
            }),
            ..InboundRecord::fixture()
        }
    }

    #[test]
    fn the_peer_label_is_capped_and_falls_back_to_the_destination() {
        let destination = "cd".repeat(16);
        let long = SteerNotice::capped(
            &format!("Alex\n{}", "x".repeat(PEER_LINE_MAX_CHARS * 2)),
            Some(" \n "),
            &destination,
        );
        assert_eq!(long.peer, format!("Alex{CUT_MARKER}"));
        assert_eq!(long.title, UNTITLED);

        let blank = SteerNotice::capped("\n", Some("Review"), &destination);
        assert_eq!(blank.peer, destination[..8]);
        assert_eq!(blank.title, "Review");
    }

    #[test]
    fn an_untitled_or_blank_titled_steer_is_named_untitled_never_by_its_content() {
        let slot = MeshSlot::default();
        for title in [None, Some(""), Some(" \n\t ")] {
            let notice = SteerNotice::of(&slot, &steer(title));
            assert_eq!(notice.title, UNTITLED, "{title:?}");
            assert!(!notice.peer.contains("proposal-content-probe"));
        }
        let titled = SteerNotice::of(&slot, &steer(Some("Review the parser")));
        assert_eq!(titled.title, "Review the parser");
        assert_eq!(titled.peer, slot.who(&"ab".repeat(16), &"cd".repeat(16)));
    }
}
