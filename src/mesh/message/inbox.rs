use crate::mesh::message::PEER_INBOX_CAPACITY;
use crate::mesh::message::wire::PeerMessage;
use crate::mesh::notify::{MESH_NOTIFICATION_QUEUE_CAPACITY, mesh_events_dropped};
use crate::supervisor::mailbox::{Envelope, EnvelopePayload};
use crate::supervisor::notification::{SystemNotification, fold_into};

use parking_lot::Mutex;
use std::collections::VecDeque;

/// How far one reader of the peer inbox has read: every entry up to `seen` it has been
/// shown, and `dropped` entries it never saw were evicted since it last read.
#[derive(Default)]
struct ReaderMark {
    seen: u64,
    dropped: usize,
}

impl ReaderMark {
    fn read_through(&mut self, last: u64) -> usize {
        self.seen = last;
        std::mem::take(&mut self.dropped)
    }
}

/// One held entry, numbered in arrival order. An `owner_only` entry is never shown to
/// the model and counts as read by it from the moment it arrives.
struct StoredEntry {
    seq: u64,
    envelope: Envelope,
    owner_only: bool,
}

impl StoredEntry {
    fn unread_by_model(&self, model_seen: u64) -> bool {
        !self.owner_only && self.seq > model_seen
    }
}

#[derive(Default)]
struct PeerInboxState {
    entries: VecDeque<StoredEntry>,
    last: u64,
    human: ReaderMark,
    model: ReaderMark,
    /// Entries up to here are kept only for the model: `clear` took them out of the
    /// human's view.
    hidden_from_human: u64,
}

/// One entry of the human's inbox view; `new` when the human had not been shown it.
pub(crate) struct InboxEntry {
    pub(crate) envelope: Envelope,
    pub(crate) new: bool,
}

/// Whom a message is filed for: both readers of the peer inbox, or the person at the
/// keyboard alone, as `PeerInbox::deliver_owner_only` files it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Filing {
    Model,
    OwnerOnly,
}

/// One entry of the human's inbox view as `peek` reports it, with both readers' marks.
pub(crate) struct PeekedEntry {
    pub(crate) envelope: Envelope,
    pub(crate) new: bool,
    pub(crate) unread_by_model: bool,
}

/// The peer messages this session received, kept as a ring of `PEER_INBOX_CAPACITY`
/// entries, each numbered in arrival order, and read by two readers that never take
/// messages from each other: the person at the keyboard (`messaging inbox`) and the
/// model (`mesh__check_inbox`). Each reader keeps how far it has read and how many
/// entries were evicted before it saw them. Reading removes nothing; an entry leaves
/// when the ring is full or when the human clears entries the model has also read.
/// Both marks only move forward, so the oldest entry is always the one most read: the
/// ring evicts it, and every reader that had not seen it counts the loss. An entry
/// filed owner-only has the human as its one reader: the model never reads it, never
/// counts it unread and never hears that it was dropped.
#[derive(Default)]
pub(crate) struct PeerInbox {
    state: Mutex<PeerInboxState>,
}

impl PeerInbox {
    pub(crate) fn deliver(&self, message: PeerMessage) {
        self.store(message, false);
    }

    /// Files `message` for the person at the keyboard alone, for a message the model
    /// must never read.
    pub(crate) fn deliver_owner_only(&self, message: PeerMessage) {
        self.store(message, true);
    }

    fn store(&self, message: PeerMessage, owner_only: bool) {
        let envelope = Envelope {
            from: message.source_destination.clone(),
            to: message.destination.clone(),
            payload: EnvelopePayload::Peer(Box::new(message)),
            timestamp: chrono::Utc::now(),
        };
        let mut state = self.state.lock();
        if state.entries.len() >= PEER_INBOX_CAPACITY
            && let Some(evicted) = state.entries.pop_front()
        {
            let unseen_by_human = evicted.seq > state.human.seen;
            let unseen_by_model = evicted.unread_by_model(state.model.seen);
            if unseen_by_human {
                state.human.dropped += 1;
            }
            if unseen_by_model {
                state.model.dropped += 1;
            }
            if unseen_by_human || unseen_by_model {
                debug!(
                    "Mesh peer inbox is at its {PEER_INBOX_CAPACITY}-message cap; dropped the oldest message before {} read it",
                    match (unseen_by_human, unseen_by_model) {
                        (true, true) => "you or the model",
                        (true, false) => "you",
                        _ => "the model",
                    }
                );
            }
        }
        state.last += 1;
        let seq = state.last;
        state.entries.push_back(StoredEntry {
            seq,
            envelope,
            owner_only,
        });
    }

    /// The newest peer message still held that `wanted` picks, whatever either reader has
    /// read or the human cleared; neither reader's mark moves.
    pub(crate) fn newest(
        &self,
        mut wanted: impl FnMut(&PeerMessage) -> bool,
    ) -> Option<PeerMessage> {
        let state = self.state.lock();
        state
            .entries
            .iter()
            .rev()
            .find_map(|entry| match &entry.envelope.payload {
                EnvelopePayload::Peer(message) if wanted(message) => Some((**message).clone()),
                _ => None,
            })
    }

