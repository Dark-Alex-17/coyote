use crate::artifacts::{ArtifactId, Kind, clean_title};
use crate::config::mesh_config::{DEFAULT_INLINE_MAX_BYTES, MAX_INLINE_FILE_TOTAL};
use crate::mesh::artifact_wire::ArtifactSummary;
use crate::mesh::inbox::InboxStaging;
use crate::mesh::lxmf_typed::{Typed, decode_typed, typed_message};
use crate::mesh::message::send::SendError;
use crate::mesh::message::{INBOX_FULL_TEXT_POINTER, PEER_LINE_MAX_CHARS};
use crate::mesh::notify::NoticeText;
use crate::mesh::people::WHO_MAX_CHARS;
use crate::mesh::propagation::OutboundMessage;
use crate::mesh::propagation_fetch::InboundMessage;
use crate::mesh::request::{NAME_HASH_LEN, OriginName, redact_hashes, short};
use crate::mesh::wire::{Dupes, MapReader};
use crate::mesh::wire_extent::{array_items, header_len, map_get, map_get_uint};
use crate::mesh::wire_path::WirePath;
use crate::mesh::{CappedText, capped_peer_text, display_text, display_text_cut, hex_lower};

use lxmf_core::constants::FIELD_CUSTOM_DATA;
use rmpv::Value;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::fmt;
use std::path::PathBuf;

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
pub(super) const SHA256_MISMATCH: &str = "file part sha256 does not match its bytes";
pub(super) const DATA_PART_RULE: &str = "data part is too large or nests too deeply";
pub(super) const REPLY_WITHOUT_IN_REPLY_TO: &str = "in_reply_to is missing on a reply";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PeerKind {
    Message,
    Ask,
    Reply,
    Bulletin,
    /// Work assigned to a worker; decoded only where `DecodeOptions::accept_tasks` is set.
    Task,
}

impl PeerKind {
    pub(super) const ALL: [PeerKind; 5] = [
        PeerKind::Message,
        PeerKind::Ask,
        PeerKind::Reply,
        PeerKind::Bulletin,
        PeerKind::Task,
    ];

    pub(super) fn wire_name(self) -> &'static str {
        match self {
            Self::Message => "message",
            Self::Ask => "ask",
            Self::Reply => "reply",
            Self::Bulletin => "bulletin",
            Self::Task => "task",
        }
    }

    pub(super) fn from_wire_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.wire_name() == name)
    }

    pub(crate) fn verb(self) -> &'static str {
        match self {
            Self::Message => "says",
            Self::Ask => "asks",
            Self::Reply => "replies",
            Self::Bulletin => "announces",
            Self::Task => "assigns",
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
    /// A worker took the task on; its result follows in a later reply.
    Accepted,
    Failed,
}

impl Disposition {
    pub(super) const ALL: [Disposition; 6] = [
        Disposition::Answered,
        Disposition::Escalated,
        Disposition::Refused,
        Disposition::BudgetExhausted,
        Disposition::Accepted,
        Disposition::Failed,
    ];

    pub(crate) fn wire_name(self) -> &'static str {
        match self {
            Self::Answered => "answered",
            Self::Escalated => "escalated",
            Self::Refused => "refused",
            Self::BudgetExhausted => "budget_exhausted",
            Self::Accepted => "accepted",
            Self::Failed => "failed",
        }
    }

    pub(super) fn from_wire_name(name: &str) -> Option<Self> {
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
    /// An artifact the sender lends this receiver, named by id; its files are fetched over
    /// `/artifact`, never carried here.
    Artifact {
        id: ArtifactId,
        title: String,
        kind: Kind,
        version: u32,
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
    /// No `PENDING_RECORD_VERSION` or `INBOUND_RECORD_VERSION` bump came with this variant:
    /// every line written before it still loads, and an older reader refuses a line that
    /// holds one, since unknown variants are rejected, so a downgrade refuses that record
    /// rather than misreading it. This is the trade-off `PendingRecord::sent_by` makes.
    Artifact {
        id: ArtifactId,
        /// Passed `clean_title` when decoded, so it is shown as it is.
        title: String,
        kind: Kind,
        version: u32,
    },
}

/// One message as it lands, LXMF-shaped: who sent it, where it arrived, the words and the
/// routing. Every peer-supplied string has been capped and sanitised by `new`, so a
/// consumer may show or store any field as it is. Serde serves two readers: the pending
/// store, where a reply waits on disk inside a `PendingRecord` (a layout change bumps
/// `PENDING_RECORD_VERSION`), and `EnvelopePayload::Peer`, whose JSON `agent__check_inbox`
/// hands the model. Neither is the mesh wire.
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
    /// `content` was cut at `PEER_CONTENT_MAX_CHARS`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub content_truncated: bool,
    /// The content's bytes were not UTF-8, so `content` holds U+FFFD in their place.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub content_lossy: bool,
}

