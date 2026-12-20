//! Messages between trusted peers. Outbound, a message is one Link request on `/message`
//! that the peer acknowledges by id; a peer that cannot be reached gets the message held
//! by an LXMF propagation node instead, typed `scope.peer/1`, until it next fetches.
//! Inbound, both routes end in the same `PeerSurface`: the handler behind `/message` and
//! the fetch path's `PeerRouting` decode, bound and sanitise what the peer sent, then hand
//! a `PeerMessage` over and answer at once. Nothing on either inbound path waits on the
//! model.

mod inbound;
mod inbox;
mod send;
#[cfg(test)]
mod tests;
mod wire;

pub(crate) use inbound::*;
pub(crate) use inbox::*;
pub(crate) use send::*;
pub(crate) use wire::*;

use crate::mesh::request::DEFAULT_LINK_TIMEOUT;
// pub(crate): access, propagation_fetch and doc_drift import it from here.
pub(crate) use crate::mesh::request::left_mesh_hint_when;
pub(crate) use crate::mesh::route::Route;

use std::time::Duration;

/// Peer envelopes the inbox holds before the oldest is dropped; the loss is counted.
pub(crate) const PEER_INBOX_CAPACITY: usize = 64;
/// Ceiling on the direct attempt. The handler answers before anything slow happens, so a
/// peer that is up replies well inside this; a longer wait only delays the fallback.
pub(crate) const PEER_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
pub(crate) const PEER_LINK_TIMEOUT: Duration = DEFAULT_LINK_TIMEOUT;
/// Recipients a broadcast sends to at once. Each open link costs the transport a handler
/// lock round; a trust list of dozens must not open dozens of links in one burst.
pub(crate) const BROADCAST_MAX_CONCURRENCY: usize = 4;
/// The whole fan-out of a farewell: a node leaving the mesh waits on it no longer.
pub(crate) const FAREWELL_BUDGET: Duration = Duration::from_secs(2);
/// The part of `FAREWELL_BUDGET` a farewell waits on rnsd's path table before it goes by
/// this node's own paths, so a slow rnsd still leaves the fan-out most of the budget.
pub(crate) const FAREWELL_PATH_READ_SHARE: Duration =
    Duration::from_millis(FAREWELL_BUDGET.as_millis() as u64 / 4);
/// Farewell recipients sent to at once. Higher than a broadcast's, since every recipient
/// shares the one short budget.
const FAREWELL_MAX_CONCURRENCY: usize = 16;
/// The `content` of a farewell bulletin, fixed by the spec to the same word as its
/// `fields.presence`.
pub(crate) const FAREWELL_CONTENT: &str = "leaving";
/// The `fields.presence` of a farewell bulletin.
pub(crate) const PRESENCE_LEAVING: &str = "leaving";
/// The one-line rendering a message earns on the terminal.
pub(crate) const PEER_LINE_MAX_CHARS: usize = 160;
/// Appended to an idle line whose peer text was cut, outside the line's budget, so the
/// line still says where the rest is read. One per surface the text is filed on: the
/// inbox, the knock list, or the pending list for a question the envoy escalated.
pub(crate) const INBOX_FULL_TEXT_POINTER: &str = "(full text: .mesh messaging inbox)";
pub(crate) const KNOCKS_FULL_TEXT_POINTER: &str = "(full text: .mesh access requests)";
pub(crate) const PENDING_FULL_TEXT_POINTER: &str = "(full text: .mesh envoy questions)";
/// Takes the knock pointer's place when the cache refused the knock: `.mesh knocks` then
/// has nothing to show, so the line says the rest is gone rather than where to read it.
pub(crate) const KNOCKS_NOT_KEPT_NOTE: &str =
    "(the intro could not be kept for .mesh access requests)";

/// The model's next call for a peer message, ask or bulletin it has not read yet.
pub(crate) const CHECK_INBOX_NEXT_ACTION: &str = "mesh__check_inbox";

/// The model's next call for the reply to question `id`.
pub(crate) fn collect_next_action(id: &str) -> String {
    format!("mesh__collect --id {id}")
}
