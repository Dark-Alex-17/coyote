use super::{FunctionDeclaration, JsonSchema};
use crate::config::{Agent, CommandPrefix, RequestContext, TEMP_SESSION_NAME};
use crate::mesh::access::{
    ACCESS_MAX_PATHS, ACCESS_REASON_MAX_CHARS, AccessError, AccessOutcome, AccessRefusal,
    AccessRequestOutcome,
};
use crate::mesh::card::{
    ADVERTISED_SESSION_LABEL, ADVERTISED_USER_LABEL, DISPLAY_NAME_MAX_CHARS, NAME_MAX_CHARS,
    STATUS_MAX_CONCURRENCY, StatusCard, StatusError, state_label,
};
use crate::mesh::decline::{DeclineKind, PeerDecline};
use crate::mesh::file_share::{
    Fetched, FileShareError, GONE_COPY_TAIL, NotSharedReason, SharesPage, grant_expires_at,
    is_cursor_shaped, not_shared_reason, not_shared_tool_message, spent_attachment,
    spent_attachment_tool_message,
};
use crate::mesh::message::{
    CHECK_INBOX_NEXT_ACTION, Departure, HELD_FOR_DEPARTED, HELD_FOR_DEPARTED_END,
    HELD_REPLY_FOR_DEPARTED, OutboundPeer, PEER_CONTENT_MAX_CHARS, PEER_TITLE_MAX_CHARS, PeerKind,
    RecipientReport, Route, SendError, collect_next_action, left_mesh_hint, unreachable_head,
};
use crate::mesh::pending::{
    CorrelationKind, DEFAULT_COLLECT_TIMEOUT, PENDING_TTL, PendingState, WaitOutcome,
};
use crate::mesh::people::{Namer, Who, YOU};
use crate::mesh::request::short;
use crate::mesh::trust::{Decision, same_hash};
use crate::mesh::{
    AskPolicy, Background, ContactRefusal, CorrelationOpen, InstanceSession, MESH_PROTOCOL_VERSION,
    MeshRuntime, MeshSlot, PeerFacts, PeerRecord, RequestOptions, TrackedOpen, TrackedSend,
    canonical_hash, decode_hex, display_text, hex_lower, listed_destination, redact_hashes,
    rfc3339_utc, session_tail,
};
use crate::repl::mesh::envoy_memory_text;
use crate::supervisor::mailbox::EnvelopePayload;
use crate::supervisor::notification::SystemNotification;
use crate::utils::untrusted_content::{wrap, wrap_own, wrap_short};
use crate::utils::wait_user_interrupt;

use anyhow::{Result, anyhow, bail};
use futures_util::{StreamExt, stream};
use indexmap::IndexMap;
use log::debug;
use serde_json::{Value, json};
use std::borrow::Cow;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::AsyncReadExt;

mod declarations;
mod handlers;
mod results;

pub use declarations::*;
pub use handlers::*;
pub(crate) use results::*;

#[cfg(test)]
#[path = "tests/peer_text_prefix_tests.rs"]
mod peer_text_prefix_tests;

#[cfg(test)]
#[path = "tests/no_answer_tests.rs"]
mod no_answer_tests;

#[cfg(test)]
#[path = "tests/naming_tests.rs"]
mod naming_tests;

#[cfg(test)]
mod tests;
