//! Messages between trusted peers. Outbound, a message is one Link request on `/message`
//! that the peer acknowledges by id; a peer that cannot be reached gets the message held
//! by an LXMF propagation node instead, typed `scope.peer/1`, until it next fetches.
//! Inbound, both routes end in the same `PeerSurface`: the handler behind `/message` and
//! the fetch path's `PeerRouting` decode, bound and sanitise what the peer sent, then hand
//! a `PeerMessage` over and answer at once. Nothing on either inbound path waits on the
//! model.

use crate::config::mesh_config::{DEFAULT_INLINE_MAX_BYTES, MAX_INLINE_FILE_TOTAL};
use crate::mesh::announce::PATH_REQUEST_TIMEOUT;
use crate::mesh::card::DISPLAY_NAME_MAX_CHARS;
use crate::mesh::decline::{DeclineKind, DeclineLog, PeerDecline};
use crate::mesh::events::MeshEvent;
use crate::mesh::inbox::InboxStaging;
use crate::mesh::instances::Sessions;
use crate::mesh::limits::PeerRefusal;
use crate::mesh::lxmf_typed::{Typed, decode_typed, typed_message};
use crate::mesh::node::MeshRuntime;
use crate::mesh::notify::NoticeText;
use crate::mesh::peers::PeerRecord;
use crate::mesh::pending::sibling_owner;
use crate::mesh::people::WHO_MAX_CHARS;
use crate::mesh::propagation::{
    OutboundMessage, PropagationError, PropagationNode, PropagationOptions,
};
use crate::mesh::propagation_fetch::{Delivery, HoldPolicy, InboundMessage, InboundSink};
use crate::mesh::propagation_nodes::NodePurpose;
use crate::mesh::protocol::describe_version;
// pub(crate): access, propagation_fetch and doc_drift import it from here.
pub(crate) use crate::mesh::request::left_mesh_hint_when;
use crate::mesh::request::{
    AdmittedRequest, DEFAULT_LINK_TIMEOUT, Handler, MESSAGE_PATH, NAME_HASH_LEN, OriginName,
    RefusalCode, Reply, RequestError, RequestOptions, redact_hashes, refusal_remedy,
    request_remedy, short,
};
use crate::mesh::routes::{RouteBook, Routes};
use crate::mesh::trust::{Decision, StoredOrigin, TrustStore, same_hash};
use crate::mesh::wire::{Dupes, MapReader};
use crate::mesh::wire_extent::{array_items, header_len, map_get, map_get_uint};
use crate::mesh::wire_path::WirePath;
use crate::mesh::{
    CappedText, age_text, canonical_hash, capped_peer_text, display_text, hex_lower,
};
use crate::supervisor::mailbox::{Envelope, EnvelopePayload};
use crate::supervisor::notification::{
    MESH_NOTIFICATION_QUEUE_CAPACITY, SystemNotification, fold_into, mesh_events_dropped,
};

use async_trait::async_trait;
use futures_util::{StreamExt, stream};
use lxmf_core::constants::FIELD_CUSTOM_DATA;
use parking_lot::Mutex;
use rmpv::Value;
use rns_transport::destination::DestinationDesc;
use rns_transport::hash::AddressHash;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::{HashSet, VecDeque};
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The LXMF custom type a stored peer message carries, so a fetch can tell it from a
/// knock or a plain LXMF message before reading anything else. Versioned in the name.
pub(crate) const PEER_MESSAGE_TYPE: &str = "scope.peer/1";
/// The `v` every `/message` request body carries; a body with any other value is refused. It is
/// the body's own schema version, evolving under the one mesh protocol version the
/// envelope carries.
pub(crate) const PEER_WIRE_VERSION: u64 = 1;
pub(crate) const PEER_TITLE_MAX_CHARS: usize = 120;
pub(crate) const PEER_CONTENT_MAX_CHARS: usize = 4_000;
/// A message id is a 32-character uuid; the cap leaves room for another scheme without
/// letting a peer send a paragraph as one.
pub(crate) const PEER_ID_MAX_CHARS: usize = 64;
/// Ceiling on the `fields` value as the sender encoded it, its msgpack header included;
/// over it the fields are dropped and the message kept, since the words are what the
/// user asked for.
pub(crate) const PEER_FIELDS_MAX_BYTES: usize = 4_096;
pub(crate) const PEER_FIELDS_MAX_DEPTH: usize = 8;
pub(crate) const MAX_PARTS: usize = 8;
/// Ceiling on the `parts` array as the sender encoded it. With content, title, fields and
/// every id at their caps beside it, this is what keeps a message under the 128 KiB LXMF
/// bound on the store-and-forward route, with room for the LXMF header.
pub(crate) const MAX_PARTS_BYTES: usize = 104 * 1024;
const SHA256_MISMATCH: &str = "file part sha256 does not match its bytes";
const DATA_PART_RULE: &str = "data part is too large or nests too deeply";
const REPLY_WITHOUT_IN_REPLY_TO: &str = "in_reply_to is missing on a reply";
/// Peer envelopes the inbox holds before the oldest is dropped; the loss is counted.
pub(crate) const PEER_INBOX_CAPACITY: usize = 64;
/// Ceiling on the direct attempt. The handler answers before anything slow happens, so a
/// peer that is up replies well inside this; a longer wait only delays the fallback.
pub(crate) const PEER_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
pub(crate) const PEER_LINK_TIMEOUT: Duration = DEFAULT_LINK_TIMEOUT;
/// How long a path response's announce is given to reach the peer table once it has been
/// heard, and how often the table is looked at meanwhile.
const PATH_RESPONSE_FILING_GRACE: Duration = Duration::from_secs(1);
const PATH_RESPONSE_FILING_POLL: Duration = Duration::from_millis(25);
/// Recipients a broadcast sends to at once. Each open link costs the transport a handler
/// lock round; a trust list of dozens must not open dozens of links in one burst.
pub(crate) const BROADCAST_MAX_CONCURRENCY: usize = 4;
/// The whole fan-out of a farewell: a node leaving the mesh waits on it no longer.
pub(crate) const FAREWELL_BUDGET: Duration = Duration::from_secs(2);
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PeerKind {
    Message,
    Ask,
    Reply,
    Bulletin,
}

impl PeerKind {
    const ALL: [PeerKind; 4] = [
        PeerKind::Message,
        PeerKind::Ask,
        PeerKind::Reply,
        PeerKind::Bulletin,
    ];

    fn wire_name(self) -> &'static str {
        match self {
            Self::Message => "message",
            Self::Ask => "ask",
            Self::Reply => "reply",
            Self::Bulletin => "bulletin",
        }
    }

    fn from_wire_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.wire_name() == name)
    }

    pub(crate) fn verb(self) -> &'static str {
        match self {
            Self::Message => "says",
            Self::Ask => "asks",
            Self::Reply => "replies",
            Self::Bulletin => "announces",
        }
    }
}

impl fmt::Display for PeerKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.wire_name())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PeerVia {
    Direct,
    StoreAndForward,
}

/// What a reply says about the question it names. Only a `kind: reply` carries one; an
/// unknown wire value reads as `Answered`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Disposition {
    #[default]
    Answered,
    /// The peer's human has been asked; the correlation stays open for a later answer.
    Escalated,
    Refused,
    BudgetExhausted,
}

impl Disposition {
    const ALL: [Disposition; 4] = [
        Disposition::Answered,
        Disposition::Escalated,
        Disposition::Refused,
        Disposition::BudgetExhausted,
    ];

    pub(crate) fn wire_name(self) -> &'static str {
        match self {
            Self::Answered => "answered",
            Self::Escalated => "escalated",
            Self::Refused => "refused",
            Self::BudgetExhausted => "budget_exhausted",
        }
    }

    fn from_wire_name(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|disposition| disposition.wire_name() == name)
    }
}

/// The configured ceilings a part is admitted under, the same on both routes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PartLimits {
    pub inline_max_bytes: u64,
}

impl Default for PartLimits {
    fn default() -> Self {
        Self {
            inline_max_bytes: DEFAULT_INLINE_MAX_BYTES,
        }
    }
}

/// One `parts` element as it travels: hand-encoded, so an inline file's bytes exist only
/// here and in the staging inbox they are written to.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum RawPart {
    Text {
        text: String,
    },
    Data {
        data: serde_json::Value,
    },
    File {
        name: String,
        size: u64,
        sha256: [u8; 32],
        /// Inline bytes; a reference file carries `reference` instead, never both.
        bytes: Option<Vec<u8>>,
        reference: Option<String>,
    },
}

/// A part as the pending store, an inbox envelope and a tool result see it. Never the
/// bytes: an inline file is a path in the staging inbox by the time anyone reads this.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Part {
    Text {
        text: String,
    },
    Data {
        data: serde_json::Value,
    },
    File {
        name: String,
        size: u64,
        /// Lower-hex.
        sha256: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        staged: Option<PathBuf>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reference: Option<String>,
    },
}

/// One message as it lands, LXMF-shaped: who sent it, where it arrived, the words and the
/// routing. Every peer-supplied string has been capped and sanitised by `new`, so a
/// consumer may show or store any field as it is. Serde serves two readers: the pending
/// store, where a reply waits on disk inside a `PendingRecord` (a layout change bumps
/// `PENDING_RECORD_VERSION`), and `EnvelopePayload::Peer`, whose JSON `agent__check_inbox`
/// hands the model. Neither is the mesh wire. Like every on-disk shape it rejects unknown
/// fields.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PeerMessage {
    /// Lower-hex of the identity that signed the link or the stored message.
    pub source_identity: String,
    /// Lower-hex of the sending instance, derived from the origin it named and the
    /// identity it proved; never a hash the peer supplied outright.
    pub source_destination: String,
    /// Lower-hex of this node's destination that received it.
    pub destination: String,
    pub title: Option<String>,
    pub content: String,
    pub fields: Option<serde_json::Value>,
    /// The sender's clock, unix seconds; zero when it sent nothing finite.
    pub timestamp: f64,
    pub message_id: String,
    pub in_reply_to: Option<String>,
    pub kind: PeerKind,
    pub via: PeerVia,
    /// The conversation this message belongs to; `thread()` falls back to its own id.
    #[serde(default)]
    pub thread: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disposition: Option<Disposition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after: Option<u32>,
    #[serde(default)]
    pub parts: Vec<Part>,
    /// Parts the sender attached that did not survive admission or staging.
    #[serde(default)]
    pub dropped_parts: u32,
}

/// `PeerMessage` before sanitising: what a codec read off the wire.
pub(crate) struct RawPeerMessage {
    pub source_identity: String,
    pub source_destination: String,
    pub destination: String,
    pub title: Option<String>,
    pub content: String,
    pub fields: Option<serde_json::Value>,
    pub timestamp: f64,
    pub message_id: String,
    pub in_reply_to: Option<String>,
    pub kind: PeerKind,
    pub via: PeerVia,
    pub thread: Option<String>,
    pub disposition: Option<Disposition>,
    pub retry_after: Option<u32>,
    pub parts: Vec<RawPart>,
    /// Parts the codec could not read at all: a `parts` that was not a list counts one.
    pub dropped_parts: u32,
}

/// The clock a message reads with when its sender sent nothing finite.
const ABSENT_CLOCK: f64 = 0.0;

/// Who sent a message, where it arrived, by which route, and the sender's clock.
struct Arrival {
    source_identity: String,
    source_destination: String,
    destination: String,
    /// `None` reads as `ABSENT_CLOCK`.
    sent_at: Option<f64>,
    via: PeerVia,
}

/// What either decoder read from the body, minus the route's own keys.
struct DecodedBody {
    kind: PeerKind,
    id: String,
    in_reply_to: Option<String>,
    title: Option<String>,
    content: String,
    fields: Option<serde_json::Value>,
    thread: Option<String>,
    disposition: Option<Disposition>,
    retry_after: Option<u32>,
    parts: Vec<RawPart>,
    dropped_parts: u32,
}

impl From<PeerBody> for DecodedBody {
    /// The body's `timestamp` is the caller's to put in `Arrival::sent_at`.
    fn from(
        PeerBody {
            kind,
            id,
            in_reply_to,
            title,
            content,
            fields,
            timestamp: _,
            thread,
            disposition,
            retry_after,
            parts,
            dropped_parts,
        }: PeerBody,
    ) -> Self {
        Self {
            kind,
            id,
            in_reply_to,
            title,
            content,
            fields,
            thread,
            disposition,
            retry_after,
            parts,
            dropped_parts,
        }
    }
}

impl From<LxmfPeer> for DecodedBody {
    fn from(
        LxmfPeer {
            name_hash: _,
            kind,
            id,
            in_reply_to,
            title,
            content,
            fields,
            thread,
            disposition,
            retry_after,
            parts,
            dropped_parts,
        }: LxmfPeer,
    ) -> Self {
        Self {
            kind,
            id,
            in_reply_to,
            title,
            content,
            fields,
            thread,
            disposition,
            retry_after,
            parts,
            dropped_parts,
        }
    }
}

impl RawPeerMessage {
    fn arrived(arrival: Arrival, body: DecodedBody) -> Self {
        Self {
            source_identity: arrival.source_identity,
            source_destination: arrival.source_destination,
            destination: arrival.destination,
            title: body.title,
            content: body.content,
            fields: body.fields,
            timestamp: arrival.sent_at.unwrap_or(ABSENT_CLOCK),
            message_id: body.id,
            in_reply_to: body.in_reply_to,
            kind: body.kind,
            via: arrival.via,
            thread: body.thread,
            disposition: body.disposition,
            retry_after: body.retry_after,
            parts: body.parts,
            dropped_parts: body.dropped_parts,
        }
    }
}

impl PeerMessage {
    /// The one place peer text is cleaned: title, content and ids are capped and stripped
    /// of escapes and invisible characters, and `fields` loses every string leaf's
    /// escapes too or is dropped whole when it nests or weighs more than the caps allow.
    /// Parts are admitted under the default limits with nowhere to stage an inline file.
    pub(crate) fn new(raw: RawPeerMessage) -> Self {
        Self::new_with(raw, &PartLimits::default(), None)
    }

    /// `new` with the node's part limits and its staging inbox: an inline file is written
    /// there and kept as its path, dropped and counted when there is no inbox or the write
    /// fails. Runs on a blocking thread on the request path, since it touches the disk.
    /// The caps measure `raw` as this node's own encoder would send it.
    pub(crate) fn new_with(
        mut raw: RawPeerMessage,
        limits: &PartLimits,
        staging: Option<&InboxStaging>,
    ) -> Self {
        let fields_len = raw.fields.as_ref().map_or(0, emitted_fields_len);
        let fields = kept_fields(raw.fields.take(), fields_len);
        let parts_wire = PartsWire::of_emitted(&raw.parts);
        Self::new_with_fields(raw, fields, &parts_wire, limits, staging)
    }

    /// `new_with` for a receive path that has already judged `fields` to judge a farewell
    /// on them, with the parts' extents as received; `raw.fields` is ignored.
    pub(crate) fn new_with_fields(
        raw: RawPeerMessage,
        fields: Option<serde_json::Value>,
        parts_wire: &PartsWire,
        limits: &PartLimits,
        staging: Option<&InboxStaging>,
    ) -> Self {
        let (admitted, dropped) =
            admit_parts(raw.parts, parts_wire, limits, &raw.source_destination);
        let mut dropped_parts = raw.dropped_parts.saturating_add(dropped);
        let mut parts = Vec::with_capacity(admitted.len());
        for part in admitted {
            match keep_part(part, &raw.source_destination, staging) {
                Some(part) => parts.push(part),
                None => dropped_parts += 1,
            }
        }
        Self {
            source_identity: raw.source_identity,
            source_destination: raw.source_destination,
            destination: raw.destination,
            title: raw
                .title
                .as_deref()
                .and_then(|title| display_text(title, PEER_TITLE_MAX_CHARS)),
            content: display_text(&raw.content, PEER_CONTENT_MAX_CHARS).unwrap_or_default(),
            fields,
            timestamp: if raw.timestamp.is_finite() {
                raw.timestamp
            } else {
                ABSENT_CLOCK
            },
            message_id: display_text(&raw.message_id, PEER_ID_MAX_CHARS).unwrap_or_default(),
            in_reply_to: raw
                .in_reply_to
                .as_deref()
                .and_then(|id| display_text(id, PEER_ID_MAX_CHARS)),
            kind: raw.kind,
            via: raw.via,
            thread: raw
                .thread
                .as_deref()
                .and_then(|id| display_text(id, PEER_ID_MAX_CHARS)),
            disposition: raw.disposition,
            retry_after: raw.retry_after,
            parts,
            dropped_parts,
        }
    }

    pub(crate) fn thread(&self) -> &str {
        self.thread.as_deref().unwrap_or(&self.message_id)
    }

    /// `Answered` unless the reply said otherwise; a non-reply never carries one.
    pub(crate) fn disposition(&self) -> Disposition {
        self.disposition.unwrap_or_default()
    }

    /// `"<user> / <session> says|asks|replies|announces: <words>"`, one terminal line,
    /// with `(full text: .mesh messaging inbox)` after it when the words were cut. The
    /// name is cleaned again here since a name a peer advertised is peer text too;
    /// without one the sender is named by the short hash of its session. The name and the
    /// words are the peer's runs; the rest is frame.
    pub(crate) fn summary_line(&self, display_name: Option<&str>) -> NoticeText {
        self.summary_line_with_tail(display_name, "")
    }

    /// `summary_line` with `tail` between the words and the pointer, so a line that goes
    /// on after the summary still names `.mesh inbox` once and last.
    pub(crate) fn summary_line_with_tail(
        &self,
        display_name: Option<&str>,
        tail: &str,
    ) -> NoticeText {
        let who = match display_name.and_then(|name| display_text(name, WHO_MAX_CHARS)) {
            Some(name) => NoticeText::default().peer(name),
            None => NoticeText::default().frame(short(&self.source_destination)),
        };
        let words = self.capped_words(PEER_LINE_MAX_CHARS);
        let pointer = if words.cut {
            format!(" {INBOX_FULL_TEXT_POINTER}")
        } else {
            String::new()
        };
        who.frame(format!(" {}: ", self.kind.verb()))
            .peer(words.text)
            .frame(format!("{tail}{pointer}"))
    }

    /// The words an idle line shows for this message, cut for `budget` characters: the
    /// content, else the title, else `(no text)`.
    pub(crate) fn capped_words(&self, budget: usize) -> CappedText {
        let words = if self.content.is_empty() {
            self.title.as_deref().unwrap_or("(no text)")
        } else {
            &self.content
        };
        capped_peer_text(words, budget).unwrap_or_default()
    }
}

#[cfg(test)]
impl RawPeerMessage {
    /// A direct message from the `cd` identity's `ab` instance to `01`, every value one
    /// `PeerMessage::new` keeps as it is.
    pub(crate) fn fixture() -> Self {
        Self {
            source_identity: "cd".repeat(16),
            source_destination: "ab".repeat(16),
            destination: "01".repeat(16),
            title: None,
            content: String::new(),
            fields: None,
            timestamp: 1_700_000_000.0,
            message_id: "m1".repeat(16),
            in_reply_to: None,
            kind: PeerKind::Message,
            via: PeerVia::Direct,
            thread: None,
            disposition: None,
            retry_after: None,
            parts: Vec::new(),
            dropped_parts: 0,
        }
    }
}

#[cfg(test)]
impl PeerMessage {
    /// `RawPeerMessage::fixture` as it lands; the setters write fields as they are,
    /// past the sanitiser.
    pub(crate) fn fixture() -> Self {
        Self::new(RawPeerMessage::fixture())
    }

    pub(crate) fn with_source_identity(mut self, source_identity: impl Into<String>) -> Self {
        self.source_identity = source_identity.into();
        self
    }

    pub(crate) fn with_source_destination(mut self, source_destination: impl Into<String>) -> Self {
        self.source_destination = source_destination.into();
        self
    }

    pub(crate) fn with_destination(mut self, destination: impl Into<String>) -> Self {
        self.destination = destination.into();
        self
    }

    pub(crate) fn with_content(mut self, content: impl Into<String>) -> Self {
        self.content = content.into();
        self
    }

    pub(crate) fn with_timestamp(mut self, timestamp: f64) -> Self {
        self.timestamp = timestamp;
        self
    }

    pub(crate) fn with_message_id(mut self, message_id: impl Into<String>) -> Self {
        self.message_id = message_id.into();
        self
    }

    pub(crate) fn with_in_reply_to(mut self, in_reply_to: Option<String>) -> Self {
        self.in_reply_to = in_reply_to;
        self
    }

    pub(crate) fn with_kind(mut self, kind: PeerKind) -> Self {
        self.kind = kind;
        self
    }

    #[cfg(unix)]
    pub(crate) fn with_via(mut self, via: PeerVia) -> Self {
        self.via = via;
        self
    }

    pub(crate) fn with_thread(mut self, thread: Option<String>) -> Self {
        self.thread = thread;
        self
    }

    #[cfg(unix)]
    pub(crate) fn with_disposition(mut self, disposition: Option<Disposition>) -> Self {
        self.disposition = disposition;
        self
    }

    pub(crate) fn with_parts(mut self, parts: Vec<Part>) -> Self {
        self.parts = parts;
        self
    }
}

/// `fields` as this node will keep or send it: every string cleaned, every object key
/// cleaned, refused when it nests past `PEER_FIELDS_MAX_DEPTH`. Its size is judged apart,
/// by `fields_fit`, on the bytes that carried it.
fn clean_fields(fields: serde_json::Value) -> Result<serde_json::Value, &'static str> {
    clean_json(fields, 1).ok_or("the fields nest too deeply")
}

/// Whether a `fields` or `data` value that took `len` bytes of msgpack fits its cap.
fn fields_fit(len: usize) -> bool {
    len <= PEER_FIELDS_MAX_BYTES
}

/// The fields a receiver keeps: cleaned, or dropped when they took more than the cap as
/// received (`len`) or nest too deeply.
pub(crate) fn kept_fields(
    fields: Option<serde_json::Value>,
    len: usize,
) -> Option<serde_json::Value> {
    fields
        .filter(|_| fields_fit(len))
        .and_then(|fields| clean_fields(fields).ok())
}

/// The msgpack size of `fields` as `encode_tail_into` sends it.
pub(crate) fn emitted_fields_len(fields: &serde_json::Value) -> usize {
    packed_len(&rmpv_from_json(fields))
}

fn clean_json(value: serde_json::Value, depth: usize) -> Option<serde_json::Value> {
    if depth > PEER_FIELDS_MAX_DEPTH {
        return None;
    }
    Some(match value {
        serde_json::Value::String(text) => serde_json::Value::String(
            display_text(&text, PEER_FIELDS_MAX_BYTES).unwrap_or_default(),
        ),
        serde_json::Value::Array(items) => serde_json::Value::Array(
            items
                .into_iter()
                .map(|item| clean_json(item, depth + 1))
                .collect::<Option<Vec<_>>>()?,
        ),
        serde_json::Value::Object(entries) => serde_json::Value::Object(
            entries
                .into_iter()
                .map(|(key, value)| {
                    Some((
                        display_text(&key, PEER_FIELDS_MAX_BYTES).unwrap_or_default(),
                        clean_json(value, depth + 1)?,
                    ))
                })
                .collect::<Option<serde_json::Map<_, _>>>()?,
        ),
        other => other,
    })
}

/// A msgpack value as JSON, or `None` past `PEER_FIELDS_MAX_DEPTH`, so a peer cannot make
/// this node recurse to its heart's content. Binary becomes lower-hex, extensions become
/// null, and a non-string map key is rendered as msgpack prints it.
fn json_from_rmpv(value: &Value, depth: usize) -> Option<serde_json::Value> {
    if depth > PEER_FIELDS_MAX_DEPTH {
        return None;
    }
    Some(match value {
        Value::Nil | Value::Ext(..) => serde_json::Value::Null,
        Value::Boolean(flag) => serde_json::Value::Bool(*flag),
        Value::Integer(int) => match (int.as_i64(), int.as_u64()) {
            (Some(signed), _) => serde_json::Value::from(signed),
            (None, Some(unsigned)) => serde_json::Value::from(unsigned),
            (None, None) => serde_json::Value::Null,
        },
        Value::F32(float) => serde_json::Number::from_f64(f64::from(*float))
            .map_or(serde_json::Value::Null, serde_json::Value::Number),
        Value::F64(float) => serde_json::Number::from_f64(*float)
            .map_or(serde_json::Value::Null, serde_json::Value::Number),
        Value::String(text) => {
            serde_json::Value::String(String::from_utf8_lossy(text.as_bytes()).into_owned())
        }
        Value::Binary(bytes) => serde_json::Value::String(hex_lower(bytes)),
        Value::Array(items) => serde_json::Value::Array(
            items
                .iter()
                .map(|item| json_from_rmpv(item, depth + 1))
                .collect::<Option<Vec<_>>>()?,
        ),
        Value::Map(entries) => serde_json::Value::Object(
            entries
                .iter()
                .map(|(key, value)| {
                    let key = match key {
                        Value::String(text) => {
                            String::from_utf8_lossy(text.as_bytes()).into_owned()
                        }
                        other => other.to_string(),
                    };
                    Some((key, json_from_rmpv(value, depth + 1)?))
                })
                .collect::<Option<serde_json::Map<_, _>>>()?,
        ),
    })
}

fn rmpv_from_json(value: &serde_json::Value) -> Value {
    match value {
        serde_json::Value::Null => Value::Nil,
        serde_json::Value::Bool(flag) => Value::from(*flag),
        serde_json::Value::Number(number) => number
            .as_i64()
            .map(Value::from)
            .or_else(|| number.as_u64().map(Value::from))
            .or_else(|| number.as_f64().map(Value::from))
            .unwrap_or(Value::Nil),
        serde_json::Value::String(text) => Value::from(text.as_str()),
        serde_json::Value::Array(items) => Value::Array(items.iter().map(rmpv_from_json).collect()),
        serde_json::Value::Object(entries) => Value::Map(
            entries
                .iter()
                .map(|(key, value)| (Value::from(key.as_str()), rmpv_from_json(value)))
                .collect(),
        ),
    }
}

/// The msgpack size of `value`. The only error source is the writer, and a `Vec` never
/// fails to grow; should it, the value reads as past every cap.
pub(crate) fn packed_len(value: &Value) -> usize {
    let mut packed = Vec::new();
    match rmpv::encode::write_value(&mut packed, value) {
        Ok(()) => packed.len(),
        Err(_) => usize::MAX,
    }
}

/// `value` as msgpack. The only error source is the writer, and a `Vec` never fails to
/// grow, so nothing is lost by ignoring it.
fn encoded(value: &Value) -> Vec<u8> {
    let mut packed = Vec::new();
    let _ = rmpv::encode::write_value(&mut packed, value);
    packed
}

/// The extent a walk found, or `value` encoded once where there were no received bytes to
/// walk: a message built in memory rather than read off the wire. Over bytes the decoder
/// read the walk always finds the extent, so a received element is never re-encoded.
fn found_or_encoded(found: Option<&[u8]>, value: impl FnOnce() -> Value) -> Cow<'_, [u8]> {
    found.map_or_else(|| Cow::Owned(encoded(&value())), Cow::Borrowed)
}

/// One part's sizes as its sender encoded it: the element and a `data` part's `data`
/// value, headers included, and an inline file's payload length, which is what the inline
/// total counts; its bin header counts toward `MAX_PARTS_BYTES` with the element. Each is
/// 0 where the part has none.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct PartSizes {
    pub data: usize,
    pub inline: u64,
    pub element: usize,
}

impl PartSizes {
    /// The extents of `part` inside `raw`, the element it was read from.
    fn read(part: &RawPart, raw: &[u8]) -> Self {
        let extent = |key| map_get(raw, key, Dupes::FirstWins).map_or(0, <[u8]>::len);
        Self {
            data: match part {
                RawPart::Data { .. } => extent("data"),
                _ => 0,
            },
            inline: match part {
                RawPart::File {
                    bytes: Some(bytes), ..
                } => u64::try_from(bytes.len()).unwrap_or(u64::MAX),
                _ => 0,
            },
            element: raw.len(),
        }
    }
}

/// The `parts` array as its sender encoded it: the array header's length and the
/// `PartSizes` of each part read from it, in step with those parts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PartsWire {
    pub header: usize,
    pub sizes: Vec<PartSizes>,
}

impl PartsWire {
    /// The extents of `parts` in the bytes `encode_parts` emits for them.
    pub(crate) fn of_emitted(parts: &[RawPart]) -> Self {
        let raw = encoded(&encode_parts(parts));
        let items = array_items(&raw, usize::MAX).unwrap_or_default();
        Self {
            header: header_len(&raw).unwrap_or_default(),
            sizes: parts
                .iter()
                .zip(items)
                .map(|(part, item)| PartSizes::read(part, item))
                .collect(),
        }
    }

    /// The array's size with exactly the parts `sizes` holds in it.
    fn encoded_len(&self) -> usize {
        self.sizes
            .iter()
            .fold(self.header, |len, sizes| len.saturating_add(sizes.element))
    }
}

/// The extents the caps are judged on: `fields` (0 when absent) and the `parts` array.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct WireSizes {
    pub fields: usize,
    pub parts: PartsWire,
}

/// `parts` as both routes carry it: a list of string-keyed maps, each with a `type`. A
/// file carries `sha256` as 32 binary bytes and either `bytes` (inline) or `ref: {path}`.
pub(crate) fn encode_parts(parts: &[RawPart]) -> Value {
    Value::Array(
        parts
            .iter()
            .map(|part| {
                Value::Map(match part {
                    RawPart::Text { text } => vec![
                        (Value::from("type"), Value::from("text")),
                        (Value::from("text"), Value::from(text.as_str())),
                    ],
                    RawPart::Data { data } => vec![
                        (Value::from("type"), Value::from("data")),
                        (Value::from("data"), rmpv_from_json(data)),
                    ],
                    RawPart::File {
                        name,
                        size,
                        sha256,
                        bytes,
                        reference,
                    } => {
                        let mut entries = vec![
                            (Value::from("type"), Value::from("file")),
                            (Value::from("name"), Value::from(name.as_str())),
                            (Value::from("size"), Value::from(*size)),
                            (Value::from("sha256"), Value::Binary(sha256.to_vec())),
                        ];
                        if let Some(bytes) = bytes {
                            entries.push((Value::from("bytes"), Value::Binary(bytes.clone())));
                        }
                        if let Some(path) = reference {
                            entries.push((
                                Value::from("ref"),
                                Value::Map(vec![(Value::from("path"), Value::from(path.as_str()))]),
                            ));
                        }
                        entries
                    }
                })
            })
            .collect(),
    )
}

/// Reads `parts`: the parts read, and how many were lost to the shape. A value that is
/// not a list reads as no parts with one dropped. The cap counts the list as it arrived:
/// every element past the first `MAX_PARTS` is dropped and counted, whatever it holds.
/// Within them, an element that is not a map or names no known `type` is skipped, so a
/// part this build does not know never costs the message its words; one of a known type
/// whose fields do not decode is dropped and counted, since the sender meant it and the
/// receiver can tell.
/// The extents of each part read are taken from `raw`, the bytes `value` was decoded
/// from.
fn decode_parts(value: &Value, raw: &[u8]) -> (Vec<RawPart>, PartsWire, u32) {
    let Some(items) = value.as_array() else {
        return (Vec::new(), PartsWire::default(), 1);
    };
    let raw_items = array_items(raw, MAX_PARTS).unwrap_or_default();
    let mut parts = Vec::new();
    let mut wire = PartsWire {
        header: header_len(raw).unwrap_or_default(),
        sizes: Vec::new(),
    };
    let mut dropped = u32::try_from(items.len().saturating_sub(MAX_PARTS)).unwrap_or(u32::MAX);
    for (index, item) in items.iter().take(MAX_PARTS).enumerate() {
        let Some(part) = MapReader::of(item, Dupes::FirstWins) else {
            continue;
        };
        let Some(kind) = part.str_lossy("type").and_then(Result::ok) else {
            continue;
        };
        match decode_part(&kind, part) {
            Some(Some(part)) => {
                let element = found_or_encoded(raw_items.get(index).copied(), || item.clone());
                wire.sizes.push(PartSizes::read(&part, &element));
                parts.push(part);
            }
            Some(None) => dropped = dropped.saturating_add(1),
            None => {}
        }
    }
    (parts, wire, dropped)
}

/// `None` for a `type` this build does not know; `Some(None)` for a known type whose
/// fields do not decode.
fn decode_part(kind: &str, part: MapReader<'_>) -> Option<Option<RawPart>> {
    Some(match kind {
        "text" => part
            .str_lossy("text")
            .and_then(Result::ok)
            .map(|text| RawPart::Text { text }),
        // A `data` part's nil is its JSON null, not an absent value.
        "data" => part
            .raw_or_nil("data")
            .and_then(|data| json_from_rmpv(data, 1))
            .map(|data| RawPart::Data { data }),
        "file" => decode_file_part(part),
        _ => return None,
    })
}

fn decode_file_part(part: MapReader<'_>) -> Option<RawPart> {
    let name = part.str_lossy("name").and_then(Result::ok)?;
    let size = part.u64("size").and_then(Result::ok)?;
    let sha256 = part.bin_exact::<32>("sha256").and_then(Result::ok)?;
    let bytes = match part.bin("bytes") {
        None => None,
        Some(Ok(bytes)) => Some(bytes.to_vec()),
        Some(Err(_)) => return None,
    };
    let reference = match part.map("ref") {
        None => None,
        Some(Ok(reference)) => Some(reference.str_lossy("path").and_then(Result::ok)?),
        Some(Err(_)) => return None,
    };
    if bytes.is_some() == reference.is_some() {
        return None;
    }
    Some(RawPart::File {
        name,
        size,
        sha256,
        bytes,
        reference,
    })
}

/// The rule `part` breaks, if any, given its extents as sent and the inline bytes
/// already admitted before it. The sender refuses on the first rule; the receiver drops
/// the part and keeps the message. The text names the rule and nothing of the part, so it
/// can be logged.
fn part_violation(
    part: &RawPart,
    sizes: &PartSizes,
    limits: &PartLimits,
    inline_so_far: u64,
) -> Option<&'static str> {
    match part {
        RawPart::Text { text } => {
            (text.chars().count() > PEER_CONTENT_MAX_CHARS).then_some("text part is too long")
        }
        RawPart::Data { data } => (!fields_fit(sizes.data) || clean_fields(data.clone()).is_err())
            .then_some(DATA_PART_RULE),
        RawPart::File {
            name,
            size,
            sha256,
            bytes,
            reference,
        } => {
            if WirePath::parse(name).is_err() {
                return Some("file part name is not a wire path");
            }
            if reference
                .as_deref()
                .is_some_and(|path| WirePath::parse(path).is_err())
            {
                return Some("file part ref is not a wire path");
            }
            let Some(bytes) = bytes else {
                return None;
            };
            if u64::try_from(bytes.len()) != Ok(*size) {
                return Some("file part size does not match its bytes");
            }
            if *size > limits.inline_max_bytes {
                return Some("file part is over the inline cap");
            }
            if inline_so_far.saturating_add(sizes.inline) > MAX_INLINE_FILE_TOTAL {
                return Some("file parts are over the per-message inline total");
            }
            if Sha256::digest(bytes).as_slice() != sha256 {
                return Some(SHA256_MISMATCH);
            }
            None
        }
    }
}

/// The receiver's admission: the parts that pass, in order, and how many did not. A part
/// past `MAX_PARTS` or breaking a rule goes; then parts go from the tail until the list's
/// header and the kept parts, at their sizes as received, fit `MAX_PARTS_BYTES`. A hash
/// mismatch is noted once per message.
pub(crate) fn admit_parts(
    parts: Vec<RawPart>,
    wire: &PartsWire,
    limits: &PartLimits,
    source_destination: &str,
) -> (Vec<RawPart>, u32) {
    debug_assert_eq!(parts.len(), wire.sizes.len());
    let mut admitted = Vec::new();
    let mut kept = PartsWire {
        header: wire.header,
        sizes: Vec::new(),
    };
    let mut dropped = 0u32;
    let mut inline_so_far = 0u64;
    let mut hash_mismatch = false;
    for (index, (part, sizes)) in parts.into_iter().zip(&wire.sizes).enumerate() {
        if index >= MAX_PARTS {
            dropped += 1;
            continue;
        }
        match part_violation(&part, sizes, limits, inline_so_far) {
            Some(rule) => {
                hash_mismatch |= rule == SHA256_MISMATCH;
                dropped += 1;
            }
            None => {
                inline_so_far = inline_so_far.saturating_add(sizes.inline);
                admitted.push(part);
                kept.sizes.push(*sizes);
            }
        }
    }
    if hash_mismatch {
        debug!(
            "Mesh message part from instance {} dropped: {SHA256_MISMATCH}",
            short(source_destination)
        );
    }
    while !admitted.is_empty() && kept.encoded_len() > MAX_PARTS_BYTES {
        admitted.pop();
        kept.sizes.pop();
        dropped += 1;
    }
    (admitted, dropped)
}

/// `part` as the receiver would keep it, so the sender's caps measure what travels: text
/// cleaned, data cleaned. Text that cleans to nothing is refused rather than sent for the
/// receiver to drop.
fn normalise_part(part: RawPart) -> Result<RawPart, &'static str> {
    Ok(match part {
        RawPart::Text { text } => RawPart::Text {
            text: display_text(&text, usize::MAX).ok_or("text part is blank")?,
        },
        RawPart::Data { data } => RawPart::Data {
            data: clean_fields(data).map_err(|_| DATA_PART_RULE)?,
        },
        file @ RawPart::File { .. } => file,
    })
}

/// An admitted part as the message keeps it, or `None` for one nothing can be kept of:
/// text that cleans to nothing, or inline bytes with no inbox to land in.
fn keep_part(
    part: RawPart,
    source_destination: &str,
    staging: Option<&InboxStaging>,
) -> Option<Part> {
    match part {
        RawPart::Text { text } => {
            display_text(&text, PEER_CONTENT_MAX_CHARS).map(|text| Part::Text { text })
        }
        RawPart::Data { data } => clean_fields(data).ok().map(|data| Part::Data { data }),
        RawPart::File {
            name,
            size,
            sha256,
            bytes: None,
            reference,
        } => Some(Part::File {
            name,
            size,
            sha256: hex_lower(&sha256),
            staged: None,
            reference,
        }),
        RawPart::File {
            name,
            size,
            sha256,
            bytes: Some(bytes),
            reference: _,
        } => {
            let Some(staging) = staging else {
                debug!("Mesh file part dropped: no staging inbox is attached");
                return None;
            };
            let rel = WirePath::parse(&name).ok()?;
            match staging.stage(source_destination, &rel, &sha256, &bytes) {
                Ok(staged) => Some(Part::File {
                    name,
                    size,
                    sha256: hex_lower(&sha256),
                    staged: Some(staged),
                    reference: None,
                }),
                Err(err) => {
                    warn!(
                        "Mesh file part from instance {} dropped: {}",
                        short(source_destination),
                        redact_hashes(&err.to_string())
                    );
                    None
                }
            }
        }
    }
}

/// A message this node sends. `new` cleans the text as the receiver will and refuses
/// what is still over a cap, so the sender is told rather than having its words cut.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct OutboundPeer {
    pub kind: PeerKind,
    pub id: String,
    pub in_reply_to: Option<String>,
    pub title: Option<String>,
    pub content: String,
    pub fields: Option<serde_json::Value>,
    pub parts: Vec<RawPart>,
    pub thread: Option<String>,
    /// Sent only on a reply.
    pub disposition: Option<Disposition>,
    /// Sent only beside a disposition.
    pub retry_after: Option<u32>,
}

impl OutboundPeer {
    pub(crate) fn new(
        kind: PeerKind,
        content: &str,
        title: Option<&str>,
        in_reply_to: Option<&str>,
        fields: Option<serde_json::Value>,
    ) -> Result<Self, SendError> {
        Self::with_parts(
            kind,
            content,
            title,
            in_reply_to,
            fields,
            Vec::new(),
            &PartLimits::default(),
        )
    }

    /// `new` with `parts`, refused whole on the first rule any part breaks: the receiver
    /// would drop that part, and the sender is better told than silently trimmed. Every
    /// byte cap measures the bytes this message is sent as.
    pub(crate) fn with_parts(
        kind: PeerKind,
        content: &str,
        title: Option<&str>,
        in_reply_to: Option<&str>,
        fields: Option<serde_json::Value>,
        parts: Vec<RawPart>,
        limits: &PartLimits,
    ) -> Result<Self, SendError> {
        let content = display_text(content, usize::MAX).unwrap_or_default();
        let chars = content.chars().count();
        if chars > PEER_CONTENT_MAX_CHARS {
            return Err(SendError::ContentTooLong {
                chars,
                max: PEER_CONTENT_MAX_CHARS,
            });
        }
        let title = title.and_then(|title| display_text(title, usize::MAX));
        if let Some(title) = &title {
            let chars = title.chars().count();
            if chars > PEER_TITLE_MAX_CHARS {
                return Err(SendError::TitleTooLong {
                    chars,
                    max: PEER_TITLE_MAX_CHARS,
                });
            }
        }
        let in_reply_to = in_reply_to.and_then(|id| display_text(id, usize::MAX));
        if in_reply_to.as_deref().is_some_and(|id| !is_wire_id(id)) {
            return Err(SendError::InvalidFields("in_reply_to is not a message id"));
        }
        let fields = fields
            .map(clean_fields)
            .transpose()
            .map_err(SendError::InvalidFields)?;
        if fields
            .as_ref()
            .is_some_and(|fields| !fields_fit(emitted_fields_len(fields)))
        {
            return Err(SendError::InvalidFields(
                "the fields are too large once serialised",
            ));
        }
        if parts.len() > MAX_PARTS {
            return Err(SendError::InvalidParts("too many parts"));
        }
        let parts = parts
            .into_iter()
            .map(normalise_part)
            .collect::<Result<Vec<_>, _>>()
            .map_err(SendError::InvalidParts)?;
        let wire = PartsWire::of_emitted(&parts);
        let mut inline_so_far = 0u64;
        for (part, sizes) in parts.iter().zip(&wire.sizes) {
            if let Some(rule) = part_violation(part, sizes, limits, inline_so_far) {
                return Err(SendError::InvalidParts(rule));
            }
            inline_so_far = inline_so_far.saturating_add(sizes.inline);
        }
        if wire.encoded_len() > MAX_PARTS_BYTES {
            return Err(SendError::InvalidParts("parts are too large once encoded"));
        }
        Ok(Self {
            kind,
            id: uuid::Uuid::new_v4().simple().to_string(),
            in_reply_to,
            title,
            content,
            fields,
            parts,
            thread: None,
            disposition: None,
            retry_after: None,
        })
    }

    /// Names the conversation; `None` leaves the receiver to infer it (a root message is
    /// its own thread, a reply inherits the answered message's).
    pub(crate) fn with_thread(mut self, thread: Option<String>) -> Result<Self, SendError> {
        let thread = thread.and_then(|id| display_text(&id, usize::MAX));
        if thread.as_deref().is_some_and(|id| !is_wire_id(id)) {
            return Err(SendError::InvalidFields("thread is not a message id"));
        }
        self.thread = thread;
        Ok(self)
    }

    /// What this reply says about its question; the wire carries it on a reply only.
    pub(crate) fn with_disposition(
        mut self,
        disposition: Disposition,
        retry_after: Option<u32>,
    ) -> Self {
        self.disposition = Some(disposition);
        self.retry_after = retry_after;
        self
    }
}

/// The `/message` request body: a string-keyed map with `v`, `kind`, `id`, `content`, `ts`
/// and, when set, `in_reply_to`, `thread`, `title`, `fields`, a reply's `disposition` and
/// `retry_after`, and `parts`.
pub(crate) fn to_request_body(message: &OutboundPeer, timestamp: f64) -> Value {
    let core = PeerCore::of(message);
    let mut entries = vec![(Value::from("v"), Value::from(PEER_WIRE_VERSION))];
    core.encode_head_into(&mut entries);
    if let Some(title) = &message.title {
        entries.push((Value::from("title"), Value::from(title.as_str())));
    }
    entries.push((
        Value::from("content"),
        Value::from(message.content.as_str()),
    ));
    core.encode_tail_into(&mut entries);
    entries.push((Value::from("ts"), Value::F64(timestamp)));
    Value::Map(entries)
}

/// The keys both routes send for an `OutboundPeer`, split where each route puts its own.
struct PeerCore<'a> {
    kind: PeerKind,
    id: &'a str,
    in_reply_to: Option<&'a str>,
    thread: Option<&'a str>,
    fields: Option<&'a serde_json::Value>,
    disposition: Option<Disposition>,
    retry_after: Option<u32>,
    parts: &'a [RawPart],
}

impl<'a> PeerCore<'a> {
    fn of(message: &'a OutboundPeer) -> Self {
        Self {
            kind: message.kind,
            id: &message.id,
            in_reply_to: message.in_reply_to.as_deref(),
            thread: message.thread.as_deref(),
            fields: message.fields.as_ref(),
            disposition: message.disposition,
            retry_after: message.retry_after,
            parts: &message.parts,
        }
    }

    fn encode_head_into(&self, entries: &mut Vec<(Value, Value)>) {
        entries.push((Value::from("kind"), Value::from(self.kind.wire_name())));
        entries.push((Value::from("id"), Value::from(self.id)));
        if let Some(in_reply_to) = self.in_reply_to {
            entries.push((Value::from("in_reply_to"), Value::from(in_reply_to)));
        }
        if let Some(thread) = self.thread {
            entries.push((Value::from("thread"), Value::from(thread)));
        }
    }

    fn encode_tail_into(&self, entries: &mut Vec<(Value, Value)>) {
        if let Some(fields) = self.fields {
            entries.push((Value::from("fields"), rmpv_from_json(fields)));
        }
        if self.kind == PeerKind::Reply
            && let Some(disposition) = self.disposition
        {
            entries.push((
                Value::from("disposition"),
                Value::from(disposition.wire_name()),
            ));
            if let Some(retry_after) = self.retry_after {
                entries.push((Value::from("retry_after"), Value::from(retry_after)));
            }
        }
        if !self.parts.is_empty() {
            entries.push((Value::from("parts"), encode_parts(self.parts)));
        }
    }
}

/// What a well-formed `/message` body carries, still the peer's own text.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PeerBody {
    pub kind: PeerKind,
    pub id: String,
    pub in_reply_to: Option<String>,
    pub title: Option<String>,
    pub content: String,
    pub fields: Option<serde_json::Value>,
    /// The sender's clock in Unix seconds, when it sent a finite number.
    pub timestamp: Option<f64>,
    pub thread: Option<String>,
    pub disposition: Option<Disposition>,
    pub retry_after: Option<u32>,
    pub parts: Vec<RawPart>,
    pub dropped_parts: u32,
}

/// A message id as a peer may send one: non-empty, at most `PEER_ID_MAX_CHARS`, drawn from
/// `[0-9A-Za-z_.:-]`. Our own ids are simple-form uuids; the alphabet leaves room for
/// another scheme while keeping an id out of the text a peer can choose freely, since
/// the id is echoed back in the acknowledgement and named in `in_reply_to`.
pub(crate) fn is_wire_id(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= PEER_ID_MAX_CHARS
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
}

fn kind_of(body: MapReader<'_>) -> Option<PeerKind> {
    body.str_lossy("kind")
        .and_then(Result::ok)
        .and_then(|name| PeerKind::from_wire_name(&name))
}

/// The keys both decoders judge alike: kind, id and in_reply_to.
struct DecodedCore {
    kind: PeerKind,
    id: String,
    in_reply_to: Option<String>,
}

/// Why `DecodedCore::decode` refused a body; each route words it in its own text.
enum CoreRefusal {
    Kind,
    /// Absent, not text, or empty.
    IdMissing,
    /// Too long or outside the id alphabet.
    IdInvalid,
    InReplyTo,
    ReplyWithoutInReplyTo,
}

impl DecodedCore {
    /// Judges kind, then id, then in_reply_to, then that a reply names one, stopping at
    /// the first failure. A bulletin's in_reply_to is dropped only once it has passed.
    fn decode(body: MapReader<'_>) -> Result<Self, CoreRefusal> {
        let kind = kind_of(body).ok_or(CoreRefusal::Kind)?;
        let id = body
            .str_lossy("id")
            .and_then(Result::ok)
            .filter(|id| !id.is_empty())
            .ok_or(CoreRefusal::IdMissing)?;
        if !is_wire_id(&id) {
            return Err(CoreRefusal::IdInvalid);
        }
        let in_reply_to = match body.str_lossy("in_reply_to") {
            None => None,
            Some(Ok(id)) if is_wire_id(&id) => Some(id),
            Some(_) => return Err(CoreRefusal::InReplyTo),
        };
        if kind == PeerKind::Reply && in_reply_to.is_none() {
            return Err(CoreRefusal::ReplyWithoutInReplyTo);
        }
        Ok(Self {
            kind,
            id,
            in_reply_to: in_reply_to.filter(|_| kind != PeerKind::Bulletin),
        })
    }
}

/// The optional keys beside the words, read the same way on both routes.
struct BodyExtras {
    thread: Option<String>,
    disposition: Option<Disposition>,
    retry_after: Option<u32>,
    parts: Vec<RawPart>,
    parts_wire: PartsWire,
    dropped_parts: u32,
}

/// Every key here is optional under `v: 1` and never refuses the body. A `thread` that is
/// not an id reads as absent, so the message is its own thread. A reply always has a
/// disposition, `Answered` when it names none or one this build does not know; nothing
/// else carries one. A `retry_after` is kept only on a reply whose disposition is
/// `Refused` or `BudgetExhausted`. A `parts` that is not a list reads as no parts with one
/// dropped. `raw` is the map `body` was decoded from.
fn body_extras(body: MapReader<'_>, raw: &[u8], kind: PeerKind) -> BodyExtras {
    let thread = body
        .str_lossy("thread")
        .and_then(Result::ok)
        .filter(|id| is_wire_id(id));
    let is_reply = kind == PeerKind::Reply;
    let disposition = is_reply.then(|| {
        body.str_lossy("disposition")
            .and_then(Result::ok)
            .and_then(|name| Disposition::from_wire_name(&name))
            .unwrap_or_default()
    });
    let retry_after = matches!(
        disposition,
        Some(Disposition::Refused | Disposition::BudgetExhausted)
    )
    .then(|| body.u64("retry_after").and_then(Result::ok))
    .flatten()
    .and_then(|secs| u32::try_from(secs).ok());
    let (parts, parts_wire, dropped_parts) = match body.get("parts") {
        None => (Vec::new(), PartsWire::default(), 0),
        Some(value) => decode_parts(
            value,
            &found_or_encoded(map_get(raw, "parts", Dupes::FirstWins), || value.clone()),
        ),
    };
    BodyExtras {
        thread,
        disposition,
        retry_after,
        parts,
        parts_wire,
        dropped_parts,
    }
}

/// The extent of `key`'s value in the map `raw`, or 0 when `value`, what the reader took
/// for it, is absent.
fn extent_of(raw: &[u8], key: &str, value: Option<&Value>) -> usize {
    value.map_or(0, |value| {
        found_or_encoded(map_get(raw, key, Dupes::FirstWins), || value.clone()).len()
    })
}

/// A `/message` body as the transport decoded it, beside the bytes it was decoded from.
pub(crate) struct ReceivedBody<'a> {
    value: &'a Value,
    bytes: Cow<'a, [u8]>,
}

impl<'a> ReceivedBody<'a> {
    /// A body off the wire, with the bytes it arrived as.
    pub(crate) fn received(value: &'a Value, bytes: &'a [u8]) -> Self {
        Self {
            value,
            bytes: Cow::Borrowed(bytes),
        }
    }

    /// `value` encoded once, before anything reads it, for the tests and the fuzz oracle,
    /// which hold no received bytes. A non-minimal encoding is counted at its minimal size.
    #[cfg(test)]
    pub(crate) fn from_value(value: &'a Value) -> Self {
        Self {
            value,
            bytes: Cow::Owned(encoded(value)),
        }
    }
}

/// `from_received_body` over a body encoded once from its decoded value.
#[cfg(test)]
pub(crate) fn from_request_body(body: &Value) -> Result<PeerBody, &'static str> {
    from_received_body(&ReceivedBody::from_value(body)).map(|(body, _)| body)
}

/// Reads a `/message` body, with the extents of its `fields` and `parts` in the bytes it
/// arrived as. Anything the sender's own `OutboundPeer::new` would have refused is refused
/// here too: a well-behaved peer never sends it, so it is not worth truncating for.
/// Fields that nest too deeply are dropped and the message kept, and a bulletin's
/// `in_reply_to` is read as absent once it has passed the id check.
pub(crate) fn from_received_body(
    received: &ReceivedBody<'_>,
) -> Result<(PeerBody, WireSizes), &'static str> {
    let raw: &[u8] = &received.bytes;
    let body = MapReader::of(received.value, Dupes::FirstWins).ok_or("the body is not a map")?;
    if body.u64("v").and_then(Result::ok) != Some(PEER_WIRE_VERSION) {
        return Err("v is missing or not the supported version");
    }
    let DecodedCore {
        kind,
        id,
        in_reply_to,
    } = DecodedCore::decode(body).map_err(|refusal| match refusal {
        CoreRefusal::Kind => "kind is missing or unknown",
        CoreRefusal::IdMissing | CoreRefusal::IdInvalid => {
            "id is missing, blank, too long or outside the id alphabet"
        }
        CoreRefusal::InReplyTo => "in_reply_to is not a message id",
        CoreRefusal::ReplyWithoutInReplyTo => REPLY_WITHOUT_IN_REPLY_TO,
    })?;
    let title = match body.str_lossy("title") {
        None => None,
        Some(text) => Some(
            text.ok()
                .filter(|title| title.chars().count() <= PEER_TITLE_MAX_CHARS)
                .ok_or("title is not text or is too long")?,
        ),
    };
    let content = body
        .str_lossy("content")
        .and_then(Result::ok)
        .filter(|content| content.chars().count() <= PEER_CONTENT_MAX_CHARS)
        .ok_or("content is missing, not text or too long")?;
    let fields_value = body.get("fields");
    let fields = match fields_value {
        None => None,
        Some(value @ Value::Map(_)) => json_from_rmpv(value, 1),
        Some(_) => return Err("fields is not a map"),
    };
    let timestamp = body
        .f64("ts")
        .and_then(Result::ok)
        .filter(|ts| ts.is_finite());
    let BodyExtras {
        thread,
        disposition,
        retry_after,
        parts,
        parts_wire,
        dropped_parts,
    } = body_extras(body, raw, kind);
    Ok((
        PeerBody {
            kind,
            id,
            in_reply_to,
            title,
            content,
            fields,
            timestamp,
            thread,
            disposition,
            retry_after,
            parts,
            dropped_parts,
        },
        WireSizes {
            fields: extent_of(raw, "fields", fields_value),
            parts: parts_wire,
        },
    ))
}

/// A peer message as a propagation node stores it: the words as LXMF title and content,
/// the type, routing and this node's origin name in the custom fields. The recipient
/// recomputes the sending destination from that name and the signer's identity, as the
/// dispatcher does for a link request, so a stored message can only ever name one of the
/// sender's own instances.
pub(crate) fn peer_lxmf_message(message: &OutboundPeer, origin: &OriginName) -> OutboundMessage {
    let core = PeerCore::of(message);
    let mut data = Vec::new();
    core.encode_head_into(&mut data);
    data.push((Value::from("name_hash"), Value::Binary(origin.0.to_vec())));
    core.encode_tail_into(&mut data);
    typed_message(
        message
            .title
            .as_ref()
            .map(|title| title.as_bytes().to_vec()),
        message.content.as_bytes().to_vec(),
        PEER_MESSAGE_TYPE,
        data,
    )
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum PeerLxmf {
    NotAPeer,
    /// Typed as a peer message but not laid out as one; never a plain message either.
    Malformed(&'static str),
    Peer(Box<LxmfPeer>),
}

/// What a peer message carries on the store-and-forward route, still the peer's own text.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct LxmfPeer {
    pub name_hash: [u8; NAME_HASH_LEN],
    pub kind: PeerKind,
    pub id: String,
    pub in_reply_to: Option<String>,
    pub title: Option<String>,
    pub content: String,
    pub fields: Option<serde_json::Value>,
    pub thread: Option<String>,
    pub disposition: Option<Disposition>,
    pub retry_after: Option<u32>,
    pub parts: Vec<RawPart>,
    pub dropped_parts: u32,
}

/// `decode_received_peer_lxmf` without the extents.
pub(crate) fn decode_peer_lxmf(message: &InboundMessage) -> PeerLxmf {
    decode_received_peer_lxmf(message).0
}

/// Reads a fetched message as a peer message, with the extents of its `fields` and
/// `parts` in the LXMF fields as received; a message that kept no received bytes has its
/// decoded fields encoded once instead. Text is returned as sent: the recipient cannot
/// refuse a stored message back to its sender, so `PeerMessage::new` caps it rather than
/// dropping the words.
pub(crate) fn decode_received_peer_lxmf(message: &InboundMessage) -> (PeerLxmf, WireSizes) {
    let (name_hash, data) = match decode_typed(message, PEER_MESSAGE_TYPE) {
        Typed::NotThisType => return (PeerLxmf::NotAPeer, WireSizes::default()),
        Typed::Malformed(why) => return (PeerLxmf::Malformed(why), WireSizes::default()),
        Typed::Payload { name_hash, data } => (name_hash, data),
    };
    let lxmf_fields = found_or_encoded(message.raw_fields.as_deref(), || {
        message.fields.clone().unwrap_or(Value::Nil)
    });
    let raw = found_or_encoded(
        map_get_uint(&lxmf_fields, u64::from(FIELD_CUSTOM_DATA)),
        || Value::Map(data.to_vec()),
    );
    let data = MapReader::new(data, Dupes::FirstWins);
    let DecodedCore {
        kind,
        id,
        in_reply_to,
    } = match DecodedCore::decode(data) {
        Ok(core) => core,
        Err(refusal) => {
            let why = match refusal {
                CoreRefusal::Kind => "kind is missing or unknown",
                CoreRefusal::IdMissing => "id is missing or blank",
                CoreRefusal::IdInvalid => {
                    "id is too long or has characters outside the id alphabet"
                }
                CoreRefusal::InReplyTo => "in_reply_to is not a message id",
                CoreRefusal::ReplyWithoutInReplyTo => REPLY_WITHOUT_IN_REPLY_TO,
            };
            return (PeerLxmf::Malformed(why), WireSizes::default());
        }
    };
    let BodyExtras {
        thread,
        disposition,
        retry_after,
        parts,
        parts_wire,
        dropped_parts,
    } = body_extras(data, &raw, kind);
    let bytes_text = |bytes: &Option<Vec<u8>>| {
        bytes
            .as_deref()
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
    };
    let fields = data.get("fields");
    let peer = LxmfPeer {
        name_hash,
        kind,
        id,
        in_reply_to,
        title: bytes_text(&message.title),
        content: bytes_text(&message.content).unwrap_or_default(),
        fields: fields.and_then(|fields| json_from_rmpv(fields, 1)),
        thread,
        disposition,
        retry_after,
        parts,
        dropped_parts,
    };
    let sizes = WireSizes {
        fields: extent_of(&raw, "fields", fields),
        parts: parts_wire,
    };
    (PeerLxmf::Peer(Box::new(peer)), sizes)
}

/// The handler's answer once the message is in the inbox.
pub(crate) fn received_reply(id: &str) -> Value {
    Value::Map(vec![
        (Value::from("received"), Value::from(true)),
        (Value::from("id"), Value::from(id)),
    ])
}

/// `true` only for `received_reply(id)`: an echo, a dispatch error or an acknowledgement
/// of some other id all count as not delivered.
pub(crate) fn is_received_reply(value: &Value, id: &str) -> bool {
    let Some(reply) = MapReader::of(value, Dupes::FirstWins) else {
        return false;
    };
    reply.bool("received").and_then(Result::ok) == Some(true)
        && reply.str("id").and_then(Result::ok) == Some(id)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SendError {
    /// Unknown to the peer table, known but untrusted, denied or blocked: one text for
    /// all four, since telling them apart tells the model nothing it can act on.
    NotTrusted {
        destination: String,
    },
    /// Trusted, but neither the peer table nor the transport holds a key for it, and the
    /// network did not answer this node's path request in time, so there is no description
    /// to link to. Nothing is queued: a propagation node can hold a message only for a
    /// peer whose key is known, and a key arrives only with the peer's announce.
    UnknownDestination {
        destination: String,
        recently_seen: bool,
    },
    /// Unheard, but the trust list could allow it, so the network was asked for it and
    /// no row was filed. Nothing is queued, as for `UnknownDestination`.
    Unheard {
        destination: String,
        miss: FirstContactMiss,
    },
    NotRunning,
    ContentTooLong {
        chars: usize,
        max: usize,
    },
    TitleTooLong {
        chars: usize,
        max: usize,
    },
    InvalidFields(&'static str),
    /// A thread the caller named that this node has neither sent nor received, so it
    /// would author a conversation rather than continue one. Nothing is sent.
    UnknownThread(String),
    /// A part breaks a rule the receiver would drop it for; the text names the rule.
    InvalidParts(&'static str),
    /// The peer answered with a refusal code other than `NoAccess` or `Throttled`;
    /// nothing is stored for a peer that said no.
    Refused(RefusalCode),
    /// The peer answered `Throttled`: it is still busy with a message from this
    /// identity. Nothing is stored; the text names the peer by its short hash.
    Throttled {
        destination: String,
    },
    /// The peer refused (it answered `NoAccess`: this node trusts it, but it has not
    /// trusted this instance) or the link came up and it did not answer while no
    /// propagation node is known to hold the message. Nothing is stored or queued; the
    /// remedy is on the peer's side.
    Declined(PeerDecline),
    /// The direct attempt failed for a reason that is not the peer being unreachable, so
    /// nothing was stored for it.
    Direct(RequestError),
    /// The peer speaks a protocol this Coyote does not, on record from its announce or said
    /// over the link. Nothing is stored: a held copy would meet the same peer.
    IncompatibleVersion {
        destination: String,
        found: Option<u16>,
        min: u16,
        max: u16,
    },
    NoPropagationNode,
    /// The peer said it left `age` ago (as `age_text` reads it), so no link was tried,
    /// and no propagation node is known to hold the message. `who` names it by the
    /// owner's own names or its hashes.
    LeftNoPropagationNode {
        destination: String,
        who: String,
        age: String,
    },
    Propagation(PropagationError),
    /// The peer answered, but not with the acknowledgement for this id.
    NotAcknowledged,
    /// The first link to `destination` (`who` names it, `<user> / <session>`) did not come
    /// up in time, the retry's did and carried the message, and no acknowledgement came
    /// within `after`. It may have arrived, so it was not stored as well.
    MayHaveArrived {
        destination: String,
        who: String,
        after: Duration,
    },
    /// The destination is this session's own, `own`, so nothing was sent.
    OwnSession {
        own: String,
    },
}

/// The refusal of a message, ask or request addressed to this session's own hash, `own`.
pub(crate) fn own_session_refusal(own: &str) -> String {
    format!(
        "{} is this session's own hash; a session cannot message or ask itself.",
        short(own)
    )
}

impl fmt::Display for SendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotTrusted { destination } => write!(
                f,
                "Session {destination} is not trusted for messaging. Trust it first with `.mesh access trust session {destination}`; `.mesh people list` lists the sessions you have heard."
            ),
            Self::UnknownDestination {
                destination,
                recently_seen,
            } => write!(
                f,
                "{}{} Nothing was queued for it: you hold no key for that session yet, and a propagation node can hold a message for it only once its announce has brought the key. Try again after it announces; `.mesh people list` shows when it was last heard.",
                unreachable_head(destination),
                left_mesh_hint_when(*recently_seen)
            ),
            Self::Unheard { destination, miss } => write!(f, "{}", miss.refusal(destination)),
            Self::OwnSession { own } => write!(f, "{}", own_session_refusal(own)),
            Self::NotRunning => write!(
                f,
                "This session left the mesh; run `.mesh on` to join again"
            ),
            Self::ContentTooLong { chars, max } => write!(
                f,
                "The message is {chars} characters, above the {max}-character limit; shorten it and send it again"
            ),
            Self::TitleTooLong { chars, max } => write!(
                f,
                "The title is {chars} characters, above the {max}-character limit; shorten it and send it again"
            ),
            Self::InvalidFields(reason) => write!(
                f,
                "The message fields were refused: {reason}{}",
                fields_remedy(reason)
            ),
            Self::UnknownThread(thread) => write!(
                f,
                "\"{thread}\" is not a thread this session sent or received; another session's conversations stay with that session. Leave `thread` out to start a new conversation."
            ),
            Self::InvalidParts(reason) => write!(
                f,
                "The message parts were refused: {reason} (at most {MAX_PARTS} parts, {MAX_PARTS_BYTES} bytes encoded, {MAX_INLINE_FILE_TOTAL} inline file bytes); fix the part and send it again"
            ),
            Self::Refused(code) => write!(
                f,
                "That session refused the message: {code}. {}",
                refusal_remedy(*code)
            ),
            Self::Throttled { destination } => write!(
                f,
                "{} refused it: it is already answering a message from you (one at a time per user). Try again in a minute.",
                short(destination)
            ),
            Self::Declined(d) => match d.kind() {
                DeclineKind::Refused => write!(f, "{d}"),
                DeclineKind::Silent => write!(
                    f,
                    "{d} Nothing was queued, because no propagation node is known yet to hold the message for it; `.mesh people list` lists the sessions you have heard."
                ),
            },
            Self::Direct(err) => write!(
                f,
                "The message could not be sent: {err}. {}",
                request_remedy(err)
            ),
            Self::IncompatibleVersion {
                destination,
                found,
                min,
                max,
            } => write!(
                f,
                "Session {destination} and this Coyote speak incompatible mesh protocol versions: version {} was refused by the side that supports {min}..={max}. One of the two needs upgrading before they can talk; `.mesh people list` names which.",
                describe_version(*found)
            ),
            Self::NoPropagationNode => write!(
                f,
                "That session is unreachable and no propagation node is known yet to hold the message for it. Run `.mesh people list` to see the sessions you have heard."
            ),
            Self::LeftNoPropagationNode { who, age, .. } => write!(
                f,
                "{who} left {age} and no propagation node is known to hold the message, so it was not sent. It is delivered once a propagation node is heard or that session is back; .mesh people list shows both."
            ),
            Self::Propagation(err) => write!(
                f,
                "That session is unreachable and the message could not be stored: {err}. {}",
                propagation_remedy(err)
            ),
            Self::NotAcknowledged => write!(
                f,
                "That session answered but did not acknowledge the message; it may be running an older Coyote that serves nothing at {MESSAGE_PATH}; ask that session's user to upgrade, then send it again"
            ),
            Self::MayHaveArrived { who, after, .. } => write!(
                f,
                "Sent to {who} but no acknowledgement came within {} s; it may have arrived - .mesh messaging inbox shows a reply",
                after.as_secs_f64().round()
            ),
        }
    }
}

/// The next step after an `InvalidFields` reason, keyed on the reason's own text as the
/// access rules are. The depth and size rules on `fields` share the caps-and-trim tail;
/// the two id rules name where the id to pass is shown. A reason this table does not
/// know carries its own next step already (the tool's `kind` refusals do), so nothing is
/// appended to it.
fn fields_remedy(reason: &str) -> String {
    match reason {
        "the fields nest too deeply" | "the fields are too large once serialised" => format!(
            " (at most {PEER_FIELDS_MAX_DEPTH} levels deep and {PEER_FIELDS_MAX_BYTES} bytes serialised); trim the fields and send it again"
        ),
        "in_reply_to is not a message id" | "thread is not a message id" => {
            "; pass the id exactly as `.mesh messaging inbox` or mesh__check_inbox shows it"
                .to_string()
        }
        _ => String::new(),
    }
}

/// The next step after a propagation failure, by what failed. A link that failed, timed
/// out or closed, a transfer that did not complete, a lost verdict and a throttling node
/// are the node being out of reach for the moment, so a retry is the step. This node
/// stopping or the user cancelling mid-send is not the node's doing and names no wait.
/// The rest would meet the same answer on a plain retry: an envelope over a limit wants
/// a smaller message, a stamp the node refused is mined afresh on the next send, a
/// version or access refusal wants another node or an upgrade, and a packing or key
/// fault is this build's to report.
///
/// The send, knock and access paths all remap `Cancelled` and `Link(Shutdown |
/// NotRunning)` to their own `NotRunning` before wrapping the rest as a propagation
/// failure, so those two rows serve only a caller that wraps without the remap.
pub(crate) fn propagation_remedy(err: &PropagationError) -> &'static str {
    const RETRY: &str =
        "Try again in a minute; `.mesh people list` shows when that session was last heard";
    const ANOTHER_NODE: &str =
        "Try again when another propagation node is heard; `.mesh people list` lists them";
    match err {
        PropagationError::Oversize { .. } => {
            "The limit is the propagation node's; shorten the message or send fewer parts so the envelope fits, then send it again"
        }
        PropagationError::StampCostAboveCeiling { .. } => {
            "This Coyote mines no stamp above that ceiling; send it once that session is heard again (`.mesh people list`), when it goes over the link and needs no stamp"
        }
        PropagationError::Encode(_) => {
            "The message could not be packed by this Coyote, so the propagation node never saw it; report it"
        }
        PropagationError::StampExhausted => {
            "The stamp search gave up, which no attainable cost makes it do; report it"
        }
        PropagationError::ClosedAfterTransfer
        | PropagationError::RejectedByNode(RefusalCode::InvalidStamp) => {
            "The propagation node refused the stamp; sending it again mines a fresh one"
        }
        PropagationError::RejectedByNode(RefusalCode::InvalidKey | RefusalCode::InvalidData) => {
            "The propagation node could not read the envelope, so sending it again meets the same answer; report it"
        }
        PropagationError::RejectedByNode(code)
        | PropagationError::Link(RequestError::Refused(code))
            if code.declines_the_requester() =>
        {
            ANOTHER_NODE
        }
        PropagationError::Link(RequestError::Oversize { .. }) => {
            "Shorten the message or send fewer parts so the frame fits the limit, then send it again"
        }
        PropagationError::Link(RequestError::UnsupportedVersion { .. }) => {
            "One of the two needs upgrading before they can talk; `.mesh people list` names which"
        }
        PropagationError::Link(RequestError::Decode(_)) => ANOTHER_NODE,
        PropagationError::Link(RequestError::Shutdown | RequestError::NotRunning) => {
            "This session left the mesh before the message was stored; run `.mesh on`, then send it again"
        }
        PropagationError::Cancelled => {
            "Cancelled before the propagation node confirmed it, so it may have been stored anyway; send it again only if a second copy is acceptable"
        }
        PropagationError::TransferFailed
        | PropagationError::VerdictLost { .. }
        | PropagationError::RejectedByNode(_)
        | PropagationError::Link(_) => RETRY,
    }
}

impl std::error::Error for SendError {}

impl DeclineLog for SendError {
    fn declined(&self) -> Option<&PeerDecline> {
        match self {
            Self::Declined(d) => Some(d),
            _ => None,
        }
    }

    fn with_decline(&self, decline: PeerDecline) -> Self {
        Self::Declined(decline)
    }
}

impl SendError {
    /// The variant as a stable snake_case token, for hooks and a tool result's `kind`.
    pub(crate) fn class(&self) -> &'static str {
        match self {
            Self::NotTrusted { .. } => "not_trusted",
            Self::UnknownDestination { .. } | Self::Unheard { .. } => "unknown_destination",
            Self::NotRunning => "not_running",
            Self::ContentTooLong { .. } => "content_too_long",
            Self::TitleTooLong { .. } => "title_too_long",
            Self::InvalidFields(_) => "invalid_fields",
            Self::UnknownThread(_) => "unknown_thread",
            Self::InvalidParts(_) => "invalid_parts",
            Self::Refused(_) | Self::Throttled { .. } => "refused",
            Self::Declined(d) => match d.kind() {
                DeclineKind::Refused => "refused",
                DeclineKind::Silent => "no_answer",
            },
            Self::Direct(_) => "direct",
            Self::IncompatibleVersion { .. } => "incompatible_version",
            Self::NoPropagationNode | Self::LeftNoPropagationNode { .. } => "no_propagation_node",
            Self::Propagation(_) => "propagation",
            Self::NotAcknowledged => "not_acknowledged",
            Self::MayHaveArrived { .. } => "may_have_arrived",
            Self::OwnSession { .. } => "own_session",
        }
    }

    /// The destination of a not trusted, unknown or unreachable, or busy failure, or of a
    /// session that left with no propagation node to hold the message, and the words its
    /// text opens on that stand for that session. Every other failure gives `None`, an
    /// incompatible version included, though its text also opens on the session.
    pub(crate) fn session_lead(&self) -> Option<(&str, String)> {
        match self {
            Self::NotTrusted { destination } | Self::UnknownDestination { destination, .. } => {
                Some((destination, format!("Session {destination}")))
            }
            Self::Throttled { destination } => Some((destination, short(destination).to_string())),
            Self::LeftNoPropagationNode {
                destination, who, ..
            } => Some((destination, who.clone())),
            Self::OwnSession { .. } => None,
            _ => None,
        }
    }

    /// The sentence as a log line carries it: the peer is named by its short hash alone.
    pub(crate) fn log_text(&self) -> String {
        match self {
            Self::LeftNoPropagationNode {
                destination, age, ..
            } => Self::LeftNoPropagationNode {
                destination: destination.clone(),
                who: short(destination).to_string(),
                age: age.clone(),
            }
            .to_string(),
            Self::MayHaveArrived {
                destination, after, ..
            } => Self::MayHaveArrived {
                destination: destination.clone(),
                who: short(destination).to_string(),
                after: *after,
            }
            .to_string(),
            other => other.decline_log_text(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SendOutcome {
    pub id: String,
    pub via: PeerVia,
    /// For a message a propagation node holds: how the peer had gone before the send, if
    /// it had, which the sender is told instead of a bare `store-and-forward`.
    pub departed: Option<Departure>,
}

/// How a peer had gone when a send to it started: it said it was leaving the mesh, or
/// the last link to it failed. Either lasts until it announces again or is heard over a link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Departure {
    /// Its farewell arrived at this time, by this node's clock. Nothing is tried over a
    /// link until it announces again or reaches this node over one.
    Left(SystemTime),
    /// The last link attempt failed; `last_seen` is its latest announce. A link is still
    /// tried while the transport holds a path.
    NoRoute { last_seen: SystemTime },
}

impl Departure {
    /// What the peer's row says about it: its own farewell first, then a failed link.
    /// `None` for a peer that is neither.
    pub(crate) fn of(peer: &PeerRecord, link_failed: bool) -> Option<Self> {
        match peer.left_at {
            Some(at) => Some(Self::Left(at)),
            None if link_failed => Some(Self::NoRoute {
                last_seen: peer.last_seen,
            }),
            None => None,
        }
    }

    /// What follows the peer's name in `held_sentence`: ` left 2h ago`, or why there is
    /// no route and when it was last heard.
    pub(crate) fn status(self, now: SystemTime) -> String {
        match self {
            Self::Left(at) => format!(" left {}", age_text(now, at)),
            Self::NoRoute { last_seen } => format!(
                " has no route (its last link failed and it has not announced since, and a relay that restarted has no path to it until it announces again; last heard {})",
                age_text(now, last_seen)
            ),
        }
    }

    /// The wire name a tool result carries for the peer's state.
    pub(crate) fn state(self) -> &'static str {
        match self {
            Self::Left(_) => "left",
            Self::NoRoute { .. } => "no_route",
        }
    }
}

/// The words after the peer's status in `held_sentence`, up to the second naming.
pub(crate) const HELD_FOR_DEPARTED: &str = "; held at the propagation node, delivered to any of ";
/// The end of `held_sentence`, after the second naming.
pub(crate) const HELD_FOR_DEPARTED_END: &str = "'s sessions when one syncs";
/// The words after the peer's status when a held reply is reported: a held reply is
/// taken only by the session whose question or thread it answers.
pub(crate) const HELD_REPLY_FOR_DEPARTED: &str =
    "; held at the propagation node, delivered to the session that asked when it syncs";

/// Why a send or access request to a peer that said it left was not tried over a link,
/// as the debug log says it.
pub(crate) const NO_LINK_TRIED_TO_A_LEFT_PEER: &str =
    "it said it left the mesh, so no link was tried";

/// What a sender is told when a peer that had gone gets its message held by the
/// propagation node: `bob left 2h ago; held at the propagation node, delivered to any of
/// bob's sessions when one syncs`. `name` is how the caller names the peer; a surface that
/// quotes peer text builds the same words from `Departure::status` and the two constants.
pub(crate) fn held_sentence(name: &str, departure: Departure, now: SystemTime) -> String {
    format!(
        "{name}{}{HELD_FOR_DEPARTED}{name}{HELD_FOR_DEPARTED_END}",
        departure.status(now)
    )
}

/// Timeouts for one send: the direct attempt, then the fallback post, which
/// `store_and_forward: false` rules out: a peer the link cannot reach is then told nothing.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PeerSendOptions {
    pub request: RequestOptions,
    pub propagation: PropagationOptions,
    pub store_and_forward: bool,
}

impl Default for PeerSendOptions {
    fn default() -> Self {
        Self {
            request: RequestOptions {
                request_timeout: PEER_REQUEST_TIMEOUT,
                link_timeout: PEER_LINK_TIMEOUT,
                path_requested: false,
                foreground: false,
                first_contact: false,
            },
            propagation: PropagationOptions::default(),
            store_and_forward: true,
        }
    }
}

/// What a farewell's fan-out came to within `FAREWELL_BUDGET`: how many trusted peers it
/// was for, how many acknowledged it over a link, how many had it held by the
/// propagation node, and how many were told nothing, the ones the budget cut off
/// included. `skip_reasons` counts the skipped ones whose leg finished, by why.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct FarewellOutcome {
    pub audience: usize,
    pub delivered: usize,
    pub held: usize,
    pub skipped: usize,
    pub skip_reasons: FarewellSkips,
}

/// Why a farewell leg that finished told its peers nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FarewellSkip {
    NoStoredKey,
    NoPropagationNode,
    PostFailed,
    SendFailed,
}

/// Why a direct farewell leg that failed told its peers nothing: a leg whose link
/// failed falls back to the propagation node, so finding none is that reason.
fn farewell_skip_of(err: &SendError) -> FarewellSkip {
    match err {
        SendError::NoPropagationNode | SendError::LeftNoPropagationNode { .. } => {
            FarewellSkip::NoPropagationNode
        }
        _ => FarewellSkip::SendFailed,
    }
}

/// How many trusted peers each `FarewellSkip` left untold.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct FarewellSkips {
    pub no_stored_key: usize,
    pub no_propagation_node: usize,
    pub post_failed: usize,
    pub send_failed: usize,
}

impl FarewellSkips {
    fn add(&mut self, reason: FarewellSkip, covers: usize) {
        let count = match reason {
            FarewellSkip::NoStoredKey => &mut self.no_stored_key,
            FarewellSkip::NoPropagationNode => &mut self.no_propagation_node,
            FarewellSkip::PostFailed => &mut self.post_failed,
            FarewellSkip::SendFailed => &mut self.send_failed,
        };
        *count += covers;
    }

    /// The reasons for the summary line, as ` (no propagation node)` when one reason
    /// accounts for all `skipped`, with a count per reason otherwise, and empty when
    /// nothing finished as skipped.
    pub(crate) fn summary(&self, skipped: usize) -> String {
        let named: Vec<(usize, &str)> = [
            (self.no_stored_key, "no stored key"),
            (self.no_propagation_node, "no propagation node"),
            (self.post_failed, "post failed"),
            (self.send_failed, "send failed"),
        ]
        .into_iter()
        .filter(|(count, _)| *count > 0)
        .collect();
        match named.as_slice() {
            [] => String::new(),
            [(count, reason)] if *count == skipped => format!(" ({reason})"),
            _ => format!(
                " ({})",
                named
                    .iter()
                    .map(|(count, reason)| format!("{count} {reason}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }
}

/// Whether a message of `kind` carrying `fields` is a farewell: a bulletin whose
/// `fields.presence` is `leaving`. It is presence, not a message: it marks the sending
/// instance as gone and is never filed.
pub(crate) fn is_farewell(kind: PeerKind, fields: Option<&serde_json::Value>) -> bool {
    kind == PeerKind::Bulletin
        && fields
            .and_then(|fields| fields.get("presence"))
            .and_then(serde_json::Value::as_str)
            == Some(PRESENCE_LEAVING)
}

/// `is_farewell` on the raw `fields`, which must also survive the caps: fields over a cap
/// are dropped on receipt, taking any `presence` with them, so the bulletin is an
/// ordinary one. `fields_len` is their size as received.
pub(crate) fn is_farewell_as_kept(
    kind: PeerKind,
    fields: Option<serde_json::Value>,
    fields_len: usize,
) -> bool {
    is_farewell(kind, fields.as_ref()) && kept_fields(fields, fields_len).is_some()
}

/// When a farewell stamped `timestamp` (unix seconds) and received at `received_at` was
/// sent: the stamp, but never later than its arrival, so a sender whose clock runs ahead
/// cannot post-date its mark. A missing or unreadable stamp reads as the arrival.
fn farewell_sent_at(timestamp: Option<f64>, received_at: SystemTime) -> SystemTime {
    timestamp
        .and_then(|secs| Duration::try_from_secs_f64(secs).ok())
        .and_then(|since| UNIX_EPOCH.checked_add(since))
        .map_or(received_at, |sent| sent.min(received_at))
}

/// The farewell bulletin: fixed words, `fields.presence: leaving`, a fresh id.
pub(crate) fn farewell_message() -> Result<OutboundPeer, SendError> {
    OutboundPeer::new(
        PeerKind::Bulletin,
        FAREWELL_CONTENT,
        None,
        None,
        Some(serde_json::json!({ "presence": PRESENCE_LEAVING })),
    )
}

/// One send of a farewell: over a link to `peer` when `direct`, otherwise held at the
/// propagation node for `peer`'s identity. `covers` is how many trusted rows its outcome
/// counts for.
struct FarewellLeg {
    peer: PeerRecord,
    hash: AddressHash,
    direct: bool,
    covers: usize,
}

/// The farewell's sends for `candidates`: every trusted row not marked left, with its
/// address and whether a path to it is known. A row with a path gets a send of its own.
/// Rows without one share a single held copy per identity, since a propagation node keeps
/// one mailbox per identity and whichever of its sessions syncs first picks it up; the
/// copy goes to the most recently heard of them, and the held copies come most recently
/// heard first, so the budget reaches the likeliest to return before it runs out. A held
/// copy, or one skipped, counts for every row it covers, so the legs' `covers` add up to
/// the number of candidates and `FarewellOutcome.audience` stays a count of trusted rows.
fn farewell_audience(candidates: Vec<(PeerRecord, AddressHash, bool)>) -> Vec<FarewellLeg> {
    let (with_path, mut pathless): (Vec<_>, Vec<_>) = candidates
        .into_iter()
        .partition(|(_, _, has_path)| *has_path);
    let mut legs: Vec<FarewellLeg> = with_path
        .into_iter()
        .map(|(peer, hash, _)| FarewellLeg {
            peer,
            hash,
            direct: true,
            covers: 1,
        })
        .collect();
    pathless.sort_by_key(|(peer, ..)| std::cmp::Reverse(peer.last_seen));
    let mut held: Vec<FarewellLeg> = Vec::new();
    for (peer, hash, _) in pathless {
        match held
            .iter_mut()
            .find(|leg| leg.peer.identity_hash == peer.identity_hash)
        {
            Some(leg) => leg.covers += 1,
            None => held.push(FarewellLeg {
                peer,
                hash,
                direct: false,
                covers: 1,
            }),
        }
    }
    legs.extend(held);
    legs
}

#[cfg(test)]
mod farewell_audience_tests {
    use super::*;
    use crate::mesh::protocol::Compatibility;

    fn row(destination: u8, identity: u8, last_seen: SystemTime) -> (PeerRecord, AddressHash) {
        let destination_hash = hex_lower(&[destination; 16]);
        let hash = AddressHash::new_from_hex_string(&destination_hash).unwrap();
        let record = PeerRecord {
            destination_hash,
            identity_hash: hex_lower(&[identity; 16]),
            name_hash: String::new(),
            public_key: None,
            display_name: None,
            protocol_version: 1,
            compatibility: Compatibility::Compatible,
            hops: 1,
            first_seen: last_seen,
            last_seen,
            left_at: None,
            served_instances: Default::default(),
        };
        (record, hash)
    }

    fn shape(legs: &[FarewellLeg]) -> Vec<(String, bool, usize)> {
        legs.iter()
            .map(|leg| {
                (
                    leg.peer.destination_hash[..2].to_string(),
                    leg.direct,
                    leg.covers,
                )
            })
            .collect()
    }

    /// Two sessions of one identity without a path share one held copy, addressed to the
    /// one heard last, while each session with a path still gets its own send, even one
    /// of that same identity.
    #[test]
    fn farewell_audience_hands_one_copy_per_identity_to_the_propagation_node() {
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(10_000);
        let at = |secs| t0 + Duration::from_secs(secs);
        let candidate = |destination, identity, seen, has_path| {
            let (record, hash) = row(destination, identity, at(seen));
            (record, hash, has_path)
        };

        let legs = farewell_audience(vec![
            candidate(0x01, 0xa0, 1, false),
            candidate(0x02, 0xa0, 5, false),
            candidate(0x03, 0xa0, 3, true),
            candidate(0x04, 0xb0, 2, false),
            candidate(0x05, 0xc0, 4, true),
        ]);

        assert_eq!(
            shape(&legs),
            [
                ("03".to_string(), true, 1),
                ("05".to_string(), true, 1),
                ("02".to_string(), false, 2),
                ("04".to_string(), false, 1),
            ]
        );
        assert_eq!(legs.iter().map(|leg| leg.covers).sum::<usize>(), 5);
    }

    /// The held copies go out most recently heard first, whatever order the table
    /// listed the rows in.
    #[test]
    fn farewell_audience_puts_the_most_recently_heard_pathless_peers_first() {
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(10_000);
        let pathless = |destination: u8, seen| {
            let (record, hash) = row(destination, destination, t0 + Duration::from_secs(seen));
            (record, hash, false)
        };

        let legs = farewell_audience(vec![
            pathless(0x01, 10),
            pathless(0x02, 30),
            pathless(0x03, 20),
        ]);

        assert_eq!(
            shape(&legs),
            [
                ("02".to_string(), false, 1),
                ("03".to_string(), false, 1),
                ("01".to_string(), false, 1),
            ]
        );
    }

    /// A direct leg whose link failed and found no propagation node to fall back on is
    /// skipped for that reason; any other failure is a failed send.
    #[test]
    fn a_direct_farewell_leg_with_no_propagation_node_is_skipped_for_that_reason() {
        assert_eq!(
            farewell_skip_of(&SendError::NoPropagationNode),
            FarewellSkip::NoPropagationNode
        );
        let left = SendError::LeftNoPropagationNode {
            destination: "ab".repeat(16),
            who: "Bob / desk".to_string(),
            age: "2m ago".to_string(),
        };
        assert_eq!(farewell_skip_of(&left), FarewellSkip::NoPropagationNode);
        assert_eq!(
            farewell_skip_of(&SendError::Propagation(PropagationError::Cancelled)),
            FarewellSkip::SendFailed
        );
    }

    /// One reason that covers every skipped peer reads bare; several, or one beside
    /// legs the budget cut off, read with a count each.
    #[test]
    fn the_farewell_summary_names_each_skip_reason() {
        let mut skips = FarewellSkips::default();
        assert_eq!(skips.summary(0), "");
        skips.add(FarewellSkip::NoPropagationNode, 1);
        assert_eq!(skips.summary(1), " (no propagation node)");
        assert_eq!(skips.summary(3), " (1 no propagation node)");
        skips.add(FarewellSkip::NoStoredKey, 2);
        skips.add(FarewellSkip::PostFailed, 1);
        skips.add(FarewellSkip::SendFailed, 1);
        assert_eq!(
            skips.summary(5),
            " (2 no stored key, 1 no propagation node, 1 post failed, 1 send failed)"
        );
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case", tag = "outcome")]
pub(crate) enum RecipientOutcome {
    Delivered,
    StoreAndForward,
    Unreachable {
        reason: String,
    },
    Refused {
        reason: String,
    },
    /// The peer's own trust gate said no; the refusal names which side has to act.
    NotTrustedByPeer(PeerDecline),
    /// The link came up and the peer said nothing, which is how a peer that has not
    /// trusted this instance answers; the remedy is on its side, as for a refusal.
    NoAnswer(PeerDecline),
    /// The peer answered `Throttled`: it is still busy with a message from this identity,
    /// so nothing was stored and a later broadcast reaches it.
    Throttled {
        reason: String,
    },
    /// A wait ran out short of the peer's silence (this node's own side, the request or
    /// the answer still in transfer), so nothing was stored and a retry is the step.
    RetryLater {
        reason: String,
    },
}

impl RecipientOutcome {
    /// The reason of an outcome whose text opens on the session at `destination`, and the
    /// words it opens on that stand for that session; `None` for the rest.
    pub(crate) fn session_lead(&self, destination: &str) -> Option<(&str, String)> {
        match self {
            Self::Throttled { reason } => Some((reason, short(destination).to_string())),
            Self::Unreachable { reason } | Self::Refused { reason } => {
                Some((reason, format!("Session {destination}")))
            }
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct RecipientReport {
    pub destination: String,
    pub display_name: Option<String>,
    #[serde(flatten)]
    pub outcome: RecipientOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct BroadcastOutcome {
    pub id: String,
    pub recipients: Vec<RecipientReport>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct BulletinTally {
    pub recipients: usize,
    pub delivered: usize,
    pub stored: usize,
    pub unreachable: usize,
    pub refused: usize,
    pub throttled: usize,
    pub retry_later: usize,
}

impl BroadcastOutcome {
    pub(crate) fn tally(&self) -> BulletinTally {
        let mut tally = BulletinTally {
            recipients: self.recipients.len(),
            ..BulletinTally::default()
        };
        for report in &self.recipients {
            match report.outcome {
                RecipientOutcome::Delivered => tally.delivered += 1,
                RecipientOutcome::StoreAndForward => tally.stored += 1,
                RecipientOutcome::Unreachable { .. } => tally.unreachable += 1,
                RecipientOutcome::Refused { .. }
                | RecipientOutcome::NotTrustedByPeer(_)
                | RecipientOutcome::NoAnswer(_) => tally.refused += 1,
                RecipientOutcome::Throttled { .. } => tally.throttled += 1,
                RecipientOutcome::RetryLater { .. } => tally.retry_later += 1,
            }
        }
        tally
    }
}

/// One recipient's row, read from the send a single `.mesh send` would report: a throttle
/// and a wait short of the peer's silence each keep their own row, so neither reads as
/// unreachable, and each carries the sentence the single send would print.
fn recipient_outcome(sent: Result<SendOutcome, SendError>) -> RecipientOutcome {
    match sent {
        Ok(SendOutcome {
            via: PeerVia::Direct,
            ..
        }) => RecipientOutcome::Delivered,
        Ok(SendOutcome {
            via: PeerVia::StoreAndForward,
            ..
        }) => RecipientOutcome::StoreAndForward,
        Err(SendError::Declined(d)) => match d.kind() {
            DeclineKind::Refused => RecipientOutcome::NotTrustedByPeer(d),
            DeclineKind::Silent => RecipientOutcome::NoAnswer(d),
        },
        Err(err @ SendError::Throttled { .. }) => RecipientOutcome::Throttled {
            reason: err.to_string(),
        },
        Err(SendError::Direct(wait))
            if wait.is_retryable_wait() || wait == RequestError::LinkDropped =>
        {
            RecipientOutcome::RetryLater {
                reason: SendError::Direct(wait).to_string(),
            }
        }
        // The message left on a late link and may have arrived: its own sentence says so,
        // and it is never counted unreachable.
        Err(err @ SendError::MayHaveArrived { .. }) => RecipientOutcome::RetryLater {
            reason: err.to_string(),
        },
        Err(err @ (SendError::Refused(_) | SendError::IncompatibleVersion { .. })) => {
            RecipientOutcome::Refused {
                reason: err.to_string(),
            }
        }
        Err(err) => RecipientOutcome::Unreachable {
            reason: err.to_string(),
        },
    }
}

#[cfg(test)]
mod recipient_outcome_tests {
    use super::*;

    /// A send failure that opens on the session leads with `Session <hash>` as typed, the
    /// short hash when the session is busy, or the name it was given when it left with no
    /// propagation node to hold the message; the rest have no lead.
    #[test]
    fn a_send_failure_that_names_the_session_has_a_lead() {
        let typed = "AB".repeat(16);
        let cases = [
            (
                SendError::NotTrusted {
                    destination: typed.clone(),
                },
                Some(format!("Session {typed}")),
            ),
            (
                SendError::UnknownDestination {
                    destination: typed.clone(),
                    recently_seen: true,
                },
                Some(format!("Session {typed}")),
            ),
            (
                SendError::Throttled {
                    destination: typed.clone(),
                },
                Some("ABABABAB".to_string()),
            ),
            (
                SendError::LeftNoPropagationNode {
                    destination: typed.clone(),
                    who: "Bob / desk".to_string(),
                    age: "2m ago".to_string(),
                },
                Some("Bob / desk".to_string()),
            ),
            (
                SendError::IncompatibleVersion {
                    destination: typed.clone(),
                    found: None,
                    min: 1,
                    max: 2,
                },
                None,
            ),
            (SendError::NotRunning, None),
        ];
        for (err, lead) in cases {
            let found = err.session_lead();
            assert_eq!(
                found.as_ref().map(|(_, lead)| lead),
                lead.as_ref(),
                "{err:?}"
            );
            if let Some((destination, _)) = found {
                assert_eq!(destination, typed, "{err:?}");
            }
        }
    }

    /// A broadcast row's reason leads with the short hash when the session is busy and
    /// with `Session <hash>` when it was unreachable or refused; the rest have no lead.
    #[test]
    fn a_recipient_outcome_that_names_the_session_has_a_lead() {
        let destination = "ab".repeat(16);
        let reason = || "why".to_string();
        let cases = [
            (
                RecipientOutcome::Throttled { reason: reason() },
                Some("abababab".to_string()),
            ),
            (
                RecipientOutcome::Unreachable { reason: reason() },
                Some(format!("Session {destination}")),
            ),
            (
                RecipientOutcome::Refused { reason: reason() },
                Some(format!("Session {destination}")),
            ),
            (RecipientOutcome::RetryLater { reason: reason() }, None),
            (RecipientOutcome::Delivered, None),
        ];
        for (outcome, lead) in cases {
            let found = outcome.session_lead(&destination);
            assert_eq!(
                found.as_ref().map(|(_, lead)| lead),
                lead.as_ref(),
                "{outcome:?}"
            );
            if let Some((reason, _)) = found {
                assert_eq!(reason, "why", "{outcome:?}");
            }
        }
    }

    /// Every wait that ran out short of the peer's silence and was not stored, and an
    /// answer cut off on its way back, is the retry in a broadcast row too, with the
    /// single send's sentence, and is never counted unreachable.
    #[test]
    fn a_wait_short_of_silence_is_a_retry_row_with_the_single_send_text() {
        let (path, after) = ("/message".to_string(), Duration::from_secs(15));
        for wait in [
            RequestError::LocalTimeout {
                path: path.clone(),
                after,
            },
            RequestError::IdentifyTimeout {
                path: path.clone(),
                after,
            },
            RequestError::ResponseIncomplete { path, after },
            RequestError::LinkDropped,
        ] {
            let single = SendError::Direct(wait.clone()).to_string();

            let row = recipient_outcome(Err(SendError::Direct(wait)));

            assert_eq!(row, RecipientOutcome::RetryLater { reason: single });
        }
    }

    /// A message that left on a late link and may have arrived keeps the single send's
    /// sentence in a broadcast row and is never counted unreachable.
    #[test]
    fn a_message_that_may_have_arrived_is_not_an_unreachable_row() {
        let err = SendError::MayHaveArrived {
            destination: "ab".repeat(16),
            who: "Ann / laptop".to_string(),
            after: Duration::from_secs(30),
        };
        let single = err.to_string();

        let row = recipient_outcome(Err(err));

        assert_eq!(row, RecipientOutcome::RetryLater { reason: single });
    }

    /// A refusal and a silence each keep their own row with the decline the single send
    /// carried, and the tally counts both as refused.
    #[test]
    fn a_refusal_and_a_silence_keep_their_decline_in_the_row_and_both_count_as_refused() {
        let destination = "ab".repeat(16);
        let own = "cd".repeat(16);
        let refusal = PeerDecline::refused(&destination, Some("Ann / laptop"), own.clone());
        let silence = PeerDecline::silent(&destination, own).named(Some("Ann / laptop"));

        let refused = recipient_outcome(Err(SendError::Declined(refusal.clone())));
        let silent = recipient_outcome(Err(SendError::Declined(silence.clone())));

        assert_eq!(refused, RecipientOutcome::NotTrustedByPeer(refusal));
        assert_eq!(silent, RecipientOutcome::NoAnswer(silence));
        let report = |outcome| RecipientReport {
            destination: destination.clone(),
            display_name: None,
            outcome,
        };
        let outcome = BroadcastOutcome {
            id: "b1".repeat(16),
            recipients: vec![report(refused), report(silent)],
        };
        assert_eq!(
            outcome.tally(),
            BulletinTally {
                recipients: 2,
                refused: 2,
                ..BulletinTally::default()
            }
        );
    }

    #[test]
    fn a_throttled_peer_is_its_own_row_with_the_single_send_text() {
        let err = SendError::Throttled {
            destination: "ab".repeat(16),
        };
        let single = err.to_string();

        let row = recipient_outcome(Err(err));

        assert_eq!(row, RecipientOutcome::Throttled { reason: single });
        assert_eq!(
            serde_json::to_value(&row).unwrap()["outcome"],
            serde_json::json!("throttled")
        );
        assert_eq!(
            serde_json::to_value(RecipientOutcome::RetryLater {
                reason: String::new()
            })
            .unwrap()["outcome"],
            serde_json::json!("retry_later")
        );
    }
}

pub(crate) fn unix_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

/// The description a request links to, with whether the resolve that found it already
/// sent a path request for it during this request. A link opened on a route that asked
/// fails at once for want of a path instead of asking a second time. `foreground` marks
/// a route the user typed a command over, whose requests are foreground ones.
/// `first_contact` marks a route whose command asked the mesh for the unheard peer just
/// before; its requests carry that on as `RequestOptions::first_contact`.
#[derive(Clone, Copy)]
pub(crate) struct Route {
    pub(crate) desc: DestinationDesc,
    pub(crate) path_requested: bool,
    pub(crate) foreground: bool,
    pub(crate) first_contact: bool,
}

impl Route {
    /// A route to `desc` whose resolve sent no path request: a description held at
    /// once, or one that came back only with the path that answered.
    pub(crate) fn unasked(desc: DestinationDesc) -> Self {
        Self {
            desc,
            path_requested: false,
            foreground: false,
            first_contact: false,
        }
    }

    /// This route, for a command the user typed.
    pub(crate) fn foreground(self) -> Self {
        Self {
            foreground: true,
            ..self
        }
    }

    /// This route, marked as a first contact when `first_contact` holds. How its link
    /// asks for a path is unchanged.
    pub(crate) fn first_contact(self, first_contact: bool) -> Self {
        Self {
            first_contact: self.first_contact || first_contact,
            ..self
        }
    }

    /// `options` for a request over this route.
    pub(crate) fn options(self, options: RequestOptions) -> RequestOptions {
        RequestOptions {
            path_requested: options.path_requested || self.path_requested,
            foreground: options.foreground || self.foreground,
            first_contact: options.first_contact || self.first_contact,
            ..options
        }
    }
}

/// The destination by its address hash; `DestinationDesc` itself has no `Debug`.
impl fmt::Debug for Route {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Route")
            .field("destination", &self.desc.address_hash.to_hex_string())
            .field("path_requested", &self.path_requested)
            .field("foreground", &self.foreground)
            .field("first_contact", &self.first_contact)
            .finish()
    }
}

impl MeshRuntime {
    /// Sends `message` to the trusted instance at `destination_hex`. The link is tried
    /// first; a peer that cannot be reached gets the message held by a propagation node
    /// until it next fetches.
    pub(crate) async fn send_peer(
        &self,
        destination_hex: &str,
        message: &OutboundPeer,
    ) -> Result<SendOutcome, SendError> {
        self.send_peer_with(destination_hex, message, self.peer_send_options())
            .await
    }

    /// `send_peer` for a caller that may have just asked the mesh for an unheard peer:
    /// `first_contact` says it did, and the request carries it. Such a send is a
    /// background one, so its link is not tried a second time for it.
    pub(crate) async fn send_peer_first_contact(
        &self,
        destination_hex: &str,
        message: &OutboundPeer,
        first_contact: bool,
    ) -> Result<SendOutcome, SendError> {
        let mut options = self.peer_send_options();
        options.request.first_contact = first_contact;
        self.send_peer_with(destination_hex, message, options).await
    }

    /// `send_peer` for a send the user typed, whose request is a foreground one.
    /// `first_contact` says the command just asked the mesh for the unheard peer, so a
    /// link that does not come up is tried once more.
    pub(crate) async fn send_peer_foreground(
        &self,
        destination_hex: &str,
        message: &OutboundPeer,
        first_contact: bool,
    ) -> Result<SendOutcome, SendError> {
        let mut options = self.peer_send_options();
        options.request.foreground = true;
        options.request.first_contact = first_contact;
        self.send_peer_with(destination_hex, message, options).await
    }

    fn peer_send_options(&self) -> PeerSendOptions {
        let mut options = PeerSendOptions::default();
        options.request = self.request_timeouts().raise(options.request);
        options
    }

    /// `send_peer` with its timeouts chosen. Trust is checked before anything touches
    /// the wire. A destination the peer table has never heard is first asked for on the
    /// mesh when the trust list would let it through, and refused unasked otherwise. A
    /// peer asked for here is deliberately not marked a first contact: only a command
    /// that asked for the peer itself sets `RequestOptions::first_contact`, so a send
    /// with no such command behind it gets no second link try.
    /// Only the peer-unreachable errors and a silent peer fall back to store-and-forward:
    /// a refusal of any code means the peer heard and said no, and storing a message it
    /// has refused would deliver it behind its back. A wait that ran out on this node's
    /// side, or with the peer's answer still arriving, is reported with the retry and not
    /// stored. A message whose upload ran out before the peer had all of it is stored:
    /// the peer never read it, so the stored copy cannot land twice. An answer cut off by
    /// a dropped link is a link failure and is stored too. Posts to
    /// the propagation node queue behind `posting`, since `propagate` needs one caller
    /// per node at a time. A peer that said it left the mesh is not tried over a link at
    /// all while the send may be stored: its farewell holds until it is back. The
    /// outcome of a stored send says how the peer had gone, if it had.
    pub(crate) async fn send_peer_with(
        &self,
        destination_hex: &str,
        message: &OutboundPeer,
        options: PeerSendOptions,
    ) -> Result<SendOutcome, SendError> {
        let outcome = self
            .send_peer_inner(destination_hex, message, options)
            .await;
        // A bulletin's fan-out reports once, through `mesh.bulletin.sent`.
        if message.kind != PeerKind::Bulletin {
            let destination = canonical_hash(destination_hex);
            self.hooks().fire(match &outcome {
                Ok(sent) => MeshEvent::MessageSent {
                    kind: message.kind,
                    id: message.id.clone(),
                    destination,
                    via: sent.via,
                },
                Err(err) => MeshEvent::MessageFailed {
                    kind: message.kind,
                    id: message.id.clone(),
                    destination,
                    class: err.class(),
                    error: err.to_string(),
                },
            });
        }
        outcome
    }

    async fn send_peer_inner(
        &self,
        destination_hex: &str,
        message: &OutboundPeer,
        options: PeerSendOptions,
    ) -> Result<SendOutcome, SendError> {
        // The error text names the destination, so a value that is not a hash is
        // cleaned before it can carry anything into a hook or the model's view.
        let Some(destination) = canonical_hash(destination_hex) else {
            return Err(SendError::NotTrusted {
                destination: display_text(destination_hex, 64).unwrap_or_default(),
            });
        };
        let not_trusted = || SendError::NotTrusted {
            destination: destination.clone(),
        };
        let peer = match self.peers().get(&destination) {
            Some(peer) => peer,
            None if self.trust().may_be_asked_for(&destination) => {
                self.peer_asking_if_unheard(&destination)
                    .await
                    .map_err(|miss| SendError::Unheard {
                        destination: destination.clone(),
                        miss,
                    })?
                    .0
            }
            None => return Err(not_trusted()),
        };
        if self
            .trust()
            .authorize(&peer.identity_hash, &destination)
            .decision
            != Decision::Allow
        {
            return Err(not_trusted());
        }
        let departed = Departure::of(&peer, self.link_failed(&destination));
        let route = self.resolve_route(&destination).await.ok_or_else(|| {
            SendError::UnknownDestination {
                destination: destination.clone(),
                recently_seen: !peer.is_stale(SystemTime::now()),
            }
        })?;
        let request = route.options(options.request);
        let desc = route.desc;
        let dest8 = short(&destination);
        let (kind, id) = (message.kind, message.id.as_str());
        // A peer that said it left is not tried over a link until it is back. A
        // send that may go only over a link still tries it, and so does a bulletin, whose
        // fan-out reports each recipient on its own row.
        let skips_link = options.store_and_forward
            && message.kind != PeerKind::Bulletin
            && matches!(departed, Some(Departure::Left(_)));
        let attempt = if skips_link {
            None
        } else {
            Some(
                self.request(
                    &desc,
                    MESSAGE_PATH,
                    to_request_body(message, unix_now()),
                    request,
                )
                .await,
            )
        };
        let unreachable = match attempt {
            None => None,
            Some(attempt) => {
                let err = match attempt {
                    Ok(reply) if is_received_reply(&reply, id) => {
                        debug!("Mesh {kind} {id} to {dest8} was delivered over a link");
                        return Ok(SendOutcome {
                            id: message.id.clone(),
                            via: PeerVia::Direct,
                            departed: None,
                        });
                    }
                    Ok(_) => {
                        debug!("Mesh {kind} {id} to {dest8} was answered but not acknowledged");
                        return Err(SendError::NotAcknowledged);
                    }
                    Err(err) if err.falls_back_to_store() => err,
                    Err(RequestError::LateLinkUnanswered { after, .. }) => {
                        debug!(
                            "Mesh {kind} {id} to {dest8} went out on a link that came up late and was not acknowledged; it is not stored as well"
                        );
                        return Err(SendError::MayHaveArrived {
                            who: self
                                .owner_namer()
                                .who(self.identity_at(&destination).as_deref(), &destination)
                                .to_string(),
                            destination: destination.clone(),
                            after,
                        });
                    }
                    Err(RequestError::Refused(RefusalCode::NoAccess)) => {
                        debug!(
                            "Mesh {kind} {id} to {dest8} was refused: the peer has not trusted this instance"
                        );
                        return Err(SendError::Declined(
                            self.decline(DeclineKind::Refused, &destination),
                        ));
                    }
                    Err(RequestError::Refused(code @ RefusalCode::Throttled)) => {
                        debug!("Mesh {kind} {id} to {dest8} was refused: {code}");
                        return Err(SendError::Throttled {
                            destination: destination.clone(),
                        });
                    }
                    Err(RequestError::Refused(code)) => {
                        debug!("Mesh {kind} {id} to {dest8} was refused: {code}");
                        return Err(SendError::Refused(code));
                    }
                    Err(RequestError::NotRunning | RequestError::Shutdown) => {
                        return Err(SendError::NotRunning);
                    }
                    Err(RequestError::UnsupportedVersion { found, min, max }) => {
                        return Err(SendError::IncompatibleVersion {
                            destination: destination.clone(),
                            found,
                            min,
                            max,
                        });
                    }
                    Err(err) => {
                        debug!(
                            "Mesh {kind} {id} to {dest8} was not sent over the link: {}",
                            redact_hashes(&err.to_string())
                        );
                        return Err(SendError::Direct(err));
                    }
                };
                if !options.store_and_forward {
                    debug!(
                        "Mesh {kind} {id} to {dest8} could not be delivered over a link ({}); it goes over a link or not at all, so it is not stored",
                        redact_hashes(&err.to_string())
                    );
                    return Err(SendError::Direct(err));
                }
                Some(err)
            }
        };
        let why_not_direct = match &unreachable {
            Some(err) => redact_hashes(&err.to_string()),
            None => NO_LINK_TRIED_TO_A_LEFT_PEER.to_string(),
        };
        // Selected before queueing behind another post: a sender with no node to fall
        // back on is told so at once rather than after someone else's transfer.
        let selected = self.propagation_node_for(NodePurpose::Posting).await;
        let node = selected.map_err(|_| match unreachable {
            Some(RequestError::Timeout { .. }) => {
                SendError::Declined(self.decline(DeclineKind::Silent, &destination))
            }
            _ => match departed {
                Some(Departure::Left(at)) => SendError::LeftNoPropagationNode {
                    who: self
                        .owner_namer()
                        .who(self.identity_at(&destination).as_deref(), &destination)
                        .to_string(),
                    age: age_text(SystemTime::now(), at),
                    destination: destination.clone(),
                },
                _ => SendError::NoPropagationNode,
            },
        })?;
        let propagation = PropagationOptions {
            foreground: request.foreground,
            ..options.propagation
        };
        self.post_held(&desc, &node, message, &propagation, &why_not_direct)
            .await?;
        Ok(SendOutcome {
            id: message.id.clone(),
            via: PeerVia::StoreAndForward,
            departed,
        })
    }

    /// Hands `message` for `desc` to `node`: the store-and-forward leg of a send no link
    /// carried, `why_not_direct` saying why for the log.
    async fn post_held(
        &self,
        desc: &DestinationDesc,
        node: &PropagationNode,
        message: &OutboundPeer,
        options: &PropagationOptions,
        why_not_direct: &str,
    ) -> Result<(), SendError> {
        debug!(
            "Mesh {} {} to {} could not be delivered over a link ({why_not_direct}); storing it with propagation node {}",
            message.kind,
            message.id,
            short(&desc.address_hash.to_hex_string()),
            short(&node.destination.address_hash.to_hex_string())
        );
        self.post_to_node(
            &desc.identity,
            node,
            |origin| peer_lxmf_message(message, origin),
            options,
        )
        .await
        .map_err(|err| match err {
            PropagationError::Cancelled
            | PropagationError::Link(RequestError::Shutdown | RequestError::NotRunning) => {
                SendError::NotRunning
            }
            other => SendError::Propagation(other),
        })
    }

    /// Sends `message` to every trusted instance this node has a path to, a few at a
    /// time. Each recipient's outcome is reported on its own, a node that stops mid-way
    /// included: the recipients not yet reached read as unreachable, so the ones that
    /// were are still reported. The only error is the node having stopped before the
    /// fan-out starts.
    pub(crate) async fn broadcast(
        &self,
        message: &OutboundPeer,
    ) -> Result<BroadcastOutcome, SendError> {
        self.broadcast_with(message, self.peer_send_options()).await
    }

    pub(crate) async fn broadcast_with(
        &self,
        message: &OutboundPeer,
        options: PeerSendOptions,
    ) -> Result<BroadcastOutcome, SendError> {
        let recipients = self
            .bulletin_audience()
            .await
            .ok_or(SendError::NotRunning)?;
        let mut recipients: Vec<RecipientReport> = stream::iter(recipients)
            .map(|peer| self.report_send(peer, message, options))
            .buffer_unordered(BROADCAST_MAX_CONCURRENCY)
            .collect()
            .await;
        recipients.sort_by(|a, b| a.destination.cmp(&b.destination));
        let outcome = BroadcastOutcome {
            id: message.id.clone(),
            recipients,
        };
        self.hooks().fire(MeshEvent::BulletinSent {
            id: outcome.id.clone(),
            tally: outcome.tally(),
        });
        Ok(outcome)
    }

    /// Every trusted instance this node holds a path to: who a bulletin goes to. `None`
    /// once the node has stopped.
    async fn bulletin_audience(&self) -> Option<Vec<PeerRecord>> {
        let transport = self.transport_handle().await?;
        let mut recipients = Vec::new();
        for (peer, hash) in self.trusted_peers(false) {
            if transport.has_path(&hash).await {
                recipients.push(peer);
            }
        }
        Some(recipients)
    }

    /// The listed peers the trust list allows, with their parsed destination hashes, in
    /// listing order. Lazy, so each `authorize` runs as its peer is reached; with
    /// `exclude_left` an instance that said it left is skipped before `authorize` sees
    /// it, since that call reloads the trust list.
    fn trusted_peers(&self, exclude_left: bool) -> impl Iterator<Item = (PeerRecord, AddressHash)> {
        let trust = self.trust();
        self.listed_peers().into_iter().filter_map(move |peer| {
            if (exclude_left && peer.left_at.is_some())
                || trust
                    .authorize(&peer.identity_hash, &peer.destination_hash)
                    .decision
                    != Decision::Allow
            {
                return None;
            }
            let hash = AddressHash::new_from_hex_string(&peer.destination_hash).ok()?;
            Some((peer, hash))
        })
    }

    /// Tells every trusted instance that it is leaving the mesh: one farewell bulletin
    /// each, the whole fan-out cut off at `FAREWELL_BUDGET` so a leave never waits longer
    /// on it. An instance this node holds a path to is sent it over a link, and handed to
    /// the propagation node when the link fails as it would for any message; one without a
    /// path is handed straight to the propagation node, with no path request waited on,
    /// one copy per identity as `farewell_audience` builds them.
    /// Nothing is retried, and an instance that has said it left itself is told nothing.
    /// No hook fires: the farewell is presence, not a bulletin the owner sent.
    pub(crate) async fn send_farewell(&self) -> FarewellOutcome {
        let Some(transport) = self.transport_handle().await else {
            return FarewellOutcome::default();
        };
        let mut candidates = Vec::new();
        for (peer, hash) in self.trusted_peers(true) {
            let has_path = transport.has_path(&hash).await;
            candidates.push((peer, hash, has_path));
        }
        if candidates.is_empty() {
            return FarewellOutcome::default();
        }
        let audience = candidates.len();
        let legs = farewell_audience(candidates);
        let message = match farewell_message() {
            Ok(message) => message,
            Err(err) => {
                warn!(
                    "Mesh farewell could not be built, so no peer is told this node is leaving: {}",
                    redact_hashes(&err.to_string())
                );
                return FarewellOutcome::default();
            }
        };
        // The link gets half the budget, so a failed one leaves time to post to the
        // propagation node. The post's per-phase caps are upper bounds only, cut down
        // because the default reject window alone is as long as the whole budget; the
        // outer `tokio::time::timeout(FAREWELL_BUDGET, ..)` is what enforces the budget.
        let options = PeerSendOptions {
            request: RequestOptions {
                request_timeout: FAREWELL_BUDGET / 2,
                link_timeout: FAREWELL_BUDGET / 2,
                path_requested: false,
                foreground: false,
                first_contact: false,
            },
            propagation: PropagationOptions {
                link_timeout: FAREWELL_BUDGET / 2,
                transfer_timeout: FAREWELL_BUDGET / 2,
                reject_window: FAREWELL_BUDGET / 4,
                path_requested: false,
                foreground: false,
            },
            store_and_forward: true,
        };
        let (delivered, held) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let skip_reasons = Mutex::new(FarewellSkips::default());
        let fan_out = stream::iter(&legs).for_each_concurrent(FAREWELL_MAX_CONCURRENCY, |leg| {
            let (delivered, held, skip_reasons, message, transport) =
                (&delivered, &held, &skip_reasons, &message, &transport);
            async move {
                let via = if leg.direct {
                    self.send_peer_inner(&leg.peer.destination_hash, message, options)
                        .await
                        .map(|sent| sent.via)
                        .map_err(|err| {
                            debug!(
                                "Mesh farewell for {} not delivered: {}",
                                short(&leg.peer.destination_hash),
                                redact_hashes(&err.to_string())
                            );
                            farewell_skip_of(&err)
                        })
                } else {
                    let desc = match leg.peer.verified_destination() {
                        Some(desc) => Some(desc),
                        None => transport.destination_desc(&leg.hash).await,
                    };
                    self.hold_farewell(
                        &leg.peer.destination_hash,
                        desc,
                        message,
                        &options.propagation,
                    )
                    .await
                };
                match via {
                    Ok(PeerVia::Direct) => {
                        delivered.fetch_add(leg.covers, Ordering::Relaxed);
                    }
                    Ok(PeerVia::StoreAndForward) => {
                        held.fetch_add(leg.covers, Ordering::Relaxed);
                    }
                    Err(reason) => skip_reasons.lock().add(reason, leg.covers),
                }
            }
        });
        let finished = tokio::time::timeout(FAREWELL_BUDGET, fan_out).await.is_ok();
        let (delivered, held) = (
            delivered.load(Ordering::Relaxed),
            held.load(Ordering::Relaxed),
        );
        let outcome = FarewellOutcome {
            audience,
            delivered,
            held,
            skipped: audience - delivered - held,
            skip_reasons: *skip_reasons.lock(),
        };
        debug!(
            "Mesh farewell {} delivered to {}, held for {}, skipped {}{} of {} trusted peer(s){}",
            message.id,
            outcome.delivered,
            outcome.held,
            outcome.skipped,
            outcome.skip_reasons.summary(outcome.skipped),
            outcome.audience,
            if finished {
                ""
            } else {
                "; the rest were cut off by its budget"
            }
        );
        outcome
    }

    /// Hands a farewell for an instance without a path to the propagation node on file,
    /// addressed by `desc`, the instance's stored key or the description the transport
    /// still holds. Fails with why when there is neither, no node is filed, or the post
    /// failed, each told at debug.
    async fn hold_farewell(
        &self,
        destination: &str,
        desc: Option<DestinationDesc>,
        message: &OutboundPeer,
        options: &PropagationOptions,
    ) -> Result<PeerVia, FarewellSkip> {
        let dest8 = short(destination);
        let Some(desc) = desc else {
            debug!("Mesh farewell for {dest8} not held: no stored key or description for it");
            return Err(FarewellSkip::NoStoredKey);
        };
        // Not `propagation_node_for`: a farewell is sent while the node leaves, and a
        // round of path requests started then would only be cancelled by the stop it
        // races; with no node filed the farewell is skipped and said so.
        let Ok(node) = self.propagation_nodes().select_for_posting() else {
            debug!("Mesh farewell for {dest8} not held: no propagation node is filed");
            return Err(FarewellSkip::NoPropagationNode);
        };
        if let Err(err) = self
            .post_held(&desc, &node, message, options, "no path is known")
            .await
        {
            debug!(
                "Mesh farewell for {dest8} not held: the post failed ({})",
                redact_hashes(&err.to_string())
            );
            return Err(FarewellSkip::PostFailed);
        }
        Ok(PeerVia::StoreAndForward)
    }

    async fn report_send(
        &self,
        peer: PeerRecord,
        message: &OutboundPeer,
        options: PeerSendOptions,
    ) -> RecipientReport {
        let outcome = recipient_outcome(
            self.send_peer_with(&peer.destination_hash, message, options)
                .await,
        );
        RecipientReport {
            destination: peer.destination_hash,
            display_name: peer
                .display_name
                .as_deref()
                .and_then(|name| display_text(name, DISPLAY_NAME_MAX_CHARS)),
            outcome,
        }
    }

    /// The description `resolve_route` finds, for the tests that check what a resolve
    /// returns rather than link over it.
    #[cfg(all(test, unix))]
    pub(crate) async fn resolve_destination(
        &self,
        destination_hex: &str,
    ) -> Option<DestinationDesc> {
        self.resolve_route(destination_hex)
            .await
            .map(|route| route.desc)
    }

    /// The route a request to `destination_hex` links over, with `name` the announce's
    /// truncated name hash. A key the peer table kept from an earlier announce comes first,
    /// once it proves it derives the destination, so a restart does not wait on a fresh
    /// announce. It is answered at once when the transport already holds a description or
    /// a path for it; otherwise a single path request is sent and waited on for up to
    /// `PATH_REQUEST_TIMEOUT`, and the route says so, so the request that follows fails at
    /// its link without asking again. The kept description is returned whether or not a
    /// path arrived: `send` then holds the message on a propagation node, which needs only
    /// the key. Without such a key the transport's description is used: one it holds is
    /// answered at once with no request, even when its path has expired (the link then
    /// asks for the path itself), and one it does not hold is asked for once over the
    /// network and waited for up to `PATH_REQUEST_TIMEOUT`, coming back only with the path
    /// that answered. `None` otherwise. For a peer whose last link failed nothing is
    /// waited on while a stored key or a description is held: that is used now, and the
    /// path request the request itself sends serves the next attempt. With neither held
    /// it is asked for and waited on as any other. A peer that said it left is treated the
    /// same way: its farewell already says no answer is coming.
    pub(crate) async fn resolve_route(&self, destination_hex: &str) -> Option<Route> {
        let destination = canonical_hash(destination_hex)?;
        let address_hash = AddressHash::new_from_hex_string(&destination).ok()?;
        let transport = self.transport_handle().await?;
        let record = self.peers().get(&destination);
        let skips_wait = self.link_failed(&destination)
            || record
                .as_ref()
                .is_some_and(|record| record.left_at.is_some());
        let persisted = record.and_then(|record| record.verified_destination());
        let route = match persisted {
            Some(desc) => {
                let known = transport.destination_desc(&address_hash).await.is_some()
                    || transport.has_path(&address_hash).await;
                if !known
                    && !skips_wait
                    && !transport
                        .await_path(&address_hash, PATH_REQUEST_TIMEOUT, None)
                        .await
                {
                    debug!(
                        "Mesh found no path to {} within {} s; using its stored key, so a send can fall back to a propagation node without asking again",
                        short(&destination),
                        PATH_REQUEST_TIMEOUT.as_secs()
                    );
                }
                Some(Route {
                    desc,
                    path_requested: !known,
                    foreground: false,
                    first_contact: false,
                })
            }
            None => {
                let held = if skips_wait {
                    transport.destination_desc(&address_hash).await
                } else {
                    None
                };
                match held {
                    Some(desc) => Some(Route::unasked(desc)),
                    None => transport
                        .resolve_destination(&address_hash, PATH_REQUEST_TIMEOUT)
                        .await
                        .map(Route::unasked),
                }
            }
        };
        if route.is_none() {
            debug!("Mesh found no route to {}", short(&destination));
        }
        route
    }

    /// The peer table's row for `destination_hex`. A destination without one is asked for
    /// with one path request on the network, even when the transport still holds a path
    /// to it (a row swept after `PEER_TTL`), since only a fresh announce files a row. The
    /// answer is waited for up to `PATH_REQUEST_TIMEOUT`, and an announce that arrives is
    /// given `PATH_RESPONSE_FILING_GRACE` to be filed by the announce receiver. The row
    /// comes with whether this call sent that path request, which makes the link that
    /// follows a first contact; a row the table already held is returned unasked.
    pub(crate) async fn peer_asking_if_unheard(
        &self,
        destination_hex: &str,
    ) -> Result<(PeerRecord, bool), FirstContactMiss> {
        let destination = canonical_hash(destination_hex).ok_or(FirstContactMiss::NoAnswer)?;
        let peers = self.peers();
        if let Some(peer) = peers.get(&destination) {
            return Ok((peer, false));
        }
        let address_hash = AddressHash::new_from_hex_string(&destination)
            .map_err(|_| FirstContactMiss::NoAnswer)?;
        let transport = self
            .transport_handle()
            .await
            .ok_or(FirstContactMiss::NoAnswer)?;
        let mut announces = transport.recv_announces().await;
        // A held path makes the transport drop an answer that replays the announce it
        // already has, or one emitted in the same second, so that answer would file no row.
        transport.expire_path(&address_hash).await;
        transport.request_path(&address_hash, None, None).await;
        let deadline = tokio::time::Instant::now() + PATH_REQUEST_TIMEOUT;
        let mut answered_at = None;
        let mut listening = true;
        loop {
            if let Some(peer) = peers.get(&destination) {
                return Ok((peer, true));
            }
            let now = tokio::time::Instant::now();
            let gave_up = match answered_at {
                Some(at) => now >= at + PATH_RESPONSE_FILING_GRACE,
                None => now >= deadline,
            };
            if gave_up {
                break;
            }
            tokio::select! {
                event = announces.recv(), if listening => match event {
                    Ok(event) => {
                        let heard = event.destination.lock().await.desc.address_hash.to_hex_string();
                        if same_hash(&heard, &destination) {
                            answered_at.get_or_insert_with(tokio::time::Instant::now);
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => listening = false,
                },
                () = tokio::time::sleep(PATH_RESPONSE_FILING_POLL) => {}
            }
        }
        if answered_at.is_some() {
            debug!(
                "Mesh heard an announce from {} but filed no peer row for it",
                short(&destination)
            );
            Err(FirstContactMiss::NotCoyote)
        } else {
            debug!(
                "Mesh got no answer to its path request for {}",
                short(&destination)
            );
            Err(FirstContactMiss::NoAnswer)
        }
    }

    /// `resolve_destination` without the path request: what the transport holds now, for
    /// a listing that must not wait on a peer that is not there.
    pub(crate) async fn resolve_destination_cached(
        &self,
        destination_hex: &str,
    ) -> Option<DestinationDesc> {
        let destination = canonical_hash(destination_hex)?;
        let address_hash = AddressHash::new_from_hex_string(&destination).ok()?;
        self.transport_handle()
            .await?
            .destination_desc(&address_hash)
            .await
    }

    pub(crate) async fn path_known(&self, destination_hex: &str) -> bool {
        let Some(hash) = canonical_hash(destination_hex)
            .and_then(|hex| AddressHash::new_from_hex_string(&hex).ok())
        else {
            return false;
        };
        #[cfg(test)]
        if let Some(source) = self.held_path_source() {
            return source.has_path(&hash).await;
        }
        match self.transport_handle().await {
            Some(transport) => transport.has_path(&hash).await,
            None => false,
        }
    }

    /// The rows of `records` a listing asks rnsd's held paths for: not one of your
    /// sessions that has gone, not a peer that said it was leaving, and not one whose last
    /// link failed. Trust is deliberately not a criterion: every row's reachable or
    /// `no route` cell is rendered, untrusted rows included.
    pub(crate) fn held_path_candidates(
        &self,
        records: &[PeerRecord],
        sessions: &Sessions,
    ) -> Vec<String> {
        records
            .iter()
            .filter(|peer| {
                let own_gone = same_hash(&peer.identity_hash, self.fingerprint())
                    && !sessions.running.contains_key(&peer.destination_hash)
                    && sessions.gone.contains_key(&peer.destination_hash);
                !own_gone && peer.left_at.is_none() && !self.link_failed(&peer.destination_hash)
            })
            .map(|peer| peer.destination_hash.clone())
            .collect()
    }

    /// Asks the local rnsd again for the paths of the `held_path_candidates` among
    /// `records` that it holds and this node does not, so a listing built next reads them
    /// as routes.
    pub(crate) async fn refresh_listed_paths(
        &self,
        records: &[PeerRecord],
        sessions: &Sessions,
    ) -> PathTableRead {
        let candidates = self.held_path_candidates(records, sessions);
        #[cfg(test)]
        if let Some(source) = self.held_path_source() {
            return restore_held(source.as_ref(), self.route_book(), &candidates).await;
        }
        let Some(transport) = self.transport_handle().await else {
            return PathTableRead::Unanswered;
        };
        let routes = self.routes(&transport);
        restore_held(&routes, routes.book, &candidates).await
    }

    /// The listing refresh for every listed peer, most recently seen first and
    /// `PATH_REFRESH_MAX` at a time, so bulletins and card fetches, which skip a peer with
    /// no path, reach the peers filed before this run; whether every pass that needed
    /// rnsd's path table got its answer.
    pub(crate) async fn warm_held_paths(&self) -> bool {
        let mut records = self.listed_peers();
        records.sort_by_key(|peer| std::cmp::Reverse(peer.last_seen));
        let candidates = self.held_path_candidates(&records, &self.registered_sessions());
        #[cfg(test)]
        if let Some(source) = self.held_path_source() {
            return warm_held(source.as_ref(), self.route_book(), &candidates).await;
        }
        let Some(transport) = self.transport_handle().await else {
            return false;
        };
        let routes = self.routes(&transport);
        warm_held(&routes, routes.book, &candidates).await
    }

    /// Whether the last link attempt to `destination_hex` failed and the peer has neither
    /// linked nor announced since: `.mesh peers` reads it `no route`, and no request waits
    /// on a path request for it.
    pub(crate) fn link_failed(&self, destination_hex: &str) -> bool {
        canonical_hash(destination_hex).is_some_and(|hex| self.peers().link_failed(&hex))
    }

    /// How the peer at `destination_hex` had gone, as its row reads now: `None` for one
    /// that has neither said it left nor failed its last link, or that has no row.
    pub(crate) fn departure(&self, destination_hex: &str) -> Option<Departure> {
        let hex = canonical_hash(destination_hex)?;
        let peers = self.peers();
        Departure::of(&peers.get(&hex)?, peers.link_failed(&hex))
    }
}

/// The longest one listing or warm-up pass spends, in all, looking for the paths it lacks,
/// reading rnsd's path table, asking for paths and waiting for them. The path table read
/// gets what is left of it, not its own `PATH_READ_BUDGET`.
pub(crate) const PATH_REFRESH_WAIT: Duration = Duration::from_secs(2);
/// The most destinations one listing or warm-up pass asks rnsd for.
const PATH_REFRESH_MAX: usize = 32;
/// How often the paths asked for are looked for while waiting on them.
const PATH_REFRESH_POLL: Duration = Duration::from_millis(50);

/// What a held path refresh got from rnsd's path table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PathTableRead {
    /// The path table was read.
    Answered,
    /// Every candidate's path is held here already, so there was nothing to ask.
    NotNeeded,
    /// Nothing was read: rnsd is unknown or not this node's only way in, every missing
    /// path was asked for within the refresh gap, or the scan or the read ran out of time
    /// or the read failed.
    Unanswered,
}

/// Whether a held path warm-up is running and whether one has warmed the paths, so
/// warm-ups never stack and the join warm-up runs until a pass needed no answer it did
/// not get.
#[derive(Default)]
pub(crate) struct HeldPathWarmUp {
    warmed: AtomicBool,
    running: AtomicBool,
}

impl HeldPathWarmUp {
    /// Claims the next pass: `None` while one runs, and for the join warm-up (`once`) also
    /// once a pass has warmed the paths.
    pub(crate) fn claim(self: &Arc<Self>, once: bool) -> Option<WarmUpPass> {
        if once && self.warmed.load(Ordering::Acquire) {
            return None;
        }
        if self.running.swap(true, Ordering::AcqRel) {
            return None;
        }
        Some(WarmUpPass(Arc::clone(self)))
    }

    #[cfg(test)]
    pub(crate) fn warmed(&self) -> bool {
        self.warmed.load(Ordering::Acquire)
    }

    #[cfg(all(test, unix))]
    pub(crate) fn running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }
}

/// A claimed warm-up pass. Dropping it, finished or cancelled, lets the next one start.
pub(crate) struct WarmUpPass(Arc<HeldPathWarmUp>);

impl WarmUpPass {
    /// Ends the pass; `warmed` when no read it needed went unanswered, so the join warm-up
    /// is not run again.
    pub(crate) fn finish(self, warmed: bool) {
        if warmed {
            self.0.warmed.store(true, Ordering::Release);
        }
    }
}

impl Drop for WarmUpPass {
    fn drop(&mut self) {
        self.0.running.store(false, Ordering::Release);
    }
}

/// Where `restore_held` reads and asks for paths: this node's transport and the local
/// rnsd's path table.
#[async_trait]
pub(crate) trait HeldPathSource: Send + Sync {
    fn rnsd_known(&self) -> bool;
    /// Whether every interface of this node reaches the network through the local rnsd.
    fn own_via_rnsd(&self) -> bool;
    async fn has_path(&self, destination: &AddressHash) -> bool;
    async fn request_path(&self, destination: &AddressHash);
    async fn rnsd_holds(&self, wanted: &[AddressHash]) -> Option<HashSet<AddressHash>>;
}

#[async_trait]
impl HeldPathSource for Routes<'_> {
    fn rnsd_known(&self) -> bool {
        self.rnsd.is_some()
    }

    fn own_via_rnsd(&self) -> bool {
        self.own_via_rnsd
    }

    async fn has_path(&self, destination: &AddressHash) -> bool {
        self.transport.has_path(destination).await
    }

    async fn request_path(&self, destination: &AddressHash) {
        self.transport.request_path(destination, None, None).await;
    }

    async fn rnsd_holds(&self, wanted: &[AddressHash]) -> Option<HashSet<AddressHash>> {
        Routes::rnsd_holds(self, wanted).await
    }
}

/// Asks `source` for the paths among `candidates` it lacks and rnsd holds, at most
/// `PATH_REFRESH_MAX` of them in the order given and none asked within the book's refresh
/// gap, spending up to `PATH_REFRESH_WAIT` in all. The scan for missing paths stops at
/// the cap. Nothing is read from rnsd for paths held already or asked within the gap,
/// and nothing at all unless rnsd is known and is this node's only way into the network:
/// a path request elsewhere would go out over a LAN or a public relay. A missing path
/// another pass is still asking for is waited on within the same deadline, not asked
/// again. A claim whose request is never sent, or whose read is not answered, is given
/// back, also when the pass is dropped; a claim for a path rnsd does not hold, or one
/// asked for, is kept for the gap.
async fn restore_held(
    source: &dyn HeldPathSource,
    book: &RouteBook,
    candidates: &[String],
) -> PathTableRead {
    if !source.rnsd_known() || !source.own_via_rnsd() {
        return PathTableRead::Unanswered;
    }
    let started = tokio::time::Instant::now();
    let deadline = started + PATH_REFRESH_WAIT;
    let now = std::time::Instant::now();
    let mut any_missing = false;
    let mut claims = RefreshClaims {
        book,
        unsent: Vec::new(),
        sent: Vec::new(),
    };
    let mut watched = Vec::new();
    for candidate in candidates {
        if claims.unsent.len() == PATH_REFRESH_MAX {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            return PathTableRead::Unanswered;
        }
        let Some(hash) =
            canonical_hash(candidate).and_then(|hex| AddressHash::new_from_hex_string(&hex).ok())
        else {
            continue;
        };
        if source.has_path(&hash).await {
            continue;
        }
        any_missing = true;
        let destination = hash.to_hex_string();
        if book.claim_refresh(&destination, now) {
            claims.unsent.push(hash);
        } else if book.refresh_in_flight(&destination) {
            watched.push(hash);
        }
    }
    if claims.unsent.is_empty() {
        if !any_missing {
            return PathTableRead::NotNeeded;
        }
        await_paths(source, watched, deadline).await;
        return PathTableRead::Unanswered;
    }
    let Ok(Some(held)) = tokio::time::timeout_at(deadline, source.rnsd_holds(&claims.unsent)).await
    else {
        debug!(
            "Mesh got no answer from rnsd's path table for {} listed path(s)",
            claims.unsent.len()
        );
        return PathTableRead::Unanswered;
    };
    claims.unsent.retain(|hash| {
        let wanted = held.contains(hash);
        if !wanted {
            book.settle_refresh(&hash.to_hex_string());
        }
        wanted
    });
    // One at a time: each request holds the transport's interface lock while it sends.
    while let Some(&hash) = claims.unsent.first() {
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        source.request_path(&hash).await;
        claims.unsent.remove(0);
        claims.sent.push(hash);
    }
    let asked = claims.sent.len();
    if asked == 0 && watched.is_empty() {
        return PathTableRead::Answered;
    }
    let waited_on = watched.len();
    watched.extend_from_slice(&claims.sent);
    let restored = await_paths(source, watched, deadline).await;
    debug!(
        "Mesh asked rnsd for {asked} path(s) it holds and waited on {waited_on} asked \
         already: {restored} came back in {} ms",
        started.elapsed().as_millis()
    );
    PathTableRead::Answered
}

/// Polls for each path in `pending` until it arrives or `deadline` passes; how many
/// arrived.
async fn await_paths(
    source: &dyn HeldPathSource,
    mut pending: Vec<AddressHash>,
    deadline: tokio::time::Instant,
) -> usize {
    let mut restored = 0;
    while !pending.is_empty() {
        let mut unanswered = Vec::new();
        for hash in pending {
            if tokio::time::Instant::now() < deadline && source.has_path(&hash).await {
                restored += 1;
            } else {
                unanswered.push(hash);
            }
        }
        pending = unanswered;
        let at = tokio::time::Instant::now();
        if pending.is_empty() || at >= deadline {
            break;
        }
        tokio::time::sleep_until((at + PATH_REFRESH_POLL).min(deadline)).await;
    }
    restored
}

/// The refresh claims one `restore_held` pass holds. Dropping it, finished or
/// cancelled, gives back each claim whose request was not sent and ends the wait on the
/// rest.
struct RefreshClaims<'a> {
    book: &'a RouteBook,
    unsent: Vec<AddressHash>,
    sent: Vec<AddressHash>,
}

impl Drop for RefreshClaims<'_> {
    fn drop(&mut self) {
        for hash in &self.unsent {
            self.book.release_refresh(&hash.to_hex_string());
        }
        for hash in &self.sent {
            self.book.settle_refresh(&hash.to_hex_string());
        }
    }
}

/// `restore_held` over every one of `candidates`, `PATH_REFRESH_MAX` at a time; whether
/// no pass went unanswered. A warm-up that found every path held here already, or had
/// no candidates, has warmed them too.
async fn warm_held(source: &dyn HeldPathSource, book: &RouteBook, candidates: &[String]) -> bool {
    let mut warmed = true;
    for chunk in candidates.chunks(PATH_REFRESH_MAX) {
        if restore_held(source, book, chunk).await == PathTableRead::Unanswered {
            warmed = false;
        }
    }
    warmed
}

#[cfg(test)]
pub(crate) mod held_path_fake {
    use super::*;
    use std::collections::HashMap;

    /// A transport and rnsd stand-in: `held` is what rnsd's table holds, read after
    /// `read_delay` or not at all when `unreadable`, and a path asked for arrives after
    /// `answer_after` polls of it. Each path lookup takes `has_path_delay` and each request
    /// `send_delay`. By default rnsd is known and the only way in.
    #[derive(Default)]
    pub(crate) struct FakeSource {
        pub(crate) rnsd_unknown: bool,
        pub(crate) bypassed: bool,
        pub(crate) local: Mutex<HashSet<AddressHash>>,
        pub(crate) held: HashSet<AddressHash>,
        pub(crate) read_delay: Duration,
        pub(crate) has_path_delay: Duration,
        pub(crate) send_delay: Duration,
        pub(crate) unreadable: bool,
        pub(crate) answer_after: Option<usize>,
        pub(crate) polls: Mutex<HashMap<AddressHash, usize>>,
        pub(crate) reads: Mutex<usize>,
        pub(crate) requested: Mutex<Vec<AddressHash>>,
    }

    #[async_trait]
    impl HeldPathSource for FakeSource {
        fn rnsd_known(&self) -> bool {
            !self.rnsd_unknown
        }

        fn own_via_rnsd(&self) -> bool {
            !self.bypassed
        }

        async fn has_path(&self, destination: &AddressHash) -> bool {
            tokio::time::sleep(self.has_path_delay).await;
            if self.local.lock().contains(destination) {
                return true;
            }
            let Some(after) = self.answer_after else {
                return false;
            };
            let mut polls = self.polls.lock();
            let Some(seen) = polls.get_mut(destination) else {
                return false;
            };
            *seen += 1;
            if *seen > after {
                self.local.lock().insert(*destination);
                return true;
            }
            false
        }

        async fn request_path(&self, destination: &AddressHash) {
            tokio::time::sleep(self.send_delay).await;
            self.requested.lock().push(*destination);
            self.polls.lock().insert(*destination, 0);
        }

        async fn rnsd_holds(&self, wanted: &[AddressHash]) -> Option<HashSet<AddressHash>> {
            *self.reads.lock() += 1;
            tokio::time::sleep(self.read_delay).await;
            if self.unreadable {
                return None;
            }
            Some(
                wanted
                    .iter()
                    .filter(|hash| self.held.contains(*hash))
                    .copied()
                    .collect(),
            )
        }
    }
}

#[cfg(test)]
mod held_path_tests {
    use super::held_path_fake::FakeSource;
    use super::*;
    #[cfg(unix)]
    use std::collections::HashMap;

    fn hex(n: usize) -> String {
        format!("{n:032x}")
    }

    fn hash(n: usize) -> AddressHash {
        AddressHash::new_from_hex_string(&hex(n)).unwrap()
    }

    #[tokio::test]
    async fn a_path_held_here_already_reads_nothing_from_rnsd() {
        let source = FakeSource {
            local: Mutex::new(HashSet::from([hash(1)])),
            held: HashSet::from([hash(1)]),
            ..FakeSource::default()
        };
        let read = restore_held(&source, &RouteBook::default(), &[hex(1)]).await;
        assert_eq!(read, PathTableRead::NotNeeded);
        assert_eq!(*source.reads.lock(), 0, "no path table read");
        assert!(source.requested.lock().is_empty());
    }

    /// Unless rnsd is known and is this node's only way in, nothing is read from rnsd and
    /// no path is asked for, though rnsd holds the path.
    #[tokio::test]
    async fn nothing_is_asked_unless_rnsd_is_known_and_the_only_way_in() {
        for (rnsd_unknown, bypassed) in [(true, false), (false, true)] {
            let source = FakeSource {
                rnsd_unknown,
                bypassed,
                held: HashSet::from([hash(1)]),
                answer_after: Some(0),
                ..FakeSource::default()
            };
            let read = restore_held(&source, &RouteBook::default(), &[hex(1)]).await;
            let case = format!("rnsd unknown {rnsd_unknown}, bypassed {bypassed}");
            assert_eq!(read, PathTableRead::Unanswered, "{case}");
            assert_eq!(*source.reads.lock(), 0, "{case}: no path table read");
            assert!(source.requested.lock().is_empty(), "{case}: no request");
            assert!(source.local.lock().is_empty(), "{case}: no path came back");
        }
    }

    #[tokio::test]
    async fn only_a_path_rnsd_holds_is_asked_for_and_comes_back() {
        let source = FakeSource {
            held: HashSet::from([hash(1)]),
            answer_after: Some(1),
            ..FakeSource::default()
        };
        let read = restore_held(&source, &RouteBook::default(), &[hex(1), hex(2)]).await;
        assert_eq!(read, PathTableRead::Answered);
        assert_eq!(*source.local.lock(), HashSet::from([hash(1)]));
        assert_eq!(*source.requested.lock(), [hash(1)]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_second_listing_within_the_gap_does_not_ask_again() {
        let source = FakeSource {
            held: HashSet::from([hash(1)]),
            ..FakeSource::default()
        };
        let book = RouteBook::default();
        assert_eq!(
            restore_held(&source, &book, &[hex(1)]).await,
            PathTableRead::Answered
        );
        assert_eq!(
            restore_held(&source, &book, &[hex(1)]).await,
            PathTableRead::Unanswered
        );
        assert_eq!(*source.requested.lock(), [hash(1)]);
        assert_eq!(*source.reads.lock(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn many_unanswered_paths_share_one_wait_and_the_first_in_the_order_given_are_asked() {
        let candidates: Vec<String> = (1..=PATH_REFRESH_MAX + 8).map(hex).collect();
        let source = FakeSource {
            held: (1..=PATH_REFRESH_MAX + 8).map(hash).collect(),
            ..FakeSource::default()
        };
        let started = tokio::time::Instant::now();
        restore_held(&source, &RouteBook::default(), &candidates).await;
        assert!(source.local.lock().is_empty());
        assert!(
            started.elapsed() <= PATH_REFRESH_WAIT,
            "waited {:?}",
            started.elapsed()
        );
        let asked: Vec<AddressHash> = (1..=PATH_REFRESH_MAX).map(hash).collect();
        assert_eq!(*source.requested.lock(), asked);
    }

    /// A slow path table read comes out of the one wait: the polling that follows stops at
    /// the same deadline, and a read slower than the whole wait is given up.
    #[tokio::test(start_paused = true)]
    async fn a_slow_path_table_read_counts_against_the_one_wait() {
        for read_delay in [PATH_REFRESH_WAIT * 3 / 4, PATH_REFRESH_WAIT * 2] {
            let source = FakeSource {
                held: HashSet::from([hash(1)]),
                read_delay,
                ..FakeSource::default()
            };
            let started = tokio::time::Instant::now();
            let read = restore_held(&source, &RouteBook::default(), &[hex(1)]).await;
            let took = started.elapsed();
            assert!(
                took <= PATH_REFRESH_WAIT,
                "read taking {read_delay:?}: waited {took:?}"
            );
            if read_delay < PATH_REFRESH_WAIT {
                assert_eq!(read, PathTableRead::Answered);
                assert_eq!(*source.requested.lock(), [hash(1)]);
            } else {
                assert_eq!(read, PathTableRead::Unanswered);
                assert!(source.requested.lock().is_empty());
            }
        }
    }

    /// A warm-up asks for every listed path, `PATH_REFRESH_MAX` at a time with one path
    /// table read each, and is warmed unless a read it needed went unanswered: one that
    /// found every path held here already, or had nothing to warm, is warmed without
    /// reading.
    #[tokio::test(start_paused = true)]
    async fn a_warm_up_asks_every_candidate_a_batch_at_a_time() {
        let count = PATH_REFRESH_MAX + 8;
        let candidates: Vec<String> = (1..=count).map(hex).collect();
        let source = FakeSource {
            held: (1..=count).map(hash).collect(),
            answer_after: Some(0),
            ..FakeSource::default()
        };
        assert!(warm_held(&source, &RouteBook::default(), &candidates).await);
        assert_eq!(*source.reads.lock(), 2);
        let asked: Vec<AddressHash> = (1..=count).map(hash).collect();
        assert_eq!(*source.requested.lock(), asked);
        assert_eq!(source.local.lock().len(), count);

        let unread = FakeSource {
            held: HashSet::from([hash(1)]),
            unreadable: true,
            ..FakeSource::default()
        };
        assert!(!warm_held(&unread, &RouteBook::default(), &[hex(1)]).await);
        assert!(warm_held(&unread, &RouteBook::default(), &[]).await);
        assert_eq!(*unread.reads.lock(), 1);
        let all_here = FakeSource {
            local: Mutex::new(HashSet::from([hash(1)])),
            ..FakeSource::default()
        };
        assert!(warm_held(&all_here, &RouteBook::default(), &[hex(1)]).await);
        assert_eq!(*all_here.reads.lock(), 0);
    }

    /// A listing whose missing path another pass is asking for sends no request of its
    /// own but waits, within its own deadline, for the path that pass brings back.
    #[tokio::test(start_paused = true)]
    async fn a_listing_waits_on_a_path_another_pass_is_asking_for() {
        let source = FakeSource {
            held: HashSet::from([hash(1)]),
            answer_after: Some(10),
            ..FakeSource::default()
        };
        let book = RouteBook::default();
        let candidates = [hex(1)];
        let first = restore_held(&source, &book, &candidates);
        let concurrent = async {
            while !source.polls.lock().contains_key(&hash(1)) {
                tokio::time::sleep(PATH_REFRESH_POLL / 5).await;
            }
            let started = tokio::time::Instant::now();
            let read = restore_held(&source, &book, &candidates).await;
            let took = started.elapsed();
            assert!(
                source.local.lock().contains(&hash(1)),
                "returned before the path came back, after {took:?}"
            );
            assert!(took < PATH_REFRESH_WAIT, "waited {took:?}");
            read
        };
        let (first, concurrent) = tokio::join!(first, concurrent);
        assert_eq!(first, PathTableRead::Answered);
        assert_eq!(concurrent, PathTableRead::Unanswered);
        assert_eq!(*source.requested.lock(), [hash(1)], "asked once");
        assert_eq!(*source.reads.lock(), 1);
        assert!(!book.refresh_in_flight(&hex(1)));
    }

    /// A pass dropped while it reads rnsd's table gives its claims back, so the next
    /// listing asks again inside the gap.
    #[tokio::test(start_paused = true)]
    async fn a_dropped_pass_gives_back_the_claims_it_never_sent() {
        let source = FakeSource {
            held: HashSet::from([hash(1)]),
            read_delay: PATH_REFRESH_WAIT / 2,
            ..FakeSource::default()
        };
        let book = RouteBook::default();
        let cut = tokio::time::timeout(
            PATH_REFRESH_WAIT / 4,
            restore_held(&source, &book, &[hex(1)]),
        )
        .await;
        assert!(cut.is_err(), "the pass was still reading");
        assert!(book.claim_refresh(&hex(1), std::time::Instant::now()));
    }

    /// Slow path lookups and slow requests come out of the same wait as the read: the
    /// scan and the requests stop at the deadline, and a path not asked for by then is
    /// left for the next listing to ask.
    #[tokio::test(start_paused = true)]
    async fn a_slow_scan_or_slow_requests_stay_within_the_one_wait() {
        let count = PATH_REFRESH_MAX;
        let candidates: Vec<String> = (1..=count).map(hex).collect();
        let step = PATH_REFRESH_WAIT / 10;
        for (case, has_path_delay, send_delay) in [
            ("slow scan", step, Duration::ZERO),
            ("slow requests", Duration::ZERO, step),
        ] {
            let source = FakeSource {
                held: (1..=count).map(hash).collect(),
                has_path_delay,
                send_delay,
                ..FakeSource::default()
            };
            let book = RouteBook::default();
            let started = tokio::time::Instant::now();
            restore_held(&source, &book, &candidates).await;
            let took = started.elapsed();
            assert!(
                took <= PATH_REFRESH_WAIT + PATH_REFRESH_POLL,
                "{case}: waited {took:?}"
            );
            let asked = source.requested.lock().len();
            assert!(asked < count, "{case}: asked {asked}");
            let unasked = hex(count);
            assert!(
                book.claim_refresh(&unasked, std::time::Instant::now()),
                "{case}: a path never asked for is not throttled"
            );
        }
    }

    /// A read that is not answered gives its claims back, so the next listing inside the
    /// gap asks rnsd again.
    #[tokio::test(start_paused = true)]
    async fn an_unanswered_read_does_not_throttle_the_retry() {
        let unread = FakeSource {
            held: HashSet::from([hash(1)]),
            unreadable: true,
            ..FakeSource::default()
        };
        let book = RouteBook::default();
        assert_eq!(
            restore_held(&unread, &book, &[hex(1)]).await,
            PathTableRead::Unanswered
        );
        let source = FakeSource {
            held: HashSet::from([hash(1)]),
            ..FakeSource::default()
        };
        assert_eq!(
            restore_held(&source, &book, &[hex(1)]).await,
            PathTableRead::Answered
        );
        assert_eq!(*source.requested.lock(), [hash(1)]);
    }

    /// The join warm-up runs until a pass is answered and then not again, a reconnect
    /// warms again regardless, and no pass starts while another runs; a pass dropped
    /// unfinished, as on cancellation, lets the next one start.
    #[test]
    fn warm_ups_never_stack_and_the_join_warm_up_retries_until_answered() {
        let warm_up = Arc::new(HeldPathWarmUp::default());
        let pass = warm_up.claim(true).expect("the first join warm-up runs");
        assert!(warm_up.claim(true).is_none(), "a join warm-up is running");
        assert!(
            warm_up.claim(false).is_none(),
            "no reconnect warm-up on top"
        );
        pass.finish(false);
        assert!(!warm_up.warmed());

        let pass = warm_up.claim(true).expect("an unanswered pass is retried");
        drop(pass);
        assert!(!warm_up.warmed());

        warm_up.claim(true).unwrap().finish(true);
        assert!(warm_up.warmed());
        assert!(warm_up.claim(true).is_none(), "the join warm-up ran");
        assert!(warm_up.claim(false).is_some(), "a reconnect still warms");
    }

    /// A peer that said it was leaving, one whose last link failed and a session of yours
    /// that has ended are not listing candidates; and a node that reaches the network
    /// without rnsd asks for none of them.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_listing_asks_for_no_peer_that_left_failed_its_link_or_ended() {
        use crate::mesh::instances::InstanceRow;
        use crate::mesh::test_support::{FarewellTime, derived_sighting, started_runtime};

        let started = started_runtime("held-path-candidates").await;
        let runtime = &started.runtime;
        let now = SystemTime::now();
        let destinations: Vec<String> = ["live", "left", "failed", "ended"]
            .into_iter()
            .map(|aspect| {
                let sighting = derived_sighting(&format!("held-path-{aspect}"), None);
                let destination = sighting.destination_hash.clone();
                runtime.peers().observe(sighting, now);
                destination
            })
            .collect();
        let [live, left, failed, ended] = destinations.as_slice() else {
            unreachable!("four sightings were filed");
        };
        runtime
            .peers()
            .mark_left(left, FarewellTime::Stamped(now + Duration::from_millis(1)));
        runtime.peers().mark_link_failed(failed);
        let mut records: Vec<PeerRecord> = destinations
            .iter()
            .map(|destination| runtime.peers().get(destination).unwrap())
            .collect();
        records[3].identity_hash = runtime.fingerprint().to_string();
        let sessions = Sessions {
            running: HashMap::new(),
            gone: HashMap::from([(
                ended.clone(),
                InstanceRow::started_now(ended.clone(), "temp".to_string(), None),
            )]),
        };

        assert_eq!(
            runtime.held_path_candidates(&records, &sessions),
            std::slice::from_ref(live)
        );
        assert_eq!(
            runtime.refresh_listed_paths(&records, &sessions).await,
            PathTableRead::Unanswered
        );
    }

    /// The cap leaves the paths past `PATH_REFRESH_MAX` unclaimed, so the next listing,
    /// even inside the gap, asks for exactly those, and a third asks rnsd nothing at all.
    #[tokio::test(start_paused = true)]
    async fn paths_past_the_cap_are_asked_by_the_next_listing_not_throttled() {
        let count = PATH_REFRESH_MAX + 8;
        let candidates: Vec<String> = (1..=count).map(hex).collect();
        let source = FakeSource {
            held: (1..=count).map(hash).collect(),
            ..FakeSource::default()
        };
        let book = RouteBook::default();
        restore_held(&source, &book, &candidates).await;
        assert_eq!(
            restore_held(&source, &book, &candidates).await,
            PathTableRead::Answered
        );
        let asked: Vec<AddressHash> = (1..=count).map(hash).collect();
        assert_eq!(
            *source.requested.lock(),
            asked,
            "each path asked exactly once"
        );
        assert_eq!(*source.reads.lock(), 2);
        assert_eq!(
            restore_held(&source, &book, &candidates).await,
            PathTableRead::Unanswered
        );
        assert_eq!(
            *source.reads.lock(),
            2,
            "a fully throttled listing reads nothing"
        );
    }

    /// The gap is per destination, so a listing inside the gap still asks for a newly
    /// missing path while skipping the one asked already.
    #[tokio::test(start_paused = true)]
    async fn the_gap_skips_only_the_destination_asked_already() {
        let source = FakeSource {
            held: HashSet::from([hash(1), hash(2)]),
            ..FakeSource::default()
        };
        let book = RouteBook::default();
        restore_held(&source, &book, &[hex(1)]).await;
        assert_eq!(
            restore_held(&source, &book, &[hex(1), hex(2)]).await,
            PathTableRead::Answered
        );
        assert_eq!(*source.requested.lock(), [hash(1), hash(2)]);
    }

    /// A path that arrives part-way through the wait is picked up by the 50 ms polling
    /// and the listing returns then, not at the deadline; a listing whose missing paths
    /// rnsd does not hold returns without waiting.
    #[tokio::test(start_paused = true)]
    async fn a_late_path_is_polled_in_and_an_unheld_path_costs_no_wait() {
        let source = FakeSource {
            held: HashSet::from([hash(1)]),
            answer_after: Some(10),
            ..FakeSource::default()
        };
        let started = tokio::time::Instant::now();
        let read = restore_held(&source, &RouteBook::default(), &[hex(1)]).await;
        let took = started.elapsed();
        assert_eq!(read, PathTableRead::Answered);
        assert!(
            source.local.lock().contains(&hash(1)),
            "the late path came back"
        );
        assert!(
            took >= PATH_REFRESH_POLL * 9,
            "polled every 50 ms: {took:?}"
        );
        assert!(
            took < PATH_REFRESH_WAIT,
            "returned before the deadline: {took:?}"
        );

        let unheld = FakeSource::default();
        let started = tokio::time::Instant::now();
        let read = restore_held(&unheld, &RouteBook::default(), &[hex(1)]).await;
        assert_eq!(read, PathTableRead::Answered);
        assert_eq!(started.elapsed(), Duration::ZERO, "nothing to wait for");
        assert!(unheld.requested.lock().is_empty());
    }
}

/// The first sentences of every refusal for a destination the table knows but the network
/// could not route to; each surface adds what, if anything, was queued for it.
pub(crate) fn unreachable_head(destination: &str) -> String {
    format!("Session {destination} {}", unreachable_cause())
}

/// The sentence a "no answer" refusal adds after `unreachable_head` or `unreachable_cause`
/// when the peer announced recently: a session that crashes or loses its network sends no
/// goodbye, so a peer heard within `PEER_STALE_AFTER` that no longer answers has most
/// likely gone. Empty for a stale row or none, where the silence says nothing new.
pub(crate) fn left_mesh_hint(peer: Option<&PeerRecord>, now: SystemTime) -> &'static str {
    left_mesh_hint_when(peer.is_some_and(|peer| !peer.is_stale(now)))
}

#[cfg(test)]
mod left_mesh_hint_tests {
    use super::*;
    use crate::mesh::peers::PEER_STALE_AFTER;
    use crate::mesh::protocol::Compatibility;

    fn seen(ago: Duration, now: SystemTime) -> PeerRecord {
        PeerRecord {
            destination_hash: "ab".repeat(16),
            identity_hash: "cd".repeat(16),
            name_hash: String::new(),
            public_key: None,
            display_name: None,
            protocol_version: 1,
            compatibility: Compatibility::Compatible,
            hops: 1,
            first_seen: now - ago,
            last_seen: now - ago,
            left_at: None,
            served_instances: Default::default(),
        }
    }

    #[test]
    fn a_peer_heard_within_the_stale_window_may_have_left_the_mesh() {
        let now = SystemTime::now();
        let recent = seen(PEER_STALE_AFTER - Duration::from_secs(1), now);
        assert_eq!(
            left_mesh_hint(Some(&recent), now),
            " It may have left the mesh; a session that crashes or loses its network says nothing."
        );
    }

    #[test]
    fn a_stale_or_unknown_peer_gets_no_extra_sentence() {
        let now = SystemTime::now();
        let stale = seen(PEER_STALE_AFTER, now);
        assert_eq!(left_mesh_hint(Some(&stale), now), "");
        assert_eq!(left_mesh_hint(None, now), "");
    }

    /// `.mesh message` and `mesh__send` refuse an unroutable peer with `UnknownDestination`,
    /// which carries the same sentence when the peer was recently seen and none otherwise.
    #[test]
    fn the_message_refusal_adds_the_sentence_only_for_a_recent_peer() {
        let refusal = |recently_seen| {
            SendError::UnknownDestination {
                destination: "ab".repeat(16),
                recently_seen,
            }
            .to_string()
        };
        let recent = refusal(true);
        assert!(
            recent.contains("cannot reach. It may have left the mesh; a session that crashes or loses its network says nothing. Nothing was queued"),
            "{recent}"
        );
        let stale = refusal(false);
        assert!(!stale.contains("left the mesh"), "{stale}");
        assert!(
            stale.contains("cannot reach. Nothing was queued"),
            "{stale}"
        );
    }
}

/// Why asking the network for a destination the peer table lacks filed no row for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FirstContactMiss {
    /// Nothing announced the destination within `PATH_REQUEST_TIMEOUT`.
    NoAnswer,
    /// The destination announced, but the announce was not one a Coyote session sends.
    NotCoyote,
}

impl FirstContactMiss {
    /// The refusal every surface gives for this miss, naming the destination short.
    pub(crate) fn refusal(self, destination: &str) -> String {
        match self {
            Self::NoAnswer => unanswered_path_request(destination),
            Self::NotCoyote => answered_not_as_coyote(destination),
        }
    }
}

pub(crate) fn unanswered_path_request(destination: &str) -> String {
    format!(
        "Session {} did not answer within {} s: it may not be running, it may be on a network you have not joined, or it may not have announced itself yet (after a relay restart nothing can reach it until it does). Check the hash, or wait until it shows in `.mesh people list`.",
        short(destination),
        PATH_REQUEST_TIMEOUT.as_secs()
    )
}

pub(crate) fn answered_not_as_coyote(destination: &str) -> String {
    format!(
        "{} answered, but not as a Coyote session; check the hash.",
        short(destination)
    )
}

#[cfg(test)]
mod first_contact_refusal_tests {
    use super::*;

    #[test]
    fn both_first_contact_refusals_name_the_session_in_session_words() {
        let destination = "4b".repeat(16);
        assert_eq!(
            FirstContactMiss::NotCoyote.refusal(&destination),
            "4b4b4b4b answered, but not as a Coyote session; check the hash."
        );
        assert_eq!(
            FirstContactMiss::NoAnswer.refusal(&destination),
            format!(
                "Session 4b4b4b4b did not answer within {} s: it may not be running, it may be on a network you have not joined, or it may not have announced itself yet (after a relay restart nothing can reach it until it does). Check the hash, or wait until it shows in `.mesh people list`.",
                PATH_REQUEST_TIMEOUT.as_secs()
            )
        );
        for miss in [FirstContactMiss::NoAnswer, FirstContactMiss::NotCoyote] {
            let text = miss.refusal(&destination).to_ascii_lowercase();
            for word in ["node", "instance", "knock", "path request", "destination"] {
                assert!(!text.contains(word), "{word:?}: {text}");
            }
        }
    }
}

/// The cause part of `unreachable_head`, for a refusal that does not name the destination.
pub(crate) fn unreachable_cause() -> String {
    format!(
        "could not be reached: you asked the network for a route to it and got no answer within {} s (a relay that restarted has no path to it until it announces again). It may be offline or on a network you cannot reach.",
        PATH_REQUEST_TIMEOUT.as_secs()
    )
}

/// One inbound message put to the surface for admission. Beyond the signer, kind and
/// route, it carries what a refusal needs: the instance to answer, the id for the
/// correlation and the thread to inherit. A refusal never answers the question a reply names.
pub(crate) struct PeerAdmission<'a> {
    pub source_identity: &'a str,
    pub source_destination: &'a str,
    pub message_id: &'a str,
    pub kind: PeerKind,
    pub in_reply_to: Option<&'a str>,
    pub thread: Option<&'a str>,
    pub disposition: Option<Disposition>,
    pub via: PeerVia,
}

/// A farewell admitted on a link or fetched from a propagation node: the instance at
/// `source_destination` said it is leaving the mesh. `received_at` is this node's clock
/// when it arrived, taken before anything else ran. `sent_at` is the time the sender
/// stamped on it, never later than `received_at`, so a sender whose clock runs ahead
/// cannot post-date its mark. One that came over a link is ordered against the row's
/// latest presence by `received_at`; one fetched from a propagation node, which arrives
/// long after it was sent, by `sent_at`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Farewell {
    pub source_identity: String,
    pub source_destination: String,
    pub message_id: String,
    pub sent_at: SystemTime,
    pub received_at: SystemTime,
    pub via: PeerVia,
}

/// Where inbound peer messages land. Held weakly by the handler and the runtime: the
/// slot owns the runtime that owns both. `deliver_peer` may write the pending store, so
/// the request path runs it on a blocking thread; the fetch task calls it in place.
pub(crate) trait PeerSurface: Send + Sync {
    /// Counts one message from the sender against its hourly limit, and on a link first
    /// asks whether a message the envoy would run could run now: a sender with a run in
    /// flight, an already-spent token or cost window, or a full envoy queue is refused
    /// uncounted. `Err` means the message must not reach the envoy: a link caller
    /// refuses it, a store-and-forward caller files it with `file_peer`.
    fn admit_peer_message(&self, request: &PeerAdmission) -> Result<(), PeerRefusal>;
    fn deliver_peer(&self, message: PeerMessage);
    /// The inbox path only, for a message admission refused: the human still sees it,
    /// the envoy never does.
    fn file_peer(&self, message: PeerMessage);
    /// A farewell: the sender is marked as having left, and nothing is filed, counted or
    /// handed to the envoy.
    fn note_farewell(&self, farewell: Farewell);
    /// An instance marked left announced again or was heard over a link, which lifted the
    /// mark. The owner hears of it only when a question to it is still open.
    fn note_return(&self, _destination: &str) {}
    /// Lower-hex of the destination this node receives on right now; `None` while off.
    fn local_destination(&self) -> Option<String>;
    fn part_limits(&self) -> PartLimits {
        PartLimits::default()
    }
    /// Where an inline file part is written; `None` drops every inline file, counted.
    fn inbox_staging(&self) -> Option<InboxStaging> {
        None
    }
}

/// Serves `/message` to whoever the dispatcher has already let through: decodes and
/// bounds the body, hands the message to the surface and acknowledges by id. A sender
/// `admit_peer_message` refuses is answered `Throttled` before anything is delivered, so
/// it never earns an acknowledgement and nothing is filed. A surface that is gone means
/// the node is stopping, and a message nobody will read is left unacknowledged so the
/// sender falls back to storing it; so is one whose delivery thread failed, since nothing
/// says it landed. A farewell is acknowledged and noted before admission: it is presence,
/// so it is neither counted against the sender nor filed.
pub(crate) struct PeerMessageHandler {
    surface: Weak<dyn PeerSurface>,
}

impl PeerMessageHandler {
    pub(crate) fn new(surface: Weak<dyn PeerSurface>) -> Self {
        Self { surface }
    }
}

#[async_trait]
impl Handler for PeerMessageHandler {
    async fn handle(&self, request: AdmittedRequest) -> Reply {
        let received_at = SystemTime::now();
        let identity_hex = request.identity.address_hash.to_hex_string();
        let destination_hex = request.destination_hash.to_hex_string();
        let (id8, dest8) = (short(&identity_hex), short(&destination_hex));
        let link = request.link_id.to_hex_string();
        let received = ReceivedBody::received(&request.body, &request.body_bytes);
        let (mut body, sizes) = match from_received_body(&received) {
            Ok(read) => read,
            Err(why) => {
                debug!(
                    "Mesh message from {id8} (instance {dest8}) on link {link} refused: {}",
                    redact_hashes(why)
                );
                return Reply::Code(RefusalCode::InvalidData);
            }
        };
        let Some(surface) = self.surface.upgrade() else {
            debug!(
                "Mesh {} from {id8} (instance {dest8}) on link {link} dropped: the session slot behind the provider is gone",
                body.kind
            );
            return Reply::Silent;
        };
        // A farewell's raw fields must say leaving and survive the caps: fields that
        // break a cap take the presence with them, so the bulletin lands as an ordinary one.
        let raw_farewell = is_farewell(body.kind, body.fields.as_ref());
        let fields = kept_fields(body.fields.take(), sizes.fields);
        if raw_farewell && fields.is_some() {
            debug!(
                "Mesh farewell {} from {id8} (instance {dest8}) received on link {link}",
                body.id
            );
            let reply = Reply::Value(received_reply(&body.id));
            surface.note_farewell(Farewell {
                source_identity: identity_hex,
                source_destination: destination_hex,
                message_id: body.id,
                sent_at: farewell_sent_at(body.timestamp, received_at),
                received_at,
                via: PeerVia::Direct,
            });
            return reply;
        }
        let admission = PeerAdmission {
            source_identity: &identity_hex,
            source_destination: &destination_hex,
            message_id: &body.id,
            kind: body.kind,
            in_reply_to: body.in_reply_to.as_deref(),
            thread: body.thread.as_deref(),
            disposition: body.disposition,
            via: PeerVia::Direct,
        };
        if let Err(refusal) = surface.admit_peer_message(&admission) {
            debug!(
                "Mesh {} {} from {id8} (instance {dest8}) on link {link} refused with Throttled: {} (retry after {} s)",
                body.kind,
                body.id,
                refusal.reason.as_str(),
                refusal.retry_after.as_secs()
            );
            return Reply::Code(RefusalCode::Throttled);
        }
        // The sender checks the acknowledgement against the id it sent, so the raw wire
        // id is echoed; the alphabet check in `from_received_body` has already bounded it.
        let id = body.id.clone();
        let kind = body.kind;
        let raw = RawPeerMessage::arrived(
            Arrival {
                source_identity: identity_hex.clone(),
                source_destination: destination_hex.clone(),
                destination: surface.local_destination().unwrap_or_default(),
                sent_at: body.timestamp,
                via: PeerVia::Direct,
            },
            DecodedBody::from(body),
        );
        debug!("Mesh {kind} {id} from {id8} (instance {dest8}) received on link {link}");
        // Staging an inline file writes to disk, so the sanitising runs off the request
        // loop with the delivery.
        let delivered = tokio::task::spawn_blocking(move || {
            let message = PeerMessage::new_with_fields(
                raw,
                fields,
                &sizes.parts,
                &surface.part_limits(),
                surface.inbox_staging().as_ref(),
            );
            surface.deliver_peer(message)
        })
        .await;
        match delivered {
            Ok(()) => Reply::Value(received_reply(&id)),
            Err(err) => {
                warn!(
                    "Mesh message {id} from {id8} (instance {dest8}) was not delivered to the session: {}; leaving it unacknowledged so the peer stores it instead",
                    redact_hashes(&err.to_string())
                );
                Reply::Silent
            }
        }
    }
}

/// An `InboundSink` in front of another: fetched peer messages go to the surface once the
/// trust list allows the instance they name, everything else to `inner`. A payload typed
/// as a peer message is never a plain message, so a malformed or untrusted one is dropped
/// rather than forwarded. As on the link and knock paths, an unknown or blocked signer is
/// dropped before any record is consulted; past that gate the verdict is
/// `admit_stored_origin`'s, so a message naming an instance bound to another identity
/// marks the record and tells the human as a link request would, whichever way it is
/// judged.
///
/// A sender over its hourly limit still has its message filed in the inbox, without an
/// envoy run. Store-and-forward has no link to carry a refusal code back on, so the
/// surface answers the first refusal of each reason in the hour with a typed reply and
/// prints its line for the person at the keyboard.
pub(crate) struct PeerRouting<'a> {
    pub trust: &'a TrustStore,
    pub surface: Option<Arc<dyn PeerSurface>>,
    pub inner: &'a dyn InboundSink,
}

impl InboundSink for PeerRouting<'_> {
    fn deliver(&self, message: InboundMessage) -> Delivery {
        let id8 = short(&message.source_identity_hash);
        // The sending instance and the local destination are filled in below, once the
        // signer's identity has been read and the surface found.
        let (peer, sizes) = decode_received_peer_lxmf(&message);
        let (name_hash, mut raw) = match peer {
            PeerLxmf::NotAPeer => return self.inner.deliver(message),
            PeerLxmf::Malformed(why) => {
                debug!(
                    "Propagated peer message from {id8} dropped: {}",
                    redact_hashes(why)
                );
                return Delivery::Dropped;
            }
            PeerLxmf::Peer(peer) => {
                let peer = *peer;
                (
                    peer.name_hash,
                    RawPeerMessage::arrived(
                        Arrival {
                            source_identity: message.source_identity_hash.clone(),
                            source_destination: String::new(),
                            destination: String::new(),
                            sent_at: Some(message.timestamp),
                            via: PeerVia::StoreAndForward,
                        },
                        DecodedBody::from(peer),
                    ),
                )
            }
        };
        let kind = raw.kind;
        let judgement = match self.trust.admit_stored_origin(
            &message.source_identity_hash,
            &name_hash,
            SystemTime::now,
        ) {
            StoredOrigin::Malformed => {
                debug!(
                    "Propagated peer message from {id8} dropped: the signer's hash is malformed"
                );
                return Delivery::Dropped;
            }
            StoredOrigin::Dropped(reason) => {
                debug!(
                    "Propagated {kind} from {id8} dropped: {} identity",
                    reason.as_str()
                );
                return Delivery::Dropped;
            }
            StoredOrigin::Judged(judgement) => judgement,
        };
        let now = judgement.now();
        raw.source_destination = judgement.origin.destination.to_hex_string();
        let dest8 = short(&raw.source_destination).to_string();
        judgement.mark(&message.source_identity_hash, &hex_lower(&name_hash));
        if judgement.origin.verdict.decision != Decision::Allow {
            debug!("Propagated {kind} from {id8} dropped: instance {dest8} is not trusted");
            return Delivery::Dropped;
        }
        let Some(surface) = &self.surface else {
            debug!(
                "Propagated {kind} from {id8} (instance {dest8}) dropped: the session slot is gone"
            );
            return Delivery::Dropped;
        };
        // Judged as on a link.
        let raw_farewell = is_farewell(kind, raw.fields.as_ref());
        let fields = kept_fields(raw.fields.take(), sizes.fields);
        if raw_farewell && fields.is_some() {
            debug!(
                "Propagated farewell {} from {id8} (instance {dest8}) taken as presence",
                raw.message_id
            );
            surface.note_farewell(Farewell {
                source_identity: raw.source_identity,
                source_destination: raw.source_destination,
                message_id: raw.message_id,
                sent_at: farewell_sent_at(Some(message.timestamp), now),
                received_at: now,
                via: PeerVia::StoreAndForward,
            });
            return Delivery::Presence;
        }
        let admission = PeerAdmission {
            source_identity: &message.source_identity_hash,
            source_destination: &raw.source_destination,
            message_id: &raw.message_id,
            kind,
            in_reply_to: raw.in_reply_to.as_deref(),
            thread: raw.thread.as_deref(),
            disposition: raw.disposition,
            via: PeerVia::StoreAndForward,
        };
        let admitted = surface.admit_peer_message(&admission);
        raw.destination = surface.local_destination().unwrap_or_default();
        let staging = match admitted {
            Ok(()) => surface.inbox_staging(),
            Err(_) => None,
        };
        let peer = PeerMessage::new_with_fields(
            raw,
            fields,
            &sizes.parts,
            &surface.part_limits(),
            staging.as_ref(),
        );
        if let Err(refusal) = admitted {
            debug!(
                "Propagated {kind} {} from {id8} (instance {dest8}) over its limit: {}; filed in the inbox without an envoy run and without staging its inline files, the surface answers the first refusal of the hour",
                peer.message_id,
                refusal.reason.as_str()
            );
            surface.file_peer(peer);
            return Delivery::Delivered;
        }
        debug!(
            "Propagated {kind} {} from {id8} (instance {dest8}) received",
            peer.message_id
        );
        surface.deliver_peer(peer);
        Delivery::Delivered
    }
}

/// The propagation node keeps one mailbox per identity, so every session of it fetches
/// the same held messages. A reply to a question another session asked, or in a thread
/// another session had, is that session's: it is left on the node for it, as
/// `pending::sibling_owner` decides from the sessions' own files on `cache_dir`. Every
/// other message, a reply this session owns and a reply no session owns are taken here
/// as before.
pub(crate) struct RepliesForOtherSessions {
    pub cache_dir: PathBuf,
    pub instance_id: String,
}

impl HoldPolicy for RepliesForOtherSessions {
    fn leave_on_node(&self, message: &InboundMessage) -> Option<String> {
        let PeerLxmf::Peer(peer) = decode_peer_lxmf(message) else {
            return None;
        };
        if peer.kind != PeerKind::Reply {
            return None;
        }
        let in_reply_to = peer.in_reply_to.as_deref()?;
        let owner = sibling_owner(
            &self.cache_dir,
            &self.instance_id,
            in_reply_to,
            peer.thread.as_deref(),
            &message.source_identity_hash,
            SystemTime::now(),
        )?;
        Some(format!(
            "session {}, whose question or thread reply {} answers",
            short(&owner),
            peer.id
        ))
    }
}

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

#[derive(Default)]
struct PeerInboxState {
    entries: VecDeque<(u64, Envelope)>,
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

/// The peer messages this session received, kept as a ring of `PEER_INBOX_CAPACITY`
/// entries, each numbered in arrival order, and read by two readers that never take
/// messages from each other: the person at the keyboard (`messaging inbox`) and the
/// model (`mesh__check_inbox`). Each reader keeps how far it has read and how many
/// entries were evicted before it saw them. Reading removes nothing; an entry leaves
/// when the ring is full or when the human clears entries the model has also read.
/// Both marks only move forward, so the oldest entry is always the one most read: the
/// ring evicts it, and every reader that had not seen it counts the loss.
#[derive(Default)]
pub(crate) struct PeerInbox {
    state: Mutex<PeerInboxState>,
}

impl PeerInbox {
    pub(crate) fn deliver(&self, message: PeerMessage) {
        let envelope = Envelope {
            from: message.source_destination.clone(),
            to: message.destination.clone(),
            payload: EnvelopePayload::Peer(Box::new(message)),
            timestamp: chrono::Utc::now(),
        };
        let mut state = self.state.lock();
        if state.entries.len() >= PEER_INBOX_CAPACITY
            && let Some((seq, _)) = state.entries.pop_front()
        {
            let unseen_by_human = seq > state.human.seen;
            let unseen_by_model = seq > state.model.seen;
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
        state.entries.push_back((seq, envelope));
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
            .find_map(|(_, envelope)| match &envelope.payload {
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
            .filter(|(seq, _)| *seq > hidden)
            .map(|(seq, envelope)| InboxEntry {
                envelope: envelope.clone(),
                new: *seq > seen,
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
            .filter(|(seq, _)| *seq > seen)
            .map(|(_, envelope)| envelope.clone())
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
        for (seq, _) in state
            .entries
            .iter()
            .filter(|(seq, _)| *seq > state.hidden_from_human)
        {
            view.shown += 1;
            if *seq > state.human.seen {
                view.unseen += 1;
            }
            if *seq > state.model.seen {
                view.unread_by_model += 1;
            }
        }
        view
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
            .retain(|(seq, _)| *seq > view.through || *seq > model_seen);
        state.human.seen = state.human.seen.max(view.through);
        state.hidden_from_human = hidden.max(view.through);
        state
            .entries
            .iter()
            .filter(|(seq, _)| *seq > hidden && *seq <= view.through)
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
            .map(|(_, envelope)| envelope)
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

#[cfg(test)]
mod no_answer_tests {
    #[cfg(unix)]
    use super::*;
    #[cfg(unix)]
    use crate::mesh::test_support::beside_a_stub_that_does_not_know_it;

    /// A wait that ran out on this node's side, or with the peer's answer still arriving,
    /// is told as the retry, never as the peer being unreachable.
    #[test]
    fn a_wait_short_of_silence_reads_as_the_retry_not_unreachable() {
        use super::SendError;
        use crate::mesh::request::{RequestError, request_remedy};
        use std::time::Duration;

        let (path, after) = ("/message".to_string(), Duration::from_secs(15));
        for err in [
            RequestError::LocalTimeout {
                path: path.clone(),
                after,
            },
            RequestError::IdentifyTimeout {
                path: path.clone(),
                after,
            },
            RequestError::ResponseIncomplete { path, after },
            RequestError::LinkDropped,
        ] {
            let remedy = request_remedy(&err);
            let text = SendError::Direct(err).to_string();
            assert!(text.ends_with(remedy), "{text}");
            assert!(!text.contains("unreachable"), "{text}");
        }
    }

    #[cfg(unix)]
    fn quick() -> PeerSendOptions {
        PeerSendOptions {
            request: RequestOptions {
                request_timeout: Duration::from_secs(2),
                link_timeout: Duration::from_secs(2),
                path_requested: false,
                foreground: false,
                first_contact: false,
            },
            propagation: PropagationOptions::default(),
            store_and_forward: true,
        }
    }

    #[cfg(unix)]
    fn hello() -> OutboundPeer {
        OutboundPeer::new(PeerKind::Message, "hello", None, None, None).unwrap()
    }

    /// The link came up and the peer said nothing, and no propagation node is known: the
    /// send names the silence, the remedy on the peer's side, and that nothing was queued.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_silent_peer_with_no_propagation_node_is_reported_as_no_answer() {
        let (stub, started, slot) = beside_a_stub_that_does_not_know_it("message-no-answer").await;
        let runtime = &started.runtime;
        let to = stub.destination_hex();
        assert!(runtime.propagation_nodes().select().is_err());

        let err = runtime
            .send_peer_with(&to, &hello(), quick())
            .await
            .unwrap_err();

        let own = runtime.current_destination_hash();
        let who = runtime
            .owner_namer()
            .who(runtime.identity_at(&to).as_deref(), &to)
            .to_string();
        assert_eq!(
            err,
            SendError::Declined(PeerDecline::silent(&to, own.clone()).named(Some(&who)))
        );
        assert_eq!(
            err.to_string(),
            format!(
                "no answer from \"{who}\": most likely it has not trusted this session ({own}). Its user can run .mesh access trust session {own} (or .mesh access unblock session {own} if they blocked this session). Nothing was queued, because no propagation node is known yet to hold the message for it; `.mesh people list` lists the sessions you have heard.",
            )
        );
        assert_eq!(err.class(), "no_answer");
        assert!(stub.seen().is_empty(), "{:?}", stub.seen());
        assert!(slot.stop().await.unwrap());
        stub.stop().await;
    }

    /// A peer that knows this identity but has not trusted this instance answers
    /// `NoAccess`, and that answer keeps the refusal sentence.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_no_access_answer_keeps_the_refusal_sentence() {
        let (stub, started, slot) = beside_a_stub_that_does_not_know_it("message-no-access").await;
        let runtime = &started.runtime;
        stub.know_identity(runtime.fingerprint());
        let to = stub.destination_hex();

        let err = runtime
            .send_peer_with(&to, &hello(), quick())
            .await
            .unwrap_err();

        let refusal = runtime.decline(DeclineKind::Refused, &to);
        assert_eq!(err, SendError::Declined(refusal.clone()));
        assert_eq!(err.to_string(), refusal.to_string());
        assert!(err.to_string().contains(" refused the request: "), "{err}");
        assert!(slot.stop().await.unwrap());
        stub.stop().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::destination_address;
    use crate::mesh::events::env_value;
    use crate::mesh::knock::{
        KNOCK_TYPE, KnockIntro, KnockSurface, RecordingSurface as KeyChangeSurface, knock_message,
    };
    use crate::mesh::limits::{PeerLimitConfig, PeerLimits, RefusalReason};
    use crate::mesh::propagation::{build_signed_message, lxmf_delivery_hash};
    use crate::mesh::request::{PathHash, RequestId};
    use crate::mesh::test_support::{TempDir, TrustList};
    use crate::mesh::wire_extent::array_items;
    use crate::supervisor::notification::MESH_EVENTS_DROPPED_EVENT;

    use lxmf_core::constants::{
        DESTINATION_LENGTH, FIELD_CUSTOM_DATA, FIELD_CUSTOM_TYPE, SIGNATURE_LENGTH,
    };
    use lxmf_core::identity::PrivateIdentity as LxmfIdentity;
    use rns_transport::destination::link::LinkId;
    use rns_transport::identity::PrivateIdentity;
    use rns_transport::rand_core::OsRng;
    use std::io::Cursor;
    use std::time::Instant;

    fn hash_of(seed: &str) -> String {
        let mut bytes = [0u8; 16];
        for (slot, byte) in bytes.iter_mut().zip(seed.bytes()) {
            *slot = byte;
        }
        hex_lower(&bytes)
    }

    fn raw(content: &str) -> RawPeerMessage {
        RawPeerMessage {
            source_identity: hash_of("identity"),
            source_destination: hash_of("instance"),
            destination: hash_of("me"),
            content: content.to_string(),
            message_id: "id-1".to_string(),
            ..RawPeerMessage::fixture()
        }
    }

    fn inbound(
        fields: Option<Value>,
        title: Option<Vec<u8>>,
        content: Option<Vec<u8>>,
        source: &str,
    ) -> InboundMessage {
        InboundMessage {
            transient_id: [1u8; 32],
            message_id: [2u8; 32],
            source_identity_hash: source.to_string(),
            source_delivery_hash: hash_of("delivery"),
            timestamp: 1_700_000_000.0,
            title,
            content,
            fields,
            raw_fields: None,
            stamp_value: None,
        }
    }

    fn outbound(kind: PeerKind, content: &str) -> OutboundPeer {
        OutboundPeer::new(kind, content, None, None, None).unwrap()
    }

    fn round_trip(value: &Value) -> Value {
        let mut packed = Vec::new();
        rmpv::encode::write_value(&mut packed, value).unwrap();
        rmpv::decode::read_value(&mut Cursor::new(packed)).unwrap()
    }

    #[test]
    fn new_keeps_every_raw_fixture_value_so_fixture_matches_new_of_raw_fixture() {
        let raw = RawPeerMessage::fixture();
        let msg = PeerMessage::fixture();
        assert_eq!(PeerMessage::new(RawPeerMessage::fixture()), msg);
        assert_eq!(msg.source_identity, raw.source_identity);
        assert_eq!(msg.source_destination, raw.source_destination);
        assert_eq!(msg.destination, raw.destination);
        assert_eq!(msg.title, raw.title);
        assert_eq!(msg.content, raw.content);
        assert_eq!(msg.fields, raw.fields);
        assert_eq!(msg.timestamp, raw.timestamp);
        assert_eq!(msg.message_id, raw.message_id);
        assert_eq!(msg.in_reply_to, raw.in_reply_to);
        assert_eq!(msg.kind, raw.kind);
        assert_eq!(msg.via, raw.via);
        assert_eq!(msg.thread, raw.thread);
        assert_eq!(msg.disposition, raw.disposition);
        assert_eq!(msg.retry_after, raw.retry_after);
        assert!(raw.parts.is_empty());
        assert!(msg.parts.is_empty());
        assert_eq!(msg.dropped_parts, 0);
    }

    #[test]
    fn peer_message_new_caps_and_sanitises_every_peer_string() {
        let deep = (0..PEER_FIELDS_MAX_DEPTH + 1).fold(
            serde_json::json!(1),
            |inner, _| serde_json::json!({ "n": inner }),
        );
        let message = PeerMessage::new(RawPeerMessage {
            title: Some(format!(
                "\u{1b}[31mT\u{1b}[0m{}",
                "t".repeat(PEER_TITLE_MAX_CHARS)
            )),
            content: format!("hi\u{202E}\r\nthere{}", "x".repeat(PEER_CONTENT_MAX_CHARS)),
            fields: Some(deep.clone()),
            message_id: format!("\u{1b}[2J{}", "i".repeat(PEER_ID_MAX_CHARS + 5)),
            in_reply_to: Some("\u{7}".to_string()),
            ..raw("")
        });

        assert_eq!(
            message.title.as_deref().unwrap().chars().count(),
            PEER_TITLE_MAX_CHARS
        );
        assert!(message.title.as_deref().unwrap().starts_with("Tttt"));
        assert!(
            message.content.starts_with("hi  there"),
            "{:?}",
            message.content
        );
        assert_eq!(message.content.chars().count(), PEER_CONTENT_MAX_CHARS);
        assert!(!message.content.contains('\u{202E}'));
        assert_eq!(message.message_id, "i".repeat(PEER_ID_MAX_CHARS));
        assert_eq!(
            message.in_reply_to, None,
            "an id that cleans to nothing is none"
        );
        assert_eq!(
            message.fields, None,
            "too deep is dropped, the message kept"
        );

        let large = serde_json::json!({ "blob": "b".repeat(PEER_FIELDS_MAX_BYTES) });
        assert_eq!(
            PeerMessage::new(RawPeerMessage {
                fields: Some(large),
                ..raw("x")
            })
            .fields,
            None
        );

        let hostile = serde_json::json!({
            "k\u{1b}[1mkey": ["\u{1b}[31mred\u{1b}[0m", { "n": "a\u{200B}b" }],
            "": 7,
            "ok": true,
        });
        let cleaned = PeerMessage::new(RawPeerMessage {
            fields: Some(hostile),
            ..raw("x")
        })
        .fields
        .unwrap();
        assert_eq!(
            cleaned,
            serde_json::json!({ "kkey": ["red", { "n": "ab" }], "": 7, "ok": true })
        );

        let at_depth = (0..PEER_FIELDS_MAX_DEPTH - 1).fold(
            serde_json::json!("leaf"),
            |inner, _| serde_json::json!({ "n": inner }),
        );
        assert!(
            PeerMessage::new(RawPeerMessage {
                fields: Some(at_depth.clone()),
                ..raw("x")
            })
            .fields
            .is_some()
        );

        let blank = PeerMessage::new(raw("  \u{1b}[2J \n"));
        assert_eq!(blank.content, "");
        assert_eq!(
            blank.summary_line(None).plain(),
            format!("{} says: (no text)", &hash_of("instance")[..8])
        );

        for bad_clock in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let message = PeerMessage::new(RawPeerMessage {
                timestamp: bad_clock,
                ..raw("x")
            });
            assert_eq!(message.timestamp, 0.0, "{bad_clock}");
        }
    }

    #[test]
    fn summary_line_names_the_peer_and_keeps_to_one_capped_line() {
        let message = PeerMessage::new(RawPeerMessage {
            kind: PeerKind::Ask,
            content: format!("first line\nsecond {}", "w".repeat(PEER_LINE_MAX_CHARS)),
            ..raw("")
        });
        let line = message.summary_line(Some("Bea\u{1b}[2Jtrice")).plain();
        assert_eq!(
            line, "Beatrice asks: first line second... (full text: .mesh messaging inbox)",
            "the run of w's does not fit beside the first words, so the cut lands after them"
        );

        for (kind, verb) in [
            (PeerKind::Message, "says"),
            (PeerKind::Reply, "replies"),
            (PeerKind::Bulletin, "announces"),
        ] {
            let message = PeerMessage::new(RawPeerMessage { kind, ..raw("yo") });
            assert_eq!(
                message.summary_line(Some("  ")).plain(),
                format!("{} {verb}: yo", &hash_of("instance")[..8])
            );
        }
        let titled = PeerMessage::new(RawPeerMessage {
            title: Some("Subject".into()),
            ..raw("")
        });
        assert_eq!(
            titled.summary_line(None).plain(),
            format!("{} says: Subject", &hash_of("instance")[..8])
        );
    }

    #[test]
    fn summary_line_points_at_the_inbox_only_when_the_words_were_cut() {
        // Eleven-letter words: character 160 falls inside the fourteenth word, so a cut
        // on the budget alone and a cut on the last word boundary differ.
        let long = (0..30)
            .map(|i| format!("word{i:07}"))
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(long.chars().count(), 359);
        assert_eq!(long.chars().nth(PEER_LINE_MAX_CHARS), Some('0'));
        let message = PeerMessage::new(RawPeerMessage {
            content: long,
            ..raw("")
        });
        let line = message.summary_line(Some("Bea")).plain();
        assert!(
            line.ends_with("... (full text: .mesh messaging inbox)"),
            "{line}"
        );
        let words = line
            .strip_prefix("Bea says: ")
            .and_then(|rest| rest.strip_suffix("... (full text: .mesh messaging inbox)"))
            .unwrap();
        let kept = (0..13)
            .map(|i| format!("word{i:07}"))
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(kept.chars().count(), 155);
        assert_eq!(words, kept);
        assert!(words.chars().count() < PEER_LINE_MAX_CHARS, "{words}");
        assert!(words.ends_with(char::is_alphanumeric), "{words}");

        let exact = (0..32)
            .map(|i| format!("w{i:03}"))
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(exact.chars().count(), PEER_LINE_MAX_CHARS - 1);
        let message = PeerMessage::new(RawPeerMessage {
            content: format!("{exact}x"),
            ..raw("")
        });
        let line = message.summary_line(Some("Bea")).plain();
        assert_eq!(line, format!("Bea says: {exact}x"));
        assert!(!line.contains("..."));
    }

    /// A message with no content shows its title; admission already holds a title to
    /// `PEER_TITLE_MAX_CHARS`, under the line budget, so a title-only line is never cut
    /// and never carries the pointer. A content cut whose last kept word ends in
    /// punctuation keeps that punctuation before the marker, and the blanks before the
    /// word that did not fit (spaces, a tab) all go, so the kept text never ends on one.
    #[test]
    fn summary_line_keeps_a_title_only_line_whole_and_cuts_content_after_punctuation() {
        let long_title = (0..60)
            .map(|i| format!("t{i:03}"))
            .collect::<Vec<_>>()
            .join(" ");
        let message = PeerMessage::new(RawPeerMessage {
            title: Some(long_title),
            ..raw("")
        });
        const _: () = assert!(PEER_TITLE_MAX_CHARS < PEER_LINE_MAX_CHARS);
        let kept = (0..24)
            .map(|i| format!("t{i:03}"))
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(kept.chars().count(), PEER_TITLE_MAX_CHARS - 1);
        let line = message.summary_line(None).plain();
        assert_eq!(line, format!("{} says: {kept}", &hash_of("instance")[..8]));
        assert!(!line.contains("..."), "{line}");

        let short_title = PeerMessage::new(RawPeerMessage {
            title: Some("short title".to_string()),
            ..raw("")
        });
        assert_eq!(
            short_title.summary_line(Some("Bea")).plain(),
            "Bea says: short title"
        );

        // 150 characters, then a comma, then three spaces and a tab, then a word that
        // straddles the budget: the cut keeps the comma and drops every blank before
        // `...`, and none of the word that did not fit survives.
        let punctuated = format!("{}, \t  {}", "p".repeat(150), "q".repeat(20));
        assert_eq!(punctuated.chars().nth(160), Some('q'));
        let message = PeerMessage::new(RawPeerMessage {
            content: punctuated,
            ..raw("")
        });
        let line = message.summary_line(Some("Bea")).plain();
        assert_eq!(
            line,
            format!(
                "Bea says: {},... (full text: .mesh messaging inbox)",
                "p".repeat(150)
            )
        );
    }

    mod summary_prefix_tests {
        use super::*;
        use crate::config::CommandPrefix;

        #[test]
        fn the_peers_name_and_words_keep_their_dots_while_the_pointer_slashes() {
            let message = PeerMessage::new(RawPeerMessage {
                content: format!(".session list {}", "w".repeat(PEER_LINE_MAX_CHARS)),
                ..raw("")
            });
            let line = message
                .summary_line_with_tail(Some(".info"), "; run .mesh messaging send")
                .render(CommandPrefix::Slash);
            assert!(line.starts_with(".info says: .session list"), "{line}");
            assert!(
                line.ends_with("...; run /mesh messaging send (full text: /mesh messaging inbox)"),
                "{line}"
            );
        }
    }

    mod sentence_cut_tests {
        use super::*;

        #[test]
        fn the_full_text_pointer_follows_a_cut_that_lands_after_a_sentence() {
            let sentence = format!("{}.", "p".repeat(150));
            let message = PeerMessage::new(RawPeerMessage {
                content: format!("{sentence} {}", "q".repeat(20)),
                ..raw("")
            });
            assert_eq!(
                message.summary_line(Some("Bea")).plain(),
                format!(
                    "Bea says: {}... (full text: .mesh messaging inbox)",
                    "p".repeat(150)
                )
            );
        }
    }

    mod throttle_wording_tests {
        use super::*;

        #[test]
        fn a_throttled_message_names_the_peer_and_says_to_try_again_in_a_minute() {
            let destination = hash_of("busy peer");
            assert_eq!(
                SendError::Throttled {
                    destination: destination.clone(),
                }
                .to_string(),
                format!(
                    "{} refused it: it is already answering a message from you (one at a time per user). Try again in a minute.",
                    &destination[..8]
                )
            );
        }
    }

    #[test]
    fn outbound_refuses_over_long_text_and_bad_fields_and_mints_an_id() {
        let err = OutboundPeer::new(
            PeerKind::Message,
            &"x".repeat(PEER_CONTENT_MAX_CHARS + 1),
            None,
            None,
            None,
        )
        .unwrap_err();
        assert_eq!(
            err,
            SendError::ContentTooLong {
                chars: PEER_CONTENT_MAX_CHARS + 1,
                max: PEER_CONTENT_MAX_CHARS
            }
        );
        assert_eq!(
            err.to_string(),
            format!(
                "The message is {} characters, above the {PEER_CONTENT_MAX_CHARS}-character limit; shorten it and send it again",
                PEER_CONTENT_MAX_CHARS + 1
            )
        );
        let err = OutboundPeer::new(
            PeerKind::Message,
            "hi",
            Some(&"t".repeat(PEER_TITLE_MAX_CHARS + 1)),
            None,
            None,
        )
        .unwrap_err();
        assert_eq!(
            err,
            SendError::TitleTooLong {
                chars: PEER_TITLE_MAX_CHARS + 1,
                max: PEER_TITLE_MAX_CHARS
            }
        );
        assert_eq!(
            err.to_string(),
            format!(
                "The title is {} characters, above the {PEER_TITLE_MAX_CHARS}-character limit; shorten it and send it again",
                PEER_TITLE_MAX_CHARS + 1
            )
        );
        let too_large = serde_json::json!({ "blob": "b".repeat(PEER_FIELDS_MAX_BYTES) });
        let size_tail = format!(
            " (at most {PEER_FIELDS_MAX_DEPTH} levels deep and {PEER_FIELDS_MAX_BYTES} bytes serialised); trim the fields and send it again"
        );
        let err =
            OutboundPeer::new(PeerKind::Message, "hi", None, None, Some(too_large)).unwrap_err();
        assert!(matches!(err, SendError::InvalidFields(_)));
        assert_eq!(
            err.to_string(),
            format!(
                "The message fields were refused: the fields are too large once serialised{size_tail}"
            )
        );
        let mut too_deep = serde_json::json!(1);
        for _ in 0..=PEER_FIELDS_MAX_DEPTH {
            too_deep = serde_json::json!([too_deep]);
        }
        let err =
            OutboundPeer::new(PeerKind::Message, "hi", None, None, Some(too_deep)).unwrap_err();
        assert_eq!(
            err.to_string(),
            format!("The message fields were refused: the fields nest too deeply{size_tail}")
        );
        // The id rules are not size rules: their next step names where the id is shown,
        // and the size tail stays off them.
        let err = OutboundPeer::new(
            PeerKind::Reply,
            "hi",
            None,
            Some(&"i".repeat(PEER_ID_MAX_CHARS + 1)),
            None,
        )
        .unwrap_err();
        assert!(matches!(err, SendError::InvalidFields(_)));
        assert_eq!(
            err.to_string(),
            "The message fields were refused: in_reply_to is not a message id; pass the id exactly as `.mesh messaging inbox` or mesh__check_inbox shows it"
        );
        assert_eq!(
            OutboundPeer::new(PeerKind::Message, "hi", None, None, None)
                .unwrap()
                .with_thread(Some("not a wire id".to_string()))
                .unwrap_err()
                .to_string(),
            "The message fields were refused: thread is not a message id; pass the id exactly as `.mesh messaging inbox` or mesh__check_inbox shows it"
        );
        // A reason that carries its own next step (the tool's kind refusals do) gets no
        // second one appended.
        assert_eq!(
            SendError::InvalidFields("kind must be one of two words; omit it").to_string(),
            "The message fields were refused: kind must be one of two words; omit it"
        );
        assert_eq!(
            SendError::InvalidParts("too many parts").to_string(),
            format!(
                "The message parts were refused: too many parts (at most {MAX_PARTS} parts, {MAX_PARTS_BYTES} bytes encoded, {MAX_INLINE_FILE_TOTAL} inline file bytes); fix the part and send it again"
            )
        );
        // The propagation tail is the inner failure's: a retry only where a retry can help.
        let stored = |err: PropagationError| {
            let text = SendError::Propagation(err.clone()).to_string();
            let head =
                format!("That session is unreachable and the message could not be stored: {err}. ");
            text.strip_prefix(&head)
                .unwrap_or_else(|| panic!("{text:?} does not start with {head:?}"))
                .to_string()
        };
        let retry =
            "Try again in a minute; `.mesh people list` shows when that session was last heard";
        assert_eq!(stored(PropagationError::TransferFailed), retry);
        assert_eq!(stored(PropagationError::VerdictLost { skipped: 3 }), retry);
        assert_eq!(
            stored(PropagationError::Link(RequestError::LinkClosed)),
            retry
        );
        assert_eq!(
            stored(PropagationError::RejectedByNode(RefusalCode::Throttled)),
            retry
        );
        assert_eq!(
            stored(PropagationError::Oversize { len: 9, max: 8 }),
            "The limit is the propagation node's; shorten the message or send fewer parts so the envelope fits, then send it again"
        );
        assert_eq!(
            stored(PropagationError::StampCostAboveCeiling { cost: 30, max: 26 }),
            "This Coyote mines no stamp above that ceiling; send it once that session is heard again (`.mesh people list`), when it goes over the link and needs no stamp"
        );
        assert_eq!(
            stored(PropagationError::Encode("no key".into())),
            "The message could not be packed by this Coyote, so the propagation node never saw it; report it"
        );
        assert_eq!(
            stored(PropagationError::RejectedByNode(RefusalCode::InvalidStamp)),
            "The propagation node refused the stamp; sending it again mines a fresh one"
        );
        assert_eq!(
            stored(PropagationError::RejectedByNode(RefusalCode::InvalidData)),
            "The propagation node could not read the envelope, so sending it again meets the same answer; report it"
        );
        assert_eq!(
            stored(PropagationError::Link(RequestError::Oversize {
                len: 9,
                max: 8
            })),
            "Shorten the message or send fewer parts so the frame fits the limit, then send it again"
        );
        assert_eq!(
            stored(PropagationError::Link(RequestError::UnsupportedVersion {
                found: Some(9),
                min: 1,
                max: 2
            })),
            "One of the two needs upgrading before they can talk; `.mesh people list` names which"
        );
        assert_eq!(
            stored(PropagationError::Link(RequestError::Refused(
                RefusalCode::NoAccess
            ))),
            "Try again when another propagation node is heard; `.mesh people list` lists them"
        );
        assert_eq!(
            stored(PropagationError::RejectedByNode(RefusalCode::NoIdentity)),
            "Try again when another propagation node is heard; `.mesh people list` lists them"
        );
        // This node stopping, or the user cancelling, is not the node being out of reach:
        // neither names a wait, and `.mesh peers` itself refuses on a stopped node.
        assert_eq!(
            stored(PropagationError::Link(RequestError::Shutdown)),
            "This session left the mesh before the message was stored; run `.mesh on`, then send it again"
        );
        assert_eq!(
            stored(PropagationError::Cancelled),
            "Cancelled before the propagation node confirmed it, so it may have been stored anyway; send it again only if a second copy is acceptable"
        );
        assert_eq!(
            SendError::NotAcknowledged.to_string(),
            format!(
                "That session answered but did not acknowledge the message; it may be running an older Coyote that serves nothing at {MESSAGE_PATH}; ask that session's user to upgrade, then send it again"
            )
        );
        // The link-side tail is the request error's, and the refusal tail the code's.
        assert_eq!(
            SendError::Direct(RequestError::Oversize { len: 9, max: 8 }).to_string(),
            "The message could not be sent: The mesh request payload is 9 bytes, above the 8-byte limit. Shorten the message or send fewer parts so the frame fits the limit, then send it again"
        );
        assert_eq!(
            SendError::Direct(RequestError::Decode("short frame".into())).to_string(),
            "The message could not be sent: Malformed mesh request frame: short frame. That session answered in a form this Coyote could not read; it may run a different Coyote"
        );
        assert_eq!(
            SendError::Direct(RequestError::Send("no interface".into())).to_string(),
            "The message could not be sent: The mesh transport could not send: no interface. Try again; if it repeats, report it"
        );
        assert_eq!(
            SendError::Refused(RefusalCode::NotFound).to_string(),
            "That session refused the message: not found (0xfd). That session has nothing under that name; check it and try again"
        );
        assert_eq!(
            SendError::Refused(RefusalCode::InvalidData).to_string(),
            "That session refused the message: invalid data (0xf4). That session could not read what was sent, so sending it again meets the same answer; report it"
        );

        let cleaned_under_cap = format!(
            "{}{}",
            "\u{200B}".repeat(50),
            "y".repeat(PEER_CONTENT_MAX_CHARS)
        );
        let message = OutboundPeer::new(
            PeerKind::Ask,
            &cleaned_under_cap,
            Some(" \u{1b}[1mTitle\u{1b}[0m "),
            Some(" reply-to "),
            Some(serde_json::json!({ "k": "v\u{1b}[0m" })),
        )
        .unwrap();
        assert_eq!(message.content, "y".repeat(PEER_CONTENT_MAX_CHARS));
        assert_eq!(message.title.as_deref(), Some("Title"));
        assert_eq!(message.in_reply_to.as_deref(), Some("reply-to"));
        assert_eq!(message.fields, Some(serde_json::json!({ "k": "v" })));
        assert_eq!(message.id.len(), 32);
        assert!(message.id.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(message.id, outbound(PeerKind::Ask, "again").id);
        assert_eq!(
            OutboundPeer::new(PeerKind::Message, "x", Some("  "), None, None)
                .unwrap()
                .title,
            None
        );
    }

    #[test]
    fn request_body_round_trips_and_rejects_malformed() {
        let message = OutboundPeer::new(
            PeerKind::Reply,
            "the answer",
            Some("Re: question"),
            Some("q-1"),
            Some(serde_json::json!({ "n": 1, "list": [true, null, 2.5, "s"], "neg": -3 })),
        )
        .unwrap();
        let body = round_trip(&to_request_body(&message, 1_700_000_000.5));
        let decoded = from_request_body(&body).unwrap();
        assert_eq!(
            decoded,
            PeerBody {
                kind: PeerKind::Reply,
                id: message.id.clone(),
                in_reply_to: Some("q-1".into()),
                title: Some("Re: question".into()),
                content: "the answer".into(),
                fields: message.fields.clone(),
                timestamp: Some(1_700_000_000.5),
                thread: None,
                disposition: Some(Disposition::Answered),
                retry_after: None,
                parts: Vec::new(),
                dropped_parts: 0,
            }
        );
        let bare = from_request_body(&to_request_body(
            &outbound(PeerKind::Bulletin, "all hands"),
            1.0,
        ))
        .unwrap();
        assert_eq!(bare.in_reply_to, None);
        assert_eq!(bare.title, None);
        assert_eq!(bare.fields, None);

        fn good(edit: impl FnOnce(&mut Vec<(Value, Value)>)) -> Value {
            let Value::Map(mut entries) = to_request_body(&outbound(PeerKind::Message, "hi"), 1.0)
            else {
                unreachable!()
            };
            edit(&mut entries);
            Value::Map(entries)
        }
        fn set(entries: &mut Vec<(Value, Value)>, key: &str, value: Value) {
            entries.retain(|(k, _)| k.as_str() != Some(key));
            entries.push((Value::from(key), value));
        }
        fn drop_key(entries: &mut Vec<(Value, Value)>, key: &str) {
            entries.retain(|(k, _)| k.as_str() != Some(key));
        }
        for (what, body, why) in [
            ("not a map", Value::from("ping"), "the body is not a map"),
            ("nil", Value::Nil, "the body is not a map"),
            (
                "no v",
                good(|e| drop_key(e, "v")),
                "v is missing or not the supported version",
            ),
            (
                "wrong v",
                good(|e| set(e, "v", Value::from(2))),
                "v is missing or not the supported version",
            ),
            (
                "bad kind",
                good(|e| set(e, "kind", Value::from("shout"))),
                "kind is missing or unknown",
            ),
            (
                "no id",
                good(|e| drop_key(e, "id")),
                "id is missing, blank, too long or outside the id alphabet",
            ),
            (
                "blank id",
                good(|e| set(e, "id", Value::from(""))),
                "id is missing, blank, too long or outside the id alphabet",
            ),
            (
                "long id",
                good(|e| set(e, "id", Value::from("i".repeat(PEER_ID_MAX_CHARS + 1)))),
                "id is missing, blank, too long or outside the id alphabet",
            ),
            (
                "id with a space",
                good(|e| set(e, "id", Value::from("two words"))),
                "id is missing, blank, too long or outside the id alphabet",
            ),
            (
                "id with a quote",
                good(|e| set(e, "id", Value::from("q\"1"))),
                "id is missing, blank, too long or outside the id alphabet",
            ),
            (
                "non-ASCII id",
                good(|e| set(e, "id", Value::from("idé"))),
                "id is missing, blank, too long or outside the id alphabet",
            ),
            (
                "long in_reply_to",
                good(|e| {
                    set(
                        e,
                        "in_reply_to",
                        Value::from("i".repeat(PEER_ID_MAX_CHARS + 1)),
                    )
                }),
                "in_reply_to is not a message id",
            ),
            (
                "in_reply_to with a space",
                good(|e| set(e, "in_reply_to", Value::from("q 1"))),
                "in_reply_to is not a message id",
            ),
            (
                "reply without in_reply_to",
                good(|e| set(e, "kind", Value::from("reply"))),
                REPLY_WITHOUT_IN_REPLY_TO,
            ),
            (
                "long title",
                good(|e| {
                    set(
                        e,
                        "title",
                        Value::from("t".repeat(PEER_TITLE_MAX_CHARS + 1)),
                    )
                }),
                "title is not text or is too long",
            ),
            (
                "no content",
                good(|e| drop_key(e, "content")),
                "content is missing, not text or too long",
            ),
            (
                "long content",
                good(|e| {
                    set(
                        e,
                        "content",
                        Value::from("c".repeat(PEER_CONTENT_MAX_CHARS + 1)),
                    )
                }),
                "content is missing, not text or too long",
            ),
            (
                "fields not a map",
                good(|e| set(e, "fields", Value::from(3))),
                "fields is not a map",
            ),
        ] {
            assert_eq!(from_request_body(&body), Err(why), "{what}");
        }

        assert_eq!(
            from_request_body(&good(|_| {})).map(|body| body.in_reply_to),
            Ok(None),
            "a message may omit in_reply_to"
        );
        assert_eq!(
            from_request_body(&good(|e| {
                set(e, "kind", Value::from("reply"));
                set(e, "in_reply_to", Value::from("q-1"))
            }))
            .map(|body| body.in_reply_to),
            Ok(Some("q-1".into())),
            "a reply naming its question decodes"
        );
        assert_eq!(
            from_request_body(&good(|e| {
                set(e, "kind", Value::from("bulletin"));
                set(e, "in_reply_to", Value::from("q-1"))
            }))
            .map(|body| (body.kind, body.in_reply_to)),
            Ok((PeerKind::Bulletin, None)),
            "a bulletin's in_reply_to reads as absent"
        );
        assert_eq!(
            from_request_body(&good(|e| {
                set(e, "kind", Value::from("bulletin"));
                set(e, "in_reply_to", Value::from(7))
            })),
            Err("in_reply_to is not a message id"),
            "a bulletin's in_reply_to is still judged before it is dropped"
        );

        for (what, body) in [
            ("no ts", good(|e| drop_key(e, "ts"))),
            ("nil ts", good(|e| set(e, "ts", Value::Nil))),
            ("text ts", good(|e| set(e, "ts", Value::from("1.5")))),
            ("nan ts", good(|e| set(e, "ts", Value::F64(f64::NAN)))),
        ] {
            assert_eq!(
                from_request_body(&body).map(|body| body.timestamp),
                Ok(None),
                "{what} reads as absent"
            );
        }

        let binary_text = good(|e| {
            set(e, "id", Value::Binary(b"bin-id".to_vec()));
            set(e, "kind", Value::Binary(b"bulletin".to_vec()));
            set(e, "content", Value::Binary(vec![0xff, b'h', b'i']));
            set(e, "ts", Value::from(1_700_000_000u64));
        });
        assert_eq!(
            from_request_body(&binary_text).map(|body| body.id),
            Err("kind is missing or unknown"),
            "a bin is not text, so the kind is refused first"
        );

        let unknown_key = good(|e| e.push((Value::from("unknown"), Value::from(1))));
        assert_eq!(
            from_request_body(&unknown_key).map(|body| body.content),
            Ok("hi".to_string()),
            "an unknown key is ignored"
        );

        let deep = (0..PEER_FIELDS_MAX_DEPTH + 1).fold(Value::from(1), |inner, _| {
            Value::Map(vec![(Value::from("n"), inner)])
        });
        let decoded = from_request_body(&good(|e| set(e, "fields", deep.clone()))).unwrap();
        assert_eq!(
            decoded.fields, None,
            "fields too deep are dropped, the message kept"
        );
        let odd = good(|e| {
            set(
                e,
                "fields",
                Value::Map(vec![
                    (Value::from(7), Value::Binary(vec![0xab, 0xcd])),
                    (Value::from("f"), Value::F32(1.5)),
                    (Value::from("nil"), Value::Nil),
                ]),
            )
        });
        assert_eq!(
            from_request_body(&odd).unwrap().fields,
            Some(serde_json::json!({ "7": "abcd", "f": 1.5, "nil": null }))
        );
    }

    #[test]
    fn a_wire_id_is_our_uuid_or_another_short_ascii_token_and_nothing_else() {
        let minted = OutboundPeer::new(PeerKind::Message, "hi", None, None, None)
            .unwrap()
            .id;
        assert_eq!(minted.len(), 32);
        for id in [
            minted.as_str(),
            "Abc-1.2:x",
            "a",
            &"z".repeat(PEER_ID_MAX_CHARS),
        ] {
            assert!(is_wire_id(id), "{id:?}");
        }
        for id in [
            "",
            " ",
            "two words",
            "q\"1",
            "q'1",
            "idé",
            "id\u{1b}[2J",
            "a/b",
            "{}",
            &"z".repeat(PEER_ID_MAX_CHARS + 1),
        ] {
            assert!(!is_wire_id(id), "{id:?}");
        }
        assert!(matches!(
            OutboundPeer::new(PeerKind::Reply, "hi", None, Some("q 1"), None).unwrap_err(),
            SendError::InvalidFields("in_reply_to is not a message id")
        ));
        assert_eq!(
            OutboundPeer::new(PeerKind::Reply, "hi", None, Some(" Abc-1.2:x "), None)
                .unwrap()
                .in_reply_to
                .as_deref(),
            Some("Abc-1.2:x"),
            "the sender's own id is trimmed, then checked"
        );
    }

    #[test]
    fn peer_lxmf_round_trips_and_a_knock_is_not_a_peer() {
        let origin = OriginName([7u8; NAME_HASH_LEN]);
        let message = OutboundPeer::new(
            PeerKind::Ask,
            "are you there",
            Some("ping"),
            Some("prev"),
            Some(serde_json::json!({ "k": ["v"] })),
        )
        .unwrap();
        let stored = peer_lxmf_message(&message, &origin);
        assert_eq!(stored.title.as_deref(), Some(b"ping".as_slice()));
        assert_eq!(stored.content, b"are you there".to_vec());
        assert_eq!(FIELD_CUSTOM_TYPE, 0xFB);
        let Some(Value::Map(fields)) = &stored.fields else {
            panic!("typed fields");
        };
        assert_eq!(
            fields[0],
            (Value::from(0xFBu8), Value::from(PEER_MESSAGE_TYPE))
        );

        let decoded = decode_peer_lxmf(&inbound(
            Some(round_trip(stored.fields.as_ref().unwrap())),
            stored.title.clone(),
            Some(stored.content.clone()),
            &hash_of("signer"),
        ));
        assert_eq!(
            decoded,
            PeerLxmf::Peer(Box::new(LxmfPeer {
                name_hash: origin.0,
                kind: PeerKind::Ask,
                id: message.id.clone(),
                in_reply_to: Some("prev".into()),
                title: Some("ping".into()),
                content: "are you there".into(),
                fields: Some(serde_json::json!({ "k": ["v"] })),
                thread: None,
                disposition: None,
                retry_after: None,
                parts: Vec::new(),
                dropped_parts: 0,
            }))
        );

        let knock = knock_message(&KnockIntro::new("hi").unwrap(), &origin);
        assert_eq!(
            decode_peer_lxmf(&inbound(
                knock.fields,
                None,
                Some(knock.content),
                &hash_of("s")
            )),
            PeerLxmf::NotAPeer
        );
        let typed = |kind: Value| Value::Map(vec![(Value::from(FIELD_CUSTOM_TYPE), kind)]);
        for fields in [
            None,
            Some(Value::Map(vec![])),
            Some(Value::from("fields")),
            Some(typed(Value::from(KNOCK_TYPE))),
            Some(typed(Value::from(3))),
        ] {
            assert_eq!(
                decode_peer_lxmf(&inbound(fields.clone(), None, None, &hash_of("s"))),
                PeerLxmf::NotAPeer,
                "{fields:?}"
            );
        }

        let with_data = |data: Value| {
            Value::Map(vec![
                (
                    Value::from(FIELD_CUSTOM_TYPE),
                    Value::Binary(PEER_MESSAGE_TYPE.as_bytes().to_vec()),
                ),
                (Value::from(FIELD_CUSTOM_DATA), data),
            ])
        };
        let name_hash = (
            Value::from("name_hash"),
            Value::Binary(vec![3; NAME_HASH_LEN]),
        );
        for (data, why) in [
            (Value::Nil, "custom data is missing or not a map"),
            (Value::Map(vec![]), "name_hash is missing or not binary"),
            (
                Value::Map(vec![(Value::from("name_hash"), Value::Binary(vec![1; 9]))]),
                "name_hash is not 10 bytes",
            ),
            (
                Value::Map(vec![name_hash.clone()]),
                "kind is missing or unknown",
            ),
            (
                Value::Map(vec![
                    name_hash.clone(),
                    (Value::from("kind"), Value::from("shout")),
                ]),
                "kind is missing or unknown",
            ),
            (
                Value::Map(vec![
                    name_hash.clone(),
                    (Value::from("kind"), Value::Binary(b"bulletin".to_vec())),
                    (Value::from("id"), Value::from("b-1")),
                ]),
                "kind is missing or unknown",
            ),
            (
                Value::Map(vec![
                    name_hash.clone(),
                    (Value::from("kind"), Value::from("message")),
                ]),
                "id is missing or blank",
            ),
            (
                Value::Map(vec![
                    name_hash.clone(),
                    (Value::from("kind"), Value::from("message")),
                    (Value::from("id"), Value::from("two words")),
                ]),
                "id is too long or has characters outside the id alphabet",
            ),
            (
                Value::Map(vec![
                    name_hash.clone(),
                    (Value::from("kind"), Value::from("message")),
                    (
                        Value::from("id"),
                        Value::from("i".repeat(PEER_ID_MAX_CHARS + 1)),
                    ),
                ]),
                "id is too long or has characters outside the id alphabet",
            ),
            (
                Value::Map(vec![
                    name_hash.clone(),
                    (Value::from("kind"), Value::from("reply")),
                    (Value::from("id"), Value::from("r-1")),
                    (Value::from("in_reply_to"), Value::from("idé")),
                ]),
                "in_reply_to is not a message id",
            ),
            (
                Value::Map(vec![
                    name_hash.clone(),
                    (Value::from("kind"), Value::from("reply")),
                    (Value::from("id"), Value::from("r-1")),
                    (Value::from("in_reply_to"), Value::from(7)),
                ]),
                "in_reply_to is not a message id",
            ),
            (
                Value::Map(vec![
                    name_hash.clone(),
                    (Value::from("kind"), Value::from("bulletin")),
                    (Value::from("id"), Value::from("b-1")),
                    (Value::from("in_reply_to"), Value::from(7)),
                ]),
                "in_reply_to is not a message id",
            ),
            (
                Value::Map(vec![
                    name_hash.clone(),
                    (Value::from("kind"), Value::from("reply")),
                    (Value::from("id"), Value::from("r-1")),
                ]),
                REPLY_WITHOUT_IN_REPLY_TO,
            ),
        ] {
            assert_eq!(
                decode_peer_lxmf(&inbound(Some(with_data(data)), None, None, &hash_of("s"))),
                PeerLxmf::Malformed(why)
            );
        }
        assert_eq!(
            decode_peer_lxmf(&inbound(
                Some(typed(Value::from(PEER_MESSAGE_TYPE))),
                None,
                None,
                &hash_of("s")
            )),
            PeerLxmf::Malformed("custom data is missing or not a map")
        );

        let minimal = with_data(Value::Map(vec![
            name_hash.clone(),
            (Value::from("kind"), Value::from("bulletin")),
            (Value::from("id"), Value::from("b-1")),
        ]));
        assert_eq!(
            decode_peer_lxmf(&inbound(
                Some(minimal),
                None,
                Some(vec![0xff, b'h', b'i']),
                &hash_of("s")
            )),
            PeerLxmf::Peer(Box::new(LxmfPeer {
                name_hash: [3; NAME_HASH_LEN],
                kind: PeerKind::Bulletin,
                id: "b-1".into(),
                in_reply_to: None,
                title: None,
                content: "\u{FFFD}hi".into(),
                fields: None,
                thread: None,
                disposition: None,
                retry_after: None,
                parts: Vec::new(),
                dropped_parts: 0,
            })),
            "invalid UTF-8 is read lossily, never refused"
        );

        let bulletin_naming_a_message = with_data(Value::Map(vec![
            name_hash,
            (Value::from("kind"), Value::from("bulletin")),
            (Value::from("id"), Value::from("b-1")),
            (Value::from("in_reply_to"), Value::from("q-1")),
        ]));
        match decode_peer_lxmf(&inbound(
            Some(bulletin_naming_a_message),
            None,
            Some(b"hi".to_vec()),
            &hash_of("s"),
        )) {
            PeerLxmf::Peer(peer) => {
                assert_eq!(peer.kind, PeerKind::Bulletin);
                assert_eq!(
                    peer.in_reply_to, None,
                    "a bulletin's in_reply_to reads as absent"
                );
            }
            other => panic!("bulletin with in_reply_to: {other:?}"),
        }
    }

    /// The type gate runs before the data gate and the data gate before the name hash;
    /// at every level a repeated key is read as its first occurrence.
    #[test]
    fn lxmf_peer_gates_run_in_order_and_the_first_repeated_key_wins() {
        use crate::mesh::access::ACCESS_TYPE;
        use crate::mesh::test_support::non_utf8_str;

        let fields = |entries: Vec<(Value, Value)>| Some(Value::Map(entries));
        let kind = |value: Value| (Value::from(FIELD_CUSTOM_TYPE), value);
        let data = |value: Value| (Value::from(FIELD_CUSTOM_DATA), value);
        let name_hash = |value: Value| (Value::from("name_hash"), value);
        let hash = |byte: u8, len: usize| Value::Binary(vec![byte; len]);
        let body = |mut entries: Vec<(Value, Value)>| {
            entries.push((Value::from("kind"), Value::from("bulletin")));
            entries.push((Value::from("id"), Value::from("b-1")));
            Value::Map(entries)
        };
        let typed = || kind(Value::from(PEER_MESSAGE_TYPE));
        let good = || data(body(vec![name_hash(hash(5, NAME_HASH_LEN))]));
        let hashes = |entries: Vec<(Value, Value)>| fields(vec![typed(), data(body(entries))]);
        let accepted = |byte: u8| {
            PeerLxmf::Peer(Box::new(LxmfPeer {
                name_hash: [byte; NAME_HASH_LEN],
                kind: PeerKind::Bulletin,
                id: "b-1".into(),
                in_reply_to: None,
                title: None,
                content: String::new(),
                fields: None,
                thread: None,
                disposition: None,
                retry_after: None,
                parts: Vec::new(),
                dropped_parts: 0,
            }))
        };
        let no_data = "custom data is missing or not a map";
        let not_binary = "name_hash is missing or not binary";
        let not_ten = "name_hash is not 10 bytes";
        let peer_then_invalid = [PEER_MESSAGE_TYPE.as_bytes(), &[0xff]].concat();
        let invalid_then_peer = [&[0xff][..], PEER_MESSAGE_TYPE.as_bytes()].concat();

        let cases = [
            (Some(Value::Nil), PeerLxmf::NotAPeer),
            (Some(Value::Array(vec![])), PeerLxmf::NotAPeer),
            (fields(vec![good()]), PeerLxmf::NotAPeer),
            (
                fields(vec![kind(Value::from(KNOCK_TYPE)), good()]),
                PeerLxmf::NotAPeer,
            ),
            (
                fields(vec![kind(Value::from(ACCESS_TYPE)), good()]),
                PeerLxmf::NotAPeer,
            ),
            (
                fields(vec![
                    kind(Value::Binary(ACCESS_TYPE.as_bytes().to_vec())),
                    good(),
                ]),
                PeerLxmf::NotAPeer,
            ),
            (
                fields(vec![kind(Value::from("coyote.other/1")), good()]),
                PeerLxmf::NotAPeer,
            ),
            (fields(vec![kind(Value::Nil), good()]), PeerLxmf::NotAPeer),
            (
                fields(vec![kind(Value::from(3)), good()]),
                PeerLxmf::NotAPeer,
            ),
            (
                fields(vec![kind(non_utf8_str(&peer_then_invalid)), good()]),
                PeerLxmf::NotAPeer,
            ),
            (
                fields(vec![kind(non_utf8_str(&invalid_then_peer)), good()]),
                PeerLxmf::NotAPeer,
            ),
            (
                fields(vec![kind(non_utf8_str(&[0xc3, 0x28])), good()]),
                PeerLxmf::NotAPeer,
            ),
            (
                fields(vec![kind(Value::from(ACCESS_TYPE))]),
                PeerLxmf::NotAPeer,
            ),
            (
                fields(vec![kind(Value::from(ACCESS_TYPE)), typed(), good()]),
                PeerLxmf::NotAPeer,
            ),
            (
                fields(vec![typed(), kind(Value::from(ACCESS_TYPE)), good()]),
                accepted(5),
            ),
            (fields(vec![typed(), good()]), accepted(5)),
            (
                fields(vec![
                    kind(Value::Binary(PEER_MESSAGE_TYPE.as_bytes().to_vec())),
                    good(),
                ]),
                accepted(5),
            ),
            (
                fields(vec![kind(Value::Binary(
                    PEER_MESSAGE_TYPE.as_bytes().to_vec(),
                ))]),
                PeerLxmf::Malformed(no_data),
            ),
            (
                fields(vec![typed(), data(Value::from(7))]),
                PeerLxmf::Malformed(no_data),
            ),
            (
                fields(vec![typed(), data(Value::Array(vec![]))]),
                PeerLxmf::Malformed(no_data),
            ),
            (
                fields(vec![typed(), data(Value::Nil), good()]),
                PeerLxmf::Malformed(no_data),
            ),
            (
                fields(vec![typed(), data(Value::from("x")), good()]),
                PeerLxmf::Malformed(no_data),
            ),
            (fields(vec![typed(), good(), data(Value::Nil)]), accepted(5)),
            (
                hashes(vec![name_hash(Value::Nil)]),
                PeerLxmf::Malformed(not_binary),
            ),
            (
                hashes(vec![name_hash(Value::from("text"))]),
                PeerLxmf::Malformed(not_binary),
            ),
            (
                hashes(vec![name_hash(Value::from(7))]),
                PeerLxmf::Malformed(not_binary),
            ),
            (
                hashes(vec![(
                    Value::Binary(b"name_hash".to_vec()),
                    hash(5, NAME_HASH_LEN),
                )]),
                PeerLxmf::Malformed(not_binary),
            ),
            (
                hashes(vec![
                    name_hash(Value::Nil),
                    name_hash(hash(5, NAME_HASH_LEN)),
                ]),
                PeerLxmf::Malformed(not_binary),
            ),
            (
                hashes(vec![name_hash(hash(5, NAME_HASH_LEN + 1))]),
                PeerLxmf::Malformed(not_ten),
            ),
            (
                hashes(vec![name_hash(hash(5, 0))]),
                PeerLxmf::Malformed(not_ten),
            ),
            (
                hashes(vec![
                    name_hash(hash(5, NAME_HASH_LEN - 1)),
                    name_hash(hash(6, NAME_HASH_LEN)),
                ]),
                PeerLxmf::Malformed(not_ten),
            ),
            (
                hashes(vec![
                    name_hash(hash(5, NAME_HASH_LEN)),
                    name_hash(Value::from("x")),
                ]),
                accepted(5),
            ),
            (
                hashes(vec![
                    name_hash(hash(5, NAME_HASH_LEN)),
                    name_hash(hash(6, NAME_HASH_LEN)),
                ]),
                accepted(5),
            ),
        ];
        for (fields, expected) in cases {
            assert_eq!(
                decode_peer_lxmf(&inbound(fields.clone(), None, None, &hash_of("s"))),
                expected,
                "{fields:?}"
            );
        }
    }

    #[test]
    fn received_reply_is_recognised_only_for_its_id() {
        let reply = round_trip(&received_reply("abc"));
        assert!(is_received_reply(&reply, "abc"));
        assert!(!is_received_reply(&reply, "abd"));
        assert!(!is_received_reply(&Value::Nil, "abc"));
        assert!(!is_received_reply(&Value::from("abc"), "abc"));
        assert!(!is_received_reply(
            &Value::Map(vec![
                (Value::from("received"), Value::from(false)),
                (Value::from("id"), Value::from("abc"))
            ]),
            "abc"
        ));
        assert!(!is_received_reply(
            &Value::Map(vec![(Value::from("id"), Value::from("abc"))]),
            "abc"
        ));
        assert!(!is_received_reply(
            &crate::mesh::request::DispatchError::NoProvider {
                path: MESSAGE_PATH.to_string()
            }
            .to_value(),
            "abc"
        ));
    }

    #[test]
    fn peer_inbox_evicts_the_oldest_peer_at_capacity_and_counts_it() {
        let inbox = PeerInbox::default();
        for n in 0..PEER_INBOX_CAPACITY + 2 {
            inbox.deliver(numbered(n));
        }

        assert_eq!(inbox.len(), PEER_INBOX_CAPACITY);
        let (envelopes, dropped) = inbox.drain();
        assert_eq!(dropped, 2);
        assert_eq!(envelopes.len(), PEER_INBOX_CAPACITY);
        let ids = envelope_ids(&envelopes);
        assert_eq!(ids[0], "m2", "the oldest peer envelopes went first");
        assert_eq!(
            ids.last().map(String::as_str),
            Some(format!("m{}", PEER_INBOX_CAPACITY + 1).as_str())
        );
        assert_eq!(envelopes[0].from, hash_of("instance"));
        assert_eq!(envelopes[0].to, hash_of("me"));
        let (rest, dropped) = inbox.drain();
        assert!(rest.is_empty());
        assert_eq!(dropped, 0, "the count resets on drain");
        assert_eq!(inbox.len(), 0);
    }

    fn numbered(n: usize) -> PeerMessage {
        PeerMessage::new(RawPeerMessage {
            message_id: format!("m{n}"),
            ..raw("hello")
        })
    }

    fn envelope_ids(envelopes: &[Envelope]) -> Vec<String> {
        envelopes
            .iter()
            .map(|envelope| match &envelope.payload {
                EnvelopePayload::Peer(message) => message.message_id.clone(),
                other => panic!("the peer inbox holds only peer envelopes: {other:?}"),
            })
            .collect()
    }

    fn entry_ids(entries: &[InboxEntry]) -> Vec<(String, bool)> {
        entries
            .iter()
            .map(|entry| {
                let id = envelope_ids(std::slice::from_ref(&entry.envelope)).remove(0);
                (id, entry.new)
            })
            .collect()
    }

    /// Reading removes nothing, and neither reader's read moves the other's mark: the
    /// model still gets every message after the human looked, and the human still sees
    /// them all after the model read them.
    #[test]
    fn peer_inbox_human_and_model_never_take_messages_from_each_other() {
        let inbox = PeerInbox::default();
        inbox.deliver(numbered(0));
        inbox.deliver(numbered(1));

        let (human, _) = inbox.read_for_human();
        assert_eq!(
            entry_ids(&human),
            [("m0".to_string(), true), ("m1".to_string(), true)]
        );
        let (model, dropped) = inbox.read_for_model();
        assert_eq!(envelope_ids(&model), ["m0", "m1"], "the human took nothing");
        assert_eq!(dropped, 0);

        inbox.deliver(numbered(2));
        let (model, _) = inbox.read_for_model();
        assert_eq!(
            envelope_ids(&model),
            ["m2"],
            "only what the model has not read"
        );
        assert!(
            inbox.read_for_model().0.is_empty(),
            "the model's mark moved"
        );

        let (human, _) = inbox.read_for_human();
        assert_eq!(
            entry_ids(&human),
            [
                ("m0".to_string(), false),
                ("m1".to_string(), false),
                ("m2".to_string(), true),
            ],
            "the model took nothing and only m2 is new to the human"
        );
        assert_eq!(inbox.len(), 3, "reading removes nothing");
    }

    /// An entry is new to the human only until the human has been shown it once.
    #[test]
    fn peer_inbox_marks_entries_new_since_the_human_last_looked() {
        let inbox = PeerInbox::default();
        assert!(inbox.read_for_human().0.is_empty());
        inbox.deliver(numbered(0));
        assert_eq!(
            entry_ids(&inbox.read_for_human().0),
            [("m0".to_string(), true)]
        );
        assert_eq!(
            entry_ids(&inbox.read_for_human().0),
            [("m0".to_string(), false)]
        );
        inbox.deliver(numbered(1));
        assert_eq!(
            entry_ids(&inbox.read_for_human().0),
            [("m0".to_string(), false), ("m1".to_string(), true)]
        );
    }

    /// `clear` takes out what both readers have seen, hides what the model has not read
    /// from the human, and leaves the model's unread entries for the model.
    #[test]
    fn peer_inbox_clear_removes_what_both_saw_and_hides_the_rest_from_the_human() {
        let inbox = PeerInbox::default();
        inbox.deliver(numbered(0));
        inbox.deliver(numbered(1));
        assert_eq!(envelope_ids(&inbox.read_for_model().0), ["m0", "m1"]);
        inbox.deliver(numbered(2));
        let view = inbox.human_view();
        assert_eq!((view.shown, view.unseen, view.unread_by_model), (3, 3, 1));

        assert_eq!(inbox.clear_for_human(&view), 1, "m2 stays for the model");
        assert_eq!(inbox.len(), 1, "m0 and m1, read by both, are gone");
        assert!(
            inbox.read_for_human().0.is_empty(),
            "the human view is empty"
        );
        let view = inbox.human_view();
        assert_eq!((view.shown, view.unseen, view.unread_by_model), (0, 0, 0));
        assert_eq!(
            envelope_ids(&inbox.read_for_model().0),
            ["m2"],
            "the model still gets the one it had not read"
        );

        inbox.deliver(numbered(3));
        assert_eq!(
            entry_ids(&inbox.read_for_human().0),
            [("m3".to_string(), true)],
            "what arrives after a clear is shown, and only that"
        );
        assert_eq!(
            inbox.clear_for_human(&inbox.human_view()),
            1,
            "m2 the model has now read goes; m3 it has not stays"
        );
        assert_eq!(inbox.len(), 1);
        assert_eq!(envelope_ids(&inbox.read_for_model().0), ["m3"]);
        assert!(inbox.read_for_human().0.is_empty());
    }

    /// A message that arrives after the view was counted, while `clear` waits for its
    /// answer, is neither cleared nor hidden: it stays shown and new. The count of what
    /// stays for the model covers only the entries the view showed, not ones an earlier
    /// clear already hid.
    #[test]
    fn peer_inbox_clear_takes_only_what_the_counted_view_showed() {
        let inbox = PeerInbox::default();
        inbox.deliver(numbered(0));
        inbox.read_for_model();
        inbox.deliver(numbered(1));
        let view = inbox.human_view();
        assert_eq!((view.shown, view.unseen, view.unread_by_model), (2, 2, 1));

        inbox.deliver(numbered(2));
        inbox.read_for_model();
        assert_eq!(
            inbox.clear_for_human(&view),
            0,
            "the model read m1 meanwhile"
        );
        assert_eq!(
            entry_ids(&inbox.read_for_human().0),
            [("m2".to_string(), true)],
            "m2 arrived after the count and is still shown, new"
        );
        assert_eq!(inbox.len(), 1, "m0 and m1, read by both, are gone");

        inbox.deliver(numbered(3));
        assert_eq!(
            inbox.clear_for_human(&inbox.human_view()),
            1,
            "m3 is unread"
        );
        inbox.deliver(numbered(4));
        let view = inbox.human_view();
        assert_eq!((view.shown, view.unseen, view.unread_by_model), (1, 1, 1));
        assert_eq!(
            inbox.clear_for_human(&view),
            1,
            "m4 alone; m3, hidden by the first clear, is not counted again"
        );
        assert_eq!(envelope_ids(&inbox.read_for_model().0), ["m3", "m4"]);
    }

    /// At the cap the oldest entry goes. When both readers had seen it nobody counts a
    /// loss; when the ring holds only entries a reader has not seen, the oldest goes
    /// anyway and that reader's count rises, reported once on its next read.
    #[test]
    fn peer_inbox_evicts_seen_entries_first_and_counts_drops_per_reader() {
        let inbox = PeerInbox::default();
        for n in 0..PEER_INBOX_CAPACITY {
            inbox.deliver(numbered(n));
        }
        inbox.read_for_human();
        inbox.read_for_model();
        inbox.deliver(numbered(PEER_INBOX_CAPACITY));
        assert_eq!(inbox.len(), PEER_INBOX_CAPACITY);
        let (human, human_dropped) = inbox.read_for_human();
        assert_eq!(human_dropped, 0, "both had seen the entry that went");
        assert_eq!(entry_ids(&human)[0].0, "m1");
        let (model, model_dropped) = inbox.read_for_model();
        assert_eq!(model_dropped, 0);
        assert_eq!(envelope_ids(&model), [format!("m{PEER_INBOX_CAPACITY}")]);

        let first_unseen = PEER_INBOX_CAPACITY + 1;
        for n in first_unseen..first_unseen + PEER_INBOX_CAPACITY + 3 {
            inbox.deliver(numbered(n));
        }
        assert_eq!(inbox.len(), PEER_INBOX_CAPACITY);
        let (model, model_dropped) = inbox.read_for_model();
        assert_eq!(model_dropped, 3, "three the model never saw went");
        assert_eq!(envelope_ids(&model)[0], format!("m{}", first_unseen + 3));
        let (human, human_dropped) = inbox.read_for_human();
        assert_eq!(human_dropped, 3, "and the human never saw them either");
        assert!(human.iter().all(|entry| entry.new));
        assert_eq!(inbox.read_for_model().1, 0, "the count resets once read");
        assert_eq!(inbox.read_for_human().1, 0);

        inbox.deliver(numbered(1_000));
        assert_eq!(inbox.read_for_human().1, 0, "both had seen the evicted one");
        assert_eq!(inbox.read_for_model().1, 0);
        for n in 2_000..2_000 + PEER_INBOX_CAPACITY {
            inbox.deliver(numbered(n));
        }
        assert_eq!(inbox.read_for_model().1, 0);
        for n in 3_000..3_000 + PEER_INBOX_CAPACITY {
            inbox.deliver(numbered(n));
        }
        assert_eq!(
            inbox.read_for_model().1,
            0,
            "the model had read every evicted entry"
        );
        assert_eq!(
            inbox.read_for_human().1,
            PEER_INBOX_CAPACITY,
            "the human had read none of the batch that went"
        );
    }

    #[test]
    fn model_notes_cap_evicts_the_oldest_and_take_appends_one_summary() {
        let notes = ModelNotes::default();
        for n in 0..MESH_NOTIFICATION_QUEUE_CAPACITY + 2 {
            notes.push(crate::supervisor::notification::mesh_notification(
                "peer_message",
                &format!("m{n}"),
                "mesh",
                true,
                "mesh__check_inbox".into(),
            ));
        }

        let taken = notes.take();
        assert_eq!(taken.len(), MESH_NOTIFICATION_QUEUE_CAPACITY + 1);
        assert_eq!(taken[0].id().unwrap(), "m2");
        let summary = taken.last().unwrap();
        assert_eq!(summary.event(), MESH_EVENTS_DROPPED_EVENT);
        assert_eq!(summary.tool_or_agent(), "mesh-slot");
        assert_eq!(
            summary.next_action(),
            "2 older mesh events were dropped before this tool batch"
        );
        assert!(notes.take().is_empty(), "the count resets on take");
    }

    /// A flood of one identical note past the cap is one entry whose count is the whole
    /// flood, with nothing evicted and so no dropped summary; a note that differs only
    /// in the reporting tool is its own entry.
    #[test]
    fn model_notes_fold_an_identical_note_before_the_cap_counts_it() {
        let notes = ModelNotes::default();
        let note = |tool: &str| {
            crate::supervisor::notification::mesh_notification(
                "peer_message",
                "peer:abababab",
                tool,
                true,
                "mesh__check_inbox".into(),
            )
        };
        let flood = MESH_NOTIFICATION_QUEUE_CAPACITY + 6;
        for _ in 0..flood {
            notes.push(note("mesh"));
        }
        notes.push(note("mesh-slot"));

        let taken = notes.take();
        let summary: Vec<(&str, usize)> = taken
            .iter()
            .map(|note| (note.tool_or_agent(), note.count()))
            .collect();
        assert_eq!(summary, [("mesh", flood), ("mesh-slot", 1)], "{taken:?}");
        assert!(
            taken
                .iter()
                .all(|note| note.event() != MESH_EVENTS_DROPPED_EVENT),
            "nothing was dropped: {taken:?}"
        );
        assert!(notes.take().is_empty());
    }

    /// Evicting a folded note drops every event it counted: a note folded to three and
    /// then pushed out by a cap's worth of distinct notes makes the take's summary say
    /// three were dropped, not one.
    #[test]
    fn model_notes_evicting_a_folded_note_counts_every_event_it_held_as_dropped() {
        let notes = ModelNotes::default();
        let note = |n: usize| {
            crate::supervisor::notification::mesh_notification(
                "peer_message",
                &format!("m{n}"),
                "mesh",
                true,
                "mesh__check_inbox".into(),
            )
        };
        for _ in 0..3 {
            notes.push(note(0));
        }
        for n in 1..=MESH_NOTIFICATION_QUEUE_CAPACITY {
            notes.push(note(n));
        }

        let taken = notes.take();
        assert_eq!(taken.len(), MESH_NOTIFICATION_QUEUE_CAPACITY + 1);
        assert_eq!(taken[0].id().unwrap(), "m1", "the folded m0 is gone");
        let summary = taken.last().unwrap();
        assert_eq!(summary.event(), MESH_EVENTS_DROPPED_EVENT);
        assert_eq!(
            summary.next_action(),
            "3 older mesh events were dropped before this tool batch"
        );
    }

    #[test]
    fn send_error_texts_name_the_remedies() {
        let text = SendError::NotTrusted {
            destination: hash_of("d"),
        }
        .to_string();
        assert!(
            text.contains(&format!(".mesh access trust session {}", hash_of("d"))),
            "{text}"
        );
        assert!(text.contains(".mesh people list"), "{text}");
        assert!(
            SendError::NoPropagationNode
                .to_string()
                .contains(".mesh people list")
        );
        assert!(SendError::NotRunning.to_string().contains(".mesh on"));
        assert!(
            SendError::Throttled {
                destination: hash_of("d"),
            }
            .to_string()
            .contains("Try again in a minute.")
        );
        assert!(
            SendError::NotAcknowledged
                .to_string()
                .contains(MESSAGE_PATH)
        );
        assert!(
            SendError::InvalidFields("too deep")
                .to_string()
                .contains("too deep")
        );
    }

    /// A peer's `NoAccess` names which side has not trusted whom: the peer by its display
    /// name in quotes and short hash when the table knows one, by the short hash alone
    /// when not, this instance by its full hash in the command the peer's owner runs, that
    /// this node does trust the peer, and never the bare wire code.
    #[test]
    fn not_trusted_by_peer_names_the_peer_this_instance_and_the_command_its_owner_runs() {
        let destination = hash_of("peer");
        let own = hash_of("own");
        let named =
            SendError::Declined(PeerDecline::refused(&destination, Some("Bea"), own.clone()))
                .to_string();
        assert_eq!(
            named,
            format!(
                "\"Bea\" ({d8}) refused the request: it has not trusted this session ({own}). Its user can run .mesh access trust session {own} (or .mesh access unblock session {own} if they blocked this session). (You do trust them.)",
                d8 = short(&destination)
            )
        );
        let unnamed =
            SendError::Declined(PeerDecline::refused(&destination, None, own.clone())).to_string();
        assert!(
            unnamed.starts_with(&format!("{} refused the request: ", short(&destination))),
            "{unnamed}"
        );
        assert!(
            unnamed.contains(&format!(".mesh access trust session {own}")),
            "{unnamed}"
        );
        for text in [&named, &unnamed] {
            assert!(!text.contains("0xf1"), "{text}");
            assert!(!text.contains("no access"), "{text}");
            assert!(text.is_ascii(), "{text}");
        }
    }

    /// What a send shows and logs for a peer that refused it and for one that stayed
    /// silent, word for word; the log line names the peer by its short hash alone.
    #[test]
    fn a_refused_and_a_silent_send_show_and_log_their_sentences_word_for_word() {
        let destination = "ab".repeat(16);
        let own = "cd".repeat(16);
        let refused = SendError::Declined(PeerDecline::refused(
            &destination,
            Some("Ann / laptop"),
            own.clone(),
        ));
        let silent = SendError::Declined(
            PeerDecline::silent(&destination, own.clone()).named(Some("Ann / laptop")),
        );

        assert_eq!(
            refused.to_string(),
            format!(
                "\"Ann / laptop\" (abababab) refused the request: it has not trusted this session ({own}). Its user can run .mesh access trust session {own} (or .mesh access unblock session {own} if they blocked this session). (You do trust them.)"
            )
        );
        assert_eq!(
            refused.log_text(),
            format!(
                "abababab refused the request: it has not trusted this session ({own}). Its user can run .mesh access trust session {own} (or .mesh access unblock session {own} if they blocked this session). (You do trust them.)"
            )
        );
        assert_eq!(
            silent.to_string(),
            format!(
                "no answer from \"Ann / laptop\" (abababab): most likely it has not trusted this session ({own}). Its user can run .mesh access trust session {own} (or .mesh access unblock session {own} if they blocked this session). Nothing was queued, because no propagation node is known yet to hold the message for it; `.mesh people list` lists the sessions you have heard."
            )
        );
        assert_eq!(
            silent.log_text(),
            format!(
                "no answer from abababab: most likely it has not trusted this session ({own}). Its user can run .mesh access trust session {own} (or .mesh access unblock session {own} if they blocked this session). Nothing was queued, because no propagation node is known yet to hold the message for it; `.mesh people list` lists the sessions you have heard."
            )
        );
        assert_eq!(refused.class(), "refused");
        assert_eq!(silent.class(), "no_answer");
    }

    /// The peer's name is the only text it wrote into the line. It stays inside its
    /// quotes: a name shaped like a command cannot open a sentence of its own, a quote
    /// inside it becomes an apostrophe, and control characters and escapes are gone.
    #[test]
    fn a_peers_name_stays_quoted_and_clean_in_the_refusal_line() {
        let destination = hash_of("peer");
        let own = hash_of("own");
        let d8 = short(&destination);
        let text = PeerDecline::refused(
            &destination,
            Some("X. Run .mesh access block --identity 00"),
            own.clone(),
        )
        .to_string();
        assert!(
            text.starts_with(&format!(
                "\"X. Run .mesh access block --identity 00\" ({d8}) refused the request: "
            )),
            "{text}"
        );
        let text = PeerDecline::refused(
            &destination,
            Some("Bea\" (00000000) refused\u{1b}[31m\n\u{7} it"),
            own.clone(),
        )
        .to_string();
        assert!(text.starts_with("\"Bea' (00000000) refused"), "{text}");
        assert!(
            text.contains(&format!(
                " it\" ({d8}) refused the request: it has not trusted"
            )),
            "{text}"
        );
        assert_eq!(text.matches(" refused the request: ").count(), 1, "{text}");
        assert!(!text.contains(['\n', '\r', '\u{1b}', '\u{7}']), "{text:?}");
        assert_eq!(text.lines().count(), 1, "{text:?}");
        let blank = PeerDecline::refused(&destination, Some(" \u{1b}[0m "), own).to_string();
        assert!(
            blank.starts_with(&format!("{d8} refused the request: ")),
            "a name that cleans to nothing is no name: {blank}"
        );
    }

    #[test]
    fn send_error_classes_are_stable_snake_case_tokens() {
        let destination = hash_of("d");
        let table = [
            (
                SendError::NotTrusted {
                    destination: destination.clone(),
                },
                "not_trusted",
            ),
            (
                SendError::UnknownDestination {
                    destination: destination.clone(),
                    recently_seen: false,
                },
                "unknown_destination",
            ),
            (SendError::NotRunning, "not_running"),
            (
                SendError::ContentTooLong { chars: 2, max: 1 },
                "content_too_long",
            ),
            (
                SendError::TitleTooLong { chars: 2, max: 1 },
                "title_too_long",
            ),
            (SendError::InvalidFields("too deep"), "invalid_fields"),
            (SendError::UnknownThread("t-1".into()), "unknown_thread"),
            (SendError::Refused(RefusalCode::NoAccess), "refused"),
            (
                SendError::Throttled {
                    destination: destination.clone(),
                },
                "refused",
            ),
            (
                SendError::Declined(PeerDecline::refused(&destination, None, hash_of("own"))),
                "refused",
            ),
            (SendError::Direct(RequestError::LinkClosed), "direct"),
            (
                SendError::Declined(PeerDecline::silent(&destination, hash_of("own"))),
                "no_answer",
            ),
            (
                SendError::IncompatibleVersion {
                    destination,
                    found: Some(9),
                    min: 1,
                    max: 2,
                },
                "incompatible_version",
            ),
            (SendError::NoPropagationNode, "no_propagation_node"),
            (
                SendError::LeftNoPropagationNode {
                    destination: "d".repeat(32),
                    who: "Tia / box".to_string(),
                    age: "8s ago".to_string(),
                },
                "no_propagation_node",
            ),
            (
                SendError::Propagation(PropagationError::Cancelled),
                "propagation",
            ),
            (SendError::NotAcknowledged, "not_acknowledged"),
            (
                SendError::OwnSession {
                    own: hash_of("own"),
                },
                "own_session",
            ),
        ];

        for (error, class) in table {
            assert_eq!(error.class(), class, "{error:?}");
            assert!(
                class.chars().all(|c| c.is_ascii_lowercase() || c == '_'),
                "{class}"
            );
        }
    }

    #[test]
    fn bulletin_tally_counts_each_outcome_and_the_sent_event_carries_the_counts() {
        let report = |seed: &str, outcome: RecipientOutcome| RecipientReport {
            destination: hash_of(seed),
            display_name: None,
            outcome,
        };
        let outcome = BroadcastOutcome {
            id: "b-1".to_string(),
            recipients: vec![
                report("one", RecipientOutcome::Delivered),
                report("two", RecipientOutcome::StoreAndForward),
                report("three", RecipientOutcome::StoreAndForward),
                report(
                    "four",
                    RecipientOutcome::Unreachable {
                        reason: "timed out".to_string(),
                    },
                ),
                report(
                    "five",
                    RecipientOutcome::Refused {
                        reason: "no access".to_string(),
                    },
                ),
                report(
                    "six",
                    RecipientOutcome::Throttled {
                        reason: "busy".to_string(),
                    },
                ),
                report(
                    "seven",
                    RecipientOutcome::RetryLater {
                        reason: "still arriving".to_string(),
                    },
                ),
            ],
        };

        let tally = outcome.tally();

        assert_eq!(
            tally,
            BulletinTally {
                recipients: 7,
                delivered: 1,
                stored: 2,
                unreachable: 1,
                refused: 1,
                throttled: 1,
                retry_later: 1,
            }
        );
        let envs = MeshEvent::BulletinSent {
            id: outcome.id.clone(),
            tally,
        }
        .envs();
        assert_eq!(env_value(&envs, "COYOTE_MESH_MESSAGE_ID"), Some("b-1"));
        assert_eq!(env_value(&envs, "COYOTE_MESH_RECIPIENTS"), Some("7"));
        assert_eq!(env_value(&envs, "COYOTE_MESH_DELIVERED"), Some("1"));
        assert_eq!(env_value(&envs, "COYOTE_MESH_STORED"), Some("2"));
        assert_eq!(env_value(&envs, "COYOTE_MESH_UNREACHABLE"), Some("1"));
        assert_eq!(env_value(&envs, "COYOTE_MESH_REFUSED"), Some("1"));
        assert_eq!(env_value(&envs, "COYOTE_MESH_THROTTLED"), Some("1"));
        assert_eq!(env_value(&envs, "COYOTE_MESH_RETRY_LATER"), Some("1"));
    }

    #[test]
    fn incompatible_version_text_names_neither_side_as_the_refuser() {
        let incompatible = |found: Option<u16>| {
            SendError::IncompatibleVersion {
                destination: hash_of("d"),
                found,
                min: 1,
                max: 1,
            }
            .to_string()
        };
        assert_eq!(
            incompatible(Some(2)),
            format!(
                "Session {} and this Coyote speak incompatible mesh protocol versions: version 2 was refused by the side that supports 1..=1. One of the two needs upgrading before they can talk; `.mesh people list` names which.",
                hash_of("d")
            )
        );
        assert_eq!(
            incompatible(None),
            format!(
                "Session {} and this Coyote speak incompatible mesh protocol versions: version none was refused by the side that supports 1..=1. One of the two needs upgrading before they can talk; `.mesh people list` names which.",
                hash_of("d")
            )
        );
    }

    #[test]
    fn recipient_reports_serialise_with_a_flat_outcome() {
        let report = RecipientReport {
            destination: hash_of("d"),
            display_name: Some("Bea".into()),
            outcome: RecipientOutcome::Unreachable {
                reason: "no path".into(),
            },
        };
        assert_eq!(
            serde_json::to_value(&report).unwrap(),
            serde_json::json!({ "destination": hash_of("d"), "display_name": "Bea", "outcome": "unreachable", "reason": "no path" })
        );
        let delivered = RecipientReport {
            outcome: RecipientOutcome::Delivered,
            ..report
        };
        assert_eq!(
            serde_json::to_value(&delivered).unwrap()["outcome"],
            "delivered"
        );
        let refusal = PeerDecline::refused(&hash_of("d"), Some("Bea"), hash_of("own"));
        let refused = RecipientReport {
            outcome: RecipientOutcome::NotTrustedByPeer(refusal.clone()),
            ..delivered
        };
        assert_eq!(
            serde_json::to_value(&refused).unwrap(),
            serde_json::json!({
                "destination": hash_of("d"),
                "display_name": "Bea",
                "outcome": "not_trusted_by_peer",
                "kind": "refused",
                "message": refusal.to_string(),
                "next_action": refusal.next_action(),
            })
        );
        let outcome = BroadcastOutcome {
            id: hash_of("b"),
            recipients: vec![refused],
        };
        assert_eq!(outcome.tally().refused, 1);

        let message = PeerMessage::new(raw("hi"));
        let json = serde_json::to_value(&Envelope {
            from: "a".into(),
            to: "b".into(),
            payload: EnvelopePayload::Peer(Box::new(message.clone())),
            timestamp: chrono::Utc::now(),
        })
        .unwrap();
        assert_eq!(json["payload"]["type"], "peer");
        assert_eq!(json["payload"]["kind"], "message");
        assert_eq!(json["payload"]["via"], "direct");
        let back: Envelope = serde_json::from_value(json).unwrap();
        assert!(matches!(back.payload, EnvelopePayload::Peer(m) if *m == message));
    }

    #[test]
    fn a_silent_recipient_serialises_its_row_in_the_same_order_as_a_refusal() {
        let silence = PeerDecline::silent(&hash_of("d"), hash_of("own")).named(Some("Bea"));
        let silent = RecipientReport {
            destination: hash_of("d"),
            display_name: Some("Bea".into()),
            outcome: RecipientOutcome::NoAnswer(silence.clone()),
        };
        assert_eq!(
            serde_json::to_value(&silent).unwrap(),
            serde_json::json!({
                "destination": hash_of("d"),
                "display_name": "Bea",
                "outcome": "no_answer",
                "kind": "no_answer",
                "message": silence.to_string(),
                "next_action": silence.next_action(),
            })
        );
        let refusal = PeerDecline::refused(&hash_of("d"), Some("Bea"), hash_of("own"));
        let refused = RecipientReport {
            outcome: RecipientOutcome::NotTrustedByPeer(refusal.clone()),
            ..silent.clone()
        };
        let in_order = |outcome: &str, kind: &str, message: String, next_action: String| {
            format!(
                "{{\"destination\":{},\"display_name\":\"Bea\",\"outcome\":\"{outcome}\",\"kind\":\"{kind}\",\"message\":{},\"next_action\":{}}}",
                serde_json::to_string(&hash_of("d")).unwrap(),
                serde_json::to_string(&message).unwrap(),
                serde_json::to_string(&next_action).unwrap()
            )
        };
        assert_eq!(
            serde_json::to_string(&silent).unwrap(),
            in_order(
                "no_answer",
                "no_answer",
                silence.to_string(),
                silence.next_action()
            )
        );
        assert_eq!(
            serde_json::to_string(&refused).unwrap(),
            in_order(
                "not_trusted_by_peer",
                "refused",
                refusal.to_string(),
                refusal.next_action()
            )
        );
    }

    /// Records what the routing asks and hands over, standing in for the slot; admits
    /// every sender until `admit_up_to` messages have been offered, whoever sent them,
    /// or asks `limits` instead when they are set, and stages inline files under
    /// `staging_root` when one is set.
    struct RecordingSurface {
        delivered: Mutex<Vec<PeerMessage>>,
        filed: Mutex<Vec<PeerMessage>>,
        farewells: Mutex<Vec<Farewell>>,
        offered: Mutex<Vec<(String, String, String, PeerVia)>>,
        admit_up_to: usize,
        limits: Option<Arc<PeerLimits>>,
        staging_root: Option<PathBuf>,
    }

    impl Default for RecordingSurface {
        fn default() -> Self {
            Self::admitting(usize::MAX)
        }
    }

    impl RecordingSurface {
        fn admitting(admit_up_to: usize) -> Self {
            Self {
                delivered: Mutex::new(Vec::new()),
                filed: Mutex::new(Vec::new()),
                farewells: Mutex::new(Vec::new()),
                offered: Mutex::new(Vec::new()),
                admit_up_to,
                limits: None,
                staging_root: None,
            }
        }

        fn with_limits(mut self, limits: Arc<PeerLimits>) -> Self {
            self.limits = Some(limits);
            self
        }

        fn with_staging(mut self, root: PathBuf) -> Self {
            self.staging_root = Some(root);
            self
        }

        fn offered(&self) -> usize {
            self.offered.lock().len()
        }
    }

    impl PeerSurface for RecordingSurface {
        fn admit_peer_message(&self, request: &PeerAdmission) -> Result<(), PeerRefusal> {
            let mut offered = self.offered.lock();
            offered.push((
                request.source_identity.to_string(),
                request.source_destination.to_string(),
                request.message_id.to_string(),
                request.via,
            ));
            if let Some(limits) = &self.limits {
                return limits.admit_message(request.source_identity, Instant::now());
            }
            if offered.len() > self.admit_up_to {
                return Err(PeerRefusal {
                    reason: RefusalReason::RateLimited,
                    retry_after: Duration::from_secs(1),
                });
            }
            Ok(())
        }

        fn deliver_peer(&self, message: PeerMessage) {
            self.delivered.lock().push(message);
        }

        fn file_peer(&self, message: PeerMessage) {
            self.filed.lock().push(message);
        }

        fn note_farewell(&self, farewell: Farewell) {
            self.farewells.lock().push(farewell);
        }

        fn local_destination(&self) -> Option<String> {
            Some(hash_of("local"))
        }

        fn inbox_staging(&self) -> Option<InboxStaging> {
            self.staging_root.clone().map(InboxStaging::new)
        }
    }

    #[derive(Default)]
    struct CountingSink {
        messages: Mutex<Vec<InboundMessage>>,
    }

    impl InboundSink for CountingSink {
        fn deliver(&self, message: InboundMessage) -> Delivery {
            self.messages.lock().push(message);
            Delivery::Delivered
        }
    }

    #[test]
    fn peer_routing_recomputes_the_source_destination_and_drops_untrusted() {
        crate::testing::install_log_collector();
        let identity = hash_of("id-peer-route");
        let origin = OriginName([6u8; NAME_HASH_LEN]);
        let destination = destination_address(
            &origin.0,
            &AddressHash::new_from_hex_string(&identity).unwrap(),
        )
        .to_hex_string();
        let other_origin = OriginName([9u8; NAME_HASH_LEN]);
        let (trust, _tmp) = TrustList::default()
            .destination(&destination, &identity)
            .open("peer-routing");
        let surface = Arc::new(RecordingSurface::default());
        let inner = CountingSink::default();
        let routing = PeerRouting {
            trust: &trust,
            surface: Some(surface.clone() as Arc<dyn PeerSurface>),
            inner: &inner,
        };
        let message =
            OutboundPeer::new(PeerKind::Message, "stored\u{1b}[2J words", None, None, None)
                .unwrap();

        let stored = peer_lxmf_message(&message, &origin);
        routing.deliver(inbound(
            stored.fields.clone(),
            None,
            Some(stored.content.clone()),
            &identity,
        ));
        let from_untrusted_instance = peer_lxmf_message(&message, &other_origin);
        routing.deliver(inbound(
            from_untrusted_instance.fields.clone(),
            None,
            Some(from_untrusted_instance.content.clone()),
            &identity,
        ));
        routing.deliver(inbound(
            stored.fields.clone(),
            None,
            Some(stored.content.clone()),
            &hash_of("stranger"),
        ));
        routing.deliver(inbound(
            Some(Value::Map(vec![(
                Value::from(FIELD_CUSTOM_TYPE),
                Value::from(PEER_MESSAGE_TYPE),
            )])),
            None,
            None,
            &identity,
        ));
        routing.deliver(inbound(
            Some(Value::Map(vec![])),
            None,
            Some(b"plain lxmf".to_vec()),
            &identity,
        ));

        let delivered = surface.delivered.lock();
        assert_eq!(
            delivered.len(),
            1,
            "only the trusted instance's message lands"
        );
        assert_eq!(delivered[0].source_identity, identity);
        assert_eq!(delivered[0].source_destination, destination);
        assert_eq!(delivered[0].destination, hash_of("local"));
        assert_eq!(delivered[0].via, PeerVia::StoreAndForward);
        assert_eq!(delivered[0].message_id, message.id);
        assert_eq!(delivered[0].content, "stored words");
        drop(delivered);
        assert_eq!(
            inner.messages.lock().len(),
            1,
            "only the plain message reaches the inner sink"
        );
        let logs = crate::testing::debug_snapshot();
        assert!(
            logs.iter().any(|line| line
                == &format!(
                    "Propagated message from {} dropped: instance {} is not trusted",
                    &identity[..8],
                    &destination_address(
                        &other_origin.0,
                        &AddressHash::new_from_hex_string(&identity).unwrap()
                    )
                    .to_hex_string()[..8]
                )),
            "{logs:#?}"
        );
        assert!(logs.iter().any(|line| line
            == &format!(
                "Propagated peer message from {} dropped: custom data is missing or not a map",
                &identity[..8]
            )));
        assert!(
            !logs
                .iter()
                .any(|line| line.contains(&identity) || line.contains(&destination)),
            "the routing logs short hashes only"
        );

        let gone = PeerRouting {
            trust: &trust,
            surface: None,
            inner: &inner,
        };
        gone.deliver(inbound(
            stored.fields.clone(),
            None,
            Some(stored.content),
            &identity,
        ));
        assert_eq!(surface.delivered.lock().len(), 1);
        assert_eq!(
            inner.messages.lock().len(),
            1,
            "a peer message never falls through to the inner sink"
        );
    }

    /// A farewell from a trusted instance that arrives store-and-forward is taken as
    /// presence: it is noted as a departure at the time it was stamped, through the
    /// store-and-forward route, and is neither filed nor offered for admission. A plain
    /// bulletin on the same route still lands.
    #[test]
    fn a_stored_farewell_is_taken_as_presence_and_a_plain_stored_bulletin_still_lands() {
        let identity = hash_of("id-stored-farewell");
        let origin = OriginName([5u8; NAME_HASH_LEN]);
        let destination = destination_address(
            &origin.0,
            &AddressHash::new_from_hex_string(&identity).unwrap(),
        )
        .to_hex_string();
        let (trust, _tmp) = TrustList::default()
            .destination(&destination, &identity)
            .open("peer-routing-farewell");
        let surface = Arc::new(RecordingSurface::default());
        let inner = CountingSink::default();
        let routing = PeerRouting {
            trust: &trust,
            surface: Some(surface.clone() as Arc<dyn PeerSurface>),
            inner: &inner,
        };
        let farewell = farewell_message().unwrap();
        assert!(is_farewell(farewell.kind, farewell.fields.as_ref()));
        let stored = peer_lxmf_message(&farewell, &origin);

        routing.deliver(inbound(
            stored.fields.clone(),
            None,
            Some(stored.content.clone()),
            &identity,
        ));

        assert!(surface.delivered.lock().is_empty());
        assert!(surface.filed.lock().is_empty());
        let farewells = surface.farewells.lock().clone();
        assert_eq!(farewells.len(), 1, "{farewells:?}");
        assert_eq!(farewells[0].source_destination, destination);
        assert_eq!(farewells[0].message_id, farewell.id);
        assert_eq!(farewells[0].via, PeerVia::StoreAndForward);
        assert_eq!(
            farewells[0].sent_at,
            UNIX_EPOCH + Duration::from_secs(1_700_000_000)
        );
        assert_eq!(
            surface.offered(),
            0,
            "a farewell is not offered for admission"
        );
        assert!(inner.messages.lock().is_empty());

        let bulletin = peer_lxmf_message(&outbound(PeerKind::Bulletin, "news"), &origin);
        routing.deliver(inbound(
            bulletin.fields.clone(),
            None,
            Some(bulletin.content.clone()),
            &identity,
        ));
        assert_eq!(surface.delivered.lock().len(), 1);
    }

    /// The farewell with `fields` in place of its own, sent as it is: the sender's caps
    /// are not applied.
    fn farewell_with_fields(fields: serde_json::Value) -> OutboundPeer {
        OutboundPeer {
            fields: Some(fields),
            ..farewell_message().unwrap()
        }
    }

    /// `presence: leaving` padded so the fields encode to exactly `len` bytes of msgpack.
    fn padded_farewell_fields(len: usize) -> serde_json::Value {
        let padded = |pad: usize| serde_json::json!({ "presence": PRESENCE_LEAVING, "pad": "x".repeat(pad) });
        let encoded = |fields: &serde_json::Value| packed_len(&rmpv_from_json(fields));
        let overhead = encoded(&padded(1_000)) - 1_000;
        let fields = padded(len - overhead);
        assert_eq!(encoded(&fields), len, "a str16 header from 256 bytes up");
        fields
    }

    /// `presence: leaving` at the top level beside a sibling whose leaf sits `depth`
    /// levels deep, the fields map itself being the first level.
    fn deep_farewell_fields(depth: usize) -> serde_json::Value {
        let deep = (0..depth - 2).fold(
            serde_json::json!("leaf"),
            |inner, _| serde_json::json!({ "n": inner }),
        );
        serde_json::json!({ "presence": PRESENCE_LEAVING, "deep": deep })
    }

    fn farewell_fields_over_the_caps() -> [(&'static str, serde_json::Value); 2] {
        [
            (
                "too large",
                padded_farewell_fields(PEER_FIELDS_MAX_BYTES + 1),
            ),
            ("too deep", deep_farewell_fields(PEER_FIELDS_MAX_DEPTH + 1)),
        ]
    }

    fn farewell_fields_at_the_caps() -> [(&'static str, serde_json::Value); 3] {
        [
            ("small", serde_json::json!({ "presence": PRESENCE_LEAVING })),
            (
                "at the size cap",
                padded_farewell_fields(PEER_FIELDS_MAX_BYTES),
            ),
            (
                "at the depth cap",
                deep_farewell_fields(PEER_FIELDS_MAX_DEPTH),
            ),
        ]
    }

    /// Fields that only say `presence: leaving` once receipt strips the zero-width
    /// space out of their text.
    fn farewell_fields_cleaned_into_a_farewell() -> [(&'static str, serde_json::Value); 2] {
        [
            (
                "zero-width in the value",
                serde_json::json!({ "presence": "leav\u{200B}ing" }),
            ),
            (
                "zero-width in the key",
                serde_json::json!({ "pre\u{200B}sence": PRESENCE_LEAVING }),
            ),
        ]
    }

    /// A trusted instance's routing for the farewell cap tests, with the destination it
    /// recomputes for `origin`.
    fn farewell_cap_trust(
        tag: &str,
        identity: &str,
        origin: &OriginName,
    ) -> (Arc<TrustStore>, String, TempDir) {
        let destination = destination_address(
            &origin.0,
            &AddressHash::new_from_hex_string(identity).unwrap(),
        )
        .to_hex_string();
        let (trust, tmp) = TrustList::default()
            .destination(&destination, identity)
            .open(tag);
        (trust, destination, tmp)
    }

    /// A stored bulletin saying `presence: leaving` in fields that break a cap loses
    /// those fields on receipt, so it is an ordinary bulletin: offered for admission and
    /// delivered without fields, and no departure is noted.
    #[test]
    fn a_stored_farewell_whose_fields_break_a_cap_lands_as_an_ordinary_bulletin() {
        let identity = hash_of("id-stored-farewell-over");
        let origin = OriginName([5u8; NAME_HASH_LEN]);
        let (trust, destination, _tmp) =
            farewell_cap_trust("peer-routing-farewell-over", &identity, &origin);
        let inner = CountingSink::default();
        for (case, fields) in farewell_fields_over_the_caps() {
            let surface = Arc::new(RecordingSurface::default());
            let routing = PeerRouting {
                trust: &trust,
                surface: Some(surface.clone() as Arc<dyn PeerSurface>),
                inner: &inner,
            };
            let out = farewell_with_fields(fields);
            let stored = peer_lxmf_message(&out, &origin);

            let delivery = routing.deliver(inbound(
                stored.fields.clone(),
                None,
                Some(stored.content.clone()),
                &identity,
            ));

            assert_eq!(delivery, Delivery::Delivered, "{case}");
            assert!(surface.farewells.lock().is_empty(), "{case}");
            assert_eq!(surface.offered(), 1, "{case}: admitted and counted");
            let delivered = surface.delivered.lock();
            assert_eq!(delivered.len(), 1, "{case}");
            assert_eq!(delivered[0].kind, PeerKind::Bulletin, "{case}");
            assert_eq!(delivered[0].message_id, out.id, "{case}");
            assert_eq!(delivered[0].source_destination, destination, "{case}");
            assert_eq!(delivered[0].fields, None, "{case}: the fields are dropped");
            assert!(surface.filed.lock().is_empty(), "{case}");
        }
        assert!(inner.messages.lock().is_empty());
    }

    /// A stored bulletin whose fields say `presence: leaving` only once cleaned is an
    /// ordinary bulletin: offered for admission and delivered with its cleaned fields,
    /// and no departure is noted.
    #[test]
    fn a_stored_bulletin_cleaned_into_a_farewell_lands_as_an_ordinary_bulletin() {
        let identity = hash_of("id-stored-farewell-cleaned");
        let origin = OriginName([5u8; NAME_HASH_LEN]);
        let (trust, destination, _tmp) =
            farewell_cap_trust("peer-routing-farewell-cleaned", &identity, &origin);
        let inner = CountingSink::default();
        for (case, fields) in farewell_fields_cleaned_into_a_farewell() {
            let surface = Arc::new(RecordingSurface::default());
            let routing = PeerRouting {
                trust: &trust,
                surface: Some(surface.clone() as Arc<dyn PeerSurface>),
                inner: &inner,
            };
            let kept = clean_fields(fields.clone()).unwrap();
            let out = farewell_with_fields(fields);
            let stored = peer_lxmf_message(&out, &origin);

            let delivery = routing.deliver(inbound(
                stored.fields.clone(),
                None,
                Some(stored.content.clone()),
                &identity,
            ));

            assert_eq!(delivery, Delivery::Delivered, "{case}");
            assert!(surface.farewells.lock().is_empty(), "{case}");
            assert_eq!(surface.offered(), 1, "{case}: admitted and counted");
            let delivered = surface.delivered.lock();
            assert_eq!(delivered.len(), 1, "{case}");
            assert_eq!(delivered[0].kind, PeerKind::Bulletin, "{case}");
            assert_eq!(delivered[0].message_id, out.id, "{case}");
            assert_eq!(delivered[0].source_destination, destination, "{case}");
            assert_eq!(delivered[0].fields, Some(kept), "{case}");
            assert!(surface.filed.lock().is_empty(), "{case}");
        }
        assert!(inner.messages.lock().is_empty());
    }

    /// A stored farewell whose fields stay within both caps, right up to the edge, is
    /// still presence: noted, never offered, delivered or filed.
    #[test]
    fn a_stored_farewell_within_the_field_caps_is_still_presence() {
        let identity = hash_of("id-stored-farewell-at");
        let origin = OriginName([5u8; NAME_HASH_LEN]);
        let (trust, destination, _tmp) =
            farewell_cap_trust("peer-routing-farewell-at", &identity, &origin);
        let inner = CountingSink::default();
        for (case, fields) in farewell_fields_at_the_caps() {
            let surface = Arc::new(RecordingSurface::default());
            let routing = PeerRouting {
                trust: &trust,
                surface: Some(surface.clone() as Arc<dyn PeerSurface>),
                inner: &inner,
            };
            let out = farewell_with_fields(fields);
            let stored = peer_lxmf_message(&out, &origin);

            let delivery = routing.deliver(inbound(
                stored.fields.clone(),
                None,
                Some(stored.content.clone()),
                &identity,
            ));

            assert_eq!(delivery, Delivery::Presence, "{case}");
            let farewells = surface.farewells.lock();
            assert_eq!(farewells.len(), 1, "{case}: {farewells:?}");
            assert_eq!(farewells[0].message_id, out.id, "{case}");
            assert_eq!(farewells[0].source_destination, destination, "{case}");
            assert_eq!(surface.offered(), 0, "{case}: not admitted or counted");
            assert!(surface.delivered.lock().is_empty(), "{case}");
            assert!(surface.filed.lock().is_empty(), "{case}");
        }
        assert!(inner.messages.lock().is_empty());
    }

    /// Only a bulletin whose `fields.presence` is `leaving` is a farewell; the farewell
    /// this node sends is one, with its fixed words.
    #[test]
    fn a_farewell_is_a_bulletin_whose_presence_is_leaving() {
        let leaving = serde_json::json!({ "presence": "leaving" });
        assert!(is_farewell(PeerKind::Bulletin, Some(&leaving)));
        for kind in [PeerKind::Message, PeerKind::Ask, PeerKind::Reply] {
            assert!(!is_farewell(kind, Some(&leaving)), "{kind:?}");
        }
        assert!(!is_farewell(PeerKind::Bulletin, None));
        assert!(!is_farewell(
            PeerKind::Bulletin,
            Some(&serde_json::json!({ "presence": "arriving" }))
        ));
        assert!(!is_farewell(
            PeerKind::Bulletin,
            Some(&serde_json::json!({ "presence": ["leaving"] }))
        ));

        let farewell = farewell_message().unwrap();
        assert_eq!(farewell.kind, PeerKind::Bulletin);
        assert_eq!(farewell.content, "leaving");
        assert_eq!(farewell.fields, Some(leaving));
        assert_eq!(FAREWELL_BUDGET, Duration::from_secs(2));
    }

    /// A trust list holding `identity` for all destinations and binding `origin` to
    /// another identity, with a key-change recorder attached; the store's protection flag
    /// is left at its default.
    fn colliding_routing(
        tag: &str,
        identity: &str,
        origin: &OriginName,
    ) -> (Arc<TrustStore>, Arc<KeyChangeSurface>, String, TempDir) {
        let bound_to = hash_of("id-bound-elsewhere");
        let bound = destination_address(
            &origin.0,
            &AddressHash::new_from_hex_string(&bound_to).unwrap(),
        )
        .to_hex_string();
        let (trust, tmp) = TrustList::default()
            .identity(identity, true)
            .destination(&bound, &bound_to)
            .open(tag);
        let surface = Arc::new(KeyChangeSurface::default());
        trust.attach_surface(Arc::downgrade(&surface) as Weak<dyn KnockSurface>);
        (trust, surface, bound, tmp)
    }

    fn mark_on(trust: &TrustStore, bound: &str) -> Option<String> {
        trust
            .records()
            .into_iter()
            .find(|record| record.hash == bound)
            .and_then(|record| record.key_changed)
            .map(|mark| mark.seen_identity)
    }

    /// A stored message from an identity trusted for all destinations, naming an instance
    /// bound to another identity, is judged as its link request would be: with collision
    /// protection off it is delivered, the bound record is marked with the sender as the
    /// identity seen, and the human gets one warning.
    #[test]
    fn a_stored_message_from_a_trusted_for_all_identity_over_a_colliding_record_is_delivered_with_a_warning()
     {
        let identity = hash_of("id-rotated-stored");
        let origin = OriginName([7u8; NAME_HASH_LEN]);
        let (trust, notes, bound, _tmp) =
            colliding_routing("peer-routing-collision-served", &identity, &origin);
        let surface = Arc::new(RecordingSurface::default());
        let inner = CountingSink::default();
        let routing = PeerRouting {
            trust: &trust,
            surface: Some(surface.clone() as Arc<dyn PeerSurface>),
            inner: &inner,
        };
        let stored = peer_lxmf_message(&outbound(PeerKind::Message, "stored"), &origin);

        routing.deliver(inbound(
            stored.fields.clone(),
            None,
            Some(stored.content.clone()),
            &identity,
        ));

        let delivered = surface.delivered.lock();
        assert_eq!(delivered.len(), 1, "{delivered:#?}");
        assert_eq!(delivered[0].source_identity, identity);
        assert_eq!(delivered[0].via, PeerVia::StoreAndForward);
        drop(delivered);
        assert_eq!(mark_on(&trust, &bound), Some(identity.clone()));
        let texts = notes.texts();
        assert_eq!(texts.len(), 1, "{texts:#?}");
        assert!(texts[0].starts_with("warning: "), "{}", texts[0]);
        assert!(texts[0].contains("is served"), "{}", texts[0]);
    }

    /// The same message under collision protection is dropped as any untrusted instance's
    /// is, the record is marked all the same, and the human gets the error.
    #[test]
    fn collision_protection_refuses_a_stored_message_over_a_colliding_record_with_an_error() {
        crate::testing::install_log_collector();
        let identity = hash_of("id-rotated-refused");
        let origin = OriginName([8u8; NAME_HASH_LEN]);
        let (trust, notes, bound, _tmp) =
            colliding_routing("peer-routing-collision-refused", &identity, &origin);
        trust.set_collision_protection(true);
        let surface = Arc::new(RecordingSurface::default());
        let inner = CountingSink::default();
        let routing = PeerRouting {
            trust: &trust,
            surface: Some(surface.clone() as Arc<dyn PeerSurface>),
            inner: &inner,
        };
        let stored = peer_lxmf_message(&outbound(PeerKind::Message, "stored"), &origin);

        routing.deliver(inbound(
            stored.fields.clone(),
            None,
            Some(stored.content.clone()),
            &identity,
        ));

        assert!(surface.delivered.lock().is_empty());
        assert_eq!(surface.offered(), 0, "admission is never asked");
        assert!(inner.messages.lock().is_empty());
        let dest8 = &destination_address(
            &origin.0,
            &AddressHash::new_from_hex_string(&identity).unwrap(),
        )
        .to_hex_string()[..8];
        let expected = format!(
            "Propagated message from {} dropped: instance {dest8} is not trusted",
            &identity[..8]
        );
        let logs = crate::testing::debug_snapshot();
        assert!(logs.contains(&expected), "{logs:#?}");
        assert_eq!(mark_on(&trust, &bound), Some(identity.clone()));
        let texts = notes.texts();
        assert_eq!(texts.len(), 1, "{texts:#?}");
        assert!(texts[0].starts_with("error: "), "{}", texts[0]);
        assert!(texts[0].contains("is refused"), "{}", texts[0]);
    }

    /// The store-and-forward message path judges a presence-only rotation as the link
    /// does. The sender is trusted for all destinations and names an instance no record
    /// carries but the peer table holds under another identity trusted for all
    /// destinations. Under `mesh.collision_protection` the message is dropped as any
    /// untrusted instance's is, admission is never asked, the human gets one `error:` line
    /// naming both identities, nothing is marked (there is no record to mark) and
    /// `trust.yaml` keeps its bytes; with protection off the same message is delivered and
    /// the path adds no line of its own (the warning for that mode is the announce path's).
    #[test]
    fn a_stored_message_over_an_instance_heard_under_another_trusted_for_all_identity_is_refused_under_protection()
     {
        crate::testing::install_log_collector();
        let sender = hash_of("id-sender-now");
        let earlier = hash_of("id-heard-earlier");
        let origin = OriginName([0x5b_u8; NAME_HASH_LEN]);
        let (trust, tmp) = TrustList::default()
            .identity(&sender, true)
            .identity(&earlier, true)
            .open("peer-routing-presence-collision-protected");
        let notes = Arc::new(KeyChangeSurface::default());
        trust.attach_surface(Arc::downgrade(&notes) as Weak<dyn KnockSurface>);
        let peers = Arc::new(
            crate::mesh::peers::PeerTable::load(tmp.path.join("peers.json"), SystemTime::now())
                .unwrap(),
        );
        trust.attach_presence(
            Arc::downgrade(&peers) as Weak<dyn crate::mesh::trust::InstancePresence>
        );
        let earlier_destination = destination_address(
            &origin.0,
            &AddressHash::new_from_hex_string(&earlier).unwrap(),
        )
        .to_hex_string();
        peers.observe(
            crate::mesh::peers::PeerSighting {
                destination_hash: earlier_destination,
                identity_hash: earlier.clone(),
                name_hash: hex_lower(&origin.0),
                public_key: None,
                display_name: None,
                protocol_version: 1,
                hops: 1,
            },
            SystemTime::now(),
        );
        let sender_destination = destination_address(
            &origin.0,
            &AddressHash::new_from_hex_string(&sender).unwrap(),
        )
        .to_hex_string();
        let before = std::fs::read(trust.path()).unwrap();
        trust.set_collision_protection(true);
        let (surface, inner) = recorders();

        deliver_stored(&trust, &surface, &inner, &sender, &origin, "first");

        assert!(surface.delivered.lock().is_empty());
        assert_eq!(surface.offered(), 0, "admission is never asked");
        assert!(inner.messages.lock().is_empty());
        let expected = format!(
            "Propagated message from {} dropped: instance {} is not trusted",
            &sender[..8],
            &sender_destination[..8]
        );
        let logs = crate::testing::debug_snapshot();
        assert!(logs.contains(&expected), "{logs:#?}");
        assert!(
            trust
                .records()
                .iter()
                .all(|record| record.key_changed.is_none()),
            "{:#?}",
            trust.records()
        );
        assert_eq!(std::fs::read(trust.path()).unwrap(), before);
        let texts = notes.texts();
        assert_eq!(texts.len(), 1, "{texts:#?}");
        let text = &texts[0];
        assert!(text.starts_with("error: "), "{text}");
        assert!(text.contains(&earlier), "{text}");
        assert!(text.contains(&sender), "{text}");
        assert!(text.contains("is refused when it asks"), "{text}");
        assert!(text.contains("nothing is marked"), "{text}");
        assert!(
            text.contains(&format!(".mesh access trust session {sender_destination}")),
            "{text}"
        );

        deliver_stored(&trust, &surface, &inner, &sender, &origin, "second");
        assert!(
            surface.delivered.lock().is_empty(),
            "the refusal holds per message"
        );
        assert_eq!(notes.texts().len(), 1, "the line is earned once");

        trust.set_collision_protection(false);
        deliver_stored(&trust, &surface, &inner, &sender, &origin, "third");
        let delivered = surface.delivered.lock();
        assert_eq!(delivered.len(), 1, "{delivered:#?}");
        assert_eq!(delivered[0].content, "third");
        assert_eq!(delivered[0].source_identity, sender);
        drop(delivered);
        assert_eq!(
            notes.texts().len(),
            1,
            "protection off: the message path adds no line of its own: {:#?}",
            notes.texts()
        );
        assert!(
            trust
                .records()
                .iter()
                .all(|record| record.key_changed.is_none())
        );
        assert_eq!(std::fs::read(trust.path()).unwrap(), before);
    }

    /// Recorders for what a routing hands the surface and the inner sink.
    fn recorders() -> (Arc<RecordingSurface>, Arc<CountingSink>) {
        (
            Arc::new(RecordingSurface::default()),
            Arc::new(CountingSink::default()),
        )
    }

    fn deliver_stored(
        trust: &TrustStore,
        surface: &Arc<RecordingSurface>,
        inner: &Arc<CountingSink>,
        identity: &str,
        origin: &OriginName,
        content: &str,
    ) {
        let routing = PeerRouting {
            trust,
            surface: Some(surface.clone() as Arc<dyn PeerSurface>),
            inner: inner.as_ref(),
        };
        let stored = peer_lxmf_message(&outbound(PeerKind::Message, content), origin);
        routing.deliver(inbound(
            stored.fields.clone(),
            None,
            Some(stored.content.clone()),
            identity,
        ));
    }

    /// The mark is first-wins: a second stored message from the same rotated identity over
    /// the already-marked record is delivered like the first and the human is not told
    /// again.
    #[test]
    fn a_second_stored_message_over_a_marked_record_is_delivered_and_warns_no_more() {
        let identity = hash_of("id-rotated-twice");
        let origin = OriginName([9u8; NAME_HASH_LEN]);
        let (trust, notes, bound, _tmp) =
            colliding_routing("peer-routing-collision-twice", &identity, &origin);
        let (surface, inner) = recorders();

        deliver_stored(&trust, &surface, &inner, &identity, &origin, "first");
        deliver_stored(&trust, &surface, &inner, &identity, &origin, "second");

        let delivered = surface.delivered.lock();
        assert_eq!(delivered.len(), 2, "{delivered:#?}");
        assert_eq!(delivered[0].content, "first");
        assert_eq!(delivered[1].content, "second");
        drop(delivered);
        assert!(inner.messages.lock().is_empty());
        assert_eq!(mark_on(&trust, &bound), Some(identity.clone()));
        let texts = notes.texts();
        assert_eq!(texts.len(), 1, "one line per record: {texts:#?}");
        assert!(texts[0].starts_with("warning: "), "{}", texts[0]);
    }

    /// An explicit destination allow admits in either mode: the sender's own recomputed
    /// destination is on the list, so the old record it supersedes is no collision: the
    /// message is delivered under protection too, nothing is marked and nobody is told.
    #[test]
    fn an_explicit_destination_allow_admits_a_stored_message_under_protection_without_a_mark() {
        for protection in [false, true] {
            let identity = hash_of("id-rotated-allowed");
            let origin = OriginName([10u8; NAME_HASH_LEN]);
            let bound_to = hash_of("id-bound-elsewhere");
            let old = destination_address(
                &origin.0,
                &AddressHash::new_from_hex_string(&bound_to).unwrap(),
            )
            .to_hex_string();
            let new = destination_address(
                &origin.0,
                &AddressHash::new_from_hex_string(&identity).unwrap(),
            )
            .to_hex_string();
            let (trust, _tmp) = TrustList::default()
                .destination(&new, &identity)
                .destination(&old, &bound_to)
                .open("peer-routing-collision-allowed");
            trust.set_collision_protection(protection);
            let notes = Arc::new(KeyChangeSurface::default());
            trust.attach_surface(Arc::downgrade(&notes) as Weak<dyn KnockSurface>);
            let (surface, inner) = recorders();

            deliver_stored(&trust, &surface, &inner, &identity, &origin, "allowed");

            let delivered = surface.delivered.lock();
            assert_eq!(
                delivered.len(),
                1,
                "protection {protection}: {delivered:#?}"
            );
            assert_eq!(delivered[0].source_destination, new);
            drop(delivered);
            assert_eq!(mark_on(&trust, &old), None, "protection {protection}");
            assert_eq!(mark_on(&trust, &new), None, "protection {protection}");
            assert!(
                notes.texts().is_empty(),
                "protection {protection}: {:#?}",
                notes.texts()
            );
        }
    }

    /// A blocked identity is silence before any record is touched: its stored message over
    /// a colliding record is dropped, the record stays clean and the human hears nothing.
    #[test]
    fn a_blocked_identitys_stored_message_over_a_colliding_record_marks_nothing() {
        let identity = hash_of("id-rotated-blocked");
        let origin = OriginName([11u8; NAME_HASH_LEN]);
        let bound_to = hash_of("id-bound-elsewhere");
        let bound = destination_address(
            &origin.0,
            &AddressHash::new_from_hex_string(&bound_to).unwrap(),
        )
        .to_hex_string();
        let (trust, tmp) = TrustList::default()
            .block(&identity)
            .destination(&bound, &bound_to)
            .open("peer-routing-collision-blocked");
        let notes = Arc::new(KeyChangeSurface::default());
        trust.attach_surface(Arc::downgrade(&notes) as Weak<dyn KnockSurface>);
        let trust_path = crate::mesh::mesh_config_dir(&tmp.path).join("trust.yaml");
        let before = std::fs::read(&trust_path).unwrap();
        let (surface, inner) = recorders();

        deliver_stored(&trust, &surface, &inner, &identity, &origin, "blocked");

        assert!(surface.delivered.lock().is_empty());
        assert_eq!(surface.offered(), 0);
        assert!(inner.messages.lock().is_empty());
        assert_eq!(mark_on(&trust, &bound), None);
        assert!(notes.texts().is_empty(), "{:#?}", notes.texts());
        assert_eq!(
            std::fs::read(&trust_path).unwrap(),
            before,
            "trust.yaml untouched"
        );
    }

    /// A stranger (no record at all) is silenced before the destination tier on the
    /// store-and-forward path: its stored message over a colliding record is dropped and
    /// the path neither marks nor tells; the announce is where a stranger's collision is
    /// caught.
    #[test]
    fn a_strangers_stored_message_over_a_colliding_record_is_silent() {
        let identity = hash_of("id-rotated-stranger");
        let origin = OriginName([12u8; NAME_HASH_LEN]);
        let bound_to = hash_of("id-bound-elsewhere");
        let bound = destination_address(
            &origin.0,
            &AddressHash::new_from_hex_string(&bound_to).unwrap(),
        )
        .to_hex_string();
        let (trust, _tmp) = TrustList::default()
            .destination(&bound, &bound_to)
            .open("peer-routing-collision-stranger");
        let notes = Arc::new(KeyChangeSurface::default());
        trust.attach_surface(Arc::downgrade(&notes) as Weak<dyn KnockSurface>);
        let (surface, inner) = recorders();

        deliver_stored(&trust, &surface, &inner, &identity, &origin, "stranger");

        assert!(surface.delivered.lock().is_empty());
        assert_eq!(surface.offered(), 0);
        assert!(inner.messages.lock().is_empty());
        assert_eq!(
            mark_on(&trust, &bound),
            None,
            "a stranger's stored message marked the record; surfaced: {:#?}",
            notes.texts()
        );
        assert!(notes.texts().is_empty(), "{:#?}", notes.texts());
    }

    /// No collision, no write: a trusted sender whose instance is on no record leaves
    /// `trust.yaml` byte for byte and surfaces nothing.
    #[test]
    fn a_non_colliding_stored_message_writes_no_trust_file_and_tells_nobody() {
        let identity = hash_of("id-plain-sender");
        let origin = OriginName([13u8; NAME_HASH_LEN]);
        let (trust, tmp) = TrustList::default()
            .identity(&identity, true)
            .open("peer-routing-no-collision");
        let notes = Arc::new(KeyChangeSurface::default());
        trust.attach_surface(Arc::downgrade(&notes) as Weak<dyn KnockSurface>);
        let trust_path = crate::mesh::mesh_config_dir(&tmp.path).join("trust.yaml");
        let before = std::fs::read(&trust_path).unwrap();
        let (surface, inner) = recorders();

        deliver_stored(&trust, &surface, &inner, &identity, &origin, "plain");

        assert_eq!(surface.delivered.lock().len(), 1);
        assert!(notes.texts().is_empty(), "{:#?}", notes.texts());
        assert_eq!(
            std::fs::read(&trust_path).unwrap(),
            before,
            "trust.yaml untouched"
        );
    }

    /// Deny wins first, and a collision is marked in every case: a sender whose own
    /// recomputed destination is denied, naming an instance bound to another identity, has
    /// its stored message dropped, the bound record marked and one error surfaced.
    #[test]
    fn a_denied_senders_stored_message_over_a_colliding_record_is_dropped_marked_and_an_error() {
        let identity = hash_of("id-rotated-denied");
        let origin = OriginName([14u8; NAME_HASH_LEN]);
        let bound_to = hash_of("id-bound-elsewhere");
        let bound = destination_address(
            &origin.0,
            &AddressHash::new_from_hex_string(&bound_to).unwrap(),
        )
        .to_hex_string();
        let denied = destination_address(
            &origin.0,
            &AddressHash::new_from_hex_string(&identity).unwrap(),
        )
        .to_hex_string();
        let (trust, _tmp) = TrustList::default()
            .identity(&identity, true)
            .deny(&denied)
            .destination(&bound, &bound_to)
            .open("peer-routing-collision-denied");
        let notes = Arc::new(KeyChangeSurface::default());
        trust.attach_surface(Arc::downgrade(&notes) as Weak<dyn KnockSurface>);
        let (surface, inner) = recorders();

        deliver_stored(&trust, &surface, &inner, &identity, &origin, "denied");

        assert!(surface.delivered.lock().is_empty());
        assert_eq!(surface.offered(), 0);
        assert!(inner.messages.lock().is_empty());
        assert_eq!(mark_on(&trust, &bound), Some(identity.clone()));
        let texts = notes.texts();
        assert_eq!(texts.len(), 1, "{texts:#?}");
        assert!(texts[0].starts_with("error: "), "{}", texts[0]);
        assert!(texts[0].contains("is refused"), "{}", texts[0]);
    }

    /// The standing gate sits before the protection flag: a stranger's stored message over
    /// a colliding record is dropped in either mode, nothing is marked, `trust.yaml` is
    /// byte for byte, the human hears nothing, and the drop is logged as an unknown
    /// identity rather than an untrusted instance.
    #[test]
    fn a_strangers_stored_message_is_silent_in_either_mode_and_leaves_trust_yaml_alone() {
        crate::testing::install_log_collector();
        for protection in [false, true] {
            let identity = hash_of("id-rotated-stranger-2");
            let origin = OriginName([15u8; NAME_HASH_LEN]);
            let bound_to = hash_of("id-bound-elsewhere");
            let bound = destination_address(
                &origin.0,
                &AddressHash::new_from_hex_string(&bound_to).unwrap(),
            )
            .to_hex_string();
            let (trust, tmp) = TrustList::default()
                .destination(&bound, &bound_to)
                .open("peer-routing-collision-stranger-modes");
            trust.set_collision_protection(protection);
            let notes = Arc::new(KeyChangeSurface::default());
            trust.attach_surface(Arc::downgrade(&notes) as Weak<dyn KnockSurface>);
            let trust_path = crate::mesh::mesh_config_dir(&tmp.path).join("trust.yaml");
            let before = std::fs::read(&trust_path).unwrap();
            let (surface, inner) = recorders();

            deliver_stored(&trust, &surface, &inner, &identity, &origin, "stranger");

            assert!(
                surface.delivered.lock().is_empty(),
                "protection {protection}"
            );
            assert_eq!(surface.offered(), 0, "protection {protection}");
            assert!(inner.messages.lock().is_empty(), "protection {protection}");
            assert_eq!(mark_on(&trust, &bound), None, "protection {protection}");
            assert!(
                notes.texts().is_empty(),
                "protection {protection}: {:#?}",
                notes.texts()
            );
            assert_eq!(
                std::fs::read(&trust_path).unwrap(),
                before,
                "protection {protection}: trust.yaml untouched"
            );
            let expected = format!(
                "Propagated message from {} dropped: unknown identity",
                &identity[..8]
            );
            let logs = crate::testing::debug_snapshot();
            assert!(
                logs.contains(&expected),
                "protection {protection}: {logs:#?}"
            );
        }
    }

    /// The drops before the verdict each log their own line: a signer whose hash does not
    /// parse is dropped as a malformed peer message, and a blocked identity's message is
    /// dropped as blocked under its kind. Neither reaches the surface or the inner sink.
    #[test]
    fn a_stored_message_from_a_malformed_or_blocked_signer_is_dropped_with_its_own_line() {
        crate::testing::install_log_collector();
        let origin = OriginName([18u8; NAME_HASH_LEN]);
        let malformed = "malformed-signer";
        let blocked = hash_of("zq-blocked-sender");
        let (trust, _tmp) = TrustList::default()
            .block(&blocked)
            .open("peer-routing-pre-verdict-drops");
        let (surface, inner) = recorders();
        let routing = PeerRouting {
            trust: &trust,
            surface: Some(surface.clone() as Arc<dyn PeerSurface>),
            inner: inner.as_ref(),
        };
        let stored = peer_lxmf_message(&outbound(PeerKind::Message, "dropped"), &origin);

        for signer in [malformed, blocked.as_str()] {
            let delivery = routing.deliver(inbound(
                stored.fields.clone(),
                None,
                Some(stored.content.clone()),
                signer,
            ));
            assert_eq!(delivery, Delivery::Dropped, "{signer}");
        }

        assert!(surface.delivered.lock().is_empty());
        assert_eq!(surface.offered(), 0);
        assert!(inner.messages.lock().is_empty());
        let logs = crate::testing::debug_snapshot();
        let expected = format!(
            "Propagated peer message from {} dropped: the signer's hash is malformed",
            &malformed[..8]
        );
        assert!(logs.contains(&expected), "{logs:#?}");
        let expected = format!(
            "Propagated message from {} dropped: blocked identity",
            &blocked[..8]
        );
        assert!(logs.contains(&expected), "{logs:#?}");
    }

    /// The mark comes before the refusal returns: under collision protection a stored
    /// message over a colliding record comes back dropped with the bound record already
    /// marked, and the drop is logged as an untrusted instance.
    #[test]
    fn a_refused_stored_message_over_a_colliding_record_is_marked_and_then_dropped() {
        crate::testing::install_log_collector();
        let identity = hash_of("zq-marked-then-dropped");
        let origin = OriginName([19u8; NAME_HASH_LEN]);
        let (trust, _notes, bound, _tmp) =
            colliding_routing("peer-routing-mark-then-drop", &identity, &origin);
        trust.set_collision_protection(true);
        let (surface, inner) = recorders();
        let routing = PeerRouting {
            trust: &trust,
            surface: Some(surface.clone() as Arc<dyn PeerSurface>),
            inner: inner.as_ref(),
        };
        let stored = peer_lxmf_message(&outbound(PeerKind::Message, "refused"), &origin);

        let delivery = routing.deliver(inbound(
            stored.fields.clone(),
            None,
            Some(stored.content.clone()),
            &identity,
        ));

        assert_eq!(delivery, Delivery::Dropped);
        assert_eq!(mark_on(&trust, &bound), Some(identity.clone()));
        assert!(surface.delivered.lock().is_empty());
        assert_eq!(surface.offered(), 0);
        let dest8 = &destination_address(
            &origin.0,
            &AddressHash::new_from_hex_string(&identity).unwrap(),
        )
        .to_hex_string()[..8];
        let expected = format!(
            "Propagated message from {} dropped: instance {dest8} is not trusted",
            &identity[..8]
        );
        let logs = crate::testing::debug_snapshot();
        assert!(logs.contains(&expected), "{logs:#?}");
    }

    /// The store-and-forward twin of the link path's identity-changed refusal: an identity
    /// trusted for its own instance only, whose stored message names an instance bound to
    /// another identity, passes the standing gate, is refused by the verdict, marks the
    /// bound record with itself as the identity seen and earns the human one error, in
    /// either mode, since protection only widens what an all-destinations identity is
    /// refused. Its own grant is untouched: the next stored message under its own instance
    /// is delivered and the human is not told again.
    #[test]
    fn a_destination_tier_senders_stored_message_naming_a_foreign_instance_is_refused_marked_and_an_error()
     {
        for protection in [false, true] {
            let sender = hash_of("id-standing-elsewhere");
            let shared = OriginName([16u8; NAME_HASH_LEN]);
            let own = OriginName([17u8; NAME_HASH_LEN]);
            let bound_to = hash_of("id-bound-elsewhere");
            let bound = destination_address(
                &shared.0,
                &AddressHash::new_from_hex_string(&bound_to).unwrap(),
            )
            .to_hex_string();
            let own_destination =
                destination_address(&own.0, &AddressHash::new_from_hex_string(&sender).unwrap())
                    .to_hex_string();
            let (trust, _tmp) = TrustList::default()
                .destination(&bound, &bound_to)
                .destination(&own_destination, &sender)
                .open("peer-routing-collision-standing");
            trust.set_collision_protection(protection);
            let notes = Arc::new(KeyChangeSurface::default());
            trust.attach_surface(Arc::downgrade(&notes) as Weak<dyn KnockSurface>);
            let (surface, inner) = recorders();

            deliver_stored(&trust, &surface, &inner, &sender, &shared, "foreign");

            assert!(
                surface.delivered.lock().is_empty(),
                "protection {protection}"
            );
            assert_eq!(surface.offered(), 0, "protection {protection}");
            assert!(inner.messages.lock().is_empty(), "protection {protection}");
            assert_eq!(
                mark_on(&trust, &bound),
                Some(sender.clone()),
                "protection {protection}: the bound record is marked with the sender"
            );
            assert_eq!(
                mark_on(&trust, &own_destination),
                None,
                "protection {protection}: the sender's own record is not marked"
            );
            let texts = notes.texts();
            assert_eq!(texts.len(), 1, "protection {protection}: {texts:#?}");
            assert!(texts[0].starts_with("error: "), "{}", texts[0]);
            assert!(texts[0].contains("is refused"), "{}", texts[0]);

            deliver_stored(&trust, &surface, &inner, &sender, &own, "mine");

            let delivered = surface.delivered.lock();
            assert_eq!(
                delivered.len(),
                1,
                "protection {protection}: {delivered:#?}"
            );
            assert_eq!(delivered[0].content, "mine");
            assert_eq!(delivered[0].source_destination, own_destination);
            drop(delivered);
            assert_eq!(
                notes.texts().len(),
                1,
                "protection {protection}: no second line: {:#?}",
                notes.texts()
            );
        }
    }

    /// A session-only grant is standing too: the standing gate on the store-and-forward
    /// path lets a peer trusted with `.mesh trust --session` through, its stored message is
    /// delivered under its own instance, and the file the session never wrote to stays
    /// byte for byte.
    #[test]
    fn a_session_trusted_senders_stored_message_passes_the_standing_gate() {
        use crate::mesh::peers::{PeerSighting, PeerTable};
        use crate::mesh::test_support::MeshOn;

        let key = PrivateIdentity::new_from_rand(OsRng);
        let identity = key.address_hash().to_hex_string();
        let origin = OriginName([18u8; NAME_HASH_LEN]);
        let destination = destination_address(&origin.0, key.address_hash()).to_hex_string();
        let (trust, tmp) = TrustList::default().open("peer-routing-session-standing");
        let notes = Arc::new(KeyChangeSurface::default());
        trust.attach_surface(Arc::downgrade(&notes) as Weak<dyn KnockSurface>);
        let now = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_790_000_100);
        let peers = Arc::new(PeerTable::load(tmp.path.join("peers.json"), now).unwrap());
        peers.observe(
            PeerSighting {
                destination_hash: destination.clone(),
                identity_hash: identity.clone(),
                name_hash: hex_lower(&origin.0),
                public_key: None,
                display_name: Some("Bob".to_string()),
                protocol_version: 1,
                hops: 1,
            },
            now,
        );
        let (surface, inner) = recorders();

        deliver_stored(&trust, &surface, &inner, &identity, &origin, "before");
        assert!(
            surface.delivered.lock().is_empty(),
            "a stranger until the session grant"
        );

        let trust_path = crate::mesh::mesh_config_dir(&tmp.path).join("trust.yaml");
        let before = std::fs::read(&trust_path).unwrap();
        trust
            .trust_destination_for_session(
                &MeshOn(peers, Mutex::new(Vec::new())),
                &destination,
                now,
            )
            .unwrap();
        assert_eq!(std::fs::read(&trust_path).unwrap(), before);

        deliver_stored(&trust, &surface, &inner, &identity, &origin, "after");

        let delivered = surface.delivered.lock();
        assert_eq!(delivered.len(), 1, "{delivered:#?}");
        assert_eq!(delivered[0].content, "after");
        assert_eq!(delivered[0].source_destination, destination);
        assert_eq!(delivered[0].via, PeerVia::StoreAndForward);
        drop(delivered);
        assert!(notes.texts().is_empty(), "{:#?}", notes.texts());
        assert_eq!(
            std::fs::read(&trust_path).unwrap(),
            before,
            "a session grant never reaches the file"
        );
    }

    /// Admission is asked before a message is delivered on either path, with the
    /// sender, its instance, the id and the path, so a refused sender never reaches
    /// `deliver_peer`: over the link it hears `Throttled` instead of the
    /// acknowledgement and nothing is filed; off a propagation node the message is
    /// filed with `file_peer` and the surface owes the sender the typed reply.
    #[tokio::test]
    async fn both_inbound_paths_ask_admission_before_delivering() {
        let identity = PrivateIdentity::new_from_rand(OsRng);
        let identity_hex = identity.address_hash().to_hex_string();
        let origin = OriginName([6u8; NAME_HASH_LEN]);
        let destination = destination_address(&origin.0, identity.address_hash()).to_hex_string();
        let surface = Arc::new(RecordingSurface::admitting(1));
        let handler = PeerMessageHandler::new(Arc::downgrade(&surface) as Weak<dyn PeerSurface>);
        let request = |content: &str| {
            let out = OutboundPeer::new(PeerKind::Ask, content, None, None, None).unwrap();
            let body = to_request_body(&out, 1_700_000_000.0);
            (
                out.id.clone(),
                AdmittedRequest {
                    link_id: LinkId::new_from_rand(OsRng),
                    identity: *identity.as_identity(),
                    destination_hash: AddressHash::new_from_hex_string(&destination).unwrap(),
                    request_id: RequestId::from([1u8; 16]),
                    path_hash: PathHash::of(MESSAGE_PATH),
                    body_bytes: pack(&body),
                    body,
                },
            )
        };

        let (first_id, first) = request("first");
        match handler.handle(first).await {
            Reply::Value(value) | Reply::Settled { value, .. } => {
                assert!(is_received_reply(&value, &first_id), "{value}")
            }
            Reply::Code(code) => panic!("the first message is refused: {code:?}"),
            Reply::Silent => panic!("the first message is not acknowledged"),
        }
        let (second_id, second) = request("second");
        assert!(matches!(
            handler.handle(second).await,
            Reply::Code(RefusalCode::Throttled)
        ));
        assert_eq!(
            *surface.offered.lock(),
            [
                (
                    identity_hex.clone(),
                    destination.clone(),
                    first_id,
                    PeerVia::Direct
                ),
                (
                    identity_hex.clone(),
                    destination.clone(),
                    second_id,
                    PeerVia::Direct
                ),
            ]
        );
        assert_eq!(surface.delivered.lock().len(), 1);
        assert_eq!(surface.delivered.lock()[0].content, "first");
        assert!(surface.filed.lock().is_empty());

        let (trust, _tmp) = TrustList::default()
            .destination(&destination, &identity_hex)
            .open("peer-routing-admission");
        let inner = CountingSink::default();
        let routing = PeerRouting {
            trust: &trust,
            surface: Some(surface.clone() as Arc<dyn PeerSurface>),
            inner: &inner,
        };
        let out = outbound(PeerKind::Message, "stored");
        let stored = peer_lxmf_message(&out, &origin);
        routing.deliver(inbound(
            stored.fields.clone(),
            None,
            Some(stored.content.clone()),
            &identity_hex,
        ));
        assert_eq!(surface.offered(), 3);
        assert_eq!(
            surface.offered.lock()[2],
            (
                identity_hex.clone(),
                destination.clone(),
                out.id.clone(),
                PeerVia::StoreAndForward
            )
        );
        assert_eq!(
            surface.delivered.lock().len(),
            1,
            "a refused propagated message never reaches deliver_peer"
        );
        let filed = surface.filed.lock();
        assert_eq!(filed.len(), 1);
        assert_eq!(filed[0].message_id, out.id);
        assert_eq!(filed[0].content, "stored");
        assert_eq!(filed[0].via, PeerVia::StoreAndForward);
        drop(filed);
        assert!(inner.messages.lock().is_empty());

        let fresh = Arc::new(RecordingSurface::admitting(1));
        let routing = PeerRouting {
            trust: &trust,
            surface: Some(fresh.clone() as Arc<dyn PeerSurface>),
            inner: &inner,
        };
        for _ in 0..2 {
            routing.deliver(inbound(
                stored.fields.clone(),
                None,
                Some(stored.content.clone()),
                &identity_hex,
            ));
        }
        assert_eq!(fresh.offered(), 2);
        assert_eq!(fresh.delivered.lock().len(), 1);
        assert_eq!(fresh.filed.lock().len(), 1);
    }

    /// A link message without `ts` is acknowledged and delivered; its clock reads zero,
    /// as a non-finite one does.
    #[tokio::test]
    async fn a_link_message_without_ts_is_acked_and_delivered_with_a_zero_clock() {
        let identity = PrivateIdentity::new_from_rand(OsRng);
        let origin = OriginName([6u8; NAME_HASH_LEN]);
        let destination = destination_address(&origin.0, identity.address_hash()).to_hex_string();
        let surface = Arc::new(RecordingSurface::admitting(1));
        let handler = PeerMessageHandler::new(Arc::downgrade(&surface) as Weak<dyn PeerSurface>);
        let out = OutboundPeer::new(PeerKind::Ask, "no clock", None, None, None).unwrap();
        let Value::Map(mut entries) = to_request_body(&out, 1_700_000_000.0) else {
            unreachable!()
        };
        entries.retain(|(key, _)| key.as_str() != Some("ts"));
        let body = Value::Map(entries);
        let request = AdmittedRequest {
            link_id: LinkId::new_from_rand(OsRng),
            identity: *identity.as_identity(),
            destination_hash: AddressHash::new_from_hex_string(&destination).unwrap(),
            request_id: RequestId::from([1u8; 16]),
            path_hash: PathHash::of(MESSAGE_PATH),
            body_bytes: pack(&body),
            body,
        };

        match handler.handle(request).await {
            Reply::Value(value) | Reply::Settled { value, .. } => {
                assert!(is_received_reply(&value, &out.id), "{value}")
            }
            Reply::Code(code) => panic!("a message without ts is refused: {code:?}"),
            Reply::Silent => panic!("a message without ts is not acknowledged"),
        }
        let delivered = surface.delivered.lock();
        assert_eq!(delivered.len(), 1, "{delivered:#?}");
        assert_eq!(delivered[0].message_id, out.id);
        assert_eq!(delivered[0].content, "no clock");
        assert_eq!(delivered[0].timestamp, 0.0);
    }

    /// A farewell on a link is acknowledged by id and noted with its sender and the time
    /// it arrived, before admission: a surface that would refuse every sender still takes
    /// it, and nothing is delivered, filed or counted.
    #[tokio::test]
    async fn a_link_farewell_is_acked_and_noted_before_admission_and_never_filed() {
        let identity = PrivateIdentity::new_from_rand(OsRng);
        let origin = OriginName([6u8; NAME_HASH_LEN]);
        let destination = destination_address(&origin.0, identity.address_hash()).to_hex_string();
        let surface = Arc::new(RecordingSurface::admitting(0));
        let handler = PeerMessageHandler::new(Arc::downgrade(&surface) as Weak<dyn PeerSurface>);
        let out = farewell_message().unwrap();
        let body = to_request_body(&out, 1_700_000_000.0);
        let request = AdmittedRequest {
            link_id: LinkId::new_from_rand(OsRng),
            identity: *identity.as_identity(),
            destination_hash: AddressHash::new_from_hex_string(&destination).unwrap(),
            request_id: RequestId::from([1u8; 16]),
            path_hash: PathHash::of(MESSAGE_PATH),
            body_bytes: pack(&body),
            body,
        };
        let before = SystemTime::now();

        match handler.handle(request).await {
            Reply::Value(value) | Reply::Settled { value, .. } => {
                assert!(is_received_reply(&value, &out.id), "{value}")
            }
            Reply::Code(code) => panic!("a farewell is refused: {code:?}"),
            Reply::Silent => panic!("a farewell is not acknowledged"),
        }
        let farewells = surface.farewells.lock();
        assert_eq!(farewells.len(), 1, "{farewells:#?}");
        assert_eq!(
            farewells[0].source_identity,
            identity.address_hash().to_hex_string()
        );
        assert_eq!(farewells[0].source_destination, destination);
        assert_eq!(farewells[0].message_id, out.id);
        assert!(farewells[0].received_at >= before);
        assert!(farewells[0].received_at <= SystemTime::now());
        assert_eq!(
            surface.offered(),
            0,
            "a farewell is not admitted or counted"
        );
        assert!(surface.delivered.lock().is_empty());
        assert!(surface.filed.lock().is_empty());
    }

    /// A farewell from a sender already at 60 of its 60 messages this hour is presence
    /// on both routes, against a real limiter: noted, neither refused nor filed, and the
    /// window still reads 60. A plain message on each route is then refused, so the
    /// limiter is shown to be the one asked.
    #[tokio::test]
    async fn a_farewell_at_the_hourly_limit_is_presence_on_both_routes_and_never_counted() {
        let identity = PrivateIdentity::new_from_rand(OsRng);
        let identity_hex = identity.address_hash().to_hex_string();
        let origin = OriginName([6u8; NAME_HASH_LEN]);
        let destination = destination_address(&origin.0, identity.address_hash()).to_hex_string();
        let (trust, _tmp) = TrustList::default()
            .destination(&destination, &identity_hex)
            .open("peer-routing-farewell-at-limit");
        let limits = Arc::new(PeerLimits::new(PeerLimitConfig {
            messages_per_hour: 60,
            ..PeerLimitConfig::default()
        }));
        for n in 0..60 {
            assert!(
                limits.admit_message(&identity_hex, Instant::now()).is_ok(),
                "message {n}"
            );
        }
        let messages = || {
            limits
                .window_of(&identity_hex, Instant::now())
                .unwrap()
                .messages
        };
        assert_eq!(messages(), 60);
        let surface = Arc::new(RecordingSurface::default().with_limits(limits.clone()));
        let handler = PeerMessageHandler::new(Arc::downgrade(&surface) as Weak<dyn PeerSurface>);
        let over_link = |out: &OutboundPeer| {
            let body = to_request_body(out, 1_700_000_000.0);
            AdmittedRequest {
                link_id: LinkId::new_from_rand(OsRng),
                identity: *identity.as_identity(),
                destination_hash: AddressHash::new_from_hex_string(&destination).unwrap(),
                request_id: RequestId::from([1u8; 16]),
                path_hash: PathHash::of(MESSAGE_PATH),
                body_bytes: pack(&body),
                body,
            }
        };
        let inner = CountingSink::default();
        let routing = PeerRouting {
            trust: &trust,
            surface: Some(surface.clone() as Arc<dyn PeerSurface>),
            inner: &inner,
        };
        let stored = |out: &OutboundPeer| {
            let lxmf = peer_lxmf_message(out, &origin);
            routing.deliver(inbound(
                lxmf.fields,
                None,
                Some(lxmf.content),
                &identity_hex,
            ))
        };

        let link_farewell = farewell_message().unwrap();
        match handler.handle(over_link(&link_farewell)).await {
            Reply::Value(value) | Reply::Settled { value, .. } => {
                assert!(is_received_reply(&value, &link_farewell.id), "{value}")
            }
            Reply::Code(code) => panic!("a farewell at the limit is refused: {code:?}"),
            Reply::Silent => panic!("a farewell at the limit is not acknowledged"),
        }
        let stored_farewell = farewell_message().unwrap();
        assert!(matches!(stored(&stored_farewell), Delivery::Presence));

        let farewells = surface.farewells.lock().clone();
        assert_eq!(
            farewells
                .iter()
                .map(|farewell| (farewell.message_id.as_str(), farewell.via))
                .collect::<Vec<_>>(),
            [
                (link_farewell.id.as_str(), PeerVia::Direct),
                (stored_farewell.id.as_str(), PeerVia::StoreAndForward),
            ]
        );
        assert_eq!(surface.offered(), 0, "neither farewell reaches the limiter");
        assert!(surface.delivered.lock().is_empty());
        assert!(surface.filed.lock().is_empty());
        assert_eq!(messages(), 60);

        let plain = outbound(PeerKind::Message, "over the limit");
        assert!(matches!(
            handler.handle(over_link(&plain)).await,
            Reply::Code(RefusalCode::Throttled)
        ));
        stored(&plain);
        assert_eq!(surface.offered(), 2);
        assert!(surface.delivered.lock().is_empty());
        assert_eq!(surface.filed.lock().len(), 1);
        assert_eq!(messages(), 60);
    }

    /// `out` as a `/message` request from a fresh identity's instance under `origin`.
    fn link_request(out: &OutboundPeer, origin: &OriginName) -> AdmittedRequest {
        let identity = PrivateIdentity::new_from_rand(OsRng);
        let destination = destination_address(&origin.0, identity.address_hash());
        let body = to_request_body(out, 1_700_000_000.0);
        AdmittedRequest {
            link_id: LinkId::new_from_rand(OsRng),
            identity: *identity.as_identity(),
            destination_hash: destination,
            request_id: RequestId::from([1u8; 16]),
            path_hash: PathHash::of(MESSAGE_PATH),
            body_bytes: pack(&body),
            body,
        }
    }

    /// A link bulletin saying `presence: leaving` in fields that break a cap loses those
    /// fields on receipt, so it is an ordinary bulletin: admitted and counted, delivered
    /// without fields and acknowledged, and no departure is noted.
    #[tokio::test]
    async fn a_link_farewell_whose_fields_break_a_cap_lands_as_an_ordinary_bulletin() {
        let origin = OriginName([6u8; NAME_HASH_LEN]);
        for (case, fields) in farewell_fields_over_the_caps() {
            let surface = Arc::new(RecordingSurface::default());
            let handler =
                PeerMessageHandler::new(Arc::downgrade(&surface) as Weak<dyn PeerSurface>);
            let out = farewell_with_fields(fields);

            match handler.handle(link_request(&out, &origin)).await {
                Reply::Value(value) | Reply::Settled { value, .. } => {
                    assert!(is_received_reply(&value, &out.id), "{case}: {value}")
                }
                Reply::Code(code) => panic!("{case}: refused with {code:?}"),
                Reply::Silent => panic!("{case}: not acknowledged"),
            }
            assert!(surface.farewells.lock().is_empty(), "{case}");
            assert_eq!(surface.offered(), 1, "{case}: admitted and counted");
            let delivered = surface.delivered.lock();
            assert_eq!(delivered.len(), 1, "{case}");
            assert_eq!(delivered[0].kind, PeerKind::Bulletin, "{case}");
            assert_eq!(delivered[0].message_id, out.id, "{case}");
            assert_eq!(delivered[0].fields, None, "{case}: the fields are dropped");
            assert!(surface.filed.lock().is_empty(), "{case}");
        }
    }

    /// The link handler measures a body on the bytes it arrived as: fields one byte over
    /// the cap only because an int was sent as a uint32 are dropped, though their minimal
    /// encoding would fit.
    #[tokio::test]
    async fn a_link_body_is_measured_on_the_bytes_it_arrived_as() {
        let origin = OriginName([6u8; NAME_HASH_LEN]);
        let surface = Arc::new(RecordingSurface::admitting(1));
        let handler = PeerMessageHandler::new(Arc::downgrade(&surface) as Weak<dyn PeerSurface>);
        let out = outbound(PeerKind::Message, "measured as sent");
        let mut request = link_request(&out, &origin);
        let Value::Map(entries) = &request.body else {
            unreachable!()
        };
        let mut fields = vec![0x82, 0xa1, b'n', 0xce, 0, 0, 0, 5];
        fields.extend(pack(&Value::from("blob")));
        fields.extend(pack(&Value::from("b".repeat(PEER_FIELDS_MAX_BYTES - 15))));
        assert_eq!(fields.len(), PEER_FIELDS_MAX_BYTES + 1);
        let mut sent = vec![0x80 | u8::try_from(entries.len() + 1).unwrap()];
        for (key, value) in entries {
            sent.extend(pack(key));
            sent.extend(pack(value));
        }
        sent.extend(pack(&Value::from("fields")));
        sent.extend(fields);
        let decoded = rmpv::decode::read_value(&mut Cursor::new(&sent)).unwrap();
        let (re_encoded, _) = from_received_body(&ReceivedBody::from_value(&decoded)).unwrap();
        assert!(re_encoded.fields.is_some(), "a re-encoding fits the cap");
        request.body = decoded;
        request.body_bytes = sent;

        match handler.handle(request).await {
            Reply::Value(value) | Reply::Settled { value, .. } => {
                assert!(is_received_reply(&value, &out.id), "{value}")
            }
            Reply::Code(code) => panic!("refused with {code:?}"),
            Reply::Silent => panic!("not acknowledged"),
        }
        let delivered = surface.delivered.lock();
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0].fields, None, "the fields are dropped");
    }

    /// A link bulletin whose fields say `presence: leaving` only once cleaned is an
    /// ordinary bulletin: admitted and counted, delivered with its cleaned fields and
    /// acknowledged, and no departure is noted.
    #[tokio::test]
    async fn a_link_bulletin_cleaned_into_a_farewell_lands_as_an_ordinary_bulletin() {
        let origin = OriginName([6u8; NAME_HASH_LEN]);
        for (case, fields) in farewell_fields_cleaned_into_a_farewell() {
            let surface = Arc::new(RecordingSurface::default());
            let handler =
                PeerMessageHandler::new(Arc::downgrade(&surface) as Weak<dyn PeerSurface>);
            let kept = clean_fields(fields.clone()).unwrap();
            let out = farewell_with_fields(fields);

            match handler.handle(link_request(&out, &origin)).await {
                Reply::Value(value) | Reply::Settled { value, .. } => {
                    assert!(is_received_reply(&value, &out.id), "{case}: {value}")
                }
                Reply::Code(code) => panic!("{case}: refused with {code:?}"),
                Reply::Silent => panic!("{case}: not acknowledged"),
            }
            assert!(surface.farewells.lock().is_empty(), "{case}");
            assert_eq!(surface.offered(), 1, "{case}: admitted and counted");
            let delivered = surface.delivered.lock();
            assert_eq!(delivered.len(), 1, "{case}");
            assert_eq!(delivered[0].kind, PeerKind::Bulletin, "{case}");
            assert_eq!(delivered[0].message_id, out.id, "{case}");
            assert_eq!(delivered[0].fields, Some(kept), "{case}");
            assert!(surface.filed.lock().is_empty(), "{case}");
        }
    }

    /// A link farewell whose fields stay within both caps, right up to the edge, is still
    /// presence: acknowledged and noted, never admitted, delivered or filed.
    #[tokio::test]
    async fn a_link_farewell_within_the_field_caps_is_still_presence() {
        let origin = OriginName([6u8; NAME_HASH_LEN]);
        for (case, fields) in farewell_fields_at_the_caps() {
            let surface = Arc::new(RecordingSurface::default());
            let handler =
                PeerMessageHandler::new(Arc::downgrade(&surface) as Weak<dyn PeerSurface>);
            let out = farewell_with_fields(fields);

            match handler.handle(link_request(&out, &origin)).await {
                Reply::Value(value) | Reply::Settled { value, .. } => {
                    assert!(is_received_reply(&value, &out.id), "{case}: {value}")
                }
                Reply::Code(code) => panic!("{case}: refused with {code:?}"),
                Reply::Silent => panic!("{case}: not acknowledged"),
            }
            let farewells = surface.farewells.lock();
            assert_eq!(farewells.len(), 1, "{case}: {farewells:?}");
            assert_eq!(farewells[0].message_id, out.id, "{case}");
            assert_eq!(surface.offered(), 0, "{case}: not admitted or counted");
            assert!(surface.delivered.lock().is_empty(), "{case}");
            assert!(surface.filed.lock().is_empty(), "{case}");
        }
    }

    /// A link reply that names no `in_reply_to` is refused with `InvalidData` before the
    /// surface sees it.
    #[tokio::test]
    async fn a_link_reply_without_in_reply_to_is_refused_as_invalid_data() {
        let identity = PrivateIdentity::new_from_rand(OsRng);
        let origin = OriginName([6u8; NAME_HASH_LEN]);
        let destination = destination_address(&origin.0, identity.address_hash()).to_hex_string();
        let surface = Arc::new(RecordingSurface::admitting(1));
        let handler = PeerMessageHandler::new(Arc::downgrade(&surface) as Weak<dyn PeerSurface>);
        let out = OutboundPeer::new(PeerKind::Reply, "an answer", None, Some("q-1"), None).unwrap();
        let Value::Map(mut entries) = to_request_body(&out, 1_700_000_000.0) else {
            unreachable!()
        };
        entries.retain(|(key, _)| key.as_str() != Some("in_reply_to"));
        let body = Value::Map(entries);
        let request = AdmittedRequest {
            link_id: LinkId::new_from_rand(OsRng),
            identity: *identity.as_identity(),
            destination_hash: AddressHash::new_from_hex_string(&destination).unwrap(),
            request_id: RequestId::from([1u8; 16]),
            path_hash: PathHash::of(MESSAGE_PATH),
            body_bytes: pack(&body),
            body,
        };

        assert!(matches!(
            handler.handle(request).await,
            Reply::Code(RefusalCode::InvalidData)
        ));
        assert_eq!(surface.offered(), 0);
        assert!(surface.delivered.lock().is_empty());
        assert!(surface.filed.lock().is_empty());
    }

    /// A propagated reply that names no `in_reply_to` is dropped as malformed, like any
    /// other mis-shaped peer message, and never reaches the surface or the inner sink.
    #[test]
    fn a_propagated_reply_without_in_reply_to_is_dropped_as_malformed() {
        crate::testing::install_log_collector();
        let identity = hash_of("id-peer-bare-reply");
        let origin = OriginName([6u8; NAME_HASH_LEN]);
        let destination = destination_address(
            &origin.0,
            &AddressHash::new_from_hex_string(&identity).unwrap(),
        )
        .to_hex_string();
        let (trust, _tmp) = TrustList::default()
            .destination(&destination, &identity)
            .open("peer-routing-bare-reply");
        let surface = Arc::new(RecordingSurface::default());
        let inner = CountingSink::default();
        let routing = PeerRouting {
            trust: &trust,
            surface: Some(surface.clone() as Arc<dyn PeerSurface>),
            inner: &inner,
        };
        let bare = OutboundPeer::new(PeerKind::Reply, "an answer", None, None, None).unwrap();
        let stored = peer_lxmf_message(&bare, &origin);
        routing.deliver(inbound(
            stored.fields.clone(),
            None,
            Some(stored.content.clone()),
            &identity,
        ));

        assert_eq!(surface.offered(), 0);
        assert!(surface.delivered.lock().is_empty());
        assert!(surface.filed.lock().is_empty());
        assert!(inner.messages.lock().is_empty());
        let logs = crate::testing::debug_snapshot();
        assert!(
            logs.iter().any(|line| line
                == &format!(
                    "Propagated peer message from {} dropped: {REPLY_WITHOUT_IN_REPLY_TO}",
                    &identity[..8]
                )),
            "{logs:#?}"
        );

        let answered =
            OutboundPeer::new(PeerKind::Reply, "an answer", None, Some("q-1"), None).unwrap();
        let stored = peer_lxmf_message(&answered, &origin);
        routing.deliver(inbound(
            stored.fields.clone(),
            None,
            Some(stored.content),
            &identity,
        ));
        assert_eq!(surface.delivered.lock().len(), 1);
        assert_eq!(
            surface.delivered.lock()[0].in_reply_to.as_deref(),
            Some("q-1")
        );
    }

    /// Every `ts` the receiver cannot read as a finite number (wrong type, nil, +/-inf,
    /// NaN in either float width) is treated as absent on the handler path: the message
    /// is acknowledged and delivered with a zero clock, never refused. A finite `ts` of
    /// any numeric width is conveyed as sent, and the sender still emits one.
    #[tokio::test]
    async fn a_link_message_with_an_unreadable_ts_is_acked_and_delivered_with_a_zero_clock() {
        let identity = PrivateIdentity::new_from_rand(OsRng);
        let origin = OriginName([6u8; NAME_HASH_LEN]);
        let destination = destination_address(&origin.0, identity.address_hash()).to_hex_string();
        let out = OutboundPeer::new(PeerKind::Message, "any clock", None, None, None).unwrap();
        let Value::Map(sent) = to_request_body(&out, 1_700_000_000.25) else {
            unreachable!()
        };
        assert!(
            matches!(
                sent.iter().find(|(key, _)| key.as_str() == Some("ts")),
                Some((_, Value::F64(ts))) if *ts == 1_700_000_000.25
            ),
            "the sender still emits ts as an f64: {sent:?}"
        );

        let unreadable = [
            ("bool ts", Value::Boolean(true)),
            ("array ts", Value::Array(vec![Value::from(1)])),
            (
                "map ts",
                Value::Map(vec![(Value::from("s"), Value::from(1))]),
            ),
            ("binary ts", Value::Binary(vec![1, 2])),
            ("+inf ts", Value::F64(f64::INFINITY)),
            ("-inf ts", Value::F64(f64::NEG_INFINITY)),
            ("f32 nan ts", Value::F32(f32::NAN)),
            ("text ts", Value::from("1700000000")),
            ("nil ts", Value::Nil),
        ];
        let conveyed = [
            ("uint ts", Value::from(1_700_000_000u64), 1_700_000_000.0),
            ("negative int ts", Value::from(-5i64), -5.0),
            ("f32 ts", Value::F32(1.5), 1.5),
            ("f64 ts", Value::F64(2.25), 2.25),
        ];
        let cases = unreadable
            .into_iter()
            .map(|(what, ts)| (what, ts, 0.0))
            .chain(conveyed);
        for (what, ts, expected_clock) in cases {
            let surface = Arc::new(RecordingSurface::admitting(1));
            let handler =
                PeerMessageHandler::new(Arc::downgrade(&surface) as Weak<dyn PeerSurface>);
            let mut entries = sent.clone();
            entries.retain(|(key, _)| key.as_str() != Some("ts"));
            entries.push((Value::from("ts"), ts));
            let body = Value::Map(entries);
            let request = AdmittedRequest {
                link_id: LinkId::new_from_rand(OsRng),
                identity: *identity.as_identity(),
                destination_hash: AddressHash::new_from_hex_string(&destination).unwrap(),
                request_id: RequestId::from([1u8; 16]),
                path_hash: PathHash::of(MESSAGE_PATH),
                body_bytes: pack(&body),
                body,
            };
            match handler.handle(request).await {
                Reply::Value(value) | Reply::Settled { value, .. } => {
                    assert!(is_received_reply(&value, &out.id), "{what}: {value}")
                }
                Reply::Code(code) => panic!("{what}: refused {code:?}"),
                Reply::Silent => panic!("{what}: not acknowledged"),
            }
            let delivered = surface.delivered.lock();
            assert_eq!(delivered.len(), 1, "{what}: {delivered:#?}");
            assert_eq!(delivered[0].message_id, out.id, "{what}");
            assert_eq!(delivered[0].timestamp, expected_clock, "{what}");
        }
    }

    /// `in_reply_to` is optional on a `message` and an `ask` (an interim notice) and
    /// judged only when present: a valid id is kept, anything else present (a number,
    /// a non-id string) is `InvalidData` on every kind, and `nil` reads as absent as
    /// every optional body key does. A `reply` needs one, so `nil` there is refused as
    /// missing; a `bulletin` carrying a valid one is not refused and reads it as absent.
    #[test]
    fn in_reply_to_is_optional_on_a_message_or_ask_required_on_a_reply_and_judged_when_present() {
        fn body(kind: &str, in_reply_to: Option<Value>) -> Value {
            let Value::Map(mut entries) = to_request_body(&outbound(PeerKind::Message, "hi"), 1.0)
            else {
                unreachable!()
            };
            entries
                .retain(|(k, _)| k.as_str() != Some("kind") && k.as_str() != Some("in_reply_to"));
            entries.push((Value::from("kind"), Value::from(kind)));
            if let Some(value) = in_reply_to {
                entries.push((Value::from("in_reply_to"), value));
            }
            Value::Map(entries)
        }

        for kind in ["message", "ask"] {
            assert_eq!(
                from_request_body(&body(kind, None)).map(|b| b.in_reply_to),
                Ok(None),
                "{kind} without in_reply_to"
            );
            assert_eq!(
                from_request_body(&body(kind, Some(Value::from("q-1")))).map(|b| b.in_reply_to),
                Ok(Some("q-1".to_string())),
                "{kind} naming an earlier message is an interim notice"
            );
        }
        for kind in ["message", "ask", "reply", "bulletin"] {
            for (what, bad) in [
                ("number", Value::from(7)),
                ("blank", Value::from("")),
                ("non-id text", Value::from("q 1")),
            ] {
                assert_eq!(
                    from_request_body(&body(kind, Some(bad))),
                    Err("in_reply_to is not a message id"),
                    "{kind} with a {what} in_reply_to is present and invalid"
                );
            }
        }
        for kind in ["message", "ask", "bulletin"] {
            assert_eq!(
                from_request_body(&body(kind, Some(Value::Nil))).map(|b| b.in_reply_to),
                Ok(None),
                "a nil in_reply_to on a {kind} reads as absent"
            );
        }
        assert_eq!(
            from_request_body(&body("reply", None)),
            Err(REPLY_WITHOUT_IN_REPLY_TO)
        );
        assert_eq!(
            from_request_body(&body("reply", Some(Value::Nil))),
            Err(REPLY_WITHOUT_IN_REPLY_TO),
            "a nil in_reply_to on a reply is a missing one"
        );
        assert_eq!(
            from_request_body(&body("reply", Some(Value::from("q-1")))).map(|b| b.in_reply_to),
            Ok(Some("q-1".to_string()))
        );
        let bulletin = from_request_body(&body("bulletin", Some(Value::from("q-1"))))
            .expect("a bulletin carrying an in_reply_to is not refused");
        assert_eq!(bulletin.kind, PeerKind::Bulletin);
        assert_eq!(
            bulletin.in_reply_to, None,
            "a bulletin's in_reply_to reads as absent"
        );
        assert_eq!(
            from_request_body(&body("bulletin", None)).map(|b| b.in_reply_to),
            Ok(None)
        );
    }

    /// On the store-and-forward route a `message` or an `ask` without `in_reply_to`
    /// decodes, a `reply` naming its question decodes with it, and the sender's clock
    /// stays the LXMF timestamp whatever the custom data says.
    #[test]
    fn a_propagated_message_without_in_reply_to_decodes_and_the_clock_is_the_lxmf_timestamp() {
        let origin = OriginName([6u8; NAME_HASH_LEN]);
        for kind in [PeerKind::Message, PeerKind::Ask, PeerKind::Bulletin] {
            let stored = peer_lxmf_message(&outbound(kind, "stored words"), &origin);
            match decode_peer_lxmf(&inbound(
                stored.fields.clone(),
                None,
                Some(stored.content.clone()),
                &hash_of("s"),
            )) {
                PeerLxmf::Peer(peer) => {
                    assert_eq!(peer.kind, kind);
                    assert_eq!(peer.in_reply_to, None);
                    assert_eq!(peer.content, "stored words");
                }
                other => panic!("{kind:?} without in_reply_to: {other:?}"),
            }
        }
        let answered =
            OutboundPeer::new(PeerKind::Reply, "an answer", None, Some("q-1"), None).unwrap();
        let stored = peer_lxmf_message(&answered, &origin);
        let Some(Value::Map(mut data)) = stored.fields.clone() else {
            panic!("custom data is a map")
        };
        // A `ts` smuggled into the custom data is neither read nor refused.
        if let Some((_, Value::Map(custom))) = data
            .iter_mut()
            .find(|(key, _)| key.as_u64() == Some(u64::from(FIELD_CUSTOM_DATA)))
        {
            custom.push((Value::from("ts"), Value::from("tomorrow")));
        } else {
            panic!("custom data is under FIELD_CUSTOM_DATA: {data:?}");
        }
        let identity = hash_of("id-peer-lxmf-clock");
        let destination = destination_address(
            &origin.0,
            &AddressHash::new_from_hex_string(&identity).unwrap(),
        )
        .to_hex_string();
        let mut message = inbound(
            Some(Value::Map(data)),
            None,
            Some(stored.content),
            &identity,
        );
        message.timestamp = 1_234_567_890.5;
        match decode_peer_lxmf(&message) {
            PeerLxmf::Peer(peer) => {
                assert_eq!(peer.kind, PeerKind::Reply);
                assert_eq!(peer.in_reply_to.as_deref(), Some("q-1"));
            }
            other => panic!("a stored reply naming its question: {other:?}"),
        }
        let (trust, _tmp) = TrustList::default()
            .destination(&destination, &identity)
            .open("peer-routing-lxmf-clock");
        let surface = Arc::new(RecordingSurface::default());
        let inner = CountingSink::default();
        PeerRouting {
            trust: &trust,
            surface: Some(surface.clone() as Arc<dyn PeerSurface>),
            inner: &inner,
        }
        .deliver(message);
        let delivered = surface.delivered.lock();
        assert_eq!(delivered.len(), 1, "{delivered:#?}");
        assert_eq!(delivered[0].in_reply_to.as_deref(), Some("q-1"));
        assert_eq!(delivered[0].timestamp, 1_234_567_890.5);
    }

    /// A propagated message from a sender over its limit is filed, but its inline
    /// files never touch the staging inbox: the throttle is consulted before any peer
    /// bytes land on disk, and the dropped part is counted. The same message from an
    /// admitted sender is staged, so the fixture is shown to route staging at all.
    #[test]
    fn a_throttled_propagated_message_is_filed_without_staging_its_inline_files() {
        let tmp = TempDir::new("message-throttled-staging");
        let identity = PrivateIdentity::new_from_rand(OsRng);
        let identity_hex = identity.address_hash().to_hex_string();
        let origin = OriginName([6u8; NAME_HASH_LEN]);
        let destination = destination_address(&origin.0, identity.address_hash()).to_hex_string();
        let (trust, _trust_tmp) = TrustList::default()
            .destination(&destination, &identity_hex)
            .open("peer-routing-throttled-staging");
        let inner = CountingSink::default();
        let out = OutboundPeer::with_parts(
            PeerKind::Message,
            "stored",
            None,
            None,
            None,
            vec![inline_file("docs/notes.md", b"# notes\n".to_vec())],
            &PartLimits::default(),
        )
        .unwrap();
        let stored = peer_lxmf_message(&out, &origin);
        let deliver = |surface: &Arc<RecordingSurface>| {
            PeerRouting {
                trust: &trust,
                surface: Some(surface.clone() as Arc<dyn PeerSurface>),
                inner: &inner,
            }
            .deliver(inbound(
                stored.fields.clone(),
                None,
                Some(stored.content.clone()),
                &identity_hex,
            ));
        };

        let root = tmp.path.join("inbox");
        let throttled = Arc::new(RecordingSurface::admitting(0).with_staging(root.clone()));
        deliver(&throttled);
        assert!(throttled.delivered.lock().is_empty());
        let filed = throttled.filed.lock();
        assert_eq!(filed.len(), 1);
        assert_eq!(filed[0].message_id, out.id);
        assert!(filed[0].parts.is_empty());
        assert_eq!(filed[0].dropped_parts, 1);
        drop(filed);
        assert!(!root.exists(), "{}", root.display());

        let admitted = Arc::new(RecordingSurface::admitting(1).with_staging(root.clone()));
        deliver(&admitted);
        let delivered = admitted.delivered.lock();
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0].dropped_parts, 0);
        assert!(matches!(
            delivered[0].parts.as_slice(),
            [Part::File {
                staged: Some(staged),
                ..
            }] if staged.starts_with(dunce::canonicalize(&root).unwrap())
        ));
    }

    /// A throttled propagated message loses only its inline files: both are counted as
    /// dropped and nothing is staged, while its title, content, fields, thread and the
    /// parts that are not inline are filed as sent. Nothing is delivered, so no envoy
    /// run is started.
    #[test]
    fn a_throttled_propagated_message_drops_every_inline_file_and_files_the_rest_as_sent() {
        let tmp = TempDir::new("message-throttled-mixed-parts");
        let identity = PrivateIdentity::new_from_rand(OsRng);
        let identity_hex = identity.address_hash().to_hex_string();
        let origin = OriginName([6u8; NAME_HASH_LEN]);
        let destination = destination_address(&origin.0, identity.address_hash()).to_hex_string();
        let (trust, _trust_tmp) = TrustList::default()
            .destination(&destination, &identity_hex)
            .open("peer-routing-throttled-mixed-parts");
        let inner = CountingSink::default();
        let mut out = OutboundPeer::with_parts(
            PeerKind::Message,
            "stored words",
            Some("Weekly notes"),
            None,
            Some(serde_json::json!({ "topic": "release" })),
            vec![
                inline_file("docs/notes.md", b"# notes\n".to_vec()),
                text_part("see the notes and the report"),
                inline_file("docs/plan.md", b"# plan\n".to_vec()),
                RawPart::File {
                    name: "report.pdf".into(),
                    size: 2048,
                    sha256: [9; 32],
                    bytes: None,
                    reference: Some("shared/report.pdf".into()),
                },
            ],
            &PartLimits::default(),
        )
        .unwrap();
        out.thread = Some("t-7".into());
        let stored = peer_lxmf_message(&out, &origin);
        let root = tmp.path.join("inbox");
        let throttled = Arc::new(RecordingSurface::admitting(0).with_staging(root.clone()));

        PeerRouting {
            trust: &trust,
            surface: Some(throttled.clone() as Arc<dyn PeerSurface>),
            inner: &inner,
        }
        .deliver(inbound(
            stored.fields.clone(),
            stored.title.clone(),
            Some(stored.content.clone()),
            &identity_hex,
        ));

        assert!(throttled.delivered.lock().is_empty());
        assert!(inner.messages.lock().is_empty());
        let filed = throttled.filed.lock();
        assert_eq!(filed.len(), 1, "{filed:#?}");
        assert_eq!(filed[0].message_id, out.id);
        assert_eq!(filed[0].title.as_deref(), Some("Weekly notes"));
        assert_eq!(filed[0].content, "stored words");
        assert_eq!(
            filed[0].fields,
            Some(serde_json::json!({ "topic": "release" }))
        );
        assert_eq!(filed[0].thread.as_deref(), Some("t-7"));
        assert_eq!(filed[0].dropped_parts, 2);
        assert_eq!(
            filed[0].parts,
            [
                Part::Text {
                    text: "see the notes and the report".into(),
                },
                Part::File {
                    name: "report.pdf".into(),
                    size: 2048,
                    sha256: hex_lower(&[9; 32]),
                    staged: None,
                    reference: Some("shared/report.pdf".into()),
                },
            ]
        );
        drop(filed);
        assert!(!root.exists(), "{}", root.display());
    }

    fn pack(value: &Value) -> Vec<u8> {
        let mut packed = Vec::new();
        rmpv::encode::write_value(&mut packed, value).unwrap();
        packed
    }

    /// Both routes judge kind, then id, then in_reply_to, then the reply gate, and stop
    /// at the first failure; each words the refusal its own way. The link folds every id
    /// failure into one text, LXMF tells an absent, blank or non-text id from one that
    /// breaks the alphabet or the length.
    #[test]
    fn each_route_judges_kind_then_id_then_in_reply_to_then_the_reply_gate_in_its_own_words() {
        let link_id = "id is missing, blank, too long or outside the id alphabet";
        let lxmf_missing = "id is missing or blank";
        let lxmf_invalid = "id is too long or has characters outside the id alphabet";
        let kind_text = "kind is missing or unknown";
        let in_reply_to_text = "in_reply_to is not a message id";
        type Edit = fn(&mut Vec<(Value, Value)>);
        let cases: [(&str, Edit, &str, &str); 15] = [
            (
                "bad kind and bad id",
                |e| {
                    set_entry(e, "kind", Value::from("shout"));
                    set_entry(e, "id", Value::from("two words"));
                },
                kind_text,
                kind_text,
            ),
            (
                "integer kind and integer id",
                |e| {
                    set_entry(e, "kind", Value::from(3));
                    set_entry(e, "id", Value::from(7));
                },
                kind_text,
                kind_text,
            ),
            (
                "no id",
                |e| e.retain(|(k, _)| k.as_str() != Some("id")),
                link_id,
                lxmf_missing,
            ),
            (
                "blank id",
                |e| set_entry(e, "id", Value::from("")),
                link_id,
                lxmf_missing,
            ),
            (
                "integer id",
                |e| set_entry(e, "id", Value::from(7)),
                link_id,
                lxmf_missing,
            ),
            (
                "long id",
                |e| set_entry(e, "id", Value::from("i".repeat(PEER_ID_MAX_CHARS + 1))),
                link_id,
                lxmf_invalid,
            ),
            (
                "id outside the alphabet",
                |e| set_entry(e, "id", Value::from("two words")),
                link_id,
                lxmf_invalid,
            ),
            (
                "blank id and bad in_reply_to",
                |e| {
                    set_entry(e, "id", Value::from(""));
                    set_entry(e, "in_reply_to", Value::from(7));
                },
                link_id,
                lxmf_missing,
            ),
            (
                "bad id and bad in_reply_to",
                |e| {
                    set_entry(e, "id", Value::from("two words"));
                    set_entry(e, "in_reply_to", Value::from("q 1"));
                },
                link_id,
                lxmf_invalid,
            ),
            (
                "reply with a blank id and no in_reply_to",
                |e| {
                    set_entry(e, "kind", Value::from("reply"));
                    set_entry(e, "id", Value::from(""));
                },
                link_id,
                lxmf_missing,
            ),
            (
                "reply with a bad id and no in_reply_to",
                |e| {
                    set_entry(e, "kind", Value::from("reply"));
                    set_entry(e, "id", Value::from("two words"));
                },
                link_id,
                lxmf_invalid,
            ),
            (
                "message with a bad in_reply_to",
                |e| set_entry(e, "in_reply_to", Value::from("q 1")),
                in_reply_to_text,
                in_reply_to_text,
            ),
            (
                "reply with a bad in_reply_to",
                |e| {
                    set_entry(e, "kind", Value::from("reply"));
                    set_entry(e, "in_reply_to", Value::from("q 1"));
                },
                in_reply_to_text,
                in_reply_to_text,
            ),
            (
                "reply with an integer in_reply_to",
                |e| {
                    set_entry(e, "kind", Value::from("reply"));
                    set_entry(e, "in_reply_to", Value::from(7));
                },
                in_reply_to_text,
                in_reply_to_text,
            ),
            (
                "reply without in_reply_to",
                |e| set_entry(e, "kind", Value::from("reply")),
                REPLY_WITHOUT_IN_REPLY_TO,
                REPLY_WITHOUT_IN_REPLY_TO,
            ),
        ];
        for (what, edit, link_why, lxmf_why) in cases {
            assert_eq!(
                from_request_body(&body_entries(PeerKind::Message, edit)),
                Err(link_why),
                "link: {what}"
            );
            assert_eq!(
                decode_peer_lxmf(&lxmf_data(PeerKind::Message, edit)),
                PeerLxmf::Malformed(lxmf_why),
                "lxmf: {what}"
            );
        }
    }

    /// A bulletin's in_reply_to is judged like any other and only then dropped, so a
    /// good one decodes as absent and a bad one refuses the bulletin, on both routes.
    #[test]
    fn a_bulletin_drops_a_good_in_reply_to_and_refuses_a_bad_one_on_both_routes() {
        let good = |e: &mut Vec<(Value, Value)>| set_entry(e, "in_reply_to", Value::from("q-1"));
        let bad = |e: &mut Vec<(Value, Value)>| set_entry(e, "in_reply_to", Value::from("q 1"));

        let link = from_request_body(&body_entries(PeerKind::Bulletin, good)).unwrap();
        assert_eq!((link.kind, link.in_reply_to), (PeerKind::Bulletin, None));
        match decode_peer_lxmf(&lxmf_data(PeerKind::Bulletin, good)) {
            PeerLxmf::Peer(peer) => {
                assert_eq!((peer.kind, peer.in_reply_to), (PeerKind::Bulletin, None))
            }
            other => panic!("a bulletin with a good in_reply_to: {other:?}"),
        }

        assert_eq!(
            from_request_body(&body_entries(PeerKind::Bulletin, bad)),
            Err("in_reply_to is not a message id")
        );
        assert_eq!(
            decode_peer_lxmf(&lxmf_data(PeerKind::Bulletin, bad)),
            PeerLxmf::Malformed("in_reply_to is not a message id")
        );
    }

    /// The link refuses a `fields` that is not a map; LXMF reads any value as JSON.
    #[test]
    fn link_fields_must_be_a_map_while_lxmf_fields_take_any_value() {
        for (what, fields, json) in [
            ("integer", Value::from(3), serde_json::json!(3)),
            ("text", Value::from("x"), serde_json::json!("x")),
            (
                "array",
                Value::Array(vec![Value::from(1), Value::from("a")]),
                serde_json::json!([1, "a"]),
            ),
        ] {
            assert_eq!(
                from_request_body(&body_entries(PeerKind::Message, |e| {
                    set_entry(e, "fields", fields.clone())
                })),
                Err("fields is not a map"),
                "link: {what}"
            );
            match decode_peer_lxmf(&lxmf_data(PeerKind::Message, |e| {
                set_entry(e, "fields", fields.clone())
            })) {
                PeerLxmf::Peer(peer) => assert_eq!(peer.fields, Some(json), "lxmf: {what}"),
                other => panic!("lxmf: {what}: {other:?}"),
            }
        }
    }

    /// The link handler hands the surface every field it decoded, the sender's
    /// identity and instance, this node's destination and the sender's clock.
    #[tokio::test]
    async fn the_link_handler_hands_over_every_field_it_decoded() {
        let identity = PrivateIdentity::new_from_rand(OsRng);
        let origin = OriginName([6u8; NAME_HASH_LEN]);
        let destination = destination_address(&origin.0, identity.address_hash()).to_hex_string();
        let surface = Arc::new(RecordingSurface::admitting(1));
        let handler = PeerMessageHandler::new(Arc::downgrade(&surface) as Weak<dyn PeerSurface>);
        let out = every_optional_key_reply();
        let body = to_request_body(&out, 1_700_000_000.25);
        let request = AdmittedRequest {
            link_id: LinkId::new_from_rand(OsRng),
            identity: *identity.as_identity(),
            destination_hash: AddressHash::new_from_hex_string(&destination).unwrap(),
            request_id: RequestId::from([1u8; 16]),
            path_hash: PathHash::of(MESSAGE_PATH),
            body_bytes: pack(&body),
            body,
        };

        match handler.handle(request).await {
            Reply::Value(value) | Reply::Settled { value, .. } => {
                assert!(is_received_reply(&value, &out.id), "{value}")
            }
            Reply::Code(code) => panic!("refused: {code:?}"),
            Reply::Silent => panic!("not acknowledged"),
        }
        assert_eq!(
            *surface.delivered.lock(),
            [PeerMessage {
                source_identity: identity.address_hash().to_hex_string(),
                source_destination: destination,
                destination: hash_of("local"),
                title: Some("Re: question".into()),
                content: "the answer".into(),
                fields: Some(serde_json::json!({ "n": 1 })),
                timestamp: 1_700_000_000.25,
                message_id: out.id.clone(),
                in_reply_to: Some("q-1".into()),
                kind: PeerKind::Reply,
                via: PeerVia::Direct,
                thread: Some("t-1".into()),
                disposition: Some(Disposition::Refused),
                retry_after: Some(60),
                parts: vec![Part::Text {
                    text: "aside".into()
                }],
                dropped_parts: 0,
            }]
        );
    }

    /// The fetch path hands the surface every field it decoded, the instance recomputed
    /// from the origin, this node's destination and the LXMF timestamp as the clock.
    #[test]
    fn peer_routing_hands_over_every_field_it_decoded() {
        let identity = hash_of("id-peer-every-field");
        let origin = OriginName([6u8; NAME_HASH_LEN]);
        let destination = destination_address(
            &origin.0,
            &AddressHash::new_from_hex_string(&identity).unwrap(),
        )
        .to_hex_string();
        let (trust, _tmp) = TrustList::default()
            .destination(&destination, &identity)
            .open("peer-routing-every-field");
        let surface = Arc::new(RecordingSurface::default());
        let inner = CountingSink::default();
        let out = every_optional_key_reply();
        let stored = peer_lxmf_message(&out, &origin);
        let mut message = inbound(stored.fields, stored.title, Some(stored.content), &identity);
        message.timestamp = 1_234_567_890.5;

        PeerRouting {
            trust: &trust,
            surface: Some(surface.clone() as Arc<dyn PeerSurface>),
            inner: &inner,
        }
        .deliver(message);

        assert_eq!(
            *surface.delivered.lock(),
            [PeerMessage {
                source_identity: identity,
                source_destination: destination,
                destination: hash_of("local"),
                title: Some("Re: question".into()),
                content: "the answer".into(),
                fields: Some(serde_json::json!({ "n": 1 })),
                timestamp: 1_234_567_890.5,
                message_id: out.id.clone(),
                in_reply_to: Some("q-1".into()),
                kind: PeerKind::Reply,
                via: PeerVia::StoreAndForward,
                thread: Some("t-1".into()),
                disposition: Some(Disposition::Refused),
                retry_after: Some(60),
                parts: vec![Part::Text {
                    text: "aside".into()
                }],
                dropped_parts: 0,
            }]
        );
        assert!(inner.messages.lock().is_empty());
    }

    fn text_part(text: &str) -> RawPart {
        RawPart::Text {
            text: text.to_string(),
        }
    }

    fn inline_file(name: &str, bytes: Vec<u8>) -> RawPart {
        RawPart::File {
            name: name.to_string(),
            size: bytes.len() as u64,
            sha256: Sha256::digest(&bytes).into(),
            bytes: Some(bytes),
            reference: None,
        }
    }

    fn with_parts(parts: Vec<RawPart>) -> RawPeerMessage {
        RawPeerMessage {
            parts,
            ..raw("hello")
        }
    }

    fn staging(tmp: &TempDir) -> InboxStaging {
        InboxStaging::new(tmp.path.join("inbox"))
    }

    fn body_entries(kind: PeerKind, edit: impl FnOnce(&mut Vec<(Value, Value)>)) -> Value {
        let Value::Map(mut entries) = to_request_body(&outbound(kind, "hi"), 1.0) else {
            unreachable!()
        };
        edit(&mut entries);
        Value::Map(entries)
    }

    fn set_entry(entries: &mut Vec<(Value, Value)>, key: &str, value: Value) {
        entries.retain(|(k, _)| k.as_str() != Some(key));
        entries.push((Value::from(key), value));
    }

    /// `body_entries` for the LXMF route: the fetched message with its custom data edited.
    fn lxmf_data(kind: PeerKind, edit: impl FnOnce(&mut Vec<(Value, Value)>)) -> InboundMessage {
        let stored = peer_lxmf_message(&outbound(kind, "hi"), &OriginName([7u8; NAME_HASH_LEN]));
        let Some(Value::Map(mut fields)) = stored.fields else {
            unreachable!()
        };
        let Some((_, Value::Map(data))) = fields
            .iter_mut()
            .find(|(key, _)| key.as_u64() == Some(u64::from(FIELD_CUSTOM_DATA)))
        else {
            unreachable!()
        };
        edit(data);
        inbound(
            Some(round_trip(&Value::Map(fields))),
            stored.title,
            Some(stored.content),
            &hash_of("s"),
        )
    }

    /// Only a reply another session of this identity owns is left on the node. Every
    /// other body is taken: a message (an interim note naming the question included), a
    /// bulletin, an ask, a knock, an access request, a body that is not laid out as a peer
    /// message, a reply this session owns, one from an identity the question was not
    /// asked of and one nobody owns.
    #[test]
    fn only_a_reply_another_session_owns_is_left_on_the_node() {
        use crate::mesh::access::{access_message, validate_access};
        use crate::mesh::pending::{
            CorrelationKind, PENDING_RECORD_VERSION, PendingRecord, PendingState, PendingStore,
        };
        use crate::mesh::rfc3339_utc;

        let tmp = TempDir::new("message-hold-replies");
        let signer = hash_of("s");
        let now = SystemTime::now();
        let asked = |instance_id: &str, id: &str| {
            PendingStore::new(&tmp.path, instance_id)
                .upsert(
                    PendingRecord {
                        version: PENDING_RECORD_VERSION,
                        id: id.to_string(),
                        peer_destination: hash_of("peer"),
                        peer_identity: signer.clone(),
                        thread: format!("t-{id}"),
                        question: "what time is it".to_string(),
                        sent_at: rfc3339_utc(now),
                        timeout_at: rfc3339_utc(now + Duration::from_secs(600)),
                        state: PendingState::Open,
                        reply: None,
                        kind: CorrelationKind::Ask,
                    },
                    now,
                )
                .unwrap();
        };
        asked("inst-a", "q-a");
        asked("inst-c", "q-c");
        let policy = RepliesForOtherSessions {
            cache_dir: tmp.path.clone(),
            instance_id: "inst-c".to_string(),
        };
        let origin = OriginName([7u8; NAME_HASH_LEN]);
        let fetched = |stored: OutboundMessage, source: &str| {
            inbound(
                stored.fields.as_ref().map(round_trip),
                stored.title,
                Some(stored.content),
                source,
            )
        };
        let peer = |kind: PeerKind, in_reply_to: Option<&str>| {
            let out = OutboundPeer::new(kind, "hi", None, in_reply_to, None).unwrap();
            fetched(peer_lxmf_message(&out, &origin), &signer)
        };

        let left = policy.leave_on_node(&peer(PeerKind::Reply, Some("q-a")));
        assert!(
            left.as_deref()
                .is_some_and(|reader| reader.contains("inst-a")),
            "{left:?}"
        );

        let request = validate_access("acc-1", vec!["docs/a.md".to_string()], "why").unwrap();
        let taken = [
            ("a message", peer(PeerKind::Message, None)),
            (
                "a note on the question",
                peer(PeerKind::Message, Some("q-a")),
            ),
            ("a bulletin", peer(PeerKind::Bulletin, None)),
            ("an ask", peer(PeerKind::Ask, None)),
            (
                "a knock",
                fetched(
                    knock_message(&KnockIntro::new("hi").unwrap(), &origin),
                    &signer,
                ),
            ),
            (
                "an access request",
                fetched(access_message(&request, &origin), &signer),
            ),
            (
                "a malformed body",
                lxmf_data(PeerKind::Message, |data| {
                    set_entry(data, "kind", Value::from("nonsense"))
                }),
            ),
            ("this session's reply", peer(PeerKind::Reply, Some("q-c"))),
            ("a reply nobody owns", peer(PeerKind::Reply, Some("q-none"))),
            (
                "a reply from another identity",
                fetched(
                    peer_lxmf_message(
                        &OutboundPeer::new(PeerKind::Reply, "hi", None, Some("q-a"), None).unwrap(),
                        &origin,
                    ),
                    &hash_of("someone else"),
                ),
            ),
        ];
        for (what, message) in taken {
            assert_eq!(policy.leave_on_node(&message), None, "{what} is taken here");
        }
    }

    #[test]
    fn an_unknown_part_type_is_skipped_and_the_message_still_lands_with_its_content() {
        let body = body_entries(PeerKind::Message, |entries| {
            set_entry(
                entries,
                "parts",
                Value::Array(vec![
                    Value::Map(vec![
                        (Value::from("type"), Value::from("sticker")),
                        (Value::from("id"), Value::from(7)),
                    ]),
                    Value::from("not a map"),
                    Value::Map(vec![
                        (Value::from("type"), Value::from("text")),
                        (Value::from("text"), Value::from("kept")),
                    ]),
                ]),
            );
        });
        let decoded = from_request_body(&round_trip(&body)).unwrap();
        assert_eq!(decoded.parts, vec![text_part("kept")]);
        let message = PeerMessage::new(RawPeerMessage {
            parts: decoded.parts,
            ..raw(&decoded.content)
        });
        assert_eq!(message.content, "hi");
        assert_eq!(
            message.parts,
            vec![Part::Text {
                text: "kept".into()
            }]
        );
        assert_eq!(message.dropped_parts, 0);
    }

    #[test]
    fn a_known_part_that_does_not_decode_is_dropped_and_counted_on_the_wire() {
        let too_deep = (0..PEER_FIELDS_MAX_DEPTH + 1).fold(Value::from(1), |inner, _| {
            Value::Map(vec![(Value::from("n"), inner)])
        });
        let body = body_entries(PeerKind::Message, |entries| {
            set_entry(
                entries,
                "parts",
                Value::Array(vec![
                    Value::Map(vec![
                        (Value::from("type"), Value::from("data")),
                        (Value::from("data"), too_deep.clone()),
                    ]),
                    Value::Map(vec![(Value::from("type"), Value::from("text"))]),
                    Value::Map(vec![
                        (Value::from("type"), Value::from("file")),
                        (Value::from("name"), Value::from("a.bin")),
                    ]),
                    Value::Map(vec![(Value::from("type"), Value::from("sticker"))]),
                ]),
            );
        });
        let decoded = from_request_body(&round_trip(&body)).unwrap();
        assert_eq!(decoded.parts, vec![]);
        assert_eq!(
            decoded.dropped_parts, 3,
            "each known type that does not decode counts; the unknown one is skipped"
        );
        let message = PeerMessage::new(RawPeerMessage {
            dropped_parts: decoded.dropped_parts,
            ..raw(&decoded.content)
        });
        assert_eq!(message.content, "hi");
        assert_eq!(message.dropped_parts, 3);
    }

    #[test]
    fn a_ninth_part_is_dropped_and_counted() {
        let parts = (0..MAX_PARTS + 1)
            .map(|n| text_part(&format!("part {n}")))
            .collect();
        let message = PeerMessage::new(with_parts(parts));
        assert_eq!(message.parts.len(), MAX_PARTS);
        assert_eq!(message.dropped_parts, 1);
        assert_eq!(
            message.parts.last(),
            Some(&Part::Text {
                text: "part 7".into()
            })
        );
    }

    /// The part cap counts the list as it arrived: an element past the eighth is dropped
    /// and counted whatever it holds, while an unknown, non-map or typeless element inside
    /// the first eight is still skipped without counting.
    #[test]
    fn the_part_cap_counts_received_elements_on_both_routes() {
        let unknown = || Value::Map(vec![(Value::from("type"), Value::from("zz"))]);
        let text = |n: usize| {
            Value::Map(vec![
                (Value::from("type"), Value::from("text")),
                (Value::from("text"), Value::from(format!("t{n}"))),
            ])
        };
        let texts = |range: std::ops::Range<usize>| -> Vec<RawPart> {
            range.map(|n| text_part(&format!("t{n}"))).collect()
        };
        let unknowns = |n: usize| std::iter::repeat_with(unknown).take(n);
        let cases: Vec<(&str, Vec<Value>, Vec<RawPart>, u32)> = vec![
            (
                "eight unknown types then a text",
                unknowns(8).chain([text(8)]).collect(),
                vec![],
                1,
            ),
            ("nine texts", (0..9).map(text).collect(), texts(0..8), 1),
            (
                "three unknown types then six texts",
                unknowns(3).chain((3..9).map(text)).collect(),
                texts(3..8),
                1,
            ),
            (
                "a non-map, a typeless map and six unknown types then a text",
                [
                    Value::from(7),
                    Value::Map(vec![(Value::from("text"), Value::from("no type"))]),
                ]
                .into_iter()
                .chain(unknowns(6))
                .chain([text(8)])
                .collect(),
                vec![],
                1,
            ),
            ("ten unknown types", unknowns(10).collect(), vec![], 2),
            (
                "seven unknown types then a text",
                unknowns(7).chain([text(7)]).collect(),
                texts(7..8),
                0,
            ),
        ];
        for (what, items, kept, dropped) in cases {
            let (parts, dropped_on_link) = decoded_parts(items.clone());
            assert_eq!(parts, kept, "link route: {what}");
            assert_eq!(dropped_on_link, dropped, "link route: {what}");

            let PeerLxmf::Peer(peer) = decode_peer_lxmf(&lxmf_data(PeerKind::Message, |data| {
                set_entry(data, "parts", Value::Array(items));
            })) else {
                panic!("a peer message: {what}");
            };
            assert_eq!(peer.parts, kept, "LXMF route: {what}");
            assert_eq!(peer.dropped_parts, dropped, "LXMF route: {what}");

            let message = PeerMessage::new(RawPeerMessage {
                parts: peer.parts,
                dropped_parts: peer.dropped_parts,
                ..raw("hi")
            });
            assert_eq!(message.parts.len(), kept.len(), "admitted: {what}");
            assert_eq!(message.dropped_parts, dropped, "admitted: {what}");
        }
    }

    /// The received-array cap (SCOPE.md 16.3, MSG-010/011) counts every
    /// element past the eighth whatever its shape, composes with a known part dropped
    /// inside the first eight and with the unchanged `MAX_PARTS_BYTES` tail drop, and never
    /// refuses the message, on both routes.
    #[test]
    fn received_part_cap_edges_on_both_routes() {
        let text = |s: String| {
            Value::Map(vec![
                (Value::from("type"), Value::from("text")),
                (Value::from("text"), Value::from(s)),
            ])
        };
        let unknown = || Value::Map(vec![(Value::from("type"), Value::from("zz"))]);
        let wide = "\u{1F600}".repeat(4000);
        let cases: Vec<(&str, Vec<Value>, usize, u32)> = vec![
            ("empty list", vec![], 0, 0),
            (
                "exactly eight texts",
                (0..8).map(|n| text(format!("t{n}"))).collect(),
                8,
                0,
            ),
            (
                "eight texts then a non-map, a typeless map and a string",
                (0..8)
                    .map(|n| text(format!("t{n}")))
                    .chain([
                        Value::from(7),
                        Value::Map(vec![(Value::from("text"), Value::from("no type"))]),
                        Value::from("loose"),
                    ])
                    .collect(),
                8,
                3,
            ),
            (
                "a text without text, seven unknown types, then a text",
                [Value::Map(vec![
                    (Value::from("type"), Value::from("text")),
                    (Value::from("text"), Value::from(7)),
                ])]
                .into_iter()
                .chain(std::iter::repeat_with(unknown).take(7))
                .chain([text("ninth".into())])
                .collect(),
                0,
                2,
            ),
            (
                "a thousand texts",
                (0..1000).map(|n| text(format!("t{n}"))).collect(),
                8,
                992,
            ),
            (
                "nine 16 000-byte texts: one past the cap, then the byte cap drops two from the tail",
                (0..9).map(|_| text(wide.clone())).collect(),
                6,
                3,
            ),
        ];
        for (what, items, kept, dropped) in cases {
            let link = from_request_body(&body_entries(PeerKind::Message, |entries| {
                set_entry(entries, "parts", Value::Array(items.clone()));
            }))
            .unwrap_or_else(|err| panic!("link route refused {what}: {err:?}"));
            let PeerLxmf::Peer(lxmf) = decode_peer_lxmf(&lxmf_data(PeerKind::Message, |data| {
                set_entry(data, "parts", Value::Array(items));
            })) else {
                panic!("LXMF route refused {what}");
            };
            assert_eq!(link.parts, lxmf.parts, "routes agree: {what}");
            assert_eq!(
                link.dropped_parts, lxmf.dropped_parts,
                "routes agree: {what}"
            );
            assert!(
                link.parts.len() <= MAX_PARTS,
                "decoded at most eight: {what}"
            );

            let message = PeerMessage::new(RawPeerMessage {
                parts: lxmf.parts,
                dropped_parts: lxmf.dropped_parts,
                ..raw("hi")
            });
            assert_eq!(message.content, "hi", "content stands alone: {what}");
            assert_eq!(message.parts.len(), kept, "kept: {what}");
            assert_eq!(message.dropped_parts, dropped, "dropped: {what}");
        }
    }

    #[test]
    fn a_text_part_over_the_content_cap_is_dropped() {
        let message = PeerMessage::new(with_parts(vec![
            text_part(&"x".repeat(PEER_CONTENT_MAX_CHARS + 1)),
            text_part("fits"),
        ]));
        assert_eq!(
            message.parts,
            vec![Part::Text {
                text: "fits".into()
            }]
        );
        assert_eq!(message.dropped_parts, 1);
    }

    #[test]
    fn a_data_part_over_the_fields_cap_is_dropped() {
        let message = PeerMessage::new(with_parts(vec![
            RawPart::Data {
                data: serde_json::json!({ "blob": "b".repeat(PEER_FIELDS_MAX_BYTES) }),
            },
            RawPart::Data {
                data: serde_json::json!({ "n": 1 }),
            },
        ]));
        assert_eq!(
            message.parts,
            vec![Part::Data {
                data: serde_json::json!({ "n": 1 })
            }]
        );
        assert_eq!(message.dropped_parts, 1);
    }

    #[test]
    fn an_inline_file_over_inline_max_bytes_is_dropped() {
        let tmp = TempDir::new("message-inline-cap");
        let limits = PartLimits {
            inline_max_bytes: 16,
        };
        let message = PeerMessage::new_with(
            with_parts(vec![
                inline_file("big.bin", vec![1; 17]),
                inline_file("small.bin", vec![2; 16]),
            ]),
            &limits,
            Some(&staging(&tmp)),
        );
        assert_eq!(message.dropped_parts, 1);
        assert!(
            matches!(message.parts.as_slice(), [Part::File { name, .. }] if name == "small.bin"),
            "{:?}",
            message.parts
        );
    }

    #[test]
    fn inline_files_past_the_per_message_total_are_dropped_from_the_second() {
        let tmp = TempDir::new("message-inline-total");
        let half = usize::try_from(MAX_INLINE_FILE_TOTAL / 2 + 1).unwrap();
        let limits = PartLimits {
            inline_max_bytes: MAX_INLINE_FILE_TOTAL,
        };
        let message = PeerMessage::new_with(
            with_parts(vec![
                inline_file("first.bin", vec![1; half]),
                inline_file("second.bin", vec![2; half]),
            ]),
            &limits,
            Some(&staging(&tmp)),
        );
        assert_eq!(message.dropped_parts, 1);
        assert!(
            matches!(message.parts.as_slice(), [Part::File { name, .. }] if name == "first.bin"),
            "{:?}",
            message.parts
        );
    }

    #[test]
    fn a_file_part_whose_sha256_does_not_match_is_dropped_and_the_message_kept() {
        let tmp = TempDir::new("message-sha-mismatch");
        let RawPart::File {
            name, size, bytes, ..
        } = inline_file("a.bin", b"hello".to_vec())
        else {
            unreachable!()
        };
        let message = PeerMessage::new_with(
            with_parts(vec![RawPart::File {
                name,
                size,
                sha256: [0; 32],
                bytes,
                reference: None,
            }]),
            &PartLimits::default(),
            Some(&staging(&tmp)),
        );
        assert_eq!(message.content, "hello");
        assert!(message.parts.is_empty());
        assert_eq!(message.dropped_parts, 1);
    }

    #[test]
    fn a_file_part_named_with_dot_dot_is_dropped() {
        let tmp = TempDir::new("message-dot-dot");
        let message = PeerMessage::new_with(
            with_parts(vec![inline_file("../../.bashrc", b"evil".to_vec())]),
            &PartLimits::default(),
            Some(&staging(&tmp)),
        );
        assert!(message.parts.is_empty());
        assert_eq!(message.dropped_parts, 1);
        assert!(!tmp.path.join("inbox").exists());
    }

    #[test]
    fn an_inline_file_is_staged_under_the_peer_directory_and_the_part_carries_the_path() {
        let tmp = TempDir::new("message-staged");
        let bytes = b"# notes\n".to_vec();
        let raw = with_parts(vec![inline_file("docs/notes.md", bytes.clone())]);
        let peer_dir = raw.source_destination.to_lowercase();
        let message = PeerMessage::new_with(raw, &PartLimits::default(), Some(&staging(&tmp)));
        assert_eq!(message.dropped_parts, 0);
        let [
            Part::File {
                name,
                size,
                sha256,
                staged: Some(staged),
                reference: None,
            },
        ] = message.parts.as_slice()
        else {
            panic!("{:?}", message.parts);
        };
        assert_eq!(name, "docs/notes.md");
        assert_eq!(*size, bytes.len() as u64);
        assert_eq!(*sha256, hex_lower(&Sha256::digest(&bytes)));
        assert!(staged.is_absolute());
        let root = dunce::canonicalize(tmp.path.join("inbox")).unwrap();
        assert_eq!(*staged, root.join(peer_dir).join("docs").join("notes.md"));
        assert_eq!(std::fs::read(staged).unwrap(), bytes);
    }

    #[test]
    fn an_inline_file_with_no_staging_inbox_is_dropped_and_counted() {
        let message = PeerMessage::new_with(
            with_parts(vec![inline_file("a.bin", b"hello".to_vec())]),
            &PartLimits::default(),
            None,
        );
        assert!(message.parts.is_empty());
        assert_eq!(message.dropped_parts, 1);
    }

    #[test]
    fn a_reference_file_part_is_kept_with_its_ref_path() {
        let message = PeerMessage::new(with_parts(vec![RawPart::File {
            name: "report.pdf".into(),
            size: 1 << 30,
            sha256: [9; 32],
            bytes: None,
            reference: Some("shared/report.pdf".into()),
        }]));
        assert_eq!(message.dropped_parts, 0);
        assert_eq!(
            message.parts,
            vec![Part::File {
                name: "report.pdf".into(),
                size: 1 << 30,
                sha256: hex_lower(&[9; 32]),
                staged: None,
                reference: Some("shared/report.pdf".into()),
            }]
        );
    }

    #[test]
    fn parts_that_is_not_a_list_reads_as_no_parts_with_one_dropped_on_both_routes() {
        let body = body_entries(PeerKind::Message, |entries| {
            set_entry(entries, "parts", Value::Map(vec![]));
        });
        let decoded = from_request_body(&round_trip(&body)).unwrap();
        assert_eq!(decoded.content, "hi");
        assert!(decoded.parts.is_empty());
        assert_eq!(decoded.dropped_parts, 1);

        let PeerLxmf::Peer(peer) = decode_peer_lxmf(&lxmf_data(PeerKind::Message, |data| {
            set_entry(data, "parts", Value::from("not a list"));
        })) else {
            panic!("a peer message");
        };
        assert_eq!(peer.content, "hi");
        assert!(peer.parts.is_empty());
        assert_eq!(peer.dropped_parts, 1);

        let message = PeerMessage::new(RawPeerMessage {
            dropped_parts: decoded.dropped_parts,
            ..raw(&decoded.content)
        });
        assert_eq!(message.content, "hi");
        assert_eq!(
            message.dropped_parts, 1,
            "the codec's drop reaches the count"
        );
    }

    #[test]
    fn a_thread_that_is_not_a_wire_id_reads_as_absent_so_the_message_is_its_own_thread() {
        for bad in [
            Value::from("has a space"),
            Value::from(""),
            Value::from("t".repeat(PEER_ID_MAX_CHARS + 1)),
            Value::from(7),
            Value::Map(vec![]),
        ] {
            let body = body_entries(PeerKind::Message, |entries| {
                set_entry(entries, "thread", bad.clone());
            });
            let decoded = from_request_body(&round_trip(&body)).unwrap();
            assert_eq!(decoded.thread, None, "{bad:?}");

            let PeerLxmf::Peer(peer) = decode_peer_lxmf(&lxmf_data(PeerKind::Message, |data| {
                set_entry(data, "thread", bad.clone());
            })) else {
                panic!("{bad:?}: a peer message");
            };
            assert_eq!(peer.thread, None, "{bad:?}");

            let message = PeerMessage::new(RawPeerMessage {
                message_id: decoded.id.clone(),
                thread: decoded.thread,
                ..raw(&decoded.content)
            });
            assert_eq!(message.thread(), decoded.id, "{bad:?}");
        }
    }

    #[test]
    fn an_unknown_disposition_on_a_reply_reads_as_answered() {
        let body = body_entries(PeerKind::Reply, |entries| {
            set_entry(entries, "in_reply_to", Value::from("q-1"));
            set_entry(entries, "disposition", Value::from("shrugged"));
        });
        let decoded = from_request_body(&body).unwrap();
        assert_eq!(decoded.disposition, Some(Disposition::Answered));
    }

    #[test]
    fn kind_and_disposition_names_round_trip_and_match_case_sensitively() {
        // The exhaustive match makes a new variant name itself here; the contains and length
        // checks catch an entry dropped from or swapped in ALL, not a new variant left out of both.
        for kind in [
            PeerKind::Message,
            PeerKind::Ask,
            PeerKind::Reply,
            PeerKind::Bulletin,
        ] {
            match kind {
                PeerKind::Message | PeerKind::Ask | PeerKind::Reply | PeerKind::Bulletin => {}
            }
            assert!(PeerKind::ALL.contains(&kind), "{kind:?} missing from ALL");
        }
        assert_eq!(PeerKind::ALL.len(), 4);
        for kind in PeerKind::ALL {
            assert_eq!(PeerKind::from_wire_name(kind.wire_name()), Some(kind));
            assert_eq!(
                serde_json::to_value(kind).unwrap(),
                serde_json::Value::String(kind.wire_name().to_string())
            );
        }
        for disposition in [
            Disposition::Answered,
            Disposition::Escalated,
            Disposition::Refused,
            Disposition::BudgetExhausted,
        ] {
            match disposition {
                Disposition::Answered
                | Disposition::Escalated
                | Disposition::Refused
                | Disposition::BudgetExhausted => {}
            }
            assert!(
                Disposition::ALL.contains(&disposition),
                "{disposition:?} missing from ALL"
            );
        }
        assert_eq!(Disposition::ALL.len(), 4);
        for disposition in Disposition::ALL {
            assert_eq!(
                Disposition::from_wire_name(disposition.wire_name()),
                Some(disposition)
            );
            assert_eq!(
                serde_json::to_value(disposition).unwrap(),
                serde_json::Value::String(disposition.wire_name().to_string())
            );
        }
        for name in ["shout", "Ask", "ASK", ""] {
            assert_eq!(PeerKind::from_wire_name(name), None, "{name}");
            let body = body_entries(PeerKind::Message, |entries| {
                set_entry(entries, "kind", Value::from(name));
            });
            assert_eq!(
                from_request_body(&body).map(|_| ()),
                Err("kind is missing or unknown"),
                "{name}"
            );
        }
        for name in ["shrugged", "Refused", "ESCALATED", "budget-exhausted"] {
            assert_eq!(Disposition::from_wire_name(name), None, "{name}");
            let body = body_entries(PeerKind::Reply, |entries| {
                set_entry(entries, "in_reply_to", Value::from("q-1"));
                set_entry(entries, "disposition", Value::from(name));
            });
            let decoded = from_request_body(&body).unwrap();
            assert_eq!(decoded.disposition, Some(Disposition::Answered), "{name}");
        }
    }

    #[test]
    fn a_disposition_on_a_non_reply_is_ignored() {
        let body = body_entries(PeerKind::Ask, |entries| {
            set_entry(entries, "disposition", Value::from("refused"));
            set_entry(entries, "retry_after", Value::from(30));
        });
        let decoded = from_request_body(&body).unwrap();
        assert_eq!(decoded.disposition, None);
        assert_eq!(decoded.retry_after, None);
    }

    #[test]
    fn a_retry_after_is_kept_only_beside_a_refused_or_budget_exhausted_disposition() {
        for (sent, read, kept) in [
            (None, Disposition::Answered, None),
            (Some("answered"), Disposition::Answered, None),
            (Some("shrugged"), Disposition::Answered, None),
            (Some("escalated"), Disposition::Escalated, None),
            (Some("refused"), Disposition::Refused, Some(30)),
            (
                Some("budget_exhausted"),
                Disposition::BudgetExhausted,
                Some(30),
            ),
        ] {
            let with_retry = |entries: &mut Vec<(Value, Value)>| {
                set_entry(entries, "in_reply_to", Value::from("q-1"));
                set_entry(entries, "retry_after", Value::from(30u64));
                if let Some(name) = sent {
                    set_entry(entries, "disposition", Value::from(name));
                }
            };
            let decoded = from_request_body(&body_entries(PeerKind::Reply, with_retry)).unwrap();
            assert_eq!(decoded.disposition, Some(read), "{sent:?}");
            assert_eq!(decoded.retry_after, kept, "{sent:?}");

            let PeerLxmf::Peer(peer) = decode_peer_lxmf(&lxmf_data(PeerKind::Reply, with_retry))
            else {
                panic!("a peer message");
            };
            assert_eq!(peer.disposition, Some(read), "{sent:?}");
            assert_eq!(peer.retry_after, kept, "{sent:?}");
        }
    }

    #[test]
    fn a_retry_after_past_u32_reads_as_none() {
        let body = body_entries(PeerKind::Reply, |entries| {
            set_entry(entries, "in_reply_to", Value::from("q-1"));
            set_entry(entries, "disposition", Value::from("refused"));
            set_entry(entries, "retry_after", Value::from(u64::from(u32::MAX) + 1));
        });
        let decoded = from_request_body(&body).unwrap();
        assert_eq!(decoded.disposition, Some(Disposition::Refused));
        assert_eq!(decoded.retry_after, None);
    }

    /// `retry_after` is an unsigned integer that fits in 32 bits: `u32::MAX` itself is
    /// kept, a negative number or a float reads as none.
    #[test]
    fn a_retry_after_is_kept_up_to_u32_max_and_only_as_an_unsigned_integer() {
        for (sent, read) in [
            (Value::from(u64::from(u32::MAX)), Some(u32::MAX)),
            (Value::from(0u64), Some(0)),
            (Value::from(-1i64), None),
            (Value::F64(30.0), None),
            (Value::from("30"), None),
        ] {
            let body = body_entries(PeerKind::Reply, |entries| {
                set_entry(entries, "in_reply_to", Value::from("q-1"));
                set_entry(entries, "disposition", Value::from("refused"));
                set_entry(entries, "retry_after", sent.clone());
            });
            let decoded = from_request_body(&body).unwrap();
            assert_eq!(decoded.retry_after, read, "{sent:?}");
        }
    }

    /// A key sent twice reads as its first occurrence on both routes, and a nil first
    /// occurrence reads as absent and hides the later value.
    #[test]
    fn a_repeated_body_key_reads_as_its_first_occurrence_even_when_that_is_nil() {
        let body = body_entries(PeerKind::Message, |entries| {
            entries.push((Value::from("content"), Value::from("second")));
            entries.push((Value::from("kind"), Value::from("bulletin")));
            entries.push((Value::from("title"), Value::Nil));
            entries.push((Value::from("title"), Value::from("hidden")));
            entries.push((Value::from("thread"), Value::Nil));
            entries.push((Value::from("thread"), Value::from("t-1")));
        });
        let decoded = from_request_body(&round_trip(&body)).unwrap();
        assert_eq!(decoded.content, "hi");
        assert_eq!(decoded.kind, PeerKind::Message);
        assert_eq!(decoded.title, None);
        assert_eq!(decoded.thread, None);

        let hidden_content = body_entries(PeerKind::Message, |entries| {
            set_entry(entries, "content", Value::Nil);
            entries.push((Value::from("content"), Value::from("hidden")));
        });
        assert_eq!(
            from_request_body(&hidden_content).map(|body| body.content),
            Err("content is missing, not text or too long")
        );
        let hidden_ts = body_entries(PeerKind::Message, |entries| {
            set_entry(entries, "ts", Value::Nil);
            entries.push((Value::from("ts"), Value::F64(5.0)));
        });
        assert_eq!(
            from_request_body(&hidden_ts).map(|body| body.timestamp),
            Ok(None)
        );
        let hidden_version = body_entries(PeerKind::Message, |entries| {
            entries.insert(0, (Value::from("v"), Value::Nil));
        });
        assert_eq!(
            from_request_body(&hidden_version).map(|body| body.content),
            Err("v is missing or not the supported version")
        );
        let reply_retry = body_entries(PeerKind::Reply, |entries| {
            set_entry(entries, "in_reply_to", Value::from("q-1"));
            set_entry(entries, "retry_after", Value::from(30u64));
            entries.push((Value::from("retry_after"), Value::from(60u64)));
            set_entry(entries, "disposition", Value::from("refused"));
            entries.push((Value::from("disposition"), Value::from("declined")));
        });
        let decoded = from_request_body(&reply_retry).unwrap();
        assert_eq!(decoded.retry_after, Some(30));
        assert_eq!(decoded.disposition, Some(Disposition::Refused));

        let mut first_id = String::new();
        let PeerLxmf::Peer(peer) = decode_peer_lxmf(&lxmf_data(PeerKind::Message, |data| {
            first_id = data
                .iter()
                .find(|(key, _)| key.as_str() == Some("id"))
                .and_then(|(_, id)| id.as_str())
                .unwrap()
                .to_string();
            data.push((Value::from("id"), Value::from("second-id")));
            data.push((Value::from("kind"), Value::from("bulletin")));
        })) else {
            panic!("a peer message");
        };
        assert_eq!(peer.id, first_id);
        assert_eq!(peer.kind, PeerKind::Message);
        assert_eq!(
            decode_peer_lxmf(&lxmf_data(PeerKind::Message, |data| {
                set_entry(data, "id", Value::Nil);
                data.push((Value::from("id"), Value::from("later-id")));
            })),
            PeerLxmf::Malformed("id is missing or blank")
        );
    }

    /// Text on the message route is a `str` only, read lossily: a `str` whose bytes are
    /// not UTF-8 is kept with replacement characters, not refused, and a `bin` is the
    /// wrong type.
    #[test]
    fn body_text_is_str_only_read_lossily_including_a_str_that_is_not_utf8() {
        use crate::mesh::test_support::non_utf8_str;

        let body = body_entries(PeerKind::Message, |entries| {
            set_entry(entries, "content", non_utf8_str(&[0xff, b'h', b'i']));
            set_entry(entries, "title", non_utf8_str(&[b't', 0xfe]));
        });
        let decoded = from_request_body(&body).unwrap();
        assert_eq!(decoded.content, "\u{FFFD}hi");
        assert_eq!(decoded.title.as_deref(), Some("t\u{FFFD}"));
        let body = body_entries(PeerKind::Message, |entries| {
            set_entry(entries, "title", Value::Binary(vec![b't', 0xfe]));
        });
        assert_eq!(
            from_request_body(&body).map(|body| body.title),
            Err("title is not text or is too long")
        );
        let body = body_entries(PeerKind::Message, |entries| {
            set_entry(entries, "thread", Value::Binary(b"t-1".to_vec()));
        });
        assert_eq!(from_request_body(&body).map(|body| body.thread), Ok(None));

        assert_eq!(
            decode_peer_lxmf(&lxmf_data(PeerKind::Message, |data| {
                set_entry(data, "id", Value::Binary(b"lx-1".to_vec()));
            })),
            PeerLxmf::Malformed("id is missing or blank")
        );
        assert_eq!(
            decode_peer_lxmf(&lxmf_data(PeerKind::Message, |data| {
                set_entry(data, "kind", Value::Binary(b"ask".to_vec()));
            })),
            PeerLxmf::Malformed("kind is missing or unknown")
        );
        // Set after lxmf_data's round trip, since rmpv writes a str that is not UTF-8 as a bin.
        let mut message = lxmf_data(PeerKind::Message, |_| {});
        let Some(Value::Map(fields)) = &mut message.fields else {
            unreachable!()
        };
        let Some((_, Value::Map(data))) = fields
            .iter_mut()
            .find(|(key, _)| key.as_u64() == Some(u64::from(FIELD_CUSTOM_DATA)))
        else {
            unreachable!()
        };
        set_entry(data, "id", non_utf8_str(&[0xff, b'a']));
        assert_eq!(
            decode_peer_lxmf(&message),
            PeerLxmf::Malformed("id is too long or has characters outside the id alphabet"),
            "a str that is not UTF-8 is read, not taken as missing"
        );
    }

    fn bin(text: &str) -> Value {
        Value::Binary(text.as_bytes().to_vec())
    }

    /// A `bin` holding a valid value in a `str` field of a link body takes the action an
    /// integer there takes: it is never read as text.
    #[test]
    fn link_body_str_fields_take_the_wrong_type_action_for_a_bin() {
        for (key, sent, refusal) in [
            ("kind", "message", "kind is missing or unknown"),
            (
                "id",
                "m-1",
                "id is missing, blank, too long or outside the id alphabet",
            ),
            ("in_reply_to", "m-0", "in_reply_to is not a message id"),
            ("title", "t", "title is not text or is too long"),
            ("content", "hi", "content is missing, not text or too long"),
        ] {
            let body = body_entries(PeerKind::Message, |entries| {
                set_entry(entries, key, bin(sent));
            });
            assert_eq!(
                from_request_body(&body).map(|body| body.id),
                Err(refusal),
                "{key}"
            );
        }

        let body = body_entries(PeerKind::Message, |entries| {
            set_entry(entries, "thread", bin("t-1"));
        });
        assert_eq!(
            from_request_body(&body).map(|body| body.thread),
            Ok(None),
            "a bin thread reads as absent"
        );
        let body = body_entries(PeerKind::Reply, |entries| {
            set_entry(entries, "in_reply_to", Value::from("q-1"));
            set_entry(entries, "disposition", bin("refused"));
        });
        assert_eq!(
            from_request_body(&body).map(|body| body.disposition),
            Ok(Some(Disposition::Answered)),
            "a bin disposition reads as answered"
        );

        for (what, part, dropped) in [
            (
                "type",
                Value::Map(vec![
                    (Value::from("type"), bin("text")),
                    (Value::from("text"), Value::from("x")),
                ]),
                0,
            ),
            (
                "text",
                Value::Map(vec![
                    (Value::from("type"), Value::from("text")),
                    (Value::from("text"), bin("x")),
                ]),
                1,
            ),
            ("name", file_part(|entries| entries[1].1 = bin("a.bin")), 1),
            (
                "ref.path",
                file_part(|entries| {
                    entries[4].1 = Value::Map(vec![(Value::from("path"), bin("shared/a.bin"))]);
                }),
                1,
            ),
        ] {
            assert_eq!(decoded_parts(vec![part]), (vec![], dropped), "part {what}");
        }
    }

    /// The same holds in the custom data of a stored LXMF message, where the core fields
    /// make the message malformed instead of refusing it.
    #[test]
    fn lxmf_custom_data_str_fields_take_the_wrong_type_action_for_a_bin() {
        for (key, sent, why) in [
            ("kind", "message", "kind is missing or unknown"),
            ("id", "m-1", "id is missing or blank"),
            ("in_reply_to", "m-0", "in_reply_to is not a message id"),
        ] {
            assert_eq!(
                decode_peer_lxmf(&lxmf_data(PeerKind::Message, |data| {
                    set_entry(data, key, bin(sent));
                })),
                PeerLxmf::Malformed(why),
                "{key}"
            );
        }

        let peer = |message: InboundMessage| match decode_peer_lxmf(&message) {
            PeerLxmf::Peer(peer) => *peer,
            other => panic!("not a peer message: {other:?}"),
        };
        let thread = peer(lxmf_data(PeerKind::Message, |data| {
            set_entry(data, "thread", bin("t-1"));
        }))
        .thread;
        assert_eq!(thread, None, "a bin thread reads as absent");
        let disposition = peer(lxmf_data(PeerKind::Reply, |data| {
            set_entry(data, "in_reply_to", Value::from("q-1"));
            set_entry(data, "disposition", bin("refused"));
        }))
        .disposition;
        assert_eq!(
            disposition,
            Some(Disposition::Answered),
            "a bin disposition reads as answered"
        );

        for (what, part, dropped) in [
            (
                "type",
                Value::Map(vec![
                    (Value::from("type"), bin("text")),
                    (Value::from("text"), Value::from("x")),
                ]),
                0,
            ),
            (
                "text",
                Value::Map(vec![
                    (Value::from("type"), Value::from("text")),
                    (Value::from("text"), bin("x")),
                ]),
                1,
            ),
            ("name", file_part(|entries| entries[1].1 = bin("a.bin")), 1),
            (
                "ref.path",
                file_part(|entries| {
                    entries[4].1 = Value::Map(vec![(Value::from("path"), bin("shared/a.bin"))]);
                }),
                1,
            ),
        ] {
            let read = peer(lxmf_data(PeerKind::Message, |data| {
                set_entry(data, "parts", Value::Array(vec![part]));
            }));
            assert_eq!(
                (read.parts, read.dropped_parts),
                (vec![], dropped),
                "part {what}"
            );
        }
    }

    /// The LXMF title and content slots are LXMF bytes, not msgpack `str` fields: they
    /// are read as text, lossily where the bytes are not UTF-8.
    #[test]
    fn lxmf_title_and_content_slots_are_bytes_read_as_text() {
        let read = |title: &[u8], content: &[u8]| {
            let message = InboundMessage {
                title: Some(title.to_vec()),
                content: Some(content.to_vec()),
                ..lxmf_data(PeerKind::Message, |_| {})
            };
            match decode_peer_lxmf(&message) {
                PeerLxmf::Peer(peer) => (peer.title, peer.content),
                other => panic!("not a peer message: {other:?}"),
            }
        };
        assert_eq!(
            read(b"ping", b"hi"),
            (Some("ping".to_string()), "hi".to_string())
        );
        assert_eq!(
            read(&[b't', 0xfe], &[0xff, b'h', b'i']),
            (Some("t\u{FFFD}".to_string()), "\u{FFFD}hi".to_string())
        );
    }

    /// `ts` is any finite number, integers included; an infinity reads as absent.
    #[test]
    fn ts_reads_any_finite_number_and_an_infinity_as_absent() {
        for (sent, read) in [
            (Value::from(-3i64), Some(-3.0)),
            (Value::from(7u64), Some(7.0)),
            (Value::F32(1.5), Some(1.5)),
            (Value::F64(f64::INFINITY), None),
            (Value::F64(f64::NEG_INFINITY), None),
            (Value::Binary(b"1".to_vec()), None),
        ] {
            let body = body_entries(PeerKind::Message, |entries| {
                set_entry(entries, "ts", sent.clone());
            });
            assert_eq!(
                from_request_body(&body).map(|body| body.timestamp),
                Ok(read),
                "{sent:?}"
            );
        }
    }

    /// Only string keys name a field; an integer key is skipped whatever it holds.
    #[test]
    fn integer_body_keys_name_nothing() {
        let body = body_entries(PeerKind::Message, |entries| {
            entries.retain(|(key, _)| key.as_str() != Some("content"));
            entries.push((Value::from(0u64), Value::from("hi")));
        });
        assert_eq!(
            from_request_body(&body).map(|body| body.content),
            Err("content is missing, not text or too long")
        );
        let body = body_entries(PeerKind::Message, |entries| {
            entries.insert(0, (Value::from(1u64), Value::from("title")));
        });
        assert_eq!(from_request_body(&body).map(|body| body.title), Ok(None));
    }

    fn decoded_parts(parts: Vec<Value>) -> (Vec<RawPart>, u32) {
        let body = body_entries(PeerKind::Message, |entries| {
            set_entry(entries, "parts", Value::Array(parts));
        });
        let decoded = from_request_body(&body).unwrap();
        (decoded.parts, decoded.dropped_parts)
    }

    fn file_part(edit: impl FnOnce(&mut Vec<(Value, Value)>)) -> Value {
        let mut entries = vec![
            (Value::from("type"), Value::from("file")),
            (Value::from("name"), Value::from("a.bin")),
            (Value::from("size"), Value::from(5u64)),
            (Value::from("sha256"), Value::Binary(vec![9; 32])),
            (
                Value::from("ref"),
                Value::Map(vec![(Value::from("path"), Value::from("shared/a.bin"))]),
            ),
        ];
        edit(&mut entries);
        Value::Map(entries)
    }

    /// Inside a part a repeated key reads as its first occurrence, a nil first occurrence
    /// hides the rest, and a `data` part alone keeps a nil as JSON null.
    #[test]
    fn a_part_reads_its_first_repeated_key_and_a_data_part_keeps_nil_as_null() {
        use crate::mesh::test_support::non_utf8_str;

        let (parts, dropped) = decoded_parts(vec![
            Value::Map(vec![
                (Value::from("type"), Value::from("text")),
                (Value::from("type"), Value::from("sticker")),
                (Value::from("text"), Value::from("first")),
                (Value::from("text"), Value::from("second")),
            ]),
            Value::Map(vec![
                (Value::from("type"), Value::from("data")),
                (Value::from("data"), Value::Nil),
                (Value::from("data"), Value::from(5u64)),
            ]),
            Value::Map(vec![
                (Value::from("type"), Value::from("text")),
                (Value::from("text"), Value::Nil),
                (Value::from("text"), Value::from("hidden")),
            ]),
            Value::Map(vec![
                (Value::from("type"), Value::Nil),
                (Value::from("type"), Value::from("text")),
                (Value::from("text"), Value::from("skipped")),
            ]),
            Value::Map(vec![
                (Value::from(0u64), Value::from("text")),
                (Value::from("text"), Value::from("no type")),
            ]),
        ]);
        assert_eq!(
            parts,
            vec![
                text_part("first"),
                RawPart::Data {
                    data: serde_json::Value::Null
                },
            ]
        );
        assert_eq!(dropped, 1, "only the text part whose text is nil counts");

        let (parts, dropped) = decoded_parts(vec![Value::Map(vec![
            (Value::from("type"), Value::from("text")),
            (Value::from("text"), non_utf8_str(&[0xff, b'x'])),
        ])]);
        assert_eq!((parts, dropped), (vec![text_part("\u{FFFD}x")], 0));
        let (parts, dropped) = decoded_parts(vec![Value::Map(vec![
            (Value::from("type"), Value::Binary(b"text".to_vec())),
            (Value::from("text"), Value::from("x")),
        ])]);
        assert_eq!(
            (parts, dropped),
            (vec![], 0),
            "a bin type is no type, so the part is skipped uncounted"
        );
    }

    /// A file part's `sha256` is a `bin` of exactly 32 bytes; anything else drops the
    /// part. Its `ref` map reads its first `path`, and a nil or `bin` first `path` drops it.
    #[test]
    fn a_file_part_needs_a_32_byte_bin_digest_and_reads_its_ref_path_first_wins() {
        let reference = |part: &RawPart| match part {
            RawPart::File { reference, .. } => reference.clone(),
            other => panic!("{other:?}"),
        };
        let (parts, dropped) = decoded_parts(vec![file_part(|_| {})]);
        assert_eq!(dropped, 0);
        assert_eq!(
            parts.iter().map(reference).collect::<Vec<_>>(),
            [Some("shared/a.bin".to_string())]
        );

        for wrong in [
            Value::Binary(vec![9; 31]),
            Value::Binary(vec![9; 33]),
            Value::from("9".repeat(32)),
            Value::Nil,
        ] {
            let (parts, dropped) = decoded_parts(vec![file_part(|entries| {
                entries[3].1 = wrong.clone();
            })]);
            assert_eq!((parts.len(), dropped), (0, 1), "{wrong:?}");
        }

        let (parts, dropped) = decoded_parts(vec![file_part(|entries| {
            entries.insert(3, (Value::from("sha256"), Value::Binary(vec![1; 31])));
        })]);
        assert_eq!((parts.len(), dropped), (0, 1), "the first digest is read");

        let (parts, dropped) = decoded_parts(vec![file_part(|entries| {
            entries[4].1 = Value::Map(vec![
                (Value::from("path"), Value::from("shared/first")),
                (Value::from("path"), Value::from("shared/second")),
            ]);
        })]);
        assert_eq!(dropped, 0);
        assert_eq!(
            parts.iter().map(reference).collect::<Vec<_>>(),
            [Some("shared/first".to_string())]
        );

        let (parts, dropped) = decoded_parts(vec![file_part(|entries| {
            entries[4].1 = Value::Map(vec![
                (Value::from("path"), Value::Binary(b"shared/first".to_vec())),
                (Value::from("path"), Value::from("shared/second")),
            ]);
        })]);
        assert_eq!((parts.len(), dropped), (0, 1), "a bin first path drops it");

        let (parts, dropped) = decoded_parts(vec![file_part(|entries| {
            entries[4].1 = Value::Map(vec![
                (Value::from("path"), Value::Nil),
                (Value::from("path"), Value::from("shared/hidden")),
            ]);
        })]);
        assert_eq!((parts.len(), dropped), (0, 1));
    }

    /// The acknowledgement's `id` is a UTF-8 `str` only, `received` is a boolean only, and
    /// each key reads as its first occurrence.
    #[test]
    fn received_reply_reads_a_strict_str_id_and_first_occurrences() {
        let reply = |entries: Vec<(Value, Value)>| Value::Map(entries);
        let received = |value: Value| (Value::from("received"), value);
        let id = |value: Value| (Value::from("id"), value);
        assert!(is_received_reply(
            &reply(vec![received(Value::from(true)), id(Value::from("abc"))]),
            "abc"
        ));
        for (what, entries) in [
            (
                "a bin id",
                vec![
                    received(Value::from(true)),
                    id(Value::Binary(b"abc".to_vec())),
                ],
            ),
            (
                "an int received",
                vec![received(Value::from(1u64)), id(Value::from("abc"))],
            ),
            (
                "a false first received",
                vec![
                    received(Value::from(false)),
                    received(Value::from(true)),
                    id(Value::from("abc")),
                ],
            ),
            (
                "a nil first received",
                vec![
                    received(Value::Nil),
                    received(Value::from(true)),
                    id(Value::from("abc")),
                ],
            ),
            (
                "another first id",
                vec![
                    received(Value::from(true)),
                    id(Value::from("abd")),
                    id(Value::from("abc")),
                ],
            ),
            (
                "an integer key",
                vec![
                    (Value::from(0u64), Value::from(true)),
                    id(Value::from("abc")),
                ],
            ),
        ] {
            assert!(!is_received_reply(&reply(entries), "abc"), "{what}");
        }
    }

    #[test]
    fn a_staged_part_serialises_its_path_and_never_bytes() {
        let tmp = TempDir::new("message-staged-json");
        let message = PeerMessage::new_with(
            with_parts(vec![inline_file("a.bin", b"secret bytes".to_vec())]),
            &PartLimits::default(),
            Some(&staging(&tmp)),
        );
        assert_eq!(message.parts.len(), 1);
        let json = serde_json::to_string(&message).unwrap();
        assert!(json.contains("\"staged\""), "{json}");
        assert!(!json.contains("\"bytes\""), "{json}");
        assert!(!json.contains("secret bytes"), "{json}");
    }

    #[test]
    fn a_wire_reader_that_predates_parts_sees_a_plain_v1_body() {
        let out = OutboundPeer::with_parts(
            PeerKind::Reply,
            "the answer",
            None,
            Some("q-1"),
            None,
            vec![text_part("aside")],
            &PartLimits::default(),
        )
        .unwrap()
        .with_thread(Some("t-1".into()))
        .unwrap()
        .with_disposition(Disposition::Refused, Some(60));
        let Value::Map(mut entries) = to_request_body(&out, 1.0) else {
            unreachable!()
        };
        for key in ["parts", "thread", "disposition", "retry_after"] {
            assert!(
                entries.iter().any(|(k, _)| k.as_str() == Some(key)),
                "{key} is on the wire"
            );
            entries.retain(|(k, _)| k.as_str() != Some(key));
        }
        let decoded = from_request_body(&round_trip(&Value::Map(entries))).unwrap();
        assert_eq!(decoded.id, out.id);
        assert_eq!(decoded.content, "the answer");
        assert_eq!(decoded.in_reply_to.as_deref(), Some("q-1"));
        assert_eq!(decoded.thread, None);
        assert_eq!(decoded.disposition, Some(Disposition::Answered));
        assert_eq!(decoded.retry_after, None);
        assert!(decoded.parts.is_empty());
    }

    /// A reply with every optional key set, for the key-order checks on both routes.
    fn every_optional_key_reply() -> OutboundPeer {
        OutboundPeer::with_parts(
            PeerKind::Reply,
            "the answer",
            Some("Re: question"),
            Some("q-1"),
            Some(serde_json::json!({ "n": 1 })),
            vec![text_part("aside")],
            &PartLimits::default(),
        )
        .unwrap()
        .with_thread(Some("t-1".into()))
        .unwrap()
        .with_disposition(Disposition::Refused, Some(60))
    }

    /// An ask with every optional key set, including the disposition and retry_after the
    /// sender's kind guard keeps off a non-reply.
    fn every_optional_key_ask() -> OutboundPeer {
        OutboundPeer::with_parts(
            PeerKind::Ask,
            "a question",
            Some("Question"),
            None,
            Some(serde_json::json!({ "n": 1 })),
            vec![text_part("aside")],
            &PartLimits::default(),
        )
        .unwrap()
        .with_thread(Some("t-1".into()))
        .unwrap()
        .with_disposition(Disposition::Refused, Some(60))
    }

    fn lxmf_custom_data(message: &OutboundPeer) -> Vec<(Value, Value)> {
        let stored = peer_lxmf_message(message, &OriginName([7u8; NAME_HASH_LEN]));
        let Some(Value::Map(mut fields)) = stored.fields else {
            unreachable!()
        };
        let Some(index) = fields
            .iter()
            .position(|(key, _)| key.as_u64() == Some(u64::from(FIELD_CUSTOM_DATA)))
        else {
            unreachable!()
        };
        let (_, Value::Map(data)) = fields.swap_remove(index) else {
            unreachable!()
        };
        data
    }

    fn lxmf_custom_data_keys(message: &OutboundPeer) -> Vec<String> {
        keys_of(&lxmf_custom_data(message))
    }

    fn link_entries(message: &OutboundPeer) -> Vec<(Value, Value)> {
        let Value::Map(entries) = to_request_body(message, 1_700_000_000.5) else {
            unreachable!()
        };
        entries
    }

    fn keys_of(entries: &[(Value, Value)]) -> Vec<String> {
        entries
            .iter()
            .map(|(k, _)| k.as_str().unwrap().to_string())
            .collect()
    }

    fn entry<'e>(entries: &'e [(Value, Value)], key: &str) -> Option<&'e Value> {
        entries
            .iter()
            .find(|(k, _)| k.as_str() == Some(key))
            .map(|(_, value)| value)
    }

    #[test]
    fn a_reply_with_every_optional_key_is_emitted_in_the_specified_order() {
        fn keys(message: &OutboundPeer) -> Vec<String> {
            let Value::Map(entries) = to_request_body(message, 1.0) else {
                unreachable!()
            };
            entries
                .iter()
                .map(|(k, _)| k.as_str().unwrap().to_string())
                .collect()
        }

        assert_eq!(
            keys(&every_optional_key_reply()),
            [
                "v",
                "kind",
                "id",
                "in_reply_to",
                "thread",
                "title",
                "content",
                "fields",
                "disposition",
                "retry_after",
                "parts",
                "ts",
            ]
        );
        assert_eq!(
            keys(&every_optional_key_ask()),
            [
                "v", "kind", "id", "thread", "title", "content", "fields", "parts", "ts",
            ]
        );
    }

    #[test]
    fn a_reply_with_every_optional_key_rides_lxmf_custom_data_in_the_specified_order() {
        assert_eq!(
            lxmf_custom_data_keys(&every_optional_key_reply()),
            [
                "kind",
                "id",
                "in_reply_to",
                "thread",
                "name_hash",
                "fields",
                "disposition",
                "retry_after",
                "parts",
            ]
        );
        assert_eq!(
            lxmf_custom_data_keys(&every_optional_key_ask()),
            ["kind", "id", "thread", "name_hash", "fields", "parts"]
        );
    }

    #[test]
    fn a_full_reply_carries_every_key_with_its_wire_type_on_both_routes() {
        let message = every_optional_key_reply();
        let fields = rmpv_from_json(message.fields.as_ref().unwrap());
        let parts = encode_parts(&message.parts);
        let kind = Value::from(PeerKind::Reply.wire_name());
        let id = Value::from(message.id.as_str());
        let disposition = Value::from(Disposition::Refused.wire_name());
        let retry_after = Value::from(60u32);
        assert!(matches!(&retry_after, Value::Integer(n) if n.as_u64() == Some(60)));

        assert_eq!(
            link_entries(&message),
            vec![
                (Value::from("v"), Value::from(PEER_WIRE_VERSION)),
                (Value::from("kind"), kind.clone()),
                (Value::from("id"), id.clone()),
                (Value::from("in_reply_to"), Value::from("q-1")),
                (Value::from("thread"), Value::from("t-1")),
                (Value::from("title"), Value::from("Re: question")),
                (Value::from("content"), Value::from("the answer")),
                (Value::from("fields"), fields.clone()),
                (Value::from("disposition"), disposition.clone()),
                (Value::from("retry_after"), retry_after.clone()),
                (Value::from("parts"), parts.clone()),
                (Value::from("ts"), Value::F64(1_700_000_000.5)),
            ]
        );
        assert_eq!(
            lxmf_custom_data(&message),
            vec![
                (Value::from("kind"), kind),
                (Value::from("id"), id),
                (Value::from("in_reply_to"), Value::from("q-1")),
                (Value::from("thread"), Value::from("t-1")),
                (
                    Value::from("name_hash"),
                    Value::Binary(vec![7u8; NAME_HASH_LEN])
                ),
                (Value::from("fields"), fields),
                (Value::from("disposition"), disposition),
                (Value::from("retry_after"), retry_after),
                (Value::from("parts"), parts),
            ]
        );
    }

    #[test]
    fn a_non_reply_carrying_a_disposition_sends_neither_key_on_either_route() {
        let message =
            outbound(PeerKind::Message, "hi").with_disposition(Disposition::Answered, Some(30));

        assert_eq!(
            keys_of(&link_entries(&message)),
            ["v", "kind", "id", "content", "ts"]
        );
        assert_eq!(lxmf_custom_data_keys(&message), ["kind", "id", "name_hash"]);
    }

    #[test]
    fn a_reply_with_retry_after_but_no_disposition_sends_neither_key_on_either_route() {
        let message = OutboundPeer {
            retry_after: Some(30),
            ..outbound(PeerKind::Reply, "hi")
        };

        assert_eq!(
            keys_of(&link_entries(&message)),
            ["v", "kind", "id", "content", "ts"]
        );
        assert_eq!(lxmf_custom_data_keys(&message), ["kind", "id", "name_hash"]);
    }

    /// The receiver drops `in_reply_to` on a bulletin; the sender still sends it.
    #[test]
    fn a_bulletin_keeps_in_reply_to_on_both_routes() {
        let message = OutboundPeer::new(PeerKind::Bulletin, "hi", None, Some("q-1"), None).unwrap();

        for entries in [link_entries(&message), lxmf_custom_data(&message)] {
            assert_eq!(entry(&entries, "in_reply_to"), Some(&Value::from("q-1")));
        }
    }

    #[test]
    fn an_empty_fields_object_is_sent_as_an_empty_map_on_both_routes() {
        let message = OutboundPeer::new(
            PeerKind::Message,
            "hi",
            None,
            None,
            Some(serde_json::json!({})),
        )
        .unwrap();

        for entries in [link_entries(&message), lxmf_custom_data(&message)] {
            assert_eq!(entry(&entries, "fields"), Some(&Value::Map(Vec::new())));
        }
    }

    #[test]
    fn empty_content_is_still_sent_on_the_link() {
        let message = OutboundPeer {
            content: String::new(),
            ..outbound(PeerKind::Message, "hi")
        };

        assert_eq!(
            entry(&link_entries(&message), "content"),
            Some(&Value::from(""))
        );
    }

    /// Every cap at once: with content, title, both ids, fields and parts of all four
    /// shapes (text, data, inline file, reference file) at their caps together, the message
    /// still fits under both receivers' bounds and every field survives encode then decode
    /// byte-for-byte on both routes.
    #[test]
    fn a_message_at_every_cap_fits_under_both_receiver_bounds_on_both_routes() {
        const TEXT_PARTS: usize = 4;
        let ts = 1_700_000_000.5;
        let content = "\u{10000}".repeat(PEER_CONTENT_MAX_CHARS);
        let title = "\u{10000}".repeat(PEER_TITLE_MAX_CHARS);
        let in_reply_to = "a".repeat(PEER_ID_MAX_CHARS);
        let thread = "b".repeat(PEER_ID_MAX_CHARS);
        // A fixmap, the `k` key and a str16 header take 6 bytes.
        let fields = serde_json::json!({ "k": "x".repeat(PEER_FIELDS_MAX_BYTES - 6) });
        assert_eq!(packed_len(&rmpv_from_json(&fields)), PEER_FIELDS_MAX_BYTES);
        let name = "n".repeat(1_024);
        let large = usize::try_from(DEFAULT_INLINE_MAX_BYTES).unwrap();
        // The inline total counts payloads only; the bin headers count toward the parts cap.
        let small = usize::try_from(MAX_INLINE_FILE_TOTAL).unwrap() - large;
        let fixed = vec![
            inline_file(&name, vec![0xAB; large]),
            inline_file(&name, vec![0xCD; small]),
            RawPart::Data {
                data: fields.clone(),
            },
            RawPart::File {
                name: "report.pdf".into(),
                size: u64::MAX,
                sha256: [0xEE; 32],
                bytes: None,
                reference: Some(name.clone()),
            },
        ];
        let assemble = |texts: &[String]| {
            let mut parts = fixed.clone();
            parts.extend(texts.iter().map(|text| text_part(text)));
            parts
        };

        // Pad the text parts until the encoded list lands exactly on the cap; a str
        // length prefix grows with its text, so the measure then pad loop runs to a fixpoint.
        let mut texts = vec![String::new(); TEXT_PARTS];
        for _ in 0..16 {
            let len = packed_len(&encode_parts(&assemble(&texts)));
            if len == MAX_PARTS_BYTES {
                break;
            }
            if len < MAX_PARTS_BYTES {
                let short = MAX_PARTS_BYTES - len;
                for (index, text) in texts.iter_mut().enumerate() {
                    let share = short / TEXT_PARTS + usize::from(index < short % TEXT_PARTS);
                    text.push_str(&"t".repeat(share));
                }
            } else {
                let over = len - MAX_PARTS_BYTES;
                let keep = texts[0].len() - over;
                texts[0].truncate(keep);
            }
        }
        let parts = assemble(&texts);
        assert_eq!(packed_len(&encode_parts(&parts)), MAX_PARTS_BYTES);
        assert!(
            texts
                .iter()
                .all(|text| text.chars().count() <= PEER_CONTENT_MAX_CHARS)
        );
        assert_eq!(parts.len(), MAX_PARTS);

        let build = |parts: Vec<RawPart>| {
            OutboundPeer::with_parts(
                PeerKind::Reply,
                &content,
                Some(&title),
                Some(&in_reply_to),
                Some(fields.clone()),
                parts,
                &PartLimits::default(),
            )
            .and_then(|out| out.with_thread(Some(thread.clone())))
            .map(|out| out.with_disposition(Disposition::Refused, Some(u32::MAX)))
        };
        let out = build(parts.clone()).unwrap();
        assert_eq!(out.content, content);
        assert_eq!(out.title.as_deref(), Some(title.as_str()));
        assert_eq!(out.fields, Some(fields.clone()));
        assert_eq!(out.parts, parts);

        let mut over = texts.clone();
        over[0].push('t');
        assert!(matches!(
            build(assemble(&over)),
            Err(SendError::InvalidParts(_))
        ));

        let body = to_request_body(&out, ts);
        let request_total = packed_len(&Value::Array(vec![
            Value::F64(ts),
            Value::Binary(vec![0; 16]),
            Value::Map(vec![
                (Value::from("name_hash"), Value::Binary(vec![0; 10])),
                (Value::from("body"), body.clone()),
            ]),
        ]));
        assert!(
            request_total < crate::mesh::request::MAX_REQUEST_PAYLOAD_BYTES,
            "A request at every cap packs to {request_total} bytes, bound {}",
            crate::mesh::request::MAX_REQUEST_PAYLOAD_BYTES
        );

        let origin = OriginName([7u8; NAME_HASH_LEN]);
        let stored = peer_lxmf_message(&out, &origin);
        let lxmf_total = packed_len(&Value::Array(vec![
            Value::F64(ts),
            Value::Binary(stored.title.clone().unwrap()),
            Value::Binary(stored.content.clone()),
            stored.fields.clone().unwrap(),
        ])) + 16
            + 16
            + 64;
        assert!(
            lxmf_total < crate::mesh::propagation_fetch::MAX_FETCHED_MESSAGE_BYTES,
            "LXMF message at every cap is {lxmf_total} bytes with its header, bound {}",
            crate::mesh::propagation_fetch::MAX_FETCHED_MESSAGE_BYTES
        );

        let decoded = from_request_body(&round_trip(&body)).unwrap();
        assert_eq!(
            decoded,
            PeerBody {
                kind: PeerKind::Reply,
                id: out.id.clone(),
                in_reply_to: Some(in_reply_to.clone()),
                title: Some(title.clone()),
                content: content.clone(),
                fields: Some(fields.clone()),
                timestamp: Some(ts),
                thread: Some(thread.clone()),
                disposition: Some(Disposition::Refused),
                retry_after: Some(u32::MAX),
                parts: parts.clone(),
                dropped_parts: 0,
            }
        );
        let rebuilt = OutboundPeer {
            kind: decoded.kind,
            id: decoded.id,
            in_reply_to: decoded.in_reply_to,
            title: decoded.title,
            content: decoded.content,
            fields: decoded.fields,
            parts: decoded.parts,
            thread: decoded.thread,
            disposition: decoded.disposition,
            retry_after: decoded.retry_after,
        };
        assert_eq!(pack(&to_request_body(&rebuilt, ts)), pack(&body));

        let PeerLxmf::Peer(peer) = decode_peer_lxmf(&inbound(
            Some(round_trip(stored.fields.as_ref().unwrap())),
            stored.title.clone(),
            Some(stored.content.clone()),
            &hash_of("signer"),
        )) else {
            panic!("a peer message");
        };
        assert_eq!(
            *peer,
            LxmfPeer {
                name_hash: origin.0,
                kind: PeerKind::Reply,
                id: out.id.clone(),
                in_reply_to: Some(in_reply_to.clone()),
                title: Some(title.clone()),
                content: content.clone(),
                fields: Some(fields.clone()),
                thread: Some(thread.clone()),
                disposition: Some(Disposition::Refused),
                retry_after: Some(u32::MAX),
                parts: parts.clone(),
                dropped_parts: 0,
            }
        );
        let peer = *peer;
        let rebuilt = OutboundPeer {
            kind: peer.kind,
            id: peer.id,
            in_reply_to: peer.in_reply_to,
            title: peer.title,
            content: peer.content,
            fields: peer.fields,
            parts: peer.parts,
            thread: peer.thread,
            disposition: peer.disposition,
            retry_after: peer.retry_after,
        };
        let restored = peer_lxmf_message(&rebuilt, &origin);
        assert_eq!(restored.title, stored.title);
        assert_eq!(restored.content, stored.content);
        assert_eq!(
            pack(restored.fields.as_ref().unwrap()),
            pack(stored.fields.as_ref().unwrap())
        );
    }

    /// The sender judges its caps on the bytes it emits: walking what `to_request_body`
    /// and the packed LXMF message carry finds exactly the extents `with_parts` measured,
    /// so a receiver measuring what arrived agrees with the sender's refusal.
    #[test]
    fn the_sender_measures_the_extents_both_routes_emit() {
        let out = OutboundPeer::with_parts(
            PeerKind::Message,
            "hi",
            None,
            None,
            Some(serde_json::json!({ "k": "x".repeat(300), "n": 70_000 })),
            vec![
                text_part("aside"),
                RawPart::Data {
                    data: serde_json::json!({ "n": 1, "s": "y".repeat(300) }),
                },
                inline_file("a.bin", vec![7; 200]),
                RawPart::File {
                    name: "report.pdf".into(),
                    size: 70_000,
                    sha256: [0xEE; 32],
                    bytes: None,
                    reference: Some("shared/report.pdf".into()),
                },
            ],
            &PartLimits::default(),
        )
        .unwrap();
        let emitted = WireSizes {
            fields: emitted_fields_len(out.fields.as_ref().unwrap()),
            parts: PartsWire::of_emitted(&out.parts),
        };
        // A fixmap, `k`, a str16 header and 300 bytes, then `n` and a uint32.
        assert_eq!(emitted.fields, 1 + 2 + 3 + 300 + 2 + 5);
        assert_eq!(emitted.parts.header, 1);
        assert_eq!(emitted.parts.sizes[1].data, 1 + 2 + 1 + 2 + 3 + 300);
        assert_eq!(emitted.parts.sizes[2].inline, 200);
        assert_eq!(emitted.parts.sizes[0].data, 0);
        assert_eq!(emitted.parts.sizes[3].inline, 0);

        let sent = pack(&to_request_body(&out, 1.5));
        let decoded = rmpv::decode::read_value(&mut Cursor::new(&sent)).unwrap();
        let (_, link) = from_received_body(&ReceivedBody::received(&decoded, &sent)).unwrap();
        assert_eq!(link, emitted, "the link body as sent");

        let sender = LxmfIdentity::new_from_rand(OsRng);
        let recipient = PrivateIdentity::new_from_rand(OsRng);
        let stored = peer_lxmf_message(&out, &OriginName([7u8; NAME_HASH_LEN]));
        let wire = build_signed_message(
            &sender,
            &lxmf_delivery_hash(recipient.as_identity()),
            &stored,
            1.5,
        )
        .unwrap()
        .pack()
        .unwrap();
        let payload = &wire[2 * DESTINATION_LENGTH + SIGNATURE_LENGTH..];
        let raw_fields = array_items(payload, 4).unwrap()[3].to_vec();
        let message = InboundMessage {
            fields: Some(rmpv::decode::read_value(&mut Cursor::new(&raw_fields)).unwrap()),
            raw_fields: Some(raw_fields),
            ..inbound(None, None, Some(b"hi".to_vec()), &hash_of("s"))
        };
        let (PeerLxmf::Peer(_), lxmf) = decode_received_peer_lxmf(&message) else {
            panic!("a peer message");
        };
        assert_eq!(lxmf, emitted, "the LXMF payload as packed");
    }

    /// A link body whose bytes are the ones the peer sent counts a non-minimal encoding at
    /// the size the peer spent on it, where a `from_value` re-encoding counts the minimal
    /// size instead.
    #[test]
    fn a_received_body_counts_a_non_minimal_encoding_at_the_size_sent() {
        let mut sent = vec![0x85];
        for (name, value) in [
            ("v", Value::from(PEER_WIRE_VERSION)),
            ("kind", Value::from("message")),
            ("id", Value::from("m-1")),
            ("content", Value::from("hi")),
        ] {
            sent.extend(pack(&Value::from(name)));
            sent.extend(pack(&value));
        }
        sent.extend(pack(&Value::from("fields")));
        sent.extend([0x81, 0xd9, 0x01, b'n', 0xce, 0, 0, 0, 5]);
        let decoded = rmpv::decode::read_value(&mut Cursor::new(&sent)).unwrap();

        let (body, as_sent) = from_received_body(&ReceivedBody::received(&decoded, &sent)).unwrap();
        assert_eq!(body.fields, Some(serde_json::json!({ "n": 5 })));
        assert_eq!(as_sent.fields, 1 + 3 + 5);
        let (_, re_encoded) = from_received_body(&ReceivedBody::from_value(&decoded)).unwrap();
        assert_eq!(re_encoded.fields, 1 + 2 + 1);
    }

    /// The farewell rule judges `fields` on the bytes that arrived: stored fields saying
    /// `presence: leaving` that sit one byte over the cap only because the sender wrote an
    /// int as a uint32 are dropped, so the bulletin is an ordinary one, while the same
    /// fields exactly at the cap as sent are still presence.
    #[test]
    fn a_stored_farewell_judges_its_fields_on_the_bytes_received() {
        let identity = hash_of("id-stored-farewell-received");
        let origin = OriginName([5u8; NAME_HASH_LEN]);
        let (trust, _destination, _tmp) =
            farewell_cap_trust("peer-routing-farewell-received", &identity, &origin);
        let stored = peer_lxmf_message(&farewell_message().unwrap(), &origin);
        let Some(Value::Map(lxmf)) = stored.fields else {
            unreachable!()
        };
        let fields_as_sent = |len: usize| {
            let with_pad = |pad: usize| {
                let mut fields = vec![0x83];
                fields.extend(pack(&Value::from("presence")));
                fields.extend(pack(&Value::from(PRESENCE_LEAVING)));
                fields.extend(pack(&Value::from("n")));
                fields.extend([0xce, 0, 0, 0, 5]);
                fields.extend(pack(&Value::from("pad")));
                fields.extend(pack(&Value::from("x".repeat(pad))));
                fields
            };
            let fields = with_pad(len - (with_pad(1_000).len() - 1_000));
            assert_eq!(fields.len(), len);
            fields
        };
        let fetched = |fields: Vec<u8>| {
            let mut data = Vec::new();
            let mut entries = 0u8;
            for (key, value) in &lxmf {
                if key.as_u64() != Some(u64::from(FIELD_CUSTOM_DATA)) {
                    continue;
                }
                for (name, inner) in value.as_map().unwrap() {
                    if name.as_str() == Some("fields") {
                        continue;
                    }
                    data.extend(pack(name));
                    data.extend(pack(inner));
                    entries += 1;
                }
            }
            data.extend(pack(&Value::from("fields")));
            data.extend(fields);
            let mut raw = vec![0x82];
            raw.extend(pack(&Value::from(FIELD_CUSTOM_TYPE)));
            raw.extend(pack(&Value::from(PEER_MESSAGE_TYPE)));
            raw.extend(pack(&Value::from(FIELD_CUSTOM_DATA)));
            raw.push(0x80 | (entries + 1));
            raw.extend(data);
            InboundMessage {
                fields: Some(rmpv::decode::read_value(&mut Cursor::new(&raw)).unwrap()),
                raw_fields: Some(raw),
                ..inbound(None, None, Some(stored.content.clone()), &identity)
            }
        };
        let inner = CountingSink::default();

        for (len, farewell) in [
            (PEER_FIELDS_MAX_BYTES, true),
            (PEER_FIELDS_MAX_BYTES + 1, false),
        ] {
            let surface = Arc::new(RecordingSurface::default());
            let routing = PeerRouting {
                trust: &trust,
                surface: Some(surface.clone() as Arc<dyn PeerSurface>),
                inner: &inner,
            };
            let delivery = routing.deliver(fetched(fields_as_sent(len)));
            if farewell {
                assert_eq!(delivery, Delivery::Presence, "{len} bytes as sent");
                assert_eq!(surface.farewells.lock().len(), 1);
            } else {
                assert_eq!(delivery, Delivery::Delivered, "{len} bytes as sent");
                assert!(surface.farewells.lock().is_empty());
                assert_eq!(surface.delivered.lock()[0].fields, None);
            }
        }
        assert!(inner.messages.lock().is_empty());
    }

    /// Aggregate cap on the receive side: the receiver drops parts from the TAIL until the
    /// msgpack-encoded `parts` list fits `MAX_PARTS_BYTES`, counting each; the message and
    /// its `content` land. Eight text parts each at the per-part cap pass every per-part
    /// rule yet encode past the aggregate cap, so only the aggregate rule can bite.
    #[test]
    fn a_parts_list_over_the_encoded_cap_sheds_trailing_parts_and_the_sender_refuses_it() {
        let parts: Vec<RawPart> = (0..MAX_PARTS)
            .map(|n| {
                text_part(&format!(
                    "{n}{}",
                    "\u{10000}".repeat(PEER_CONTENT_MAX_CHARS - 1)
                ))
            })
            .collect();
        let emitted = PartsWire::of_emitted(&parts);
        assert!(
            parts
                .iter()
                .zip(&emitted.sizes)
                .all(
                    |(part, sizes)| part_violation(part, sizes, &PartLimits::default(), 0)
                        .is_none()
                ),
            "every part passes its own rule"
        );
        let encoded = packed_len(&encode_parts(&parts));
        assert!(encoded > MAX_PARTS_BYTES, "{encoded} must exceed the cap");

        let message = PeerMessage::new(with_parts(parts.clone()));

        assert_eq!(message.content, "hello", "the message still lands");
        assert!(!message.parts.is_empty(), "something is kept");
        assert!(message.parts.len() < MAX_PARTS, "something is dropped");
        assert_eq!(
            message.dropped_parts as usize,
            MAX_PARTS - message.parts.len(),
            "each dropped part is counted"
        );
        let kept: Vec<RawPart> = parts[..message.parts.len()].to_vec();
        let expected: Vec<Part> = kept
            .iter()
            .map(|part| match part {
                RawPart::Text { text } => Part::Text { text: text.clone() },
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(
            message.parts, expected,
            "the kept parts are the leading ones, in order"
        );
        assert!(packed_len(&encode_parts(&kept)) <= MAX_PARTS_BYTES);
        assert!(
            packed_len(&encode_parts(&parts[..message.parts.len() + 1])) > MAX_PARTS_BYTES,
            "one more part would not have fit"
        );

        let err = OutboundPeer::with_parts(
            PeerKind::Message,
            "hello",
            None,
            None,
            None,
            parts,
            &PartLimits::default(),
        )
        .unwrap_err();
        assert!(matches!(err, SendError::InvalidParts(_)), "{err:?}");
        let text = err.to_string();
        assert!(text.contains(&MAX_PARTS_BYTES.to_string()), "{text}");
        assert!(text.contains(&MAX_PARTS.to_string()), "{text}");
    }

    /// A `data` part is capped as `fields` is: 4 096 B serialised AND depth 8. The byte
    /// half is checked above; this is the depth half, on both sides.
    #[test]
    fn a_data_part_nesting_past_the_depth_cap_is_dropped_and_the_sender_refuses_it() {
        let too_deep = (0..PEER_FIELDS_MAX_DEPTH + 1).fold(
            serde_json::json!(1),
            |inner, _| serde_json::json!({ "d": inner }),
        );
        let at_depth = (0..PEER_FIELDS_MAX_DEPTH - 1).fold(
            serde_json::json!(1),
            |inner, _| serde_json::json!({ "d": inner }),
        );
        assert!(
            clean_fields(at_depth.clone()).is_ok(),
            "the control nests to the cap and is admitted"
        );

        let message = PeerMessage::new(with_parts(vec![
            RawPart::Data {
                data: too_deep.clone(),
            },
            RawPart::Data {
                data: at_depth.clone(),
            },
        ]));
        assert_eq!(message.content, "hello");
        assert_eq!(message.parts, vec![Part::Data { data: at_depth }]);
        assert_eq!(message.dropped_parts, 1);

        let err = OutboundPeer::with_parts(
            PeerKind::Message,
            "hello",
            None,
            None,
            None,
            vec![RawPart::Data { data: too_deep }],
            &PartLimits::default(),
        )
        .unwrap_err();
        assert_eq!(
            err,
            SendError::InvalidParts("data part is too large or nests too deeply")
        );
    }

    /// Hostile part names: traversal, a drive letter, NUL, non-NFC, a reserved name, an
    /// absolute path, a backslash, and a dot or empty segment. On receipt the part is
    /// dropped and counted BEFORE the inbox root exists and nothing lands in cwd; on send
    /// the same name is refused outright, so the receiver never sees it.
    #[test]
    fn every_hostile_file_name_drops_the_part_before_the_inbox_or_cwd_is_touched() {
        let names: &[&str] = &[
            "../../.bashrc",
            "C:\\x",
            "a\0b",
            "e\u{301}.txt",
            "CON.md",
            "/etc/passwd",
            "docs\\notes.md",
            "docs/./notes.md",
            "docs//notes.md",
        ];
        for name in names {
            let tmp = TempDir::new("message-negative-name");
            let safe_cwd_probe =
                !name.contains('\0') && !name.starts_with("..") && !name.starts_with('/');
            let existed_before = safe_cwd_probe && std::path::Path::new(name).exists();

            let message = PeerMessage::new_with(
                with_parts(vec![inline_file(name, b"payload".to_vec())]),
                &PartLimits::default(),
                Some(&staging(&tmp)),
            );

            assert_eq!(message.content, "hello", "{name:?}: the message lands");
            assert!(message.parts.is_empty(), "{name:?}: {:?}", message.parts);
            assert_eq!(message.dropped_parts, 1, "{name:?}");
            assert!(
                !tmp.path.join("inbox").exists(),
                "{name:?}: the inbox root was created"
            );
            if safe_cwd_probe {
                assert_eq!(
                    std::path::Path::new(name).exists(),
                    existed_before,
                    "{name:?}: cwd was touched"
                );
            }

            let err = OutboundPeer::with_parts(
                PeerKind::Message,
                "hello",
                None,
                None,
                None,
                vec![inline_file(name, b"payload".to_vec())],
                &PartLimits::default(),
            )
            .unwrap_err();
            assert_eq!(
                err,
                SendError::InvalidParts("file part name is not a wire path"),
                "{name:?}"
            );
        }
    }

    /// `ref.path` is a wire path too, since it is what the receiver will later put on a
    /// `/fetch`. Both sides apply the one grammar.
    #[test]
    fn a_reference_part_whose_ref_path_breaks_the_grammar_is_dropped_and_refused() {
        let reference = |path: &str| RawPart::File {
            name: "report.pdf".into(),
            size: 10,
            sha256: [9; 32],
            bytes: None,
            reference: Some(path.into()),
        };
        for bad in ["../secret", "/etc/passwd", "C:\\share\\x", "a\0b"] {
            let message = PeerMessage::new(with_parts(vec![reference(bad), reference("ok/a.pdf")]));
            assert_eq!(message.dropped_parts, 1, "{bad:?}");
            assert!(
                matches!(
                    message.parts.as_slice(),
                    [Part::File { reference: Some(path), staged: None, .. }] if path == "ok/a.pdf"
                ),
                "{bad:?}: {:?}",
                message.parts
            );
            let err = OutboundPeer::with_parts(
                PeerKind::Message,
                "hello",
                None,
                None,
                None,
                vec![reference(bad)],
                &PartLimits::default(),
            )
            .unwrap_err();
            assert_eq!(
                err,
                SendError::InvalidParts("file part ref is not a wire path"),
                "{bad:?}"
            );
        }
    }

    /// Per-part rules, sender half: `OutboundPeer` refuses on EVERY rule the receiver would
    /// drop a part for, not only the encoded total. One case per rule; each `Err` names the
    /// rule and nothing of the part.
    #[test]
    fn the_sender_refuses_each_part_rule_the_receiver_would_drop() {
        let limits = PartLimits {
            inline_max_bytes: 16,
        };
        let send = |parts: Vec<RawPart>, limits: &PartLimits| {
            OutboundPeer::with_parts(PeerKind::Message, "hello", None, None, None, parts, limits)
        };

        let nine = (0..MAX_PARTS + 1)
            .map(|n| text_part(&n.to_string()))
            .collect();
        assert_eq!(
            send(nine, &limits).unwrap_err(),
            SendError::InvalidParts("too many parts")
        );

        assert_eq!(
            send(
                vec![text_part(&"x".repeat(PEER_CONTENT_MAX_CHARS + 1))],
                &limits
            )
            .unwrap_err(),
            SendError::InvalidParts("text part is too long")
        );

        assert_eq!(
            send(vec![inline_file("big.bin", vec![1; 17])], &limits).unwrap_err(),
            SendError::InvalidParts("file part is over the inline cap")
        );

        let wide = PartLimits {
            inline_max_bytes: MAX_INLINE_FILE_TOTAL,
        };
        let half = usize::try_from(MAX_INLINE_FILE_TOTAL / 2 + 1).unwrap();
        assert_eq!(
            send(
                vec![
                    inline_file("a.bin", vec![1; half]),
                    inline_file("b.bin", vec![2; half])
                ],
                &wide
            )
            .unwrap_err(),
            SendError::InvalidParts("file parts are over the per-message inline total")
        );

        let RawPart::File {
            name, size, bytes, ..
        } = inline_file("a.bin", b"hello".to_vec())
        else {
            unreachable!()
        };
        let err = send(
            vec![RawPart::File {
                name,
                size,
                sha256: [0; 32],
                bytes,
                reference: None,
            }],
            &limits,
        )
        .unwrap_err();
        assert_eq!(err, SendError::InvalidParts(SHA256_MISMATCH));
        assert!(!err.to_string().contains("a.bin"), "{err}");

        let wide_data = serde_json::json!({ "k": "x".repeat(PEER_FIELDS_MAX_BYTES) });
        assert_eq!(
            send(vec![RawPart::Data { data: wide_data }], &limits).unwrap_err(),
            SendError::InvalidParts(DATA_PART_RULE)
        );
        let too_deep = (0..PEER_FIELDS_MAX_DEPTH + 1).fold(
            serde_json::json!(1),
            |inner, _| serde_json::json!({ "n": inner }),
        );
        assert_eq!(
            send(vec![RawPart::Data { data: too_deep }], &limits).unwrap_err(),
            SendError::InvalidParts(DATA_PART_RULE)
        );

        for blank in ["", "   ", "\u{1b}[2J", "\u{200B}"] {
            assert_eq!(
                send(vec![text_part(blank)], &limits).unwrap_err(),
                SendError::InvalidParts("text part is blank"),
                "{blank:?}"
            );
        }

        let over_encoded = (0..MAX_PARTS)
            .map(|n| {
                text_part(&format!(
                    "{n}{}",
                    "\u{10000}".repeat(PEER_CONTENT_MAX_CHARS - 1)
                ))
            })
            .collect();
        assert_eq!(
            send(over_encoded, &limits).unwrap_err(),
            SendError::InvalidParts("parts are too large once encoded")
        );

        // The positive control: the same shapes inside every cap are accepted, stored as
        // the receiver would keep them.
        let ok = send(
            vec![
                text_part("  fits\u{1b}[2J "),
                inline_file("a.bin", vec![1; 16]),
                RawPart::Data {
                    data: serde_json::json!({ "n": 1, " k\u{200B}": "\u{1b}[31mred " }),
                },
            ],
            &limits,
        )
        .unwrap();
        assert_eq!(ok.parts[0], text_part("fits"));
        assert_eq!(
            ok.parts[2],
            RawPart::Data {
                data: serde_json::json!({ "n": 1, "k": "red" })
            }
        );
        assert_eq!(ok.parts.len(), 3);
    }

    /// Round trip at working sizes: text, `data` (a map and a bare JSON null), an
    /// inline file and a reference file go through both routes as the same `RawPart`s and
    /// re-encode byte-for-byte.
    #[test]
    fn every_part_shape_round_trips_on_both_routes_byte_for_byte() {
        let parts = vec![
            text_part("first"),
            RawPart::Data {
                data: serde_json::json!({ "n": [1, 2.5, "s", null], "neg": -3 }),
            },
            RawPart::Data {
                data: serde_json::Value::Null,
            },
            inline_file("docs/notes.md", b"# notes\n".to_vec()),
            RawPart::File {
                name: "report.pdf".into(),
                size: 1 << 20,
                sha256: [0xEE; 32],
                bytes: None,
                reference: Some("shared/2024/report.pdf".into()),
            },
        ];
        let out = OutboundPeer::with_parts(
            PeerKind::Message,
            "hello",
            None,
            None,
            None,
            parts.clone(),
            &PartLimits::default(),
        )
        .unwrap();
        let ts = 1_700_000_000.5;

        let body = to_request_body(&out, ts);
        let decoded = from_request_body(&round_trip(&body)).unwrap();
        assert_eq!(decoded.parts, parts);
        assert_eq!(decoded.dropped_parts, 0);
        let rebuilt = OutboundPeer {
            parts: decoded.parts,
            ..out.clone()
        };
        assert_eq!(pack(&to_request_body(&rebuilt, ts)), pack(&body));

        let origin = OriginName([7u8; NAME_HASH_LEN]);
        let stored = peer_lxmf_message(&out, &origin);
        let PeerLxmf::Peer(peer) = decode_peer_lxmf(&inbound(
            Some(round_trip(stored.fields.as_ref().unwrap())),
            stored.title.clone(),
            Some(stored.content.clone()),
            &hash_of("signer"),
        )) else {
            panic!("a peer message");
        };
        assert_eq!(peer.parts, parts);
        assert_eq!(peer.dropped_parts, 0);
        let rebuilt = OutboundPeer {
            parts: peer.parts,
            ..out
        };
        assert_eq!(
            pack(
                peer_lxmf_message(&rebuilt, &origin)
                    .fields
                    .as_ref()
                    .unwrap()
            ),
            pack(stored.fields.as_ref().unwrap())
        );
    }

    /// The sender normalises `text` and `data` parts BEFORE applying the caps, so a
    /// message whose parts are over the char, fields and encoded-size caps only by
    /// invisibles the receiver strips anyway is accepted, and what the sender puts on the
    /// wire is a fixed point for the receiver on both routes: nothing dropped, every part
    /// kept as sent.
    #[test]
    fn parts_over_a_cap_only_by_invisibles_are_accepted_and_kept_by_the_receiver() {
        let clean_text = "x".repeat(PEER_CONTENT_MAX_CHARS);
        let padded_text = format!("{clean_text}{}", "\u{1b}[2J".repeat(4_000));
        let clean_value = "x".repeat(PEER_FIELDS_MAX_BYTES - 64);
        let padded_value = format!("{clean_value}{}", "\u{200B}".repeat(PEER_FIELDS_MAX_BYTES));

        let mut parts: Vec<RawPart> = (0..MAX_PARTS - 1)
            .map(|_| text_part(&padded_text))
            .collect();
        parts.push(RawPart::Data {
            data: serde_json::json!({ "k": padded_value }),
        });
        assert!(
            padded_text.chars().count() > PEER_CONTENT_MAX_CHARS
                && padded_text.len() * (MAX_PARTS - 1) > MAX_PARTS_BYTES
                && padded_value.len() > PEER_FIELDS_MAX_BYTES,
            "raw, every cap is exceeded"
        );

        let out = OutboundPeer::with_parts(
            PeerKind::Message,
            "hello",
            None,
            None,
            None,
            parts,
            &PartLimits::default(),
        )
        .expect("over the caps only by invisibles");
        assert_eq!(out.parts.len(), MAX_PARTS);
        assert_eq!(out.parts[0], text_part(&clean_text));
        assert_eq!(
            out.parts[MAX_PARTS - 1],
            RawPart::Data {
                data: serde_json::json!({ "k": clean_value })
            }
        );

        let body = to_request_body(&out, 1.0);
        let decoded = from_request_body(&round_trip(&body)).unwrap();
        assert_eq!(decoded.dropped_parts, 0);
        assert_eq!(decoded.parts, out.parts);
        let message = PeerMessage::new(RawPeerMessage {
            parts: decoded.parts,
            ..raw(&decoded.content)
        });
        assert_eq!(message.dropped_parts, 0, "{:?}", message.parts.len());
        assert_eq!(message.parts.len(), MAX_PARTS);
        assert_eq!(
            message.parts[0],
            Part::Text {
                text: clean_text.clone()
            }
        );
        assert_eq!(
            message.parts[MAX_PARTS - 1],
            Part::Data {
                data: serde_json::json!({ "k": clean_value })
            }
        );

        let origin = OriginName([7u8; NAME_HASH_LEN]);
        let stored = peer_lxmf_message(&out, &origin);
        let PeerLxmf::Peer(peer) = decode_peer_lxmf(&inbound(
            Some(round_trip(stored.fields.as_ref().unwrap())),
            stored.title.clone(),
            Some(stored.content.clone()),
            &hash_of("signer"),
        )) else {
            panic!("a peer message");
        };
        assert_eq!(peer.dropped_parts, 0);
        assert_eq!(peer.parts, out.parts);
        let landed = PeerMessage::new(RawPeerMessage {
            parts: peer.parts,
            ..raw(&peer.content)
        });
        assert_eq!(landed.dropped_parts, 0);
        assert_eq!(landed.parts, message.parts);
    }

    /// The staging path is keyed by the sending peer, so two peers sending a file under
    /// the same name each get their own copy under their own `<peer-dest32>` directory,
    /// neither suffixed and neither overwriting the other.
    #[test]
    fn two_peers_sending_the_same_file_name_land_in_separate_directories() {
        let tmp = TempDir::new("message-two-peers");
        let inbox = staging(&tmp);
        let mut from_a = with_parts(vec![inline_file("docs/a.md", b"from a".to_vec())]);
        from_a.source_destination = hash_of("alpha-peer");
        let mut from_b = with_parts(vec![inline_file("docs/a.md", b"from b".to_vec())]);
        from_b.source_destination = hash_of("bravo-peer");

        let a = PeerMessage::new_with(from_a, &PartLimits::default(), Some(&inbox));
        let b = PeerMessage::new_with(from_b, &PartLimits::default(), Some(&inbox));

        assert_eq!((a.dropped_parts, b.dropped_parts), (0, 0));
        let staged_of = |message: &PeerMessage| match message.parts.as_slice() {
            [
                Part::File {
                    staged: Some(path), ..
                },
            ] => path.clone(),
            other => panic!("{other:?}"),
        };
        let (path_a, path_b) = (staged_of(&a), staged_of(&b));
        let root = dunce::canonicalize(tmp.path.join("inbox")).unwrap();
        assert_eq!(
            path_a,
            root.join(hash_of("alpha-peer")).join("docs").join("a.md")
        );
        assert_eq!(
            path_b,
            root.join(hash_of("bravo-peer")).join("docs").join("a.md")
        );
        assert_eq!(std::fs::read(&path_a).unwrap(), b"from a");
        assert_eq!(std::fs::read(&path_b).unwrap(), b"from b");
    }

    /// Staging collision rule (hard-link publish, never overwrite): a second message
    /// from the same peer under a taken name lands beside the first as
    /// `<stem>-<sha8><ext>`; when that sibling name is also taken by other bytes the part
    /// is dropped and counted, the message still lands with its content and neither file
    /// on disk changes.
    #[test]
    fn a_colliding_file_part_is_dropped_and_counted_while_the_message_and_earlier_files_stay() {
        let tmp = TempDir::new("message-collision");
        let inbox = staging(&tmp);
        let limits = PartLimits::default();
        let b_sha: [u8; 32] = Sha256::digest(b"bytes b").into();
        let suffixed = format!("a-{}.md", hex_lower(&b_sha[..4]));

        let first = PeerMessage::new_with(
            with_parts(vec![inline_file("a.md", b"bytes a".to_vec())]),
            &limits,
            Some(&inbox),
        );
        let second = PeerMessage::new_with(
            with_parts(vec![inline_file("a.md", b"bytes b".to_vec())]),
            &limits,
            Some(&inbox),
        );
        let squatter = PeerMessage::new_with(
            with_parts(vec![inline_file(&suffixed, b"bytes c".to_vec())]),
            &limits,
            Some(&inbox),
        );
        let third = PeerMessage::new_with(
            RawPeerMessage {
                message_id: "id-3".to_string(),
                ..with_parts(vec![inline_file("a.md", b"bytes b".to_vec())])
            },
            &limits,
            Some(&inbox),
        );

        let staged_of = |message: &PeerMessage| match message.parts.as_slice() {
            [
                Part::File {
                    staged: Some(path), ..
                },
            ] => path.clone(),
            other => panic!("{other:?}"),
        };
        let path_a = staged_of(&first);
        let path_b = staged_of(&second);
        assert_eq!(
            path_b,
            path_a.with_file_name(&suffixed),
            "{}",
            path_b.display()
        );
        assert_eq!(std::fs::read(&path_b).unwrap(), b"bytes b");
        // The squatter's name is the suffixed slot a later "bytes c" would otherwise take
        // beside `a.md`; its own staging reuses the existing identical path only when the
        // bytes match, which they do not here, so it lands under its own hash suffix.
        let path_c = staged_of(&squatter);
        assert_ne!(path_c, path_b);
        assert_eq!(std::fs::read(&path_c).unwrap(), b"bytes c");
        // Identical bytes under a taken name reuse the earlier path with no new file.
        assert_eq!(staged_of(&third), path_b);
        assert_eq!(third.dropped_parts, 0);

        // Now a genuine collision: both `a.md` and its `-<sha8>` sibling hold other bytes.
        let d_sha: [u8; 32] = Sha256::digest(b"bytes d").into();
        let d_suffixed = format!("a-{}.md", hex_lower(&d_sha[..4]));
        let blocker = PeerMessage::new_with(
            with_parts(vec![inline_file(&d_suffixed, b"blocker".to_vec())]),
            &limits,
            Some(&inbox),
        );
        assert_eq!(blocker.dropped_parts, 0);
        let collided = PeerMessage::new_with(
            RawPeerMessage {
                message_id: "id-5".to_string(),
                ..with_parts(vec![inline_file("a.md", b"bytes d".to_vec())])
            },
            &limits,
            Some(&inbox),
        );
        assert_eq!(collided.content, "hello");
        assert_eq!(collided.message_id, "id-5");
        assert!(collided.parts.is_empty(), "{:?}", collided.parts);
        assert_eq!(collided.dropped_parts, 1);
        assert_eq!(std::fs::read(&path_a).unwrap(), b"bytes a");
        assert_eq!(
            std::fs::read(path_a.with_file_name(&d_suffixed)).unwrap(),
            b"blocker"
        );
        let mut names: Vec<_> = std::fs::read_dir(path_a.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert!(
            names.iter().all(|name| !name.starts_with(".tmp-")),
            "{names:?}"
        );
        assert_eq!(names.len(), 4, "{names:?}");
    }

    /// A bulletin to two trusted, reachable peers, one of which (Bea) has trusted this
    /// instance and one of which (Cee) only knows its identity: Bea's copy is delivered,
    /// Cee's is the peer's own refusal, which the report keeps as such rather than as a
    /// transport failure or a wire-code refusal, and the tally counts it refused.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_broadcast_reports_a_peer_that_has_not_trusted_this_instance_by_its_own_refusal() {
        use crate::config::mesh_config::MeshInterface;
        use crate::mesh::MeshSlot;
        use crate::mesh::test_support::{PeerStub, started_runtime_on_with};
        use crate::mesh::trust::TrustOptions;
        use rns_transport::iface::tcp_server::TcpServer;

        let bea = PeerStub::listen(
            "message-broadcast-refusal-bea",
            TcpServer::DEFAULT_CLIENT_MTU,
        )
        .await;
        let cee = PeerStub::listen(
            "message-broadcast-refusal-cee",
            TcpServer::DEFAULT_CLIENT_MTU,
        )
        .await;
        let started = started_runtime_on_with("message-broadcast-refusal", bea.port(), |config| {
            config.interfaces.push(MeshInterface::Private {
                host: "127.0.0.1".to_string(),
                port: cee.port(),
            });
        })
        .await;
        let runtime = started.runtime.clone();
        let slot = Arc::new(MeshSlot::default());
        slot.install(runtime.clone()).unwrap();
        let own = runtime.current_destination_hash();
        bea.trust(&own, runtime.fingerprint());
        cee.know_identity(runtime.fingerprint());
        let peers = runtime.peers();
        for (stub, name) in [(&bea, "Bea"), (&cee, "Cee")] {
            stub.announce(Some(name)).await;
            let destination = stub.destination_hex();
            stub.wait_to_be_filed(&peers, &destination).await;
            runtime
                .trust()
                .trust_destination(
                    slot.as_ref(),
                    &destination,
                    TrustOptions::default(),
                    SystemTime::now(),
                )
                .unwrap();
            stub.wait_until_reachable(&runtime).await;
        }
        let bulletin =
            OutboundPeer::new(PeerKind::Bulletin, "to everyone", None, None, None).unwrap();

        let outcome = runtime.broadcast(&bulletin).await.unwrap();

        let mut expected = vec![
            RecipientReport {
                destination: bea.destination_hex(),
                display_name: Some("Bea".to_string()),
                outcome: RecipientOutcome::Delivered,
            },
            RecipientReport {
                destination: cee.destination_hex(),
                display_name: Some("Cee".to_string()),
                outcome: RecipientOutcome::NotTrustedByPeer(PeerDecline::refused(
                    &cee.destination_hex(),
                    Some(&format!(
                        "{} / {}",
                        short(&cee.identity_hex()),
                        short(&cee.destination_hex())
                    )),
                    own,
                )),
            },
        ];
        expected.sort_by(|a, b| a.destination.cmp(&b.destination));
        assert_eq!(outcome.recipients, expected);
        let tally = outcome.tally();
        assert_eq!(
            (tally.delivered, tally.refused, tally.unreachable),
            (1, 1, 0)
        );
        assert_eq!(bea.seen().len(), 1);
        assert!(cee.seen().is_empty(), "{:?}", cee.seen());
        assert!(slot.stop().await.unwrap());
        bea.stop().await;
        cee.stop().await;
    }

    /// Files a peer row at `destination` under `identity`, with no key and no path.
    #[cfg(unix)]
    fn file_peer(runtime: &MeshRuntime, destination: &str, identity: &str) {
        use crate::mesh::peers::PeerSighting;

        runtime.peers().observe(
            PeerSighting {
                destination_hash: destination.to_string(),
                identity_hash: identity.to_string(),
                name_hash: hex_lower(&[7u8; NAME_HASH_LEN]),
                public_key: None,
                display_name: None,
                protocol_version: 1,
                hops: 1,
            },
            SystemTime::now(),
        );
    }

    /// Says `destination` left, at a time later than anything the row has heard.
    #[cfg(unix)]
    fn mark_peer_left(runtime: &MeshRuntime, destination: &str) {
        use crate::mesh::peers::{FarewellTime, LeftMark};

        assert_eq!(
            runtime.peers().mark_left(
                destination,
                FarewellTime::Arrived(SystemTime::now() + Duration::from_secs(60))
            ),
            LeftMark::Marked
        );
    }

    /// Four pathless peers in destination order, under identities trusted or not before
    /// any row is filed: one trusted that said it left, one trusted, one untrusted, and
    /// one whose identity is trusted for every destination but whose destination is not
    /// a hash. Returns the left and the trusted peer's destinations once the card
    /// cadence has handled the grant, since it judges the grantee's rows off-thread and
    /// would otherwise land in a caller's `authorize_count` window.
    #[cfg(unix)]
    async fn file_audience_fixture(
        runtime: &MeshRuntime,
        slot: &crate::mesh::MeshSlot,
    ) -> (String, String) {
        use crate::mesh::test_support::wait_until;
        use crate::mesh::trust::TrustOptions;

        let trusted_identity = hex_lower(&[0x51; 16]);
        runtime
            .trust()
            .trust_identity(
                slot,
                &trusted_identity,
                TrustOptions::default(),
                SystemTime::now(),
            )
            .unwrap();
        let left = hex_lower(&[0xa1; 16]);
        let trusted = hex_lower(&[0xb2; 16]);
        file_peer(runtime, &left, &trusted_identity);
        file_peer(runtime, &trusted, &trusted_identity);
        file_peer(runtime, &hex_lower(&[0xc3; 16]), &hex_lower(&[0x52; 16]));
        file_peer(runtime, "not-a-destination-hash", &trusted_identity);
        mark_peer_left(runtime, &left);
        wait_until("the card cadence to handle the grant", || {
            !runtime.card_cadence().fetch_running(&trusted)
        })
        .await;
        (left, trusted)
    }

    /// The trusted peers are judged one listed peer at a time, in listing order, and
    /// come back with their parsed hashes; an untrusted peer and one whose destination
    /// does not parse are left out. With `exclude_left` a peer that said it left is
    /// skipped before the trust list is asked about it.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn trusted_peers_judges_each_peer_in_order_and_skips_a_left_one_unjudged() {
        use crate::mesh::MeshSlot;
        use crate::mesh::test_support::started_runtime;

        let started = started_runtime("message-trusted-peers").await;
        let runtime = started.runtime.clone();
        let slot = Arc::new(MeshSlot::default());
        slot.install(runtime.clone()).unwrap();
        let (left, trusted) = file_audience_fixture(&runtime, &slot).await;
        let trust = runtime.trust();

        let before = trust.authorize_count();
        let mut lazy = runtime.trusted_peers(false);
        let first = lazy.next().map(|(peer, _)| peer.destination_hash);
        assert_eq!(first.as_deref(), Some(left.as_str()));
        assert_eq!(
            trust.authorize_count() - before,
            1,
            "only the first peer is judged before it is yielded"
        );
        drop(lazy);

        let before = trust.authorize_count();
        let everyone: Vec<(String, String)> = runtime
            .trusted_peers(false)
            .map(|(peer, hash)| (peer.destination_hash, hash.to_hex_string()))
            .collect();
        assert_eq!(
            everyone,
            [
                (left.clone(), left.clone()),
                (trusted.clone(), trusted.clone())
            ]
        );
        assert_eq!(trust.authorize_count() - before, 4);

        let before = trust.authorize_count();
        let staying: Vec<String> = runtime
            .trusted_peers(true)
            .map(|(peer, _)| peer.destination_hash)
            .collect();
        assert_eq!(staying, [trusted]);
        assert_eq!(
            trust.authorize_count() - before,
            3,
            "the peer that left is never judged"
        );

        assert!(slot.stop().await.unwrap());
        started.relay_handle.abort();
    }

    /// A farewell asks the trust list about every listed peer that has not said it
    /// left, once each, and about the one that left not at all; only the trusted peer
    /// with a parseable destination is in its audience.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_farewell_judges_only_the_peers_that_have_not_left() {
        use crate::mesh::MeshSlot;
        use crate::mesh::test_support::started_runtime;

        let started = started_runtime("message-farewell-judged").await;
        let runtime = started.runtime.clone();
        let slot = Arc::new(MeshSlot::default());
        slot.install(runtime.clone()).unwrap();
        file_audience_fixture(&runtime, &slot).await;
        let trust = runtime.trust();
        let before = trust.authorize_count();

        let outcome = runtime.send_farewell().await;

        assert_eq!(outcome.audience, 1, "{outcome:?}");
        assert_eq!(
            trust.authorize_count() - before,
            3,
            "TrustStore::authorize calls during the farewell"
        );
        assert!(slot.stop().await.unwrap());
        started.relay_handle.abort();
    }

    /// A bulletin goes to every trusted peer this node holds a path to, in listing
    /// order, one that said it left included; a reachable untrusted peer and a trusted
    /// identity's row whose destination does not parse are not in its audience.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_bulletin_audience_is_the_reachable_trusted_peers_in_listing_order() {
        use crate::config::mesh_config::MeshInterface;
        use crate::mesh::MeshSlot;
        use crate::mesh::test_support::{PeerStub, started_runtime_on_with};
        use crate::mesh::trust::TrustOptions;
        use rns_transport::iface::tcp_server::TcpServer;

        let mut stubs = Vec::new();
        for tag in ["bea", "cee", "dee"] {
            stubs.push(
                PeerStub::listen(
                    &format!("message-bulletin-audience-{tag}"),
                    TcpServer::DEFAULT_CLIENT_MTU,
                )
                .await,
            );
        }
        let started =
            started_runtime_on_with("message-bulletin-audience", stubs[0].port(), |config| {
                for stub in &stubs[1..] {
                    config.interfaces.push(MeshInterface::Private {
                        host: "127.0.0.1".to_string(),
                        port: stub.port(),
                    });
                }
            })
            .await;
        let runtime = started.runtime.clone();
        let slot = Arc::new(MeshSlot::default());
        slot.install(runtime.clone()).unwrap();
        let trust = runtime.trust();
        let trusted_identity = hex_lower(&[0x53; 16]);
        trust
            .trust_identity(
                slot.as_ref(),
                &trusted_identity,
                TrustOptions::default(),
                SystemTime::now(),
            )
            .unwrap();
        let peers = runtime.peers();
        for (index, stub) in stubs.iter().enumerate() {
            stub.announce(None).await;
            let destination = stub.destination_hex();
            stub.wait_to_be_filed(&peers, &destination).await;
            if index < 2 {
                trust
                    .trust_destination(
                        slot.as_ref(),
                        &destination,
                        TrustOptions::default(),
                        SystemTime::now(),
                    )
                    .unwrap();
            }
            stub.wait_until_reachable(&runtime).await;
        }
        file_peer(&runtime, "not-a-destination-hash", &trusted_identity);
        let (bea, cee) = (stubs[0].destination_hex(), stubs[1].destination_hex());
        mark_peer_left(&runtime, &bea);
        let mut expected = vec![bea, cee];
        expected.sort();

        let audience: Vec<String> = runtime
            .bulletin_audience()
            .await
            .expect("the node is running")
            .into_iter()
            .map(|peer| peer.destination_hash)
            .collect();

        assert_eq!(audience, expected);
        assert!(slot.stop().await.unwrap());
        for stub in stubs {
            stub.stop().await;
        }
    }
}
