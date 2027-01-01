//! Vectors run against this crate's codecs: announce application data,
//! propagation node announces, the status card, the message body, the knock body, the LXMF
//! forms of both, the parts, disposition and thread of a message, the canonical text forms,
//! the destination derivations, the trust verdict and the code-point registry.
//!
//! Every row carries a descriptive name and the receiver action expected of it.
//! A row written faithfully from the spec that the code does not honour is
//! kept as written and flagged with `known_divergence`; the executor prints such a row
//! instead of asserting it, and fails when the flag goes stale.

use super::{Kind, Listed};
use crate::config::mesh_config::{DEFAULT_INLINE_MAX_BYTES, MAX_INLINE_FILE_TOTAL};
use crate::config::{MeshConfig, Session};
use crate::mesh::access::{
    ACCESS_TYPE, AccessMessage, AccessOutcome, AccessRefusal, AccessRouting, ValidAccess,
    access_message, decode_access_message, validate_access,
};
use crate::mesh::announce::{
    ANNOUNCE_MAGIC, AnnounceAppData, HEARTBEAT_PERIOD_SECS, HEARTBEAT_SECS, HEARTBEAT_SLACK_SECS,
    MAX_DISPLAY_NAME_BYTES, PEER_MISSED_HEARTBEATS_BEFORE_AGE_OUT, REANNOUNCE_FLOOR_SECS,
    announce_app_data,
};
use crate::mesh::card::{
    ABOUT_MAX_CHARS, BRANCH_MAX_CHARS, CardRepo, CardSource, CardState, CardTodo,
    DISPLAY_NAME_MAX_CHARS, NAME_MAX_CHARS, OBJECTIVE_MAX_CHARS, PLAN_TITLE_MAX_CHARS,
    REPO_NAME_MAX_CHARS, STATE_IDLE, STATE_UNKNOWN, STATE_WORKING, STATUS_CARD_VERSION, StatusCard,
    StatusError, TODO_GOAL_MAX_CHARS,
};
use crate::mesh::events::AccessDecision;
use crate::mesh::grants::GRANT_RECORD_VERSION;
use crate::mesh::identity::{PREDECESSOR_RECORD_VERSION, Predecessor};
use crate::mesh::inbox::InboxStaging;
use crate::mesh::knock::{
    KNOCK_TYPE, KnockError, KnockIntro, KnockMessage, decode_knock_message,
    intro_from_request_body, knock_message,
};
use crate::mesh::knocks::{KNOCK_INTRO_MAX_CHARS, KNOCK_RECORD_VERSION, KnockRecord};
use crate::mesh::limits::{PEER_RETRY_AFTER_CAPACITY, PeerRefusal, RefusalReason, RefusalWindow};
use crate::mesh::message::{
    DecodeOptions, Disposition, LxmfPeer, MAX_PARTS, MAX_PARTS_BYTES, OutboundPeer,
    PEER_CONTENT_MAX_CHARS, PEER_FIELDS_MAX_BYTES, PEER_FIELDS_MAX_DEPTH, PEER_ID_MAX_CHARS,
    PEER_MESSAGE_TYPE, PEER_TITLE_MAX_CHARS, PEER_WIRE_VERSION, Part, PartLimits, PeerBody,
    PeerKind, PeerLxmf, PeerMessage, PeerVia, RawPart, RawPeerMessage, ReceivedBody, SendError,
    WireSizes, admit_parts, decode_peer_lxmf, decode_received_peer_lxmf,
    decode_received_peer_lxmf_with, encode_parts, from_received_body, from_received_body_with,
    from_request_body, is_received_reply, is_wire_id, kept_fields, packed_len, peer_lxmf_message,
    received_reply, to_request_body,
};
use crate::mesh::peers::{
    PEER_STALE_AFTER, PEER_TABLE_MAX_ENTRIES, PEER_TABLE_VERSION, PEER_TTL, PeerRecord,
    PeerSighting, PeerTable, PeerTableFile,
};
use crate::mesh::pending::{
    CorrelationKind, EscalationClass, INBOUND_RECORD_VERSION, InboundKind, InboundRecord,
    PENDING_RECORD_VERSION, PendingRecord, PendingState, SentBy,
};
use crate::mesh::propagation::{
    MAX_ACCEPTED_STAMP_COST, OutboundMessage, PropagationError, PropagationNode,
    PropagationNodeError, build_signed_message, lxmf_delivery_hash, pn_announce_slots,
    prepare_envelope,
};
use crate::mesh::propagation_fetch::{
    Delivery, Discard, InboundMessage, InboundSink, MAX_FETCHED_MESSAGE_BYTES,
    MIN_FETCHED_MESSAGE_BYTES, PROPAGATION_STORE_VERSION, check_bounds,
};
use crate::mesh::propagation_nodes::{
    NodeSelectionError, PROPAGATION_NODE_TABLE_MAX_ENTRIES, PROPAGATION_NODE_TABLE_VERSION,
    PROPAGATION_NODE_TTL, PropagationNodeFile, PropagationNodeTable, StoredNode,
};
use crate::mesh::protocol::{
    Compatibility, MESH_PROTOCOL_MIN_SUPPORTED, MESH_PROTOCOL_VERSION, VersionRefusal,
    protocol_supported,
};
use crate::mesh::request::{
    ACCESS_PATH, DispatchError, FETCH_PATH, KNOCK_PATH, LIST_PATH, MAX_REQUEST_PAYLOAD_BYTES,
    MESSAGE_PATH, NAME_HASH_LEN, OriginName, RefusalCode, STATUS_PATH,
};
use crate::mesh::schema::{Remedy, unversioned_refusal, version_refusal};
use crate::mesh::shares::SHARES_FILE_VERSION;
use crate::mesh::test_support::{TempDir, TrustList};
use crate::mesh::trust::{
    Decision, LiveMesh, Rule, TRUST_FILE_VERSION, TrustOptions, TrustStore, Verdict,
};
use crate::mesh::wire_path::{RULES, WIRE_PATH_MAX_BYTES};
use crate::mesh::work::card::WorkOffer;
use crate::mesh::work::constants::WORK_CARD_MAX_BYTES;
use crate::mesh::work::fields::{ParamDescriptor, ParamType, ProfileDescriptor};
use crate::mesh::{
    MeshSlot, canonical_hash, destination_address, display_text, hex_lower, refusal_reply,
    session_destination_name,
};
use crate::supervisor::mailbox::EnvelopePayload;

use lxmf_core::constants::{FIELD_CUSTOM_DATA, FIELD_CUSTOM_TYPE};
use lxmf_core::identity::PrivateIdentity as LxmfIdentity;
use lxmf_core::message::WireMessage;
use lxmf_core::stamp::{PROPAGATION_STAMP_SIZE, validate_propagation_stamp};
use rmpv::Value;
use rns_transport::destination::{DestinationDesc, DestinationName, SingleOutputDestination};
use rns_transport::hash::AddressHash;
use rns_transport::identity::PrivateIdentity;
use rns_transport::rand_core::OsRng;
use serde::Serialize;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
use std::fmt::Debug;
use std::future::Future;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio_util::sync::CancellationToken;

/// One named input and the receiver action expected of it.
struct Vector {
    name: &'static str,
    kind: Kind,
    case: Case,
    /// Set when the row is faithful to the spec and the code does not honour it; the
    /// executor prints the observed behaviour instead of asserting. Never set to make a
    /// row pass.
    known_divergence: Option<&'static str>,
}

/// The input and expectation of a row, one variant per codec under test. The variant name
/// is the family label `all_listed` carries for the row.
enum Case {
    /// `AnnounceAppData::decode` over raw application data.
    Announce {
        app_data: Vec<u8>,
        expect: AnnounceAction,
    },
    /// `AnnounceAppData::encode`, the sender's side of the announce.
    AnnounceEncode {
        version: u16,
        display_name: Option<String>,
        expect: EncodeAction,
    },
    /// `announce_app_data` under a config, the display name policy.
    AnnouncePolicy {
        display_name: Option<&'static str>,
        expect: Option<&'static str>,
    },
    /// `PropagationNode::from_announce` over app data announced on `lxmf.propagation` or,
    /// with `propagation_name_hash` false, on some other destination.
    PnAnnounce {
        app_data: Vec<u8>,
        propagation_name_hash: bool,
        expect: PnAction,
    },
    /// `StatusCard::from_value`.
    Card { value: Value, expect: CardAction },
    /// `StatusCard::to_value`, compared value for value so key order is checked.
    CardEncode { card: StatusCard, expect: Value },
    /// `from_request_body`.
    MessageBody { value: Value, expect: BodyAction },
    /// `to_request_body`: the emitted key order, no key twice, and a clean round trip.
    MessageBodyEncode {
        message: OutboundPeer,
        timestamp: f64,
        expect_keys: Vec<&'static str>,
    },
    /// `OutboundPeer::new`, the sender's cleaning and minting of a message.
    Outbound {
        kind: PeerKind,
        content: String,
        title: Option<String>,
        in_reply_to: Option<&'static str>,
        fields: Option<serde_json::Value>,
        expect: OutboundAction,
    },
    /// `is_received_reply` against the id the sender used.
    Ack {
        value: Value,
        id: &'static str,
        expect: bool,
    },
    /// `intro_from_request_body`.
    KnockBody {
        body: Option<Value>,
        expect: Option<String>,
    },
    /// `KnockIntro::new`, the sender's side of the knock.
    KnockIntro {
        text: String,
        expect: Result<String, KnockError>,
    },
    /// `decode_knock_message` over a fetched LXMF message.
    LxmfKnock {
        message: InboundMessage,
        expect: KnockMessage,
    },
    /// `decode_peer_lxmf` over a fetched LXMF message.
    LxmfPeer {
        message: InboundMessage,
        expect: PeerLxmf,
    },
    /// A `/message` body as the bytes a peer sent, decoded as the transport decodes them
    /// and judged as `PeerMessageHandler` judges it: `from_received_body`, then the
    /// fields and part caps on the extents it found.
    ReceivedBody { bytes: Vec<u8>, expect: Admission },
    /// `decode_received_peer_lxmf` over a fetched message that keeps its LXMF fields as
    /// received, then the fields and part caps as `PeerRouting` applies them.
    ReceivedLxmfPeer {
        message: InboundMessage,
        expect: Admission,
    },
    /// `display_text` at a cap.
    Text {
        input: String,
        max_chars: usize,
        expect: Option<String>,
    },
    /// `canonical_hash`.
    HashText {
        input: &'static str,
        expect: Option<&'static str>,
    },
    /// `TrustStore::authorize` over a trust list written to disk.
    Trust {
        list: TrustList,
        identity: &'static str,
        destination: &'static str,
        expect: Verdict,
    },
    /// The destination hash derivations, computed from known inputs.
    Derivation(fn() -> Result<(), String>),
    /// The registered code points against the live constants.
    Registry(fn() -> Result<(), String>),
    /// Anything that needs a fixture the typed families do not carry.
    Custom(fn() -> Result<(), String>),
}

#[derive(Debug, PartialEq)]
enum AnnounceAction {
    Ignored,
    Recorded {
        version: u16,
        display_name: Option<String>,
    },
}

#[derive(Debug, PartialEq)]
enum EncodeAction {
    Bytes(Vec<u8>),
    Refused,
}

#[derive(Debug, PartialEq)]
enum PnAction {
    Filed {
        enabled: bool,
        stamp_cost: u32,
        per_transfer_kb: u64,
    },
    /// `InvalidAnnounce` with the exact reason the spec names.
    Refused(PropagationNodeError),
    /// `InvalidAnnounce` with whatever reason upstream's validator gives.
    Malformed,
}

#[derive(Debug, PartialEq)]
enum CardAction {
    Accepted(Box<StatusCard>),
    /// `Malformed` whose reason contains the text.
    Malformed(&'static str),
    UnsupportedVersion {
        found: u64,
        supported: u64,
    },
}

#[derive(Debug, PartialEq)]
enum BodyAction {
    Accepted(Box<PeerBody>),
    InvalidData(&'static str),
}

#[derive(Debug, PartialEq)]
enum OutboundAction {
    Minted {
        content: String,
        title: Option<String>,
        in_reply_to: Option<String>,
    },
    Refused(SendError),
}

impl Case {
    fn family(&self) -> &'static str {
        match self {
            Self::Announce { .. } => "Announce",
            Self::AnnounceEncode { .. } => "AnnounceEncode",
            Self::AnnouncePolicy { .. } => "AnnouncePolicy",
            Self::PnAnnounce { .. } => "PnAnnounce",
            Self::Card { .. } => "Card",
            Self::CardEncode { .. } => "CardEncode",
            Self::MessageBody { .. } => "MessageBody",
            Self::MessageBodyEncode { .. } => "MessageBodyEncode",
            Self::Outbound { .. } => "Outbound",
            Self::Ack { .. } => "Ack",
            Self::KnockBody { .. } => "KnockBody",
            Self::KnockIntro { .. } => "KnockIntro",
            Self::LxmfKnock { .. } => "LxmfKnock",
            Self::LxmfPeer { .. } => "LxmfPeer",
            Self::ReceivedBody { .. } => "ReceivedBody",
            Self::ReceivedLxmfPeer { .. } => "ReceivedLxmfPeer",
            Self::Text { .. } => "Text",
            Self::HashText { .. } => "HashText",
            Self::Trust { .. } => "Trust",
            Self::Derivation(_) => "Derivation",
            Self::Registry(_) => "Registry",
            Self::Custom(_) => "Custom",
        }
    }
}

pub(super) fn listed() -> Vec<Listed> {
    vectors()
        .iter()
        .map(|vector| Listed {
            name: vector.name,
            kind: vector.kind,
            family: vector.case.family(),
        })
        .collect()
}

/// The bytes each row with fixed-data input hands its codec, packed where the input is a
/// `Value`, keyed by row name. An encode row records the bytes it expects instead, and a
/// fetched message is recorded as its title, content and fields. Rows whose input is a
/// constructor's arguments, text or a check function have no bytes and are left out.
pub(super) fn golden_inputs() -> Vec<(&'static str, Vec<u8>)> {
    vectors()
        .into_iter()
        .filter_map(|vector| {
            let bytes = match vector.case {
                Case::Announce { app_data, .. } | Case::PnAnnounce { app_data, .. } => app_data,
                Case::AnnounceEncode {
                    expect: EncodeAction::Bytes(bytes),
                    ..
                } => bytes,
                Case::Card { value, .. }
                | Case::MessageBody { value, .. }
                | Case::Ack { value, .. } => packed(&value),
                Case::ReceivedBody { bytes, .. } => bytes,
                Case::CardEncode { expect, .. } => packed(&expect),
                Case::KnockBody {
                    body: Some(body), ..
                } => packed(&body),
                Case::LxmfKnock { message, .. }
                | Case::LxmfPeer { message, .. }
                | Case::ReceivedLxmfPeer { message, .. } => packed_message(message),
                Case::AnnounceEncode {
                    expect: EncodeAction::Refused,
                    ..
                }
                | Case::KnockBody { body: None, .. }
                | Case::AnnouncePolicy { .. }
                | Case::MessageBodyEncode { .. }
                | Case::Outbound { .. }
                | Case::KnockIntro { .. }
                | Case::Text { .. }
                | Case::HashText { .. }
                | Case::Trust { .. }
                | Case::Derivation(_)
                | Case::Registry(_)
                | Case::Custom(_) => return None,
            };
            Some((vector.name, bytes))
        })
        .collect()
}

fn packed_message(message: InboundMessage) -> Vec<u8> {
    let bytes = |part: Option<Vec<u8>>| part.map_or(Value::Nil, Value::Binary);
    let Some(raw_fields) = message.raw_fields else {
        return packed(&Value::Array(vec![
            bytes(message.title),
            bytes(message.content),
            message.fields.unwrap_or(Value::Nil),
        ]));
    };
    let mut array = vec![0x93];
    array.extend(packed(&bytes(message.title)));
    array.extend(packed(&bytes(message.content)));
    array.extend(raw_fields);
    array
}

// ---------------------------------------------------------------------------------------
// Executor
// ---------------------------------------------------------------------------------------

fn same<T: Debug + PartialEq>(what: &str, observed: T, expected: T) -> Result<(), String> {
    if observed == expected {
        Ok(())
    } else {
        Err(format!(
            "{what}: expected {expected:?}, observed {observed:?}"
        ))
    }
}

fn ensure(condition: bool, what: impl Into<String>) -> Result<(), String> {
    if condition { Ok(()) } else { Err(what.into()) }
}

fn run(case: &Case) -> Result<(), String> {
    match case {
        Case::Announce { app_data, expect } => {
            let observed = match AnnounceAppData::decode(app_data) {
                None => AnnounceAction::Ignored,
                Some(decoded) => AnnounceAction::Recorded {
                    version: decoded.version,
                    display_name: decoded.display_name,
                },
            };
            same("decode", &observed, expect)
        }
        Case::AnnounceEncode {
            version,
            display_name,
            expect,
        } => {
            let observed = match (AnnounceAppData {
                version: *version,
                display_name: display_name.clone(),
            })
            .encode()
            {
                Ok(bytes) => EncodeAction::Bytes(bytes),
                Err(_) => EncodeAction::Refused,
            };
            same("encode", &observed, expect)
        }
        Case::AnnouncePolicy {
            display_name,
            expect,
        } => {
            let config = MeshConfig {
                display_name: display_name.map(str::to_string),
                ..MeshConfig::default()
            };
            let bytes = announce_app_data(&config, None).map_err(|err| err.to_string())?;
            let decoded = AnnounceAppData::decode(&bytes).ok_or("own announce does not decode")?;
            same("version", decoded.version, MESH_PROTOCOL_VERSION)?;
            same("display name", decoded.display_name.as_deref(), *expect)
        }
        Case::PnAnnounce {
            app_data,
            propagation_name_hash,
            expect,
        } => {
            let aspect = if *propagation_name_hash {
                "propagation"
            } else {
                "delivery"
            };
            let observed = match PropagationNode::from_announce(&lxmf_desc(aspect), app_data) {
                Ok(node) => PnAction::Filed {
                    enabled: node.propagation_enabled,
                    stamp_cost: node.stamp_cost,
                    per_transfer_kb: node.per_transfer_limit_kb,
                },
                Err(PropagationNodeError::InvalidAnnounce(_))
                    if matches!(expect, PnAction::Malformed) =>
                {
                    PnAction::Malformed
                }
                Err(err) => PnAction::Refused(err),
            };
            same("from_announce", &observed, expect)
        }
        Case::Card { value, expect } => {
            let observed = match StatusCard::from_value(value) {
                Ok(card) => CardAction::Accepted(Box::new(card)),
                Err(StatusError::Malformed(reason)) => match expect {
                    CardAction::Malformed(text) if reason.contains(text) => {
                        CardAction::Malformed(text)
                    }
                    _ => return Err(format!("Malformed({reason:?}), expected {expect:?}")),
                },
                Err(StatusError::UnsupportedVersion { found, supported }) => {
                    CardAction::UnsupportedVersion { found, supported }
                }
                Err(other) => return Err(format!("{other:?}, expected {expect:?}")),
            };
            same("from_value", &observed, expect)
        }
        Case::CardEncode { card, expect } => {
            let value = card.to_value();
            no_duplicate_keys(&value)?;
            same("to_value", &value, expect)?;
            same(
                "round trip",
                StatusCard::from_value(&value),
                Ok(card.clone()),
            )
        }
        Case::MessageBody { value, expect } => {
            let observed = match from_request_body(value) {
                Ok(body) => BodyAction::Accepted(Box::new(body)),
                Err(reason) => BodyAction::InvalidData(reason),
            };
            same("from_request_body", &observed, expect)
        }
        Case::MessageBodyEncode {
            message,
            timestamp,
            expect_keys,
        } => {
            let value = to_request_body(message, *timestamp);
            no_duplicate_keys(&value)?;
            same("keys", keys_of(&value), expect_keys.clone())?;
            let body = from_request_body(&value)?;
            same("kind", body.kind, message.kind)?;
            same("id", &body.id, &message.id)?;
            same("in_reply_to", &body.in_reply_to, &message.in_reply_to)?;
            same("thread", &body.thread, &message.thread)?;
            same("title", &body.title, &message.title)?;
            same("content", &body.content, &message.content)?;
            same("fields", &body.fields, &message.fields)?;
            let is_reply = message.kind == PeerKind::Reply;
            same(
                "disposition",
                body.disposition,
                is_reply.then(|| message.disposition.unwrap_or_default()),
            )?;
            same(
                "retry_after",
                body.retry_after,
                message
                    .retry_after
                    .filter(|_| is_reply && message.disposition.is_some()),
            )?;
            same("parts", &body.parts, &message.parts)?;
            same("dropped_parts", body.dropped_parts, 0)?;
            same("ts", body.timestamp, Some(*timestamp))
        }
        Case::Outbound {
            kind,
            content,
            title,
            in_reply_to,
            fields,
            expect,
        } => {
            let observed = match OutboundPeer::new(
                *kind,
                content,
                title.as_deref(),
                *in_reply_to,
                fields.clone(),
            ) {
                Ok(message) => {
                    ensure(
                        is_wire_id(&message.id) && message.id.len() == 32,
                        format!("minted id {:?} is not a 32-character wire id", message.id),
                    )?;
                    ensure(
                        message
                            .id
                            .bytes()
                            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
                        format!("minted id {:?} is not lowercase hex", message.id),
                    )?;
                    OutboundAction::Minted {
                        content: message.content,
                        title: message.title,
                        in_reply_to: message.in_reply_to,
                    }
                }
                Err(err) => OutboundAction::Refused(err),
            };
            same("OutboundPeer::new", &observed, expect)
        }
        Case::Ack { value, id, expect } => {
            same("is_received_reply", is_received_reply(value, id), *expect)
        }
        Case::KnockBody { body, expect } => same(
            "intro_from_request_body",
            intro_from_request_body(body.as_ref()),
            expect.clone(),
        ),
        Case::KnockIntro { text, expect } => same(
            "KnockIntro::new",
            KnockIntro::new(text).map(|intro| intro.as_str().to_string()),
            expect.clone(),
        ),
        Case::LxmfKnock { message, expect } => same(
            "decode_knock_message",
            &decode_knock_message(message),
            expect,
        ),
        Case::LxmfPeer { message, expect } => {
            same("decode_peer_lxmf", &decode_peer_lxmf(message), expect)
        }
        Case::ReceivedBody { bytes, expect } => {
            let value = unpacked(bytes);
            let (body, sizes) = from_received_body(&ReceivedBody::received(&value, bytes))?;
            same(
                "admission",
                &admitted_as_received(body.fields, body.parts, body.dropped_parts, &sizes),
                expect,
            )
        }
        Case::ReceivedLxmfPeer { message, expect } => {
            let (PeerLxmf::Peer(peer), sizes) = decode_received_peer_lxmf(message) else {
                return Err("the fetched message is not a peer message".to_string());
            };
            let peer = *peer;
            same(
                "admission",
                &admitted_as_received(peer.fields, peer.parts, peer.dropped_parts, &sizes),
                expect,
            )
        }
        Case::Text {
            input,
            max_chars,
            expect,
        } => same(
            "display_text",
            display_text(input, *max_chars),
            expect.clone(),
        ),
        Case::HashText { input, expect } => {
            same("canonical_hash", canonical_hash(input).as_deref(), *expect)
        }
        Case::Trust {
            list,
            identity,
            destination,
            expect,
        } => {
            let (store, _tmp) = list.open("conformance-trust");
            same("authorize", store.authorize(identity, destination), *expect)
        }
        Case::Derivation(check) | Case::Registry(check) | Case::Custom(check) => check(),
    }
}

fn keys_of(value: &Value) -> Vec<&str> {
    value
        .as_map()
        .map(|entries| entries.iter().filter_map(|(key, _)| key.as_str()).collect())
        .unwrap_or_default()
}

/// No key is emitted twice in any map or sub-map.
fn no_duplicate_keys(value: &Value) -> Result<(), String> {
    let Some(entries) = value.as_map() else {
        return Ok(());
    };
    for (index, (key, nested)) in entries.iter().enumerate() {
        ensure(
            !entries[..index].iter().any(|(earlier, _)| earlier == key),
            format!("key {key} is emitted twice"),
        )?;
        ensure(!nested.is_nil(), format!("key {key} is emitted as nil"))?;
        no_duplicate_keys(nested)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------------------

const SERVED_AT: u64 = 1_700_000_000;
const ORIGIN: [u8; NAME_HASH_LEN] = [7; NAME_HASH_LEN];
const IDENTITY_A: &str = "0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a";
const IDENTITY_B: &str = "0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b";
const DESTINATION_A: &str = "d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1";
const DESTINATION_B: &str = "d2d2d2d2d2d2d2d2d2d2d2d2d2d2d2d2";

fn row(name: &'static str, kind: Kind, case: Case) -> Vector {
    Vector {
        name,
        kind,
        case,
        known_divergence: None,
    }
}

fn packed(value: &Value) -> Vec<u8> {
    let mut bytes = Vec::new();
    rmpv::encode::write_value(&mut bytes, value).unwrap();
    bytes
}

fn unpacked(bytes: &[u8]) -> Value {
    rmpv::decode::read_value(&mut Cursor::new(bytes)).unwrap()
}

fn map(entries: Vec<(&str, Value)>) -> Value {
    Value::Map(
        entries
            .into_iter()
            .map(|(key, value)| (Value::from(key), value))
            .collect(),
    )
}

/// `value` with `key` replaced, or appended when absent.
fn set(value: Value, key: &str, new: Value) -> Value {
    let Value::Map(mut entries) = value else {
        unreachable!("fixtures are maps")
    };
    entries.retain(|(name, _)| name.as_str() != Some(key));
    entries.push((Value::from(key), new));
    Value::Map(entries)
}

fn without(value: Value, key: &str) -> Value {
    let Value::Map(mut entries) = value else {
        unreachable!("fixtures are maps")
    };
    entries.retain(|(name, _)| name.as_str() != Some(key));
    Value::Map(entries)
}

/// `value` with one more `(key, new)` entry, duplicates included.
fn with(value: Value, key: &str, new: Value) -> Value {
    let Value::Map(mut entries) = value else {
        unreachable!("fixtures are maps")
    };
    entries.push((Value::from(key), new));
    Value::Map(entries)
}

fn text(chars: usize) -> String {
    "a".repeat(chars)
}

fn t(secs: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(secs)
}

fn app(name: &str) -> Vec<u8> {
    let mut bytes = ANNOUNCE_MAGIC.to_vec();
    bytes.extend_from_slice(&[0x00, 0x01]);
    bytes.extend_from_slice(name.as_bytes());
    bytes
}

fn lxmf_desc(aspect: &str) -> DestinationDesc {
    SingleOutputDestination::new(
        *PrivateIdentity::new_from_rand(OsRng).as_identity(),
        DestinationName::new("lxmf", aspect),
    )
    .desc
}

/// The seven slots every reference version announces; the rows that add slots past them
/// say so in their names.
fn slots() -> Vec<Value> {
    pn_announce_slots(true, 20, 128)[..7].to_vec()
}

fn slots_with(index: usize, value: Value) -> Vec<Value> {
    let mut slots = slots();
    slots[index] = value;
    slots
}

fn costs(cost: Value) -> Value {
    Value::Array(vec![cost, Value::from(3), Value::from(18)])
}

fn pn(slots: Vec<Value>) -> Vec<u8> {
    packed(&Value::Array(slots))
}

const REFERENCE_NODE: PnAction = PnAction::Filed {
    enabled: true,
    stamp_cost: 20,
    per_transfer_kb: 128,
};

fn state(code: Value) -> Value {
    map(vec![("code", code)])
}

fn card_value() -> Value {
    map(vec![
        ("v", Value::from(STATUS_CARD_VERSION)),
        ("state", state(Value::from(STATE_IDLE))),
        ("served_at_secs", Value::from(SERVED_AT)),
    ])
}

fn card_sub(sub: &str, entries: Vec<(&str, Value)>) -> Value {
    set(card_value(), sub, map(entries))
}

fn minimal_card() -> StatusCard {
    StatusCard {
        display_name: None,
        session: None,
        person_name: None,
        objective: None,
        state: CardState {
            code: STATE_IDLE,
            since_secs: None,
        },
        repo: None,
        todo: None,
        about: None,
        caps: Vec::new(),
        work: None,
        snapshot_age_secs: None,
        served_at_secs: SERVED_AT,
    }
}

fn maximal_card() -> StatusCard {
    StatusCard {
        display_name: Some(text(DISPLAY_NAME_MAX_CHARS)),
        session: Some(text(NAME_MAX_CHARS)),
        person_name: Some(text(NAME_MAX_CHARS)),
        objective: Some(text(OBJECTIVE_MAX_CHARS)),
        state: CardState {
            code: STATE_WORKING,
            since_secs: Some(60),
        },
        repo: Some(CardRepo {
            name: text(REPO_NAME_MAX_CHARS),
            branch: Some(text(BRANCH_MAX_CHARS)),
        }),
        todo: Some(CardTodo {
            goal: Some(text(TODO_GOAL_MAX_CHARS)),
            done: 3,
            total: 7,
        }),
        about: Some(text(ABOUT_MAX_CHARS)),
        caps: vec!["fetch".to_string()],
        work: None,
        snapshot_age_secs: Some(5),
        served_at_secs: SERVED_AT,
    }
}

fn repo(name: &str, branch: Option<&str>) -> CardRepo {
    CardRepo {
        name: name.to_string(),
        branch: branch.map(str::to_string),
    }
}

fn accepted(card: StatusCard) -> CardAction {
    CardAction::Accepted(Box::new(card))
}

/// The `work` sub-map of the spec's worked example.
fn appendix_d_work() -> Value {
    map(vec![(
        "profiles",
        Value::Array(vec![map(vec![
            ("name", Value::from("coding")),
            ("default", Value::from(true)),
            (
                "params",
                Value::Array(vec![
                    map(vec![
                        ("name", Value::from("repo")),
                        ("type", Value::from("str")),
                        ("required", Value::from(true)),
                        ("max_chars", Value::from(200)),
                        ("pattern", Value::from(true)),
                    ]),
                    map(vec![
                        ("name", Value::from("ref")),
                        ("type", Value::from("str")),
                        ("max_chars", Value::from(64)),
                    ]),
                ]),
            ),
        ])]),
    )])
}

fn appendix_d_offer() -> WorkOffer {
    let repo = ParamDescriptor {
        name: "repo".to_string(),
        kind: ParamType::Str,
        required: true,
        max_chars: Some(200),
        values: None,
        pattern: true,
    };
    let reference = ParamDescriptor {
        name: "ref".to_string(),
        required: false,
        max_chars: Some(64),
        pattern: false,
        ..repo.clone()
    };
    WorkOffer {
        profiles: vec![ProfileDescriptor {
            name: "coding".to_string(),
            default: true,
            params: Some(vec![repo, reference]),
        }],
    }
}

/// The worked example's `work` padded with an unknown key to exactly `bytes` packed.
fn appendix_d_work_of(bytes: usize) -> Value {
    let padded = |chars: usize| with(appendix_d_work(), "pad", Value::from(text(chars)));
    let probe = 1_000;
    let chars = probe + bytes - packed_len(&padded(probe));
    let work = padded(chars);
    assert_eq!(packed_len(&work), bytes);
    work
}

fn body_value() -> Value {
    map(vec![
        ("v", Value::from(PEER_WIRE_VERSION)),
        ("kind", Value::from("message")),
        ("id", Value::from("m-1")),
        ("content", Value::from("hi")),
        ("ts", Value::F64(1.5)),
    ])
}

fn body() -> PeerBody {
    PeerBody {
        kind: PeerKind::Message,
        id: "m-1".to_string(),
        in_reply_to: None,
        title: None,
        content: "hi".to_string(),
        content_lossy: false,
        fields: None,
        timestamp: Some(1.5),
        thread: None,
        disposition: None,
        retry_after: None,
        parts: Vec::new(),
        dropped_parts: 0,
    }
}

fn accepted_body(body: PeerBody) -> BodyAction {
    BodyAction::Accepted(Box::new(body))
}

/// `depth` maps nested in one another, the innermost empty.
fn nested_maps(depth: usize) -> Value {
    (1..depth).fold(Value::Map(vec![]), |inner, _| map(vec![("n", inner)]))
}

fn outbound(kind: PeerKind, content: &str) -> OutboundPeer {
    OutboundPeer::new(kind, content, None, None, None).unwrap()
}

fn lxmf_fields(tag: Option<Value>, data: Option<Value>) -> Value {
    let mut entries = Vec::new();
    if let Some(tag) = tag {
        entries.push((Value::from(FIELD_CUSTOM_TYPE), tag));
    }
    if let Some(data) = data {
        entries.push((Value::from(FIELD_CUSTOM_DATA), data));
    }
    Value::Map(entries)
}

fn knock_fields(data: Value) -> Value {
    lxmf_fields(Some(Value::from(KNOCK_TYPE)), Some(data))
}

fn knock_data() -> Value {
    map(vec![("name_hash", Value::Binary(ORIGIN.to_vec()))])
}

fn peer_fields(data: Value) -> Value {
    lxmf_fields(Some(Value::from(PEER_MESSAGE_TYPE)), Some(data))
}

fn peer_data() -> Value {
    map(vec![
        ("kind", Value::from("message")),
        ("id", Value::from("m-1")),
        ("name_hash", Value::Binary(ORIGIN.to_vec())),
    ])
}

fn inbound(fields: Option<Value>, title: Option<&[u8]>, content: Option<&[u8]>) -> InboundMessage {
    InboundMessage {
        transient_id: [1u8; 32],
        message_id: [2u8; 32],
        source_identity_hash: IDENTITY_A.to_string(),
        source_delivery_hash: DESTINATION_A.to_string(),
        timestamp: 1_700_000_000.0,
        title: title.map(<[u8]>::to_vec),
        content: content.map(<[u8]>::to_vec),
        fields,
        raw_fields: None,
        stamp_value: None,
    }
}

fn knock_inbound(fields: Value, content: &[u8]) -> InboundMessage {
    inbound(Some(fields), None, Some(content))
}

fn peer_inbound(fields: Value) -> InboundMessage {
    inbound(
        Some(fields),
        Some(b"ping".as_slice()),
        Some(b"hi".as_slice()),
    )
}

fn knock(intro: Option<&str>) -> KnockMessage {
    KnockMessage::Knock {
        name_hash: ORIGIN,
        intro: intro.map(str::to_string),
    }
}

fn peer(kind: PeerKind, id: &str, in_reply_to: Option<&str>) -> PeerLxmf {
    peer_text(kind, id, in_reply_to, Some("ping"), "hi", None)
}

fn peer_with_fields(fields: serde_json::Value) -> PeerLxmf {
    peer_text(
        PeerKind::Message,
        "m-1",
        None,
        Some("ping"),
        "hi",
        Some(fields),
    )
}

fn peer_text(
    kind: PeerKind,
    id: &str,
    in_reply_to: Option<&str>,
    title: Option<&str>,
    content: &str,
    fields: Option<serde_json::Value>,
) -> PeerLxmf {
    PeerLxmf::Peer(Box::new(LxmfPeer {
        name_hash: ORIGIN,
        kind,
        id: id.to_string(),
        in_reply_to: in_reply_to.map(str::to_string),
        title: title.map(str::to_string),
        content: content.to_string(),
        content_lossy: false,
        fields,
        thread: None,
        disposition: (kind == PeerKind::Reply).then_some(Disposition::Answered),
        retry_after: None,
        parts: Vec::new(),
        dropped_parts: 0,
    }))
}

fn content_lossy(mut expect: PeerLxmf) -> PeerLxmf {
    if let PeerLxmf::Peer(peer) = &mut expect {
        peer.content_lossy = true;
    }
    expect
}

fn verdict(decision: Decision, rule: Rule) -> Verdict {
    Verdict { decision, rule }
}

fn raw(fields: Option<serde_json::Value>, title: Option<&str>, content: &str) -> RawPeerMessage {
    RawPeerMessage {
        source_identity: IDENTITY_A.to_string(),
        source_destination: DESTINATION_A.to_string(),
        destination: DESTINATION_B.to_string(),
        title: title.map(str::to_string),
        content: content.to_string(),
        fields,
        message_id: "m-1".to_string(),
        via: PeerVia::StoreAndForward,
        ..RawPeerMessage::fixture()
    }
}

fn access_request() -> ValidAccess {
    validate_access("a-1", vec!["src/x.rs".to_string()], "need the struct").unwrap()
}

/// `access_request()` as a propagation node hands it over, signed by `IDENTITY_A`.
fn access_inbound() -> InboundMessage {
    let message = access_message(&access_request(), &OriginName(ORIGIN));
    inbound(message.fields, None, Some(&message.content))
}

/// An `InboundSink` that keeps what reaches it, for the routing rows.
#[derive(Default)]
struct RecordingSink(parking_lot::Mutex<Vec<InboundMessage>>);

impl RecordingSink {
    fn delivered(&self) -> usize {
        self.0.lock().len()
    }
}

impl InboundSink for RecordingSink {
    fn deliver(&self, message: InboundMessage) -> Delivery {
        self.0.lock().push(message);
        Delivery::Delivered
    }
}

/// A Coyote announce's worth of hashes, derived as the transport derives them.
struct Announced {
    destination_hash: String,
    identity_hash: String,
    name_hash: String,
}

fn announced(instance_id: &str) -> Announced {
    let identity = PrivateIdentity::new_from_rand(OsRng);
    let name = session_destination_name(instance_id);
    let desc = SingleOutputDestination::new(*identity.as_identity(), name).desc;
    Announced {
        destination_hash: desc.address_hash.to_hex_string(),
        identity_hash: desc.identity.address_hash.to_hex_string(),
        name_hash: hex_lower(name.as_name_hash_slice()),
    }
}

fn sighting(peer: &Announced) -> PeerSighting {
    PeerSighting {
        destination_hash: peer.destination_hash.clone(),
        identity_hash: peer.identity_hash.clone(),
        name_hash: peer.name_hash.clone(),
        public_key: None,
        display_name: Some("Bob".to_string()),
        protocol_version: MESH_PROTOCOL_VERSION,
    }
}

fn peer_table(tag: &str) -> (Arc<PeerTable>, TempDir) {
    let tmp = TempDir::new(tag);
    let table = PeerTable::load(tmp.path.join("peers.json"), t(1_000)).unwrap();
    (Arc::new(table), tmp)
}

/// A running mesh as `trust_destination` sees it: the peer table and no knock cache.
struct PeersOnly(Arc<PeerTable>);

impl LiveMesh for PeersOnly {
    fn peers(&self) -> Option<Arc<PeerTable>> {
        Some(self.0.clone())
    }
}

fn trust_via_table(
    sighting: PeerSighting,
    destination: &str,
) -> (anyhow::Result<String>, Vec<String>) {
    let (peers, tmp) = peer_table("conformance-dest");
    peers.observe(sighting, t(2_000));
    let store = TrustStore::open(&tmp.path).unwrap();
    let outcome = store
        .trust_destination(
            &PeersOnly(peers),
            destination,
            TrustOptions::default(),
            t(3_000),
        )
        .map(|outcome| outcome.identity_hash);
    let recorded = store
        .records()
        .into_iter()
        .map(|record| record.hash)
        .collect();
    (outcome, recorded)
}

fn propagation_node(stamp_cost: u32, per_transfer_limit_kb: u64) -> PropagationNode {
    PropagationNode {
        destination: lxmf_desc("propagation"),
        stamp_cost,
        per_transfer_limit_kb,
        propagation_enabled: true,
    }
}

fn block_on<F: Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(future)
}

// ---------------------------------------------------------------------------------------
// Destination naming
// ---------------------------------------------------------------------------------------

fn dest_vectors() -> Vec<Vector> {
    vec![
        row(
            "identity-hash-is-sha256-of-public-then-verifying-key",
            Kind::Valid,
            Case::Derivation(|| {
                let identity = PrivateIdentity::new_from_rand(OsRng);
                let identity = identity.as_identity();
                let digest = Sha256::new()
                    .chain_update(identity.public_key_bytes())
                    .chain_update(identity.verifying_key_bytes())
                    .finalize();
                same(
                    "identity hash",
                    identity.address_hash.as_slice(),
                    &digest[..16],
                )
            }),
        ),
        row(
            "swapped-key-order-does-not-reproduce-the-identity-hash",
            Kind::Invalid,
            Case::Derivation(|| {
                let identity = PrivateIdentity::new_from_rand(OsRng);
                let identity = identity.as_identity();
                let swapped = Sha256::new()
                    .chain_update(identity.verifying_key_bytes())
                    .chain_update(identity.public_key_bytes())
                    .finalize();
                ensure(
                    identity.address_hash.as_slice() != &swapped[..16],
                    "the keys hashed in the other order reproduce the identity hash",
                )
            }),
        ),
        row(
            "minted-instance-id-is-32-lowercase-hex-and-reused",
            Kind::Valid,
            Case::Derivation(|| {
                let mut session = Session::default();
                let minted = session.ensure_mesh_instance_id().to_string();
                ensure(
                    Session::is_valid_mesh_instance_id(&minted),
                    format!("minted instance id {minted:?} is not 32 lowercase hex digits"),
                )?;
                same(
                    "reused within the lineage",
                    session.ensure_mesh_instance_id(),
                    &minted,
                )?;
                same("length", minted.len(), 32)?;
                same(
                    "uuid text",
                    canonical_hash(&minted).as_deref(),
                    Some(minted.as_str()),
                )
            }),
        ),
        row(
            "uppercase-short-long-hyphenated-or-empty-instance-ids-are-refused",
            Kind::Invalid,
            Case::Derivation(|| {
                for id in [
                    "0123456789ABCDEF0123456789abcdef",
                    "0123456789abcdef0123456789abcde",
                    "0123456789abcdef0123456789abcdef0",
                    "01234567-89ab-cdef-0123-456789abcdef",
                    "",
                ] {
                    ensure(
                        !Session::is_valid_mesh_instance_id(id),
                        format!("{id:?} passes as an instance id"),
                    )?;
                }
                Ok(())
            }),
        ),
        row(
            "announced-name-hash-is-that-of-scope-session-instance",
            Kind::Valid,
            Case::Derivation(|| {
                let instance = "0123456789abcdef0123456789abcdef";
                let peer = announced(instance);
                let name = DestinationName::new("scope", &format!("session.{instance}"));
                same(
                    "name hash",
                    peer.name_hash,
                    hex_lower(name.as_name_hash_slice()),
                )
            }),
        ),
        row(
            "other-app-aspect-or-case-gives-another-name-hash",
            Kind::Invalid,
            Case::Derivation(|| {
                let instance = "0123456789abcdef0123456789abcdef";
                let ours = session_destination_name(instance);
                for (app, aspect) in [
                    ("scope", instance.to_string()),
                    (
                        "scope",
                        format!("session.{}", instance.to_ascii_uppercase()),
                    ),
                    ("lxmf", format!("session.{instance}")),
                    ("scope", format!("session.{instance}.extra")),
                ] {
                    let other = DestinationName::new(app, &aspect);
                    ensure(
                        other.as_name_hash_slice() != ours.as_name_hash_slice(),
                        format!("{app}.{aspect} shares the name hash of scope.session.<id>"),
                    )?;
                }
                Ok(())
            }),
        ),
        row(
            "name-hash-is-the-first-10-bytes-of-the-sha256",
            Kind::Valid,
            Case::Derivation(|| {
                let instance = "0123456789abcdef0123456789abcdef";
                let name = session_destination_name(instance);
                let digest = Sha256::digest(format!("scope.session.{instance}").as_bytes());
                same(
                    "name hash",
                    name.as_name_hash_slice(),
                    &digest[..NAME_HASH_LEN],
                )?;
                same("name hash length", name.as_name_hash_slice().len(), 10)
            }),
        ),
        row(
            "destination-address-is-truncated-sha256-of-name-then-identity-hash",
            Kind::Valid,
            Case::Derivation(|| {
                let identity = PrivateIdentity::new_from_rand(OsRng);
                let name = session_destination_name("0123456789abcdef0123456789abcdef");
                let upstream = SingleOutputDestination::new(*identity.as_identity(), name).desc;
                let name_hash: [u8; NAME_HASH_LEN] = name.as_name_hash_slice().try_into().unwrap();
                let ours = destination_address(&name_hash, &identity.as_identity().address_hash);
                same("destination_address", ours, upstream.address_hash)?;
                let digest = Sha256::new()
                    .chain_update(name_hash)
                    .chain_update(identity.as_identity().address_hash.as_slice())
                    .finalize();
                same(
                    "trunc_16(H(name_hash || identity_hash))",
                    ours.as_slice(),
                    &digest[..16],
                )
            }),
        ),
        row(
            "identity-then-name-hash-does-not-reproduce-the-destination",
            Kind::Invalid,
            Case::Derivation(|| {
                let identity = PrivateIdentity::new_from_rand(OsRng);
                let name_hash = [7u8; NAME_HASH_LEN];
                let ours = destination_address(&name_hash, &identity.as_identity().address_hash);
                let swapped = Sha256::new()
                    .chain_update(identity.as_identity().address_hash.as_slice())
                    .chain_update(name_hash)
                    .finalize();
                ensure(
                    ours.as_slice() != &swapped[..16],
                    "identity then name hash reproduces the destination hash",
                )
            }),
        ),
        row(
            "trust-via-table-proves-and-records-the-announced-identity",
            Kind::Valid,
            Case::Custom(|| {
                let peer = announced("alpha");
                let (outcome, recorded) = trust_via_table(sighting(&peer), &peer.destination_hash);
                let identity = outcome.map_err(|err| err.to_string())?;
                same(
                    "identity the formula proves",
                    identity,
                    peer.identity_hash.clone(),
                )?;
                same(
                    "records",
                    recorded,
                    vec![peer.identity_hash.clone(), peer.destination_hash.clone()],
                )
            }),
        ),
        row(
            "trust-via-table-accepts-an-uppercase-destination-hash",
            Kind::Valid,
            Case::Custom(|| {
                let peer = announced("alpha");
                let (outcome, _) =
                    trust_via_table(sighting(&peer), &peer.destination_hash.to_ascii_uppercase());
                same(
                    "identity for an uppercase destination",
                    outcome.map_err(|err| err.to_string())?,
                    peer.identity_hash.clone(),
                )
            }),
        ),
        row(
            "forged-name-hash-is-refused-naming-the-implied-destination",
            Kind::Invalid,
            Case::Custom(|| {
                let peer = announced("alpha");
                let forged = [7u8; NAME_HASH_LEN];
                let (outcome, recorded) = trust_via_table(
                    PeerSighting {
                        name_hash: hex_lower(&forged),
                        ..sighting(&peer)
                    },
                    &peer.destination_hash,
                );
                let err = match outcome {
                    Ok(identity) => {
                        return Err(format!("trusted {identity} on a forged name hash"));
                    }
                    Err(err) => err.to_string(),
                };
                let would_announce = destination_address(
                    &forged,
                    &AddressHash::new_from_hex_string(&peer.identity_hash).unwrap(),
                )
                .to_hex_string();
                ensure(
                    err.contains("does not belong to user"),
                    format!("refusal text: {err}"),
                )?;
                ensure(
                    err.contains(&would_announce),
                    format!(
                        "refusal does not name the session the user's key would announce: {err}"
                    ),
                )?;
                same("nothing trusted", recorded, Vec::<String>::new())
            }),
        ),
        row(
            "another-identity-may-not-name-a-known-instance",
            Kind::Invalid,
            Case::Custom(|| {
                let peer = announced("alpha");
                let stranger = announced("beta");
                let (outcome, recorded) = trust_via_table(
                    PeerSighting {
                        identity_hash: stranger.identity_hash,
                        ..sighting(&peer)
                    },
                    &peer.destination_hash,
                );
                ensure(
                    outcome.is_err(),
                    "another identity was allowed to name this instance",
                )?;
                same("nothing trusted", recorded, Vec::<String>::new())
            }),
        ),
        row(
            "trusted-destination-with-its-own-identity-is-allowed",
            Kind::Valid,
            Case::Trust {
                list: TrustList::default().destination(DESTINATION_A, IDENTITY_A),
                identity: IDENTITY_A,
                destination: DESTINATION_A,
                expect: verdict(Decision::Allow, Rule::DestinationTrusted),
            },
        ),
        row(
            "trusted-destination-with-another-identity-is-refused",
            Kind::Invalid,
            Case::Trust {
                list: TrustList::default()
                    .destination(DESTINATION_A, IDENTITY_A)
                    .identity(IDENTITY_B, false),
                identity: IDENTITY_B,
                destination: DESTINATION_A,
                expect: verdict(Decision::Refuse, Rule::DefaultClosed),
            },
        ),
        row(
            "lxmf-delivery-hash-is-the-destination-address-of-lxmf-delivery",
            Kind::Valid,
            Case::Derivation(|| {
                let identity = PrivateIdentity::new_from_rand(OsRng);
                let identity = identity.as_identity();
                let delivery_name: [u8; NAME_HASH_LEN] = Sha256::digest(b"lxmf.delivery")
                    [..NAME_HASH_LEN]
                    .try_into()
                    .unwrap();
                same(
                    "lxmf_delivery_hash",
                    lxmf_delivery_hash(identity),
                    destination_address(&delivery_name, &identity.address_hash),
                )
            }),
        ),
        row(
            "signed-lxmf-message-carries-both-delivery-hashes",
            Kind::Valid,
            Case::Custom(|| {
                let sender = LxmfIdentity::new_from_rand(OsRng);
                let recipient = PrivateIdentity::new_from_rand(OsRng);
                let recipient_delivery = lxmf_delivery_hash(recipient.as_identity());
                let sender_delivery = lxmf_delivery_hash(
                    &rns_transport::identity_bridge::to_transport_identity(sender.as_identity()),
                );
                let wire = build_signed_message(
                    &sender,
                    &recipient_delivery,
                    &OutboundMessage {
                        title: None,
                        content: b"hi".to_vec(),
                        fields: None,
                    },
                    1_700_000_000.0,
                )
                .map_err(|err| err.to_string())?;
                same(
                    "destination",
                    &wire.destination[..],
                    recipient_delivery.as_slice(),
                )?;
                same("source", &wire.source[..], sender_delivery.as_slice())
            }),
        ),
        row(
            "propagation-name-hash-is-the-sha256-of-lxmf-propagation",
            Kind::Valid,
            Case::Derivation(|| {
                let name = DestinationName::new("lxmf", "propagation");
                let digest = Sha256::digest(b"lxmf.propagation");
                same(
                    "propagation name hash",
                    name.as_name_hash_slice(),
                    &digest[..NAME_HASH_LEN],
                )
            }),
        ),
        row(
            "pn-announce-under-the-propagation-name-hash-is-recorded",
            Kind::Valid,
            Case::PnAnnounce {
                app_data: pn(slots()),
                propagation_name_hash: true,
                expect: REFERENCE_NODE,
            },
        ),
        row(
            "pn-announce-under-another-name-hash-is-refused",
            Kind::Invalid,
            Case::PnAnnounce {
                app_data: pn(slots()),
                propagation_name_hash: false,
                expect: PnAction::Refused(PropagationNodeError::NotAPropagationNode),
            },
        ),
    ]
}

// ---------------------------------------------------------------------------------------
// The Coyote announce
// ---------------------------------------------------------------------------------------

fn announce(name: &'static str, kind: Kind, app_data: Vec<u8>, expect: AnnounceAction) -> Vector {
    row(name, kind, Case::Announce { app_data, expect })
}

fn recorded(version: u16, display_name: Option<&str>) -> AnnounceAction {
    AnnounceAction::Recorded {
        version,
        display_name: display_name.map(str::to_string),
    }
}

fn encode(
    name: &'static str,
    kind: Kind,
    display_name: Option<&str>,
    expect: EncodeAction,
) -> Vector {
    row(
        name,
        kind,
        Case::AnnounceEncode {
            version: MESH_PROTOCOL_VERSION,
            display_name: display_name.map(str::to_string),
            expect,
        },
    )
}

fn policy(
    name: &'static str,
    kind: Kind,
    display_name: Option<&'static str>,
    expect: Option<&'static str>,
) -> Vector {
    row(
        name,
        kind,
        Case::AnnouncePolicy {
            display_name,
            expect,
        },
    )
}

fn announce_vectors() -> Vec<Vector> {
    let sixty_four = text(MAX_DISPLAY_NAME_BYTES);
    let sixty_four_multibyte = "é".repeat(MAX_DISPLAY_NAME_BYTES / 2);
    vec![
        announce(
            "empty-app-data-is-ignored",
            Kind::Invalid,
            b"".to_vec(),
            AnnounceAction::Ignored,
        ),
        announce(
            "magic-without-a-version-is-ignored",
            Kind::Invalid,
            b"SCOPE\x00".to_vec(),
            AnnounceAction::Ignored,
        ),
        announce(
            "lxmf-magic-is-ignored",
            Kind::Invalid,
            b"LXMF\x00\x01Alex".to_vec(),
            AnnounceAction::Ignored,
        ),
        announce(
            "lowercase-magic-is-ignored",
            Kind::Invalid,
            b"scope\x00\x01Alex".to_vec(),
            AnnounceAction::Ignored,
        ),
        announce(
            "truncated-magic-is-ignored",
            Kind::Invalid,
            b"SCOP".to_vec(),
            AnnounceAction::Ignored,
        ),
        announce(
            "magic-and-version-1-without-a-name-is-recorded",
            Kind::Boundary,
            b"SCOPE\x00\x01".to_vec(),
            recorded(1, None),
        ),
        announce(
            "magic-version-1-and-a-name-is-recorded",
            Kind::Valid,
            app("Alex"),
            recorded(1, Some("Alex")),
        ),
        announce(
            "version-is-read-big-endian",
            Kind::Valid,
            b"SCOPE\x01\x02".to_vec(),
            recorded(0x0102, None),
        ),
        announce(
            "version-0-without-a-name-is-recorded-at-the-boundary",
            Kind::Boundary,
            b"SCOPE\x00\x00".to_vec(),
            recorded(0, None),
        ),
        announce(
            "version-ffff-with-a-name-is-recorded-at-the-boundary",
            Kind::Boundary,
            b"SCOPE\xff\xffAlex".to_vec(),
            recorded(0xffff, Some("Alex")),
        ),
        row(
            "other-protocol-version-is-recorded-and-marked-incompatible",
            Kind::Valid,
            Case::Custom(|| {
                let (table, _tmp) = peer_table("conformance-ann-002");
                let peer = announced("alpha");
                table.observe(
                    PeerSighting {
                        protocol_version: 2,
                        ..sighting(&peer)
                    },
                    t(1_000),
                );
                let record = table
                    .get(&peer.destination_hash)
                    .ok_or("an out-of-window announce was not recorded")?;
                same("protocol_version", record.protocol_version, 2)?;
                same(
                    "mark",
                    record.compatibility,
                    Compatibility::Incompatible { found: 2 },
                )?;
                same(
                    "Compatibility::of(0)",
                    Compatibility::of(0),
                    Compatibility::Incompatible { found: 0 },
                )?;
                same(
                    "Compatibility::of(1)",
                    Compatibility::of(1),
                    Compatibility::Compatible,
                )
            }),
        ),
        announce(
            "display-name-of-65-bytes-is-ignored",
            Kind::Invalid,
            app(&text(MAX_DISPLAY_NAME_BYTES + 1)),
            AnnounceAction::Ignored,
        ),
        announce(
            "multibyte-display-name-one-over-the-cap-is-ignored",
            Kind::Invalid,
            app(&format!("{sixty_four_multibyte}a")),
            AnnounceAction::Ignored,
        ),
        announce(
            "display-name-that-is-not-utf8-is-ignored",
            Kind::Invalid,
            b"SCOPE\x00\x01\xff\xfe".to_vec(),
            AnnounceAction::Ignored,
        ),
        announce(
            "display-name-cut-mid-utf8-sequence-is-ignored",
            Kind::Invalid,
            b"SCOPE\x00\x01Al\xc3".to_vec(),
            AnnounceAction::Ignored,
        ),
        announce(
            "display-name-with-a-newline-is-ignored",
            Kind::Invalid,
            app("name\n"),
            AnnounceAction::Ignored,
        ),
        announce(
            "display-name-with-a-tab-is-ignored",
            Kind::Invalid,
            app("na\tme"),
            AnnounceAction::Ignored,
        ),
        announce(
            "display-name-with-an-escape-sequence-is-ignored",
            Kind::Invalid,
            app("\u{1b}[2Jname"),
            AnnounceAction::Ignored,
        ),
        announce(
            "display-name-with-a-delete-character-is-ignored",
            Kind::Invalid,
            app("\u{7f}name"),
            AnnounceAction::Ignored,
        ),
        announce(
            "display-name-with-a-bidi-override-is-ignored",
            Kind::Invalid,
            app("Al\u{202E}ex"),
            AnnounceAction::Ignored,
        ),
        announce(
            "display-name-with-a-zero-width-space-is-ignored",
            Kind::Invalid,
            app("zero\u{200B}width"),
            AnnounceAction::Ignored,
        ),
        announce(
            "display-name-with-a-soft-hyphen-is-ignored",
            Kind::Invalid,
            app("so\u{00AD}ft"),
            AnnounceAction::Ignored,
        ),
        announce(
            "display-name-with-a-byte-order-mark-is-ignored",
            Kind::Invalid,
            app("\u{FEFF}bom"),
            AnnounceAction::Ignored,
        ),
        announce(
            "display-name-with-a-tag-character-is-ignored",
            Kind::Invalid,
            app("tag\u{E0041}"),
            AnnounceAction::Ignored,
        ),
        announce(
            "display-name-with-a-line-separator-is-ignored",
            Kind::Invalid,
            app("line\u{2028}break"),
            AnnounceAction::Ignored,
        ),
        announce(
            "display-name-with-a-mongolian-vowel-separator-is-ignored",
            Kind::Invalid,
            app("mongol\u{180E}ian"),
            AnnounceAction::Ignored,
        ),
        announce(
            "display-name-of-64-bytes-is-recorded-at-the-cap",
            Kind::Boundary,
            app(&sixty_four),
            recorded(1, Some(&sixty_four)),
        ),
        announce(
            "multibyte-display-name-at-the-cap-is-recorded",
            Kind::Boundary,
            app(&sixty_four_multibyte),
            recorded(1, Some(&sixty_four_multibyte)),
        ),
        announce(
            "display-name-with-accents-emoji-and-spaces-is-recorded",
            Kind::Valid,
            app("Zoë 🌊 ok"),
            recorded(1, Some("Zoë 🌊 ok")),
        ),
        announce(
            "absent-display-name-is-recorded-as-none",
            Kind::Valid,
            b"SCOPE\x00\x01".to_vec(),
            recorded(1, None),
        ),
        announce(
            "display-name-equal-to-the-magic-is-recorded",
            Kind::Valid,
            app("SCOPE"),
            recorded(1, Some("SCOPE")),
        ),
        announce(
            "display-name-starting-with-a-digit-is-recorded",
            Kind::Valid,
            app("1Alex"),
            recorded(1, Some("1Alex")),
        ),
        announce(
            "display-name-with-an-inner-space-is-recorded",
            Kind::Valid,
            app("Alex Smith"),
            recorded(1, Some("Alex Smith")),
        ),
        announce(
            "display-name-of-a-single-space-is-recorded",
            Kind::Valid,
            app(" "),
            recorded(1, Some(" ")),
        ),
        encode(
            "encode-refuses-a-display-name-of-65-bytes",
            Kind::Invalid,
            Some(&text(MAX_DISPLAY_NAME_BYTES + 1)),
            EncodeAction::Refused,
        ),
        encode(
            "encode-refuses-a-multibyte-display-name-one-over-the-cap",
            Kind::Invalid,
            Some(&format!("{sixty_four_multibyte}a")),
            EncodeAction::Refused,
        ),
        encode(
            "encode-refuses-a-display-name-with-an-escape-sequence",
            Kind::Invalid,
            Some("\u{1b}[2Jname"),
            EncodeAction::Refused,
        ),
        encode(
            "encode-refuses-a-display-name-with-a-bidi-override",
            Kind::Invalid,
            Some("Al\u{202E}ex"),
            EncodeAction::Refused,
        ),
        encode(
            "encode-refuses-a-display-name-with-a-zero-width-space",
            Kind::Invalid,
            Some("zero\u{200B}width"),
            EncodeAction::Refused,
        ),
        encode(
            "encode-refuses-a-display-name-with-a-newline",
            Kind::Invalid,
            Some("name\n"),
            EncodeAction::Refused,
        ),
        encode(
            "encode-emits-a-display-name-at-the-cap",
            Kind::Boundary,
            Some(&sixty_four),
            EncodeAction::Bytes(app(&sixty_four)),
        ),
        encode(
            "encode-emits-magic-version-and-name",
            Kind::Valid,
            Some("Alex"),
            EncodeAction::Bytes(vec![
                0x53, 0x43, 0x4f, 0x50, 0x45, 0x00, 0x01, 0x41, 0x6c, 0x65, 0x78,
            ]),
        ),
        encode(
            "encode-without-a-display-name-emits-magic-and-version-only",
            Kind::Valid,
            None,
            EncodeAction::Bytes(vec![0x53, 0x43, 0x4f, 0x50, 0x45, 0x00, 0x01]),
        ),
        encode(
            "encode-emits-a-multibyte-display-name-as-utf8",
            Kind::Valid,
            Some("Zoë"),
            EncodeAction::Bytes(app("Zoë")),
        ),
        row(
            "encode-emits-the-version-big-endian",
            Kind::Valid,
            Case::AnnounceEncode {
                version: 0x0102,
                display_name: None,
                expect: EncodeAction::Bytes(vec![0x53, 0x43, 0x4f, 0x50, 0x45, 0x01, 0x02]),
            },
        ),
        announce(
            "display-name-with-an-emoji-variation-selector-is-recorded",
            Kind::Valid,
            app("Alex \u{2764}\u{FE0F}"),
            recorded(1, Some("Alex \u{2764}\u{FE0F}")),
        ),
        announce(
            "display-name-with-a-text-variation-selector-is-recorded",
            Kind::Valid,
            app("a\u{FE00}b"),
            recorded(1, Some("a\u{FE00}b")),
        ),
        announce(
            "display-name-with-the-first-supplementary-variation-selector-is-recorded",
            Kind::Valid,
            app("a\u{E0100}b"),
            recorded(1, Some("a\u{E0100}b")),
        ),
        announce(
            "display-name-with-the-last-supplementary-variation-selector-is-recorded",
            Kind::Valid,
            app("a\u{E01EF}b"),
            recorded(1, Some("a\u{E01EF}b")),
        ),
        encode(
            "encode-keeps-an-emoji-variation-selector",
            Kind::Valid,
            Some("Alex \u{2764}\u{FE0F}"),
            EncodeAction::Bytes(app("Alex \u{2764}\u{FE0F}")),
        ),
        row(
            "display-text-drops-the-variation-selector-from-a-display-name",
            Kind::Valid,
            Case::Text {
                input: "Alex \u{2764}\u{FE0F}".to_string(),
                max_chars: DISPLAY_NAME_MAX_CHARS,
                expect: Some("Alex \u{2764}".to_string()),
            },
        ),
        policy(
            "policy-without-a-display-name-emits-none",
            Kind::Valid,
            None,
            None,
        ),
        policy(
            "policy-with-a-display-name-emits-it",
            Kind::Valid,
            Some("Alex"),
            Some("Alex"),
        ),
        row(
            "observed-announce-records-every-sighting-field",
            Kind::Valid,
            Case::Custom(|| {
                let (table, _tmp) = peer_table("conformance-ann-010");
                let peer = announced("alpha");
                let decoded = AnnounceAppData::decode(&app("Alex")).unwrap();
                table.observe(
                    PeerSighting {
                        display_name: decoded.display_name.clone(),
                        protocol_version: decoded.version,
                        ..sighting(&peer)
                    },
                    t(1_000),
                );
                let record = table.get(&peer.destination_hash).ok_or("not recorded")?;
                same(
                    "destination",
                    &record.destination_hash,
                    &peer.destination_hash,
                )?;
                same("identity", &record.identity_hash, &peer.identity_hash)?;
                same("name hash", &record.name_hash, &peer.name_hash)?;
                same("display name", record.display_name.as_deref(), Some("Alex"))?;
                same("version", record.protocol_version, 1)?;
                same("last seen", record.last_seen, t(1_000))
            }),
        ),
        row(
            "observed-announce-without-a-display-name-records-none",
            Kind::Valid,
            Case::Custom(|| {
                let (table, _tmp) = peer_table("conformance-ann-010-none");
                let peer = announced("alpha");
                table.observe(
                    PeerSighting {
                        display_name: AnnounceAppData::decode(&app("")).unwrap().display_name,
                        ..sighting(&peer)
                    },
                    t(1_000),
                );
                same(
                    "absent display name",
                    table
                        .get(&peer.destination_hash)
                        .and_then(|record| record.display_name),
                    None,
                )
            }),
        ),
        row(
            "wire-learned-incompatible-mark-is-rejudged-by-the-next-announce",
            Kind::Valid,
            Case::Custom(|| {
                let (table, _tmp) = peer_table("conformance-ann-011");
                let peer = announced("alpha");
                table.observe(sighting(&peer), t(1_000));
                table.mark_incompatible(&peer.destination_hash, 2);
                same(
                    "wire-learned mark",
                    table.get(&peer.destination_hash).unwrap().compatibility,
                    Compatibility::Incompatible { found: 2 },
                )?;
                table.observe(sighting(&peer), t(1_001));
                same(
                    "re-judged from the announce",
                    table.get(&peer.destination_hash).unwrap().compatibility,
                    Compatibility::Compatible,
                )
            }),
        ),
        row(
            "newer-announce-with-another-version-rejudges-as-incompatible",
            Kind::Valid,
            Case::Custom(|| {
                let (table, _tmp) = peer_table("conformance-ann-011-newer");
                let peer = announced("alpha");
                table.observe(sighting(&peer), t(1_000));
                table.observe(
                    PeerSighting {
                        protocol_version: 2,
                        ..sighting(&peer)
                    },
                    t(1_001),
                );
                same(
                    "a newer announce re-judges",
                    table.get(&peer.destination_hash).unwrap().compatibility,
                    Compatibility::Incompatible { found: 2 },
                )
            }),
        ),
    ]
}

// ---------------------------------------------------------------------------------------
// Propagation node announces
// ---------------------------------------------------------------------------------------

fn pn_row(name: &'static str, kind: Kind, app_data: Vec<u8>, expect: PnAction) -> Vector {
    row(
        name,
        kind,
        Case::PnAnnounce {
            app_data,
            propagation_name_hash: true,
            expect,
        },
    )
}

fn filed(enabled: bool, stamp_cost: u32, per_transfer_kb: u64) -> PnAction {
    PnAction::Filed {
        enabled,
        stamp_cost,
        per_transfer_kb,
    }
}

fn invalid(reason: &str) -> PnAction {
    PnAction::Refused(PropagationNodeError::InvalidAnnounce(reason.to_string()))
}

fn pn_vectors() -> Vec<Vector> {
    let with_cost = |cost: Value| pn(slots_with(5, costs(cost)));
    vec![
        pn_row(
            "pn-announce-with-seven-slots-is-filed",
            Kind::Valid,
            pn(slots()),
            REFERENCE_NODE,
        ),
        row(
            "pn-announce-under-a-foreign-name-hash-is-refused",
            Kind::Invalid,
            Case::PnAnnounce {
                app_data: pn(slots()),
                propagation_name_hash: false,
                expect: PnAction::Refused(PropagationNodeError::NotAPropagationNode),
            },
        ),
        row(
            "pn-announce-from-a-coyote-destination-is-refused",
            Kind::Invalid,
            Case::Custom(|| {
                let coyote = SingleOutputDestination::new(
                    *PrivateIdentity::new_from_rand(OsRng).as_identity(),
                    session_destination_name("0123456789abcdef0123456789abcdef"),
                )
                .desc;
                same(
                    "a Coyote destination",
                    PropagationNode::from_announce(&coyote, &pn(slots()))
                        .map(|node| node.stamp_cost),
                    Err(PropagationNodeError::NotAPropagationNode),
                )
            }),
        ),
        pn_row(
            "pn-announce-that-is-not-msgpack-is-malformed",
            Kind::Invalid,
            b"\xc1not msgpack".to_vec(),
            PnAction::Malformed,
        ),
        pn_row(
            "empty-pn-announce-is-malformed",
            Kind::Invalid,
            Vec::new(),
            PnAction::Malformed,
        ),
        pn_row(
            "pn-announce-that-is-an-integer-is-malformed",
            Kind::Invalid,
            packed(&Value::from(7)),
            PnAction::Malformed,
        ),
        pn_row(
            "pn-announce-that-is-a-string-is-malformed",
            Kind::Invalid,
            packed(&Value::from("node")),
            PnAction::Malformed,
        ),
        pn_row(
            "pn-announce-that-is-a-map-is-malformed",
            Kind::Invalid,
            packed(&Value::Map(vec![])),
            PnAction::Malformed,
        ),
        pn_row(
            "pn-announce-that-is-nil-is-malformed",
            Kind::Invalid,
            packed(&Value::Nil),
            PnAction::Malformed,
        ),
        pn_row(
            "pn-announce-truncated-inside-the-array-is-malformed",
            Kind::Invalid,
            vec![0x93, 0xc2],
            PnAction::Malformed,
        ),
        pn_row(
            "pn-announce-with-no-slots-is-malformed",
            Kind::Invalid,
            pn(Vec::new()),
            PnAction::Malformed,
        ),
        pn_row(
            "pn-announce-with-six-slots-is-malformed",
            Kind::Invalid,
            pn(slots()[..6].to_vec()),
            PnAction::Malformed,
        ),
        pn_row(
            "pn-announce-with-five-booleans-is-malformed",
            Kind::Invalid,
            pn(vec![Value::Boolean(false); 5]),
            PnAction::Malformed,
        ),
        pn_row(
            "pn-announce-with-exactly-seven-slots-is-filed",
            Kind::Boundary,
            pn(slots()),
            REFERENCE_NODE,
        ),
        pn_row(
            "pn-announce-first-slot-true-is-filed",
            Kind::Valid,
            pn(slots_with(0, Value::Boolean(true))),
            REFERENCE_NODE,
        ),
        pn_row(
            "pn-announce-first-slot-string-is-filed",
            Kind::Valid,
            pn(slots_with(0, Value::from("anything"))),
            REFERENCE_NODE,
        ),
        pn_row(
            "pn-announce-first-slot-nil-is-filed",
            Kind::Valid,
            pn(slots_with(0, Value::Nil)),
            REFERENCE_NODE,
        ),
        pn_row(
            "pn-announce-first-slot-array-is-filed",
            Kind::Valid,
            pn(slots_with(0, Value::Array(vec![Value::from(1)]))),
            REFERENCE_NODE,
        ),
        pn_row(
            "pn-announce-timebase-string-is-malformed",
            Kind::Invalid,
            pn(slots_with(1, Value::from("now"))),
            PnAction::Malformed,
        ),
        pn_row(
            "pn-announce-timebase-nil-is-malformed",
            Kind::Invalid,
            pn(slots_with(1, Value::Nil)),
            PnAction::Malformed,
        ),
        pn_row(
            "pn-announce-timebase-float-is-malformed",
            Kind::Invalid,
            pn(slots_with(1, Value::F64(1.7e9))),
            PnAction::Malformed,
        ),
        pn_row(
            "pn-announce-timebase-above-i64-max-is-malformed",
            Kind::Invalid,
            pn(slots_with(1, Value::from(u64::MAX))),
            PnAction::Malformed,
        ),
        pn_row(
            "pn-announce-negative-timebase-is-filed",
            Kind::Valid,
            pn(slots_with(1, Value::from(-5))),
            REFERENCE_NODE,
        ),
        pn_row(
            "pn-announce-timebase-at-i64-max-is-filed",
            Kind::Boundary,
            pn(slots_with(1, Value::from(i64::MAX))),
            REFERENCE_NODE,
        ),
        pn_row(
            "pn-announce-enabled-true-is-filed-as-enabled",
            Kind::Valid,
            pn(slots_with(2, Value::Boolean(true))),
            filed(true, 20, 128),
        ),
        pn_row(
            "pn-announce-enabled-false-is-filed-as-disabled",
            Kind::Valid,
            pn(slots_with(2, Value::Boolean(false))),
            filed(false, 20, 128),
        ),
        pn_row(
            "pn-announce-enabled-as-integer-1-is-malformed",
            Kind::Invalid,
            pn(slots_with(2, Value::from(1))),
            PnAction::Malformed,
        ),
        pn_row(
            "pn-announce-enabled-as-string-is-malformed",
            Kind::Invalid,
            pn(slots_with(2, Value::from("true"))),
            PnAction::Malformed,
        ),
        pn_row(
            "pn-announce-enabled-as-nil-is-malformed",
            Kind::Invalid,
            pn(slots_with(2, Value::Nil)),
            PnAction::Malformed,
        ),
        pn_row(
            "pn-announce-per-transfer-limit-of-256-is-filed",
            Kind::Valid,
            pn(slots_with(3, Value::from(256))),
            filed(true, 20, 256),
        ),
        pn_row(
            "pn-announce-per-transfer-limit-of-0-is-filed",
            Kind::Boundary,
            pn(slots_with(3, Value::from(0))),
            filed(true, 20, 0),
        ),
        pn_row(
            "pn-announce-per-transfer-limit-at-i64-max-is-filed",
            Kind::Boundary,
            pn(slots_with(3, Value::from(i64::MAX))),
            filed(true, 20, i64::MAX as u64),
        ),
        pn_row(
            "pn-announce-per-transfer-limit-as-string-is-malformed",
            Kind::Invalid,
            pn(slots_with(3, Value::from("128"))),
            PnAction::Malformed,
        ),
        pn_row(
            "pn-announce-per-transfer-limit-as-float-is-malformed",
            Kind::Invalid,
            pn(slots_with(3, Value::F64(128.0))),
            PnAction::Malformed,
        ),
        pn_row(
            "pn-announce-per-transfer-limit-as-nil-is-malformed",
            Kind::Invalid,
            pn(slots_with(3, Value::Nil)),
            PnAction::Malformed,
        ),
        pn_row(
            "pn-announce-per-transfer-limit-of-minus-5-is-refused",
            Kind::Invalid,
            pn(slots_with(3, Value::from(-5))),
            invalid("per-transfer limit is not a non-negative integer"),
        ),
        pn_row(
            "pn-announce-per-transfer-limit-of-minus-1-is-refused",
            Kind::Invalid,
            pn(slots_with(3, Value::from(-1))),
            invalid("per-transfer limit is not a non-negative integer"),
        ),
        pn_row(
            "pn-announce-per-sync-limit-as-string-is-malformed",
            Kind::Invalid,
            pn(slots_with(4, Value::from("x"))),
            PnAction::Malformed,
        ),
        pn_row(
            "pn-announce-per-sync-limit-as-nil-is-malformed",
            Kind::Invalid,
            pn(slots_with(4, Value::Nil)),
            PnAction::Malformed,
        ),
        pn_row(
            "pn-announce-per-sync-limit-as-boolean-is-malformed",
            Kind::Invalid,
            pn(slots_with(4, Value::Boolean(true))),
            PnAction::Malformed,
        ),
        pn_row(
            "pn-announce-negative-per-sync-limit-is-filed",
            Kind::Valid,
            pn(slots_with(4, Value::from(-1))),
            REFERENCE_NODE,
        ),
        pn_row(
            "pn-announce-costs-as-nil-is-malformed",
            Kind::Invalid,
            pn(slots_with(5, Value::Nil)),
            PnAction::Malformed,
        ),
        pn_row(
            "pn-announce-costs-as-a-bare-integer-is-malformed",
            Kind::Invalid,
            pn(slots_with(5, Value::from(20))),
            PnAction::Malformed,
        ),
        pn_row(
            "pn-announce-costs-as-a-map-is-malformed",
            Kind::Invalid,
            pn(slots_with(5, Value::Map(vec![]))),
            PnAction::Malformed,
        ),
        pn_row(
            "pn-announce-costs-as-an-empty-array-is-malformed",
            Kind::Invalid,
            pn(slots_with(5, Value::Array(vec![]))),
            PnAction::Malformed,
        ),
        pn_row(
            "pn-announce-costs-with-one-element-is-malformed",
            Kind::Invalid,
            pn(slots_with(5, Value::Array(vec![Value::from(20)]))),
            PnAction::Malformed,
        ),
        pn_row(
            "pn-announce-costs-with-two-elements-is-malformed",
            Kind::Invalid,
            pn(slots_with(
                5,
                Value::Array(vec![Value::from(20), Value::from(3)]),
            )),
            PnAction::Malformed,
        ),
        pn_row(
            "pn-announce-stamp-cost-as-string-is-malformed",
            Kind::Invalid,
            pn(slots_with(
                5,
                Value::Array(vec![Value::from("20"), Value::from(3), Value::from(18)]),
            )),
            PnAction::Malformed,
        ),
        pn_row(
            "pn-announce-second-cost-as-nil-is-malformed",
            Kind::Invalid,
            pn(slots_with(
                5,
                Value::Array(vec![Value::from(20), Value::Nil, Value::from(18)]),
            )),
            PnAction::Malformed,
        ),
        pn_row(
            "pn-announce-third-cost-as-float-is-malformed",
            Kind::Invalid,
            pn(slots_with(
                5,
                Value::Array(vec![Value::from(20), Value::from(3), Value::F64(18.0)]),
            )),
            PnAction::Malformed,
        ),
        pn_row(
            "pn-announce-costs-with-exactly-three-elements-is-filed",
            Kind::Boundary,
            pn(slots_with(5, costs(Value::from(20)))),
            REFERENCE_NODE,
        ),
        pn_row(
            "pn-announce-costs-with-a-fourth-element-is-filed",
            Kind::Valid,
            pn(slots_with(
                5,
                Value::Array(vec![
                    Value::from(20),
                    Value::from(3),
                    Value::from(18),
                    Value::from("more"),
                ]),
            )),
            REFERENCE_NODE,
        ),
        pn_row(
            "pn-announce-stamp-cost-of-20-is-filed-as-20",
            Kind::Valid,
            with_cost(Value::from(20)),
            filed(true, 20, 128),
        ),
        pn_row(
            "pn-announce-stamp-cost-of-13-is-filed-as-13",
            Kind::Valid,
            with_cost(Value::from(13)),
            filed(true, 13, 128),
        ),
        pn_row(
            "pn-announce-stamp-cost-of-0-is-filed-as-0",
            Kind::Boundary,
            with_cost(Value::from(0)),
            filed(true, 0, 128),
        ),
        pn_row(
            "pn-announce-stamp-cost-of-minus-1-is-refused",
            Kind::Invalid,
            with_cost(Value::from(-1)),
            PnAction::Refused(PropagationNodeError::NegativeStampCost(-1)),
        ),
        pn_row(
            "pn-announce-stamp-cost-at-i64-min-is-refused",
            Kind::Invalid,
            with_cost(Value::from(i64::MIN)),
            PnAction::Refused(PropagationNodeError::NegativeStampCost(i64::MIN)),
        ),
        pn_row(
            "pn-announce-stamp-cost-one-over-u32-max-is-refused",
            Kind::Invalid,
            with_cost(Value::from(u64::from(u32::MAX) + 1)),
            invalid("stamp cost does not fit a u32"),
        ),
        pn_row(
            "pn-announce-stamp-cost-at-i64-max-is-refused",
            Kind::Invalid,
            with_cost(Value::from(i64::MAX)),
            invalid("stamp cost does not fit a u32"),
        ),
        pn_row(
            "pn-announce-stamp-cost-at-u64-max-is-malformed",
            Kind::Invalid,
            with_cost(Value::from(u64::MAX)),
            PnAction::Malformed,
        ),
        pn_row(
            "pn-announce-stamp-cost-at-u32-max-is-filed",
            Kind::Boundary,
            with_cost(Value::from(u32::MAX)),
            filed(true, u32::MAX, 128),
        ),
        pn_row(
            "pn-announce-stamp-cost-over-the-accepted-cap-is-filed",
            Kind::Valid,
            with_cost(Value::from(MAX_ACCEPTED_STAMP_COST + 1)),
            filed(true, 27, 128),
        ),
        pn_row(
            "pn-announce-stamp-cost-at-the-accepted-cap-is-filed",
            Kind::Boundary,
            with_cost(Value::from(MAX_ACCEPTED_STAMP_COST)),
            filed(true, 26, 128),
        ),
        pn_row(
            "pn-announce-stamp-cost-of-1000-is-filed-as-1000",
            Kind::Valid,
            with_cost(Value::from(1_000)),
            filed(true, 1_000, 128),
        ),
        pn_row(
            "pn-announce-metadata-as-an-array-is-malformed",
            Kind::Invalid,
            pn(slots_with(6, Value::Array(vec![]))),
            PnAction::Malformed,
        ),
        pn_row(
            "pn-announce-metadata-as-nil-is-malformed",
            Kind::Invalid,
            pn(slots_with(6, Value::Nil)),
            PnAction::Malformed,
        ),
        pn_row(
            "pn-announce-metadata-as-a-string-is-malformed",
            Kind::Invalid,
            pn(slots_with(6, Value::from("meta"))),
            PnAction::Malformed,
        ),
        pn_row(
            "pn-announce-metadata-as-an-integer-is-malformed",
            Kind::Invalid,
            pn(slots_with(6, Value::from(7))),
            PnAction::Malformed,
        ),
        pn_row(
            "pn-announce-metadata-with-an-entry-is-filed",
            Kind::Valid,
            pn(slots_with(
                6,
                Value::Map(vec![(Value::from(1), Value::from("Node"))]),
            )),
            REFERENCE_NODE,
        ),
        pn_row(
            "pn-announce-with-an-eighth-slot-is-filed",
            Kind::Valid,
            pn([slots(), vec![Value::from("extra")]].concat()),
            REFERENCE_NODE,
        ),
        pn_row(
            "pn-announce-with-three-extra-slots-is-filed",
            Kind::Valid,
            pn([
                slots(),
                vec![Value::Nil, Value::from(1), Value::Map(vec![])],
            ]
            .concat()),
            REFERENCE_NODE,
        ),
        row(
            "pn-table-at-the-cap-evicts-the-least-recently-heard",
            Kind::Boundary,
            Case::Custom(|| {
                let table = PropagationNodeTable::new();
                let mut nodes = Vec::new();
                for index in 0..PROPAGATION_NODE_TABLE_MAX_ENTRIES {
                    let node = propagation_node(20, 128);
                    nodes.push(node.destination.address_hash.to_hex_string());
                    table.observe(node, 1, t(1_000 + index as u64));
                }
                same(
                    "at the cap",
                    table.snapshot().len(),
                    PROPAGATION_NODE_TABLE_MAX_ENTRIES,
                )?;
                table.observe(propagation_node(20, 128), 1, t(5_000));
                let kept: Vec<String> = table
                    .snapshot()
                    .into_iter()
                    .map(|record| record.node.destination.address_hash.to_hex_string())
                    .collect();
                same(
                    "still at the cap",
                    kept.len(),
                    PROPAGATION_NODE_TABLE_MAX_ENTRIES,
                )?;
                ensure(
                    !kept.contains(&nodes[0]),
                    "the least recently heard node was kept",
                )?;
                ensure(
                    nodes[1..].iter().all(|hash| kept.contains(hash)),
                    "a fresher node was evicted",
                )
            }),
        ),
        row(
            "pn-table-selects-a-node-until-its-ttl-runs-out",
            Kind::Boundary,
            Case::Custom(|| {
                let node = propagation_node(20, 128);
                let hash = node.destination.address_hash.to_hex_string();
                let heard = PropagationNodeTable::new();
                heard.observe(
                    node.clone(),
                    1,
                    SystemTime::now() - PROPAGATION_NODE_TTL + Duration::from_secs(60),
                );
                same(
                    "selected a minute before the ttl runs out",
                    heard
                        .select()
                        .map(|node| node.destination.address_hash.to_hex_string()),
                    Ok(hash),
                )?;
                let aged = PropagationNodeTable::new();
                aged.observe(node, 1, SystemTime::now() - PROPAGATION_NODE_TTL);
                same(
                    "skipped once the ttl has run out",
                    aged.select()
                        .map(|node| node.destination.address_hash.to_hex_string()),
                    Err(NodeSelectionError::NoPropagationNode),
                )
            }),
        ),
        row(
            "pn-table-selects-the-fewest-hops-then-the-most-recent",
            Kind::Valid,
            Case::Custom(|| {
                let table = PropagationNodeTable::new();
                let far = propagation_node(20, 128);
                let near_old = propagation_node(20, 128);
                let near_new = propagation_node(20, 128);
                let expected = near_new.destination.address_hash.to_hex_string();
                let now = SystemTime::now();
                table.observe(far, 1, now);
                table.observe(near_old, 0, now - Duration::from_secs(8_000));
                table.observe(near_new, 0, now - Duration::from_secs(7_000));
                same(
                    "fewest hops, most recent first",
                    table
                        .select()
                        .map(|node| node.destination.address_hash.to_hex_string()),
                    Ok(expected),
                )
            }),
        ),
        pn_row(
            "pn-announce-with-trailing-bytes-is-filed",
            Kind::Valid,
            [pn(slots()), b"trailing".to_vec()].concat(),
            REFERENCE_NODE,
        ),
        pn_row(
            "pn-announce-with-a-trailing-invalid-msgpack-byte-is-filed",
            Kind::Valid,
            [pn(slots()), vec![0xc1]].concat(),
            REFERENCE_NODE,
        ),
        pn_row(
            "pn-announce-with-a-trailing-second-announce-files-the-first",
            Kind::Valid,
            [pn(slots()), pn(slots_with(5, costs(Value::from(-1))))].concat(),
            REFERENCE_NODE,
        ),
    ]
}

// ---------------------------------------------------------------------------------------
// Canonical forms
// ---------------------------------------------------------------------------------------

fn text_row(
    name: &'static str,
    kind: Kind,
    input: &str,
    max_chars: usize,
    expect: Option<&str>,
) -> Vector {
    row(
        name,
        kind,
        Case::Text {
            input: input.to_string(),
            max_chars,
            expect: expect.map(str::to_string),
        },
    )
}

fn hash_row(
    name: &'static str,
    kind: Kind,
    input: &'static str,
    expect: Option<&'static str>,
) -> Vector {
    row(name, kind, Case::HashText { input, expect })
}

fn canon_vectors() -> Vec<Vector> {
    vec![
        row(
            "hashes-are-rendered-as-lowercase-hex-of-the-full-width",
            Kind::Valid,
            Case::Custom(|| {
                same(
                    "hex_lower",
                    hex_lower(&[0x00, 0xab, 0xff]),
                    "00abff".to_string(),
                )?;
                let hash = AddressHash::new_from_rand(OsRng);
                same(
                    "transport hex",
                    hash.to_hex_string(),
                    hex_lower(hash.as_slice()),
                )?;
                let peer = announced("alpha");
                for hash in [&peer.destination_hash, &peer.identity_hash, &peer.name_hash] {
                    ensure(
                        hash.bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
                        format!("{hash} is not lowercase hex"),
                    )?;
                }
                same("destination digits", peer.destination_hash.len(), 32)?;
                same("identity digits", peer.identity_hash.len(), 32)?;
                same("name hash digits", peer.name_hash.len(), 20)
            }),
        ),
        hash_row(
            "hash-text-folds-uppercase-hex-to-lowercase",
            Kind::Valid,
            "ABCDEF0123456789ABCDEF0123456789",
            Some("abcdef0123456789abcdef0123456789"),
        ),
        hash_row(
            "hash-text-keeps-lowercase-hex-as-is",
            Kind::Boundary,
            "abcdef0123456789abcdef0123456789",
            Some("abcdef0123456789abcdef0123456789"),
        ),
        hash_row(
            "hash-text-folds-a-single-uppercase-digit",
            Kind::Valid,
            "0000000000000000000000000000000F",
            Some("0000000000000000000000000000000f"),
        ),
        hash_row(
            "hash-text-of-31-digits-is-refused",
            Kind::Invalid,
            "abcdef0123456789abcdef012345678",
            None,
        ),
        hash_row(
            "hash-text-of-33-digits-is-refused",
            Kind::Invalid,
            "abcdef0123456789abcdef0123456789a",
            None,
        ),
        hash_row(
            "hash-text-with-a-non-hex-letter-is-refused",
            Kind::Invalid,
            "abcdef0123456789abcdef012345678g",
            None,
        ),
        hash_row(
            "hash-text-with-a-trailing-space-is-refused",
            Kind::Invalid,
            "abcdef0123456789abcdef012345678 ",
            None,
        ),
        hash_row(
            "hash-text-with-a-leading-space-is-refused",
            Kind::Invalid,
            " abcdef0123456789abcdef012345678",
            None,
        ),
        hash_row(
            "hash-text-with-a-0x-prefix-is-refused",
            Kind::Invalid,
            "0xbcdef0123456789abcdef0123456789",
            None,
        ),
        hash_row(
            "hash-text-with-a-non-ascii-character-is-refused",
            Kind::Invalid,
            "abcdef0123456789abcdef01234567é",
            None,
        ),
        hash_row("empty-hash-text-is-refused", Kind::Invalid, "", None),
        row(
            "trust-list-with-a-non-canonical-hash-does-not-open",
            Kind::Invalid,
            Case::Custom(|| {
                for (what, list) in [
                    (
                        "uppercase identity",
                        TrustList::default().identity(&IDENTITY_A.to_ascii_uppercase(), false),
                    ),
                    (
                        "uppercase destination",
                        TrustList::default()
                            .destination(&DESTINATION_A.to_ascii_uppercase(), IDENTITY_A),
                    ),
                    (
                        "short blocked identity",
                        TrustList::default().block(&IDENTITY_A[..31]),
                    ),
                    (
                        "non-hex denied destination",
                        TrustList::default().deny("zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz"),
                    ),
                ] {
                    let tmp = TempDir::new("conformance-canon-003");
                    list.write(&tmp.path);
                    let err = match TrustStore::open(&tmp.path) {
                        Ok(_) => return Err(format!("a trust list with a {what} key opened")),
                        Err(err) => err.to_string(),
                    };
                    ensure(err.contains("non-canonical hash"), format!("{what}: {err}"))?;
                }
                Ok(())
            }),
        ),
        row(
            "trust-list-with-canonical-hash-keys-opens-and-authorizes",
            Kind::Valid,
            Case::Custom(|| {
                let tmp = TempDir::new("conformance-canon-003-ok");
                TrustList::default()
                    .destination(DESTINATION_A, IDENTITY_A)
                    .deny(DESTINATION_B)
                    .block(IDENTITY_B)
                    .write(&tmp.path);
                let store = TrustStore::open(&tmp.path).map_err(|err| err.to_string())?;
                same(
                    "trusted",
                    store.authorize(IDENTITY_A, DESTINATION_A),
                    verdict(Decision::Allow, Rule::DestinationTrusted),
                )?;
                same(
                    "denied",
                    store.authorize(IDENTITY_A, DESTINATION_B),
                    verdict(Decision::Refuse, Rule::DestinationDenied),
                )?;
                same(
                    "blocked",
                    store.authorize(IDENTITY_B, DESTINATION_A),
                    verdict(Decision::Refuse, Rule::IdentityBlocked),
                )
            }),
        ),
        row(
            "uppercase-identity-and-destination-match-a-lowercase-trust-entry",
            Kind::Valid,
            Case::Trust {
                list: TrustList::default().destination(DESTINATION_A, IDENTITY_A),
                identity: "0A0A0A0A0A0A0A0A0A0A0A0A0A0A0A0A",
                destination: "D1D1D1D1D1D1D1D1D1D1D1D1D1D1D1D1",
                expect: verdict(Decision::Allow, Rule::DestinationTrusted),
            },
        ),
        row(
            "identity-off-by-one-digit-misses-the-trust-entry",
            Kind::Invalid,
            Case::Trust {
                list: TrustList::default().destination(DESTINATION_A, IDENTITY_A),
                identity: "0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0b",
                destination: DESTINATION_A,
                expect: verdict(Decision::Refuse, Rule::DefaultClosed),
            },
        ),
        row(
            "identity-of-34-digits-does-not-match-the-trust-entry",
            Kind::Invalid,
            Case::Trust {
                list: TrustList::default().destination(DESTINATION_A, IDENTITY_A),
                identity: "0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a",
                destination: DESTINATION_A,
                expect: verdict(Decision::Refuse, Rule::DefaultClosed),
            },
        ),
        text_row(
            "display-text-drops-a-color-escape-sequence",
            Kind::Valid,
            "\u{1b}[31mred\u{1b}[0m",
            64,
            Some("red"),
        ),
        text_row(
            "display-text-drops-an-osc-sequence-ended-by-bel",
            Kind::Valid,
            "\u{1b}]0;title\u{7}name",
            64,
            Some("name"),
        ),
        text_row(
            "display-text-drops-an-osc-sequence-ended-by-string-terminator",
            Kind::Valid,
            "\u{1b}]0;title\u{1b}\\name",
            64,
            Some("name"),
        ),
        text_row(
            "display-text-drops-a-lone-escape-introducer",
            Kind::Valid,
            "\u{1b}Xab",
            64,
            Some("ab"),
        ),
        text_row(
            "display-text-turns-a-tab-into-a-space",
            Kind::Valid,
            "a\tb",
            64,
            Some("a b"),
        ),
        text_row(
            "display-text-turns-crlf-into-two-spaces",
            Kind::Valid,
            "a\r\nb",
            64,
            Some("a  b"),
        ),
        text_row(
            "display-text-turns-unicode-separators-into-spaces",
            Kind::Valid,
            "one\u{2028}two\u{2029}three",
            64,
            Some("one two three"),
        ),
        text_row(
            "display-text-drops-a-zero-width-space",
            Kind::Valid,
            "zero\u{200B}width",
            64,
            Some("zerowidth"),
        ),
        text_row(
            "display-text-drops-a-bidi-override",
            Kind::Valid,
            "Al\u{202E}ex",
            64,
            Some("Alex"),
        ),
        text_row(
            "display-text-drops-a-soft-hyphen",
            Kind::Valid,
            "so\u{00AD}ft",
            64,
            Some("soft"),
        ),
        text_row(
            "display-text-drops-a-tag-character",
            Kind::Valid,
            "a\u{E0041}b",
            64,
            Some("ab"),
        ),
        text_row(
            "display-text-drops-variation-selectors",
            Kind::Valid,
            "a\u{FE0F}b\u{E0100}c",
            64,
            Some("abc"),
        ),
        text_row(
            "display-text-trims-surrounding-spaces",
            Kind::Valid,
            "  hi  ",
            64,
            Some("hi"),
        ),
        text_row(
            "display-text-trims-surrounding-whitespace-after-cleaning",
            Kind::Valid,
            "\t hi \n",
            64,
            Some("hi"),
        ),
        text_row(
            "display-text-truncates-by-characters-not-bytes",
            Kind::Boundary,
            "héllo",
            3,
            Some("hél"),
        ),
        text_row(
            "display-text-truncates-emoji-by-characters",
            Kind::Boundary,
            "🌊🌊🌊",
            2,
            Some("🌊🌊"),
        ),
        text_row(
            "display-text-at-the-cap-is-kept-whole",
            Kind::Boundary,
            "abc",
            3,
            Some("abc"),
        ),
        text_row(
            "display-text-trims-the-space-left-by-truncation",
            Kind::Boundary,
            "ab cd",
            3,
            Some("ab"),
        ),
        text_row(
            "display-text-trims-the-spaces-left-by-truncation",
            Kind::Boundary,
            "ab  c",
            4,
            Some("ab"),
        ),
        text_row("empty-display-text-is-refused", Kind::Invalid, "", 64, None),
        text_row(
            "display-text-of-only-spaces-is-refused",
            Kind::Invalid,
            "   ",
            64,
            None,
        ),
        text_row(
            "display-text-of-only-invisible-characters-is-refused",
            Kind::Invalid,
            "\u{200B}\u{FEFF}",
            64,
            None,
        ),
        text_row(
            "display-text-of-only-an-escape-sequence-is-refused",
            Kind::Invalid,
            "\u{1b}[2J",
            64,
            None,
        ),
        text_row(
            "display-text-of-a-lone-escape-is-refused",
            Kind::Invalid,
            "\u{1b}",
            64,
            None,
        ),
        text_row(
            "display-text-of-only-a-variation-selector-is-refused",
            Kind::Invalid,
            "\u{FE0F}",
            64,
            None,
        ),
        row(
            "card-display-name-is-cleaned-to-display-text",
            Kind::Valid,
            Case::Card {
                value: set(
                    card_value(),
                    "display_name",
                    Value::from("\u{1b}[2J Al\u{202E}ex\t"),
                ),
                expect: accepted(StatusCard {
                    display_name: Some("Alex".to_string()),
                    ..minimal_card()
                }),
            },
        ),
        row(
            "integers-are-packed-in-the-smallest-msgpack-width",
            Kind::Valid,
            Case::Custom(|| {
                same("1", packed(&Value::from(1u64)), vec![0x01])?;
                same("127", packed(&Value::from(127u64)), vec![0x7f])?;
                same("128", packed(&Value::from(128u64)), vec![0xcc, 0x80])?;
                same("0xf1", packed(&Value::from(0xf1u8)), vec![0xcc, 0xf1])?;
                same("255", packed(&Value::from(255u64)), vec![0xcc, 0xff])?;
                same("256", packed(&Value::from(256u64)), vec![0xcd, 0x01, 0x00])?;
                same(
                    "65535",
                    packed(&Value::from(65_535u64)),
                    vec![0xcd, 0xff, 0xff],
                )?;
                same(
                    "65536",
                    packed(&Value::from(65_536u64)),
                    vec![0xce, 0x00, 0x01, 0x00, 0x00],
                )?;
                same(
                    "2^32",
                    packed(&Value::from(1u64 << 32)),
                    vec![0xcf, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00],
                )?;
                same(
                    "card v",
                    packed(&minimal_card().to_value())[..4].to_vec(),
                    vec![0x83, 0xa1, b'v', 0x01],
                )
            }),
        ),
        row(
            "wider-than-minimal-integer-widths-are-accepted-on-decode",
            Kind::Valid,
            Case::Custom(|| {
                // {v: uint16 1, state: {code: uint32 1}, served_at_secs: uint64 SERVED_AT}
                let mut bytes = vec![0x83, 0xa1, b'v', 0xcd, 0x00, 0x01, 0xa5];
                bytes.extend_from_slice(b"state");
                bytes.extend_from_slice(&[0x81, 0xa4]);
                bytes.extend_from_slice(b"code");
                bytes.extend_from_slice(&[0xce, 0x00, 0x00, 0x00, 0x01, 0xae]);
                bytes.extend_from_slice(b"served_at_secs");
                bytes.push(0xcf);
                bytes.extend_from_slice(&SERVED_AT.to_be_bytes());
                same(
                    "card",
                    StatusCard::from_value(&unpacked(&bytes)),
                    Ok(minimal_card()),
                )?;
                let wide_v = set(body_value(), "v", unpacked(&[0xcf, 0, 0, 0, 0, 0, 0, 0, 1]));
                same("body v", from_request_body(&wide_v), Ok(body()))?;
                let wide_code = set(card_value(), "state", state(unpacked(&[0xcd, 0x00, 0x02])));
                same(
                    "state.code",
                    StatusCard::from_value(&wide_code).map(|card| card.state.code),
                    Ok(STATE_WORKING),
                )
            }),
        ),
        row(
            "maximal-card-is-emitted-in-registered-key-order",
            Kind::Valid,
            Case::CardEncode {
                card: maximal_card(),
                expect: map(vec![
                    ("v", Value::from(1u64)),
                    ("display_name", Value::from(text(DISPLAY_NAME_MAX_CHARS))),
                    ("session", Value::from(text(NAME_MAX_CHARS))),
                    ("person_name", Value::from(text(NAME_MAX_CHARS))),
                    ("objective", Value::from(text(OBJECTIVE_MAX_CHARS))),
                    (
                        "state",
                        map(vec![
                            ("code", Value::from(STATE_WORKING)),
                            ("since_secs", Value::from(60u64)),
                        ]),
                    ),
                    (
                        "repo",
                        map(vec![
                            ("name", Value::from(text(REPO_NAME_MAX_CHARS))),
                            ("branch", Value::from(text(BRANCH_MAX_CHARS))),
                        ]),
                    ),
                    (
                        "todo",
                        map(vec![
                            ("goal", Value::from(text(TODO_GOAL_MAX_CHARS))),
                            ("done", Value::from(3u32)),
                            ("total", Value::from(7u32)),
                        ]),
                    ),
                    ("about", Value::from(text(ABOUT_MAX_CHARS))),
                    ("caps", Value::Array(vec![Value::from("fetch")])),
                    ("snapshot_age_secs", Value::from(5u64)),
                    ("served_at_secs", Value::from(SERVED_AT)),
                ]),
            },
        ),
        row(
            "message-body-is-emitted-in-registered-key-order",
            Kind::Valid,
            Case::MessageBodyEncode {
                message: OutboundPeer::new(
                    PeerKind::Reply,
                    "the answer",
                    Some("Re: question"),
                    Some("q-1"),
                    Some(serde_json::json!({ "n": 1 })),
                )
                .unwrap(),
                timestamp: 1_700_000_000.5,
                expect_keys: vec![
                    "v",
                    "kind",
                    "id",
                    "in_reply_to",
                    "title",
                    "content",
                    "fields",
                    "ts",
                ],
            },
        ),
        row(
            "acknowledgement-knock-and-lxmf-data-are-emitted-in-key-order",
            Kind::Valid,
            Case::Custom(|| {
                same(
                    "acknowledgement",
                    keys_of(&received_reply("m-1")),
                    vec!["received", "id"],
                )?;
                same(
                    "knock body",
                    keys_of(&KnockIntro::new("hi").unwrap().to_request_body()),
                    vec!["intro"],
                )?;
                let stored = peer_lxmf_message(
                    &OutboundPeer::new(
                        PeerKind::Ask,
                        "q",
                        None,
                        Some("m-0"),
                        Some(serde_json::json!({})),
                    )
                    .unwrap(),
                    &OriginName(ORIGIN),
                );
                let Some(Value::Map(fields)) = &stored.fields else {
                    return Err("LXMF fields are not a map".to_string());
                };
                same(
                    "custom data",
                    keys_of(&fields[1].1),
                    vec!["kind", "id", "in_reply_to", "name_hash", "fields"],
                )
            }),
        ),
        row(
            "card-with-keys-in-any-order-is-accepted",
            Kind::Valid,
            Case::Card {
                value: map(vec![
                    ("served_at_secs", Value::from(SERVED_AT)),
                    (
                        "todo",
                        map(vec![
                            ("total", Value::from(7u32)),
                            ("done", Value::from(3u32)),
                            ("goal", Value::from("ship")),
                        ]),
                    ),
                    (
                        "state",
                        map(vec![
                            ("since_secs", Value::from(60u64)),
                            ("code", Value::from(STATE_WORKING)),
                        ]),
                    ),
                    ("display_name", Value::from("Alex")),
                    ("v", Value::from(1u64)),
                ]),
                expect: accepted(StatusCard {
                    display_name: Some("Alex".to_string()),
                    state: CardState {
                        code: STATE_WORKING,
                        since_secs: Some(60),
                    },
                    todo: Some(CardTodo {
                        goal: Some("ship".to_string()),
                        done: 3,
                        total: 7,
                    }),
                    ..minimal_card()
                }),
            },
        ),
        row(
            "message-body-with-keys-in-any-order-is-accepted",
            Kind::Valid,
            Case::MessageBody {
                value: map(vec![
                    ("ts", Value::F64(1.5)),
                    ("content", Value::from("hi")),
                    ("id", Value::from("m-1")),
                    ("kind", Value::from("message")),
                    ("v", Value::from(1u64)),
                ]),
                expect: accepted_body(body()),
            },
        ),
        row(
            "acknowledgement-with-keys-in-any-order-is-accepted",
            Kind::Valid,
            Case::Ack {
                value: map(vec![
                    ("id", Value::from("m-1")),
                    ("received", Value::from(true)),
                ]),
                id: "m-1",
                expect: true,
            },
        ),
        row(
            "message-body-strings-sent-as-binary-are-refused",
            Kind::Invalid,
            Case::MessageBody {
                value: set(
                    set(
                        set(
                            set(
                                set(body_value(), "kind", Value::Binary(b"ask".to_vec())),
                                "id",
                                Value::Binary(b"bin-id".to_vec()),
                            ),
                            "in_reply_to",
                            Value::Binary(b"m-0".to_vec()),
                        ),
                        "title",
                        Value::Binary(b"t".to_vec()),
                    ),
                    "content",
                    Value::Binary(vec![0xff, b'h', b'i']),
                ),
                expect: refused(KIND_ERR),
            },
        ),
        row(
            "lxmf-custom-data-strings-sent-as-binary-are-malformed",
            Kind::Invalid,
            Case::LxmfPeer {
                message: peer_inbound(lxmf_fields(
                    Some(Value::Binary(PEER_MESSAGE_TYPE.as_bytes().to_vec())),
                    Some(map(vec![
                        ("kind", Value::Binary(b"reply".to_vec())),
                        ("id", Value::Binary(b"m-1".to_vec())),
                        ("in_reply_to", Value::Binary(b"m-0".to_vec())),
                        ("name_hash", Value::Binary(ORIGIN.to_vec())),
                    ])),
                )),
                expect: peer_malformed("kind is missing or unknown"),
            },
        ),
        row(
            "lxmf-knock-type-sent-as-binary-is-read",
            Kind::Valid,
            Case::LxmfKnock {
                message: knock_inbound(
                    lxmf_fields(
                        Some(Value::Binary(KNOCK_TYPE.as_bytes().to_vec())),
                        Some(knock_data()),
                    ),
                    b"hi",
                ),
                expect: knock(Some("hi")),
            },
        ),
        row(
            "signed-msgpack-integers-are-accepted-where-unsigned-are-expected",
            Kind::Valid,
            Case::Custom(|| {
                let int8_one = unpacked(&[0xd0, 0x01]);
                let int32_two = unpacked(&[0xd2, 0x00, 0x00, 0x00, 0x02]);
                let card = set(
                    set(card_value(), "v", int8_one.clone()),
                    "state",
                    state(int32_two),
                );
                same(
                    "card from the int family",
                    StatusCard::from_value(&card),
                    Ok(StatusCard {
                        state: CardState {
                            code: STATE_WORKING,
                            since_secs: None,
                        },
                        ..minimal_card()
                    }),
                )?;
                same(
                    "body v from the int family",
                    from_request_body(&set(body_value(), "v", int8_one)),
                    Ok(body()),
                )?;
                same(
                    "refusal code from the int family",
                    RefusalCode::from_wire(&unpacked(&[0xd1, 0x00, 0xf4])),
                    Some(RefusalCode::InvalidData),
                )
            }),
        ),
        row(
            "card-with-a-duplicate-top-level-key-keeps-the-first",
            Kind::Valid,
            Case::Card {
                value: with(
                    with(
                        set(card_value(), "display_name", Value::from("first")),
                        "display_name",
                        Value::from("second"),
                    ),
                    "state",
                    state(Value::from(STATE_WORKING)),
                ),
                expect: accepted(StatusCard {
                    display_name: Some("first".to_string()),
                    ..minimal_card()
                }),
            },
        ),
        row(
            "card-with-a-duplicate-sub-map-key-keeps-the-first",
            Kind::Valid,
            Case::Card {
                value: set(
                    card_value(),
                    "repo",
                    Value::Map(vec![
                        (Value::from("name"), Value::from("first")),
                        (Value::from("name"), Value::from("second")),
                    ]),
                ),
                expect: accepted(StatusCard {
                    repo: Some(repo("first", None)),
                    ..minimal_card()
                }),
            },
        ),
        row(
            "message-body-with-a-duplicate-key-keeps-the-first",
            Kind::Valid,
            Case::MessageBody {
                value: with(
                    with(body_value(), "title", Value::from("first")),
                    "title",
                    Value::from("second"),
                ),
                expect: accepted_body(PeerBody {
                    title: Some("first".to_string()),
                    ..body()
                }),
            },
        ),
        row(
            "message-body-fields-with-a-duplicate-key-keep-the-last",
            Kind::Valid,
            Case::MessageBody {
                value: set(
                    body_value(),
                    "fields",
                    Value::Map(vec![
                        (Value::from("k"), Value::from(1)),
                        (Value::from("k"), Value::from(2)),
                    ]),
                ),
                expect: accepted_body(PeerBody {
                    fields: Some(serde_json::json!({ "k": 2 })),
                    ..body()
                }),
            },
        ),
        row(
            "knock-body-with-a-duplicate-intro-keeps-the-first",
            Kind::Valid,
            Case::KnockBody {
                body: Some(map(vec![
                    ("intro", Value::from("first")),
                    ("intro", Value::from("second")),
                ])),
                expect: Some("first".to_string()),
            },
        ),
        row(
            "acknowledgement-with-a-duplicate-id-matches-the-first",
            Kind::Valid,
            Case::Ack {
                value: with(received_reply("m-1"), "id", Value::from("m-2")),
                id: "m-1",
                expect: true,
            },
        ),
        row(
            "acknowledgement-with-a-duplicate-id-does-not-match-the-second",
            Kind::Valid,
            Case::Ack {
                value: with(received_reply("m-1"), "id", Value::from("m-2")),
                id: "m-2",
                expect: false,
            },
        ),
        row(
            "lxmf-custom-data-with-a-duplicate-id-keeps-the-first",
            Kind::Valid,
            Case::LxmfPeer {
                message: peer_inbound(peer_fields(with(peer_data(), "id", Value::from("m-2")))),
                expect: peer(PeerKind::Message, "m-1", None),
            },
        ),
        row(
            "lxmf-knock-with-a-duplicate-name-hash-keeps-the-first",
            Kind::Valid,
            Case::LxmfKnock {
                message: knock_inbound(
                    knock_fields(with(
                        knock_data(),
                        "name_hash",
                        Value::Binary(vec![9; NAME_HASH_LEN]),
                    )),
                    b"hi",
                ),
                expect: knock(Some("hi")),
            },
        ),
        row(
            "minimal-card-is-emitted-without-a-duplicate-key",
            Kind::Valid,
            Case::CardEncode {
                card: minimal_card(),
                expect: card_value(),
            },
        ),
        row(
            "full-message-body-is-emitted-without-a-duplicate-key",
            Kind::Valid,
            Case::MessageBodyEncode {
                message: OutboundPeer::new(
                    PeerKind::Message,
                    "hi",
                    Some("t"),
                    Some("m-0"),
                    Some(serde_json::json!({ "a": 1, "b": [2] })),
                )
                .unwrap(),
                timestamp: 2.0,
                expect_keys: vec![
                    "v",
                    "kind",
                    "id",
                    "in_reply_to",
                    "title",
                    "content",
                    "fields",
                    "ts",
                ],
            },
        ),
    ]
}

// ---------------------------------------------------------------------------------------
// Extensibility and the code-point registry
// ---------------------------------------------------------------------------------------

fn ext_vectors() -> Vec<Vector> {
    vec![
        row(
            "card-with-unknown-keys-at-every-level-is-accepted",
            Kind::Valid,
            Case::Card {
                value: with(
                    with(
                        set(
                            set(
                                card_value(),
                                "state",
                                map(vec![
                                    ("code", Value::from(STATE_IDLE)),
                                    ("mood", Value::from("fine")),
                                ]),
                            ),
                            "repo",
                            map(vec![
                                ("name", Value::from("coyote")),
                                ("remote", Value::from("origin")),
                            ]),
                        ),
                        "plan",
                        map(vec![("title", Value::from("Ship"))]),
                    ),
                    "x-experimental",
                    Value::Map(vec![]),
                ),
                expect: accepted(StatusCard {
                    repo: Some(repo("coyote", None)),
                    ..minimal_card()
                }),
            },
        ),
        row(
            "card-string-plan-is-malformed",
            Kind::Invalid,
            Case::Card {
                value: set(card_value(), "plan", Value::from("Ship")),
                expect: malformed("`plan` is not a map"),
            },
        ),
        row(
            "card-integer-plan-is-malformed",
            Kind::Invalid,
            Case::Card {
                value: set(card_value(), "plan", Value::from(1)),
                expect: malformed("`plan` is not a map"),
            },
        ),
        row(
            "message-body-with-an-unknown-key-is-accepted-without-it",
            Kind::Valid,
            Case::MessageBody {
                value: with(body_value(), "priority", Value::from(9)),
                expect: accepted_body(body()),
            },
        ),
        row(
            "knock-body-with-an-unknown-key-is-accepted-without-it",
            Kind::Valid,
            Case::KnockBody {
                body: Some(map(vec![
                    ("intro", Value::from("hi")),
                    ("reason", Value::from("collab")),
                ])),
                expect: Some("hi".to_string()),
            },
        ),
        row(
            "lxmf-knock-with-an-unknown-custom-key-is-accepted",
            Kind::Valid,
            Case::LxmfKnock {
                message: knock_inbound(
                    knock_fields(with(knock_data(), "extra", Value::from(1))),
                    b"hi",
                ),
                expect: knock(Some("hi")),
            },
        ),
        row(
            "lxmf-peer-message-with-an-unknown-custom-key-is-accepted",
            Kind::Valid,
            Case::LxmfPeer {
                message: peer_inbound(peer_fields(with(peer_data(), "extra", Value::from(1)))),
                expect: peer(PeerKind::Message, "m-1", None),
            },
        ),
        row(
            "message-body-with-an-unknown-kind-is-invalid-data",
            Kind::Invalid,
            Case::MessageBody {
                value: set(body_value(), "kind", Value::from("shout")),
                expect: BodyAction::InvalidData("kind is missing or unknown"),
            },
        ),
        row(
            "lxmf-peer-message-with-an-unknown-kind-is-malformed",
            Kind::Invalid,
            Case::LxmfPeer {
                message: peer_inbound(peer_fields(set(peer_data(), "kind", Value::from("shout")))),
                expect: PeerLxmf::Malformed("kind is missing or unknown"),
            },
        ),
        row(
            "card-with-an-unregistered-state-code-is-accepted-as-is",
            Kind::Valid,
            Case::Card {
                value: set(card_value(), "state", state(Value::from(7u8))),
                expect: accepted(StatusCard {
                    state: CardState {
                        code: 7,
                        since_secs: None,
                    },
                    ..minimal_card()
                }),
            },
        ),
        row(
            "unregistered-negative-or-string-refusal-codes-decode-to-none",
            Kind::Valid,
            Case::Custom(|| {
                for code in [0u64, 1, 0x7f, 0xf2, 0xf7, 0xfc, 0xff, 0x100, u64::MAX] {
                    same(
                        &format!("from_wire({code:#x})"),
                        RefusalCode::from_wire(&Value::from(code)),
                        None,
                    )?;
                }
                same(
                    "a negative integer",
                    RefusalCode::from_wire(&Value::from(-0xf1i64)),
                    None,
                )?;
                same(
                    "a string",
                    RefusalCode::from_wire(&Value::from("0xf1")),
                    None,
                )
            }),
        ),
        row(
            "an-older-nodes-unknown-path-map-still-reads-as-not-served",
            Kind::Valid,
            Case::Custom(|| {
                let path_hash = "0123456789abcdef0123456789abcdef".to_string();
                let value = map(vec![
                    ("error", Value::from("unknown_path")),
                    ("path_hash", Value::from(path_hash.as_str())),
                ]);
                same(
                    "read back",
                    DispatchError::from_value(&value),
                    Some(DispatchError::UnknownPath { path_hash }),
                )?;
                same(
                    "not a version refusal",
                    VersionRefusal::from_value(&value),
                    None,
                )?;
                same("not a refusal code", RefusalCode::from_wire(&value), None)
            }),
        ),
        row(
            "protocol-window-is-version-1-only-and-refused-otherwise",
            Kind::Valid,
            Case::Custom(|| {
                same(
                    "window",
                    (MESH_PROTOCOL_MIN_SUPPORTED, MESH_PROTOCOL_VERSION),
                    (1, 1),
                )?;
                same("supported 1", protocol_supported(1), true)?;
                same("supported 0", protocol_supported(0), false)?;
                same("supported 2", protocol_supported(2), false)?;
                same("supported 65535", protocol_supported(u16::MAX), false)?;
                same(
                    "of(2)",
                    Compatibility::of(2),
                    Compatibility::Incompatible { found: 2 },
                )?;
                same(
                    "of(65535)",
                    Compatibility::of(u16::MAX),
                    Compatibility::Incompatible { found: u16::MAX },
                )?;
                let refusal = VersionRefusal::current(Some(2)).to_value();
                same(
                    "refusal keys",
                    keys_of(&refusal),
                    vec!["refusal", "found", "min", "max"],
                )
            }),
        ),
        row(
            "card-with-versioned-key-variants-reads-only-the-registered-keys",
            Kind::Valid,
            Case::Card {
                value: with(
                    with(
                        set(card_value(), "display_name", Value::from("Alex")),
                        "display_name_v2",
                        Value::from("Alexandra"),
                    ),
                    "v2",
                    Value::from(2u64),
                ),
                expect: accepted(StatusCard {
                    display_name: Some("Alex".to_string()),
                    ..minimal_card()
                }),
            },
        ),
        row(
            "message-body-with-versioned-key-variants-reads-registered-keys-only",
            Kind::Valid,
            Case::MessageBody {
                value: with(
                    with(body_value(), "content_v2", Value::from("other")),
                    "kind2",
                    Value::from("shout"),
                ),
                expect: accepted_body(body()),
            },
        ),
        row(
            "wire-versions-and-type-strings-are-all-at-1",
            Kind::Valid,
            Case::Registry(|| {
                same("STATUS_CARD_VERSION", STATUS_CARD_VERSION, 1)?;
                same("PEER_WIRE_VERSION", PEER_WIRE_VERSION, 1)?;
                same("KNOCK_TYPE", KNOCK_TYPE, "scope.knock/1")?;
                same("PEER_MESSAGE_TYPE", PEER_MESSAGE_TYPE, "scope.peer/1")?;
                same("MESH_PROTOCOL_VERSION", MESH_PROTOCOL_VERSION, 1)
            }),
        ),
    ]
}

/// A current-version `record` with one key its layout does not know, fed back through the
/// same struct the store reads: it has to come back as a refusal that names the key.
fn refuses_an_unknown_key<T: Serialize + DeserializeOwned>(
    what: &str,
    record: &T,
) -> Result<(), String> {
    let mut value = serde_json::to_value(record).map_err(|error| format!("{what}: {error}"))?;
    value
        .as_object_mut()
        .ok_or_else(|| format!("{what}: serializes to something other than an object"))?
        .insert("later_field".to_string(), serde_json::Value::from(1));
    match serde_json::from_value::<T>(value) {
        Ok(_) => Err(format!(
            "{what}: a record with a key the layout does not know was read"
        )),
        Err(error) => ensure(
            error.to_string().contains("later_field"),
            format!("{what}: the refusal does not name the unknown key: {error}"),
        ),
    }
}

fn code_vectors() -> Vec<Vector> {
    vec![
        row(
            "registered-paths-refusal-codes-and-reply-shapes-match-the-constants",
            Kind::Valid,
            Case::Registry(|| {
                same("KNOCK_PATH", KNOCK_PATH, "/knock")?;
                same("STATUS_PATH", STATUS_PATH, "/status")?;
                same("MESSAGE_PATH", MESSAGE_PATH, "/message")?;
                same("LIST_PATH", LIST_PATH, "/list")?;
                same("FETCH_PATH", FETCH_PATH, "/fetch")?;
                same("ACCESS_PATH", ACCESS_PATH, "/access")?;
                for (name, byte) in [
                    ("NoIdentity", 0xf0u8),
                    ("NoAccess", 0xf1),
                    ("InvalidKey", 0xf3),
                    ("InvalidData", 0xf4),
                    ("InvalidStamp", 0xf5),
                    ("Throttled", 0xf6),
                    ("NotFound", 0xfd),
                    ("Timeout", 0xfe),
                ] {
                    let code = RefusalCode::from_wire(&Value::from(byte))
                        .ok_or_else(|| format!("{name} ({byte:#x}) is not a refusal code"))?;
                    same(name, code.to_wire(), Value::from(byte))?;
                    same(
                        &format!("{name} wire bytes"),
                        packed(&code.to_wire()),
                        vec![0xcc, byte],
                    )?;
                }
                same(
                    "NoIdentity",
                    RefusalCode::from_wire(&Value::from(0xf0u8)),
                    Some(RefusalCode::NoIdentity),
                )?;
                same(
                    "InvalidKey",
                    RefusalCode::from_wire(&Value::from(0xf3u8)),
                    Some(RefusalCode::InvalidKey),
                )?;
                same(
                    "InvalidData",
                    RefusalCode::from_wire(&Value::from(0xf4u8)),
                    Some(RefusalCode::InvalidData),
                )?;
                same(
                    "InvalidStamp",
                    RefusalCode::from_wire(&Value::from(0xf5u8)),
                    Some(RefusalCode::InvalidStamp),
                )?;
                same(
                    "Throttled",
                    RefusalCode::from_wire(&Value::from(0xf6u8)),
                    Some(RefusalCode::Throttled),
                )?;
                same(
                    "NotFound",
                    RefusalCode::from_wire(&Value::from(0xfdu8)),
                    Some(RefusalCode::NotFound),
                )?;
                same(
                    "Timeout",
                    RefusalCode::from_wire(&Value::from(0xfeu8)),
                    Some(RefusalCode::Timeout),
                )?;
                same(
                    "version refusal keys",
                    keys_of(&VersionRefusal::current(Some(2)).to_value()),
                    vec!["refusal", "found", "min", "max"],
                )?;
                same(
                    "version refusal value",
                    VersionRefusal::current(Some(2))
                        .to_value()
                        .as_map()
                        .and_then(|entries| entries[0].1.as_str()),
                    Some("unsupported_version"),
                )?;
                same(
                    "no_provider",
                    DispatchError::NoProvider {
                        path: "/status".to_string(),
                    }
                    .to_value(),
                    map(vec![
                        ("error", Value::from("no_provider")),
                        ("path", Value::from("/status")),
                    ]),
                )?;
                same(
                    "knock body key",
                    keys_of(&KnockIntro::new("hi").unwrap().to_request_body()),
                    vec!["intro"],
                )?;
                same(
                    "card keys",
                    keys_of(&maximal_card().to_value()),
                    vec![
                        "v",
                        "display_name",
                        "session",
                        "person_name",
                        "objective",
                        "state",
                        "repo",
                        "todo",
                        "about",
                        "caps",
                        "snapshot_age_secs",
                        "served_at_secs",
                    ],
                )?;
                let card = maximal_card().to_value();
                let sub = |key: &str| -> Vec<String> {
                    card.as_map()
                        .and_then(|entries| {
                            entries.iter().find(|(name, _)| name.as_str() == Some(key))
                        })
                        .map(|(_, value)| keys_of(value).into_iter().map(str::to_string).collect())
                        .unwrap_or_default()
                };
                same(
                    "state keys",
                    sub("state"),
                    vec!["code".to_string(), "since_secs".to_string()],
                )?;
                same(
                    "repo keys",
                    sub("repo"),
                    vec!["name".to_string(), "branch".to_string()],
                )?;
                same(
                    "todo keys",
                    sub("todo"),
                    vec!["goal".to_string(), "done".to_string(), "total".to_string()],
                )?;
                same(
                    "state codes",
                    (STATE_UNKNOWN, STATE_IDLE, STATE_WORKING),
                    (0, 1, 2),
                )?;
                same(
                    "body keys",
                    keys_of(&to_request_body(
                        &OutboundPeer::new(
                            PeerKind::Message,
                            "c",
                            Some("t"),
                            Some("m-0"),
                            Some(serde_json::json!({})),
                        )
                        .unwrap(),
                        1.0,
                    )),
                    vec![
                        "v",
                        "kind",
                        "id",
                        "in_reply_to",
                        "title",
                        "content",
                        "fields",
                        "ts",
                    ],
                )?;
                for (name, kind) in [
                    ("message", PeerKind::Message),
                    ("ask", PeerKind::Ask),
                    ("reply", PeerKind::Reply),
                    ("bulletin", PeerKind::Bulletin),
                ] {
                    let body = match kind {
                        PeerKind::Reply => reply_value(),
                        _ => set(body_value(), "kind", Value::from(name)),
                    };
                    same(
                        &format!("kind {name}"),
                        from_request_body(&body).map(|body| body.kind),
                        Ok(kind),
                    )?;
                    same(
                        &format!("emitted kind {name}"),
                        to_request_body(&outbound(kind, "c"), 1.0)
                            .as_map()
                            .and_then(|entries| entries[1].1.as_str()),
                        Some(name),
                    )?;
                }
                same(
                    "acknowledgement keys",
                    keys_of(&received_reply("m-1")),
                    vec!["received", "id"],
                )?;
                let refusal = PeerRefusal::capacity(RefusalReason::EnvoyBusy).fields();
                same(
                    "typed refusal keys",
                    refusal
                        .as_object()
                        .map(|fields| fields.keys().cloned().collect::<Vec<_>>()),
                    Some(vec!["refusal".to_string(), "retry_after_secs".to_string()]),
                )?;
                same(
                    "refusal reasons",
                    RefusalReason::ALL
                        .iter()
                        .map(|reason| reason.as_str())
                        .collect::<Vec<_>>(),
                    vec![
                        "rate_limited",
                        "envoy_busy",
                        "envoy_stopping",
                        "peer_concurrency",
                        "token_ceiling",
                        "cost_ceiling",
                        "loop_guard",
                        "work_queue_full",
                        "no_profile",
                        "invalid_params",
                    ],
                )?;
                same("KNOCK_TYPE", KNOCK_TYPE, "scope.knock/1")?;
                same("PEER_MESSAGE_TYPE", PEER_MESSAGE_TYPE, "scope.peer/1")?;
                same("ACCESS_TYPE", ACCESS_TYPE, "scope.access/1")?;
                same("FIELD_CUSTOM_TYPE", FIELD_CUSTOM_TYPE, 0xfb)?;
                same("FIELD_CUSTOM_DATA", FIELD_CUSTOM_DATA, 0xfc)?;
                same("ANNOUNCE_MAGIC", ANNOUNCE_MAGIC, *b"SCOPE")?;
                same("MESH_PROTOCOL_VERSION", MESH_PROTOCOL_VERSION, 1)?;
                same("STATUS_CARD_VERSION", STATUS_CARD_VERSION, 1)?;
                same("PEER_WIRE_VERSION", PEER_WIRE_VERSION, 1)?;
                same(
                    "wire path rules",
                    RULES.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
                    vec![
                        "empty",
                        "length",
                        "control",
                        "invisible",
                        "backslash",
                        "leading_slash",
                        "drive_letter",
                        "colon",
                        "nfc",
                        "segments",
                        "segment",
                        "trailing_dot",
                        "trailing_space",
                        "reserved_name",
                    ],
                )?;
                let parts = encode_parts(&[
                    text_part("aside"),
                    data_part(serde_json::json!({ "n": 1 })),
                    inline_file("a.bin", b"hello".to_vec()),
                    reference_file("report.pdf", "shared/report.pdf"),
                ]);
                let parts = parts.as_array().ok_or("parts is not an array")?;
                same(
                    "part types",
                    parts
                        .iter()
                        .filter_map(|part| part.as_map())
                        .filter_map(|entries| entries[0].1.as_str())
                        .collect::<Vec<_>>(),
                    vec!["text", "data", "file", "file"],
                )?;
                same(
                    "part keys",
                    parts.iter().map(keys_of).collect::<Vec<_>>(),
                    vec![
                        vec!["type", "text"],
                        vec!["type", "data"],
                        vec!["type", "name", "size", "sha256", "bytes"],
                        vec!["type", "name", "size", "sha256", "ref"],
                    ],
                )?;
                same(
                    "ref keys",
                    parts[3]
                        .as_map()
                        .and_then(|entries| entries.last())
                        .map(|(_, reference)| keys_of(reference)),
                    Some(vec!["path"]),
                )?;
                same(
                    "dispositions",
                    [
                        Disposition::Answered,
                        Disposition::Escalated,
                        Disposition::Refused,
                        Disposition::BudgetExhausted,
                    ]
                    .map(Disposition::wire_name),
                    ["answered", "escalated", "refused", "budget_exhausted"],
                )?;
                same(
                    "access statuses",
                    [
                        AccessOutcome::Pending,
                        AccessOutcome::Granted { expires: 0.0 },
                        AccessOutcome::Refused(AccessRefusal::Duplicate),
                    ]
                    .map(|outcome| outcome.status()),
                    ["pending", "granted", "refused"],
                )?;
                same(
                    "access reasons",
                    [AccessRefusal::Duplicate, AccessRefusal::TooManyPending]
                        .map(AccessRefusal::wire_name),
                    ["duplicate", "too_many_pending"],
                )?;
                same(
                    "decision statuses",
                    [AccessDecision::Granted, AccessDecision::Denied]
                        .map(AccessDecision::wire_name),
                    ["granted", "denied"],
                )?;
                same(
                    "capabilities",
                    CardSource::caps(&MeshSlot::default()),
                    vec!["fetch".to_string()],
                )
            }),
        ),
        row(
            "unallocated-code-points-are-neither-aliased-nor-folded",
            Kind::Valid,
            Case::Registry(|| {
                same(
                    "0xf2 is unallocated",
                    RefusalCode::from_wire(&Value::from(0xf2u8)),
                    None,
                )?;
                let reasons: Vec<&str> = RefusalReason::ALL
                    .iter()
                    .map(|reason| reason.as_str())
                    .collect();
                let mut unique = reasons.clone();
                unique.sort_unstable();
                unique.dedup();
                same("refusal reasons are distinct", unique.len(), reasons.len())?;
                same(
                    "an unknown kind is not aliased",
                    from_request_body(&set(body_value(), "kind", Value::from("note"))),
                    Err("kind is missing or unknown"),
                )?;
                same(
                    "an unknown state code is kept, not folded",
                    StatusCard::from_value(&set(card_value(), "state", state(Value::from(3u8))))
                        .map(|card| card.state.code),
                    Ok(3),
                )?;
                same(
                    "an unknown dispatch error string is a reply value",
                    DispatchError::from_value(&map(vec![
                        ("error", Value::from("gone")),
                        ("path", Value::from("/status")),
                    ])),
                    None,
                )
            }),
        ),
        row(
            "on-disk-record-versions-match-the-live-constants",
            Kind::Valid,
            Case::Registry(|| {
                same("TRUST_FILE_VERSION", TRUST_FILE_VERSION, 2)?;
                same("KNOCK_RECORD_VERSION", KNOCK_RECORD_VERSION, 2)?;
                same("PENDING_RECORD_VERSION", PENDING_RECORD_VERSION, 2)?;
                same("INBOUND_RECORD_VERSION", INBOUND_RECORD_VERSION, 2)?;
                same("PREDECESSOR_RECORD_VERSION", PREDECESSOR_RECORD_VERSION, 1)?;
                same("PEER_TABLE_VERSION", PEER_TABLE_VERSION, 2)?;
                same("PROPAGATION_STORE_VERSION", PROPAGATION_STORE_VERSION, 1)?;
                same(
                    "PROPAGATION_NODE_TABLE_VERSION",
                    PROPAGATION_NODE_TABLE_VERSION,
                    1,
                )?;
                same("SHARES_FILE_VERSION", SHARES_FILE_VERSION, 1)?;
                same("GRANT_RECORD_VERSION", GRANT_RECORD_VERSION, 1)
            }),
        ),
        row(
            "version-refusal-names-the-file-line-versions-and-remedy",
            Kind::Valid,
            Case::Registry(|| {
                let path = Path::new("knocks.jsonl");
                let newer = version_refusal("knock cache", path, Some(2), 2, 1, Remedy::Cache);
                for needle in [
                    "knocks.jsonl",
                    "line 2",
                    "version 2",
                    "version 1",
                    "upgrade Coyote",
                    "move the file aside",
                ] {
                    ensure(
                        newer.contains(needle),
                        format!("a newer version's refusal lacks {needle:?}: {newer}"),
                    )?;
                }
                let older = version_refusal("knock cache", path, Some(2), 0, 1, Remedy::Cache);
                ensure(
                    older.contains("no migration exists for versions before 1"),
                    format!("an older version's refusal does not say no migration exists: {older}"),
                )?;
                let unversioned =
                    unversioned_refusal("knock cache", path, Some(2), 1, Remedy::Cache);
                for needle in ["no readable `version` field", "writes version 1"] {
                    ensure(
                        unversioned.contains(needle),
                        format!("an unreadable version's refusal lacks {needle:?}: {unversioned}"),
                    )?;
                }
                Ok(())
            }),
        ),
        row(
            "on-disk-records-refuse-an-unknown-key",
            Kind::Valid,
            Case::Registry(|| {
                refuses_an_unknown_key(
                    "KnockRecord",
                    &KnockRecord {
                        version: KNOCK_RECORD_VERSION,
                        received_at: "2027-01-15T05:13:20Z".into(),
                        identity_hash: "0a".repeat(16),
                        destination_hash: "0b".repeat(16),
                        name_hash: "0c".repeat(10),
                        display_name: None,
                        intro: None,
                        hops: 1,
                    },
                )?;
                refuses_an_unknown_key(
                    "PendingRecord",
                    &PendingRecord {
                        version: PENDING_RECORD_VERSION,
                        id: "q1".to_string(),
                        peer_destination: "0b".repeat(16),
                        peer_identity: "0a".repeat(16),
                        thread: "q1".to_string(),
                        question: "what time is it".to_string(),
                        sent_at: "2027-01-15T05:13:20Z".into(),
                        timeout_at: "2027-01-15T05:23:20Z".into(),
                        state: PendingState::Open,
                        reply: None,
                        kind: CorrelationKind::Ask,
                        profile: None,
                        sent_by: SentBy::Human,
                    },
                )?;
                refuses_an_unknown_key(
                    "InboundRecord",
                    &InboundRecord {
                        version: INBOUND_RECORD_VERSION,
                        id: "q1".to_string(),
                        peer_destination: "0b".repeat(16),
                        peer_identity: "0a".repeat(16),
                        thread: "q1".to_string(),
                        question: "what time is it".to_string(),
                        envoy_question: String::new(),
                        received_at: "2027-01-15T05:13:20Z".into(),
                        kind: InboundKind::Question,
                        paths: Vec::new(),
                        reason: String::new(),
                        session_thread: String::new(),
                        class: EscalationClass::Unclassified,
                        steer: None,
                    },
                )?;
                refuses_an_unknown_key(
                    "Predecessor",
                    &Predecessor {
                        version: PREDECESSOR_RECORD_VERSION,
                        identity_hash: "0a".repeat(16),
                        rotated_at: "2027-01-15T05:13:20Z".to_string(),
                        reason: "rotated".to_string(),
                    },
                )?;
                refuses_an_unknown_key(
                    "PeerTableFile",
                    &PeerTableFile {
                        version: PEER_TABLE_VERSION,
                        peers: vec![],
                    },
                )?;
                refuses_an_unknown_key(
                    "PeerRecord",
                    &PeerRecord {
                        destination_hash: "0b".repeat(16),
                        identity_hash: "0a".repeat(16),
                        name_hash: "0c".repeat(10),
                        public_key: None,
                        display_name: None,
                        protocol_version: 1,
                        compatibility: Compatibility::Compatible,
                        retired_hops: None,
                        first_seen: UNIX_EPOCH,
                        last_seen: UNIX_EPOCH,
                        left_at: None,
                        served_instances: Default::default(),
                    },
                )?;
                refuses_an_unknown_key(
                    "PropagationNodeFile",
                    &PropagationNodeFile {
                        version: PROPAGATION_NODE_TABLE_VERSION,
                        nodes: vec![],
                    },
                )?;
                refuses_an_unknown_key(
                    "StoredNode",
                    &StoredNode {
                        destination_hash: "0b".repeat(16),
                        public_key: "0a".repeat(64),
                        hops: 1,
                        last_heard: UNIX_EPOCH,
                        stamp_cost: 8,
                        per_transfer_limit_kb: 256,
                        propagation_enabled: true,
                    },
                )?;
                match serde_json::from_value::<Compatibility>(
                    serde_json::json!({"incompatible": {"found": 2, "later": 1}}),
                ) {
                    Ok(_) => Err(
                        "Compatibility: a variant with a key the layout does not know was read"
                            .to_string(),
                    ),
                    Err(error) => ensure(
                        error.to_string().contains("later"),
                        format!(
                            "Compatibility: the refusal does not name the unknown key: {error}"
                        ),
                    ),
                }
            }),
        ),
    ]
}

// ---------------------------------------------------------------------------------------
// Timing, where a pure function exists
// ---------------------------------------------------------------------------------------

/// Reticulum's `DEFAULT_AR_TARGET` (RNS 1.6.2 Interfaces/Interface.py:89), the per-destination
/// announce interval below which a transport node counts a violation.
const ANNOUNCE_RATE_TARGET_SECS: u64 = 3600;

fn time_vectors() -> Vec<Vector> {
    vec![
        row(
            "heartbeat-is-3600-seconds",
            Kind::Valid,
            Case::Custom(|| same("HEARTBEAT_SECS", HEARTBEAT_SECS, ANNOUNCE_RATE_TARGET_SECS)),
        ),
        row(
            "heartbeat-ticks-with-slack-above-the-announce-rate-target",
            Kind::Valid,
            Case::Custom(|| {
                same("HEARTBEAT_SLACK_SECS", HEARTBEAT_SLACK_SECS, 60)?;
                same(
                    "HEARTBEAT_PERIOD_SECS",
                    HEARTBEAT_PERIOD_SECS,
                    HEARTBEAT_SECS + HEARTBEAT_SLACK_SECS,
                )?;
                ensure(
                    HEARTBEAT_PERIOD_SECS > ANNOUNCE_RATE_TARGET_SECS,
                    "a heartbeat ticked at the announce-rate target lands early at the relay about half the time",
                )
            }),
        ),
        row(
            "reannounce-floor-is-300-seconds-and-below-the-heartbeat",
            Kind::Valid,
            Case::Custom(|| {
                same("REANNOUNCE_FLOOR_SECS", REANNOUNCE_FLOOR_SECS, 300)?;
                ensure(
                    REANNOUNCE_FLOOR_SECS < HEARTBEAT_SECS,
                    "the floor would block the heartbeat",
                )
            }),
        ),
        row(
            "peer-ttl-is-three-heartbeats-and-sweeps-at-the-bound",
            Kind::Boundary,
            Case::Custom(|| {
                same("PEER_TTL", PEER_TTL, Duration::from_secs(10_980))?;
                same(
                    "three heartbeats",
                    PEER_TTL,
                    Duration::from_secs(
                        HEARTBEAT_PERIOD_SECS * u64::from(PEER_MISSED_HEARTBEATS_BEFORE_AGE_OUT),
                    ),
                )?;
                let (table, _tmp) = peer_table("conformance-time-004");
                let peer = announced("alpha");
                let seen = t(10_000);
                table.observe(sighting(&peer), seen);
                same(
                    "one second short",
                    table.sweep(seen + PEER_TTL - Duration::from_secs(1)),
                    Vec::<String>::new(),
                )?;
                same(
                    "at the bound",
                    table.sweep(seen + PEER_TTL),
                    vec![peer.destination_hash.clone()],
                )?;
                same("gone", table.get(&peer.destination_hash).is_none(), true)
            }),
        ),
        row(
            "peer-seen-in-the-future-is-not-swept",
            Kind::Valid,
            Case::Custom(|| {
                let (table, _tmp) = peer_table("conformance-time-004-future");
                let peer = announced("alpha");
                let seen = t(10_000);
                table.observe(sighting(&peer), seen);
                same(
                    "a future sighting is not expired",
                    table.sweep(seen - Duration::from_secs(60)),
                    Vec::<String>::new(),
                )
            }),
        ),
        row(
            "peer-is-stale-at-7320-seconds-never-in-the-future",
            Kind::Boundary,
            Case::Custom(|| {
                same(
                    "PEER_STALE_AFTER",
                    PEER_STALE_AFTER,
                    Duration::from_secs(7_320),
                )?;
                same(
                    "two heartbeats",
                    PEER_STALE_AFTER,
                    Duration::from_secs(2 * HEARTBEAT_PERIOD_SECS),
                )?;
                let (table, _tmp) = peer_table("conformance-time-005");
                let peer = announced("alpha");
                let seen = t(10_000);
                table.observe(sighting(&peer), seen);
                let record = table.get(&peer.destination_hash).unwrap();
                same(
                    "one second short",
                    record.is_stale(seen + PEER_STALE_AFTER - Duration::from_secs(1)),
                    false,
                )?;
                same(
                    "at the bound",
                    record.is_stale(seen + PEER_STALE_AFTER),
                    true,
                )?;
                same("older", record.is_stale(seen + PEER_TTL), true)?;
                same(
                    "a future sighting",
                    record.is_stale(seen - Duration::from_secs(60)),
                    false,
                )
            }),
        ),
        row(
            "peer-table-at-1024-entries-evicts-the-least-recently-seen",
            Kind::Boundary,
            Case::Custom(|| {
                same("PEER_TABLE_MAX_ENTRIES", PEER_TABLE_MAX_ENTRIES, 1_024)?;
                let (table, _tmp) = peer_table("conformance-time-007");
                let base = sighting(&announced("alpha"));
                let hash = |index: usize| format!("{index:032x}");
                for index in 0..PEER_TABLE_MAX_ENTRIES {
                    table.observe(
                        PeerSighting {
                            destination_hash: hash(index),
                            identity_hash: base.identity_hash.clone(),
                            name_hash: base.name_hash.clone(),
                            public_key: None,
                            display_name: None,
                            protocol_version: 1,
                        },
                        t(1_000 + index as u64),
                    );
                }
                same("at the cap", table.snapshot().len(), PEER_TABLE_MAX_ENTRIES)?;
                table.observe(
                    PeerSighting {
                        destination_hash: hash(PEER_TABLE_MAX_ENTRIES),
                        identity_hash: base.identity_hash.clone(),
                        name_hash: base.name_hash.clone(),
                        public_key: None,
                        display_name: None,
                        protocol_version: 1,
                    },
                    t(9_000),
                );
                same(
                    "still at the cap",
                    table.snapshot().len(),
                    PEER_TABLE_MAX_ENTRIES,
                )?;
                same(
                    "the least recently seen is gone",
                    table.get(&hash(0)).is_none(),
                    true,
                )?;
                same(
                    "the newest is kept",
                    table.get(&hash(PEER_TABLE_MAX_ENTRIES)).is_some(),
                    true,
                )
            }),
        ),
    ]
}

// ---------------------------------------------------------------------------------------
// The knock body and the knock over LXMF
// ---------------------------------------------------------------------------------------

fn knock_body(name: &'static str, kind: Kind, body: Option<Value>, expect: Option<&str>) -> Vector {
    row(
        name,
        kind,
        Case::KnockBody {
            body,
            expect: expect.map(str::to_string),
        },
    )
}

fn intro(value: Value) -> Option<Value> {
    Some(map(vec![("intro", value)]))
}

fn lxmf_knock(
    name: &'static str,
    kind: Kind,
    message: InboundMessage,
    expect: KnockMessage,
) -> Vector {
    row(name, kind, Case::LxmfKnock { message, expect })
}

fn knock_vectors() -> Vec<Vector> {
    let two_hundred = text(KNOCK_INTRO_MAX_CHARS);
    let waves = "🌊".repeat(KNOCK_INTRO_MAX_CHARS);
    vec![
        knock_body(
            "knock-body-intro-hi-is-accepted",
            Kind::Valid,
            intro(Value::from("hi")),
            Some("hi"),
        ),
        knock_body(
            "knock-body-intro-control-characters-are-stripped",
            Kind::Valid,
            intro(Value::from("\u{1b}[2J hi\t")),
            Some("hi"),
        ),
        knock_body(
            "knock-body-empty-intro-is-accepted-without-text",
            Kind::Valid,
            intro(Value::from("")),
            None,
        ),
        knock_body(
            "knock-body-whitespace-intro-is-accepted-without-text",
            Kind::Valid,
            intro(Value::from("   ")),
            None,
        ),
        knock_body("knock-body-missing-is-refused", Kind::Invalid, None, None),
        knock_body(
            "knock-body-integer-is-refused",
            Kind::Invalid,
            Some(Value::from(7)),
            None,
        ),
        knock_body(
            "knock-body-bare-string-is-refused",
            Kind::Invalid,
            Some(Value::from("hi")),
            None,
        ),
        knock_body(
            "knock-body-nil-is-refused",
            Kind::Invalid,
            Some(Value::Nil),
            None,
        ),
        knock_body(
            "knock-body-empty-map-is-refused",
            Kind::Invalid,
            Some(Value::Map(vec![])),
            None,
        ),
        knock_body(
            "knock-body-binary-intro-is-refused",
            Kind::Invalid,
            intro(Value::Binary(b"hi".to_vec())),
            None,
        ),
        knock_body(
            "knock-body-integer-intro-is-refused",
            Kind::Invalid,
            intro(Value::from(7)),
            None,
        ),
        knock_body(
            "knock-body-nil-intro-is-refused",
            Kind::Invalid,
            intro(Value::Nil),
            None,
        ),
        knock_body(
            "knock-body-intro-at-200-chars-is-accepted",
            Kind::Boundary,
            intro(Value::from(two_hundred.as_str())),
            Some(two_hundred.as_str()),
        ),
        knock_body(
            "knock-body-intro-of-201-chars-is-truncated-to-200",
            Kind::Boundary,
            intro(Value::from(text(KNOCK_INTRO_MAX_CHARS + 1))),
            Some(two_hundred.as_str()),
        ),
        knock_body(
            "knock-body-intro-of-201-emoji-is-truncated-to-200",
            Kind::Boundary,
            intro(Value::from(format!("{waves}🌊"))),
            Some(waves.as_str()),
        ),
        knock_body(
            "knock-body-unknown-key-after-intro-is-ignored",
            Kind::Valid,
            Some(map(vec![
                ("intro", Value::from("hi")),
                ("extra", Value::from(1)),
            ])),
            Some("hi"),
        ),
        knock_body(
            "knock-body-capitalised-intro-key-is-not-intro",
            Kind::Valid,
            Some(map(vec![("Intro", Value::from("hi"))])),
            None,
        ),
        knock_body(
            "knock-body-unknown-key-before-intro-is-ignored",
            Kind::Valid,
            Some(map(vec![
                ("extra", Value::from(1)),
                ("intro", Value::from("hi")),
            ])),
            Some("hi"),
        ),
        row(
            "knock-intro-of-201-chars-is-refused",
            Kind::Invalid,
            Case::KnockIntro {
                text: text(KNOCK_INTRO_MAX_CHARS + 1),
                expect: Err(KnockError::IntroTooLong {
                    chars: 201,
                    max: 200,
                }),
            },
        ),
        row(
            "knock-intro-at-200-chars-is-accepted",
            Kind::Boundary,
            Case::KnockIntro {
                text: two_hundred.clone(),
                expect: Ok(two_hundred.clone()),
            },
        ),
        row(
            "knock-intro-trailing-zero-width-space-is-stripped",
            Kind::Boundary,
            Case::KnockIntro {
                text: format!("{two_hundred}\u{200B}"),
                expect: Ok(two_hundred.clone()),
            },
        ),
        row(
            "knock-intro-control-and-bidi-characters-are-stripped",
            Kind::Valid,
            Case::KnockIntro {
                text: "\u{1b}[2J Al\u{202E}ex\t".to_string(),
                expect: Ok("Alex".to_string()),
            },
        ),
        row(
            "knock-intro-empty-is-accepted",
            Kind::Valid,
            Case::KnockIntro {
                text: "".to_string(),
                expect: Ok(String::new()),
            },
        ),
        row(
            "knock-intro-request-body-carries-the-flattened-intro",
            Kind::Valid,
            Case::Custom(|| {
                same(
                    "body",
                    KnockIntro::new("\u{1b}[2J hi ").unwrap().to_request_body(),
                    map(vec![("intro", Value::from("hi"))]),
                )
            }),
        ),
        lxmf_knock(
            "lxmf-knock-without-custom-type-is-not-a-knock",
            Kind::Invalid,
            knock_inbound(lxmf_fields(None, Some(knock_data())), b"hi"),
            KnockMessage::NotAKnock,
        ),
        lxmf_knock(
            "lxmf-knock-with-peer-message-type-is-not-a-knock",
            Kind::Invalid,
            knock_inbound(
                lxmf_fields(Some(Value::from(PEER_MESSAGE_TYPE)), Some(knock_data())),
                b"hi",
            ),
            KnockMessage::NotAKnock,
        ),
        lxmf_knock(
            "lxmf-knock-with-type-version-2-is-not-a-knock",
            Kind::Invalid,
            knock_inbound(
                lxmf_fields(Some(Value::from("scope.knock/2")), Some(knock_data())),
                b"hi",
            ),
            KnockMessage::NotAKnock,
        ),
        lxmf_knock(
            "lxmf-knock-with-integer-custom-type-is-not-a-knock",
            Kind::Invalid,
            knock_inbound(
                lxmf_fields(Some(Value::from(0xfb)), Some(knock_data())),
                b"hi",
            ),
            KnockMessage::NotAKnock,
        ),
        lxmf_knock(
            "lxmf-knock-without-fields-is-not-a-knock",
            Kind::Invalid,
            inbound(None, None, Some(b"hi".as_slice())),
            KnockMessage::NotAKnock,
        ),
        lxmf_knock(
            "lxmf-knock-with-string-fields-is-not-a-knock",
            Kind::Invalid,
            inbound(Some(Value::from("fields")), None, Some(b"hi".as_slice())),
            KnockMessage::NotAKnock,
        ),
        lxmf_knock(
            "lxmf-knock-with-knock-type-and-data-is-a-knock",
            Kind::Valid,
            knock_inbound(knock_fields(knock_data()), b"hi"),
            knock(Some("hi")),
        ),
        lxmf_knock(
            "lxmf-knock-without-custom-data-is-malformed",
            Kind::Invalid,
            knock_inbound(lxmf_fields(Some(Value::from(KNOCK_TYPE)), None), b"hi"),
            KnockMessage::Malformed("custom data is missing or not a map"),
        ),
        lxmf_knock(
            "lxmf-knock-with-array-custom-data-is-malformed",
            Kind::Invalid,
            knock_inbound(knock_fields(Value::Array(vec![])), b"hi"),
            KnockMessage::Malformed("custom data is missing or not a map"),
        ),
        lxmf_knock(
            "lxmf-knock-with-binary-custom-data-is-malformed",
            Kind::Invalid,
            knock_inbound(knock_fields(Value::Binary(ORIGIN.to_vec())), b"hi"),
            KnockMessage::Malformed("custom data is missing or not a map"),
        ),
        lxmf_knock(
            "lxmf-knock-with-nil-custom-data-is-malformed",
            Kind::Invalid,
            knock_inbound(knock_fields(Value::Nil), b"hi"),
            KnockMessage::Malformed("custom data is missing or not a map"),
        ),
        lxmf_knock(
            "lxmf-knock-with-unrelated-fields-is-still-a-knock",
            Kind::Valid,
            knock_inbound(
                Value::Map(vec![
                    (Value::from(1), Value::from("title field")),
                    (Value::from(FIELD_CUSTOM_TYPE), Value::from(KNOCK_TYPE)),
                    (Value::from(FIELD_CUSTOM_DATA), knock_data()),
                    (Value::from(0xfd), Value::Map(vec![])),
                ]),
                b"hi",
            ),
            knock(Some("hi")),
        ),
        lxmf_knock(
            "lxmf-knock-without-name-hash-is-malformed",
            Kind::Invalid,
            knock_inbound(knock_fields(Value::Map(vec![])), b"hi"),
            KnockMessage::Malformed("name_hash is missing or not binary"),
        ),
        lxmf_knock(
            "lxmf-knock-with-hex-string-name-hash-is-malformed",
            Kind::Invalid,
            knock_inbound(
                knock_fields(map(vec![("name_hash", Value::from(hex_lower(&ORIGIN)))])),
                b"hi",
            ),
            KnockMessage::Malformed("name_hash is missing or not binary"),
        ),
        lxmf_knock(
            "lxmf-knock-with-nil-name-hash-is-malformed",
            Kind::Invalid,
            knock_inbound(knock_fields(map(vec![("name_hash", Value::Nil)])), b"hi"),
            KnockMessage::Malformed("name_hash is missing or not binary"),
        ),
        lxmf_knock(
            "lxmf-knock-with-9-byte-name-hash-is-malformed",
            Kind::Invalid,
            knock_inbound(
                knock_fields(map(vec![("name_hash", Value::Binary(vec![7; 9]))])),
                b"hi",
            ),
            KnockMessage::Malformed("name_hash is not 10 bytes"),
        ),
        lxmf_knock(
            "lxmf-knock-with-11-byte-name-hash-is-malformed",
            Kind::Invalid,
            knock_inbound(
                knock_fields(map(vec![("name_hash", Value::Binary(vec![7; 11]))])),
                b"hi",
            ),
            KnockMessage::Malformed("name_hash is not 10 bytes"),
        ),
        lxmf_knock(
            "lxmf-knock-with-empty-name-hash-is-malformed",
            Kind::Invalid,
            knock_inbound(
                knock_fields(map(vec![("name_hash", Value::Binary(vec![]))])),
                b"hi",
            ),
            KnockMessage::Malformed("name_hash is not 10 bytes"),
        ),
        lxmf_knock(
            "lxmf-knock-with-10-byte-name-hash-is-a-knock",
            Kind::Boundary,
            knock_inbound(knock_fields(knock_data()), b"hi"),
            knock(Some("hi")),
        ),
        lxmf_knock(
            "lxmf-knock-intro-in-custom-data-is-ignored",
            Kind::Valid,
            knock_inbound(
                knock_fields(with(knock_data(), "intro", Value::from("ignored"))),
                b"hi",
            ),
            knock(Some("hi")),
        ),
        lxmf_knock(
            "lxmf-knock-destination-in-custom-data-is-ignored",
            Kind::Valid,
            knock_inbound(
                knock_fields(with(
                    knock_data(),
                    "destination",
                    Value::Binary(vec![0; 16]),
                )),
                b"hi",
            ),
            knock(Some("hi")),
        ),
        row(
            "knock-message-is-sent-without-a-title",
            Kind::Valid,
            Case::Custom(|| {
                let stored = knock_message(&KnockIntro::new("hi").unwrap(), &OriginName(ORIGIN));
                same("title", stored.title, None)
            }),
        ),
        row(
            "knock-message-carries-intro-content-and-knock-fields",
            Kind::Valid,
            Case::Custom(|| {
                let origin = OriginName(ORIGIN);
                let stored = knock_message(&KnockIntro::new("\u{1b}[2J héllo ").unwrap(), &origin);
                same("content", stored.content, "héllo".as_bytes().to_vec())?;
                same(
                    "empty intro",
                    knock_message(&KnockIntro::new("").unwrap(), &origin).content,
                    Vec::<u8>::new(),
                )?;
                same("fields", stored.fields, Some(knock_fields(knock_data())))
            }),
        ),
        lxmf_knock(
            "lxmf-knock-invalid-utf8-content-is-replaced",
            Kind::Valid,
            knock_inbound(knock_fields(knock_data()), &[0xff, b'h', b'i']),
            knock(Some("\u{FFFD}hi")),
        ),
        lxmf_knock(
            "lxmf-knock-content-control-characters-are-stripped",
            Kind::Valid,
            knock_inbound(knock_fields(knock_data()), b"\x1b[2J hi\t"),
            knock(Some("hi")),
        ),
        lxmf_knock(
            "lxmf-knock-empty-content-has-no-intro",
            Kind::Valid,
            knock_inbound(knock_fields(knock_data()), b""),
            knock(None),
        ),
        lxmf_knock(
            "lxmf-knock-whitespace-content-has-no-intro",
            Kind::Valid,
            knock_inbound(knock_fields(knock_data()), b"   "),
            knock(None),
        ),
        lxmf_knock(
            "lxmf-knock-without-content-has-no-intro",
            Kind::Valid,
            inbound(Some(knock_fields(knock_data())), None, None),
            knock(None),
        ),
        lxmf_knock(
            "lxmf-knock-content-at-200-chars-is-kept",
            Kind::Boundary,
            knock_inbound(knock_fields(knock_data()), two_hundred.as_bytes()),
            knock(Some(two_hundred.as_str())),
        ),
        lxmf_knock(
            "lxmf-knock-content-of-201-chars-is-truncated-to-200",
            Kind::Boundary,
            knock_inbound(
                knock_fields(knock_data()),
                text(KNOCK_INTRO_MAX_CHARS + 1).as_bytes(),
            ),
            knock(Some(two_hundred.as_str())),
        ),
    ]
}

// ---------------------------------------------------------------------------------------
// The status card
// ---------------------------------------------------------------------------------------

fn card(name: &'static str, kind: Kind, value: Value, expect: CardAction) -> Vector {
    row(name, kind, Case::Card { value, expect })
}

fn malformed(text: &'static str) -> CardAction {
    CardAction::Malformed(text)
}

fn with_state(since_secs: Option<u64>) -> StatusCard {
    StatusCard {
        state: CardState {
            code: STATE_IDLE,
            since_secs,
        },
        ..minimal_card()
    }
}

fn with_repo(name: &str, branch: Option<&str>) -> StatusCard {
    StatusCard {
        repo: Some(repo(name, branch)),
        ..minimal_card()
    }
}

fn with_todo(goal: Option<&str>, done: u32, total: u32) -> StatusCard {
    StatusCard {
        todo: Some(CardTodo {
            goal: goal.map(str::to_string),
            done,
            total,
        }),
        ..minimal_card()
    }
}

fn todo_map(goal: Option<Value>, done: Value, total: Value) -> Value {
    let mut entries = Vec::new();
    if let Some(goal) = goal {
        entries.push(("goal", goal));
    }
    entries.push(("done", done));
    entries.push(("total", total));
    set(card_value(), "todo", map(entries))
}

fn status_vectors() -> Vec<Vector> {
    let name = |chars: usize| Value::from(text(chars));
    vec![
        card(
            "card-v-2-is-an-unsupported-version",
            Kind::Invalid,
            set(card_value(), "v", Value::from(2u64)),
            CardAction::UnsupportedVersion {
                found: 2,
                supported: 1,
            },
        ),
        card(
            "card-v-u64-max-is-an-unsupported-version",
            Kind::Invalid,
            set(card_value(), "v", Value::from(u64::MAX)),
            CardAction::UnsupportedVersion {
                found: u64::MAX,
                supported: 1,
            },
        ),
        card(
            "card-without-v-is-malformed",
            Kind::Invalid,
            without(card_value(), "v"),
            malformed("`v` is missing"),
        ),
        card(
            "card-nil-v-is-malformed",
            Kind::Invalid,
            set(card_value(), "v", Value::Nil),
            malformed("`v` is missing"),
        ),
        card(
            "card-v-0-is-malformed",
            Kind::Invalid,
            set(card_value(), "v", Value::from(0u64)),
            malformed("`v` is 0"),
        ),
        card(
            "card-string-v-is-malformed",
            Kind::Invalid,
            set(card_value(), "v", Value::from("1")),
            malformed("`v` is not a non-negative integer"),
        ),
        card(
            "card-negative-v-is-malformed",
            Kind::Invalid,
            set(card_value(), "v", Value::from(-1)),
            malformed("`v` is not a non-negative integer"),
        ),
        card(
            "card-float-v-is-malformed",
            Kind::Invalid,
            set(card_value(), "v", Value::F64(1.0)),
            malformed("`v` is not a non-negative integer"),
        ),
        card(
            "card-boolean-v-is-malformed",
            Kind::Invalid,
            set(card_value(), "v", Value::Boolean(true)),
            malformed("`v`"),
        ),
        card(
            "card-v-1-is-accepted",
            Kind::Boundary,
            set(card_value(), "v", Value::from(1u64)),
            accepted(minimal_card()),
        ),
        card(
            "card-integer-instead-of-map-is-malformed",
            Kind::Invalid,
            Value::from(7),
            malformed("not a map"),
        ),
        card(
            "card-nil-instead-of-map-is-malformed",
            Kind::Invalid,
            Value::Nil,
            malformed("not a map"),
        ),
        card(
            "card-binary-display-name-is-malformed",
            Kind::Invalid,
            set(
                card_value(),
                "display_name",
                Value::Binary(b"Alex".to_vec()),
            ),
            malformed("`display_name` is not a string"),
        ),
        card(
            "card-integer-display-name-is-malformed",
            Kind::Invalid,
            set(card_value(), "display_name", Value::from(7)),
            malformed("`display_name` is not a string"),
        ),
        card(
            "card-array-display-name-is-malformed",
            Kind::Invalid,
            set(card_value(), "display_name", Value::Array(vec![])),
            malformed("`display_name` is not a string"),
        ),
        card(
            "card-without-display-name-is-accepted",
            Kind::Valid,
            card_value(),
            accepted(minimal_card()),
        ),
        card(
            "card-nil-display-name-is-treated-as-absent",
            Kind::Valid,
            set(card_value(), "display_name", Value::Nil),
            accepted(minimal_card()),
        ),
        card(
            "card-display-name-alex-is-kept",
            Kind::Valid,
            set(card_value(), "display_name", Value::from("Alex")),
            accepted(StatusCard {
                display_name: Some("Alex".to_string()),
                ..minimal_card()
            }),
        ),
        card(
            "card-whitespace-display-name-is-treated-as-absent",
            Kind::Valid,
            set(card_value(), "display_name", Value::from("  ")),
            accepted(minimal_card()),
        ),
        card(
            "card-display-name-at-64-chars-is-kept",
            Kind::Boundary,
            set(card_value(), "display_name", name(DISPLAY_NAME_MAX_CHARS)),
            accepted(StatusCard {
                display_name: Some(text(DISPLAY_NAME_MAX_CHARS)),
                ..minimal_card()
            }),
        ),
        card(
            "card-display-name-of-65-chars-is-truncated-to-64",
            Kind::Boundary,
            set(
                card_value(),
                "display_name",
                name(DISPLAY_NAME_MAX_CHARS + 1),
            ),
            accepted(StatusCard {
                display_name: Some(text(DISPLAY_NAME_MAX_CHARS)),
                ..minimal_card()
            }),
        ),
        card(
            "card-accented-display-name-of-65-chars-is-truncated",
            Kind::Boundary,
            set(
                card_value(),
                "display_name",
                Value::from("é".repeat(DISPLAY_NAME_MAX_CHARS + 1)),
            ),
            accepted(StatusCard {
                display_name: Some("é".repeat(DISPLAY_NAME_MAX_CHARS)),
                ..minimal_card()
            }),
        ),
        card(
            "card-session-and-person-name-are-kept",
            Kind::Valid,
            set(
                set(card_value(), "session", Value::from("review")),
                "person_name",
                Value::from("Alexandra"),
            ),
            accepted(StatusCard {
                session: Some("review".to_string()),
                person_name: Some("Alexandra".to_string()),
                ..minimal_card()
            }),
        ),
        card(
            "card-integer-session-is-treated-as-absent",
            Kind::Invalid,
            set(card_value(), "session", Value::from(7)),
            accepted(minimal_card()),
        ),
        card(
            "card-binary-session-is-treated-as-absent",
            Kind::Invalid,
            set(card_value(), "session", Value::Binary(b"review".to_vec())),
            accepted(minimal_card()),
        ),
        card(
            "card-array-person-name-is-treated-as-absent",
            Kind::Invalid,
            set(card_value(), "person_name", Value::Array(vec![])),
            accepted(minimal_card()),
        ),
        card(
            "card-map-person-name-is-treated-as-absent",
            Kind::Invalid,
            set(
                card_value(),
                "person_name",
                map(vec![("name", Value::from("x"))]),
            ),
            accepted(minimal_card()),
        ),
        card(
            "card-nil-session-and-person-name-are-treated-as-absent",
            Kind::Valid,
            set(
                set(card_value(), "session", Value::Nil),
                "person_name",
                Value::Nil,
            ),
            accepted(minimal_card()),
        ),
        card(
            "card-whitespace-session-and-person-name-are-treated-as-absent",
            Kind::Valid,
            set(
                set(card_value(), "session", Value::from(" \u{200B} ")),
                "person_name",
                Value::from("\u{1b}[0m"),
            ),
            accepted(minimal_card()),
        ),
        card(
            "card-session-and-person-name-at-64-chars-are-kept",
            Kind::Boundary,
            set(
                set(card_value(), "session", name(NAME_MAX_CHARS)),
                "person_name",
                name(NAME_MAX_CHARS),
            ),
            accepted(StatusCard {
                session: Some(text(NAME_MAX_CHARS)),
                person_name: Some(text(NAME_MAX_CHARS)),
                ..minimal_card()
            }),
        ),
        card(
            "card-session-and-person-name-of-65-chars-are-truncated-to-64",
            Kind::Boundary,
            set(
                set(card_value(), "session", name(NAME_MAX_CHARS + 1)),
                "person_name",
                Value::from("é".repeat(NAME_MAX_CHARS + 1)),
            ),
            accepted(StatusCard {
                session: Some(text(NAME_MAX_CHARS)),
                person_name: Some("é".repeat(NAME_MAX_CHARS)),
                ..minimal_card()
            }),
        ),
        card(
            "card-session-and-person-name-are-cleaned-to-display-text",
            Kind::Valid,
            set(
                set(
                    card_value(),
                    "session",
                    Value::from("re\u{1b}[31mview\u{202E}\u{2060}"),
                ),
                "person_name",
                Value::from("  Alex\u{200B}andra\u{2060}  "),
            ),
            accepted(StatusCard {
                session: Some("review".to_string()),
                person_name: Some("Alexandra".to_string()),
                ..minimal_card()
            }),
        ),
        card(
            "card-binary-objective-is-malformed",
            Kind::Invalid,
            set(card_value(), "objective", Value::Binary(b"ship".to_vec())),
            malformed("`objective` is not a string"),
        ),
        card(
            "card-integer-objective-is-malformed",
            Kind::Invalid,
            set(card_value(), "objective", Value::from(7)),
            malformed("`objective` is not a string"),
        ),
        card(
            "card-nil-objective-is-treated-as-absent",
            Kind::Valid,
            set(card_value(), "objective", Value::Nil),
            accepted(minimal_card()),
        ),
        card(
            "card-objective-ship-it-is-kept",
            Kind::Valid,
            set(card_value(), "objective", Value::from("ship it")),
            accepted(StatusCard {
                objective: Some("ship it".to_string()),
                ..minimal_card()
            }),
        ),
        card(
            "card-objective-at-280-chars-is-kept",
            Kind::Boundary,
            set(card_value(), "objective", name(OBJECTIVE_MAX_CHARS)),
            accepted(StatusCard {
                objective: Some(text(OBJECTIVE_MAX_CHARS)),
                ..minimal_card()
            }),
        ),
        card(
            "card-objective-of-281-chars-is-truncated-to-280",
            Kind::Boundary,
            set(card_value(), "objective", name(OBJECTIVE_MAX_CHARS + 1)),
            accepted(StatusCard {
                objective: Some(text(OBJECTIVE_MAX_CHARS)),
                ..minimal_card()
            }),
        ),
        card(
            "card-without-state-is-malformed",
            Kind::Invalid,
            without(card_value(), "state"),
            malformed("`state` is missing"),
        ),
        card(
            "card-nil-state-is-malformed",
            Kind::Invalid,
            set(card_value(), "state", Value::Nil),
            malformed("`state` is missing"),
        ),
        card(
            "card-integer-state-is-malformed",
            Kind::Invalid,
            set(card_value(), "state", Value::from(1)),
            malformed("`state` is not a map"),
        ),
        card(
            "card-array-state-is-malformed",
            Kind::Invalid,
            set(card_value(), "state", Value::Array(vec![Value::from(1)])),
            malformed("`state` is not a map"),
        ),
        card(
            "card-string-state-is-malformed",
            Kind::Invalid,
            set(card_value(), "state", Value::from("idle")),
            malformed("`state` is not a map"),
        ),
        card(
            "card-working-state-is-kept",
            Kind::Valid,
            set(card_value(), "state", state(Value::from(STATE_WORKING))),
            accepted(StatusCard {
                state: CardState {
                    code: STATE_WORKING,
                    since_secs: None,
                },
                ..minimal_card()
            }),
        ),
        card(
            "card-string-repo-is-malformed",
            Kind::Invalid,
            set(card_value(), "repo", Value::from("coyote")),
            malformed("`repo` is not a map"),
        ),
        card(
            "card-array-repo-is-malformed",
            Kind::Invalid,
            set(card_value(), "repo", Value::Array(vec![])),
            malformed("`repo` is not a map"),
        ),
        card(
            "card-nil-repo-is-treated-as-absent",
            Kind::Valid,
            set(card_value(), "repo", Value::Nil),
            accepted(minimal_card()),
        ),
        card(
            "card-nil-plan-is-treated-as-absent",
            Kind::Valid,
            set(card_value(), "plan", Value::Nil),
            accepted(minimal_card()),
        ),
        card(
            "card-repo-with-name-and-branch-is-kept",
            Kind::Valid,
            card_sub(
                "repo",
                vec![
                    ("name", Value::from("coyote")),
                    ("branch", Value::from("main")),
                ],
            ),
            accepted(with_repo("coyote", Some("main"))),
        ),
        card(
            "card-string-todo-is-malformed",
            Kind::Invalid,
            set(card_value(), "todo", Value::from("goal")),
            malformed("`todo` is not a map"),
        ),
        card(
            "card-array-todo-is-malformed",
            Kind::Invalid,
            set(card_value(), "todo", Value::Array(vec![])),
            malformed("`todo` is not a map"),
        ),
        card(
            "card-nil-todo-is-treated-as-absent",
            Kind::Valid,
            set(card_value(), "todo", Value::Nil),
            accepted(minimal_card()),
        ),
        card(
            "card-todo-with-goal-done-and-total-is-kept",
            Kind::Valid,
            todo_map(
                Some(Value::from("ship")),
                Value::from(1u32),
                Value::from(2u32),
            ),
            accepted(with_todo(Some("ship"), 1, 2)),
        ),
        card(
            "card-string-snapshot-age-is-malformed",
            Kind::Invalid,
            set(card_value(), "snapshot_age_secs", Value::from("5")),
            malformed("`snapshot_age_secs` is not a non-negative integer"),
        ),
        card(
            "card-negative-snapshot-age-is-malformed",
            Kind::Invalid,
            set(card_value(), "snapshot_age_secs", Value::from(-1)),
            malformed("`snapshot_age_secs` is not a non-negative integer"),
        ),
        card(
            "card-float-snapshot-age-is-malformed",
            Kind::Invalid,
            set(card_value(), "snapshot_age_secs", Value::F64(5.0)),
            malformed("`snapshot_age_secs` is not a non-negative integer"),
        ),
        card(
            "card-nil-snapshot-age-is-treated-as-absent",
            Kind::Valid,
            set(card_value(), "snapshot_age_secs", Value::Nil),
            accepted(minimal_card()),
        ),
        card(
            "card-snapshot-age-5-is-kept",
            Kind::Valid,
            set(card_value(), "snapshot_age_secs", Value::from(5u64)),
            accepted(StatusCard {
                snapshot_age_secs: Some(5),
                ..minimal_card()
            }),
        ),
        card(
            "card-snapshot-age-0-is-kept",
            Kind::Boundary,
            set(card_value(), "snapshot_age_secs", Value::from(0u64)),
            accepted(StatusCard {
                snapshot_age_secs: Some(0),
                ..minimal_card()
            }),
        ),
        card(
            "card-snapshot-age-u64-max-is-kept",
            Kind::Boundary,
            set(card_value(), "snapshot_age_secs", Value::from(u64::MAX)),
            accepted(StatusCard {
                snapshot_age_secs: Some(u64::MAX),
                ..minimal_card()
            }),
        ),
        card(
            "card-without-served-at-is-malformed",
            Kind::Invalid,
            without(card_value(), "served_at_secs"),
            malformed("`served_at_secs` is missing"),
        ),
        card(
            "card-nil-served-at-is-malformed",
            Kind::Invalid,
            set(card_value(), "served_at_secs", Value::Nil),
            malformed("`served_at_secs` is missing"),
        ),
        card(
            "card-string-served-at-is-malformed",
            Kind::Invalid,
            set(card_value(), "served_at_secs", Value::from("now")),
            malformed("`served_at_secs` is not a non-negative integer"),
        ),
        card(
            "card-negative-served-at-is-malformed",
            Kind::Invalid,
            set(card_value(), "served_at_secs", Value::from(-1)),
            malformed("`served_at_secs` is not a non-negative integer"),
        ),
        card(
            "card-float-served-at-is-malformed",
            Kind::Invalid,
            set(card_value(), "served_at_secs", Value::F64(1.7e9)),
            malformed("`served_at_secs` is not a non-negative integer"),
        ),
        card(
            "card-served-at-0-is-kept",
            Kind::Boundary,
            set(card_value(), "served_at_secs", Value::from(0u64)),
            accepted(StatusCard {
                served_at_secs: 0,
                ..minimal_card()
            }),
        ),
        card(
            "card-served-at-u64-max-is-kept",
            Kind::Boundary,
            set(card_value(), "served_at_secs", Value::from(u64::MAX)),
            accepted(StatusCard {
                served_at_secs: u64::MAX,
                ..minimal_card()
            }),
        ),
        card(
            "card-unknown-key-is-ignored",
            Kind::Valid,
            with(card_value(), "unknown", Value::from(1)),
            accepted(minimal_card()),
        ),
        card(
            "card-several-unknown-keys-are-ignored",
            Kind::Valid,
            with(
                with(card_value(), "mood", Value::from("fine")),
                "tags",
                Value::Array(vec![Value::from("a")]),
            ),
            accepted(minimal_card()),
        ),
        card(
            "card-unknown-key-resembling-state-is-ignored",
            Kind::Valid,
            with(card_value(), "state2", Value::from("working")),
            accepted(minimal_card()),
        ),
        card(
            "card-with-the-appendix-d-work-reads-its-profiles",
            Kind::Valid,
            set(card_value(), "work", appendix_d_work()),
            accepted(StatusCard {
                work: Some(appendix_d_offer()),
                ..minimal_card()
            }),
        ),
        card(
            "card-string-work-is-treated-as-absent",
            Kind::Invalid,
            set(card_value(), "work", Value::from("coding")),
            accepted(minimal_card()),
        ),
        card(
            "card-array-work-is-treated-as-absent",
            Kind::Invalid,
            set(card_value(), "work", Value::Array(vec![appendix_d_work()])),
            accepted(minimal_card()),
        ),
        card(
            "card-nil-work-is-treated-as-absent",
            Kind::Valid,
            set(card_value(), "work", Value::Nil),
            accepted(minimal_card()),
        ),
        card(
            "card-work-at-4096-packed-bytes-is-kept",
            Kind::Boundary,
            set(
                card_value(),
                "work",
                appendix_d_work_of(WORK_CARD_MAX_BYTES),
            ),
            accepted(StatusCard {
                work: Some(appendix_d_offer()),
                ..minimal_card()
            }),
        ),
        card(
            "card-work-of-4097-packed-bytes-is-treated-as-absent",
            Kind::Boundary,
            set(
                card_value(),
                "work",
                appendix_d_work_of(WORK_CARD_MAX_BYTES + 1),
            ),
            accepted(minimal_card()),
        ),
        card(
            "card-work-whose-profiles-is-not-an-array-is-treated-as-absent",
            Kind::Invalid,
            card_sub("work", vec![("profiles", Value::from("coding"))]),
            accepted(minimal_card()),
        ),
        card(
            "card-work-with-no-valid-profile-is-treated-as-absent",
            Kind::Invalid,
            card_sub(
                "work",
                vec![(
                    "profiles",
                    Value::Array(vec![
                        Value::from(1),
                        Value::from("coding"),
                        map(vec![("default", Value::from(true))]),
                        map(vec![("name", Value::from(" "))]),
                    ]),
                )],
            ),
            accepted(minimal_card()),
        ),
        card(
            "card-with-a-valid-then-malformed-work-keeps-the-first",
            Kind::Valid,
            with(
                set(card_value(), "work", appendix_d_work()),
                "work",
                Value::from("coding"),
            ),
            accepted(StatusCard {
                work: Some(appendix_d_offer()),
                ..minimal_card()
            }),
        ),
        card(
            "card-with-a-malformed-then-valid-work-reads-as-absent",
            Kind::Invalid,
            with(
                set(card_value(), "work", Value::from("coding")),
                "work",
                appendix_d_work(),
            ),
            accepted(minimal_card()),
        ),
        row(
            "card-encode-of-maximal-card-emits-every-key",
            Kind::Valid,
            Case::CardEncode {
                card: maximal_card(),
                expect: map(vec![
                    ("v", Value::from(1u64)),
                    ("display_name", Value::from(text(DISPLAY_NAME_MAX_CHARS))),
                    ("session", Value::from(text(NAME_MAX_CHARS))),
                    ("person_name", Value::from(text(NAME_MAX_CHARS))),
                    ("objective", Value::from(text(OBJECTIVE_MAX_CHARS))),
                    (
                        "state",
                        map(vec![
                            ("code", Value::from(STATE_WORKING)),
                            ("since_secs", Value::from(60u64)),
                        ]),
                    ),
                    (
                        "repo",
                        map(vec![
                            ("name", Value::from(text(REPO_NAME_MAX_CHARS))),
                            ("branch", Value::from(text(BRANCH_MAX_CHARS))),
                        ]),
                    ),
                    (
                        "todo",
                        map(vec![
                            ("goal", Value::from(text(TODO_GOAL_MAX_CHARS))),
                            ("done", Value::from(3u32)),
                            ("total", Value::from(7u32)),
                        ]),
                    ),
                    ("about", Value::from(text(ABOUT_MAX_CHARS))),
                    ("caps", Value::Array(vec![Value::from("fetch")])),
                    ("snapshot_age_secs", Value::from(5u64)),
                    ("served_at_secs", Value::from(SERVED_AT)),
                ]),
            },
        ),
        row(
            "card-encode-leaves-out-absent-optional-subkeys",
            Kind::Valid,
            Case::CardEncode {
                card: StatusCard {
                    objective: Some("ship".to_string()),
                    repo: Some(repo("coyote", None)),
                    todo: Some(CardTodo {
                        goal: None,
                        done: 0,
                        total: 0,
                    }),
                    ..minimal_card()
                },
                expect: map(vec![
                    ("v", Value::from(1u64)),
                    ("objective", Value::from("ship")),
                    ("state", map(vec![("code", Value::from(STATE_IDLE))])),
                    ("repo", map(vec![("name", Value::from("coyote"))])),
                    (
                        "todo",
                        map(vec![
                            ("done", Value::from(0u32)),
                            ("total", Value::from(0u32)),
                        ]),
                    ),
                    ("served_at_secs", Value::from(SERVED_AT)),
                ]),
            },
        ),
        row(
            "card-encode-of-minimal-card-emits-only-required-keys",
            Kind::Valid,
            Case::CardEncode {
                card: minimal_card(),
                expect: card_value(),
            },
        ),
        row(
            "card-encode-of-repo-without-branch-leaves-branch-out",
            Kind::Valid,
            Case::CardEncode {
                card: with_repo("coyote", None),
                expect: map(vec![
                    ("v", Value::from(1u64)),
                    ("state", map(vec![("code", Value::from(STATE_IDLE))])),
                    ("repo", map(vec![("name", Value::from("coyote"))])),
                    ("served_at_secs", Value::from(SERVED_AT)),
                ]),
            },
        ),
        card(
            "card-nil-optional-keys-are-treated-as-absent",
            Kind::Valid,
            set(
                set(
                    set(card_value(), "display_name", Value::Nil),
                    "repo",
                    Value::Nil,
                ),
                "snapshot_age_secs",
                Value::Nil,
            ),
            accepted(minimal_card()),
        ),
        card(
            "card-nil-state-since-secs-is-treated-as-absent",
            Kind::Valid,
            set(
                card_value(),
                "state",
                map(vec![
                    ("code", Value::from(STATE_IDLE)),
                    ("since_secs", Value::Nil),
                ]),
            ),
            accepted(minimal_card()),
        ),
        card(
            "card-nil-required-v-is-not-absent",
            Kind::Invalid,
            set(card_value(), "v", Value::Nil),
            malformed("`v` is missing"),
        ),
        card(
            "card-nil-required-state-is-not-absent",
            Kind::Invalid,
            set(card_value(), "state", Value::Nil),
            malformed("`state` is missing"),
        ),
        card(
            "card-nil-required-served-at-is-not-absent",
            Kind::Invalid,
            set(card_value(), "served_at_secs", Value::Nil),
            malformed("`served_at_secs` is missing"),
        ),
        card(
            "card-nil-required-state-code-is-not-absent",
            Kind::Invalid,
            set(card_value(), "state", map(vec![("code", Value::Nil)])),
            malformed("`state.code` is missing"),
        ),
        card(
            "card-empty-state-map-is-malformed",
            Kind::Invalid,
            set(card_value(), "state", Value::Map(vec![])),
            malformed("`state.code` is missing"),
        ),
        card(
            "card-nil-state-code-is-malformed",
            Kind::Invalid,
            set(card_value(), "state", state(Value::Nil)),
            malformed("`state.code` is missing"),
        ),
        card(
            "card-state-code-256-is-kept-as-sent",
            Kind::Boundary,
            set(card_value(), "state", state(Value::from(256u64))),
            accepted(StatusCard {
                state: CardState {
                    code: 256,
                    since_secs: None,
                },
                ..minimal_card()
            }),
        ),
        card(
            "card-state-code-2-pow-40-is-kept-as-sent",
            Kind::Boundary,
            set(card_value(), "state", state(Value::from(1u64 << 40))),
            accepted(StatusCard {
                state: CardState {
                    code: 1 << 40,
                    since_secs: None,
                },
                ..minimal_card()
            }),
        ),
        card(
            "card-state-code-u64-max-is-kept-as-sent",
            Kind::Boundary,
            set(card_value(), "state", state(Value::from(u64::MAX))),
            accepted(StatusCard {
                state: CardState {
                    code: u64::MAX,
                    since_secs: None,
                },
                ..minimal_card()
            }),
        ),
        card(
            "card-string-state-code-is-malformed",
            Kind::Invalid,
            set(card_value(), "state", state(Value::from("1"))),
            malformed("`code` is not a non-negative integer"),
        ),
        card(
            "card-negative-state-code-is-malformed",
            Kind::Invalid,
            set(card_value(), "state", state(Value::from(-1))),
            malformed("`code` is not a non-negative integer"),
        ),
        card(
            "card-boolean-state-code-is-malformed",
            Kind::Invalid,
            set(card_value(), "state", state(Value::Boolean(true))),
            malformed("`code`"),
        ),
        card(
            "card-state-code-0-unknown-is-kept",
            Kind::Valid,
            set(card_value(), "state", state(Value::from(STATE_UNKNOWN))),
            accepted(StatusCard {
                state: CardState {
                    code: 0,
                    since_secs: None,
                },
                ..minimal_card()
            }),
        ),
        card(
            "card-state-code-2-working-is-kept",
            Kind::Valid,
            set(card_value(), "state", state(Value::from(STATE_WORKING))),
            accepted(StatusCard {
                state: CardState {
                    code: 2,
                    since_secs: None,
                },
                ..minimal_card()
            }),
        ),
        card(
            "card-state-code-255-is-kept-as-sent",
            Kind::Boundary,
            set(card_value(), "state", state(Value::from(255u64))),
            accepted(StatusCard {
                state: CardState {
                    code: 255,
                    since_secs: None,
                },
                ..minimal_card()
            }),
        ),
        card(
            "card-string-state-since-secs-is-malformed",
            Kind::Invalid,
            set(
                card_value(),
                "state",
                map(vec![
                    ("code", Value::from(STATE_IDLE)),
                    ("since_secs", Value::from("60")),
                ]),
            ),
            malformed("`since_secs` is not a non-negative integer"),
        ),
        card(
            "card-negative-state-since-secs-is-malformed",
            Kind::Invalid,
            set(
                card_value(),
                "state",
                map(vec![
                    ("code", Value::from(STATE_IDLE)),
                    ("since_secs", Value::from(-60)),
                ]),
            ),
            malformed("`since_secs` is not a non-negative integer"),
        ),
        card(
            "card-state-without-since-secs-is-accepted",
            Kind::Valid,
            card_value(),
            accepted(with_state(None)),
        ),
        card(
            "card-state-since-secs-60-is-kept",
            Kind::Valid,
            set(
                card_value(),
                "state",
                map(vec![
                    ("code", Value::from(STATE_IDLE)),
                    ("since_secs", Value::from(60u64)),
                ]),
            ),
            accepted(with_state(Some(60))),
        ),
        card(
            "card-state-since-secs-u64-max-is-kept",
            Kind::Boundary,
            set(
                card_value(),
                "state",
                map(vec![
                    ("code", Value::from(STATE_IDLE)),
                    ("since_secs", Value::from(u64::MAX)),
                ]),
            ),
            accepted(with_state(Some(u64::MAX))),
        ),
        card(
            "card-unknown-state-key-after-code-is-ignored",
            Kind::Valid,
            set(
                card_value(),
                "state",
                map(vec![
                    ("code", Value::from(STATE_IDLE)),
                    ("mood", Value::from("fine")),
                ]),
            ),
            accepted(minimal_card()),
        ),
        card(
            "card-unknown-state-key-before-code-is-ignored",
            Kind::Valid,
            set(
                card_value(),
                "state",
                map(vec![
                    ("label", Value::from("idle")),
                    ("code", Value::from(STATE_IDLE)),
                ]),
            ),
            accepted(minimal_card()),
        ),
        card(
            "card-empty-repo-map-is-malformed",
            Kind::Invalid,
            card_sub("repo", vec![]),
            malformed("`repo.name` is missing or blank"),
        ),
        card(
            "card-nil-repo-name-is-malformed",
            Kind::Invalid,
            card_sub("repo", vec![("name", Value::Nil)]),
            malformed("`repo.name` is missing or blank"),
        ),
        card(
            "card-whitespace-repo-name-is-malformed",
            Kind::Invalid,
            card_sub("repo", vec![("name", Value::from("  "))]),
            malformed("`repo.name` is missing or blank"),
        ),
        card(
            "card-repo-name-of-only-invisible-characters-is-malformed",
            Kind::Invalid,
            card_sub("repo", vec![("name", Value::from("\u{200B}\u{1b}[2J"))]),
            malformed("`repo.name` is missing or blank"),
        ),
        card(
            "card-integer-repo-name-is-malformed",
            Kind::Invalid,
            card_sub("repo", vec![("name", Value::from(7))]),
            malformed("`name` is not a string"),
        ),
        card(
            "card-binary-repo-name-is-malformed",
            Kind::Invalid,
            card_sub("repo", vec![("name", Value::Binary(b"coyote".to_vec()))]),
            malformed("`name` is not a string"),
        ),
        card(
            "card-repo-name-without-branch-is-kept",
            Kind::Valid,
            card_sub("repo", vec![("name", Value::from("coyote"))]),
            accepted(with_repo("coyote", None)),
        ),
        card(
            "card-repo-name-at-64-chars-is-kept",
            Kind::Boundary,
            card_sub("repo", vec![("name", name(REPO_NAME_MAX_CHARS))]),
            accepted(with_repo(&text(REPO_NAME_MAX_CHARS), None)),
        ),
        card(
            "card-repo-name-of-65-chars-is-truncated-to-64",
            Kind::Boundary,
            card_sub("repo", vec![("name", name(REPO_NAME_MAX_CHARS + 1))]),
            accepted(with_repo(&text(REPO_NAME_MAX_CHARS), None)),
        ),
        card(
            "card-integer-repo-branch-is-malformed",
            Kind::Invalid,
            card_sub(
                "repo",
                vec![("name", Value::from("coyote")), ("branch", Value::from(7))],
            ),
            malformed("`branch` is not a string"),
        ),
        card(
            "card-binary-repo-branch-is-malformed",
            Kind::Invalid,
            card_sub(
                "repo",
                vec![
                    ("name", Value::from("coyote")),
                    ("branch", Value::Binary(b"main".to_vec())),
                ],
            ),
            malformed("`branch` is not a string"),
        ),
        card(
            "card-empty-plan-map-is-malformed",
            Kind::Invalid,
            card_sub("plan", vec![]),
            malformed("`plan.title` is missing or blank"),
        ),
        card(
            "card-nil-plan-title-is-malformed",
            Kind::Invalid,
            card_sub("plan", vec![("title", Value::Nil)]),
            malformed("`plan.title` is missing or blank"),
        ),
        card(
            "card-whitespace-plan-title-is-malformed",
            Kind::Invalid,
            card_sub("plan", vec![("title", Value::from("  "))]),
            malformed("`plan.title` is missing or blank"),
        ),
        card(
            "card-plan-title-of-only-invisible-characters-is-malformed",
            Kind::Invalid,
            card_sub("plan", vec![("title", Value::from("\u{200B}\u{1b}[2J"))]),
            malformed("`plan.title` is missing or blank"),
        ),
        card(
            "card-integer-plan-title-is-malformed",
            Kind::Invalid,
            card_sub("plan", vec![("title", Value::from(7))]),
            malformed("`title` is not a string"),
        ),
        card(
            "card-plan-title-at-120-chars-is-accepted",
            Kind::Boundary,
            card_sub("plan", vec![("title", name(PLAN_TITLE_MAX_CHARS))]),
            accepted(minimal_card()),
        ),
        card(
            "card-plan-title-of-121-chars-is-accepted",
            Kind::Boundary,
            card_sub("plan", vec![("title", name(PLAN_TITLE_MAX_CHARS + 1))]),
            accepted(minimal_card()),
        ),
        card(
            "card-plan-with-an-unknown-sub-key-is-accepted-without-it",
            Kind::Valid,
            card_sub(
                "plan",
                vec![
                    ("title", Value::from("Ship")),
                    ("owner", Value::from("ada")),
                ],
            ),
            accepted(minimal_card()),
        ),
        card(
            "card-nil-repo-branch-is-treated-as-absent",
            Kind::Valid,
            card_sub(
                "repo",
                vec![("name", Value::from("coyote")), ("branch", Value::Nil)],
            ),
            accepted(with_repo("coyote", None)),
        ),
        card(
            "card-whitespace-repo-branch-is-treated-as-absent",
            Kind::Valid,
            card_sub(
                "repo",
                vec![
                    ("name", Value::from("coyote")),
                    ("branch", Value::from("  ")),
                ],
            ),
            accepted(with_repo("coyote", None)),
        ),
        card(
            "card-repo-branch-main-is-kept",
            Kind::Valid,
            card_sub(
                "repo",
                vec![
                    ("name", Value::from("coyote")),
                    ("branch", Value::from("main")),
                ],
            ),
            accepted(with_repo("coyote", Some("main"))),
        ),
        card(
            "card-repo-branch-at-64-chars-is-kept",
            Kind::Boundary,
            card_sub(
                "repo",
                vec![
                    ("name", Value::from("coyote")),
                    ("branch", name(BRANCH_MAX_CHARS)),
                ],
            ),
            accepted(with_repo("coyote", Some(text(BRANCH_MAX_CHARS).as_str()))),
        ),
        card(
            "card-repo-branch-of-65-chars-is-truncated-to-64",
            Kind::Boundary,
            card_sub(
                "repo",
                vec![
                    ("name", Value::from("coyote")),
                    ("branch", name(BRANCH_MAX_CHARS + 1)),
                ],
            ),
            accepted(with_repo("coyote", Some(text(BRANCH_MAX_CHARS).as_str()))),
        ),
        card(
            "card-unknown-repo-key-after-name-is-ignored",
            Kind::Valid,
            card_sub(
                "repo",
                vec![
                    ("name", Value::from("coyote")),
                    ("remote", Value::from("origin")),
                ],
            ),
            accepted(with_repo("coyote", None)),
        ),
        card(
            "card-unknown-repo-key-before-name-is-ignored",
            Kind::Valid,
            card_sub(
                "repo",
                vec![
                    ("path", Value::from("/home")),
                    ("name", Value::from("coyote")),
                ],
            ),
            accepted(with_repo("coyote", None)),
        ),
        card(
            "card-integer-todo-goal-is-malformed",
            Kind::Invalid,
            todo_map(Some(Value::from(7)), Value::from(1u32), Value::from(2u32)),
            malformed("`goal` is not a string"),
        ),
        card(
            "card-binary-todo-goal-is-malformed",
            Kind::Invalid,
            todo_map(
                Some(Value::Binary(b"ship".to_vec())),
                Value::from(1u32),
                Value::from(2u32),
            ),
            malformed("`goal` is not a string"),
        ),
        card(
            "card-todo-without-goal-is-kept",
            Kind::Valid,
            todo_map(None, Value::from(1u32), Value::from(2u32)),
            accepted(with_todo(None, 1, 2)),
        ),
        card(
            "card-nil-todo-goal-is-treated-as-absent",
            Kind::Valid,
            todo_map(Some(Value::Nil), Value::from(1u32), Value::from(2u32)),
            accepted(with_todo(None, 1, 2)),
        ),
        card(
            "card-todo-goal-ship-is-kept",
            Kind::Valid,
            todo_map(
                Some(Value::from("ship")),
                Value::from(1u32),
                Value::from(2u32),
            ),
            accepted(with_todo(Some("ship"), 1, 2)),
        ),
        card(
            "card-todo-goal-at-280-chars-is-kept",
            Kind::Boundary,
            todo_map(
                Some(name(TODO_GOAL_MAX_CHARS)),
                Value::from(1u32),
                Value::from(2u32),
            ),
            accepted(with_todo(Some(text(TODO_GOAL_MAX_CHARS).as_str()), 1, 2)),
        ),
        card(
            "card-todo-goal-of-281-chars-is-truncated-to-280",
            Kind::Boundary,
            todo_map(
                Some(name(TODO_GOAL_MAX_CHARS + 1)),
                Value::from(1u32),
                Value::from(2u32),
            ),
            accepted(with_todo(Some(text(TODO_GOAL_MAX_CHARS).as_str()), 1, 2)),
        ),
        card(
            "card-todo-without-done-is-malformed",
            Kind::Invalid,
            card_sub("todo", vec![("total", Value::from(2u32))]),
            malformed("`done` is missing"),
        ),
        card(
            "card-nil-todo-done-is-malformed",
            Kind::Invalid,
            todo_map(None, Value::Nil, Value::from(2u32)),
            malformed("`done` is missing"),
        ),
        card(
            "card-todo-done-2-pow-32-saturates-to-u32-max",
            Kind::Boundary,
            todo_map(None, Value::from(1u64 << 32), Value::from(2u32)),
            accepted(with_todo(None, u32::MAX, 2)),
        ),
        card(
            "card-todo-done-2-pow-33-saturates-to-u32-max",
            Kind::Boundary,
            todo_map(None, Value::from(1u64 << 33), Value::from(2u32)),
            accepted(with_todo(None, u32::MAX, 2)),
        ),
        card(
            "card-string-todo-done-is-malformed",
            Kind::Invalid,
            todo_map(None, Value::from("1"), Value::from(2u32)),
            malformed("`done` is not a non-negative integer"),
        ),
        card(
            "card-negative-todo-done-is-malformed",
            Kind::Invalid,
            todo_map(None, Value::from(-1), Value::from(2u32)),
            malformed("`done` is not a non-negative integer"),
        ),
        card(
            "card-todo-done-and-total-at-u32-max-are-kept",
            Kind::Boundary,
            todo_map(None, Value::from(u32::MAX), Value::from(u32::MAX)),
            accepted(with_todo(None, u32::MAX, u32::MAX)),
        ),
        card(
            "card-todo-counts-at-u64-max-saturate-to-u32-max",
            Kind::Boundary,
            todo_map(None, Value::from(u64::MAX), Value::from(u64::MAX)),
            accepted(with_todo(None, u32::MAX, u32::MAX)),
        ),
        card(
            "card-todo-done-and-total-of-0-are-kept",
            Kind::Boundary,
            todo_map(None, Value::from(0u32), Value::from(0u32)),
            accepted(with_todo(None, 0, 0)),
        ),
        card(
            "card-todo-without-total-is-malformed",
            Kind::Invalid,
            card_sub("todo", vec![("done", Value::from(1u32))]),
            malformed("`total` is missing"),
        ),
        card(
            "card-nil-todo-total-is-malformed",
            Kind::Invalid,
            todo_map(None, Value::from(1u32), Value::Nil),
            malformed("`total` is missing"),
        ),
        card(
            "card-todo-total-2-pow-32-saturates-to-u32-max",
            Kind::Boundary,
            todo_map(None, Value::from(1u32), Value::from(1u64 << 32)),
            accepted(with_todo(None, 1, u32::MAX)),
        ),
        card(
            "card-todo-total-2-pow-33-saturates-to-u32-max",
            Kind::Boundary,
            todo_map(None, Value::from(1u32), Value::from(1u64 << 33)),
            accepted(with_todo(None, 1, u32::MAX)),
        ),
        card(
            "card-string-todo-total-is-malformed",
            Kind::Invalid,
            todo_map(None, Value::from(1u32), Value::from("2")),
            malformed("`total` is not a non-negative integer"),
        ),
        card(
            "card-negative-todo-total-is-malformed",
            Kind::Invalid,
            todo_map(None, Value::from(1u32), Value::from(-2)),
            malformed("`total` is not a non-negative integer"),
        ),
        card(
            "card-todo-total-at-u32-max-is-kept",
            Kind::Boundary,
            todo_map(None, Value::from(1u32), Value::from(u32::MAX)),
            accepted(with_todo(None, 1, u32::MAX)),
        ),
        card(
            "card-todo-total-of-u64-max-saturates-to-u32-max",
            Kind::Boundary,
            todo_map(None, Value::from(1u32), Value::from(u64::MAX)),
            accepted(with_todo(None, 1, u32::MAX)),
        ),
        card(
            "card-todo-done-5-of-total-2-is-kept",
            Kind::Valid,
            todo_map(None, Value::from(5u32), Value::from(2u32)),
            accepted(with_todo(None, 5, 2)),
        ),
        card(
            "card-unknown-todo-key-after-counts-is-ignored",
            Kind::Valid,
            card_sub(
                "todo",
                vec![
                    ("done", Value::from(1u32)),
                    ("total", Value::from(2u32)),
                    ("items", Value::Array(vec![])),
                ],
            ),
            accepted(with_todo(None, 1, 2)),
        ),
        card(
            "card-unknown-todo-key-before-counts-is-ignored",
            Kind::Valid,
            card_sub(
                "todo",
                vec![
                    ("owner", Value::from("me")),
                    ("done", Value::from(1u32)),
                    ("total", Value::from(2u32)),
                ],
            ),
            accepted(with_todo(None, 1, 2)),
        ),
        card(
            "card-state-code-7-is-kept-as-sent",
            Kind::Valid,
            set(card_value(), "state", state(Value::from(7u8))),
            accepted(StatusCard {
                state: CardState {
                    code: 7,
                    since_secs: None,
                },
                ..minimal_card()
            }),
        ),
        card(
            "card-state-code-200-is-kept-as-sent",
            Kind::Valid,
            set(card_value(), "state", state(Value::from(200u8))),
            accepted(StatusCard {
                state: CardState {
                    code: 200,
                    since_secs: None,
                },
                ..minimal_card()
            }),
        ),
        card(
            "card-state-code-3-is-kept-as-sent",
            Kind::Boundary,
            set(card_value(), "state", state(Value::from(3u8))),
            accepted(StatusCard {
                state: CardState {
                    code: 3,
                    since_secs: None,
                },
                ..minimal_card()
            }),
        ),
        row(
            "card-every-u64-field-at-u64-max-is-kept",
            Kind::Boundary,
            Case::Card {
                value: set(
                    set(
                        set(card_value(), "served_at_secs", Value::from(u64::MAX)),
                        "state",
                        map(vec![
                            ("code", Value::from(u64::MAX)),
                            ("since_secs", Value::from(u64::MAX)),
                        ]),
                    ),
                    "snapshot_age_secs",
                    Value::from(u64::MAX),
                ),
                expect: accepted(StatusCard {
                    state: CardState {
                        code: u64::MAX,
                        since_secs: Some(u64::MAX),
                    },
                    snapshot_age_secs: Some(u64::MAX),
                    served_at_secs: u64::MAX,
                    ..minimal_card()
                }),
            },
        ),
        card(
            "card-todo-done-9-of-total-1-is-kept",
            Kind::Valid,
            todo_map(None, Value::from(9u32), Value::from(1u32)),
            accepted(with_todo(None, 9, 1)),
        ),
    ]
}

// ---------------------------------------------------------------------------------------
// The message body, the acknowledgement, the typed refusal and the LXMF form
// ---------------------------------------------------------------------------------------

fn message(name: &'static str, kind: Kind, value: Value, expect: BodyAction) -> Vector {
    row(name, kind, Case::MessageBody { value, expect })
}

fn refused(reason: &'static str) -> BodyAction {
    BodyAction::InvalidData(reason)
}

fn ack(name: &'static str, kind: Kind, value: Value, expect: bool) -> Vector {
    row(
        name,
        kind,
        Case::Ack {
            value,
            id: "m-1",
            expect,
        },
    )
}

fn lxmf_peer(name: &'static str, kind: Kind, message: InboundMessage, expect: PeerLxmf) -> Vector {
    row(name, kind, Case::LxmfPeer { message, expect })
}

fn peer_malformed(reason: &'static str) -> PeerLxmf {
    PeerLxmf::Malformed(reason)
}

fn outbound_row(
    name: &'static str,
    kind: Kind,
    content: &str,
    title: Option<&str>,
    in_reply_to: Option<&'static str>,
    fields: Option<serde_json::Value>,
    expect: OutboundAction,
) -> Vector {
    row(
        name,
        kind,
        Case::Outbound {
            kind: PeerKind::Message,
            content: content.to_string(),
            title: title.map(str::to_string),
            in_reply_to,
            fields,
            expect,
        },
    )
}

fn minted(content: &str, title: Option<&str>, in_reply_to: Option<&str>) -> OutboundAction {
    OutboundAction::Minted {
        content: content.to_string(),
        title: title.map(str::to_string),
        in_reply_to: in_reply_to.map(str::to_string),
    }
}

const V_ERR: &str = "v is missing or not the supported version";
const KIND_ERR: &str = "kind is missing or unknown";
const ID_ERR: &str = "id is missing, blank, too long or outside the id alphabet";
const IN_REPLY_TO_ERR: &str = "in_reply_to is not a message id";
const REPLY_WITHOUT_IN_REPLY_TO: &str = "in_reply_to is missing on a reply";
const TITLE_ERR: &str = "title is not text or is too long";
const CONTENT_ERR: &str = "content is missing, not text or too long";
const FIELDS_ERR: &str = "fields is not a map";

fn message_vectors() -> Vec<Vector> {
    let sixty_four = text(PEER_ID_MAX_CHARS);
    let all_alphabet = "aZ09_.:-";
    vec![
        message(
            "body-without-v-is-refused",
            Kind::Invalid,
            without(body_value(), "v"),
            refused(V_ERR),
        ),
        message(
            "body-v-nil-is-refused",
            Kind::Invalid,
            set(body_value(), "v", Value::Nil),
            refused(V_ERR),
        ),
        message(
            "body-v-2-is-refused",
            Kind::Invalid,
            set(body_value(), "v", Value::from(2u64)),
            refused(V_ERR),
        ),
        message(
            "body-v-0-is-refused",
            Kind::Invalid,
            set(body_value(), "v", Value::from(0u64)),
            refused(V_ERR),
        ),
        message(
            "body-v-as-text-1-is-refused",
            Kind::Invalid,
            set(body_value(), "v", Value::from("1")),
            refused(V_ERR),
        ),
        message(
            "body-v-as-float-1-is-refused",
            Kind::Invalid,
            set(body_value(), "v", Value::F64(1.0)),
            refused(V_ERR),
        ),
        message(
            "body-v-negative-1-is-refused",
            Kind::Invalid,
            set(body_value(), "v", Value::from(-1)),
            refused(V_ERR),
        ),
        message(
            "body-v-1-is-accepted",
            Kind::Boundary,
            set(body_value(), "v", Value::from(1u64)),
            accepted_body(body()),
        ),
        message(
            "body-without-kind-is-refused",
            Kind::Invalid,
            without(body_value(), "kind"),
            refused(KIND_ERR),
        ),
        message(
            "body-kind-nil-is-refused",
            Kind::Invalid,
            set(body_value(), "kind", Value::Nil),
            refused(KIND_ERR),
        ),
        message(
            "body-kind-shout-is-refused",
            Kind::Invalid,
            set(body_value(), "kind", Value::from("shout")),
            refused(KIND_ERR),
        ),
        message(
            "body-kind-capitalised-message-is-refused",
            Kind::Invalid,
            set(body_value(), "kind", Value::from("Message")),
            refused(KIND_ERR),
        ),
        message(
            "body-kind-with-trailing-space-is-refused",
            Kind::Invalid,
            set(body_value(), "kind", Value::from("message ")),
            refused(KIND_ERR),
        ),
        message(
            "body-kind-as-integer-is-refused",
            Kind::Invalid,
            set(body_value(), "kind", Value::from(1)),
            refused(KIND_ERR),
        ),
        message(
            "body-kind-empty-is-refused",
            Kind::Invalid,
            set(body_value(), "kind", Value::from("")),
            refused(KIND_ERR),
        ),
        message(
            "body-kind-message-is-accepted",
            Kind::Valid,
            set(body_value(), "kind", Value::from("message")),
            accepted_body(body()),
        ),
        message(
            "body-kind-ask-is-accepted",
            Kind::Valid,
            set(body_value(), "kind", Value::from("ask")),
            accepted_body(PeerBody {
                kind: PeerKind::Ask,
                ..body()
            }),
        ),
        message(
            "reply-body-is-accepted",
            Kind::Valid,
            reply_value(),
            accepted_body(reply_body()),
        ),
        message(
            "body-kind-bulletin-is-accepted",
            Kind::Valid,
            set(body_value(), "kind", Value::from("bulletin")),
            accepted_body(PeerBody {
                kind: PeerKind::Bulletin,
                ..body()
            }),
        ),
        message(
            "body-kind-as-binary-is-refused",
            Kind::Invalid,
            set(body_value(), "kind", Value::Binary(b"bulletin".to_vec())),
            refused(KIND_ERR),
        ),
        message(
            "body-without-id-is-refused",
            Kind::Invalid,
            without(body_value(), "id"),
            refused(ID_ERR),
        ),
        message(
            "body-id-nil-is-refused",
            Kind::Invalid,
            set(body_value(), "id", Value::Nil),
            refused(ID_ERR),
        ),
        message(
            "body-id-empty-is-refused",
            Kind::Invalid,
            set(body_value(), "id", Value::from("")),
            refused(ID_ERR),
        ),
        message(
            "body-id-of-65-chars-is-refused",
            Kind::Invalid,
            set(body_value(), "id", Value::from(text(PEER_ID_MAX_CHARS + 1))),
            refused(ID_ERR),
        ),
        message(
            "body-id-with-a-space-is-refused",
            Kind::Invalid,
            set(body_value(), "id", Value::from("has space")),
            refused(ID_ERR),
        ),
        message(
            "body-id-with-non-ascii-is-refused",
            Kind::Invalid,
            set(body_value(), "id", Value::from("ünïcode")),
            refused(ID_ERR),
        ),
        message(
            "body-id-with-a-slash-is-refused",
            Kind::Invalid,
            set(body_value(), "id", Value::from("id/1")),
            refused(ID_ERR),
        ),
        message(
            "body-id-as-integer-is-refused",
            Kind::Invalid,
            set(body_value(), "id", Value::from(7)),
            refused(ID_ERR),
        ),
        message(
            "body-id-as-binary-is-refused",
            Kind::Invalid,
            set(body_value(), "id", Value::Binary(b"m-1".to_vec())),
            refused(ID_ERR),
        ),
        message(
            "body-id-of-64-chars-is-accepted",
            Kind::Boundary,
            set(body_value(), "id", Value::from(sixty_four.as_str())),
            accepted_body(PeerBody {
                id: sixty_four.clone(),
                ..body()
            }),
        ),
        message(
            "body-id-of-1-char-is-accepted",
            Kind::Boundary,
            set(body_value(), "id", Value::from("a")),
            accepted_body(PeerBody {
                id: "a".to_string(),
                ..body()
            }),
        ),
        message(
            "body-id-using-the-whole-alphabet-is-accepted",
            Kind::Valid,
            set(body_value(), "id", Value::from(all_alphabet)),
            accepted_body(PeerBody {
                id: all_alphabet.to_string(),
                ..body()
            }),
        ),
        message(
            "body-id-as-32-hex-chars-is-accepted",
            Kind::Valid,
            set(
                body_value(),
                "id",
                Value::from("0123456789abcdef0123456789abcdef"),
            ),
            accepted_body(PeerBody {
                id: "0123456789abcdef0123456789abcdef".to_string(),
                ..body()
            }),
        ),
        message(
            "body-in-reply-to-empty-is-refused",
            Kind::Invalid,
            set(body_value(), "in_reply_to", Value::from("")),
            refused(IN_REPLY_TO_ERR),
        ),
        message(
            "body-in-reply-to-of-65-chars-is-refused",
            Kind::Invalid,
            set(
                body_value(),
                "in_reply_to",
                Value::from(text(PEER_ID_MAX_CHARS + 1)),
            ),
            refused(IN_REPLY_TO_ERR),
        ),
        message(
            "body-in-reply-to-with-a-space-is-refused",
            Kind::Invalid,
            set(body_value(), "in_reply_to", Value::from("a b")),
            refused(IN_REPLY_TO_ERR),
        ),
        message(
            "body-in-reply-to-as-integer-is-refused",
            Kind::Invalid,
            set(body_value(), "in_reply_to", Value::from(7)),
            refused(IN_REPLY_TO_ERR),
        ),
        message(
            "body-in-reply-to-as-array-is-refused",
            Kind::Invalid,
            set(body_value(), "in_reply_to", Value::Array(vec![])),
            refused(IN_REPLY_TO_ERR),
        ),
        message(
            "body-in-reply-to-as-binary-is-refused",
            Kind::Invalid,
            set(body_value(), "in_reply_to", Value::Binary(b"m-0".to_vec())),
            refused(IN_REPLY_TO_ERR),
        ),
        message(
            "reply-body-without-in-reply-to-is-refused",
            Kind::Invalid,
            set(body_value(), "kind", Value::from("reply")),
            refused(REPLY_WITHOUT_IN_REPLY_TO),
        ),
        message(
            "body-without-in-reply-to-is-accepted",
            Kind::Valid,
            body_value(),
            accepted_body(body()),
        ),
        message(
            "body-in-reply-to-nil-is-accepted",
            Kind::Valid,
            set(body_value(), "in_reply_to", Value::Nil),
            accepted_body(body()),
        ),
        message(
            "body-in-reply-to-m-0-is-kept",
            Kind::Valid,
            set(body_value(), "in_reply_to", Value::from("m-0")),
            accepted_body(PeerBody {
                in_reply_to: Some("m-0".to_string()),
                ..body()
            }),
        ),
        message(
            "bulletin-body-in-reply-to-is-dropped",
            Kind::Valid,
            set(
                set(body_value(), "kind", Value::from("bulletin")),
                "in_reply_to",
                Value::from("m-0"),
            ),
            accepted_body(PeerBody {
                kind: PeerKind::Bulletin,
                ..body()
            }),
        ),
        message(
            "body-in-reply-to-of-64-chars-is-kept",
            Kind::Boundary,
            set(
                body_value(),
                "in_reply_to",
                Value::from(sixty_four.as_str()),
            ),
            accepted_body(PeerBody {
                in_reply_to: Some(sixty_four.clone()),
                ..body()
            }),
        ),
        message(
            "body-title-as-integer-is-refused",
            Kind::Invalid,
            set(body_value(), "title", Value::from(7)),
            refused(TITLE_ERR),
        ),
        message(
            "body-title-as-boolean-is-refused",
            Kind::Invalid,
            set(body_value(), "title", Value::Boolean(true)),
            refused(TITLE_ERR),
        ),
        message(
            "body-title-as-binary-is-refused",
            Kind::Invalid,
            set(body_value(), "title", Value::Binary(b"t".to_vec())),
            refused(TITLE_ERR),
        ),
        message(
            "body-title-of-121-chars-is-refused",
            Kind::Invalid,
            set(
                body_value(),
                "title",
                Value::from(text(PEER_TITLE_MAX_CHARS + 1)),
            ),
            refused(TITLE_ERR),
        ),
        message(
            "body-title-of-121-multibyte-chars-is-refused",
            Kind::Invalid,
            set(
                body_value(),
                "title",
                Value::from("é".repeat(PEER_TITLE_MAX_CHARS + 1)),
            ),
            refused(TITLE_ERR),
        ),
        message(
            "body-title-nil-is-accepted",
            Kind::Valid,
            set(body_value(), "title", Value::Nil),
            accepted_body(body()),
        ),
        message(
            "body-title-text-is-kept",
            Kind::Valid,
            set(body_value(), "title", Value::from("Re: hi")),
            accepted_body(PeerBody {
                title: Some("Re: hi".to_string()),
                ..body()
            }),
        ),
        message(
            "body-title-empty-is-kept",
            Kind::Valid,
            set(body_value(), "title", Value::from("")),
            accepted_body(PeerBody {
                title: Some(String::new()),
                ..body()
            }),
        ),
        message(
            "body-title-of-120-chars-is-kept",
            Kind::Boundary,
            set(
                body_value(),
                "title",
                Value::from(text(PEER_TITLE_MAX_CHARS)),
            ),
            accepted_body(PeerBody {
                title: Some(text(PEER_TITLE_MAX_CHARS)),
                ..body()
            }),
        ),
        message(
            "body-title-of-120-multibyte-chars-is-kept",
            Kind::Boundary,
            set(
                body_value(),
                "title",
                Value::from("é".repeat(PEER_TITLE_MAX_CHARS)),
            ),
            accepted_body(PeerBody {
                title: Some("é".repeat(PEER_TITLE_MAX_CHARS)),
                ..body()
            }),
        ),
        message(
            "body-without-content-is-refused",
            Kind::Invalid,
            without(body_value(), "content"),
            refused(CONTENT_ERR),
        ),
        message(
            "body-content-nil-is-refused",
            Kind::Invalid,
            set(body_value(), "content", Value::Nil),
            refused(CONTENT_ERR),
        ),
        message(
            "body-content-as-integer-is-refused",
            Kind::Invalid,
            set(body_value(), "content", Value::from(7)),
            refused(CONTENT_ERR),
        ),
        message(
            "body-content-as-array-is-refused",
            Kind::Invalid,
            set(
                body_value(),
                "content",
                Value::Array(vec![Value::from("hi")]),
            ),
            refused(CONTENT_ERR),
        ),
        message(
            "body-content-of-4001-chars-is-refused",
            Kind::Invalid,
            set(
                body_value(),
                "content",
                Value::from(text(PEER_CONTENT_MAX_CHARS + 1)),
            ),
            refused(CONTENT_ERR),
        ),
        message(
            "body-content-of-4000-chars-is-kept",
            Kind::Boundary,
            set(
                body_value(),
                "content",
                Value::from(text(PEER_CONTENT_MAX_CHARS)),
            ),
            accepted_body(PeerBody {
                content: text(PEER_CONTENT_MAX_CHARS),
                ..body()
            }),
        ),
        message(
            "body-content-empty-is-kept",
            Kind::Boundary,
            set(body_value(), "content", Value::from("")),
            accepted_body(PeerBody {
                content: String::new(),
                ..body()
            }),
        ),
        message(
            "body-content-as-binary-is-refused",
            Kind::Invalid,
            set(body_value(), "content", Value::Binary(b"hi".to_vec())),
            refused(CONTENT_ERR),
        ),
        message(
            "body-fields-as-integer-is-refused",
            Kind::Invalid,
            set(body_value(), "fields", Value::from(7)),
            refused(FIELDS_ERR),
        ),
        message(
            "body-fields-as-json-text-is-refused",
            Kind::Invalid,
            set(body_value(), "fields", Value::from("{}")),
            refused(FIELDS_ERR),
        ),
        message(
            "body-fields-as-array-is-refused",
            Kind::Invalid,
            set(body_value(), "fields", Value::Array(vec![])),
            refused(FIELDS_ERR),
        ),
        message(
            "body-fields-as-boolean-is-refused",
            Kind::Invalid,
            set(body_value(), "fields", Value::Boolean(false)),
            refused(FIELDS_ERR),
        ),
        message(
            "body-fields-nil-is-accepted",
            Kind::Valid,
            set(body_value(), "fields", Value::Nil),
            accepted_body(body()),
        ),
        message(
            "body-fields-empty-map-is-kept",
            Kind::Valid,
            set(body_value(), "fields", Value::Map(vec![])),
            accepted_body(PeerBody {
                fields: Some(serde_json::json!({})),
                ..body()
            }),
        ),
        message(
            "body-fields-mixed-map-is-kept-as-json",
            Kind::Valid,
            set(
                body_value(),
                "fields",
                map(vec![
                    ("n", Value::from(1)),
                    (
                        "list",
                        Value::Array(vec![
                            Value::Boolean(true),
                            Value::Nil,
                            Value::F64(2.5),
                            Value::from("s"),
                        ]),
                    ),
                    ("neg", Value::from(-3)),
                ]),
            ),
            accepted_body(PeerBody {
                fields: Some(
                    serde_json::json!({ "n": 1, "list": [true, null, 2.5, "s"], "neg": -3 }),
                ),
                ..body()
            }),
        ),
        message(
            "body-fields-nested-9-deep-are-dropped",
            Kind::Invalid,
            set(
                body_value(),
                "fields",
                nested_maps(PEER_FIELDS_MAX_DEPTH + 1),
            ),
            accepted_body(PeerBody {
                fields: None,
                ..body()
            }),
        ),
        message(
            "body-fields-nested-13-deep-are-dropped",
            Kind::Invalid,
            set(
                body_value(),
                "fields",
                nested_maps(PEER_FIELDS_MAX_DEPTH + 5),
            ),
            accepted_body(PeerBody {
                fields: None,
                ..body()
            }),
        ),
        row(
            "body-fields-nested-8-deep-are-kept",
            Kind::Boundary,
            Case::Custom(|| {
                let deepest = from_request_body(&set(
                    body_value(),
                    "fields",
                    nested_maps(PEER_FIELDS_MAX_DEPTH),
                ))?;
                ensure(deepest.fields.is_some(), "fields at depth 8 were dropped")?;
                let leaf = (0..PEER_FIELDS_MAX_DEPTH - 1)
                    .fold(Value::from(1), |inner, _| map(vec![("n", inner)]));
                let with_leaf = from_request_body(&set(body_value(), "fields", leaf))?;
                ensure(with_leaf.fields.is_some(), "a leaf at depth 8 was dropped")
            }),
        ),
        row(
            "body-fields-over-4096-bytes-are-dropped",
            Kind::Invalid,
            Case::Custom(|| {
                let big = serde_json::json!({ "blob": text(PEER_FIELDS_MAX_BYTES) });
                let kept = PeerMessage::new(raw(Some(big), None, "hi"));
                same("oversize fields dropped", kept.fields, None)?;
                same("the message kept", kept.content, "hi".to_string())?;
                let fits = fields_at_cap();
                let kept = PeerMessage::new(raw(Some(fits.clone()), None, "hi"));
                same("fields at the cap kept", kept.fields, Some(fits))
            }),
        ),
        message(
            "body-without-ts-has-no-timestamp",
            Kind::Valid,
            without(body_value(), "ts"),
            accepted_body(PeerBody {
                timestamp: None,
                ..body()
            }),
        ),
        message(
            "body-ts-nil-has-no-timestamp",
            Kind::Valid,
            set(body_value(), "ts", Value::Nil),
            accepted_body(PeerBody {
                timestamp: None,
                ..body()
            }),
        ),
        message(
            "body-ts-as-text-has-no-timestamp",
            Kind::Valid,
            set(body_value(), "ts", Value::from("1.5")),
            accepted_body(PeerBody {
                timestamp: None,
                ..body()
            }),
        ),
        message(
            "body-ts-as-boolean-has-no-timestamp",
            Kind::Valid,
            set(body_value(), "ts", Value::Boolean(true)),
            accepted_body(PeerBody {
                timestamp: None,
                ..body()
            }),
        ),
        message(
            "body-ts-nan-has-no-timestamp",
            Kind::Valid,
            set(body_value(), "ts", Value::F64(f64::NAN)),
            accepted_body(PeerBody {
                timestamp: None,
                ..body()
            }),
        ),
        message(
            "body-ts-infinity-has-no-timestamp",
            Kind::Valid,
            set(body_value(), "ts", Value::F64(f64::INFINITY)),
            accepted_body(PeerBody {
                timestamp: None,
                ..body()
            }),
        ),
        message(
            "body-ts-negative-infinity-has-no-timestamp",
            Kind::Valid,
            set(body_value(), "ts", Value::F64(f64::NEG_INFINITY)),
            accepted_body(PeerBody {
                timestamp: None,
                ..body()
            }),
        ),
        message(
            "body-ts-f32-nan-has-no-timestamp",
            Kind::Valid,
            set(body_value(), "ts", Value::F32(f32::NAN)),
            accepted_body(PeerBody {
                timestamp: None,
                ..body()
            }),
        ),
        message(
            "body-ts-as-integer-is-kept-as-float",
            Kind::Valid,
            set(body_value(), "ts", Value::from(1_700_000_000u64)),
            accepted_body(PeerBody {
                timestamp: Some(1_700_000_000.0),
                ..body()
            }),
        ),
        message(
            "body-ts-negative-1-is-kept",
            Kind::Valid,
            set(body_value(), "ts", Value::from(-1)),
            accepted_body(PeerBody {
                timestamp: Some(-1.0),
                ..body()
            }),
        ),
        message(
            "body-ts-as-f32-is-kept",
            Kind::Valid,
            set(body_value(), "ts", Value::F32(1.5)),
            accepted_body(body()),
        ),
        message(
            "body-ts-f64-max-is-kept",
            Kind::Boundary,
            set(body_value(), "ts", Value::F64(f64::MAX)),
            accepted_body(PeerBody {
                timestamp: Some(f64::MAX),
                ..body()
            }),
        ),
        message(
            "body-ts-0-is-kept",
            Kind::Boundary,
            set(body_value(), "ts", Value::F64(0.0)),
            accepted_body(PeerBody {
                timestamp: Some(0.0),
                ..body()
            }),
        ),
        message(
            "body-unknown-key-is-ignored",
            Kind::Valid,
            with(body_value(), "unknown", Value::from(1)),
            accepted_body(body()),
        ),
        message(
            "body-priority-and-tags-keys-are-ignored",
            Kind::Valid,
            with(
                with(body_value(), "priority", Value::from("high")),
                "tags",
                Value::Array(vec![]),
            ),
            accepted_body(body()),
        ),
        message(
            "body-capitalised-kind-key-is-ignored",
            Kind::Valid,
            with(body_value(), "Kind", Value::from("shout")),
            accepted_body(body()),
        ),
        row(
            "encoded-ask-with-title-reply-and-fields-orders-keys",
            Kind::Valid,
            Case::MessageBodyEncode {
                message: OutboundPeer::new(
                    PeerKind::Ask,
                    "q",
                    Some("t"),
                    Some("m-0"),
                    Some(serde_json::json!({ "k": "v" })),
                )
                .unwrap(),
                timestamp: 1.5,
                expect_keys: vec![
                    "v",
                    "kind",
                    "id",
                    "in_reply_to",
                    "title",
                    "content",
                    "fields",
                    "ts",
                ],
            },
        ),
        row(
            "encoded-bulletin-omits-absent-keys",
            Kind::Valid,
            Case::MessageBodyEncode {
                message: outbound(PeerKind::Bulletin, "all hands"),
                timestamp: 1_700_000_000.0,
                expect_keys: vec!["v", "kind", "id", "content", "ts"],
            },
        ),
        row(
            "encoded-reply-carries-in-reply-to",
            Kind::Valid,
            Case::MessageBodyEncode {
                message: OutboundPeer::new(PeerKind::Reply, "a", None, Some("m-0"), None).unwrap(),
                timestamp: 3.0,
                expect_keys: vec!["v", "kind", "id", "in_reply_to", "content", "ts"],
            },
        ),
        row(
            "encoded-reply-with-every-key-orders-keys",
            Kind::Valid,
            Case::MessageBodyEncode {
                message: reply_with_every_key(),
                timestamp: 1.5,
                expect_keys: vec![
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
                ],
            },
        ),
        row(
            "encoded-ask-with-every-key-orders-keys",
            Kind::Valid,
            Case::MessageBodyEncode {
                message: ask_with_every_key(),
                timestamp: 1.5,
                expect_keys: vec![
                    "v", "kind", "id", "thread", "title", "content", "fields", "parts", "ts",
                ],
            },
        ),
        row(
            "encoded-body-v-is-first-and-ts-is-last",
            Kind::Valid,
            Case::Custom(|| {
                let value = to_request_body(&outbound(PeerKind::Message, "hi"), 1.5);
                let entries = value.as_map().ok_or("not a map")?;
                same("v", &entries[0].1, &Value::from(1u64))?;
                same("ts", &entries[4].1, &Value::F64(1.5))
            }),
        ),
        message(
            "body-as-integer-is-not-a-map",
            Kind::Invalid,
            Value::from(7),
            refused("the body is not a map"),
        ),
        message(
            "body-nil-is-not-a-map",
            Kind::Invalid,
            Value::Nil,
            refused("the body is not a map"),
        ),
        message(
            "body-as-text-is-not-a-map",
            Kind::Invalid,
            Value::from("ping"),
            refused("the body is not a map"),
        ),
        message(
            "body-as-array-is-not-a-map",
            Kind::Invalid,
            Value::Array(vec![]),
            refused("the body is not a map"),
        ),
        message(
            "body-empty-map-is-refused-for-missing-v",
            Kind::Invalid,
            Value::Map(vec![]),
            refused(V_ERR),
        ),
        message(
            "body-bad-v-is-reported-before-missing-kind",
            Kind::Invalid,
            set(without(body_value(), "kind"), "v", Value::from(2u64)),
            refused(V_ERR),
        ),
        message(
            "body-bad-kind-is-reported-before-missing-id",
            Kind::Invalid,
            set(without(body_value(), "id"), "kind", Value::from("shout")),
            refused(KIND_ERR),
        ),
        message(
            "body-bad-id-is-reported-before-bad-in-reply-to",
            Kind::Invalid,
            set(
                set(body_value(), "id", Value::from("")),
                "in_reply_to",
                Value::from(""),
            ),
            refused(ID_ERR),
        ),
        message(
            "body-bad-in-reply-to-is-reported-before-bad-title",
            Kind::Invalid,
            set(
                set(body_value(), "in_reply_to", Value::from(7)),
                "title",
                Value::from(7),
            ),
            refused(IN_REPLY_TO_ERR),
        ),
        message(
            "body-bad-title-is-reported-before-missing-content",
            Kind::Invalid,
            set(without(body_value(), "content"), "title", Value::from(7)),
            refused(TITLE_ERR),
        ),
        message(
            "body-missing-content-is-reported-before-bad-fields",
            Kind::Invalid,
            set(without(body_value(), "content"), "fields", Value::from(7)),
            refused(CONTENT_ERR),
        ),
        message(
            "body-bad-fields-is-reported-when-ts-is-absent",
            Kind::Invalid,
            set(without(body_value(), "ts"), "fields", Value::from(7)),
            refused(FIELDS_ERR),
        ),
        message(
            "body-bad-fields-is-reported-despite-an-unknown-key",
            Kind::Invalid,
            set(
                with(body_value(), "unknown", Value::from(1)),
                "fields",
                Value::from(7),
            ),
            refused(FIELDS_ERR),
        ),
        message(
            "body-every-optional-key-nil-is-accepted",
            Kind::Valid,
            set(
                set(
                    set(body_value(), "in_reply_to", Value::Nil),
                    "title",
                    Value::Nil,
                ),
                "fields",
                Value::Nil,
            ),
            accepted_body(body()),
        ),
        message(
            "body-nil-v-is-refused-as-missing",
            Kind::Invalid,
            set(body_value(), "v", Value::Nil),
            refused(V_ERR),
        ),
        message(
            "body-nil-kind-is-refused-as-missing",
            Kind::Invalid,
            set(body_value(), "kind", Value::Nil),
            refused(KIND_ERR),
        ),
        message(
            "body-nil-id-is-refused-as-missing",
            Kind::Invalid,
            set(body_value(), "id", Value::Nil),
            refused(ID_ERR),
        ),
        message(
            "body-nil-content-is-refused-as-missing",
            Kind::Invalid,
            set(body_value(), "content", Value::Nil),
            refused(CONTENT_ERR),
        ),
        message(
            "body-nil-title-does-not-mask-bad-fields",
            Kind::Invalid,
            set(
                set(body_value(), "title", Value::Nil),
                "fields",
                Value::from(7),
            ),
            refused(FIELDS_ERR),
        ),
        outbound_row(
            "outbound-plain-content-is-minted",
            Kind::Valid,
            "hi",
            None,
            None,
            None,
            minted("hi", None, None),
        ),
        outbound_row(
            "outbound-control-sequences-are-stripped",
            Kind::Valid,
            "\u{1b}[2J hi\t",
            Some(" \u{1b}]0;x\u{7}Re: hi "),
            Some("m-0"),
            None,
            minted("hi", Some("Re: hi"), Some("m-0")),
        ),
        outbound_row(
            "outbound-bidi-override-and-zero-width-are-stripped",
            Kind::Valid,
            "Al\u{202E}ex",
            Some("\u{200B}"),
            None,
            None,
            minted("Alex", None, None),
        ),
        outbound_row(
            "outbound-whitespace-only-content-is-minted-empty",
            Kind::Valid,
            "  ",
            None,
            None,
            None,
            minted("", None, None),
        ),
        outbound_row(
            "outbound-content-and-title-at-the-cap-are-minted",
            Kind::Boundary,
            &text(PEER_CONTENT_MAX_CHARS),
            Some(&text(PEER_TITLE_MAX_CHARS)),
            None,
            None,
            minted(
                &text(PEER_CONTENT_MAX_CHARS),
                Some(&text(PEER_TITLE_MAX_CHARS)),
                None,
            ),
        ),
        outbound_row(
            "outbound-zero-width-past-the-cap-is-stripped-then-fits",
            Kind::Boundary,
            &format!("{}\u{200B}", text(PEER_CONTENT_MAX_CHARS)),
            None,
            None,
            None,
            minted(&text(PEER_CONTENT_MAX_CHARS), None, None),
        ),
        outbound_row(
            "outbound-content-of-4001-chars-is-refused",
            Kind::Invalid,
            &text(PEER_CONTENT_MAX_CHARS + 1),
            None,
            None,
            None,
            OutboundAction::Refused(SendError::ContentTooLong {
                chars: 4_001,
                max: 4_000,
            }),
        ),
        outbound_row(
            "outbound-title-of-121-chars-is-refused",
            Kind::Invalid,
            "hi",
            Some(&text(PEER_TITLE_MAX_CHARS + 1)),
            None,
            None,
            OutboundAction::Refused(SendError::TitleTooLong {
                chars: 121,
                max: 120,
            }),
        ),
        outbound_row(
            "outbound-in-reply-to-that-is-not-a-wire-id-is-refused",
            Kind::Invalid,
            "hi",
            None,
            Some("not a wire id"),
            None,
            OutboundAction::Refused(SendError::InvalidFields("in_reply_to is not a message id")),
        ),
        outbound_row(
            "outbound-in-reply-to-of-only-zero-width-is-dropped",
            Kind::Boundary,
            "hi",
            None,
            Some(" \u{200B} "),
            None,
            minted("hi", None, None),
        ),
        outbound_row(
            "outbound-fields-nested-9-deep-are-refused",
            Kind::Invalid,
            "hi",
            None,
            None,
            Some((0..PEER_FIELDS_MAX_DEPTH + 1).fold(
                serde_json::json!(1),
                |inner, _| serde_json::json!({ "n": inner }),
            )),
            OutboundAction::Refused(SendError::InvalidFields("the fields nest too deeply")),
        ),
        outbound_row(
            "outbound-fields-over-4096-bytes-are-refused",
            Kind::Invalid,
            "hi",
            None,
            None,
            Some(serde_json::json!({ "blob": text(PEER_FIELDS_MAX_BYTES) })),
            OutboundAction::Refused(SendError::InvalidFields(
                "the fields are too large once serialised",
            )),
        ),
        row(
            "outbound-ids-are-unique-and-field-text-is-cleaned",
            Kind::Valid,
            Case::Custom(|| {
                let first = outbound(PeerKind::Message, "hi");
                let second = outbound(PeerKind::Message, "hi");
                ensure(first.id != second.id, "two messages minted the same id")?;
                let cleaned = OutboundPeer::new(
                    PeerKind::Message,
                    "hi",
                    None,
                    None,
                    Some(serde_json::json!({ "k\u{1b}[2Jey": "va\u{200B}lue" })),
                )
                .map_err(|err| err.to_string())?;
                same(
                    "fields cleaned",
                    cleaned.fields,
                    Some(serde_json::json!({ "key": "value" })),
                )
            }),
        ),
        ack(
            "ack-with-received-true-is-an-ack",
            Kind::Valid,
            received_reply("m-1"),
            true,
        ),
        ack(
            "ack-without-received-is-not-an-ack",
            Kind::Invalid,
            without(received_reply("m-1"), "received"),
            false,
        ),
        ack(
            "ack-with-received-false-is-not-an-ack",
            Kind::Invalid,
            set(received_reply("m-1"), "received", Value::Boolean(false)),
            false,
        ),
        ack(
            "ack-with-received-as-integer-is-not-an-ack",
            Kind::Invalid,
            set(received_reply("m-1"), "received", Value::from(1)),
            false,
        ),
        ack(
            "ack-with-received-as-text-is-not-an-ack",
            Kind::Invalid,
            set(received_reply("m-1"), "received", Value::from("true")),
            false,
        ),
        ack(
            "ack-with-received-nil-is-not-an-ack",
            Kind::Invalid,
            set(received_reply("m-1"), "received", Value::Nil),
            false,
        ),
        ack(
            "ack-as-integer-is-not-an-ack",
            Kind::Invalid,
            Value::from(7),
            false,
        ),
        ack(
            "ack-with-nil-is-not-an-ack",
            Kind::Invalid,
            Value::Nil,
            false,
        ),
        ack(
            "ack-as-array-is-not-an-ack",
            Kind::Invalid,
            Value::Array(vec![Value::Boolean(true), Value::from("m-1")]),
            false,
        ),
        ack(
            "ack-without-id-is-not-an-ack",
            Kind::Invalid,
            without(received_reply("m-1"), "id"),
            false,
        ),
        ack(
            "ack-with-id-as-binary-is-not-an-ack",
            Kind::Invalid,
            set(received_reply("m-1"), "id", Value::Binary(b"m-1".to_vec())),
            false,
        ),
        ack(
            "ack-for-a-different-id-is-not-an-ack",
            Kind::Invalid,
            set(received_reply("m-1"), "id", Value::from("m-2")),
            false,
        ),
        ack(
            "ack-with-id-in-other-case-is-not-an-ack",
            Kind::Invalid,
            set(received_reply("m-1"), "id", Value::from("M-1")),
            false,
        ),
        ack(
            "ack-with-id-as-integer-is-not-an-ack",
            Kind::Invalid,
            set(received_reply("m-1"), "id", Value::from(1)),
            false,
        ),
        ack(
            "ack-with-id-nil-is-not-an-ack",
            Kind::Invalid,
            set(received_reply("m-1"), "id", Value::Nil),
            false,
        ),
        ack(
            "ack-with-matching-id-is-an-ack",
            Kind::Valid,
            received_reply("m-1"),
            true,
        ),
        ack(
            "ack-with-an-unknown-key-is-an-ack",
            Kind::Valid,
            with(received_reply("m-1"), "extra", Value::from(1)),
            true,
        ),
        ack(
            "ack-with-received-at-and-nil-note-is-an-ack",
            Kind::Valid,
            with(
                with(received_reply("m-1"), "received_at", Value::F64(1.5)),
                "note",
                Value::Nil,
            ),
            true,
        ),
        row(
            "reply-refusal-fields-are-kept-as-json",
            Kind::Valid,
            Case::MessageBody {
                value: set(
                    set(
                        set(body_value(), "kind", Value::from("reply")),
                        "in_reply_to",
                        Value::from("m-0"),
                    ),
                    "fields",
                    map(vec![
                        ("refusal", Value::from("out_of_coffee")),
                        ("retry_after_secs", Value::from(60u64)),
                    ]),
                ),
                expect: accepted_body(PeerBody {
                    kind: PeerKind::Reply,
                    in_reply_to: Some("m-0".to_string()),
                    disposition: Some(Disposition::Answered),
                    fields: Some(
                        serde_json::json!({ "refusal": "out_of_coffee", "retry_after_secs": 60 }),
                    ),
                    ..body()
                }),
            },
        ),
        row(
            "reply-retry-after-without-refusal-is-kept",
            Kind::Valid,
            Case::MessageBody {
                value: set(
                    set(
                        set(body_value(), "kind", Value::from("reply")),
                        "in_reply_to",
                        Value::from("m-0"),
                    ),
                    "fields",
                    map(vec![("retry_after_secs", Value::from(60u64))]),
                ),
                expect: accepted_body(PeerBody {
                    kind: PeerKind::Reply,
                    in_reply_to: Some("m-0".to_string()),
                    disposition: Some(Disposition::Answered),
                    fields: Some(serde_json::json!({ "retry_after_secs": 60 })),
                    ..body()
                }),
            },
        ),
        row(
            "reply-refusal-with-text-retry-after-is-kept-verbatim",
            Kind::Valid,
            Case::MessageBody {
                value: set(
                    set(
                        set(body_value(), "kind", Value::from("reply")),
                        "in_reply_to",
                        Value::from("m-0"),
                    ),
                    "fields",
                    map(vec![
                        ("refusal", Value::from("rate_limited")),
                        ("retry_after_secs", Value::from("soon")),
                    ]),
                ),
                expect: accepted_body(PeerBody {
                    kind: PeerKind::Reply,
                    in_reply_to: Some("m-0".to_string()),
                    disposition: Some(Disposition::Answered),
                    fields: Some(
                        serde_json::json!({ "refusal": "rate_limited", "retry_after_secs": "soon" }),
                    ),
                    ..body()
                }),
            },
        ),
        row(
            "refusal-fields-ceil-retry-after-to-whole-seconds",
            Kind::Valid,
            Case::Custom(|| {
                let fields = |reason: RefusalReason, retry_after: Duration| {
                    PeerRefusal {
                        reason,
                        retry_after,
                        window: RefusalWindow::Hour,
                    }
                    .fields()
                };
                same(
                    "whole seconds",
                    fields(RefusalReason::RateLimited, Duration::from_secs(90)),
                    serde_json::json!({ "refusal": "rate_limited", "retry_after_secs": 90 }),
                )?;
                same(
                    "ceiled",
                    fields(RefusalReason::TokenCeiling, Duration::from_millis(1_500)),
                    serde_json::json!({ "refusal": "token_ceiling", "retry_after_secs": 2 }),
                )?;
                same(
                    "at least one",
                    fields(RefusalReason::CostCeiling, Duration::ZERO),
                    serde_json::json!({ "refusal": "cost_ceiling", "retry_after_secs": 1 }),
                )?;
                same(
                    "PEER_RETRY_AFTER_CAPACITY",
                    PEER_RETRY_AFTER_CAPACITY,
                    Duration::from_secs(120),
                )?;
                same(
                    "capacity",
                    PeerRefusal::capacity(RefusalReason::EnvoyBusy).fields(),
                    serde_json::json!({ "refusal": "envoy_busy", "retry_after_secs": 120 }),
                )?;
                same(
                    "peer_concurrency",
                    PeerRefusal::capacity(RefusalReason::PeerConcurrency).fields(),
                    serde_json::json!({ "refusal": "peer_concurrency", "retry_after_secs": 120 }),
                )
            }),
        ),
        row(
            "reply-refusal-with-operator-note-is-kept",
            Kind::Valid,
            Case::MessageBody {
                value: set(
                    set(
                        set(body_value(), "kind", Value::from("reply")),
                        "in_reply_to",
                        Value::from("m-0"),
                    ),
                    "fields",
                    map(vec![
                        ("refusal", Value::from("envoy_busy")),
                        ("retry_after_secs", Value::from(120u64)),
                        ("operator_note", Value::from("back soon")),
                    ]),
                ),
                expect: accepted_body(PeerBody {
                    kind: PeerKind::Reply,
                    in_reply_to: Some("m-0".to_string()),
                    disposition: Some(Disposition::Answered),
                    fields: Some(
                        serde_json::json!({ "refusal": "envoy_busy", "retry_after_secs": 120, "operator_note": "back soon" }),
                    ),
                    ..body()
                }),
            },
        ),
        lxmf_peer(
            "lxmf-without-custom-type-is-not-a-peer",
            Kind::Invalid,
            peer_inbound(lxmf_fields(None, Some(peer_data()))),
            PeerLxmf::NotAPeer,
        ),
        lxmf_peer(
            "lxmf-with-knock-type-is-not-a-peer",
            Kind::Invalid,
            peer_inbound(lxmf_fields(
                Some(Value::from(KNOCK_TYPE)),
                Some(peer_data()),
            )),
            PeerLxmf::NotAPeer,
        ),
        lxmf_peer(
            "lxmf-with-peer-type-v-2-is-not-a-peer",
            Kind::Invalid,
            peer_inbound(lxmf_fields(
                Some(Value::from("scope.peer/2")),
                Some(peer_data()),
            )),
            PeerLxmf::NotAPeer,
        ),
        lxmf_peer(
            "lxmf-with-integer-custom-type-is-not-a-peer",
            Kind::Invalid,
            peer_inbound(lxmf_fields(Some(Value::from(1)), Some(peer_data()))),
            PeerLxmf::NotAPeer,
        ),
        lxmf_peer(
            "lxmf-with-nil-custom-type-is-not-a-peer",
            Kind::Invalid,
            peer_inbound(lxmf_fields(Some(Value::Nil), Some(peer_data()))),
            PeerLxmf::NotAPeer,
        ),
        lxmf_peer(
            "lxmf-without-fields-is-not-a-peer",
            Kind::Invalid,
            inbound(None, Some(b"ping"), Some(b"hi")),
            PeerLxmf::NotAPeer,
        ),
        lxmf_peer(
            "lxmf-with-array-fields-is-not-a-peer",
            Kind::Invalid,
            inbound(Some(Value::Array(vec![])), Some(b"ping"), Some(b"hi")),
            PeerLxmf::NotAPeer,
        ),
        lxmf_peer(
            "lxmf-with-peer-type-and-data-is-a-peer-message",
            Kind::Valid,
            peer_inbound(peer_fields(peer_data())),
            peer(PeerKind::Message, "m-1", None),
        ),
        lxmf_peer(
            "lxmf-peer-without-custom-data-is-malformed",
            Kind::Invalid,
            peer_inbound(lxmf_fields(Some(Value::from(PEER_MESSAGE_TYPE)), None)),
            peer_malformed("custom data is missing or not a map"),
        ),
        lxmf_peer(
            "lxmf-peer-custom-data-as-integer-is-malformed",
            Kind::Invalid,
            peer_inbound(peer_fields(Value::from(7))),
            peer_malformed("custom data is missing or not a map"),
        ),
        lxmf_peer(
            "lxmf-peer-custom-data-as-array-is-malformed",
            Kind::Invalid,
            peer_inbound(peer_fields(Value::Array(vec![]))),
            peer_malformed("custom data is missing or not a map"),
        ),
        lxmf_peer(
            "lxmf-peer-custom-data-nil-is-malformed",
            Kind::Invalid,
            peer_inbound(peer_fields(Value::Nil)),
            peer_malformed("custom data is missing or not a map"),
        ),
        lxmf_peer(
            "lxmf-peer-with-unrelated-lxmf-fields-is-a-peer-message",
            Kind::Valid,
            peer_inbound(Value::Map(vec![
                (Value::from(1), Value::from("title field")),
                (
                    Value::from(FIELD_CUSTOM_TYPE),
                    Value::from(PEER_MESSAGE_TYPE),
                ),
                (Value::from(FIELD_CUSTOM_DATA), peer_data()),
                (Value::from(0xfd), Value::Map(vec![])),
            ])),
            peer(PeerKind::Message, "m-1", None),
        ),
        lxmf_peer(
            "lxmf-peer-without-kind-is-malformed",
            Kind::Invalid,
            peer_inbound(peer_fields(without(peer_data(), "kind"))),
            peer_malformed("kind is missing or unknown"),
        ),
        lxmf_peer(
            "lxmf-peer-kind-nil-is-malformed",
            Kind::Invalid,
            peer_inbound(peer_fields(set(peer_data(), "kind", Value::Nil))),
            peer_malformed("kind is missing or unknown"),
        ),
        lxmf_peer(
            "lxmf-peer-kind-shout-is-malformed",
            Kind::Invalid,
            peer_inbound(peer_fields(set(peer_data(), "kind", Value::from("shout")))),
            peer_malformed("kind is missing or unknown"),
        ),
        lxmf_peer(
            "lxmf-peer-kind-capitalised-message-is-malformed",
            Kind::Invalid,
            peer_inbound(peer_fields(set(
                peer_data(),
                "kind",
                Value::from("Message"),
            ))),
            peer_malformed("kind is missing or unknown"),
        ),
        lxmf_peer(
            "lxmf-peer-kind-as-integer-is-malformed",
            Kind::Invalid,
            peer_inbound(peer_fields(set(peer_data(), "kind", Value::from(1)))),
            peer_malformed("kind is missing or unknown"),
        ),
        lxmf_peer(
            "lxmf-peer-kind-as-binary-is-malformed",
            Kind::Invalid,
            peer_inbound(peer_fields(set(
                peer_data(),
                "kind",
                Value::Binary(b"message".to_vec()),
            ))),
            peer_malformed("kind is missing or unknown"),
        ),
        lxmf_peer(
            "lxmf-peer-kind-ask-is-an-ask",
            Kind::Valid,
            peer_inbound(peer_fields(set(peer_data(), "kind", Value::from("ask")))),
            peer(PeerKind::Ask, "m-1", None),
        ),
        lxmf_peer(
            "lxmf-peer-reply-carries-in-reply-to",
            Kind::Valid,
            peer_inbound(peer_fields(peer_reply_data())),
            peer(PeerKind::Reply, "m-1", Some("q-1")),
        ),
        lxmf_peer(
            "lxmf-peer-kind-bulletin-is-a-bulletin",
            Kind::Valid,
            peer_inbound(peer_fields(set(
                peer_data(),
                "kind",
                Value::from("bulletin"),
            ))),
            peer(PeerKind::Bulletin, "m-1", None),
        ),
        lxmf_peer(
            "lxmf-peer-without-id-is-malformed",
            Kind::Invalid,
            peer_inbound(peer_fields(without(peer_data(), "id"))),
            peer_malformed("id is missing or blank"),
        ),
        lxmf_peer(
            "lxmf-peer-id-nil-is-malformed",
            Kind::Invalid,
            peer_inbound(peer_fields(set(peer_data(), "id", Value::Nil))),
            peer_malformed("id is missing or blank"),
        ),
        lxmf_peer(
            "lxmf-peer-id-empty-is-malformed",
            Kind::Invalid,
            peer_inbound(peer_fields(set(peer_data(), "id", Value::from("")))),
            peer_malformed("id is missing or blank"),
        ),
        lxmf_peer(
            "lxmf-peer-id-as-integer-is-malformed",
            Kind::Invalid,
            peer_inbound(peer_fields(set(peer_data(), "id", Value::from(7)))),
            peer_malformed("id is missing or blank"),
        ),
        lxmf_peer(
            "lxmf-peer-id-as-binary-is-malformed",
            Kind::Invalid,
            peer_inbound(peer_fields(set(
                peer_data(),
                "id",
                Value::Binary(b"m-1".to_vec()),
            ))),
            peer_malformed("id is missing or blank"),
        ),
        lxmf_peer(
            "lxmf-peer-id-of-65-chars-is-malformed",
            Kind::Invalid,
            peer_inbound(peer_fields(set(
                peer_data(),
                "id",
                Value::from(text(PEER_ID_MAX_CHARS + 1)),
            ))),
            peer_malformed("id is too long or has characters outside the id alphabet"),
        ),
        lxmf_peer(
            "lxmf-peer-id-with-a-space-is-malformed",
            Kind::Invalid,
            peer_inbound(peer_fields(set(peer_data(), "id", Value::from("a b")))),
            peer_malformed("id is too long or has characters outside the id alphabet"),
        ),
        lxmf_peer(
            "lxmf-peer-id-of-64-chars-is-kept",
            Kind::Boundary,
            peer_inbound(peer_fields(set(
                peer_data(),
                "id",
                Value::from(sixty_four.as_str()),
            ))),
            peer(PeerKind::Message, &sixty_four, None),
        ),
        lxmf_peer(
            "lxmf-peer-id-using-the-whole-alphabet-is-kept",
            Kind::Valid,
            peer_inbound(peer_fields(set(
                peer_data(),
                "id",
                Value::from(all_alphabet),
            ))),
            peer(PeerKind::Message, all_alphabet, None),
        ),
        lxmf_peer(
            "lxmf-peer-in-reply-to-empty-is-malformed",
            Kind::Invalid,
            peer_inbound(peer_fields(set(
                peer_data(),
                "in_reply_to",
                Value::from(""),
            ))),
            peer_malformed("in_reply_to is not a message id"),
        ),
        lxmf_peer(
            "lxmf-peer-in-reply-to-as-integer-is-malformed",
            Kind::Invalid,
            peer_inbound(peer_fields(set(peer_data(), "in_reply_to", Value::from(7)))),
            peer_malformed("in_reply_to is not a message id"),
        ),
        lxmf_peer(
            "lxmf-peer-in-reply-to-as-binary-is-malformed",
            Kind::Invalid,
            peer_inbound(peer_fields(set(
                peer_data(),
                "in_reply_to",
                Value::Binary(b"m-0".to_vec()),
            ))),
            peer_malformed("in_reply_to is not a message id"),
        ),
        lxmf_peer(
            "lxmf-peer-in-reply-to-with-a-space-is-malformed",
            Kind::Invalid,
            peer_inbound(peer_fields(set(
                peer_data(),
                "in_reply_to",
                Value::from("a b"),
            ))),
            peer_malformed("in_reply_to is not a message id"),
        ),
        lxmf_peer(
            "lxmf-peer-in-reply-to-of-65-chars-is-malformed",
            Kind::Invalid,
            peer_inbound(peer_fields(set(
                peer_data(),
                "in_reply_to",
                Value::from(text(PEER_ID_MAX_CHARS + 1)),
            ))),
            peer_malformed("in_reply_to is not a message id"),
        ),
        lxmf_peer(
            "lxmf-peer-reply-without-in-reply-to-is-malformed",
            Kind::Invalid,
            peer_inbound(peer_fields(set(peer_data(), "kind", Value::from("reply")))),
            peer_malformed(REPLY_WITHOUT_IN_REPLY_TO),
        ),
        lxmf_peer(
            "lxmf-peer-without-in-reply-to-is-a-peer-message",
            Kind::Valid,
            peer_inbound(peer_fields(peer_data())),
            peer(PeerKind::Message, "m-1", None),
        ),
        lxmf_peer(
            "lxmf-peer-in-reply-to-nil-is-a-peer-message",
            Kind::Valid,
            peer_inbound(peer_fields(set(peer_data(), "in_reply_to", Value::Nil))),
            peer(PeerKind::Message, "m-1", None),
        ),
        lxmf_peer(
            "lxmf-peer-in-reply-to-m-0-is-kept",
            Kind::Valid,
            peer_inbound(peer_fields(set(
                peer_data(),
                "in_reply_to",
                Value::from("m-0"),
            ))),
            peer(PeerKind::Message, "m-1", Some("m-0")),
        ),
        lxmf_peer(
            "lxmf-peer-bulletin-in-reply-to-is-dropped",
            Kind::Valid,
            peer_inbound(peer_fields(set(
                set(peer_data(), "kind", Value::from("bulletin")),
                "in_reply_to",
                Value::from("m-0"),
            ))),
            peer(PeerKind::Bulletin, "m-1", None),
        ),
        lxmf_peer(
            "lxmf-peer-in-reply-to-of-64-chars-is-kept",
            Kind::Boundary,
            peer_inbound(peer_fields(set(
                peer_data(),
                "in_reply_to",
                Value::from(sixty_four.as_str()),
            ))),
            peer(PeerKind::Message, "m-1", Some(&sixty_four)),
        ),
        lxmf_peer(
            "lxmf-peer-without-name-hash-is-malformed",
            Kind::Invalid,
            peer_inbound(peer_fields(without(peer_data(), "name_hash"))),
            peer_malformed("name_hash is missing or not binary"),
        ),
        lxmf_peer(
            "lxmf-peer-name-hash-nil-is-malformed",
            Kind::Invalid,
            peer_inbound(peer_fields(set(peer_data(), "name_hash", Value::Nil))),
            peer_malformed("name_hash is missing or not binary"),
        ),
        lxmf_peer(
            "lxmf-peer-name-hash-as-hex-text-is-malformed",
            Kind::Invalid,
            peer_inbound(peer_fields(set(
                peer_data(),
                "name_hash",
                Value::from(hex_lower(&ORIGIN)),
            ))),
            peer_malformed("name_hash is missing or not binary"),
        ),
        lxmf_peer(
            "lxmf-peer-name-hash-of-9-bytes-is-malformed",
            Kind::Invalid,
            peer_inbound(peer_fields(set(
                peer_data(),
                "name_hash",
                Value::Binary(vec![7; 9]),
            ))),
            peer_malformed("name_hash is not 10 bytes"),
        ),
        lxmf_peer(
            "lxmf-peer-name-hash-of-11-bytes-is-malformed",
            Kind::Invalid,
            peer_inbound(peer_fields(set(
                peer_data(),
                "name_hash",
                Value::Binary(vec![7; 11]),
            ))),
            peer_malformed("name_hash is not 10 bytes"),
        ),
        lxmf_peer(
            "lxmf-peer-name-hash-of-16-bytes-is-malformed",
            Kind::Invalid,
            peer_inbound(peer_fields(set(
                peer_data(),
                "name_hash",
                Value::Binary(vec![7; 16]),
            ))),
            peer_malformed("name_hash is not 10 bytes"),
        ),
        lxmf_peer(
            "lxmf-peer-name-hash-of-10-bytes-is-accepted",
            Kind::Boundary,
            peer_inbound(peer_fields(peer_data())),
            peer(PeerKind::Message, "m-1", None),
        ),
        lxmf_peer(
            "lxmf-peer-without-fields-has-no-fields",
            Kind::Valid,
            peer_inbound(peer_fields(peer_data())),
            peer(PeerKind::Message, "m-1", None),
        ),
        lxmf_peer(
            "lxmf-peer-fields-nil-has-no-fields",
            Kind::Valid,
            peer_inbound(peer_fields(set(peer_data(), "fields", Value::Nil))),
            peer(PeerKind::Message, "m-1", None),
        ),
        lxmf_peer(
            "lxmf-peer-fields-mixed-map-is-converted-to-json",
            Kind::Valid,
            peer_inbound(peer_fields(set(
                peer_data(),
                "fields",
                Value::Map(vec![
                    (
                        Value::from("k"),
                        Value::Array(vec![
                            Value::Nil,
                            Value::Ext(1, vec![0xaa]),
                            Value::Boolean(true),
                            Value::from(1),
                            Value::from(-1),
                            Value::F64(1.5),
                            Value::F32(0.5),
                            Value::from("s"),
                            Value::Binary(vec![0xab, 0xcd]),
                        ]),
                    ),
                    (Value::from(7), Value::from("int key")),
                    (Value::from("nested"), map(vec![("m", Value::from(2))])),
                ]),
            ))),
            peer_with_fields(serde_json::json!({
                "k": [null, null, true, 1, -1, 1.5, 0.5, "s", "abcd"],
                "7": "int key",
                "nested": { "m": 2 },
            })),
        ),
        lxmf_peer(
            "lxmf-peer-fields-with-invalid-utf-8-are-replaced",
            Kind::Valid,
            peer_inbound(peer_fields(set(
                peer_data(),
                "fields",
                unpacked(&[0x81, 0xa1, b'k', 0xa2, 0xff, b'h']),
            ))),
            peer_with_fields(serde_json::json!({ "k": "\u{FFFD}h" })),
        ),
        lxmf_peer(
            "lxmf-peer-fields-as-integer-are-kept-as-json",
            Kind::Valid,
            peer_inbound(peer_fields(set(peer_data(), "fields", Value::from(7)))),
            peer_with_fields(serde_json::json!(7)),
        ),
        lxmf_peer(
            "lxmf-peer-fields-nan-becomes-json-null",
            Kind::Valid,
            peer_inbound(peer_fields(set(
                peer_data(),
                "fields",
                Value::F64(f64::NAN),
            ))),
            peer_with_fields(serde_json::Value::Null),
        ),
        lxmf_peer(
            "lxmf-peer-fields-nested-9-deep-are-dropped",
            Kind::Invalid,
            peer_inbound(peer_fields(set(
                peer_data(),
                "fields",
                nested_maps(PEER_FIELDS_MAX_DEPTH + 1),
            ))),
            peer(PeerKind::Message, "m-1", None),
        ),
        lxmf_peer(
            "lxmf-peer-fields-nested-8-deep-are-kept",
            Kind::Boundary,
            peer_inbound(peer_fields(set(
                peer_data(),
                "fields",
                nested_maps(PEER_FIELDS_MAX_DEPTH),
            ))),
            peer_with_fields((1..PEER_FIELDS_MAX_DEPTH).fold(
                serde_json::json!({}),
                |inner, _| serde_json::json!({ "n": inner }),
            )),
        ),
        row(
            "lxmf-peer-fields-over-4096-bytes-are-dropped-on-admission",
            Kind::Invalid,
            Case::Custom(|| {
                let big = serde_json::json!({ "blob": text(PEER_FIELDS_MAX_BYTES) });
                let kept = PeerMessage::new(raw(Some(big), Some("ping"), "hi"));
                same(
                    "oversize fields dropped at the sanitising seam",
                    kept.fields,
                    None,
                )?;
                same("the message kept", kept.content, "hi".to_string())?;
                same("via", kept.via, PeerVia::StoreAndForward)
            }),
        ),
        lxmf_peer(
            "lxmf-peer-fields-farewell-bulletin-keeps-its-presence",
            Kind::Valid,
            peer_inbound(peer_fields(set(
                set(peer_data(), "kind", Value::from("bulletin")),
                "fields",
                map(vec![("presence", Value::from("leaving"))]),
            ))),
            peer_text(
                PeerKind::Bulletin,
                "m-1",
                None,
                Some("ping"),
                "hi",
                Some(serde_json::json!({ "presence": "leaving" })),
            ),
        ),
        lxmf_peer(
            "lxmf-peer-unknown-key-is-ignored",
            Kind::Valid,
            peer_inbound(peer_fields(with(peer_data(), "extra", Value::from(1)))),
            peer(PeerKind::Message, "m-1", None),
        ),
        lxmf_peer(
            "lxmf-peer-destination-key-is-ignored",
            Kind::Valid,
            peer_inbound(peer_fields(with(
                peer_data(),
                "destination",
                Value::Binary(vec![0; 16]),
            ))),
            peer(PeerKind::Message, "m-1", None),
        ),
        lxmf_peer(
            "lxmf-peer-v-key-is-ignored",
            Kind::Valid,
            peer_inbound(peer_fields(with(peer_data(), "v", Value::from(2u64)))),
            peer(PeerKind::Message, "m-1", None),
        ),
        row(
            "outbound-lxmf-carries-title-content-and-typed-fields",
            Kind::Valid,
            Case::Custom(|| {
                let origin = OriginName(ORIGIN);
                let titled = peer_lxmf_message(
                    &OutboundPeer::new(PeerKind::Ask, "are you there", Some("ping"), None, None)
                        .unwrap(),
                    &origin,
                );
                same("title bytes", titled.title, Some(b"ping".to_vec()))?;
                same("content bytes", titled.content, b"are you there".to_vec())?;
                let untitled = peer_lxmf_message(&outbound(PeerKind::Message, "héllo"), &origin);
                same("absent title", untitled.title, None)?;
                same(
                    "utf-8 content",
                    untitled.content,
                    "héllo".as_bytes().to_vec(),
                )?;
                let Some(Value::Map(fields)) = untitled.fields else {
                    return Err("LXMF fields are not a map".to_string());
                };
                same(
                    "type tag",
                    &fields[0],
                    &(
                        Value::from(FIELD_CUSTOM_TYPE),
                        Value::from(PEER_MESSAGE_TYPE),
                    ),
                )?;
                same(
                    "custom data key",
                    fields[1].0.as_u64(),
                    Some(u64::from(FIELD_CUSTOM_DATA)),
                )
            }),
        ),
        lxmf_peer(
            "lxmf-peer-invalid-utf-8-title-and-content-are-replaced",
            Kind::Valid,
            inbound(
                Some(peer_fields(peer_data())),
                Some(&[0xff, b't']),
                Some(&[0xfe, b'h', b'i']),
            ),
            content_lossy(peer_text(
                PeerKind::Message,
                "m-1",
                None,
                Some("\u{FFFD}t"),
                "\u{FFFD}hi",
                None,
            )),
        ),
        lxmf_peer(
            "lxmf-peer-without-title-or-content-is-empty-text",
            Kind::Valid,
            inbound(Some(peer_fields(peer_data())), None, None),
            peer_text(PeerKind::Message, "m-1", None, None, "", None),
        ),
        lxmf_peer(
            "lxmf-peer-title-and-content-slots-are-lxmf-bytes-read-as-text",
            Kind::Valid,
            inbound(
                Some(peer_fields(peer_data())),
                Some(b"ping"),
                Some(&[b'h', b'i', 0xff]),
            ),
            content_lossy(peer_text(
                PeerKind::Message,
                "m-1",
                None,
                Some("ping"),
                "hi\u{FFFD}",
                None,
            )),
        ),
        row(
            "admitted-peer-title-and-content-are-truncated-and-cleaned",
            Kind::Boundary,
            Case::Custom(|| {
                let kept = PeerMessage::new(raw(
                    None,
                    Some(&text(PEER_TITLE_MAX_CHARS + 1)),
                    &text(PEER_CONTENT_MAX_CHARS + 1),
                ));
                same(
                    "title truncated",
                    kept.title,
                    Some(text(PEER_TITLE_MAX_CHARS)),
                )?;
                same(
                    "content truncated",
                    kept.content,
                    text(PEER_CONTENT_MAX_CHARS),
                )?;
                let cleaned =
                    PeerMessage::new(raw(None, Some("\u{1b}[2J ping\t"), " Al\u{202E}ex "));
                same("title cleaned", cleaned.title, Some("ping".to_string()))?;
                same("content cleaned", cleaned.content, "Alex".to_string())
            }),
        ),
        lxmf_peer(
            "knock-lxmf-is-not-a-peer",
            Kind::Valid,
            knock_inbound(knock_fields(knock_data()), b"hi"),
            PeerLxmf::NotAPeer,
        ),
        lxmf_knock(
            "peer-lxmf-is-not-a-knock",
            Kind::Valid,
            peer_inbound(peer_fields(peer_data())),
            KnockMessage::NotAKnock,
        ),
        lxmf_knock(
            "plain-lxmf-is-not-a-knock",
            Kind::Valid,
            inbound(
                Some(Value::Map(vec![(Value::from(1), Value::from("plain"))])),
                None,
                Some(b"hi"),
            ),
            KnockMessage::NotAKnock,
        ),
        lxmf_peer(
            "plain-lxmf-is-not-a-peer",
            Kind::Valid,
            inbound(
                Some(Value::Map(vec![(Value::from(1), Value::from("plain"))])),
                None,
                Some(b"hi"),
            ),
            PeerLxmf::NotAPeer,
        ),
        lxmf_peer(
            "access-lxmf-is-not-a-peer",
            Kind::Valid,
            access_inbound(),
            PeerLxmf::NotAPeer,
        ),
        lxmf_knock(
            "access-lxmf-is-not-a-knock",
            Kind::Valid,
            access_inbound(),
            KnockMessage::NotAKnock,
        ),
        row(
            "only-an-access-lxmf-decodes-as-an-access-request",
            Kind::Valid,
            Case::Custom(|| {
                same(
                    "an access request",
                    decode_access_message(&access_inbound()),
                    AccessMessage::Access {
                        name_hash: ORIGIN,
                        request: access_request(),
                    },
                )?;
                same(
                    "a knock is not an access request",
                    decode_access_message(&knock_inbound(knock_fields(knock_data()), b"hi")),
                    AccessMessage::NotAnAccess,
                )?;
                same(
                    "a peer message is not an access request",
                    decode_access_message(&peer_inbound(peer_fields(peer_data()))),
                    AccessMessage::NotAnAccess,
                )?;
                same(
                    "a plain message is not an access request",
                    decode_access_message(&inbound(
                        Some(Value::Map(vec![(Value::from(1), Value::from("plain"))])),
                        None,
                        Some(b"hi"),
                    )),
                    AccessMessage::NotAnAccess,
                )
            }),
        ),
        row(
            "access-routing-passes-peers-and-swallows-malformed-access",
            Kind::Valid,
            Case::Custom(|| {
                let (trust, _dir) = TrustList::default().open("conformance-access-routing");
                let inner = RecordingSink::default();
                let routing = AccessRouting {
                    trust: &trust,
                    surface: None,
                    inner: &inner,
                };
                routing.deliver(peer_inbound(peer_fields(peer_data())));
                same(
                    "a peer message reaches the inner sink",
                    inner.delivered(),
                    1,
                )?;
                let malformed = inbound(
                    Some(lxmf_fields(
                        Some(Value::from(ACCESS_TYPE)),
                        Some(Value::from("src/x.rs")),
                    )),
                    None,
                    Some(b"hi"),
                );
                same(
                    "typed as an access request but not laid out as one",
                    decode_access_message(&malformed),
                    AccessMessage::Malformed("custom data is missing or not a map"),
                )?;
                routing.deliver(malformed);
                same(
                    "a malformed access request is swallowed",
                    inner.delivered(),
                    1,
                )
            }),
        ),
    ]
}

// ---------------------------------------------------------------------------------------
// Parts
// ---------------------------------------------------------------------------------------

fn text_part(text: &str) -> RawPart {
    RawPart::Text {
        text: text.to_string(),
    }
}

fn data_part(data: serde_json::Value) -> RawPart {
    RawPart::Data { data }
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

fn reference_file(name: &str, path: &str) -> RawPart {
    RawPart::File {
        name: name.to_string(),
        size: 10,
        sha256: [9; 32],
        bytes: None,
        reference: Some(path.to_string()),
    }
}

fn text_part_value(text: &str) -> Value {
    map(vec![
        ("type", Value::from("text")),
        ("text", Value::from(text)),
    ])
}

fn data_part_value(data: Value) -> Value {
    map(vec![("type", Value::from("data")), ("data", data)])
}

/// The inline form of `inline_file(name, bytes)` as the wire carries it.
fn file_part_value(name: &str, bytes: &[u8]) -> Value {
    map(vec![
        ("type", Value::from("file")),
        ("name", Value::from(name)),
        ("size", Value::from(bytes.len() as u64)),
        ("sha256", Value::Binary(Sha256::digest(bytes).to_vec())),
        ("bytes", Value::Binary(bytes.to_vec())),
    ])
}

/// The reference form of `reference_file(name, path)` as the wire carries it.
fn reference_part_value(name: &str, path: &str) -> Value {
    map(vec![
        ("type", Value::from("file")),
        ("name", Value::from(name)),
        ("size", Value::from(10u64)),
        ("sha256", Value::Binary(vec![9; 32])),
        ("ref", map(vec![("path", Value::from(path))])),
    ])
}

fn parts_value(parts: Vec<Value>) -> Value {
    set(body_value(), "parts", Value::Array(parts))
}

/// A parts list whose only known part is its ninth element, past the cap as received.
fn eight_unknown_types_then_a_text() -> Vec<Value> {
    let mut parts = vec![map(vec![("type", Value::from("zz"))]); MAX_PARTS];
    parts.push(text_part_value("ninth"));
    parts
}

fn body_with_parts(parts: Vec<RawPart>, dropped_parts: u32) -> PeerBody {
    PeerBody {
        parts,
        dropped_parts,
        ..body()
    }
}

fn peer_parts_value(parts: Vec<Value>) -> Value {
    set(peer_data(), "parts", Value::Array(parts))
}

fn peer_with_parts(parts: Vec<RawPart>, dropped_parts: u32) -> PeerLxmf {
    lxmf(LxmfPeer {
        parts,
        dropped_parts,
        ..lxmf_body()
    })
}

fn raw_with_parts(parts: Vec<RawPart>) -> RawPeerMessage {
    RawPeerMessage {
        parts,
        ..raw(None, None, "hi")
    }
}

/// `parts` admitted under the default limits with no inbox to stage an inline file in.
fn admitted(parts: Vec<RawPart>) -> PeerMessage {
    PeerMessage::new(raw_with_parts(parts))
}

fn staging(tmp: &TempDir) -> InboxStaging {
    InboxStaging::new(tmp.path.join("inbox"))
}

/// `parts` admitted under `limits` with an inbox under `tmp` to stage inline files in.
fn staged(parts: Vec<RawPart>, limits: &PartLimits, tmp: &TempDir) -> PeerMessage {
    PeerMessage::new_with(raw_with_parts(parts), limits, Some(&staging(tmp)))
}

/// The staged path of a message's one file part.
fn staged_path(message: &PeerMessage) -> Result<PathBuf, String> {
    match message.parts.as_slice() {
        [
            Part::File {
                staged: Some(path), ..
            },
        ] => Ok(path.clone()),
        other => Err(format!("expected one staged file part, found {other:?}")),
    }
}

fn read_staged(path: &Path) -> Result<Vec<u8>, String> {
    std::fs::read(path).map_err(|err| format!("{}: {err}", path.display()))
}

fn kept_text(text: &str) -> Vec<Part> {
    vec![Part::Text {
        text: text.to_string(),
    }]
}

fn send_parts(parts: Vec<RawPart>, limits: &PartLimits) -> Result<OutboundPeer, SendError> {
    OutboundPeer::with_parts(PeerKind::Message, "hi", None, None, None, parts, limits)
}

fn refused_parts(rule: &'static str) -> Result<OutboundPeer, SendError> {
    Err(SendError::InvalidParts(rule))
}

/// `fields` at exactly `PEER_FIELDS_MAX_BYTES` once encoded: a fixmap, the `blob` key and
/// a str16 header take 9 bytes.
fn fields_at_cap() -> serde_json::Value {
    serde_json::json!({ "blob": text(PEER_FIELDS_MAX_BYTES - 9) })
}

/// The bytes of a second inline file that bring a full default-cap file's to exactly
/// `MAX_INLINE_FILE_TOTAL`. Only payloads count toward the total; the bin headers count
/// toward `MAX_PARTS_BYTES`.
fn inline_rest() -> usize {
    usize::try_from(MAX_INLINE_FILE_TOTAL - DEFAULT_INLINE_MAX_BYTES).unwrap()
}

/// Eight parts whose encoding lands exactly on `MAX_PARTS_BYTES`: two inline files filling
/// the per-message inline total, a `data` part at the fields cap, a reference whose name
/// and path are at the wire-path cap, and four text parts padded to the byte. The inline
/// names stay short so the files can be staged under a temp dir on every platform.
fn parts_at_the_encoded_cap() -> Result<Vec<RawPart>, String> {
    let name = "n".repeat(WIRE_PATH_MAX_BYTES);
    let large = usize::try_from(DEFAULT_INLINE_MAX_BYTES).unwrap();
    let mut parts = vec![
        inline_file("large.bin", vec![0xAB; large]),
        inline_file("small.bin", vec![0xCD; inline_rest()]),
        data_part(fields_at_cap()),
        RawPart::File {
            name: name.clone(),
            size: u64::MAX,
            sha256: [0xEE; 32],
            bytes: None,
            reference: Some(name),
        },
    ];
    let fixed = parts.len();
    let texts = MAX_PARTS - fixed;
    parts.extend(std::iter::repeat_with(|| text_part("")).take(texts));
    let encoded = |parts: &[RawPart]| packed_len(&encode_parts(parts));
    let short = MAX_PARTS_BYTES
        .checked_sub(encoded(&parts))
        .ok_or("the fixed parts alone are over the encoded cap")?;
    // Pad in bulk, then trim a byte at a time: a str length prefix grows with its text.
    for (index, part) in parts[fixed..].iter_mut().enumerate() {
        let RawPart::Text { text } = part else {
            unreachable!()
        };
        text.push_str(&"t".repeat(short / texts + usize::from(index < short % texts)));
    }
    while encoded(&parts) > MAX_PARTS_BYTES {
        let Some(RawPart::Text { text }) = parts.last_mut() else {
            unreachable!()
        };
        ensure(
            text.pop().is_some(),
            "the padding ran out before the cap was reached",
        )?;
    }
    same("encoded parts", encoded(&parts), MAX_PARTS_BYTES)?;
    Ok(parts)
}

/// The reply every message and part cap allows, as the sender builds it.
fn message_at_every_cap() -> Result<OutboundPeer, String> {
    OutboundPeer::with_parts(
        PeerKind::Reply,
        &"\u{10000}".repeat(PEER_CONTENT_MAX_CHARS),
        Some(&"\u{10000}".repeat(PEER_TITLE_MAX_CHARS)),
        Some(&"a".repeat(PEER_ID_MAX_CHARS)),
        Some(fields_at_cap()),
        parts_at_the_encoded_cap()?,
        &PartLimits::default(),
    )
    .and_then(|out| out.with_thread(Some("b".repeat(PEER_ID_MAX_CHARS))))
    .map(|out| out.with_disposition(Disposition::Refused, Some(u32::MAX)))
    .map_err(|err| err.to_string())
}

fn part_vectors() -> Vec<Vector> {
    vec![
        message(
            "parts-as-an-integer-is-dropped-and-counted",
            Kind::Invalid,
            set(body_value(), "parts", Value::from(7)),
            accepted_body(body_with_parts(vec![], 1)),
        ),
        message(
            "parts-as-a-single-part-map-is-dropped-and-counted",
            Kind::Invalid,
            set(body_value(), "parts", text_part_value("aside")),
            accepted_body(body_with_parts(vec![], 1)),
        ),
        message(
            "parts-as-a-string-is-dropped-and-counted",
            Kind::Invalid,
            set(body_value(), "parts", Value::from("aside")),
            accepted_body(body_with_parts(vec![], 1)),
        ),
        message(
            "empty-parts-list-is-accepted",
            Kind::Boundary,
            parts_value(vec![]),
            accepted_body(body()),
        ),
        message(
            "one-text-part-is-kept",
            Kind::Valid,
            parts_value(vec![text_part_value("aside")]),
            accepted_body(body_with_parts(vec![text_part("aside")], 0)),
        ),
        row(
            "ninth-part-is-dropped-and-counted",
            Kind::Invalid,
            Case::Custom(|| {
                let kept = admitted((0..=MAX_PARTS).map(|n| text_part(&n.to_string())).collect());
                same("content", &kept.content, &"hi".to_string())?;
                same("kept", kept.parts.len(), MAX_PARTS)?;
                same("dropped", kept.dropped_parts, 1)?;
                same(
                    "the eighth is the last kept",
                    kept.parts.last(),
                    kept_text(&(MAX_PARTS - 1).to_string()).first(),
                )
            }),
        ),
        row(
            "eight-parts-are-all-kept",
            Kind::Boundary,
            Case::Custom(|| {
                let kept = admitted((0..MAX_PARTS).map(|n| text_part(&n.to_string())).collect());
                same("kept", kept.parts.len(), MAX_PARTS)?;
                same("dropped", kept.dropped_parts, 0)
            }),
        ),
        row(
            "twelve-parts-drop-and-count-the-last-four",
            Kind::Invalid,
            Case::Custom(|| {
                let kept = admitted(
                    (0..MAX_PARTS + 4)
                        .map(|n| text_part(&n.to_string()))
                        .collect(),
                );
                same("kept", kept.parts.len(), MAX_PARTS)?;
                same("each one past the eighth counted", kept.dropped_parts, 4)
            }),
        ),
        row(
            "parts-past-the-encoded-cap-are-shed-from-the-tail",
            Kind::Invalid,
            Case::Custom(|| {
                let parts: Vec<RawPart> = (0..MAX_PARTS)
                    .map(|n| {
                        text_part(&format!(
                            "{n}{}",
                            "\u{10000}".repeat(PEER_CONTENT_MAX_CHARS - 1)
                        ))
                    })
                    .collect();
                ensure(
                    packed_len(&encode_parts(&parts)) > MAX_PARTS_BYTES,
                    "eight text parts at the character cap must encode past MAX_PARTS_BYTES",
                )?;
                let kept = admitted(parts.clone());
                same("content", &kept.content, &"hi".to_string())?;
                ensure(!kept.parts.is_empty(), "nothing was kept")?;
                ensure(kept.parts.len() < MAX_PARTS, "nothing was shed")?;
                same(
                    "each shed part counted",
                    kept.dropped_parts as usize,
                    MAX_PARTS - kept.parts.len(),
                )?;
                let leading: Vec<Part> = parts[..kept.parts.len()]
                    .iter()
                    .map(|part| match part {
                        RawPart::Text { text } => Part::Text { text: text.clone() },
                        other => unreachable!("{other:?}"),
                    })
                    .collect();
                same("the leading parts stay, in order", &kept.parts, &leading)?;
                ensure(
                    packed_len(&encode_parts(&parts[..kept.parts.len()])) <= MAX_PARTS_BYTES,
                    "the kept parts are over the cap",
                )?;
                ensure(
                    packed_len(&encode_parts(&parts[..kept.parts.len() + 1])) > MAX_PARTS_BYTES,
                    "one more part would have fit",
                )
            }),
        ),
        row(
            "parts-exactly-at-the-encoded-byte-cap-are-all-kept",
            Kind::Boundary,
            Case::Custom(|| {
                let tmp = TempDir::new("conformance-parts-cap");
                let kept = staged(parts_at_the_encoded_cap()?, &PartLimits::default(), &tmp);
                same("every part at the cap kept", kept.parts.len(), MAX_PARTS)?;
                same("dropped", kept.dropped_parts, 0)
            }),
        ),
        lxmf_peer(
            "lxmf-peer-parts-as-an-integer-is-dropped-and-counted",
            Kind::Invalid,
            peer_inbound(peer_fields(set(peer_data(), "parts", Value::from(7)))),
            peer_with_parts(vec![], 1),
        ),
        lxmf_peer(
            "lxmf-peer-carries-text-data-file-and-reference-parts",
            Kind::Valid,
            peer_inbound(peer_fields(peer_parts_value(vec![
                text_part_value("aside"),
                data_part_value(Value::Nil),
                file_part_value("a.bin", b"hello"),
                reference_part_value("report.pdf", "shared/report.pdf"),
            ]))),
            peer_with_parts(
                vec![
                    text_part("aside"),
                    data_part(serde_json::Value::Null),
                    inline_file("a.bin", b"hello".to_vec()),
                    reference_file("report.pdf", "shared/report.pdf"),
                ],
                0,
            ),
        ),
        lxmf_peer(
            "lxmf-peer-skips-unknown-and-non-map-parts-and-counts-a-text-part-without-text",
            Kind::Invalid,
            peer_inbound(peer_fields(peer_parts_value(vec![
                map(vec![("type", Value::from("sticker"))]),
                Value::from(7),
                map(vec![("type", Value::from("text"))]),
                text_part_value("kept"),
            ]))),
            peer_with_parts(vec![text_part("kept")], 1),
        ),
        lxmf_peer(
            "lxmf-peer-part-type-as-binary-is-skipped",
            Kind::Invalid,
            peer_inbound(peer_fields(peer_parts_value(vec![set(
                text_part_value("x"),
                "type",
                Value::Binary(b"text".to_vec()),
            )]))),
            peer_with_parts(vec![], 0),
        ),
        lxmf_peer(
            "lxmf-peer-text-part-text-as-binary-is-dropped-and-counted",
            Kind::Invalid,
            peer_inbound(peer_fields(peer_parts_value(vec![set(
                text_part_value("x"),
                "text",
                Value::Binary(b"x".to_vec()),
            )]))),
            peer_with_parts(vec![], 1),
        ),
        lxmf_peer(
            "lxmf-peer-file-part-name-as-binary-is-dropped-and-counted",
            Kind::Invalid,
            peer_inbound(peer_fields(peer_parts_value(vec![set(
                file_part_value("a.bin", b"hello"),
                "name",
                Value::Binary(b"a.bin".to_vec()),
            )]))),
            peer_with_parts(vec![], 1),
        ),
        lxmf_peer(
            "lxmf-peer-file-part-ref-path-as-binary-is-dropped-and-counted",
            Kind::Invalid,
            peer_inbound(peer_fields(peer_parts_value(vec![set(
                reference_part_value("report.pdf", "shared/report.pdf"),
                "ref",
                map(vec![("path", Value::Binary(b"shared/report.pdf".to_vec()))]),
            )]))),
            peer_with_parts(vec![], 1),
        ),
        lxmf_peer(
            "lxmf-peer-drops-and-counts-a-text-part-received-ninth-after-eight-unknown-types",
            Kind::Invalid,
            peer_inbound(peer_fields(peer_parts_value(
                eight_unknown_types_then_a_text(),
            ))),
            peer_with_parts(vec![], 1),
        ),
        row(
            "link-and-lxmf-routes-read-the-same-parts",
            Kind::Valid,
            Case::Custom(|| {
                let out = send_parts(
                    vec![
                        text_part("aside"),
                        data_part(serde_json::json!({ "n": 1 })),
                        inline_file("a.bin", b"hello".to_vec()),
                        reference_file("report.pdf", "shared/report.pdf"),
                    ],
                    &PartLimits::default(),
                )
                .map_err(|err| err.to_string())?;
                let body = from_request_body(&to_request_body(&out, 1.5))?;
                same(
                    "the link route reads the parts sent",
                    &body.parts,
                    &out.parts,
                )?;
                let stored = peer_lxmf_message(&out, &OriginName(ORIGIN));
                let PeerLxmf::Peer(peer) = decode_peer_lxmf(&inbound(
                    stored.fields,
                    stored.title.as_deref(),
                    Some(&stored.content),
                )) else {
                    return Err("the stored message is not a peer message".to_string());
                };
                same(
                    "the LXMF route reads the same parts",
                    &peer.parts,
                    &out.parts,
                )?;
                same(
                    "both routes re-encode alike",
                    packed(&encode_parts(&peer.parts)),
                    packed(&encode_parts(&body.parts)),
                )
            }),
        ),
        message(
            "non-map-parts-are-skipped-without-counting",
            Kind::Invalid,
            parts_value(vec![
                Value::from(7),
                Value::from("text"),
                Value::Nil,
                Value::Array(vec![]),
                text_part_value("kept"),
            ]),
            accepted_body(body_with_parts(vec![text_part("kept")], 0)),
        ),
        message(
            "part-of-unknown-type-is-skipped-without-counting",
            Kind::Invalid,
            parts_value(vec![
                map(vec![
                    ("type", Value::from("sticker")),
                    ("id", Value::from(7)),
                ]),
                text_part_value("kept"),
            ]),
            accepted_body(body_with_parts(vec![text_part("kept")], 0)),
        ),
        message(
            "text-part-received-ninth-after-eight-unknown-types-is-dropped-and-counted",
            Kind::Invalid,
            parts_value(eight_unknown_types_then_a_text()),
            accepted_body(body_with_parts(vec![], 1)),
        ),
        message(
            "part-without-type-is-skipped",
            Kind::Invalid,
            parts_value(vec![map(vec![("text", Value::from("no type"))])]),
            accepted_body(body()),
        ),
        message(
            "part-type-as-integer-is-skipped",
            Kind::Invalid,
            parts_value(vec![map(vec![
                ("type", Value::from(7)),
                ("text", Value::from("x")),
            ])]),
            accepted_body(body()),
        ),
        message(
            "part-type-capitalised-text-is-skipped",
            Kind::Invalid,
            parts_value(vec![map(vec![
                ("type", Value::from("Text")),
                ("text", Value::from("x")),
            ])]),
            accepted_body(body()),
        ),
        message(
            "part-type-as-binary-is-skipped",
            Kind::Invalid,
            parts_value(vec![set(
                text_part_value("kept"),
                "type",
                Value::Binary(b"text".to_vec()),
            )]),
            accepted_body(body_with_parts(vec![], 0)),
        ),
        message(
            "known-type-parts-missing-their-payload-are-dropped-and-counted",
            Kind::Invalid,
            parts_value(vec![
                map(vec![("type", Value::from("text"))]),
                map(vec![("type", Value::from("data"))]),
                map(vec![("type", Value::from("file"))]),
                text_part_value("kept"),
            ]),
            accepted_body(body_with_parts(vec![text_part("kept")], 3)),
        ),
        message(
            "text-part-with-unknown-mime-key-is-kept",
            Kind::Valid,
            parts_value(vec![with(
                text_part_value("kept"),
                "mime",
                Value::from("text/plain"),
            )]),
            accepted_body(body_with_parts(vec![text_part("kept")], 0)),
        ),
        message(
            "text-part-without-text-is-dropped-and-counted",
            Kind::Invalid,
            parts_value(vec![map(vec![("type", Value::from("text"))])]),
            accepted_body(body_with_parts(vec![], 1)),
        ),
        message(
            "text-part-text-as-integer-is-dropped-and-counted",
            Kind::Invalid,
            parts_value(vec![set(text_part_value("x"), "text", Value::from(7))]),
            accepted_body(body_with_parts(vec![], 1)),
        ),
        message(
            "text-part-text-nil-is-dropped-and-counted",
            Kind::Invalid,
            parts_value(vec![set(text_part_value("x"), "text", Value::Nil)]),
            accepted_body(body_with_parts(vec![], 1)),
        ),
        message(
            "text-part-text-as-binary-is-dropped-and-counted",
            Kind::Invalid,
            parts_value(vec![set(
                text_part_value("x"),
                "text",
                Value::Binary(b"kept".to_vec()),
            )]),
            accepted_body(body_with_parts(vec![], 1)),
        ),
        row(
            "text-part-over-the-character-cap-is-dropped-and-refused",
            Kind::Invalid,
            Case::Custom(|| {
                let long = text_part(&text(PEER_CONTENT_MAX_CHARS + 1));
                let kept = admitted(vec![long.clone(), text_part("kept")]);
                same("parts", &kept.parts, &kept_text("kept"))?;
                same("dropped", kept.dropped_parts, 1)?;
                same(
                    "the sender refuses it",
                    send_parts(vec![long], &PartLimits::default()),
                    refused_parts("text part is too long"),
                )
            }),
        ),
        row(
            "text-part-at-the-character-cap-is-kept",
            Kind::Boundary,
            Case::Custom(|| {
                let kept = admitted(vec![text_part(&text(PEER_CONTENT_MAX_CHARS))]);
                same(
                    "parts",
                    &kept.parts,
                    &kept_text(&text(PEER_CONTENT_MAX_CHARS)),
                )?;
                same("dropped", kept.dropped_parts, 0)
            }),
        ),
        row(
            "blank-text-part-is-dropped-and-refused-by-the-sender",
            Kind::Invalid,
            Case::Custom(|| {
                for blank in ["", "   ", "\u{1b}[2J", "\u{200B}"] {
                    let kept = admitted(vec![text_part(blank)]);
                    ensure(
                        kept.parts.is_empty(),
                        format!("{blank:?} was kept: {:?}", kept.parts),
                    )?;
                    same(&format!("{blank:?} dropped"), kept.dropped_parts, 1)?;
                    same(
                        &format!("{blank:?} refused by the sender"),
                        send_parts(vec![text_part(blank)], &PartLimits::default()),
                        refused_parts("text part is blank"),
                    )?;
                }
                let cleaned = admitted(vec![text_part(" \u{1b}[2Jkept\t")]);
                same(
                    "cleaned to canonical text",
                    &cleaned.parts,
                    &kept_text("kept"),
                )
            }),
        ),
        message(
            "text-part-with-unknown-lang-key-is-kept",
            Kind::Valid,
            parts_value(vec![with(
                text_part_value("kept"),
                "lang",
                Value::from("en"),
            )]),
            accepted_body(body_with_parts(vec![text_part("kept")], 0)),
        ),
        message(
            "data-part-without-data-is-dropped-and-counted",
            Kind::Invalid,
            parts_value(vec![map(vec![("type", Value::from("data"))])]),
            accepted_body(body_with_parts(vec![], 1)),
        ),
        message(
            "data-part-with-nil-data-is-kept-as-null",
            Kind::Valid,
            parts_value(vec![data_part_value(Value::Nil)]),
            accepted_body(body_with_parts(vec![data_part(serde_json::Value::Null)], 0)),
        ),
        message(
            "data-part-with-a-map-is-kept",
            Kind::Valid,
            parts_value(vec![data_part_value(map(vec![("n", Value::from(1))]))]),
            accepted_body(body_with_parts(
                vec![data_part(serde_json::json!({ "n": 1 }))],
                0,
            )),
        ),
        message(
            "data-part-past-the-depth-cap-is-dropped-and-counted",
            Kind::Invalid,
            parts_value(vec![
                data_part_value(nested_maps(PEER_FIELDS_MAX_DEPTH + 1)),
                text_part_value("kept"),
            ]),
            accepted_body(body_with_parts(vec![text_part("kept")], 1)),
        ),
        message(
            "data-part-nested-at-the-depth-cap-is-kept",
            Kind::Boundary,
            parts_value(vec![data_part_value(nested_maps(PEER_FIELDS_MAX_DEPTH))]),
            accepted_body(body_with_parts(
                vec![data_part((1..PEER_FIELDS_MAX_DEPTH).fold(
                    serde_json::json!({}),
                    |inner, _| serde_json::json!({ "n": inner }),
                ))],
                0,
            )),
        ),
        row(
            "data-part-over-the-byte-cap-is-dropped-and-refused",
            Kind::Invalid,
            Case::Custom(|| {
                let wide = data_part(serde_json::json!({ "blob": text(PEER_FIELDS_MAX_BYTES) }));
                let kept = admitted(vec![wide.clone(), text_part("kept")]);
                same("parts", &kept.parts, &kept_text("kept"))?;
                same("dropped", kept.dropped_parts, 1)?;
                let rule = "data part is too large or nests too deeply";
                same(
                    "the sender refuses the width",
                    send_parts(vec![wide], &PartLimits::default()),
                    refused_parts(rule),
                )?;
                let deep = data_part((0..=PEER_FIELDS_MAX_DEPTH).fold(
                    serde_json::json!(1),
                    |inner, _| serde_json::json!({ "n": inner }),
                ));
                same(
                    "and the depth",
                    send_parts(vec![deep], &PartLimits::default()),
                    refused_parts(rule),
                )
            }),
        ),
        row(
            "data-part-at-the-byte-cap-is-kept",
            Kind::Boundary,
            Case::Custom(|| {
                let kept = admitted(vec![data_part(fields_at_cap())]);
                same(
                    "data at the byte cap kept",
                    &kept.parts,
                    &vec![Part::Data {
                        data: fields_at_cap(),
                    }],
                )?;
                same("dropped", kept.dropped_parts, 0)
            }),
        ),
        message(
            "data-part-with-unknown-schema-key-is-kept",
            Kind::Valid,
            parts_value(vec![with(
                data_part_value(Value::Nil),
                "schema",
                Value::from("none"),
            )]),
            accepted_body(body_with_parts(vec![data_part(serde_json::Value::Null)], 0)),
        ),
        message(
            "data-part-binary-list-and-float-values-convert-to-json",
            Kind::Valid,
            parts_value(vec![data_part_value(map(vec![
                ("n", Value::from(1)),
                ("b", Value::Binary(vec![0xAB, 0xCD])),
                (
                    "list",
                    Value::Array(vec![Value::from(1), Value::Nil, Value::from(true)]),
                ),
                ("f", Value::F64(1.5)),
            ]))]),
            accepted_body(body_with_parts(
                vec![data_part(serde_json::json!({
                    "n": 1,
                    "b": "abcd",
                    "list": [1, null, true],
                    "f": 1.5,
                }))],
                0,
            )),
        ),
        row(
            "data-part-json-is-handed-on-unchanged",
            Kind::Valid,
            Case::Custom(|| {
                let data = serde_json::json!({ "n": 1, "k": "v", "list": [1, null, true] });
                let kept = admitted(vec![data_part(data.clone())]);
                same(
                    "handed on as it is",
                    &kept.parts,
                    &vec![Part::Data { data }],
                )
            }),
        ),
        message(
            "file-part-without-name-is-dropped-and-counted",
            Kind::Invalid,
            parts_value(vec![without(file_part_value("a.bin", b"hello"), "name")]),
            accepted_body(body_with_parts(vec![], 1)),
        ),
        message(
            "file-part-name-as-integer-is-dropped-and-counted",
            Kind::Invalid,
            parts_value(vec![set(
                file_part_value("a.bin", b"hello"),
                "name",
                Value::from(7),
            )]),
            accepted_body(body_with_parts(vec![], 1)),
        ),
        message(
            "file-part-name-as-binary-is-dropped-and-counted",
            Kind::Invalid,
            parts_value(vec![set(
                file_part_value("a.bin", b"hello"),
                "name",
                Value::Binary(b"a.bin".to_vec()),
            )]),
            accepted_body(body_with_parts(vec![], 1)),
        ),
        row(
            "file-name-not-a-wire-path-is-dropped-and-refused",
            Kind::Invalid,
            Case::Custom(|| {
                let long = "n".repeat(WIRE_PATH_MAX_BYTES + 1);
                for name in [
                    "../../.bashrc",
                    "/etc/passwd",
                    "docs\\notes.md",
                    "C:\\x",
                    "a\0b",
                    "CON.md",
                    "docs//notes.md",
                    "docs/./notes.md",
                    "e\u{301}.txt",
                    long.as_str(),
                ] {
                    let tmp = TempDir::new("conformance-part-name");
                    let kept = staged(
                        vec![inline_file(name, b"payload".to_vec())],
                        &PartLimits::default(),
                        &tmp,
                    );
                    same(
                        &format!("{name:?}: the message lands"),
                        &kept.content,
                        &"hi".to_string(),
                    )?;
                    ensure(kept.parts.is_empty(), format!("{name:?} was kept"))?;
                    same(&format!("{name:?} dropped"), kept.dropped_parts, 1)?;
                    ensure(
                        !tmp.path.join("inbox").exists(),
                        format!("{name:?}: the inbox root was created"),
                    )?;
                    same(
                        &format!("{name:?} refused by the sender"),
                        send_parts(
                            vec![inline_file(name, b"payload".to_vec())],
                            &PartLimits::default(),
                        ),
                        refused_parts("file part name is not a wire path"),
                    )?;
                }
                Ok(())
            }),
        ),
        message(
            "file-part-without-size-is-dropped-and-counted",
            Kind::Invalid,
            parts_value(vec![without(file_part_value("a.bin", b"hello"), "size")]),
            accepted_body(body_with_parts(vec![], 1)),
        ),
        message(
            "file-part-size-as-string-is-dropped-and-counted",
            Kind::Invalid,
            parts_value(vec![set(
                file_part_value("a.bin", b"hello"),
                "size",
                Value::from("5"),
            )]),
            accepted_body(body_with_parts(vec![], 1)),
        ),
        message(
            "file-part-size-negative-is-dropped-and-counted",
            Kind::Invalid,
            parts_value(vec![set(
                file_part_value("a.bin", b"hello"),
                "size",
                Value::from(-1),
            )]),
            accepted_body(body_with_parts(vec![], 1)),
        ),
        message(
            "file-part-size-as-float-is-dropped-and-counted",
            Kind::Invalid,
            parts_value(vec![set(
                file_part_value("a.bin", b"hello"),
                "size",
                Value::F64(5.0),
            )]),
            accepted_body(body_with_parts(vec![], 1)),
        ),
        row(
            "file-part-size-not-matching-bytes-is-dropped-and-refused",
            Kind::Invalid,
            Case::Custom(|| {
                let wrong_size = RawPart::File {
                    name: "a.bin".to_string(),
                    size: 4,
                    sha256: Sha256::digest(b"hello").into(),
                    bytes: Some(b"hello".to_vec()),
                    reference: None,
                };
                let kept = admitted(vec![wrong_size.clone(), text_part("kept")]);
                same("parts", &kept.parts, &kept_text("kept"))?;
                same("dropped", kept.dropped_parts, 1)?;
                same(
                    "the sender refuses it",
                    send_parts(vec![wrong_size], &PartLimits::default()),
                    refused_parts("file part size does not match its bytes"),
                )
            }),
        ),
        message(
            "file-part-without-sha256-is-dropped-and-counted",
            Kind::Invalid,
            parts_value(vec![without(file_part_value("a.bin", b"hello"), "sha256")]),
            accepted_body(body_with_parts(vec![], 1)),
        ),
        message(
            "file-part-sha256-as-hex-string-is-dropped-and-counted",
            Kind::Invalid,
            parts_value(vec![set(
                file_part_value("a.bin", b"hello"),
                "sha256",
                Value::from(hex_lower(&Sha256::digest(b"hello"))),
            )]),
            accepted_body(body_with_parts(vec![], 1)),
        ),
        message(
            "file-part-sha256-of-31-bytes-is-dropped-and-counted",
            Kind::Invalid,
            parts_value(vec![set(
                file_part_value("a.bin", b"hello"),
                "sha256",
                Value::Binary(vec![9; 31]),
            )]),
            accepted_body(body_with_parts(vec![], 1)),
        ),
        message(
            "file-part-sha256-of-33-bytes-is-dropped-and-counted",
            Kind::Invalid,
            parts_value(vec![set(
                file_part_value("a.bin", b"hello"),
                "sha256",
                Value::Binary(vec![9; 33]),
            )]),
            accepted_body(body_with_parts(vec![], 1)),
        ),
        message(
            "inline-file-part-with-matching-digest-is-kept",
            Kind::Valid,
            parts_value(vec![file_part_value("a.bin", b"hello")]),
            accepted_body(body_with_parts(
                vec![inline_file("a.bin", b"hello".to_vec())],
                0,
            )),
        ),
        row(
            "file-part-sha256-not-matching-bytes-is-dropped-and-refused",
            Kind::Invalid,
            Case::Custom(|| {
                let mismatched = RawPart::File {
                    name: "a.bin".to_string(),
                    size: 5,
                    sha256: [0; 32],
                    bytes: Some(b"hello".to_vec()),
                    reference: None,
                };
                let kept = admitted(vec![text_part("first"), mismatched.clone()]);
                same("the earlier part stays", &kept.parts, &kept_text("first"))?;
                same("the message is kept", &kept.content, &"hi".to_string())?;
                same("dropped", kept.dropped_parts, 1)?;
                same(
                    "the sender refuses it",
                    send_parts(vec![mismatched], &PartLimits::default()),
                    refused_parts("file part sha256 does not match its bytes"),
                )
            }),
        ),
        message(
            "file-part-bytes-as-string-is-dropped-and-counted",
            Kind::Invalid,
            parts_value(vec![set(
                file_part_value("a.bin", b"hello"),
                "bytes",
                Value::from("hello"),
            )]),
            accepted_body(body_with_parts(vec![], 1)),
        ),
        message(
            "file-part-bytes-as-integer-is-dropped-and-counted",
            Kind::Invalid,
            parts_value(vec![set(
                file_part_value("a.bin", b"hello"),
                "bytes",
                Value::from(7),
            )]),
            accepted_body(body_with_parts(vec![], 1)),
        ),
        message(
            "file-part-bytes-as-integer-list-is-dropped-and-counted",
            Kind::Invalid,
            parts_value(vec![set(
                file_part_value("a.bin", b"hello"),
                "bytes",
                Value::Array(vec![Value::from(104), Value::from(105)]),
            )]),
            accepted_body(body_with_parts(vec![], 1)),
        ),
        row(
            "inline-file-over-the-inline-cap-is-dropped-and-refused",
            Kind::Invalid,
            Case::Custom(|| {
                let limits = PartLimits {
                    inline_max_bytes: 16,
                };
                let tmp = TempDir::new("conformance-inline-max");
                let kept = staged(
                    vec![inline_file("big.bin", vec![1; 17]), text_part("kept")],
                    &limits,
                    &tmp,
                );
                same("parts", &kept.parts, &kept_text("kept"))?;
                same("dropped", kept.dropped_parts, 1)?;
                same(
                    "the sender refuses it",
                    send_parts(vec![inline_file("big.bin", vec![1; 17])], &limits),
                    refused_parts("file part is over the inline cap"),
                )
            }),
        ),
        row(
            "inline-file-at-the-inline-cap-is-kept",
            Kind::Boundary,
            Case::Custom(|| {
                let limits = PartLimits {
                    inline_max_bytes: 16,
                };
                let tmp = TempDir::new("conformance-inline-max-fits");
                let kept = staged(vec![inline_file("fits.bin", vec![1; 16])], &limits, &tmp);
                same("kept", kept.parts.len(), 1)?;
                same("dropped", kept.dropped_parts, 0)?;
                same(
                    "the default cap",
                    PartLimits::default().inline_max_bytes,
                    DEFAULT_INLINE_MAX_BYTES,
                )?;
                same("DEFAULT_INLINE_MAX_BYTES", DEFAULT_INLINE_MAX_BYTES, 65_536)?;
                same("MAX_INLINE_FILE_TOTAL", MAX_INLINE_FILE_TOTAL, 98_304)
            }),
        ),
        row(
            "inline-total-overflow-drops-only-the-overflowing-file",
            Kind::Invalid,
            Case::Custom(|| {
                let large = usize::try_from(DEFAULT_INLINE_MAX_BYTES).unwrap();
                let rest = inline_rest();
                let tmp = TempDir::new("conformance-inline-total");
                let kept = staged(
                    vec![
                        inline_file("a.bin", vec![1; large]),
                        inline_file("b.bin", vec![2; rest + 1]),
                        inline_file("c.bin", vec![3; 1]),
                    ],
                    &PartLimits::default(),
                    &tmp,
                );
                let names: Vec<&str> = kept
                    .parts
                    .iter()
                    .filter_map(|part| match part {
                        Part::File { name, .. } => Some(name.as_str()),
                        _ => None,
                    })
                    .collect();
                same(
                    "the part taking the total past the cap goes; a later one that fits stays",
                    names,
                    vec!["a.bin", "c.bin"],
                )?;
                same("dropped", kept.dropped_parts, 1)?;
                same(
                    "the sender refuses it",
                    send_parts(
                        vec![
                            inline_file("a.bin", vec![1; large]),
                            inline_file("b.bin", vec![2; rest + 1]),
                        ],
                        &PartLimits::default(),
                    ),
                    refused_parts("file parts are over the per-message inline total"),
                )
            }),
        ),
        row(
            "inline-files-exactly-at-the-total-cap-are-both-kept",
            Kind::Boundary,
            Case::Custom(|| {
                let large = usize::try_from(DEFAULT_INLINE_MAX_BYTES).unwrap();
                let rest = inline_rest();
                let tmp = TempDir::new("conformance-inline-total-fits");
                let parts = vec![
                    inline_file("a.bin", vec![1; large]),
                    inline_file("b.bin", vec![2; rest]),
                ];
                let kept = staged(parts.clone(), &PartLimits::default(), &tmp);
                same("both kept at exactly the total", kept.parts.len(), 2)?;
                same("dropped", kept.dropped_parts, 0)?;
                ensure(
                    send_parts(parts, &PartLimits::default()).is_ok(),
                    "the sender refused inline files exactly at the total",
                )
            }),
        ),
        row(
            "a-single-inline-file-of-98304-bytes-fits-the-total",
            Kind::Boundary,
            Case::Custom(|| {
                let limits = PartLimits {
                    inline_max_bytes: MAX_INLINE_FILE_TOTAL,
                };
                let whole = usize::try_from(MAX_INLINE_FILE_TOTAL).unwrap();
                let tmp = TempDir::new("conformance-inline-total-single");
                let parts = vec![inline_file("a.bin", vec![1; whole])];
                let kept = staged(parts.clone(), &limits, &tmp);
                same("kept under its bin32 header", kept.parts.len(), 1)?;
                same("dropped", kept.dropped_parts, 0)?;
                ensure(
                    send_parts(parts, &limits).is_ok(),
                    "the sender refused a single file exactly at the total",
                )
            }),
        ),
        message(
            "reference-part-ref-as-string-is-dropped-and-counted",
            Kind::Invalid,
            parts_value(vec![set(
                reference_part_value("report.pdf", "shared/report.pdf"),
                "ref",
                Value::from("shared/report.pdf"),
            )]),
            accepted_body(body_with_parts(vec![], 1)),
        ),
        message(
            "reference-part-ref-as-empty-map-is-dropped-and-counted",
            Kind::Invalid,
            parts_value(vec![set(
                reference_part_value("report.pdf", "shared/report.pdf"),
                "ref",
                Value::Map(vec![]),
            )]),
            accepted_body(body_with_parts(vec![], 1)),
        ),
        message(
            "reference-part-ref-path-as-integer-is-dropped-and-counted",
            Kind::Invalid,
            parts_value(vec![set(
                reference_part_value("report.pdf", "shared/report.pdf"),
                "ref",
                map(vec![("path", Value::from(7))]),
            )]),
            accepted_body(body_with_parts(vec![], 1)),
        ),
        message(
            "reference-part-with-a-wire-path-ref-is-kept",
            Kind::Valid,
            parts_value(vec![reference_part_value(
                "report.pdf",
                "shared/report.pdf",
            )]),
            accepted_body(body_with_parts(
                vec![reference_file("report.pdf", "shared/report.pdf")],
                0,
            )),
        ),
        row(
            "reference-ref-not-a-wire-path-is-dropped-and-refused",
            Kind::Invalid,
            Case::Custom(|| {
                for path in ["../x.rs", "/etc/passwd", "C:\\x", "docs//x", "x."] {
                    let kept =
                        admitted(vec![reference_file("report.pdf", path), text_part("kept")]);
                    same(&format!("{path:?}: parts"), &kept.parts, &kept_text("kept"))?;
                    same(&format!("{path:?} dropped"), kept.dropped_parts, 1)?;
                    same(
                        &format!("{path:?} refused by the sender"),
                        send_parts(
                            vec![reference_file("report.pdf", path)],
                            &PartLimits::default(),
                        ),
                        refused_parts("file part ref is not a wire path"),
                    )?;
                }
                Ok(())
            }),
        ),
        message(
            "reference-part-ref-with-an-unknown-mtime-key-is-kept",
            Kind::Valid,
            parts_value(vec![set(
                reference_part_value("report.pdf", "shared/report.pdf"),
                "ref",
                map(vec![
                    ("path", Value::from("shared/report.pdf")),
                    ("mtime", Value::from(1_700_000_000u64)),
                ]),
            )]),
            accepted_body(body_with_parts(
                vec![reference_file("report.pdf", "shared/report.pdf")],
                0,
            )),
        ),
        row(
            "reference-part-is-kept-with-its-ref-and-nothing-staged",
            Kind::Valid,
            Case::Custom(|| {
                let kept = admitted(vec![reference_file("report.pdf", "shared/report.pdf")]);
                same(
                    "kept with its ref path and nothing staged",
                    &kept.parts,
                    &vec![Part::File {
                        name: "report.pdf".to_string(),
                        size: 10,
                        sha256: hex_lower(&[9; 32]),
                        staged: None,
                        reference: Some("shared/report.pdf".to_string()),
                    }],
                )?;
                same("dropped", kept.dropped_parts, 0)
            }),
        ),
        message(
            "file-part-with-unknown-mime-key-is-kept",
            Kind::Valid,
            parts_value(vec![with(
                file_part_value("a.bin", b"hello"),
                "mime",
                Value::from("application/octet-stream"),
            )]),
            accepted_body(body_with_parts(
                vec![inline_file("a.bin", b"hello".to_vec())],
                0,
            )),
        ),
        message(
            "file-part-with-bytes-and-ref-is-dropped-and-counted",
            Kind::Invalid,
            parts_value(vec![with(
                file_part_value("a.bin", b"hello"),
                "ref",
                map(vec![("path", Value::from("shared/a.bin"))]),
            )]),
            accepted_body(body_with_parts(vec![], 1)),
        ),
        message(
            "file-part-without-bytes-or-ref-is-dropped-and-counted",
            Kind::Invalid,
            parts_value(vec![without(file_part_value("a.bin", b"hello"), "bytes")]),
            accepted_body(body_with_parts(vec![], 1)),
        ),
        message(
            "file-part-ref-path-as-binary-is-dropped-and-counted",
            Kind::Invalid,
            parts_value(vec![set(
                reference_part_value("report.pdf", "shared/report.pdf"),
                "ref",
                map(vec![("path", Value::Binary(b"shared/report.pdf".to_vec()))]),
            )]),
            accepted_body(body_with_parts(vec![], 1)),
        ),
        message(
            "reference-part-with-nil-bytes-is-kept",
            Kind::Valid,
            parts_value(vec![with(
                reference_part_value("report.pdf", "shared/report.pdf"),
                "bytes",
                Value::Nil,
            )]),
            accepted_body(body_with_parts(
                vec![reference_file("report.pdf", "shared/report.pdf")],
                0,
            )),
        ),
        row(
            "content-stays-beside-parts-for-readers-that-ignore-them",
            Kind::Valid,
            Case::Custom(|| {
                let out = send_parts(vec![text_part("aside")], &PartLimits::default())
                    .map_err(|err| err.to_string())?;
                let value = to_request_body(&out, 1.5);
                ensure(
                    keys_of(&value).contains(&"content"),
                    "content is not beside parts",
                )?;
                let plain = from_request_body(&without(value, "parts"))?;
                same(
                    "a reader that ignores parts sees the content",
                    &plain.content,
                    &"hi".to_string(),
                )?;
                same(
                    "and nothing dropped",
                    (plain.parts.len(), plain.dropped_parts),
                    (0, 0),
                )?;
                same(
                    "the LXMF content is the words",
                    peer_lxmf_message(&out, &OriginName(ORIGIN)).content,
                    b"hi".to_vec(),
                )
            }),
        ),
        row(
            "sender-refuses-the-whole-message-naming-the-first-rule-broken",
            Kind::Invalid,
            Case::Custom(|| {
                let limits = PartLimits::default();
                same(
                    "too many parts",
                    send_parts(
                        (0..=MAX_PARTS).map(|n| text_part(&n.to_string())).collect(),
                        &limits,
                    ),
                    refused_parts("too many parts"),
                )?;
                let bad_name = inline_file("../x", b"x".to_vec());
                let long_text = text_part(&text(PEER_CONTENT_MAX_CHARS + 1));
                same(
                    "the first rule broken names the refusal",
                    send_parts(vec![long_text.clone(), bad_name.clone()], &limits),
                    refused_parts("text part is too long"),
                )?;
                same(
                    "in part order",
                    send_parts(vec![bad_name, long_text], &limits),
                    refused_parts("file part name is not a wire path"),
                )?;
                same(
                    "the whole message is refused, never trimmed",
                    send_parts(vec![text_part("fine"), text_part("")], &limits),
                    refused_parts("text part is blank"),
                )
            }),
        ),
        row(
            "sender-accepts-the-encoded-cap-and-refuses-one-byte-over",
            Kind::Boundary,
            Case::Custom(|| {
                let parts = parts_at_the_encoded_cap()?;
                ensure(
                    send_parts(parts.clone(), &PartLimits::default()).is_ok(),
                    "parts exactly at the encoded cap were refused",
                )?;
                let mut over = parts;
                let Some(RawPart::Text { text }) = over.last_mut() else {
                    unreachable!()
                };
                text.push('t');
                same(
                    "one byte over the encoded cap",
                    send_parts(over, &PartLimits::default()),
                    refused_parts("parts are too large once encoded"),
                )
            }),
        ),
        row(
            "message-at-every-cap-fits-the-link-and-lxmf-bounds",
            Kind::Boundary,
            Case::Custom(|| {
                let out = message_at_every_cap()?;
                let ts = 1_700_000_000.5;
                let body = to_request_body(&out, ts);
                let request = crate::mesh::request::request_frame(
                    MESSAGE_PATH,
                    crate::mesh::request::Envelope::new(OriginName(ORIGIN), body.clone())
                        .into_value(),
                )
                .encode()
                .len();
                ensure(
                    request < MAX_REQUEST_PAYLOAD_BYTES,
                    format!(
                        "the link request at every cap is {request} bytes, bound {MAX_REQUEST_PAYLOAD_BYTES}"
                    ),
                )?;
                let decoded = from_request_body(&unpacked(&packed(&body)))?;
                same("the link route reads it whole", &decoded.parts, &out.parts)?;
                same("nothing dropped", decoded.dropped_parts, 0)?;
                let stored = peer_lxmf_message(&out, &OriginName(ORIGIN));
                let sender = LxmfIdentity::new_from_rand(OsRng);
                let recipient = PrivateIdentity::new_from_rand(OsRng);
                let wire = build_signed_message(
                    &sender,
                    &lxmf_delivery_hash(recipient.as_identity()),
                    &stored,
                    ts,
                )
                .map_err(|err| err.to_string())?
                .pack()
                .map_err(|err| err.to_string())?;
                ensure(
                    wire.len() < MAX_FETCHED_MESSAGE_BYTES,
                    format!(
                        "the LXMF message at every cap is {} bytes, bound {MAX_FETCHED_MESSAGE_BYTES}",
                        wire.len()
                    ),
                )?;
                same("within the fetch bounds", check_bounds(&wire), Ok(()))
            }),
        ),
        row(
            "inline-file-is-staged-under-inbox-peer-name",
            Kind::Valid,
            Case::Custom(|| {
                let cache = Path::new("cache");
                same(
                    "the inbox under the cache dir",
                    InboxStaging::for_instance_under(None, cache, "inst").root(),
                    cache.join("mesh").join("inbox").join("inst").as_path(),
                )?;
                same(
                    "the inbox under mesh.fetch.inbox_dir",
                    InboxStaging::for_instance_under(Some(Path::new("over")), cache, "inst").root(),
                    Path::new("over").join("inst").as_path(),
                )?;
                let tmp = TempDir::new("conformance-staged");
                let bytes = b"# notes\n".to_vec();
                let kept = staged(
                    vec![inline_file("docs/notes.md", bytes.clone())],
                    &PartLimits::default(),
                    &tmp,
                );
                same("dropped", kept.dropped_parts, 0)?;
                let path = staged_path(&kept)?;
                let root =
                    dunce::canonicalize(tmp.path.join("inbox")).map_err(|err| err.to_string())?;
                same(
                    "staged under <inbox>/<peer32>/<name>",
                    &path,
                    &root.join(DESTINATION_A).join("docs").join("notes.md"),
                )?;
                same("the bytes on disk", read_staged(&path)?, bytes.clone())?;
                same(
                    "the part carries the path",
                    &kept.parts,
                    &vec![Part::File {
                        name: "docs/notes.md".to_string(),
                        size: bytes.len() as u64,
                        sha256: hex_lower(&Sha256::digest(&bytes)),
                        staged: Some(path),
                        reference: None,
                    }],
                )
            }),
        ),
        row(
            "same-file-name-from-two-peers-is-staged-apart",
            Kind::Valid,
            Case::Custom(|| {
                let tmp = TempDir::new("conformance-staged-peers");
                let inbox = staging(&tmp);
                let from_a = RawPeerMessage {
                    source_destination: DESTINATION_A.to_ascii_uppercase(),
                    ..raw_with_parts(vec![inline_file("a.md", b"from a".to_vec())])
                };
                let from_b = RawPeerMessage {
                    source_destination: DESTINATION_B.to_string(),
                    ..raw_with_parts(vec![inline_file("a.md", b"from b".to_vec())])
                };
                let a = PeerMessage::new_with(from_a, &PartLimits::default(), Some(&inbox));
                let b = PeerMessage::new_with(from_b, &PartLimits::default(), Some(&inbox));
                let root = dunce::canonicalize(inbox.root()).map_err(|err| err.to_string())?;
                same(
                    "the peer directory is the full destination, lower-cased",
                    staged_path(&a)?,
                    root.join(DESTINATION_A).join("a.md"),
                )?;
                same(
                    "another peer's same name lands apart",
                    staged_path(&b)?,
                    root.join(DESTINATION_B).join("a.md"),
                )?;
                same(
                    "a's bytes",
                    read_staged(&staged_path(&a)?)?,
                    b"from a".to_vec(),
                )?;
                same(
                    "b's bytes",
                    read_staged(&staged_path(&b)?)?,
                    b"from b".to_vec(),
                )
            }),
        ),
        row(
            "inline-file-without-an-inbox-is-dropped-and-counted",
            Kind::Invalid,
            Case::Custom(|| {
                let kept = admitted(vec![
                    inline_file("a.bin", b"hello".to_vec()),
                    text_part("kept"),
                ]);
                same(
                    "with no inbox the file is dropped",
                    &kept.parts,
                    &kept_text("kept"),
                )?;
                same("and counted", kept.dropped_parts, 1)?;
                same("the message is kept", &kept.content, &"hi".to_string())
            }),
        ),
        row(
            "nested-file-name-stages-inside-the-inbox-root",
            Kind::Valid,
            Case::Custom(|| {
                let tmp = TempDir::new("conformance-staged-inside");
                let kept = staged(
                    vec![inline_file("a/b/c/d.txt", b"deep".to_vec())],
                    &PartLimits::default(),
                    &tmp,
                );
                let path = staged_path(&kept)?;
                let root =
                    dunce::canonicalize(tmp.path.join("inbox")).map_err(|err| err.to_string())?;
                ensure(
                    dunce::canonicalize(&path)
                        .map_err(|err| err.to_string())?
                        .starts_with(&root),
                    format!("{} resolves outside {}", path.display(), root.display()),
                )?;
                ensure(
                    dunce::canonicalize(path.parent().unwrap_or(&path))
                        .map_err(|err| err.to_string())?
                        .starts_with(&root),
                    "the directory written into resolves outside the root",
                )
            }),
        ),
        row(
            "staged-file-is-reused-for-same-bytes-suffixed-for-others",
            Kind::Valid,
            Case::Custom(|| {
                let tmp = TempDir::new("conformance-staged-reuse");
                let inbox = staging(&tmp);
                let limits = PartLimits::default();
                let stage = |bytes: &[u8]| {
                    PeerMessage::new_with(
                        raw_with_parts(vec![inline_file("a.md", bytes.to_vec())]),
                        &limits,
                        Some(&inbox),
                    )
                };
                let first = stage(b"bytes a");
                let again = stage(b"bytes a");
                let other = stage(b"bytes b");
                let path_a = staged_path(&first)?;
                same(
                    "the same bytes reuse the staged file",
                    staged_path(&again)?,
                    path_a.clone(),
                )?;
                let sha_b: [u8; 32] = Sha256::digest(b"bytes b").into();
                let suffixed = path_a.with_file_name(format!("a-{}.md", hex_lower(&sha_b[..4])));
                same(
                    "other bytes land beside it as <stem>-<sha8><ext>",
                    staged_path(&other)?,
                    suffixed.clone(),
                )?;
                same(
                    "the first file is untouched",
                    read_staged(&path_a)?,
                    b"bytes a".to_vec(),
                )?;
                same(
                    "the sibling holds the new bytes",
                    read_staged(&suffixed)?,
                    b"bytes b".to_vec(),
                )?;
                same(
                    "nothing dropped",
                    (
                        first.dropped_parts,
                        again.dropped_parts,
                        other.dropped_parts,
                    ),
                    (0, 0, 0),
                )
            }),
        ),
        row(
            "staged-file-with-its-sibling-slot-taken-is-dropped",
            Kind::Invalid,
            Case::Custom(|| {
                let tmp = TempDir::new("conformance-staged-collision");
                let inbox = staging(&tmp);
                let limits = PartLimits::default();
                let stage = |parts: Vec<RawPart>| {
                    PeerMessage::new_with(raw_with_parts(parts), &limits, Some(&inbox))
                };
                let first = stage(vec![inline_file("a.md", b"bytes a".to_vec())]);
                let path_a = staged_path(&first)?;
                let sha_c: [u8; 32] = Sha256::digest(b"bytes c").into();
                let suffixed = format!("a-{}.md", hex_lower(&sha_c[..4]));
                let blocker = stage(vec![inline_file(&suffixed, b"blocker".to_vec())]);
                same(
                    "the sibling slot is taken by other bytes",
                    blocker.dropped_parts,
                    0,
                )?;
                let collided = stage(vec![
                    text_part("first"),
                    inline_file("a.md", b"bytes c".to_vec()),
                ]);
                same("the message lands", &collided.content, &"hi".to_string())?;
                same(
                    "the earlier part stays",
                    &collided.parts,
                    &kept_text("first"),
                )?;
                same(
                    "the colliding file is dropped and counted",
                    collided.dropped_parts,
                    1,
                )?;
                same(
                    "a.md is not overwritten",
                    read_staged(&path_a)?,
                    b"bytes a".to_vec(),
                )?;
                same(
                    "nor is the sibling",
                    read_staged(&path_a.with_file_name(&suffixed))?,
                    b"blocker".to_vec(),
                )
            }),
        ),
        row(
            "stored-file-part-carries-the-staged-path-not-the-bytes",
            Kind::Valid,
            Case::Custom(|| {
                let tmp = TempDir::new("conformance-staged-json");
                let kept = staged(
                    vec![inline_file("a.bin", b"secret bytes".to_vec())],
                    &PartLimits::default(),
                    &tmp,
                );
                same("kept", kept.parts.len(), 1)?;
                let json = serde_json::to_string(&kept).map_err(|err| err.to_string())?;
                ensure(
                    json.contains("\"staged\""),
                    format!("no staged path: {json}"),
                )?;
                ensure(
                    !json.contains("\"bytes\""),
                    format!("a bytes key in the stored part: {json}"),
                )?;
                ensure(
                    !json.contains("secret bytes"),
                    "the bytes themselves are in the stored part",
                )?;
                let filed = serde_json::to_string(&PendingRecord {
                    reply: Some(kept),
                    ..question("q-1", "t-1")
                })
                .map_err(|err| err.to_string())?;
                ensure(
                    !filed.contains("secret bytes"),
                    "the filed answer carries the bytes",
                )
            }),
        ),
    ]
}

// ---------------------------------------------------------------------------------------
// Caps measured on the bytes as received
// ---------------------------------------------------------------------------------------

/// `text` behind a str8 header, which a minimal encoder spends only past 31 bytes.
fn str8(text: &str) -> Vec<u8> {
    let mut out = vec![0xd9, u8::try_from(text.len()).unwrap()];
    out.extend_from_slice(text.as_bytes());
    out
}

/// `n` as a uint32, which a minimal encoder spends only past 65 535.
fn uint32(n: u32) -> Vec<u8> {
    let mut out = vec![0xce];
    out.extend_from_slice(&n.to_be_bytes());
    out
}

/// `bytes` behind a bin32 header, which a minimal encoder spends only past 65 535 bytes.
fn bin32(bytes: &[u8]) -> Vec<u8> {
    let mut out = vec![0xc6];
    out.extend_from_slice(&u32::try_from(bytes.len()).unwrap().to_be_bytes());
    out.extend_from_slice(bytes);
    out
}

fn key(name: &str) -> Vec<u8> {
    packed(&Value::from(name))
}

/// A map of fewer than 16 entries whose keys and values are already encoded.
fn raw_map(entries: Vec<(Vec<u8>, Vec<u8>)>) -> Vec<u8> {
    let mut out = vec![0x80 | u8::try_from(entries.len()).unwrap()];
    for (name, value) in entries {
        out.extend(name);
        out.extend(value);
    }
    out
}

/// A `fields` or `data` map exactly `len` bytes long: a `blob` string padded to fit,
/// after `n: 5` written as a uint32 when `non_minimal`.
fn map_of_len(len: usize, non_minimal: bool) -> Vec<u8> {
    let with_blob = |blob: &str| {
        let mut entries = Vec::new();
        if non_minimal {
            entries.push((key("n"), uint32(5)));
        }
        entries.push((key("blob"), packed(&Value::from(blob))));
        raw_map(entries)
    };
    let wide = with_blob(&text(1_000));
    let pad = len - (wide.len() - 1_000);
    let map = with_blob(&text(pad));
    assert_eq!(map.len(), len, "a str16 header from 256 bytes up");
    map
}

fn data_part_bytes(data: Vec<u8>) -> Vec<u8> {
    raw_map(vec![
        (key("type"), packed(&Value::from("data"))),
        (key("data"), data),
    ])
}

/// An inline file element carrying `len` bytes: behind a bin32 header when `non_minimal`,
/// else the shortest header that fits.
fn inline_file_bytes(name: &str, len: usize, non_minimal: bool) -> Vec<u8> {
    let bytes = vec![0x5a; len];
    let value = if non_minimal {
        bin32(&bytes)
    } else {
        packed(&Value::Binary(bytes.clone()))
    };
    raw_map(vec![
        (key("type"), packed(&Value::from("file"))),
        (key("name"), packed(&Value::from(name))),
        (key("size"), packed(&Value::from(bytes.len() as u64))),
        (
            key("sha256"),
            packed(&Value::Binary(Sha256::digest(&bytes).to_vec())),
        ),
        (key("bytes"), value),
    ])
}

/// Two inline file elements whose payloads total `total`: a full default-cap file, then
/// the rest.
fn inline_files_totalling(total: usize, non_minimal: bool) -> Vec<u8> {
    let large = usize::try_from(DEFAULT_INLINE_MAX_BYTES).unwrap();
    let mut files = inline_file_bytes("a.bin", large, non_minimal);
    files.extend(inline_file_bytes("b.bin", total - large, non_minimal));
    files
}

fn text_part_bytes(text: &str, non_minimal: bool) -> Vec<u8> {
    let type_key = if non_minimal {
        str8("type")
    } else {
        key("type")
    };
    raw_map(vec![
        (type_key, packed(&Value::from("text"))),
        (key("text"), packed(&Value::from(text))),
    ])
}

/// A text part element exactly `len` bytes long, in four-byte characters and as many
/// ASCII ones as it takes to land on the byte.
fn text_part_of_len(len: usize, non_minimal: bool) -> Vec<u8> {
    let pad = len - (text_part_bytes(&text(1_000), non_minimal).len() - 1_000);
    let text = format!("{}{}", "\u{10000}".repeat(pad / 4), text(pad % 4));
    assert!(text.chars().count() <= PEER_CONTENT_MAX_CHARS);
    let element = text_part_bytes(&text, non_minimal);
    assert_eq!(element.len(), len, "a str16 header from 256 bytes up");
    element
}

/// Seven text parts whose `parts` array is `len` bytes as sent: six at the character cap
/// in four-byte characters, the seventh padded to fit. When `non_minimal`, the array
/// header is an array16 and every `type` key sits behind a str8 header.
fn text_parts_of_len(len: usize, non_minimal: bool) -> Vec<u8> {
    let mut array = if non_minimal {
        vec![0xdc, 0, 7]
    } else {
        vec![0x97]
    };
    let full = "\u{10000}".repeat(PEER_CONTENT_MAX_CHARS);
    for _ in 0..6 {
        array.extend(text_part_bytes(&full, non_minimal));
    }
    array.extend(text_part_of_len(len - array.len(), non_minimal));
    array
}

/// What the receiver kept under the caps: the fields or not, how many parts, and how many
/// were dropped and counted.
#[derive(Debug, PartialEq)]
struct Admission {
    fields: bool,
    parts: usize,
    dropped: u32,
}

fn fields_kept(kept: bool) -> Admission {
    Admission {
        fields: kept,
        parts: 0,
        dropped: 0,
    }
}

fn parts_kept(parts: usize, dropped: u32) -> Admission {
    Admission {
        fields: false,
        parts,
        dropped,
    }
}

/// The caps judged as both receive paths judge them, on the extents the decoder found.
fn admitted_as_received(
    fields: Option<serde_json::Value>,
    parts: Vec<RawPart>,
    dropped_on_read: u32,
    sizes: &WireSizes,
) -> Admission {
    let (admitted, dropped) = admit_parts(parts, &sizes.parts, &PartLimits::default(), "peer");
    Admission {
        fields: kept_fields(fields, sizes.fields).is_some(),
        parts: admitted.len(),
        dropped: dropped_on_read + dropped,
    }
}

/// A `/message` body as bytes: `body_value`'s entries, then `extra`.
fn body_bytes(extra: (&str, Vec<u8>)) -> Vec<u8> {
    let Value::Map(entries) = body_value() else {
        unreachable!("fixtures are maps")
    };
    let mut entries: Vec<_> = entries
        .iter()
        .map(|(name, value)| (packed(name), packed(value)))
        .collect();
    entries.push((key(extra.0), extra.1));
    raw_map(entries)
}

/// A fetched peer message whose LXMF fields arrive as bytes: `peer_data`'s entries, then
/// `extra`, under the peer message type.
fn peer_bytes(extra: (&str, Vec<u8>)) -> InboundMessage {
    let Value::Map(entries) = peer_data() else {
        unreachable!("fixtures are maps")
    };
    let mut data: Vec<_> = entries
        .iter()
        .map(|(name, value)| (packed(name), packed(value)))
        .collect();
    data.push((key(extra.0), extra.1));
    let raw_fields = raw_map(vec![
        (
            packed(&Value::from(FIELD_CUSTOM_TYPE)),
            packed(&Value::from(PEER_MESSAGE_TYPE)),
        ),
        (packed(&Value::from(FIELD_CUSTOM_DATA)), raw_map(data)),
    ]);
    InboundMessage {
        fields: Some(unpacked(&raw_fields)),
        raw_fields: Some(raw_fields),
        ..peer_inbound(Value::Nil)
    }
}

fn received_body(
    name: &'static str,
    kind: Kind,
    extra: (&str, Vec<u8>),
    expect: Admission,
) -> Vector {
    row(
        name,
        kind,
        Case::ReceivedBody {
            bytes: body_bytes(extra),
            expect,
        },
    )
}

fn received_peer(
    name: &'static str,
    kind: Kind,
    extra: (&str, Vec<u8>),
    expect: Admission,
) -> Vector {
    row(
        name,
        kind,
        Case::ReceivedLxmfPeer {
            message: peer_bytes(extra),
            expect,
        },
    )
}

fn fields_of(len: usize, non_minimal: bool) -> (&'static str, Vec<u8>) {
    ("fields", map_of_len(len, non_minimal))
}

fn data_part_of(len: usize, non_minimal: bool) -> (&'static str, Vec<u8>) {
    let mut array = vec![0x91];
    array.extend(data_part_bytes(map_of_len(len, non_minimal)));
    ("parts", array)
}

fn inline_total_of(total: usize) -> (&'static str, Vec<u8>) {
    let mut array = vec![0x92];
    array.extend(inline_files_totalling(total, false));
    ("parts", array)
}

/// A `parts` array `len` bytes long as sent: two inline files behind bin32 headers whose
/// payloads fill the inline total exactly, then a text part padded to fit. The bin16 a
/// minimal encoder would give the second file costs two bytes more as a bin32, and those
/// bytes count toward `MAX_PARTS_BYTES`, never toward the inline total, so the files
/// stay and only the array cap can shed a part.
fn bin32_inline_parts_of(len: usize) -> (&'static str, Vec<u8>) {
    let mut array = vec![0x93];
    array.extend(inline_files_totalling(
        usize::try_from(MAX_INLINE_FILE_TOTAL).unwrap(),
        true,
    ));
    array.extend(text_part_of_len(len - array.len(), false));
    ("parts", array)
}

fn parts_of(len: usize, non_minimal: bool) -> (&'static str, Vec<u8>) {
    ("parts", text_parts_of_len(len, non_minimal))
}

/// Every byte cap of a message at its edge and one byte past it, as minimal and as
/// non-minimal msgpack, on both routes. A non-minimal encoding counts at the size the
/// sender spent on it.
fn received_cap_vectors() -> Vec<Vector> {
    let fields = PEER_FIELDS_MAX_BYTES;
    let inline = usize::try_from(MAX_INLINE_FILE_TOTAL).unwrap();
    let parts = MAX_PARTS_BYTES;
    vec![
        received_body(
            "body-fields-at-4096-received-bytes-are-kept",
            Kind::Boundary,
            fields_of(fields, false),
            fields_kept(true),
        ),
        received_body(
            "body-fields-one-byte-over-4096-received-bytes-are-dropped",
            Kind::Invalid,
            fields_of(fields + 1, false),
            fields_kept(false),
        ),
        received_body(
            "body-fields-at-4096-received-bytes-with-non-minimal-ints-are-kept",
            Kind::Boundary,
            fields_of(fields, true),
            fields_kept(true),
        ),
        received_body(
            "body-fields-one-byte-over-4096-received-bytes-with-non-minimal-ints-are-dropped",
            Kind::Invalid,
            fields_of(fields + 1, true),
            fields_kept(false),
        ),
        received_peer(
            "lxmf-peer-fields-at-4096-received-bytes-are-kept",
            Kind::Boundary,
            fields_of(fields, false),
            fields_kept(true),
        ),
        received_peer(
            "lxmf-peer-fields-one-byte-over-4096-received-bytes-are-dropped",
            Kind::Invalid,
            fields_of(fields + 1, false),
            fields_kept(false),
        ),
        received_peer(
            "lxmf-peer-fields-at-4096-received-bytes-with-non-minimal-ints-are-kept",
            Kind::Boundary,
            fields_of(fields, true),
            fields_kept(true),
        ),
        received_peer(
            "lxmf-peer-fields-one-byte-over-4096-received-bytes-with-non-minimal-ints-are-dropped",
            Kind::Invalid,
            fields_of(fields + 1, true),
            fields_kept(false),
        ),
        received_body(
            "body-data-part-at-4096-received-bytes-is-kept",
            Kind::Boundary,
            data_part_of(fields, false),
            parts_kept(1, 0),
        ),
        received_body(
            "body-data-part-one-byte-over-4096-received-bytes-is-dropped",
            Kind::Invalid,
            data_part_of(fields + 1, false),
            parts_kept(0, 1),
        ),
        received_body(
            "body-data-part-at-4096-received-bytes-with-non-minimal-ints-is-kept",
            Kind::Boundary,
            data_part_of(fields, true),
            parts_kept(1, 0),
        ),
        received_body(
            "body-data-part-one-byte-over-4096-received-bytes-with-non-minimal-ints-is-dropped",
            Kind::Invalid,
            data_part_of(fields + 1, true),
            parts_kept(0, 1),
        ),
        received_peer(
            "lxmf-peer-data-part-at-4096-received-bytes-is-kept",
            Kind::Boundary,
            data_part_of(fields, false),
            parts_kept(1, 0),
        ),
        received_peer(
            "lxmf-peer-data-part-one-byte-over-4096-received-bytes-is-dropped",
            Kind::Invalid,
            data_part_of(fields + 1, false),
            parts_kept(0, 1),
        ),
        received_peer(
            "lxmf-peer-data-part-at-4096-received-bytes-with-non-minimal-ints-is-kept",
            Kind::Boundary,
            data_part_of(fields, true),
            parts_kept(1, 0),
        ),
        received_peer(
            "lxmf-peer-data-part-one-byte-over-4096-received-bytes-with-non-minimal-ints-is-dropped",
            Kind::Invalid,
            data_part_of(fields + 1, true),
            parts_kept(0, 1),
        ),
        received_body(
            "body-inline-payloads-at-98304-are-kept",
            Kind::Boundary,
            inline_total_of(inline),
            parts_kept(2, 0),
        ),
        received_body(
            "body-inline-payloads-one-byte-over-98304-drop-the-overflowing-file",
            Kind::Invalid,
            inline_total_of(inline + 1),
            parts_kept(1, 1),
        ),
        received_body(
            "body-parts-array-with-bin32-inline-headers-at-106496-received-bytes-is-kept",
            Kind::Boundary,
            bin32_inline_parts_of(parts),
            parts_kept(3, 0),
        ),
        received_body(
            "body-parts-array-with-bin32-inline-headers-one-byte-over-106496-received-bytes-sheds-the-last-part",
            Kind::Invalid,
            bin32_inline_parts_of(parts + 1),
            parts_kept(2, 1),
        ),
        received_peer(
            "lxmf-peer-inline-payloads-at-98304-are-kept",
            Kind::Boundary,
            inline_total_of(inline),
            parts_kept(2, 0),
        ),
        received_peer(
            "lxmf-peer-inline-payloads-one-byte-over-98304-drop-the-overflowing-file",
            Kind::Invalid,
            inline_total_of(inline + 1),
            parts_kept(1, 1),
        ),
        received_peer(
            "lxmf-peer-parts-array-with-bin32-inline-headers-at-106496-received-bytes-is-kept",
            Kind::Boundary,
            bin32_inline_parts_of(parts),
            parts_kept(3, 0),
        ),
        received_peer(
            "lxmf-peer-parts-array-with-bin32-inline-headers-one-byte-over-106496-received-bytes-sheds-the-last-part",
            Kind::Invalid,
            bin32_inline_parts_of(parts + 1),
            parts_kept(2, 1),
        ),
        received_body(
            "body-parts-array-at-106496-received-bytes-is-kept",
            Kind::Boundary,
            parts_of(parts, false),
            parts_kept(7, 0),
        ),
        received_body(
            "body-parts-array-one-byte-over-106496-received-bytes-sheds-the-last-part",
            Kind::Invalid,
            parts_of(parts + 1, false),
            parts_kept(6, 1),
        ),
        received_body(
            "body-parts-array-at-106496-received-bytes-non-minimal-is-kept",
            Kind::Boundary,
            parts_of(parts, true),
            parts_kept(7, 0),
        ),
        received_body(
            "body-parts-array-one-byte-over-106496-received-bytes-non-minimal-sheds-the-last-part",
            Kind::Invalid,
            parts_of(parts + 1, true),
            parts_kept(6, 1),
        ),
        received_peer(
            "lxmf-peer-parts-array-at-106496-received-bytes-is-kept",
            Kind::Boundary,
            parts_of(parts, false),
            parts_kept(7, 0),
        ),
        received_peer(
            "lxmf-peer-parts-array-one-byte-over-106496-received-bytes-sheds-the-last-part",
            Kind::Invalid,
            parts_of(parts + 1, false),
            parts_kept(6, 1),
        ),
        received_peer(
            "lxmf-peer-parts-array-at-106496-received-bytes-non-minimal-is-kept",
            Kind::Boundary,
            parts_of(parts, true),
            parts_kept(7, 0),
        ),
        received_peer(
            "lxmf-peer-parts-array-one-byte-over-106496-received-bytes-non-minimal-sheds-the-last-part",
            Kind::Invalid,
            parts_of(parts + 1, true),
            parts_kept(6, 1),
        ),
    ]
}

// ---------------------------------------------------------------------------------------
// Disposition and thread
// ---------------------------------------------------------------------------------------

fn reply_value() -> Value {
    set(
        set(body_value(), "kind", Value::from("reply")),
        "in_reply_to",
        Value::from("q-1"),
    )
}

fn reply_body() -> PeerBody {
    PeerBody {
        kind: PeerKind::Reply,
        in_reply_to: Some("q-1".to_string()),
        disposition: Some(Disposition::Answered),
        ..body()
    }
}

/// A refused reply, the base for the `retry_after` rows.
fn refused_reply_value() -> Value {
    set(reply_value(), "disposition", Value::from("refused"))
}

fn refused_reply_body() -> PeerBody {
    PeerBody {
        disposition: Some(Disposition::Refused),
        ..reply_body()
    }
}

/// A `task` decodes on both routes only under `accept_tasks`, with its `in_reply_to`
/// dropped; without it the body is refused as an unknown kind, as in v1.
fn task_round_trips() -> Result<(), String> {
    let accepting = DecodeOptions { accept_tasks: true };
    let value = set(
        set(body_value(), "kind", Value::from("task")),
        "in_reply_to",
        Value::from("q-1"),
    );
    let bytes = packed(&value);
    let (decoded, _) = from_received_body_with(&ReceivedBody::received(&value, &bytes), accepting)?;
    same(
        "task where accepted",
        decoded,
        PeerBody {
            kind: PeerKind::Task,
            ..body()
        },
    )?;
    same(
        "task elsewhere",
        from_request_body(&value).map(|_| ()),
        Err("kind is missing or unknown"),
    )?;
    let out = outbound(PeerKind::Task, "build it");
    let emitted = to_request_body(&out, 1.5);
    same(
        "emitted kind",
        emitted.as_map().and_then(|entries| entries[1].1.as_str()),
        Some("task"),
    )?;
    let (read_back, _) = from_received_body_with(&ReceivedBody::from_value(&emitted), accepting)?;
    same(
        "emitted task read back",
        (read_back.kind, read_back.id, read_back.content),
        (PeerKind::Task, out.id, out.content),
    )?;
    let stored = peer_inbound(peer_fields(set(
        set(peer_data(), "kind", Value::from("task")),
        "in_reply_to",
        Value::from("q-1"),
    )));
    same(
        "stored task where accepted",
        decode_received_peer_lxmf_with(&stored, accepting).0,
        peer(PeerKind::Task, "m-1", None),
    )?;
    same(
        "stored task elsewhere",
        decode_peer_lxmf(&stored),
        peer_malformed("kind is missing or unknown"),
    )
}

/// A reply's worker-lifecycle disposition reads back as itself on both routes, and
/// carries no `retry_after`.
fn disposition_round_trips(name: &str, disposition: Disposition) -> Result<(), String> {
    same("wire name", disposition.wire_name(), name)?;
    same(
        "decoded",
        from_request_body(&set(
            set(reply_value(), "disposition", Value::from(name)),
            "retry_after",
            Value::from(60u32),
        )),
        Ok(PeerBody {
            disposition: Some(disposition),
            ..reply_body()
        }),
    )?;
    let mut out = OutboundPeer::new(PeerKind::Reply, "done", None, Some("q-1"), None)
        .map_err(|err| err.to_string())?;
    out.disposition = Some(disposition);
    same(
        "emitted and read back",
        from_request_body(&to_request_body(&out, 1.5)).map(|body| body.disposition),
        Ok(Some(disposition)),
    )?;
    let stored = peer_inbound(peer_fields(set(
        set(
            set(peer_data(), "kind", Value::from("reply")),
            "in_reply_to",
            Value::from("q-1"),
        ),
        "disposition",
        Value::from(name),
    )));
    let PeerLxmf::Peer(peer) = decode_peer_lxmf(&stored) else {
        return Err(format!("stored {name} reply is not a peer message"));
    };
    same("stored", peer.disposition, Some(disposition))
}

/// What `peer(PeerKind::Message, "m-1", None)` wraps, for struct-update rows.
fn lxmf_body() -> LxmfPeer {
    LxmfPeer {
        name_hash: ORIGIN,
        kind: PeerKind::Message,
        id: "m-1".to_string(),
        in_reply_to: None,
        title: Some("ping".to_string()),
        content: "hi".to_string(),
        content_lossy: false,
        fields: None,
        thread: None,
        disposition: None,
        retry_after: None,
        parts: Vec::new(),
        dropped_parts: 0,
    }
}

fn lxmf_reply() -> LxmfPeer {
    LxmfPeer {
        kind: PeerKind::Reply,
        in_reply_to: Some("q-1".to_string()),
        disposition: Some(Disposition::Answered),
        ..lxmf_body()
    }
}

fn lxmf(peer: LxmfPeer) -> PeerLxmf {
    PeerLxmf::Peer(Box::new(peer))
}

fn lxmf_refused_reply() -> LxmfPeer {
    LxmfPeer {
        disposition: Some(Disposition::Refused),
        ..lxmf_reply()
    }
}

fn peer_reply_data() -> Value {
    set(
        set(peer_data(), "kind", Value::from("reply")),
        "in_reply_to",
        Value::from("q-1"),
    )
}

fn peer_refused_reply_data() -> Value {
    set(peer_reply_data(), "disposition", Value::from("refused"))
}

/// A reply with every optional key set, for the key-order and sender-contract rows.
fn reply_with_every_key() -> OutboundPeer {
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
    .with_thread(Some("t-1".to_string()))
    .unwrap()
    .with_disposition(Disposition::Refused, Some(60))
}

/// An ask with every optional key set, the disposition and retry_after included that the
/// sender keeps off a non-reply.
fn ask_with_every_key() -> OutboundPeer {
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
    .with_thread(Some("t-1".to_string()))
    .unwrap()
    .with_disposition(Disposition::Refused, Some(60))
}

/// The keys of the LXMF custom data `peer_lxmf_message` emits for `message`, in order.
fn lxmf_data_keys(message: &OutboundPeer) -> Result<Vec<String>, String> {
    let stored = peer_lxmf_message(message, &OriginName(ORIGIN));
    let Some(Value::Map(fields)) = stored.fields else {
        return Err("the stored message has no fields".to_string());
    };
    let data = fields
        .iter()
        .find(|(key, _)| key.as_u64() == Some(u64::from(FIELD_CUSTOM_DATA)))
        .map(|(_, data)| data)
        .ok_or("the stored message has no custom data")?;
    Ok(keys_of(data).into_iter().map(str::to_string).collect())
}

/// Question `id` in thread `thread`, asked of `IDENTITY_A` at `DESTINATION_A`, still open.
fn question(id: &str, thread: &str) -> PendingRecord {
    PendingRecord {
        version: PENDING_RECORD_VERSION,
        id: id.to_string(),
        peer_destination: DESTINATION_A.to_string(),
        peer_identity: IDENTITY_A.to_string(),
        thread: thread.to_string(),
        question: "what time is it".to_string(),
        sent_at: "2027-01-15T05:13:20Z".into(),
        timeout_at: "2027-01-15T05:23:20Z".into(),
        state: PendingState::Open,
        reply: None,
        kind: CorrelationKind::Ask,
        profile: None,
        sent_by: SentBy::Human,
    }
}

/// A node slot with `q-1` open in thread `t-1`, asked of `IDENTITY_A`.
fn asked() -> Result<MeshSlot, String> {
    let slot = MeshSlot::default();
    slot.correlations()
        .open(question("q-1", "t-1"))
        .map_err(|err| err.to_string())?;
    Ok(slot)
}

/// A reply to `q-1` from `IDENTITY_A` carrying no thread, `id` its message id.
fn reply(id: &str, disposition: Disposition, retry_after: Option<u32>) -> PeerMessage {
    PeerMessage::new(RawPeerMessage {
        message_id: id.to_string(),
        in_reply_to: Some("q-1".to_string()),
        kind: PeerKind::Reply,
        disposition: Some(disposition),
        retry_after,
        ..raw(None, None, "the answer")
    })
}

/// Delivers `message` to `slot` and returns the one message that lands in its peer inbox.
fn delivered(slot: &MeshSlot, message: PeerMessage) -> Result<PeerMessage, String> {
    slot.deliver_peer(message);
    let (envelopes, dropped) = slot.peer_inbox().drain();
    same("inbox drops", dropped, 0)?;
    match envelopes.as_slice() {
        [envelope] => match &envelope.payload {
            EnvelopePayload::Peer(message) => Ok((**message).clone()),
            other => Err(format!("not a peer envelope: {other:?}")),
        },
        other => Err(format!("expected one envelope, found {}", other.len())),
    }
}

fn state_of(slot: &MeshSlot, id: &str) -> Option<PendingState> {
    slot.correlations().get(id).map(|entry| entry.record.state)
}

fn filed_answer(slot: &MeshSlot, id: &str) -> Option<PeerMessage> {
    slot.correlations()
        .get(id)
        .and_then(|entry| entry.record.reply)
}

/// The routing a downgraded reply is delivered with: kind, thread, disposition, retry_after.
fn routing_of(message: &PeerMessage) -> (PeerKind, Option<&str>, Option<Disposition>, Option<u32>) {
    (
        message.kind,
        message.thread.as_deref(),
        message.disposition,
        message.retry_after,
    )
}

fn disp_vectors() -> Vec<Vector> {
    vec![
        message(
            "body-thread-with-a-space-is-dropped",
            Kind::Invalid,
            set(body_value(), "thread", Value::from("has space")),
            accepted_body(body()),
        ),
        message(
            "body-thread-as-integer-is-dropped",
            Kind::Invalid,
            set(body_value(), "thread", Value::from(7)),
            accepted_body(body()),
        ),
        message(
            "body-thread-as-binary-is-dropped",
            Kind::Invalid,
            set(body_value(), "thread", Value::Binary(b"t-1".to_vec())),
            accepted_body(body()),
        ),
        message(
            "body-thread-empty-is-dropped",
            Kind::Invalid,
            set(body_value(), "thread", Value::from("")),
            accepted_body(body()),
        ),
        message(
            "body-thread-of-65-chars-is-dropped",
            Kind::Invalid,
            set(
                body_value(),
                "thread",
                Value::from(text(PEER_ID_MAX_CHARS + 1)),
            ),
            accepted_body(body()),
        ),
        message(
            "body-thread-of-64-chars-is-kept",
            Kind::Boundary,
            set(body_value(), "thread", Value::from(text(PEER_ID_MAX_CHARS))),
            accepted_body(PeerBody {
                thread: Some(text(PEER_ID_MAX_CHARS)),
                ..body()
            }),
        ),
        message(
            "body-thread-t-1-is-kept",
            Kind::Valid,
            set(body_value(), "thread", Value::from("t-1")),
            accepted_body(PeerBody {
                thread: Some("t-1".to_string()),
                ..body()
            }),
        ),
        message(
            "reply-without-disposition-is-read-as-answered",
            Kind::Valid,
            reply_value(),
            accepted_body(reply_body()),
        ),
        message(
            "disposition-unknown-word-is-read-as-answered",
            Kind::Invalid,
            set(reply_value(), "disposition", Value::from("shrugged")),
            accepted_body(reply_body()),
        ),
        message(
            "disposition-as-integer-is-read-as-answered",
            Kind::Invalid,
            set(reply_value(), "disposition", Value::from(3)),
            accepted_body(reply_body()),
        ),
        message(
            "disposition-capitalised-refused-is-read-as-answered",
            Kind::Invalid,
            set(reply_value(), "disposition", Value::from("Refused")),
            accepted_body(reply_body()),
        ),
        message(
            "disposition-answered-is-read",
            Kind::Valid,
            set(reply_value(), "disposition", Value::from("answered")),
            accepted_body(reply_body()),
        ),
        message(
            "disposition-escalated-is-read",
            Kind::Valid,
            set(reply_value(), "disposition", Value::from("escalated")),
            accepted_body(PeerBody {
                disposition: Some(Disposition::Escalated),
                ..reply_body()
            }),
        ),
        message(
            "disposition-refused-is-read",
            Kind::Valid,
            set(reply_value(), "disposition", Value::from("refused")),
            accepted_body(PeerBody {
                disposition: Some(Disposition::Refused),
                ..reply_body()
            }),
        ),
        message(
            "disposition-budget-exhausted-is-read",
            Kind::Valid,
            set(
                reply_value(),
                "disposition",
                Value::from("budget_exhausted"),
            ),
            accepted_body(PeerBody {
                disposition: Some(Disposition::BudgetExhausted),
                ..reply_body()
            }),
        ),
        row(
            "kind-task-round-trips-where-tasks-are-accepted-and-is-unknown-elsewhere",
            Kind::Valid,
            Case::Custom(task_round_trips),
        ),
        row(
            "disposition-accepted-round-trips",
            Kind::Valid,
            Case::Custom(|| disposition_round_trips("accepted", Disposition::Accepted)),
        ),
        row(
            "disposition-failed-round-trips",
            Kind::Valid,
            Case::Custom(|| disposition_round_trips("failed", Disposition::Failed)),
        ),
        message(
            "disposition-as-binary-is-read-as-answered",
            Kind::Invalid,
            set(
                reply_value(),
                "disposition",
                Value::Binary(b"escalated".to_vec()),
            ),
            accepted_body(reply_body()),
        ),
        message(
            "disposition-on-a-message-is-dropped",
            Kind::Invalid,
            set(body_value(), "disposition", Value::from("refused")),
            accepted_body(body()),
        ),
        message(
            "disposition-on-an-ask-is-dropped",
            Kind::Invalid,
            set(
                set(body_value(), "kind", Value::from("ask")),
                "disposition",
                Value::from("escalated"),
            ),
            accepted_body(PeerBody {
                kind: PeerKind::Ask,
                ..body()
            }),
        ),
        message(
            "disposition-on-a-bulletin-is-dropped",
            Kind::Invalid,
            set(
                set(body_value(), "kind", Value::from("bulletin")),
                "disposition",
                Value::from("budget_exhausted"),
            ),
            accepted_body(PeerBody {
                kind: PeerKind::Bulletin,
                ..body()
            }),
        ),
        message(
            "reply-retry-after-60-without-disposition-is-ignored",
            Kind::Invalid,
            set(reply_value(), "retry_after", Value::from(60u32)),
            accepted_body(reply_body()),
        ),
        message(
            "reply-retry-after-at-u32-max-without-disposition-is-ignored",
            Kind::Invalid,
            set(reply_value(), "retry_after", Value::from(u32::MAX)),
            accepted_body(reply_body()),
        ),
        message(
            "reply-retry-after-0-without-disposition-is-ignored",
            Kind::Invalid,
            set(reply_value(), "retry_after", Value::from(0u32)),
            accepted_body(reply_body()),
        ),
        message(
            "refused-reply-retry-after-60-is-kept",
            Kind::Valid,
            set(refused_reply_value(), "retry_after", Value::from(60u32)),
            accepted_body(PeerBody {
                retry_after: Some(60),
                ..refused_reply_body()
            }),
        ),
        message(
            "refused-reply-retry-after-at-u32-max-is-kept",
            Kind::Boundary,
            set(refused_reply_value(), "retry_after", Value::from(u32::MAX)),
            accepted_body(PeerBody {
                retry_after: Some(u32::MAX),
                ..refused_reply_body()
            }),
        ),
        message(
            "refused-reply-retry-after-0-is-kept",
            Kind::Boundary,
            set(refused_reply_value(), "retry_after", Value::from(0u32)),
            accepted_body(PeerBody {
                retry_after: Some(0),
                ..refused_reply_body()
            }),
        ),
        message(
            "budget-exhausted-reply-retry-after-60-is-kept",
            Kind::Valid,
            set(
                set(
                    reply_value(),
                    "disposition",
                    Value::from("budget_exhausted"),
                ),
                "retry_after",
                Value::from(60u32),
            ),
            accepted_body(PeerBody {
                disposition: Some(Disposition::BudgetExhausted),
                retry_after: Some(60),
                ..reply_body()
            }),
        ),
        message(
            "answered-reply-retry-after-60-is-ignored",
            Kind::Invalid,
            set(
                set(reply_value(), "disposition", Value::from("answered")),
                "retry_after",
                Value::from(60u32),
            ),
            accepted_body(reply_body()),
        ),
        message(
            "escalated-reply-retry-after-60-is-ignored",
            Kind::Invalid,
            set(
                set(reply_value(), "disposition", Value::from("escalated")),
                "retry_after",
                Value::from(60u32),
            ),
            accepted_body(PeerBody {
                disposition: Some(Disposition::Escalated),
                ..reply_body()
            }),
        ),
        message(
            "unknown-disposition-reply-retry-after-60-is-ignored",
            Kind::Invalid,
            set(
                set(reply_value(), "disposition", Value::from("shrugged")),
                "retry_after",
                Value::from(60u32),
            ),
            accepted_body(reply_body()),
        ),
        message(
            "reply-retry-after-one-over-u32-max-is-dropped",
            Kind::Invalid,
            set(
                refused_reply_value(),
                "retry_after",
                Value::from(u64::from(u32::MAX) + 1),
            ),
            accepted_body(refused_reply_body()),
        ),
        message(
            "reply-retry-after-as-string-is-dropped",
            Kind::Invalid,
            set(refused_reply_value(), "retry_after", Value::from("60")),
            accepted_body(refused_reply_body()),
        ),
        message(
            "reply-retry-after-negative-1-is-dropped",
            Kind::Invalid,
            set(refused_reply_value(), "retry_after", Value::from(-1)),
            accepted_body(refused_reply_body()),
        ),
        message(
            "reply-retry-after-as-float-is-dropped",
            Kind::Invalid,
            set(refused_reply_value(), "retry_after", Value::F64(60.0)),
            accepted_body(refused_reply_body()),
        ),
        message(
            "retry-after-on-a-message-is-dropped",
            Kind::Invalid,
            set(body_value(), "retry_after", Value::from(60u32)),
            accepted_body(body()),
        ),
        message(
            "retry-after-on-a-refused-ask-is-dropped",
            Kind::Invalid,
            set(
                set(
                    set(body_value(), "kind", Value::from("ask")),
                    "disposition",
                    Value::from("refused"),
                ),
                "retry_after",
                Value::from(60u32),
            ),
            accepted_body(PeerBody {
                kind: PeerKind::Ask,
                ..body()
            }),
        ),
        lxmf_peer(
            "lxmf-peer-thread-with-a-space-is-dropped",
            Kind::Invalid,
            peer_inbound(peer_fields(set(
                peer_data(),
                "thread",
                Value::from("has space"),
            ))),
            lxmf(lxmf_body()),
        ),
        lxmf_peer(
            "lxmf-peer-thread-as-integer-is-dropped",
            Kind::Invalid,
            peer_inbound(peer_fields(set(peer_data(), "thread", Value::from(7)))),
            lxmf(lxmf_body()),
        ),
        lxmf_peer(
            "lxmf-peer-thread-as-binary-is-dropped",
            Kind::Invalid,
            peer_inbound(peer_fields(set(
                peer_data(),
                "thread",
                Value::Binary(b"t-1".to_vec()),
            ))),
            lxmf(lxmf_body()),
        ),
        lxmf_peer(
            "lxmf-peer-thread-of-65-chars-is-dropped",
            Kind::Invalid,
            peer_inbound(peer_fields(set(
                peer_data(),
                "thread",
                Value::from(text(PEER_ID_MAX_CHARS + 1)),
            ))),
            lxmf(lxmf_body()),
        ),
        lxmf_peer(
            "lxmf-peer-thread-t-1-is-kept",
            Kind::Valid,
            peer_inbound(peer_fields(set(peer_data(), "thread", Value::from("t-1")))),
            lxmf(LxmfPeer {
                thread: Some("t-1".to_string()),
                ..lxmf_body()
            }),
        ),
        lxmf_peer(
            "lxmf-peer-reply-without-disposition-is-read-as-answered",
            Kind::Valid,
            peer_inbound(peer_fields(peer_reply_data())),
            lxmf(lxmf_reply()),
        ),
        lxmf_peer(
            "lxmf-peer-disposition-unknown-word-is-read-as-answered",
            Kind::Invalid,
            peer_inbound(peer_fields(set(
                peer_reply_data(),
                "disposition",
                Value::from("shrugged"),
            ))),
            lxmf(lxmf_reply()),
        ),
        lxmf_peer(
            "lxmf-peer-disposition-as-integer-is-read-as-answered",
            Kind::Invalid,
            peer_inbound(peer_fields(set(
                peer_reply_data(),
                "disposition",
                Value::from(3),
            ))),
            lxmf(lxmf_reply()),
        ),
        lxmf_peer(
            "lxmf-peer-disposition-as-binary-is-read-as-answered",
            Kind::Invalid,
            peer_inbound(peer_fields(set(
                peer_reply_data(),
                "disposition",
                Value::Binary(b"escalated".to_vec()),
            ))),
            lxmf(lxmf_reply()),
        ),
        lxmf_peer(
            "lxmf-peer-disposition-budget-exhausted-is-read",
            Kind::Valid,
            peer_inbound(peer_fields(set(
                peer_reply_data(),
                "disposition",
                Value::from("budget_exhausted"),
            ))),
            lxmf(LxmfPeer {
                disposition: Some(Disposition::BudgetExhausted),
                ..lxmf_reply()
            }),
        ),
        lxmf_peer(
            "lxmf-peer-disposition-on-a-message-is-dropped",
            Kind::Invalid,
            peer_inbound(peer_fields(set(
                peer_data(),
                "disposition",
                Value::from("refused"),
            ))),
            lxmf(lxmf_body()),
        ),
        lxmf_peer(
            "lxmf-peer-reply-retry-after-60-without-disposition-is-ignored",
            Kind::Invalid,
            peer_inbound(peer_fields(set(
                peer_reply_data(),
                "retry_after",
                Value::from(60u32),
            ))),
            lxmf(lxmf_reply()),
        ),
        lxmf_peer(
            "lxmf-peer-refused-reply-retry-after-60-is-kept",
            Kind::Valid,
            peer_inbound(peer_fields(set(
                peer_refused_reply_data(),
                "retry_after",
                Value::from(60u32),
            ))),
            lxmf(LxmfPeer {
                retry_after: Some(60),
                ..lxmf_refused_reply()
            }),
        ),
        lxmf_peer(
            "lxmf-peer-budget-exhausted-reply-retry-after-60-is-kept",
            Kind::Valid,
            peer_inbound(peer_fields(set(
                set(
                    peer_reply_data(),
                    "disposition",
                    Value::from("budget_exhausted"),
                ),
                "retry_after",
                Value::from(60u32),
            ))),
            lxmf(LxmfPeer {
                disposition: Some(Disposition::BudgetExhausted),
                retry_after: Some(60),
                ..lxmf_reply()
            }),
        ),
        lxmf_peer(
            "lxmf-peer-answered-reply-retry-after-60-is-ignored",
            Kind::Invalid,
            peer_inbound(peer_fields(set(
                set(peer_reply_data(), "disposition", Value::from("answered")),
                "retry_after",
                Value::from(60u32),
            ))),
            lxmf(lxmf_reply()),
        ),
        lxmf_peer(
            "lxmf-peer-escalated-reply-retry-after-60-is-ignored",
            Kind::Invalid,
            peer_inbound(peer_fields(set(
                set(peer_reply_data(), "disposition", Value::from("escalated")),
                "retry_after",
                Value::from(60u32),
            ))),
            lxmf(LxmfPeer {
                disposition: Some(Disposition::Escalated),
                ..lxmf_reply()
            }),
        ),
        lxmf_peer(
            "lxmf-peer-reply-retry-after-as-string-is-dropped",
            Kind::Invalid,
            peer_inbound(peer_fields(set(
                peer_refused_reply_data(),
                "retry_after",
                Value::from("60"),
            ))),
            lxmf(lxmf_refused_reply()),
        ),
        lxmf_peer(
            "lxmf-peer-retry-after-one-over-u32-max-is-dropped",
            Kind::Invalid,
            peer_inbound(peer_fields(set(
                peer_refused_reply_data(),
                "retry_after",
                Value::from(u64::from(u32::MAX) + 1),
            ))),
            lxmf(lxmf_refused_reply()),
        ),
        lxmf_peer(
            "lxmf-peer-retry-after-on-a-message-is-dropped",
            Kind::Invalid,
            peer_inbound(peer_fields(set(
                peer_data(),
                "retry_after",
                Value::from(60u32),
            ))),
            lxmf(lxmf_body()),
        ),
        row(
            "answered-reply-closes-the-question-and-is-filed",
            Kind::Valid,
            Case::Custom(|| {
                let slot = asked()?;
                let landed = delivered(&slot, reply("r-1", Disposition::Answered, None))?;
                same("delivered as a reply", landed.kind, PeerKind::Reply)?;
                same(
                    "the question is closed",
                    state_of(&slot, "q-1"),
                    Some(PendingState::Answered),
                )?;
                same(
                    "the reply is filed as its answer",
                    filed_answer(&slot, "q-1").map(|answer| answer.message_id),
                    Some("r-1".to_string()),
                )?;
                same(
                    "and collected from there",
                    slot.correlations()
                        .take_answer("q-1")
                        .map(|answer| answer.message_id),
                    Some("r-1".to_string()),
                )
            }),
        ),
        row(
            "escalated-reply-leaves-the-question-open-marked-escalated",
            Kind::Valid,
            Case::Custom(|| {
                let slot = asked()?;
                let landed = delivered(&slot, reply("r-1", Disposition::Escalated, None))?;
                same(
                    "delivered to the inbox as the escalated reply",
                    (landed.kind, landed.disposition),
                    (PeerKind::Reply, Some(Disposition::Escalated)),
                )?;
                same(
                    "the question stays open, marked escalated",
                    state_of(&slot, "q-1"),
                    Some(PendingState::Escalated),
                )?;
                ensure(
                    slot.correlations().is_open("q-1"),
                    "the question no longer awaits a reply",
                )?;
                same(
                    "nothing to collect yet",
                    slot.correlations().take_answer("q-1"),
                    None,
                )
            }),
        ),
        row(
            "second-escalation-is-downgraded-to-a-message",
            Kind::Invalid,
            Case::Custom(|| {
                let slot = asked()?;
                delivered(&slot, reply("r-1", Disposition::Escalated, None))?;
                let mut second = reply("r-2", Disposition::Escalated, Some(30));
                second.thread = Some("t-1".to_string());
                let landed = delivered(&slot, second)?;
                same(
                    "a second escalation is a message with thread, disposition and retry_after cleared",
                    routing_of(&landed),
                    (PeerKind::Message, None, None, None),
                )?;
                same(
                    "in_reply_to is kept",
                    landed.in_reply_to.as_deref(),
                    Some("q-1"),
                )?;
                same(
                    "the question stays escalated",
                    state_of(&slot, "q-1"),
                    Some(PendingState::Escalated),
                )?;
                for disposition in [
                    Disposition::Answered,
                    Disposition::Refused,
                    Disposition::BudgetExhausted,
                ] {
                    ensure(
                        slot.correlations()
                            .accepts_reply_from("q-1", IDENTITY_A, disposition),
                        format!("{disposition:?} from the asked identity would not close it"),
                    )?;
                }
                let landed = delivered(&slot, reply("r-3", Disposition::Answered, None))?;
                same(
                    "a later answer closes it",
                    (landed.kind, state_of(&slot, "q-1")),
                    (PeerKind::Reply, Some(PendingState::Answered)),
                )
            }),
        ),
        row(
            "refused-reply-closes-the-question-and-keeps-its-disposition",
            Kind::Valid,
            Case::Custom(|| {
                let slot = asked()?;
                let landed = delivered(&slot, reply("r-1", Disposition::Refused, Some(120)))?;
                same(
                    "delivered with its disposition",
                    routing_of(&landed),
                    (
                        PeerKind::Reply,
                        Some("t-1"),
                        Some(Disposition::Refused),
                        Some(120),
                    ),
                )?;
                same(
                    "closed",
                    state_of(&slot, "q-1"),
                    Some(PendingState::Answered),
                )?;
                same(
                    "filed with the disposition kept",
                    filed_answer(&slot, "q-1").and_then(|answer| answer.disposition),
                    Some(Disposition::Refused),
                )
            }),
        ),
        row(
            "budget-exhausted-reply-closes-the-question-and-keeps-retry-after",
            Kind::Valid,
            Case::Custom(|| {
                let slot = asked()?;
                let landed = delivered(
                    &slot,
                    reply("r-1", Disposition::BudgetExhausted, Some(3_600)),
                )?;
                same(
                    "delivered with its retry_after",
                    routing_of(&landed),
                    (
                        PeerKind::Reply,
                        Some("t-1"),
                        Some(Disposition::BudgetExhausted),
                        Some(3_600),
                    ),
                )?;
                same(
                    "closed",
                    state_of(&slot, "q-1"),
                    Some(PendingState::Answered),
                )?;
                same(
                    "filed with retry_after kept",
                    filed_answer(&slot, "q-1").and_then(|answer| answer.retry_after),
                    Some(3_600),
                )
            }),
        ),
        row(
            "encoded-ask-with-every-key-omits-disposition-and-retry-after",
            Kind::Valid,
            Case::MessageBodyEncode {
                message: ask_with_every_key(),
                timestamp: 1.5,
                expect_keys: vec![
                    "v", "kind", "id", "thread", "title", "content", "fields", "parts", "ts",
                ],
            },
        ),
        row(
            "retry-after-never-goes-out-without-a-disposition",
            Kind::Valid,
            Case::Custom(|| {
                same(
                    "a reply carries both, in order, on the LXMF route",
                    lxmf_data_keys(&reply_with_every_key())?,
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
                    .map(str::to_string)
                    .to_vec(),
                )?;
                same(
                    "an ask carries neither on the LXMF route",
                    lxmf_data_keys(&ask_with_every_key())?,
                    ["kind", "id", "thread", "name_hash", "fields", "parts"]
                        .map(str::to_string)
                        .to_vec(),
                )?;
                let bare = OutboundPeer::new(PeerKind::Reply, "a", None, Some("q-1"), None)
                    .map_err(|err| err.to_string())?;
                let mut without_disposition = bare.clone();
                without_disposition.retry_after = Some(60);
                same(
                    "retry_after never goes out without a disposition",
                    keys_of(&to_request_body(&without_disposition, 1.5)),
                    vec!["v", "kind", "id", "in_reply_to", "content", "ts"],
                )?;
                same(
                    "a disposition goes out alone when there is no retry_after",
                    keys_of(&to_request_body(
                        &bare.with_disposition(Disposition::Escalated, None),
                        1.5,
                    )),
                    vec![
                        "v",
                        "kind",
                        "id",
                        "in_reply_to",
                        "content",
                        "disposition",
                        "ts",
                    ],
                )
            }),
        ),
        row(
            "capacity-refusal-reply-carries-disposition-retry-after-and-fields",
            Kind::Valid,
            Case::Custom(|| {
                for reason in RefusalReason::ALL.into_iter().filter(|reason| {
                    !matches!(
                        reason,
                        RefusalReason::NoProfile | RefusalReason::InvalidParams
                    )
                }) {
                    let refusal = PeerRefusal::capacity(reason);
                    let out = refusal_reply("q-1", Some("t-1"), &refusal)
                        .map_err(|err| err.to_string())?;
                    let expected = match reason {
                        RefusalReason::LoopGuard => Disposition::Refused,
                        _ => Disposition::BudgetExhausted,
                    };
                    let name = reason.as_str();
                    same(
                        &format!("{name}: disposition"),
                        out.disposition,
                        Some(expected),
                    )?;
                    same(
                        &format!("{name}: retry_after is retry_after_secs"),
                        out.retry_after.map(u64::from),
                        Some(refusal.retry_after_secs()),
                    )?;
                    same(
                        &format!("{name}: fields repeat the typed refusal"),
                        out.fields,
                        Some(refusal.fields()),
                    )?;
                    same(
                        &format!("{name}: a reply in the question's thread"),
                        (out.kind, out.in_reply_to.as_deref(), out.thread.as_deref()),
                        (PeerKind::Reply, Some("q-1"), Some("t-1")),
                    )?;
                }
                let rooted = refusal_reply(
                    "q-1",
                    None,
                    &PeerRefusal::capacity(RefusalReason::EnvoyBusy),
                )
                .map_err(|err| err.to_string())?;
                same(
                    "without a thread the question is the root",
                    rooted.thread.as_deref(),
                    Some("q-1"),
                )
            }),
        ),
        row(
            "profile-and-parameter-refusal-reply-carries-no-retry-after",
            Kind::Valid,
            Case::Custom(|| {
                for reason in [RefusalReason::NoProfile, RefusalReason::InvalidParams] {
                    let out = refusal_reply("q-1", Some("t-1"), &PeerRefusal::capacity(reason))
                        .map_err(|err| err.to_string())?;
                    let name = reason.as_str();
                    same(
                        &format!("{name}: disposition"),
                        out.disposition,
                        Some(Disposition::Refused),
                    )?;
                    same(&format!("{name}: no retry_after"), out.retry_after, None)?;
                    same(
                        &format!("{name}: fields name the refusal and no wait"),
                        out.fields,
                        Some(serde_json::json!({ "refusal": name })),
                    )?;
                    same(
                        &format!("{name}: a reply in the question's thread"),
                        (out.kind, out.in_reply_to.as_deref(), out.thread.as_deref()),
                        (PeerKind::Reply, Some("q-1"), Some("t-1")),
                    )?;
                }
                Ok(())
            }),
        ),
        row(
            "refused-closes-an-escalated-question-for-good",
            Kind::Valid,
            Case::Custom(|| {
                let slot = asked()?;
                delivered(&slot, reply("r-1", Disposition::Escalated, None))?;
                delivered(&slot, reply("r-2", Disposition::Refused, None))?;
                same(
                    "refused closes the escalated question",
                    state_of(&slot, "q-1"),
                    Some(PendingState::Answered),
                )?;
                let late = delivered(&slot, reply("r-3", Disposition::Answered, None))?;
                same(
                    "the human's later answer is an ordinary message",
                    routing_of(&late),
                    (PeerKind::Message, None, None, None),
                )?;
                same(
                    "the filed answer is still the refusal",
                    filed_answer(&slot, "q-1").map(|answer| answer.message_id),
                    Some("r-2".to_string()),
                )
            }),
        ),
        row(
            "escalated-question-collects-nothing-until-answered",
            Kind::Valid,
            Case::Custom(|| {
                let slot = asked()?;
                delivered(&slot, reply("r-1", Disposition::Escalated, None))?;
                ensure(
                    slot.correlations().is_open("q-1"),
                    "an escalated reply closed the question",
                )?;
                same(
                    "nothing collected on it",
                    slot.correlations().take_answer("q-1"),
                    None,
                )?;
                delivered(&slot, reply("r-2", Disposition::Answered, None))?;
                ensure(
                    !slot.correlations().is_open("q-1"),
                    "the answer did not close the question",
                )
            }),
        ),
        row(
            "message-without-a-thread-is-its-own-thread",
            Kind::Valid,
            Case::Custom(|| {
                let root = PeerMessage::new(raw(None, None, "hi"));
                same(
                    "a message without a thread is its own",
                    root.thread(),
                    "m-1",
                )?;
                same("and carries none", root.thread.clone(), None)?;
                let threaded = PeerMessage::new(RawPeerMessage {
                    thread: Some("t-1".to_string()),
                    ..raw(None, None, "hi")
                });
                same("with one it is in that thread", threaded.thread(), "t-1")?;
                same(
                    "a wire body without thread reads none",
                    from_request_body(&body_value())?.thread,
                    None,
                )
            }),
        ),
        row(
            "encoded-message-with-a-thread-places-it-after-id",
            Kind::Valid,
            Case::MessageBodyEncode {
                message: outbound(PeerKind::Message, "hi")
                    .with_thread(Some("t-1".to_string()))
                    .unwrap(),
                timestamp: 1.5,
                expect_keys: vec!["v", "kind", "id", "thread", "content", "ts"],
            },
        ),
        row(
            "encoded-ask-without-a-thread-omits-the-key",
            Kind::Valid,
            Case::MessageBodyEncode {
                message: outbound(PeerKind::Ask, "q").with_thread(None).unwrap(),
                timestamp: 1.5,
                expect_keys: vec!["v", "kind", "id", "content", "ts"],
            },
        ),
        row(
            "outbound-thread-is-kept-at-the-id-cap-refused-over",
            Kind::Boundary,
            Case::Custom(|| {
                let threaded = |thread: &str| {
                    outbound(PeerKind::Message, "hi")
                        .with_thread(Some(thread.to_string()))
                        .map(|out| out.thread)
                };
                same(
                    "a thread at the id cap",
                    threaded(&text(PEER_ID_MAX_CHARS)),
                    Ok(Some(text(PEER_ID_MAX_CHARS))),
                )?;
                let not_an_id = Err(SendError::InvalidFields("thread is not a message id"));
                same(
                    "one over",
                    threaded(&text(PEER_ID_MAX_CHARS + 1)),
                    not_an_id.clone(),
                )?;
                same("outside the alphabet", threaded("has space"), not_an_id)
            }),
        ),
        row(
            "reply-inherits-the-thread-of-its-parent",
            Kind::Valid,
            Case::Custom(|| {
                let slot = asked()?;
                let reply_to = |id: &str| {
                    OutboundPeer::new(PeerKind::Reply, "a", None, Some(id), None)
                        .map_err(|err| err.to_string())
                };
                let inherited = slot
                    .inherit_reply_thread(reply_to("q-1")?)
                    .map_err(|err| err.to_string())?;
                same(
                    "a reply to a question of ours takes its thread",
                    inherited.thread.as_deref(),
                    Some("t-1"),
                )?;
                let unknown = slot
                    .inherit_reply_thread(reply_to("q-9")?)
                    .map_err(|err| err.to_string())?;
                same(
                    "to a message we do not know it omits thread",
                    unknown.thread,
                    None,
                )?;
                let named = slot
                    .inherit_reply_thread(
                        reply_to("q-1")?
                            .with_thread(Some("t-own".to_string()))
                            .map_err(|err| err.to_string())?,
                    )
                    .map_err(|err| err.to_string())?;
                same(
                    "a thread already named is kept",
                    named.thread.as_deref(),
                    Some("t-own"),
                )?;
                let root = slot
                    .inherit_reply_thread(outbound(PeerKind::Message, "hi"))
                    .map_err(|err| err.to_string())?;
                same(
                    "a message that answers nothing keeps none",
                    root.thread,
                    None,
                )
            }),
        ),
        row(
            "delivered-answer-is-placed-in-the-question-thread",
            Kind::Valid,
            Case::Custom(|| {
                let slot = asked()?;
                let answer = reply("r-1", Disposition::Answered, None);
                same("the reply carries no thread", answer.thread.clone(), None)?;
                let landed = delivered(&slot, answer)?;
                same(
                    "the delivered copy is in the question's thread",
                    landed.thread.as_deref(),
                    Some("t-1"),
                )?;
                same(
                    "so is the filed answer",
                    filed_answer(&slot, "q-1").and_then(|answer| answer.thread),
                    Some("t-1".to_string()),
                )
            }),
        ),
        row(
            "escalated-reply-and-later-answer-share-the-question-thread",
            Kind::Valid,
            Case::Custom(|| {
                let slot = asked()?;
                let escalated = delivered(&slot, reply("r-1", Disposition::Escalated, None))?;
                same(
                    "the escalated copy is in the question's thread",
                    escalated.thread.as_deref(),
                    Some("t-1"),
                )?;
                ensure(
                    slot.correlations().is_open("q-1"),
                    "an escalated reply closed the question",
                )?;
                let answered = delivered(&slot, reply("r-2", Disposition::Answered, None))?;
                same(
                    "the answer that follows shares that thread",
                    answered.thread.as_deref(),
                    Some("t-1"),
                )?;
                same(
                    "so does the filed answer",
                    filed_answer(&slot, "q-1").and_then(|answer| answer.thread),
                    Some("t-1".to_string()),
                )?;
                ensure(
                    !slot.correlations().is_open("q-1"),
                    "the answer did not close the question",
                )
            }),
        ),
        row(
            "escalated-reply-to-a-root-question-inherits-its-id-thread",
            Kind::Boundary,
            Case::Custom(|| {
                let slot = MeshSlot::default();
                slot.correlations()
                    .open(question("q-1", "q-1"))
                    .map_err(|err| err.to_string())?;
                let landed = delivered(&slot, reply("r-1", Disposition::Escalated, None))?;
                same(
                    "a root question's thread is its id, inherited by the escalated reply too",
                    landed.thread.as_deref(),
                    Some("q-1"),
                )
            }),
        ),
        row(
            "reply-from-another-identity-is-downgraded-to-a-message",
            Kind::Invalid,
            Case::Custom(|| {
                let slot = asked()?;
                let mut forged = reply("r-1", Disposition::Refused, Some(30));
                forged.source_identity = IDENTITY_B.to_string();
                forged.thread = Some("t-forged".to_string());
                let landed = delivered(&slot, forged)?;
                same(
                    "from another identity it is a message with nothing inherited or kept",
                    routing_of(&landed),
                    (PeerKind::Message, None, None, None),
                )?;
                same(
                    "in_reply_to is kept",
                    landed.in_reply_to.as_deref(),
                    Some("q-1"),
                )?;
                same(
                    "the question stays open",
                    state_of(&slot, "q-1"),
                    Some(PendingState::Open),
                )?;
                ensure(
                    !slot.correlations().accepts_reply_from(
                        "q-1",
                        IDENTITY_B,
                        Disposition::Answered,
                    ),
                    "another identity's reply would be accepted",
                )?;
                ensure(
                    slot.correlations().accepts_reply_from(
                        "q-1",
                        IDENTITY_A,
                        Disposition::Answered,
                    ),
                    "the asked identity's reply would not be accepted",
                )
            }),
        ),
        row(
            "reply-matching-no-open-question-is-downgraded-to-a-message",
            Kind::Invalid,
            Case::Custom(|| {
                let slot = asked()?;
                let mut stray = reply("r-1", Disposition::Answered, None);
                stray.in_reply_to = Some("q-9".to_string());
                stray.thread = Some("t-9".to_string());
                let landed = delivered(&slot, stray)?;
                same(
                    "matching no open question it is a message",
                    routing_of(&landed),
                    (PeerKind::Message, None, None, None),
                )?;
                same(
                    "the open question is untouched",
                    state_of(&slot, "q-1"),
                    Some(PendingState::Open),
                )
            }),
        ),
    ]
}

// ---------------------------------------------------------------------------------------
// The sender's envelope and the pure fetch stages
// ---------------------------------------------------------------------------------------

/// A signed message and the envelope `prepare_envelope` builds for it at a cost every mine
/// reaches in a handful of nonces.
struct Prepared {
    envelope: Vec<u8>,
    transient_id: [u8; 32],
    stamp_value: u32,
    recipient_delivery: AddressHash,
}

fn prepared(fields: Option<Value>) -> Result<Prepared, String> {
    let sender = LxmfIdentity::new_from_rand(OsRng);
    let recipient = PrivateIdentity::new_from_rand(OsRng);
    let node = propagation_node(1, 256);
    let message = OutboundMessage {
        title: Some(b"hello".to_vec()),
        content: b"hi".to_vec(),
        fields,
    };
    let envelope = block_on(prepare_envelope(
        &sender,
        recipient.as_identity(),
        &node,
        &message,
        CancellationToken::new(),
    ))
    .map_err(|err| err.to_string())?;
    Ok(Prepared {
        envelope: envelope.envelope,
        transient_id: envelope.transient_id,
        stamp_value: envelope.stamp_value,
        recipient_delivery: lxmf_delivery_hash(recipient.as_identity()),
    })
}

fn envelope_elements(envelope: &[u8]) -> Result<Vec<Value>, String> {
    match unpacked(envelope) {
        Value::Array(elements) => Ok(elements),
        other => Err(format!("the envelope is not an array: {other}")),
    }
}

fn signed(fields: Option<Value>, title: Option<&[u8]>) -> Result<WireMessage, PropagationError> {
    let sender = LxmfIdentity::new_from_rand(OsRng);
    let recipient = PrivateIdentity::new_from_rand(OsRng);
    build_signed_message(
        &sender,
        &lxmf_delivery_hash(recipient.as_identity()),
        &OutboundMessage {
            title: title.map(<[u8]>::to_vec),
            content: b"hi".to_vec(),
            fields,
        },
        1_700_000_000.0,
    )
}

fn prop_vectors() -> Vec<Vector> {
    vec![
        row(
            "transient-is-addressed-to-the-recipient-delivery-hash",
            Kind::Valid,
            Case::Custom(|| {
                let prepared = prepared(None)?;
                let elements = envelope_elements(&prepared.envelope)?;
                let Some(Value::Array(transients)) = elements.get(1) else {
                    return Err("no transient array".to_string());
                };
                let Some(Value::Binary(transient)) = transients.first() else {
                    return Err("no transient".to_string());
                };
                same(
                    "the transient is addressed to the recipient's delivery hash",
                    &transient[..16],
                    prepared.recipient_delivery.as_slice(),
                )
            }),
        ),
        row(
            "payload-packs-as-timestamp-title-content-fields",
            Kind::Valid,
            Case::Custom(|| {
                let wire = signed(None, None).map_err(|err| err.to_string())?;
                let payload = wire
                    .payload
                    .to_msgpack_without_stamp()
                    .map_err(|err| err.to_string())?;
                let mut expected = vec![0x94, 0xcb];
                expected.extend_from_slice(&1_700_000_000.0f64.to_be_bytes());
                expected.extend_from_slice(&[0xc4, 0x00, 0xc4, 0x02, b'h', b'i', 0x80]);
                same(
                    "[timestamp, title or empty, content, fields or empty map]",
                    payload,
                    expected,
                )
            }),
        ),
        row(
            "payload-fills-empty-title-and-fields-and-keeps-those-given",
            Kind::Valid,
            Case::Custom(|| {
                let wire = signed(None, None).map_err(|err| err.to_string())?;
                same("no stamp", wire.payload.stamp.is_none(), true)?;
                same(
                    "empty title",
                    wire.payload.title.as_deref().map(|bytes| bytes.to_vec()),
                    Some(Vec::new()),
                )?;
                same(
                    "content",
                    wire.payload.content.as_deref().map(|bytes| bytes.to_vec()),
                    Some(b"hi".to_vec()),
                )?;
                same(
                    "empty fields map",
                    wire.payload.fields.clone(),
                    Some(Value::Map(vec![])),
                )?;
                same("timestamp", wire.payload.timestamp, 1_700_000_000.0)?;
                let elements = envelope_elements(
                    &wire
                        .payload
                        .to_msgpack_without_stamp()
                        .map_err(|err| err.to_string())?,
                )?;
                same("four elements, no stamp", elements.len(), 4)?;
                same(
                    "timestamp is an f64",
                    matches!(elements[0], Value::F64(_)),
                    true,
                )?;
                let titled = signed(
                    Some(Value::Map(vec![(Value::from(1), Value::from("x"))])),
                    Some(b"t"),
                )
                .map_err(|err| err.to_string())?;
                same(
                    "title kept",
                    titled.payload.title.as_deref().map(|bytes| bytes.to_vec()),
                    Some(b"t".to_vec()),
                )?;
                same(
                    "fields kept",
                    titled.payload.fields,
                    Some(Value::Map(vec![(Value::from(1), Value::from("x"))])),
                )
            }),
        ),
        row(
            "fields-not-a-map-are-refused-as-an-encode-error",
            Kind::Invalid,
            Case::Custom(|| {
                for (what, fields) in [
                    ("an integer", Value::from(7)),
                    ("a string", Value::from("fields")),
                    ("an array", Value::Array(vec![])),
                    ("nil", Value::Nil),
                    ("binary", Value::Binary(vec![0x80])),
                ] {
                    match signed(Some(fields), None) {
                        Err(PropagationError::Encode(_)) => {}
                        Err(other) => {
                            return Err(format!("{what}: refused as {other:?}, not Encode"));
                        }
                        Ok(_) => return Err(format!("{what} was encoded as fields")),
                    }
                }
                Ok(())
            }),
        ),
        row(
            "fields-as-an-empty-map-are-encoded",
            Kind::Valid,
            Case::Custom(|| {
                let wire = signed(Some(Value::Map(vec![])), None).map_err(|err| err.to_string())?;
                same(
                    "a map is encoded",
                    wire.payload.fields,
                    Some(Value::Map(vec![])),
                )
            }),
        ),
        row(
            "signed-message-verifies-for-the-sender-and-not-a-stranger",
            Kind::Valid,
            Case::Custom(|| {
                let sender = LxmfIdentity::new_from_rand(OsRng);
                let stranger = LxmfIdentity::new_from_rand(OsRng);
                let recipient = PrivateIdentity::new_from_rand(OsRng);
                let wire = build_signed_message(
                    &sender,
                    &lxmf_delivery_hash(recipient.as_identity()),
                    &OutboundMessage {
                        title: None,
                        content: b"hi".to_vec(),
                        fields: None,
                    },
                    1_700_000_000.0,
                )
                .map_err(|err| err.to_string())?;
                let unpacked = WireMessage::unpack(&wire.pack().map_err(|err| err.to_string())?)
                    .map_err(|err| err.to_string())?;
                same(
                    "verifies for the sender",
                    unpacked.verify(sender.as_identity()).ok(),
                    Some(true),
                )?;
                same(
                    "not for a stranger",
                    unpacked.verify(stranger.as_identity()).ok(),
                    Some(false),
                )
            }),
        ),
        row(
            "lxmf-data-leads-with-the-destination-then-ciphertext",
            Kind::Valid,
            Case::Custom(|| {
                let prepared = prepared(None)?;
                let elements = envelope_elements(&prepared.envelope)?;
                let Some(Value::Array(transients)) = elements.get(1) else {
                    return Err("no transient array".to_string());
                };
                let Some(Value::Binary(element)) = transients.first() else {
                    return Err("no transient".to_string());
                };
                let lxmf_data = &element[..element.len() - PROPAGATION_STAMP_SIZE];
                same(
                    "destination(16) leads",
                    &lxmf_data[..16],
                    prepared.recipient_delivery.as_slice(),
                )?;
                ensure(
                    lxmf_data.len() > 16 + 32,
                    "nothing encrypted follows the destination",
                )?;
                same(
                    "H(lxmf_data) is the transient id",
                    Sha256::digest(lxmf_data).to_vec(),
                    prepared.transient_id.to_vec(),
                )
            }),
        ),
        row(
            "transient-id-is-the-32-byte-sha256-of-lxmf-data",
            Kind::Valid,
            Case::Custom(|| {
                let prepared = prepared(None)?;
                same("transient id length", prepared.transient_id.len(), 32)?;
                let elements = envelope_elements(&prepared.envelope)?;
                let Some(Value::Array(transients)) = elements.get(1) else {
                    return Err("no transient array".to_string());
                };
                let Some(Value::Binary(element)) = transients.first() else {
                    return Err("no transient".to_string());
                };
                let lxmf_data = &element[..element.len() - PROPAGATION_STAMP_SIZE];
                same(
                    "H(lxmf_data)",
                    Sha256::digest(lxmf_data).to_vec(),
                    prepared.transient_id.to_vec(),
                )
            }),
        ),
        row(
            "envelope-leads-with-a-unix-seconds-f64-timestamp",
            Kind::Valid,
            Case::Custom(|| {
                let prepared = prepared(None)?;
                let elements = envelope_elements(&prepared.envelope)?;
                match elements.first() {
                    Some(Value::F64(timestamp)) => ensure(
                        timestamp.is_finite() && *timestamp > 1_700_000_000.0,
                        format!("timestamp {timestamp} is not Unix seconds"),
                    ),
                    other => Err(format!("[0] is {other:?}, not an f64")),
                }
            }),
        ),
        row(
            "transient-list-holds-one-bin-of-lxmf-data-then-stamp",
            Kind::Valid,
            Case::Custom(|| {
                let prepared = prepared(None)?;
                let elements = envelope_elements(&prepared.envelope)?;
                let Some(Value::Array(transients)) = elements.get(1) else {
                    return Err(format!("[1] is {:?}, not an array", elements.get(1)));
                };
                same("exactly one element", transients.len(), 1)?;
                let Value::Binary(element) = &transients[0] else {
                    return Err(format!("[1][0] is {}, not a bin", transients[0]));
                };
                let (lxmf_data, stamp) = element.split_at(element.len() - PROPAGATION_STAMP_SIZE);
                same("stamp length", stamp.len(), 32)?;
                same(
                    "transient precedes the stamp",
                    Sha256::digest(lxmf_data).to_vec(),
                    prepared.transient_id.to_vec(),
                )?;
                same(
                    "the stamp validates at the node's cost",
                    validate_propagation_stamp(element, 1),
                    Some(prepared.stamp_value),
                )
            }),
        ),
        row(
            "envelope-is-a-two-element-array-with-nothing-after-it",
            Kind::Valid,
            Case::Custom(|| {
                let prepared = prepared(None)?;
                let elements = envelope_elements(&prepared.envelope)?;
                same("exactly two elements", elements.len(), 2)?;
                let (mut cursor, len) = (
                    Cursor::new(prepared.envelope.as_slice()),
                    prepared.envelope.len(),
                );
                rmpv::decode::read_value(&mut cursor).map_err(|err| err.to_string())?;
                same("nothing follows the array", cursor.position(), len as u64)
            }),
        ),
        row(
            "stamp-cost-above-the-cap-is-refused-before-mining",
            Kind::Invalid,
            Case::Custom(|| {
                let sender = LxmfIdentity::new_from_rand(OsRng);
                let recipient = PrivateIdentity::new_from_rand(OsRng);
                let message = OutboundMessage {
                    title: None,
                    content: b"hi".to_vec(),
                    fields: None,
                };
                let outcome = block_on(prepare_envelope(
                    &sender,
                    recipient.as_identity(),
                    &propagation_node(MAX_ACCEPTED_STAMP_COST + 1, 256),
                    &message,
                    CancellationToken::new(),
                ))
                .map(|prepared| prepared.stamp_value);
                same(
                    "refused before mining",
                    outcome,
                    Err(PropagationError::StampCostAboveCeiling { cost: 27, max: 26 }),
                )
            }),
        ),
        row(
            "envelope-over-the-node-transfer-limit-is-refused-as-oversize",
            Kind::Invalid,
            Case::Custom(|| {
                let sender = LxmfIdentity::new_from_rand(OsRng);
                let recipient = PrivateIdentity::new_from_rand(OsRng);
                let message = OutboundMessage {
                    title: None,
                    content: b"hi".to_vec(),
                    fields: None,
                };
                let outcome = block_on(prepare_envelope(
                    &sender,
                    recipient.as_identity(),
                    &propagation_node(1, 0),
                    &message,
                    CancellationToken::new(),
                ))
                .map(|prepared| prepared.stamp_value);
                match outcome {
                    Err(PropagationError::Oversize { len, max }) => {
                        same("max is per_transfer_limit_kb * 1000", max, 0)?;
                        ensure(len > 0, "the envelope has no length")
                    }
                    other => Err(format!("{other:?}, expected Oversize")),
                }
            }),
        ),
        row(
            "fetched-message-at-the-floor-and-ceiling-is-in-bounds",
            Kind::Boundary,
            Case::Custom(|| {
                same("MIN_FETCHED_MESSAGE_BYTES", MIN_FETCHED_MESSAGE_BYTES, 112)?;
                same(
                    "MAX_FETCHED_MESSAGE_BYTES",
                    MAX_FETCHED_MESSAGE_BYTES,
                    131_072,
                )?;
                same(
                    "at the floor",
                    check_bounds(&[0; MIN_FETCHED_MESSAGE_BYTES]),
                    Ok(()),
                )?;
                same(
                    "at the ceiling",
                    check_bounds(&vec![0; MAX_FETCHED_MESSAGE_BYTES]),
                    Ok(()),
                )
            }),
        ),
        row(
            "fetched-message-outside-the-size-bounds-is-discarded",
            Kind::Invalid,
            Case::Custom(|| {
                same(
                    "one under",
                    check_bounds(&[0; MIN_FETCHED_MESSAGE_BYTES - 1]),
                    Err(Discard::Undersize { len: 111 }),
                )?;
                same(
                    "empty",
                    check_bounds(&[]),
                    Err(Discard::Undersize { len: 0 }),
                )?;
                same(
                    "one over",
                    check_bounds(&vec![0; MAX_FETCHED_MESSAGE_BYTES + 1]),
                    Err(Discard::Oversize { len: 131_073 }),
                )
            }),
        ),
    ]
}

fn vectors() -> Vec<Vector> {
    [
        dest_vectors(),
        announce_vectors(),
        pn_vectors(),
        canon_vectors(),
        ext_vectors(),
        code_vectors(),
        time_vectors(),
        knock_vectors(),
        status_vectors(),
        message_vectors(),
        part_vectors(),
        received_cap_vectors(),
        disp_vectors(),
        prop_vectors(),
    ]
    .into_iter()
    .flatten()
    .collect()
}

// ---------------------------------------------------------------------------------------
// Tests: one per family
// ---------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn run_family(family: &str) {
        let mut ran = 0;
        let mut failures = Vec::new();
        for vector in vectors()
            .iter()
            .filter(|vector| vector.case.family() == family)
        {
            ran += 1;
            let tag = format!("{} [{family}, {:?}]", vector.name, vector.kind);
            match (run(&vector.case), vector.known_divergence) {
                (Ok(()), None) => {}
                (Err(detail), None) => failures.push(format!("{tag}: {detail}")),
                (Err(detail), Some(note)) => {
                    println!("{tag}: known divergence, not asserted: {note}; observed: {detail}");
                }
                (Ok(()), Some(note)) => failures.push(format!(
                    "{tag}: flagged as a known divergence but passes; drop the flag ({note})"
                )),
            }
        }
        assert!(ran > 0, "no {family} vectors");
        assert!(
            failures.is_empty(),
            "{} of {ran} {family} vectors failed:\n{}",
            failures.len(),
            failures.join("\n")
        );
    }

    #[test]
    fn announce_vectors_decode_as_the_announce_table_mandates() {
        run_family("Announce");
    }

    #[test]
    fn announce_encode_vectors_refuse_what_a_sender_must_not_emit() {
        run_family("AnnounceEncode");
    }

    #[test]
    fn announce_policy_vectors_withhold_the_display_name_as_the_policy_mandates() {
        run_family("AnnouncePolicy");
    }

    #[test]
    fn propagation_node_announce_vectors_file_or_refuse_as_the_pn_table_mandates() {
        run_family("PnAnnounce");
    }

    #[test]
    fn card_vectors_decode_as_the_card_table_mandates() {
        run_family("Card");
    }

    #[test]
    fn card_encode_vectors_pin_the_emission_order() {
        run_family("CardEncode");
    }

    #[test]
    fn message_body_vectors_decode_as_the_body_table_mandates() {
        run_family("MessageBody");
    }

    #[test]
    fn message_body_encode_vectors_pin_the_emission_order() {
        run_family("MessageBodyEncode");
    }

    #[test]
    fn outbound_vectors_mint_clean_and_refuse_as_the_sender_rules_mandate() {
        run_family("Outbound");
    }

    #[test]
    fn acknowledgement_vectors_are_read_only_for_their_id() {
        run_family("Ack");
    }

    #[test]
    fn knock_body_vectors_read_the_intro_as_the_knock_table_mandates() {
        run_family("KnockBody");
    }

    #[test]
    fn knock_intro_vectors_clean_and_refuse_as_the_intro_rules_mandate() {
        run_family("KnockIntro");
    }

    #[test]
    fn lxmf_knock_vectors_decode_as_the_lxmf_knock_carriage_mandates() {
        run_family("LxmfKnock");
    }

    #[test]
    fn lxmf_peer_vectors_decode_as_the_lxmf_message_carriage_mandates() {
        run_family("LxmfPeer");
    }

    #[test]
    fn received_body_vectors_judge_every_cap_on_the_bytes_as_received() {
        run_family("ReceivedBody");
    }

    #[test]
    fn received_lxmf_peer_vectors_judge_every_cap_on_the_bytes_as_received() {
        run_family("ReceivedLxmfPeer");
    }

    #[test]
    fn text_vectors_clean_as_the_canonical_text_rules_mandate() {
        run_family("Text");
    }

    #[test]
    fn hash_text_vectors_accept_only_32_hex_digits() {
        run_family("HashText");
    }

    #[test]
    fn trust_vectors_authorize_as_the_precedence_mandates() {
        run_family("Trust");
    }

    #[test]
    fn derivation_vectors_reproduce_the_hash_derivations() {
        run_family("Derivation");
    }

    #[test]
    fn registry_vectors_pin_the_registered_code_points() {
        run_family("Registry");
    }

    #[test]
    fn custom_vectors_hold() {
        run_family("Custom");
    }

    #[test]
    fn every_family_has_a_test_and_every_row_a_kind() {
        let families: std::collections::BTreeSet<&str> = vectors()
            .iter()
            .map(|vector| vector.case.family())
            .collect();
        let tested = [
            "Announce",
            "AnnounceEncode",
            "AnnouncePolicy",
            "PnAnnounce",
            "Card",
            "CardEncode",
            "MessageBody",
            "MessageBodyEncode",
            "Outbound",
            "Ack",
            "KnockBody",
            "KnockIntro",
            "LxmfKnock",
            "LxmfPeer",
            "ReceivedBody",
            "ReceivedLxmfPeer",
            "Text",
            "HashText",
            "Trust",
            "Derivation",
            "Registry",
            "Custom",
        ];
        assert_eq!(
            families,
            tested.iter().copied().collect(),
            "a family without a test above"
        );
        assert!(listed().iter().any(|row| row.kind == Kind::Boundary));
    }

    #[test]
    fn every_row_has_a_unique_name() {
        let mut seen = std::collections::BTreeSet::new();
        for vector in vectors() {
            assert!(!vector.name.is_empty(), "a row has an empty name");
            assert!(
                seen.insert(vector.name),
                "duplicate vector name {:?}",
                vector.name
            );
        }
    }
}
