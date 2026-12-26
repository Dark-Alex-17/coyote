//! The line the owner is told when a peer's steer is handed to the model.

use super::handoff::steer_subject;
use crate::mesh::capped_peer_text;
use crate::mesh::message::PEER_LINE_MAX_CHARS;
use crate::mesh::node::MeshSlot;
use crate::mesh::pending::InboundRecord;
use crate::mesh::request::short;

/// Who sent a steer and its subject, the one line the transcript header names it by;
/// the rest of the proposal is the peer's words for the model, which the owner reads in
/// the inbox.
#[derive(Debug, Clone)]
pub(crate) struct SteerNotice {
    /// The sender as the mesh labels it to the owner.
    peer: String,
    title: String,
}

impl SteerNotice {
    /// Every route that hands a steer to the model builds the owner's notice here, so
    /// they all cap the sender and name the steer alike.
    pub(crate) fn of(slot: &MeshSlot, record: &InboundRecord) -> Self {
        let subject = record
            .steer
            .as_ref()
            .map(|steer| steer_subject(&steer.proposal))
            .unwrap_or_default();
        Self::capped(
            &slot.who(&record.peer_identity, &record.peer_destination),
            subject,
            &record.peer_destination,
        )
    }

    fn capped(peer: &str, title: String, destination: &str) -> Self {
        let peer = capped_peer_text(peer, PEER_LINE_MAX_CHARS)
            .map_or_else(|| short(destination).to_string(), |peer| peer.text);
        Self { peer, title }
    }

    pub(crate) fn peer(&self) -> &str {
        &self.peer
    }

    pub(crate) fn title(&self) -> &str {
        &self.title
    }

    #[cfg(test)]
    pub(crate) fn fixture(peer: &str, title: &str) -> Self {
        Self {
            peer: peer.to_string(),
            title: title.to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::CUT_MARKER;
    use crate::mesh::Rfc3339;
    use crate::mesh::pending::SteerProposal;
    use std::time::SystemTime;

    fn steer(title: Option<&str>, content: &str) -> InboundRecord {
        InboundRecord {
            received_at: Rfc3339::at(SystemTime::now()),
            ..InboundRecord::steer_fixture(&"ab".repeat(16), &"cd".repeat(16), "m-1").with_proposal(
                SteerProposal {
                    title: title.map(str::to_string),
                    content: content.to_string(),
                    fields: None,
                    parts: Vec::new(),
                    files_withheld: 0,
                },
            )
        }
    }

    #[test]
    fn the_peer_label_is_capped_and_falls_back_to_the_destination() {
        let destination = "cd".repeat(16);
        let long = SteerNotice::capped(
            &format!("Alex\n{}", "x".repeat(PEER_LINE_MAX_CHARS * 2)),
            "Review".to_string(),
            &destination,
        );
        assert_eq!(long.peer, format!("Alex{CUT_MARKER}"));
        assert_eq!(long.title, "Review");

        let blank = SteerNotice::capped("\n", "Review".to_string(), &destination);
        assert_eq!(blank.peer, destination[..8]);
    }

    /// An untitled steer is named by the first line of its content that is not blank,
    /// cleaned and capped as the transcript header names it.
    #[test]
    fn an_untitled_or_blank_titled_steer_is_named_by_the_start_of_its_content() {
        let slot = MeshSlot::default();
        for title in [None, Some(""), Some(" \n\t ")] {
            let notice = SteerNotice::of(&slot, &steer(title, "\n  \nTidy the docs\nmore"));
            assert_eq!(notice.title, "Tidy the docs", "{title:?}");
        }
        let titled = SteerNotice::of(&slot, &steer(Some("Review the parser"), "Tidy the docs"));
        assert_eq!(titled.title, "Review the parser");
        assert_eq!(titled.peer, slot.who(&"ab".repeat(16), &"cd".repeat(16)));
    }

    #[test]
    fn an_untitled_steer_s_subject_is_stripped_of_control_characters_and_image_slots_and_capped() {
        use crate::utils::IMAGE_SLOT;

        let slot = MeshSlot::default();
        let long = "y".repeat(PEER_LINE_MAX_CHARS * 2);
        let content = format!("{IMAGE_SLOT}\nRun\u{1b}[2J the {IMAGE_SLOT}tests {long}\nmore");

        let notice = SteerNotice::of(&slot, &steer(None, &content));

        assert!(notice.title.starts_with("Run"), "{}", notice.title);
        assert!(notice.title.contains("the tests"), "{}", notice.title);
        assert!(!notice.title.contains('\u{1b}'), "{}", notice.title);
        assert!(!notice.title.contains(IMAGE_SLOT), "{}", notice.title);
        assert!(notice.title.ends_with(CUT_MARKER), "{}", notice.title);
        assert!(!notice.title.contains("yyy"), "{}", notice.title);
        assert!(!notice.title.contains("more"), "{}", notice.title);
    }
}
