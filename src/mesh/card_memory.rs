//! The last status card each peer answered with, so a REPL or tool can show it without
//! another round trip. Memory only: a restart forgets it.

use crate::mesh::card::StatusCard;
use crate::mesh::file_share::Recent;
use crate::mesh::node::MeshRuntime;

/// How many peers' last status card are kept, oldest out first.
const LAST_CARD_CACHE_PEERS: usize = 32;

#[derive(Default)]
pub(crate) struct CardMemory {
    cards: Recent<StatusCard>,
}

impl CardMemory {
    pub(crate) fn remember_card(&self, destination_hex: &str, card: StatusCard) {
        self.cards
            .remember(destination_hex, card, LAST_CARD_CACHE_PEERS);
    }
}

impl MeshRuntime {
    /// The status card `destination` last answered with, if it is among the last
    /// `LAST_CARD_CACHE_PEERS` peers asked.
    pub(crate) fn last_card(&self, destination_hex: &str) -> Option<StatusCard> {
        self.card_memory().cards.get(destination_hex)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::card::build_card;
    use std::time::SystemTime;

    #[test]
    fn last_card_and_last_list_are_bounded_and_keyed_by_destination_cards() {
        let memory = CardMemory::default();
        let card = build_card(None, None, None, None, None, &[], SystemTime::now());
        let key = |n: usize| format!("{n:032x}");
        let remember = |n: usize| {
            memory.remember_card(&key(n), card.clone());
        };
        for n in 0..=LAST_CARD_CACHE_PEERS {
            remember(n);
        }

        assert_eq!(memory.cards.get(&key(0)), None);
        assert!(memory.cards.get(&key(LAST_CARD_CACHE_PEERS)).is_some());
        assert_eq!(memory.cards.get("unknown"), None);

        remember(2);
        assert_eq!(memory.cards.len(), LAST_CARD_CACHE_PEERS);
        remember(LAST_CARD_CACHE_PEERS + 1);
        remember(LAST_CARD_CACHE_PEERS + 2);

        assert_eq!(
            memory.cards.get(&key(3)),
            None,
            "the oldest untouched key goes"
        );
        assert!(memory.cards.get(&key(2)).is_some());
    }
}