/// `PeerMessage` before sanitising: what a codec read off the wire.
pub(crate) struct RawPeerMessage {
    pub source_identity: String,
    pub source_destination: String,
    pub destination: String,
    pub title: Option<String>,
    pub content: String,
    /// The content's bytes were not UTF-8, so `content` holds U+FFFD in their place.
    pub content_lossy: bool,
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
pub(super) struct Arrival {
    pub(super) source_identity: String,
    pub(super) source_destination: String,
    pub(super) destination: String,
    /// `None` reads as `ABSENT_CLOCK`.
    pub(super) sent_at: Option<f64>,
    pub(super) via: PeerVia,
}

/// What either decoder read from the body, minus the route's own keys.
pub(super) struct DecodedBody {
    kind: PeerKind,
    id: String,
    in_reply_to: Option<String>,
    title: Option<String>,
    content: String,
    content_lossy: bool,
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
            content_lossy,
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
            content_lossy,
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
            content_lossy,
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
            content_lossy,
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
    pub(super) fn arrived(arrival: Arrival, body: DecodedBody) -> Self {
        Self {
            source_identity: arrival.source_identity,
            source_destination: arrival.source_destination,
            destination: arrival.destination,
            title: body.title,
            content: body.content,
            content_lossy: body.content_lossy,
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
        let (content, content_truncated) = display_text_cut(&raw.content, PEER_CONTENT_MAX_CHARS);
        Self {
            source_identity: raw.source_identity,
            source_destination: raw.source_destination,
            destination: raw.destination,
            title: raw
                .title
                .as_deref()
                .and_then(|title| display_text(title, PEER_TITLE_MAX_CHARS)),
            content: content.unwrap_or_default(),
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
            content_truncated,
            content_lossy: raw.content_lossy,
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
    /// on after the summary still names `.mesh inbox` once and last. A cut line carries
    /// the whole words, with no pointer, as its full form.
    pub(crate) fn summary_line_with_tail(
        &self,
        display_name: Option<&str>,
        tail: &str,
    ) -> NoticeText {
        let who = match display_name.and_then(|name| display_text(name, WHO_MAX_CHARS)) {
            Some(name) => NoticeText::default().peer(name),
            None => NoticeText::default().frame(short(&self.source_destination)),
        };
        let line = |words: String, pointer: &str| {
            who.clone()
                .frame(format!(" {}: ", self.kind.verb()))
                .peer(words)
                .frame(format!("{tail}{pointer}"))
        };
        let words = self.capped_words(PEER_LINE_MAX_CHARS);
        if !words.cut {
            return line(words.text, "");
        }
        line(words.text, &format!(" {INBOX_FULL_TEXT_POINTER}"))
            .with_full(line(self.capped_words(usize::MAX).text, ""))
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
            content_lossy: false,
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
pub(super) fn clean_fields(fields: serde_json::Value) -> Result<serde_json::Value, &'static str> {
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

pub(super) fn rmpv_from_json(value: &serde_json::Value) -> Value {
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
pub(super) fn encoded(value: &Value) -> Vec<u8> {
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
                    RawPart::Artifact {
                        id,
                        title,
                        kind,
                        version,
                    } => vec![
                        (Value::from("type"), Value::from("artifact")),
                        (Value::from("id"), Value::from(id.as_str())),
                        (Value::from("title"), Value::from(title.as_str())),
                        (Value::from("kind"), Value::from(kind.as_str())),
                        (Value::from("version"), Value::from(*version)),
                    ],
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
        "artifact" => decode_artifact_part(part),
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

fn decode_artifact_part(part: MapReader<'_>) -> Option<RawPart> {
    let ArtifactSummary {
        id,
        title,
        kind,
        version,
    } = ArtifactSummary::read(part)?;
    Some(RawPart::Artifact {
        id,
        title,
        kind,
        version,
    })
}

/// The rule `part` breaks, if any, given its extents as sent and the inline bytes
/// already admitted before it. The sender refuses on the first rule; the receiver drops
/// the part and keeps the message. The text names the rule and nothing of the part, so it
/// can be logged.
pub(super) fn part_violation(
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
        RawPart::Artifact { version, .. } => {
            (*version == 0).then_some("artifact part version must be 1 or more")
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
        RawPart::Artifact {
            id,
            title,
            kind,
            version,
        } => RawPart::Artifact {
            id,
            title: clean_title(&title).map_err(
                |_| "artifact part title is empty, too long or holds control characters",
            )?,
            kind,
            version,
        },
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
        RawPart::Artifact {
            id,
            title,
            kind,
            version,
        } => Some(Part::Artifact {
            id,
            title,
            kind,
            version,
        }),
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
    /// The content's bytes were not UTF-8, so `content` holds U+FFFD in their place.
    pub content_lossy: bool,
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

/// What a receiving node is willing to decode beyond the v1 vocabulary. The default is
/// v1: a `task` reads as an unknown kind.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct DecodeOptions {
    pub accept_tasks: bool,
}

fn kind_of(body: MapReader<'_>, options: DecodeOptions) -> Option<PeerKind> {
    body.str_lossy("kind")
        .and_then(Result::ok)
        .and_then(|name| PeerKind::from_wire_name(&name))
        .filter(|kind| *kind != PeerKind::Task || options.accept_tasks)
}

/// A plain message asking a worker to stop the task it answers: `in_reply_to` names the
/// task and `fields.work.cancel` is JSON `true`, nothing looser.
pub(crate) fn is_cancel_notice(
    kind: PeerKind,
    in_reply_to: Option<&str>,
    fields: Option<&serde_json::Value>,
) -> bool {
    kind == PeerKind::Message
        && in_reply_to.is_some()
        && fields.and_then(|fields| fields.get("work")?.get("cancel"))
            == Some(&serde_json::Value::Bool(true))
}

/// The keys both decoders judge alike: kind, id and in_reply_to.
struct DecodedCore {
    kind: PeerKind,
    id: String,
    in_reply_to: Option<String>,
}

/// Why `DecodedCore::decode` refused a body; each route words it in its own text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CoreRefusal {
    Kind,
    /// Absent, not text, or empty.
    IdMissing,
    /// Too long or outside the id alphabet.
    IdInvalid,
    InReplyTo,
    ReplyWithoutInReplyTo,
}

impl CoreRefusal {
    /// The refusal for a kind that is absent or not one this node decodes, a `task` on a
    /// node without a work inbox included.
    pub(crate) fn unknown_kind() -> Self {
        Self::Kind
    }
}

impl DecodedCore {
    /// Judges kind, then id, then in_reply_to, then that a reply names one, stopping at
    /// the first failure. A bulletin's or a task's in_reply_to is dropped only once it
    /// has passed.
    fn decode(body: MapReader<'_>, options: DecodeOptions) -> Result<Self, CoreRefusal> {
        let kind = kind_of(body, options).ok_or_else(CoreRefusal::unknown_kind)?;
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
            in_reply_to: in_reply_to
                .filter(|_| !matches!(kind, PeerKind::Bulletin | PeerKind::Task)),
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
    from_received_body_with(received, DecodeOptions::default())
}

/// `from_received_body` with the kinds `options` lets through beyond v1.
pub(crate) fn from_received_body_with(
    received: &ReceivedBody<'_>,
    options: DecodeOptions,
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
    } = DecodedCore::decode(body, options).map_err(|refusal| match refusal {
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
    let content_lossy = matches!(
        body.get("content"),
        Some(Value::String(text)) if text.as_str().is_none()
    );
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
            content_lossy,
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
    /// The content's bytes were not UTF-8, so `content` holds U+FFFD in their place.
    pub content_lossy: bool,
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
    decode_received_peer_lxmf_with(message, DecodeOptions::default())
}

/// `decode_received_peer_lxmf` with the kinds `options` lets through beyond v1.
pub(crate) fn decode_received_peer_lxmf_with(
    message: &InboundMessage,
    options: DecodeOptions,
) -> (PeerLxmf, WireSizes) {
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
    } = match DecodedCore::decode(data, options) {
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
        content_lossy: message
            .content
            .as_deref()
            .is_some_and(|bytes| std::str::from_utf8(bytes).is_err()),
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