    /// The human's view: every entry it has not cleared, oldest first, each marked new
    /// when the human had not been shown it, and how many it never saw were dropped.
    /// The human's mark moves to the newest entry; the model's is left alone.
    pub(crate) fn read_for_human(&self) -> (Vec<InboxEntry>, usize) {
        let mut state = self.state.lock();
        let (seen, hidden) = (state.human.seen, state.hidden_from_human);
        let entries = state
            .entries
            .iter()
            .filter(|entry| entry.seq > hidden)
            .map(|entry| InboxEntry {
                envelope: entry.envelope.clone(),
                new: entry.seq > seen,
            })
            .collect();
        let last = state.last;
        let dropped = state.human.read_through(last);
        (entries, dropped)
    }

    /// The entries the model has not read, oldest first, and how many it never saw were
    /// dropped. The model's mark moves to the newest entry; the human's is left alone.
    pub(crate) fn read_for_model(&self) -> (Vec<Envelope>, usize) {
        let mut state = self.state.lock();
        let seen = state.model.seen;
        let envelopes = state
            .entries
            .iter()
            .filter(|entry| entry.unread_by_model(seen))
            .map(|entry| entry.envelope.clone())
            .collect();
        let last = state.last;
        let dropped = state.model.read_through(last);
        (envelopes, dropped)
    }

    /// What the human's view holds right now, for the question `clear` asks first and
    /// for the clear itself, so a message that arrives while the question stands is
    /// neither counted nor cleared.
    pub(crate) fn human_view(&self) -> HumanView {
        let state = self.state.lock();
        let mut view = HumanView {
            shown: 0,
            unseen: 0,
            unread_by_model: 0,
            through: state.last,
        };
        for entry in state
            .entries
            .iter()
            .filter(|entry| entry.seq > state.hidden_from_human)
        {
            view.shown += 1;
            if entry.seq > state.human.seen {
                view.unseen += 1;
            }
            if entry.unread_by_model(state.model.seen) {
                view.unread_by_model += 1;
            }
        }
        view
    }

    /// The entries `read_for_human` would return, each marked new to the human and
    /// unread by the model; neither reader's mark moves.
    pub(crate) fn peek(&self) -> Vec<PeekedEntry> {
        let state = self.state.lock();
        state
            .entries
            .iter()
            .filter(|entry| entry.seq > state.hidden_from_human)
            .map(|entry| PeekedEntry {
                envelope: entry.envelope.clone(),
                new: entry.seq > state.human.seen,
                unread_by_model: entry.unread_by_model(state.model.seen),
            })
            .collect()
    }

    /// Empties the human's view as `view` saw it: of those entries, the ones the model
    /// has read leave the inbox and the rest stay for the model, hidden from the human
    /// and counted as seen by it. Anything newer than `view` stays shown and new.
    /// Returns how many of the cleared entries stay for the model.
    pub(crate) fn clear_for_human(&self, view: &HumanView) -> usize {
        let mut state = self.state.lock();
        let (model_seen, hidden) = (state.model.seen, state.hidden_from_human);
        state
            .entries
            .retain(|entry| entry.seq > view.through || entry.unread_by_model(model_seen));
        state.human.seen = state.human.seen.max(view.through);
        state.hidden_from_human = hidden.max(view.through);
        state
            .entries
            .iter()
            .filter(|entry| entry.seq > hidden && entry.seq <= view.through)
            .count()
    }

    /// Every retained entry, oldest first, emptying the inbox for both readers, and the
    /// model's dropped count; both counts reset. The tests that file messages and read
    /// them back use it.
    #[cfg(test)]
    pub(crate) fn drain(&self) -> (Vec<Envelope>, usize) {
        let mut state = self.state.lock();
        let envelopes = state
            .entries
            .drain(..)
            .map(|entry| entry.envelope)
            .collect();
        let last = state.last;
        state.human.read_through(last);
        state.hidden_from_human = last;
        let dropped = state.model.read_through(last);
        (envelopes, dropped)
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.state.lock().entries.len()
    }
}

/// The human's view of the inbox at one moment: how many entries it shows, how many of
/// those the human has not been shown and the model has not read, and the newest entry
/// it covers.
pub(crate) struct HumanView {
    pub(crate) shown: usize,
    pub(crate) unseen: usize,
    pub(crate) unread_by_model: usize,
    through: u64,
}

#[derive(Default)]
struct NotesState {
    notes: VecDeque<SystemNotification>,
    dropped: usize,
}

/// Notes for the model waiting for its next tool batch, folded and capped like the
/// notification queue's mesh channel: a note identical to one waiting is counted into
/// it instead of taking a place, and past the cap the oldest goes and `take` says how
/// many did. The fold runs first, so a flood of one event never evicts anything.
#[derive(Default)]
pub(crate) struct ModelNotes {
    state: Mutex<NotesState>,
}

impl ModelNotes {
    pub(crate) fn push(&self, note: SystemNotification) {
        let mut state = self.state.lock();
        if fold_into(state.notes.iter_mut(), &note) {
            return;
        }
        if state.notes.len() >= MESH_NOTIFICATION_QUEUE_CAPACITY
            && let Some(oldest) = state.notes.pop_front()
        {
            state.dropped += oldest.count();
        }
        state.notes.push_back(note);
    }

    /// Everything waiting, oldest first, followed by one summary of what was dropped
    /// since the last take, when anything was.
    pub(crate) fn take(&self) -> Vec<SystemNotification> {
        let mut state = self.state.lock();
        let mut notes: Vec<SystemNotification> = state.notes.drain(..).collect();
        let dropped = std::mem::take(&mut state.dropped);
        if dropped > 0 {
            notes.push(mesh_events_dropped(
                dropped,
                "mesh-slot",
                "before this tool batch",
            ));
        }
        notes
    }
}
