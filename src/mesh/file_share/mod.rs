//! `/list` and `/fetch`: the two paths a trusted peer reads files through. Both are
//! answered from the share set and the grant store alone; no model, tool or REPL line
//! sees a request, and the bytes of a served file go to the wire and nowhere else. The
//! dispatcher has settled who may ask before a handler here runs, so what remains is what
//! the share root serves to that peer. Every answer a peer could use to map the tree is
//! folded into one: a file that does not exist, one outside every allow and one a deny
//! refuses are all `not_shared`, built by the one function that spells it.
//!
//! The requester half, `list_shares` and `fetch_file`, is the mirror image: it treats the
//! reply as peer-controlled data, caps what it keeps, checks the bytes against the hash the
//! peer sent, and stages them under this instance's inbox.

mod client;
mod memory;
mod serve;
mod wording;

pub(crate) use client::{
    FILE_FETCH_REQUEST_TIMEOUT, FetchReply, Fetched, FileShareError, InputFetcher, SharesPage,
    is_cursor_shaped,
};
#[cfg(test)]
pub(crate) use client::{ListedFile, SharedEntry, field, read_fetch_reply, rule_of};
#[cfg(test)]
pub(crate) use memory::LISTED_PATHS_PER_PEER;
pub(in crate::mesh) use memory::Recent;
pub(crate) use memory::{
    NotSharedReason, PeerMemory, UNREADABLE_GRANT_EXPIRY_DEBUG, grant_expires_at,
    not_shared_reason, spent_attachment,
};
#[cfg(test)]
pub(crate) use serve::{CURSOR_MAX_BYTES, FileReader, LIST_PAGE_HEADROOM};
pub(crate) use serve::{FetchHandler, FetchServing, ListHandler, ShareSource, versioned_reader};
pub(crate) use wording::{
    GONE_COPY_TAIL, not_shared_sentence, not_shared_tool_message, spent_attachment_tool_message,
};

#[cfg(test)]
use sha2::{Digest, Sha256};

#[cfg(test)]
fn sha256_of(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}
