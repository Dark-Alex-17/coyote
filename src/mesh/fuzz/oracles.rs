//! The oracles behind the fuzz targets in `super`: structured generators built on
//! `arbitrary`, spec-derived predicates, reference models and round-trip laws for the
//! dispatch pipeline, the Envelope parser, the propagation body pipeline and the codec
//! family. Every check names the rule or invariant it stands for in its failure
//! text; a check that could only fail on a panic is not an oracle and is not here.

use super::SplitMix;
use crate::artifacts::limits::{FILE_MAX, LANGUAGE_MAX, NAME_MAX, TITLE_MAX};
use crate::artifacts::manifest::{CheckedManifest, Origin, RawFile, RawManifest};
use crate::artifacts::{ArtifactId, Kind, clean_title};
use crate::config::mesh_config::{MAX_FETCH_FILE_BYTES, MAX_INLINE_FILE_TOTAL};
use crate::mesh::access::{
    ACCESS_MAX_PATHS, ACCESS_REASON_MAX_CHARS, ACCESS_TYPE, AccessError, AccessMessage,
    AccessOutcome, AccessRefusal, ValidAccess, access_body, access_message, access_reply,
    decode_access, decode_access_message, read_access_reply,
};
use crate::mesh::announce::{
    ANNOUNCE_MAGIC, AnnounceAppData, MAX_DISPLAY_NAME_BYTES, is_control_or_invisible,
};
use crate::mesh::artifact_wire::{
    ArtifactPage, ArtifactRequest, ArtifactSummary, ArtifactWireError, FileReply, LIST_PAGE_MAX,
    ListedArtifact, Via, manifest_reply, read_manifest_reply,
};
use crate::mesh::card::{STATUS_CARD_VERSION, StatusCard, StatusError};
use crate::mesh::file_share::{
    CURSOR_MAX_BYTES, FetchReply, FileShareError, SharesPage, is_cursor_shaped, read_fetch_reply,
};
use crate::mesh::knock::{KNOCK_TYPE, KnockMessage, decode_knock_message, intro_from_request_body};
use crate::mesh::knocks::KNOCK_INTRO_MAX_CHARS;
use crate::mesh::message::{
    Disposition, LxmfPeer, MAX_PARTS, MAX_PARTS_BYTES, OutboundPeer, PEER_MESSAGE_TYPE,
    PEER_WIRE_VERSION, Part, PartLimits, PartSizes, PartsWire, PeerBody, PeerKind, PeerLxmf,
    PeerMessage, PeerVia, RawPart, RawPeerMessage, ReceivedBody, admit_parts,
    decode_received_peer_lxmf, from_received_body, from_request_body, is_wire_id, to_request_body,
};
use crate::mesh::pending::{
    CorrelationKind, PENDING_RECORD_VERSION, PENDING_TTL, PendingRecord, PendingState,
    PendingStore, SentBy,
};
use crate::mesh::propagation::lxmf_delivery_hash;
use crate::mesh::propagation_fetch::{
    BodyOutcome, BodyPipeline, Delivery, Discard, FetchStore, HoldPolicy, InboundMessage,
    InboundSink, MAX_FETCHED_MESSAGE_BYTES, MAX_UNKNOWN_SOURCE_DEFERRALS,
    MIN_FETCHED_MESSAGE_BYTES, SourceKeys, UNKNOWN_SOURCE_DEFERRAL_HORIZON,
};
use crate::mesh::protocol::{MESH_PROTOCOL_MIN_SUPPORTED, MESH_PROTOCOL_VERSION, VersionRefusal};
use crate::mesh::request::{
    ACCESS_PATH, AdmittedRequest, DispatchError, Dispatcher, Envelope, EnvelopeError, FETCH_PATH,
    Handler, InboundRequest, KNOCK_PATH, KNOWN_PATHS, KnockEvent, KnockSink, LIST_PATH,
    MAX_REQUEST_PAYLOAD_BYTES, MESSAGE_PATH, NAME_HASH_LEN, OriginName, PathHash, RefusalCode,
    Reply, RequestError, RequestHandler, RequestId, STATUS_PATH,
};
use crate::mesh::shares::LIST_PAGE_SIZE;
use crate::mesh::test_support::{TempDir, TrustList};
use crate::mesh::trust::TrustStore;
use crate::mesh::wire_path::{WIRE_PATH_MAX_BYTES, WIRE_PATH_MAX_SEGMENTS, WirePath};
use crate::mesh::{Rfc3339, destination_address, display_text, hex_lower, parse_rfc3339};
use crate::utils::is_windows_reserved_name;

use arbitrary::{Arbitrary, Unstructured};
use async_trait::async_trait;
use lxmf_core::constants::{FIELD_CUSTOM_DATA, FIELD_CUSTOM_TYPE};
use lxmf_core::identity::PrivateIdentity as CorePrivateIdentity;
use lxmf_core::message::{Payload, WireMessage};
use rmpv::Value;
use rns_transport::destination::link::LinkId;
use rns_transport::destination::request::MAX_DEPTH as FRAME_MAX_DEPTH;
use rns_transport::hash::{ADDRESS_HASH_SIZE, AddressHash};
use rns_transport::identity::{Identity, PrivateIdentity};
use rns_transport::identity_bridge::{to_core_identity, to_transport_identity};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::Cursor;
use std::path::Component;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::runtime::Runtime;

/// The clock every fixture runs at, so a generated timestamp's age is reproducible.
const FIXED_NOW_SECS: u64 = 1_800_000_000;

// ---------------------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------------------

pub(super) fn packed(value: &Value) -> Vec<u8> {
    let mut bytes = Vec::new();
    rmpv::encode::write_value(&mut bytes, value).unwrap();
    bytes
}

/// The one msgpack value `bytes` hold within the library's frame depth bound, spent here
/// as an `rmpv` depth limit (two units per container, so a little stricter than the
/// library's container count); `None` when they do not decode or leave bytes over.
pub(super) fn unpack_whole(bytes: &[u8]) -> Option<Value> {
    let mut cursor = Cursor::new(bytes);
    let value = rmpv::decode::read_value_with_max_depth(&mut cursor, FRAME_MAX_DEPTH).ok()?;
    (usize::try_from(cursor.position()).ok() == Some(bytes.len())).then_some(value)
}

/// Equality on the wire, so a NaN compares equal to itself.
fn same_value(a: &Value, b: &Value) -> bool {
    packed(a) == packed(b)
}

fn ensure(condition: bool, what: impl FnOnce() -> String) -> Result<(), String> {
    if condition { Ok(()) } else { Err(what()) }
}

fn runtime() -> Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

fn fixed_now() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(FIXED_NOW_SECS)
}

/// The first entry under a `str` key, a nil value reading as absent: how the card, the
/// message body and the LXMF custom data are read.
fn first<'a>(entries: &'a [(Value, Value)], key: &str) -> Option<&'a Value> {
    entries
        .iter()
        .find(|(name, _)| name.as_str() == Some(key))
        .map(|(_, value)| value)
        .filter(|value| !value.is_nil())
}

/// No duplicate key and no nil value in any emitted map or sub-map.
fn no_duplicate_keys(value: &Value) -> Result<(), String> {
    let Some(entries) = value.as_map() else {
        return Ok(());
    };
    for (index, (key, nested)) in entries.iter().enumerate() {
        ensure(
            !entries[..index].iter().any(|(earlier, _)| earlier == key),
            || format!("canonical encoding: key {key} is emitted twice"),
        )?;
        ensure(!nested.is_nil(), || {
            format!("canonical encoding: key {key} is emitted as nil")
        })?;
        no_duplicate_keys(nested)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------
// Generators
// ---------------------------------------------------------------------------------------

/// `Some` seven times in eight, so keyed generators reach the deep branches far more often
/// than a coin flip would while still leaving every key out now and then.
#[derive(Debug)]
struct Likely<T>(Option<T>);

impl<'a, T: Arbitrary<'a>> Arbitrary<'a> for Likely<T> {
    fn arbitrary(u: &mut Unstructured<'a>) -> arbitrary::Result<Self> {
        let present = u.ratio(7u8, 8u8)?;
        Ok(Self(present.then(|| T::arbitrary(u)).transpose()?))
    }
}

/// `Some` one time in eight: the odd value that should rarely displace the right one.
#[derive(Debug)]
struct Unlikely<T>(Option<T>);

impl<'a, T: Arbitrary<'a>> Arbitrary<'a> for Unlikely<T> {
    fn arbitrary(u: &mut Unstructured<'a>) -> arbitrary::Result<Self> {
        let present = u.ratio(1u8, 8u8)?;
        Ok(Self(present.then(|| T::arbitrary(u)).transpose()?))
    }
}

const MAX_CHILDREN: usize = 8;
const MAX_DEPTH: usize = 12;

/// Any msgpack value; `rmpv::Value` has no `Arbitrary` impl of its own.
#[derive(Debug, Arbitrary)]
enum ArbValue {
    Nil,
    Bool(bool),
    U(u64),
    I(i64),
    F32(f32),
    F64(f64),
    Str(String),
    Bin(Vec<u8>),
    Arr(Vec<ArbValue>),
    Map(Vec<(ArbValue, ArbValue)>),
    Ext(i8, Vec<u8>),
}

impl ArbValue {
    /// Containers are cut to `MAX_CHILDREN` and emptied past `MAX_DEPTH`, so generation
    /// stays cheap whatever `arbitrary` nests.
    fn into_value(self) -> Value {
        self.into_value_at(0)
    }

    fn into_value_at(self, depth: usize) -> Value {
        match self {
            Self::Nil => Value::Nil,
            Self::Bool(flag) => Value::from(flag),
            Self::U(n) => Value::from(n),
            Self::I(n) => Value::from(n),
            Self::F32(f) => Value::F32(f),
            Self::F64(f) => Value::F64(f),
            Self::Str(text) => Value::from(text),
            Self::Bin(bytes) => Value::Binary(bytes),
            Self::Ext(tag, data) => Value::Ext(tag, data),
            Self::Arr(_) if depth >= MAX_DEPTH => Value::Array(Vec::new()),
            Self::Arr(items) => Value::Array(
                items
                    .into_iter()
                    .take(MAX_CHILDREN)
                    .map(|item| item.into_value_at(depth + 1))
                    .collect(),
            ),
            Self::Map(_) if depth >= MAX_DEPTH => Value::Map(Vec::new()),
            Self::Map(entries) => Value::Map(
                entries
                    .into_iter()
                    .take(MAX_CHILDREN)
                    .map(|(key, value)| {
                        (key.into_value_at(depth + 1), value.into_value_at(depth + 1))
                    })
                    .collect(),
            ),
        }
    }
}

/// A scalar that is sometimes the right type and sometimes anything at all.
#[derive(Debug, Arbitrary)]
enum Scalar {
    Text(String),
    Uint(u64),
    Byte(u8),
    Int(i64),
    Float(f64),
    Bin(Vec<u8>),
    Nil,
    Bool(bool),
    Any(ArbValue),
}

impl Scalar {
    fn into_value(self) -> Value {
        match self {
            Self::Text(text) => Value::from(text),
            Self::Uint(n) => Value::from(n),
            Self::Byte(n) => Value::from(n),
            Self::Int(n) => Value::from(n),
            Self::Float(f) => Value::F64(f),
            Self::Bin(bytes) => Value::Binary(bytes),
            Self::Nil => Value::Nil,
            Self::Bool(flag) => Value::from(flag),
            Self::Any(value) => value.into_value(),
        }
    }
}

/// A field that is usually what the schema wants and one time in eight some `Scalar`.
#[derive(Debug, Arbitrary)]
struct Field<T> {
    right: T,
    odd: Unlikely<Scalar>,
}

impl<T> Field<T> {
    fn into_value(self, right: impl FnOnce(T) -> Value) -> Value {
        match self.odd.0 {
            Some(odd) => odd.into_value(),
            None => right(self.right),
        }
    }
}

type TextField = Field<String>;
type UintField = Field<u64>;
type U16Field = Field<u16>;
type F64Field = Field<f64>;
type Bin32Field = Field<[u8; 32]>;
/// The schema version `1` most of the time.
type Version1 = Field<()>;
/// The one value the reader expects, fixed by its context (the id sent, the honest
/// length or digest), most of the time.
type Expected = Field<()>;

fn text(field: TextField) -> Value {
    field.into_value(Value::from)
}

fn uint(field: UintField) -> Value {
    field.into_value(Value::from)
}

fn version1(field: Version1) -> Value {
    field.into_value(|()| Value::from(1u64))
}

/// Entries a map is padded with: unknown keys, non-string keys and duplicates of its own
/// keys, in an order the generator rotates so a duplicate lands before or after the
/// original.
#[derive(Debug, Arbitrary)]
enum Extra {
    Unknown(String, ArbValue),
    NonStr(ArbValue, ArbValue),
    Duplicate(u8, Scalar),
    Ext(i8, Vec<u8>),
}

#[derive(Debug, Arbitrary)]
struct Shape {
    extras: Vec<Extra>,
    rotate: u8,
}

impl Shape {
    /// `fields` with the absent ones dropped, the extras appended and the whole rotated.
    fn map(self, fields: Vec<(Value, Option<Value>)>) -> Value {
        let mut entries: Vec<(Value, Value)> = fields
            .into_iter()
            .filter_map(|(key, value)| value.map(|value| (key, value)))
            .collect();
        let originals = entries.len();
        for extra in self.extras.into_iter().take(MAX_CHILDREN) {
            match extra {
                Extra::Unknown(key, value) => entries.push((Value::from(key), value.into_value())),
                Extra::NonStr(key, value) => entries.push((key.into_value(), value.into_value())),
                Extra::Duplicate(at, value) if originals > 0 => {
                    let key = entries[usize::from(at) % originals].0.clone();
                    entries.push((key, value.into_value()));
                }
                Extra::Duplicate(..) => {}
                Extra::Ext(tag, data) => entries.push((Value::from("ext"), Value::Ext(tag, data))),
            }
        }
        if !entries.is_empty() {
            let by = usize::from(self.rotate) % entries.len();
            entries.rotate_left(by);
        }
        Value::Map(entries)
    }
}

fn key(name: &str) -> Value {
    Value::from(name)
}

fn present<T>(slot: Likely<T>, into: impl FnOnce(T) -> Value) -> Option<Value> {
    slot.0.map(into)
}

fn rare<T>(slot: Unlikely<T>, into: impl FnOnce(T) -> Value) -> Option<Value> {
    slot.0.map(into)
}

/// The map a generator built, or one time in eight some other value in its place.
fn or_replaced(map: Value, replace: Unlikely<ArbValue>) -> Value {
    replace.0.map_or(map, ArbValue::into_value)
}

// ---------------------------------------------------------------------------------------
// Envelope: generator and predicate
// ---------------------------------------------------------------------------------------

const FIXED_ORIGIN: [u8; NAME_HASH_LEN] = [7; NAME_HASH_LEN];

#[derive(Debug, Arbitrary)]
enum OddVersion {
    Zero,
    Two,
    Max16,
    Over16,
    U64Max,
    Negative,
    Float,
    Str,
    Any(ArbValue),
}

#[derive(Debug, Arbitrary)]
struct VersionGen {
    odd: Unlikely<OddVersion>,
}

impl VersionGen {
    fn into_value(self) -> Value {
        match self.odd.0 {
            None => Value::from(u64::from(MESH_PROTOCOL_VERSION)),
            Some(OddVersion::Zero) => Value::from(0u64),
            Some(OddVersion::Two) => Value::from(2u64),
            Some(OddVersion::Max16) => Value::from(65_535u64),
            Some(OddVersion::Over16) => Value::from(65_536u64),
            Some(OddVersion::U64Max) => Value::from(u64::MAX),
            Some(OddVersion::Negative) => Value::from(-1i64),
            Some(OddVersion::Float) => Value::F64(1.0),
            Some(OddVersion::Str) => Value::from("1"),
            Some(OddVersion::Any(value)) => value.into_value(),
        }
    }
}

#[derive(Debug, Arbitrary)]
enum GoodNameHash {
    Fixed,
    Random([u8; NAME_HASH_LEN]),
}

#[derive(Debug, Arbitrary)]
enum OddNameHash {
    Nine([u8; 9]),
    Sixteen([u8; 16]),
    Str(String),
    Any(ArbValue),
}

#[derive(Debug, Arbitrary)]
struct NameHashGen {
    good: GoodNameHash,
    odd: Unlikely<OddNameHash>,
}

impl NameHashGen {
    fn into_value(self) -> Value {
        match (self.odd.0, self.good) {
            (None, GoodNameHash::Fixed) => Value::Binary(FIXED_ORIGIN.to_vec()),
            (None, GoodNameHash::Random(bytes)) => Value::Binary(bytes.to_vec()),
            (Some(OddNameHash::Nine(bytes)), _) => Value::Binary(bytes.to_vec()),
            (Some(OddNameHash::Sixteen(bytes)), _) => Value::Binary(bytes.to_vec()),
            (Some(OddNameHash::Str(text)), _) => Value::from(text),
            (Some(OddNameHash::Any(value)), _) => value.into_value(),
        }
    }
}

#[derive(Debug, Arbitrary)]
enum EnvelopeExtra {
    Unknown(String, ArbValue),
    NonStr(ArbValue, ArbValue),
    DuplicateVersion(VersionGen),
    DuplicateNameHash(NameHashGen),
    DuplicateBody(ArbValue),
    Ext(i8, Vec<u8>),
}

/// An Envelope map biased toward `v` = 1, a 10-byte `name_hash` (half the time
/// `FIXED_ORIGIN`) and a present `body`, with duplicates, unknown keys, non-string keys and
/// extension values mixed in; one time in eight not a map at all.
#[derive(Debug, Arbitrary)]
pub(super) struct EnvelopeGen {
    v: Likely<VersionGen>,
    name_hash: Likely<NameHashGen>,
    body: Likely<ArbValue>,
    extras: Vec<EnvelopeExtra>,
    rotate: u8,
    replace: Unlikely<ArbValue>,
}

impl EnvelopeGen {
    pub(super) fn into_value(self) -> Value {
        if let Some(other) = self.replace.0 {
            return other.into_value();
        }
        let mut entries = Vec::new();
        if let Some(v) = self.v.0 {
            entries.push((key("v"), v.into_value()));
        }
        if let Some(name_hash) = self.name_hash.0 {
            entries.push((key("name_hash"), name_hash.into_value()));
        }
        if let Some(body) = self.body.0 {
            entries.push((key("body"), body.into_value()));
        }
        for extra in self.extras.into_iter().take(MAX_CHILDREN) {
            entries.push(match extra {
                EnvelopeExtra::Unknown(name, value) => (Value::from(name), value.into_value()),
                EnvelopeExtra::NonStr(name, value) => (name.into_value(), value.into_value()),
                EnvelopeExtra::DuplicateVersion(v) => (key("v"), v.into_value()),
                EnvelopeExtra::DuplicateNameHash(hash) => (key("name_hash"), hash.into_value()),
                EnvelopeExtra::DuplicateBody(body) => (key("body"), body.into_value()),
                EnvelopeExtra::Ext(tag, data) => (key("ext"), Value::Ext(tag, data)),
            });
        }
        if !entries.is_empty() {
            let by = usize::from(self.rotate) % entries.len();
            entries.rotate_left(by);
        }
        Value::Map(entries)
    }
}

/// What the receiver must make of an Envelope value.
#[derive(Debug)]
pub(super) enum Expect {
    Version(Option<u16>),
    Malformed,
    Ok {
        origin: [u8; NAME_HASH_LEN],
        body: Value,
    },
}

impl Expect {
    fn describe(&self) -> String {
        match self {
            Self::Version(found) => format!("version refusal with found={found:?}"),
            Self::Malformed => "malformed".to_string(),
            Self::Ok { origin, .. } => format!("an envelope from origin {}", hex_lower(origin)),
        }
    }

    /// The same verdict, bodies compared on the wire.
    fn agrees(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Version(a), Self::Version(b)) => a == b,
            (Self::Malformed, Self::Malformed) => true,
            (
                Self::Ok {
                    origin: a,
                    body: body_a,
                },
                Self::Ok {
                    origin: b,
                    body: body_b,
                },
            ) => a == b && same_value(body_a, body_b),
            _ => false,
        }
    }
}

/// The Envelope table read as a predicate: not a map is malformed, unknown and non-`str`
/// keys are ignored, the last occurrence of a key wins, `v` is judged first (missing, not
/// a `uint`, above 65535 or outside `[1, 1]`), then `name_hash` must be a `bin` of 10 and
/// `body` must be present.
pub(super) fn expect_envelope(value: &Value) -> Expect {
    let Value::Map(entries) = value else {
        return Expect::Malformed;
    };
    let mut version = None;
    let mut name_hash = None;
    let mut body = None;
    for (name, value) in entries {
        match name.as_str() {
            Some("v") => version = Some(value),
            Some("name_hash") => name_hash = Some(value),
            Some("body") => body = Some(value),
            _ => {}
        }
    }
    let found = version
        .and_then(Value::as_u64)
        .and_then(|v| u16::try_from(v).ok());
    match found {
        Some(v) if (MESH_PROTOCOL_MIN_SUPPORTED..=MESH_PROTOCOL_VERSION).contains(&v) => {}
        found => return Expect::Version(found),
    }
    let Some(Value::Binary(bytes)) = name_hash else {
        return Expect::Malformed;
    };
    let Ok(origin) = <[u8; NAME_HASH_LEN]>::try_from(bytes.as_slice()) else {
        return Expect::Malformed;
    };
    match body {
        Some(body) => Expect::Ok {
            origin,
            body: body.clone(),
        },
        None => Expect::Malformed,
    }
}

fn describe_envelope_result(result: &Result<Envelope, EnvelopeError>) -> String {
    match result {
        Ok(envelope) => format!("an envelope from origin {}", hex_lower(&envelope.origin.0)),
        Err(err) => format!("{err:?}"),
    }
}

/// `Envelope::from_value` against the predicate, plus the canonical re-encoding and the
/// round trip when the value is an envelope.
fn check_envelope_value(value: &Value) -> Result<Expect, String> {
    let expected = expect_envelope(value);
    let observed = Envelope::from_value(value.clone());
    match (&expected, observed) {
        (Expect::Version(found), Err(EnvelopeError::UnsupportedVersion { found: seen })) => {
            ensure(*found == seen, || {
                format!(
                    "envelope version refusal must name found={found:?}; the parser named {seen:?}"
                )
            })?;
        }
        (Expect::Malformed, Err(EnvelopeError::Malformed)) => {}
        (Expect::Ok { origin, body }, Ok(envelope)) => {
            ensure(
                envelope.version == MESH_PROTOCOL_VERSION
                    && envelope.origin.0 == *origin
                    && same_value(&envelope.body, body),
                || {
                    "the parsed envelope must carry v=1, the last name_hash and the last body"
                        .to_string()
                },
            )?;
            let canonical = Value::Map(vec![
                (key("v"), Value::from(1u64)),
                (key("name_hash"), Value::Binary(origin.to_vec())),
                (key("body"), body.clone()),
            ]);
            let reencoded = envelope.into_value();
            ensure(same_value(&reencoded, &canonical), || {
                format!(
                    "envelope into_value must emit the canonical v, name_hash, body map; got {reencoded}"
                )
            })?;
            match Envelope::from_value(reencoded) {
                Ok(again) => ensure(
                    again.version == MESH_PROTOCOL_VERSION
                        && again.origin.0 == *origin
                        && same_value(&again.body, body),
                    || "round trip: from_value(into_value(e)) must equal e".to_string(),
                )?,
                Err(err) => {
                    return Err(format!(
                        "round trip: from_value(into_value(e)) refused its own output: {err:?}"
                    ));
                }
            }
        }
        (expected, observed) => {
            return Err(format!(
                "envelope: the predicate says {}, the parser said {}",
                expected.describe(),
                describe_envelope_result(&observed)
            ));
        }
    }
    Ok(expected)
}

/// One corpus file or one encoded generator output: an envelope value on the wire. Bytes
/// that are not one whole value within the depth bound never reach the Envelope reader;
/// refusing them is the library's frame rule, not Coyote's.
pub(super) fn check_envelope_bytes(bytes: &[u8]) -> Result<(), String> {
    match unpack_whole(bytes) {
        Some(value) => check_envelope_value(&value).map(drop),
        None => Ok(()),
    }
}

/// The in-memory value and its wire form must earn the same verdict.
pub(super) fn check_envelope_wire_and_value(bytes: &[u8], value: &Value) -> Result<(), String> {
    let in_memory = check_envelope_value(value)?;
    let Some(decoded) = unpack_whole(bytes) else {
        return Err("the encoder's own output must decode as one whole value".to_string());
    };
    let on_wire = check_envelope_value(&decoded)?;
    ensure(in_memory.agrees(&on_wire), || {
        format!(
            "the verdict must survive an encode/decode round trip: in memory {}, on the wire {}",
            in_memory.describe(),
            on_wire.describe()
        )
    })
}

// ---------------------------------------------------------------------------------------
// Dispatch: the authorization pipeline through the real dispatcher
// ---------------------------------------------------------------------------------------

#[derive(Debug, Arbitrary)]
enum PathGen {
    Status,
    Message,
    Knock,
    List,
    Fetch,
    Access,
    Other(String),
    RawHash([u8; ADDRESS_HASH_SIZE]),
}

impl PathGen {
    fn into_hash(self) -> PathHash {
        match self {
            Self::Status => PathHash::of(STATUS_PATH),
            Self::Message => PathHash::of(MESSAGE_PATH),
            Self::Knock => PathHash::of(KNOCK_PATH),
            Self::List => PathHash::of(LIST_PATH),
            Self::Fetch => PathHash::of(FETCH_PATH),
            Self::Access => PathHash::of(ACCESS_PATH),
            Self::Other(path) => PathHash::of(&path),
            Self::RawHash(bytes) => PathHash::from(bytes),
        }
    }
}

/// What the library hands the dispatcher once it has decoded a request frame: the path
/// hash and the frame's data, here a biased Envelope.
#[derive(Debug, Arbitrary)]
pub(super) struct DispatchGen {
    path: PathGen,
    data: EnvelopeGen,
}

impl DispatchGen {
    pub(super) fn into_input(self) -> (PathHash, Value) {
        (self.path.into_hash(), self.data.into_value())
    }
}

/// How the trust list stands toward a tier's identity, from which the reference model
/// derives the verdict for any destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gate {
    /// Stage 3 or 4: no identity, or one that is unknown or blocked.
    Silent,
    /// `all_destinations`.
    Allow,
    /// Known without `all_destinations` and bound to nothing: every instance knocks, or is
    /// refused as identity changed when the instance is one the list binds to another identity.
    Knock,
    /// Bound to one destination, its own at `FIXED_ORIGIN`: that one is allowed and every
    /// other origin knocks. This tier never reaches identity changed, since the one origin
    /// that would trigger it derives the destination it is bound to.
    BoundTo(AddressHash),
    /// Trusted for all destinations but with one denied.
    DeniedAt(AddressHash),
}

struct Tier {
    label: &'static str,
    identity: Option<Identity>,
    gate: Gate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Allow,
    Knock,
    IdentityChanged,
    Refuse,
}

impl Gate {
    /// The trust-list gate order with `mesh.collision_protection` off, which is how the harness
    /// runs: destination deny, identity block, destination allow, identity allow, identity
    /// changed, default closed. `FIXED_ORIGIN` is the one origin whose destination the list
    /// binds to another identity (`bound`), so a default-closed instance from it is refused
    /// as identity changed instead of knocking. `Silent` never gets here.
    fn verdict(self, origin: &[u8; NAME_HASH_LEN], destination: &AddressHash) -> Verdict {
        let closed = if *origin == FIXED_ORIGIN {
            Verdict::IdentityChanged
        } else {
            Verdict::Knock
        };
        match self {
            Self::Silent => unreachable!("silent tiers are judged before the trust verdict"),
            Self::Allow => Verdict::Allow,
            Self::Knock => closed,
            Self::BoundTo(bound) if bound == *destination => Verdict::Allow,
            Self::BoundTo(_) => Verdict::Knock,
            Self::DeniedAt(denied) if denied == *destination => Verdict::Refuse,
            Self::DeniedAt(_) => Verdict::Allow,
        }
    }
}

#[derive(Default)]
struct CountingHandler(AtomicUsize);

#[async_trait]
impl Handler for CountingHandler {
    async fn handle(&self, request: AdmittedRequest) -> Reply {
        self.0.fetch_add(1, Ordering::SeqCst);
        Reply::Value(request.body)
    }
}

struct Knock {
    identity_hash: String,
    destination_hash: String,
    name_hash: String,
    path_hash: PathHash,
    data: Option<Value>,
}

#[derive(Default)]
struct SpySink(Mutex<Vec<Knock>>);

impl KnockSink for SpySink {
    fn knock(&self, knock: KnockEvent) {
        self.0.lock().unwrap().push(Knock {
            identity_hash: knock.identity_hash,
            destination_hash: knock.destination_hash,
            name_hash: knock.name_hash,
            path_hash: knock.path_hash,
            data: knock.data,
        });
    }
}

/// One dispatcher over one trust list, built once per target run from the seed, and the
/// seven tiers every request is run against.
pub(super) struct DispatchFixture {
    rt: Runtime,
    dispatcher: Dispatcher,
    knocks: Arc<SpySink>,
    handler: Arc<CountingHandler>,
    tiers: Vec<Tier>,
    link_id: LinkId,
    _tmp: TempDir,
}

impl DispatchFixture {
    pub(super) fn new(rng: &mut SplitMix) -> Self {
        let mut mint = || *PrivateIdentity::new_from_rand(&mut *rng).as_identity();
        let [trusted, known, blocked, bound, denied, unknown] =
            [mint(), mint(), mint(), mint(), mint(), mint()];
        let hex = |identity: &Identity| identity.address_hash.to_hex_string();
        let own = |identity: &Identity| destination_address(&FIXED_ORIGIN, &identity.address_hash);
        let list = TrustList::default()
            .identity(&hex(&trusted), true)
            .identity(&hex(&known), false)
            .block(&hex(&blocked))
            .destination(&own(&bound).to_hex_string(), &hex(&bound))
            .identity(&hex(&denied), true)
            .deny(&own(&denied).to_hex_string());
        let (trust, tmp) = list.open("fuzz-dispatch");
        let knocks = Arc::new(SpySink::default());
        let dispatcher = Dispatcher::new(trust, knocks.clone());
        let handler = Arc::new(CountingHandler::default());
        assert!(dispatcher.register(STATUS_PATH, handler.clone()).is_ok());
        let tier = |label, identity: Identity, gate| Tier {
            label,
            identity: Some(identity),
            gate,
        };
        let tiers = vec![
            tier("trusted", trusted, Gate::Allow),
            tier("known", known, Gate::Knock),
            tier("blocked", blocked, Gate::Silent),
            tier("bound", bound, Gate::BoundTo(own(&bound))),
            tier("denied", denied, Gate::DeniedAt(own(&denied))),
            tier("unknown", unknown, Gate::Silent),
            Tier {
                label: "anonymous",
                identity: None,
                gate: Gate::Silent,
            },
        ];
        Self {
            rt: runtime(),
            dispatcher,
            knocks,
            handler,
            tiers,
            link_id: LinkId::new_from_rand(&mut *rng),
            _tmp: tmp,
        }
    }
}

fn describe_reply(reply: &Reply) -> String {
    match reply {
        Reply::Value(value) => format!("Value({value})"),
        Reply::Settled { value, .. } => format!("Settled({value})"),
        Reply::Code(code) => format!("Code({code})"),
        Reply::Silent => "Silent".to_string(),
    }
}

fn is_no_access(reply: &Reply) -> bool {
    matches!(reply, Reply::Code(code) if code.to_wire() == Value::from(0xf1u8))
}

/// A path no handler is registered for, so every corpus file also replays the
/// unknown-path arm instead of leaving it to the random iterations.
const UNREGISTERED_PATH: &str = "/fuzz-unregistered";

/// One envelope corpus file as a request's data on every known path and on one path no
/// handler serves. Bytes the library's frame decoder would refuse never reach a
/// dispatcher, so they are not checked here.
pub(super) fn check_dispatch_bytes(fx: &DispatchFixture, bytes: &[u8]) -> Result<(), String> {
    let Some(data) = unpack_whole(bytes) else {
        return Ok(());
    };
    for path in KNOWN_PATHS.iter().copied().chain([UNREGISTERED_PATH]) {
        check_dispatch_value(fx, PathHash::of(path), &data)
            .map_err(|what| format!("on {path}: {what}"))?;
    }
    Ok(())
}

/// The same request data against every tier: the reply, the knock and the handler count
/// each tier's stage mandates.
pub(super) fn check_dispatch_value(
    fx: &DispatchFixture,
    path_hash: PathHash,
    data: &Value,
) -> Result<(), String> {
    let expected = expect_envelope(data);
    for tier in &fx.tiers {
        check_tier(fx, tier, path_hash, data, &expected)
            .map_err(|what| format!("{} tier: {what}", tier.label))?;
    }
    Ok(())
}

fn check_tier(
    fx: &DispatchFixture,
    tier: &Tier,
    path_hash: PathHash,
    data: &Value,
    expected: &Expect,
) -> Result<(), String> {
    let handled_before = fx.handler.0.load(Ordering::SeqCst);
    fx.knocks.0.lock().unwrap().clear();
    let request = InboundRequest {
        link_id: fx.link_id,
        identity: tier.identity,
        request_id: RequestId::from([1u8; ADDRESS_HASH_SIZE]),
        path_hash,
        data: data.clone(),
        data_bytes: packed(data),
    };
    let reply = fx
        .rt
        .block_on(RequestHandler::handle(&fx.dispatcher, request));
    let handled = fx.handler.0.load(Ordering::SeqCst) - handled_before;
    let knocks = std::mem::take(&mut *fx.knocks.0.lock().unwrap());
    let Some(path) = KNOWN_PATHS
        .into_iter()
        .find(|path| PathHash::of(path) == path_hash)
    else {
        ensure(matches!(reply, Reply::Silent), || {
            format!(
                "an unregistered path is dropped in silence before anything else is judged, got {}",
                describe_reply(&reply)
            )
        })?;
        ensure(handled == 0, || {
            "an unregistered path never reaches a handler".to_string()
        })?;
        return ensure(knocks.is_empty(), || {
            "an unregistered path files no knock".to_string()
        });
    };
    let (Some(identity), false) = (tier.identity, tier.gate == Gate::Silent) else {
        ensure(matches!(reply, Reply::Silent), || {
            format!(
                "(c) an anonymous, unknown or blocked requester hears silence; got {}",
                describe_reply(&reply)
            )
        })?;
        ensure(handled == 0, || {
            "(c) unauthenticated or unadmitted input never reaches a handler".to_string()
        })?;
        return ensure(knocks.is_empty(), || "silence files no knock".to_string());
    };
    match expected {
        Expect::Version(found) => {
            let Reply::Value(value) = &reply else {
                return Err(format!(
                    "a version refusal value was due, got {}",
                    describe_reply(&reply)
                ));
            };
            ensure(
                VersionRefusal::from_value(value) == Some(VersionRefusal::current(*found)),
                || {
                    format!(
                        "the refusal must name found={found:?} and this node's window; got {value}"
                    )
                },
            )?;
            ensure(knocks.is_empty(), || {
                "a version refusal never files a knock".to_string()
            })?;
            ensure(handled == 0, || {
                "a version refusal never reaches a handler".to_string()
            })
        }
        Expect::Malformed => {
            ensure(is_no_access(&reply), || {
                format!(
                    "a malformed envelope earns NoAccess, got {}",
                    describe_reply(&reply)
                )
            })?;
            ensure(knocks.is_empty(), || {
                "a malformed envelope never files a knock".to_string()
            })?;
            ensure(handled == 0, || {
                "a malformed envelope never reaches a handler".to_string()
            })
        }
        Expect::Ok { origin, body } => {
            let destination = destination_address(origin, &identity.address_hash);
            match tier.gate.verdict(origin, &destination) {
                Verdict::Refuse => {
                    ensure(is_no_access(&reply), || {
                        format!(
                            "a denied destination earns NoAccess, got {}",
                            describe_reply(&reply)
                        )
                    })?;
                    ensure(knocks.is_empty(), || {
                        "a denied destination files no knock".to_string()
                    })?;
                    ensure(handled == 0, || {
                        "a denied destination never reaches a handler".to_string()
                    })
                }
                Verdict::IdentityChanged => {
                    ensure(is_no_access(&reply), || {
                        format!(
                            "identity changed earns NoAccess, got {}",
                            describe_reply(&reply)
                        )
                    })?;
                    ensure(knocks.is_empty(), || {
                        "identity changed files no knock".to_string()
                    })?;
                    ensure(handled == 0, || {
                        "identity changed never reaches a handler".to_string()
                    })
                }
                Verdict::Knock => {
                    ensure(is_no_access(&reply), || {
                        format!(
                            "default closed earns NoAccess after the knock, got {}",
                            describe_reply(&reply)
                        )
                    })?;
                    ensure(handled == 0, || {
                        "default closed never reaches a handler".to_string()
                    })?;
                    ensure(knocks.len() == 1, || {
                        format!(
                            "default closed files exactly one knock, filed {}",
                            knocks.len()
                        )
                    })?;
                    let knock = &knocks[0];
                    ensure(
                        knock.identity_hash == identity.address_hash.to_hex_string()
                            && knock.destination_hash == destination.to_hex_string()
                            && knock.name_hash == hex_lower(origin)
                            && knock.path_hash == path_hash,
                        || {
                            "the knock names the proven identity, the derived destination, the origin and the path".to_string()
                        },
                    )?;
                    let is_knock_path = path_hash == PathHash::of(KNOCK_PATH);
                    ensure(knock.data.is_some() == is_knock_path, || {
                        "the knock retains the body only when the path is /knock".to_string()
                    })?;
                    match &knock.data {
                        Some(data) => ensure(same_value(data, body), || {
                            "the retained body is the envelope's body".to_string()
                        }),
                        None => Ok(()),
                    }
                }
                Verdict::Allow => {
                    ensure(knocks.is_empty(), || {
                        "an allowed request files no knock".to_string()
                    })?;
                    let Reply::Value(value) = &reply else {
                        return Err(format!(
                            "an allowed request is answered with a value, got {}",
                            describe_reply(&reply)
                        ));
                    };
                    if path == STATUS_PATH {
                        ensure(handled == 1, || {
                            format!(
                                "the provided path runs its handler exactly once, ran {handled}"
                            )
                        })?;
                        return ensure(same_value(value, body), || {
                            "the handler's reply (the echoed body) is answered verbatim".to_string()
                        });
                    }
                    ensure(handled == 0, || {
                        "(c) only /status has a provider here; no other path may run it".to_string()
                    })?;
                    if path == KNOCK_PATH {
                        ensure(value.is_nil(), || {
                            format!(
                                "the dispatcher's own /knock handler answers nil to a trusted instance, got {value}"
                            )
                        })
                    } else {
                        ensure(
                            DispatchError::from_value(value)
                                == Some(DispatchError::NoProvider {
                                    path: path.to_string(),
                                }),
                            || {
                                format!(
                                    "a known path without a provider earns the no_provider map, got {value}"
                                )
                            },
                        )
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------------------
// Receipt: the propagation body pipeline against a reference model
// ---------------------------------------------------------------------------------------

/// Long enough for a seal, its replay and its re-encryption to meet in one sequence; a
/// debug-build seal and verify cost about a millisecond each, so this bounds the budget.
const MAX_EVENTS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Arbitrary)]
enum Signer {
    /// Trusted.
    A,
    /// Blocked.
    B,
    /// Known to nobody.
    C,
    /// Trusted; signs bodies that claim another source.
    F,
}

/// The oversize bound has no random event: a body above `MAX_FETCHED_MESSAGE_BYTES` costs
/// two debug-build SHA-256 passes over 128 KiB, and the corpus replays one every run.
#[derive(Debug, Arbitrary)]
enum Event {
    Garbage(Vec<u8>),
    Undersize(u8),
    WrongDestination {
        signer: Signer,
        content: Vec<u8>,
    },
    Honest {
        signer: Signer,
        content: Vec<u8>,
        known: bool,
    },
    Forged {
        signer: Signer,
        claimed: Signer,
        content: Vec<u8>,
        known: bool,
    },
    Flipped {
        signer: Signer,
        content: Vec<u8>,
        at: u16,
    },
    /// The exact bytes of an earlier event again.
    Replay(u8),
    /// An earlier event's signed message sealed again under a fresh ephemeral key: a new
    /// transient id carrying the same message id.
    Reencrypt(u8),
    /// Moves the bench clock forward by up to twice the deferral horizon, so a deferred
    /// body's budget can be spent within one sequence.
    Advance(u32),
}

impl Event {
    fn advance(secs: u32) -> Duration {
        let horizon = UNKNOWN_SOURCE_DEFERRAL_HORIZON.as_secs();
        Duration::from_secs(u64::from(secs) % (2 * horizon + 1))
    }
}

pub(super) struct Sequence(Vec<Event>);

impl<'a> Arbitrary<'a> for Sequence {
    fn arbitrary(u: &mut Unstructured<'a>) -> arbitrary::Result<Self> {
        let len = u.int_in_range(1..=MAX_EVENTS)?;
        (0..len)
            .map(|_| Event::arbitrary(u))
            .collect::<arbitrary::Result<Vec<_>>>()
            .map(Self)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SignerStanding {
    Trusted,
    Blocked,
    Unknown,
}

struct SignerKeys {
    core: CorePrivateIdentity,
    identity: Identity,
    delivery: AddressHash,
    standing: SignerStanding,
}

#[derive(Default)]
struct MutableKeys {
    known: Mutex<HashMap<AddressHash, Identity>>,
    calls: AtomicUsize,
}

impl MutableKeys {
    fn set_known(&self, signer: &SignerKeys, known: bool) {
        let mut map = self.known.lock().unwrap();
        if known {
            map.insert(signer.delivery, signer.identity);
        } else {
            map.remove(&signer.delivery);
        }
    }

    fn is_known(&self, source: &AddressHash) -> bool {
        self.known.lock().unwrap().contains_key(source)
    }
}

#[async_trait]
impl SourceKeys for MutableKeys {
    async fn identity_for(&self, source: &AddressHash) -> Result<Option<Identity>, RequestError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.known.lock().unwrap().get(source).copied())
    }
}

#[derive(Default)]
struct CountingSink {
    delivered: Mutex<Vec<[u8; 32]>>,
}

/// Takes every message: the receipt table the model follows has no other reader.
struct TakeAll;

impl HoldPolicy for TakeAll {
    fn leave_on_node(&self, _message: &InboundMessage) -> Option<String> {
        None
    }
}

impl InboundSink for CountingSink {
    fn deliver(&self, message: InboundMessage) -> Delivery {
        self.delivered.lock().unwrap().push(message.message_id);
        Delivery::Delivered
    }
}

/// A signed message and the ground truth the pipeline must rediscover about it.
#[derive(Clone)]
struct Sealed {
    wire: WireMessage,
    message_id: [u8; 32],
    source: AddressHash,
    signature_valid: bool,
    /// Of the claimed source, whose key the pipeline verifies against.
    standing: SignerStanding,
}

#[derive(Clone)]
struct Built {
    bytes: Vec<u8>,
    prefix_ok: bool,
    /// The bytes are an untampered seal of `sealed`.
    decrypts: bool,
    /// A flipped byte: `Undecryptable` is expected, `BadSignature` tolerated.
    tampered: bool,
    sealed: Option<Sealed>,
}

/// The per-body deferral record, as `FetchStore::defer` keeps it.
#[derive(Clone, Copy)]
struct Sighting {
    attempts: u8,
    first_seen: SystemTime,
}

/// What the spec's dedup and deferral state must be after each body.
#[derive(Default)]
struct Model {
    recorded: BTreeSet<[u8; 32]>,
    delivered: BTreeSet<[u8; 32]>,
    deferrals: BTreeMap<[u8; 32], Sighting>,
    delivered_log: Vec<[u8; 32]>,
}

impl Model {
    /// The "Recorded" column of the receipt table plus the deferral count and first sighting.
    fn apply(
        &mut self,
        transient: [u8; 32],
        outcome: &BodyOutcome,
        message_id: Option<[u8; 32]>,
        now: SystemTime,
    ) {
        match outcome {
            BodyOutcome::Delivered | BodyOutcome::Presence => {
                self.record(transient);
                let id = message_id.expect("a delivered body was sealed here");
                self.delivered.insert(id);
                self.delivered_log.push(id);
            }
            BodyOutcome::Deferred { attempts, .. } => {
                self.deferrals
                    .entry(transient)
                    .or_insert(Sighting {
                        attempts: 0,
                        first_seen: now,
                    })
                    .attempts = *attempts;
            }
            BodyOutcome::Discarded(
                Discard::Oversize { .. }
                | Discard::Undersize { .. }
                | Discard::Duplicate
                | Discard::UnknownSource { .. },
            ) => {}
            BodyOutcome::Discarded(_) => self.record(transient),
            BodyOutcome::LeftForSession => {}
        }
    }

    fn record(&mut self, transient: [u8; 32]) {
        self.deferrals.remove(&transient);
        self.recorded.insert(transient);
    }
}

/// The stage of 11.4 at which a body stopped; `Delivered` when none did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Stage {
    Bounds,
    TransientDedup,
    Prefix,
    Decrypt,
    MessageDedup,
    SourceKey,
    Signature,
    Standing,
    Delivered,
}

struct Bench {
    keys: MutableKeys,
    sink: CountingSink,
    store: FetchStore,
    model: Model,
    now: SystemTime,
    delivered_outcomes: usize,
}

/// One recipient, four signers and one trust list, minted once per target run.
pub(super) struct ReceiptFixture {
    rt: Runtime,
    recipient: CorePrivateIdentity,
    recipient_identity: Identity,
    delivery: AddressHash,
    signers: [SignerKeys; 4],
    trust: Arc<TrustStore>,
    now: SystemTime,
    stores: AtomicU64,
    seal_rng: Mutex<SplitMix>,
    tmp: TempDir,
}

impl ReceiptFixture {
    pub(super) fn new(rng: &mut SplitMix) -> Self {
        let recipient = CorePrivateIdentity::new_from_rand(&mut *rng);
        let recipient_identity = to_transport_identity(recipient.as_identity());
        let mut keys = |standing| {
            let core = CorePrivateIdentity::new_from_rand(&mut *rng);
            let identity = to_transport_identity(core.as_identity());
            SignerKeys {
                delivery: lxmf_delivery_hash(&identity),
                core,
                identity,
                standing,
            }
        };
        let signers = [
            keys(SignerStanding::Trusted),
            keys(SignerStanding::Blocked),
            keys(SignerStanding::Unknown),
            keys(SignerStanding::Trusted),
        ];
        let hex = |signer: &SignerKeys| signer.identity.address_hash.to_hex_string();
        let (trust, tmp) = TrustList::default()
            .identity(&hex(&signers[0]), true)
            .identity(&hex(&signers[3]), true)
            .block(&hex(&signers[1]))
            .open("fuzz-receipt");
        Self {
            rt: runtime(),
            delivery: lxmf_delivery_hash(&recipient_identity),
            recipient,
            recipient_identity,
            signers,
            trust,
            now: fixed_now(),
            stores: AtomicU64::new(0),
            seal_rng: Mutex::new(rng.fork()),
            tmp,
        }
    }

    fn signer(&self, signer: Signer) -> &SignerKeys {
        &self.signers[signer as usize]
    }

    fn bench(&self) -> Bench {
        let n = self.stores.fetch_add(1, Ordering::SeqCst);
        let store =
            FetchStore::load(self.tmp.path.join(format!("store-{n}.json")), self.now).unwrap();
        Bench {
            keys: MutableKeys::default(),
            sink: CountingSink::default(),
            store,
            model: Model::default(),
            now: self.now,
            delivered_outcomes: 0,
        }
    }

    /// An unsigned message to the recipient naming `claimed` as its source.
    fn wire_to(&self, claimed: &AddressHash, content: &[u8]) -> WireMessage {
        let mut source = [0u8; 16];
        source.copy_from_slice(claimed.as_slice());
        let mut destination = [0u8; 16];
        destination.copy_from_slice(self.delivery.as_slice());
        WireMessage::new(
            destination,
            source,
            Payload::new(
                1_700_000_000.5,
                Some(content.to_vec()),
                Some(b"hello".to_vec()),
                Some(Value::Map(vec![])),
                None,
            ),
        )
    }

    /// `wire` as a node serves it: `destination hash || encrypted message`, under an
    /// ephemeral key drawn from the fixture's seeded stream.
    fn seal(&self, wire: &WireMessage) -> Vec<u8> {
        let rng = self.seal_rng.lock().unwrap().fork();
        wire.pack_propagation_transient_with_rng(&to_core_identity(&self.recipient_identity), rng)
            .unwrap()
            .0
    }

    fn opaque(&self, bytes: Vec<u8>) -> Built {
        let prefix_ok = bytes.len() >= ADDRESS_HASH_SIZE
            && bytes[..ADDRESS_HASH_SIZE] == *self.delivery.as_slice();
        Built {
            bytes,
            prefix_ok,
            decrypts: false,
            tampered: false,
            sealed: None,
        }
    }

    /// A body signed by `signer` that names `claimed` as its source.
    fn signed(&self, signer: Signer, claimed: Signer, content: &[u8]) -> Built {
        let signer = self.signer(signer);
        let claimed = self.signer(claimed);
        let mut wire = self.wire_to(&claimed.delivery, content);
        wire.sign(&signer.core).unwrap();
        let message_id = wire.try_message_id().unwrap();
        let bytes = self.seal(&wire);
        Built {
            bytes,
            prefix_ok: true,
            decrypts: true,
            tampered: false,
            sealed: Some(Sealed {
                wire,
                message_id,
                source: claimed.delivery,
                signature_valid: signer.delivery == claimed.delivery,
                standing: claimed.standing,
            }),
        }
    }

    /// The body for `event`, with the key table set as the event says; `None` for a clock
    /// advance or a reference to an event that does not exist or cannot be re-sealed.
    fn build(&self, event: &Event, built: &[Built], keys: &MutableKeys) -> Option<Built> {
        Some(match event {
            Event::Garbage(bytes) => self.opaque(bytes.clone()),
            Event::Undersize(n) => {
                self.opaque(vec![0x5a; usize::from(*n) % MIN_FETCHED_MESSAGE_BYTES])
            }
            Event::WrongDestination { signer, content } => {
                let mut body = self.signed(*signer, *signer, content);
                body.bytes[0] ^= 0xff;
                body.prefix_ok = false;
                body.decrypts = false;
                body
            }
            Event::Honest {
                signer,
                content,
                known,
            } => {
                keys.set_known(self.signer(*signer), *known);
                self.signed(*signer, *signer, content)
            }
            Event::Forged {
                signer,
                claimed,
                content,
                known,
            } => {
                keys.set_known(self.signer(*claimed), *known);
                self.signed(*signer, *claimed, content)
            }
            Event::Flipped {
                signer,
                content,
                at,
            } => {
                let mut body = self.signed(*signer, *signer, content);
                let at = usize::from(*at) % body.bytes.len();
                body.bytes[at] ^= 0x01;
                body.prefix_ok = at >= ADDRESS_HASH_SIZE;
                body.decrypts = false;
                body.tampered = true;
                body
            }
            Event::Replay(i) => {
                let earlier = built.get(usize::from(*i) % built.len().max(1))?;
                earlier.clone()
            }
            Event::Reencrypt(i) => {
                let earlier = built.get(usize::from(*i) % built.len().max(1))?;
                let sealed = earlier.sealed.clone()?;
                Built {
                    bytes: self.seal(&sealed.wire),
                    prefix_ok: true,
                    decrypts: true,
                    tampered: false,
                    sealed: Some(sealed),
                }
            }
            Event::Advance(_) => return None,
        })
    }

    /// The first failing stage of 11.4 for `built` given the model's state at `now`.
    fn predict(
        &self,
        model: &Model,
        built: &Built,
        transient: &[u8; 32],
        source_known: bool,
        now: SystemTime,
    ) -> (BodyOutcome, Stage) {
        let len = built.bytes.len();
        if len > MAX_FETCHED_MESSAGE_BYTES {
            return (
                BodyOutcome::Discarded(Discard::Oversize { len }),
                Stage::Bounds,
            );
        }
        if len < MIN_FETCHED_MESSAGE_BYTES {
            return (
                BodyOutcome::Discarded(Discard::Undersize { len }),
                Stage::Bounds,
            );
        }
        if model.recorded.contains(transient) {
            return (
                BodyOutcome::Discarded(Discard::Duplicate),
                Stage::TransientDedup,
            );
        }
        if !built.prefix_ok {
            return (
                BodyOutcome::Discarded(Discard::Undecryptable(
                    "addressed to another session".to_string(),
                )),
                Stage::Prefix,
            );
        }
        let sealed = match &built.sealed {
            Some(sealed) if built.decrypts => sealed,
            _ => {
                return (
                    BodyOutcome::Discarded(Discard::Undecryptable(String::new())),
                    Stage::Decrypt,
                );
            }
        };
        if model.delivered.contains(&sealed.message_id) {
            return (
                BodyOutcome::Discarded(Discard::Duplicate),
                Stage::MessageDedup,
            );
        }
        if !source_known {
            let earlier = model.deferrals.get(transient).copied();
            if let Some(Sighting {
                attempts,
                first_seen,
            }) = earlier
                && attempts >= MAX_UNKNOWN_SOURCE_DEFERRALS
                && now.duration_since(first_seen).unwrap_or_default()
                    >= UNKNOWN_SOURCE_DEFERRAL_HORIZON
            {
                return (
                    BodyOutcome::Discarded(Discard::UnknownSourceBudgetSpent),
                    Stage::SourceKey,
                );
            }
            return (
                BodyOutcome::Deferred {
                    attempts: earlier.map_or(0, |s| s.attempts).saturating_add(1),
                    // `MutableKeys` keeps the default `ask_for_source`: no fuzz body is asked for.
                    asked: false,
                },
                Stage::SourceKey,
            );
        }
        if !sealed.signature_valid {
            return (
                BodyOutcome::Discarded(Discard::BadSignature),
                Stage::Signature,
            );
        }
        match sealed.standing {
            SignerStanding::Unknown => (
                BodyOutcome::Discarded(Discard::UntrustedSource),
                Stage::Standing,
            ),
            SignerStanding::Blocked => (
                BodyOutcome::Discarded(Discard::BlockedSource),
                Stage::Standing,
            ),
            SignerStanding::Trusted => (BodyOutcome::Delivered, Stage::Delivered),
        }
    }

    /// Runs one body through the real pipeline and holds the outcome, the collaborator
    /// counters and the store to the model; returns what the pipeline said.
    fn run_event(&self, bench: &mut Bench, built: &Built) -> Result<BodyOutcome, String> {
        let transient: [u8; 32] = Sha256::digest(&built.bytes).into();
        let source_known = built
            .sealed
            .as_ref()
            .is_some_and(|sealed| bench.keys.is_known(&sealed.source));
        let (mut expected, mut stage) =
            self.predict(&bench.model, built, &transient, source_known, bench.now);
        let calls_before = bench.keys.calls.load(Ordering::SeqCst);
        let deliveries_before = bench.sink.delivered.lock().unwrap().len();
        let pipeline = BodyPipeline {
            recipient: &self.recipient,
            delivery: self.delivery,
            keys: &bench.keys,
            trust: &self.trust,
            sink: &bench.sink,
            hold: &TakeAll,
            node: "fuzz",
            asked: Default::default(),
            cancel: Default::default(),
        };
        let observed = self
            .rt
            .block_on(pipeline.process(&built.bytes, &mut bench.store, bench.now))
            .map_err(|err| format!("process returned a transport error for a local body: {err}"))?;
        if built.tampered && observed == BodyOutcome::Discarded(Discard::BadSignature) {
            expected = observed.clone();
            stage = Stage::Signature;
        }
        let key_lookups = bench.keys.calls.load(Ordering::SeqCst) - calls_before;
        let deliveries = bench.sink.delivered.lock().unwrap().len() - deliveries_before;
        let matches = match (&expected, &observed) {
            (
                BodyOutcome::Discarded(Discard::Undecryptable(_)),
                BodyOutcome::Discarded(Discard::Undecryptable(_)),
            ) if stage == Stage::Decrypt => true,
            _ => expected == observed,
        };
        let handed_over = matches!(observed, BodyOutcome::Delivered | BodyOutcome::Presence);
        ensure(matches, || {
            let invariant = if handed_over {
                "(ii) Delivered or Presence implies every prior stage passed"
            } else {
                "(i) the outcome is the first failing stage of 11.4"
            };
            format!("{invariant}: expected {expected:?} at stage {stage:?}, observed {observed:?}")
        })?;
        ensure(
            key_lookups == usize::from(stage >= Stage::SourceKey),
            || {
                format!(
                    "(iii) the key lookup runs exactly when stages 1-5 passed and never after a discard before it: stage {stage:?}, lookups {key_lookups}"
                )
            },
        )?;
        ensure(deliveries == usize::from(handed_over), || {
            format!(
                "(iii) the sink is reached by a delivered body once and by no discard or deferral: {observed:?}, deliveries {deliveries}"
            )
        })?;
        if handed_over {
            bench.delivered_outcomes += 1;
        }
        let message_id = built.sealed.as_ref().map(|sealed| sealed.message_id);
        bench
            .model
            .apply(transient, &observed, message_id, bench.now);
        ensure(
            bench.store.contains(&transient) == bench.model.recorded.contains(&transient),
            || {
                format!(
                    "receipt Recorded column: after {observed:?} the transient id must be recorded={}",
                    bench.model.recorded.contains(&transient)
                )
            },
        )?;
        if let Some(message_id) = message_id {
            ensure(
                bench.store.was_delivered(&message_id)
                    == bench.model.delivered.contains(&message_id),
                || {
                    format!(
                        "the delivered set holds a message id exactly once it was delivered; after {observed:?} expected {}",
                        bench.model.delivered.contains(&message_id)
                    )
                },
            )?;
        }
        Ok(observed)
    }
}

/// The kind byte a `receipt/` corpus file starts with: one body, replayed as a `Garbage`
/// event on a fresh bench.
pub(super) const RECEIPT_BODY: u8 = 0x00;
/// The kind byte for the `Unstructured` bytes a whole `Sequence` is shaped from, which is
/// what a random-iteration violation writes.
pub(super) const RECEIPT_SEQUENCE: u8 = 0x01;

pub(super) fn check_receipt_file(fx: &ReceiptFixture, bytes: &[u8]) -> Result<(), String> {
    match bytes.split_first() {
        Some((&RECEIPT_BODY, body)) => check_receipt_body(fx, body),
        Some((&RECEIPT_SEQUENCE, rest)) => {
            let sequence =
                Sequence::arbitrary_take_rest(Unstructured::new(rest)).map_err(|err| {
                    format!("the bytes after the kind byte must shape a Sequence: {err}")
                })?;
            check_receipt_sequence(fx, sequence)
        }
        Some((other, _)) => Err(format!("unknown receipt corpus kind {other:#04x}")),
        None => Err("a receipt corpus file starts with its kind byte".to_string()),
    }
}

fn check_receipt_body(fx: &ReceiptFixture, bytes: &[u8]) -> Result<(), String> {
    let mut bench = fx.bench();
    let built = fx.opaque(bytes.to_vec());
    fx.run_event(&mut bench, &built).map(drop)
}

/// Every body of `sequence` through `bench` in order; the outcomes of the bodies that were
/// built, since a clock advance and a dangling reference build none.
fn run_sequence(
    fx: &ReceiptFixture,
    bench: &mut Bench,
    sequence: &Sequence,
) -> Result<Vec<BodyOutcome>, String> {
    let mut built: Vec<Built> = Vec::new();
    let mut outcomes = Vec::new();
    for event in &sequence.0 {
        if let Event::Advance(secs) = event {
            bench.now += Event::advance(*secs);
            continue;
        }
        let Some(body) = fx.build(event, &built, &bench.keys) else {
            continue;
        };
        let outcome = fx
            .run_event(bench, &body)
            .map_err(|what| format!("event {event:?}: {what}"))?;
        outcomes.push(outcome);
        built.push(body);
    }
    Ok(outcomes)
}

pub(super) fn check_receipt_sequence(
    fx: &ReceiptFixture,
    sequence: Sequence,
) -> Result<(), String> {
    let mut bench = fx.bench();
    run_sequence(fx, &mut bench, &sequence)?;
    let delivered = bench.sink.delivered.lock().unwrap();
    ensure(
        delivered.len() == bench.delivered_outcomes && *delivered == bench.model.delivered_log,
        || {
            format!(
                "(iv) the sink count equals the number of Delivered outcomes over the sequence: sink {}, delivered {}",
                delivered.len(),
                bench.delivered_outcomes
            )
        },
    )
}

/// Deferral end to end: a body whose source has no key is deferred on three sightings
/// and on a fourth still short of the heartbeat, discarded on the first sighting a
/// heartbeat after the first, and a duplicate from then on. The oracle's prediction and the
/// pipeline's verdict must agree at every step, so this also proves the model's budget leg
/// is reachable.
pub(super) fn check_receipt_deferral_budget(fx: &ReceiptFixture) -> Result<(), String> {
    let horizon = u32::try_from(UNKNOWN_SOURCE_DEFERRAL_HORIZON.as_secs()).unwrap();
    let sequence = Sequence(vec![
        Event::Honest {
            signer: Signer::C,
            content: b"no key for me yet".to_vec(),
            known: false,
        },
        Event::Replay(0),
        Event::Replay(0),
        Event::Advance(horizon - 1),
        Event::Replay(0),
        Event::Advance(1),
        Event::Replay(0),
        Event::Replay(0),
    ]);
    let mut bench = fx.bench();
    let outcomes = run_sequence(fx, &mut bench, &sequence)?;
    let expected = [
        BodyOutcome::Deferred {
            attempts: 1,
            asked: false,
        },
        BodyOutcome::Deferred {
            attempts: 2,
            asked: false,
        },
        BodyOutcome::Deferred {
            attempts: 3,
            asked: false,
        },
        BodyOutcome::Deferred {
            attempts: 4,
            asked: false,
        },
        BodyOutcome::Discarded(Discard::UnknownSourceBudgetSpent),
        BodyOutcome::Discarded(Discard::Duplicate),
    ];
    ensure(outcomes == expected, || {
        format!(
            "three sightings and a heartbeat spend the budget: expected {expected:?}, got {outcomes:?}"
        )
    })
}

// ---------------------------------------------------------------------------------------
// Codecs: every refusal is one the spec names; every accepted value re-encodes stably
// ---------------------------------------------------------------------------------------

pub(super) const TAG_CARD: u8 = 0x01;
pub(super) const TAG_BODY: u8 = 0x02;
const TAG_INTRO: u8 = 0x03;
pub(super) const TAG_ANNOUNCE: u8 = 0x04;
pub(super) const TAG_PEER_FIELDS: u8 = 0x05;
pub(super) const TAG_KNOCK_FIELDS: u8 = 0x06;
pub(super) const TAG_REFUSAL_CODE: u8 = 0x07;
const TAG_VERSION_REFUSAL: u8 = 0x08;
const TAG_DISPATCH_ERROR: u8 = 0x09;
pub(super) const TAG_PENDING: u8 = 0x0a;
pub(super) const TAG_WIRE_PATH: u8 = 0x0b;
pub(super) const TAG_LIST_PAGE: u8 = 0x0c;
pub(super) const TAG_FETCH_REPLY: u8 = 0x0d;
pub(super) const TAG_ACCESS_REPLY: u8 = 0x0e;
pub(super) const TAG_ACCESS_FIELDS: u8 = 0x0f;
pub(super) const TAG_ACCESS_REQUEST: u8 = 0x10;
pub(super) const TAG_ARTIFACT_REQUEST: u8 = 0x11;
pub(super) const TAG_ARTIFACT_LIST_PAGE: u8 = 0x12;
pub(super) const TAG_ARTIFACT_MANIFEST: u8 = 0x13;
pub(super) const TAG_ARTIFACT_FILE_REPLY: u8 = 0x14;
/// Every tag, for the README table check.
pub(super) const CODEC_TAGS: [u8; 20] = [
    TAG_CARD,
    TAG_BODY,
    TAG_INTRO,
    TAG_ANNOUNCE,
    TAG_PEER_FIELDS,
    TAG_KNOCK_FIELDS,
    TAG_REFUSAL_CODE,
    TAG_VERSION_REFUSAL,
    TAG_DISPATCH_ERROR,
    TAG_PENDING,
    TAG_WIRE_PATH,
    TAG_LIST_PAGE,
    TAG_FETCH_REPLY,
    TAG_ACCESS_REPLY,
    TAG_ACCESS_FIELDS,
    TAG_ACCESS_REQUEST,
    TAG_ARTIFACT_REQUEST,
    TAG_ARTIFACT_LIST_PAGE,
    TAG_ARTIFACT_MANIFEST,
    TAG_ARTIFACT_FILE_REPLY,
];

pub(super) struct CodecFixture {
    tmp: TempDir,
    now: SystemTime,
}

impl CodecFixture {
    pub(super) fn new() -> Self {
        Self {
            tmp: TempDir::new("fuzz-codecs"),
            now: fixed_now(),
        }
    }
}

fn tagged(tag: u8, payload: Vec<u8>) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 1);
    out.push(tag);
    out.extend_from_slice(&payload);
    out
}

/// One input per sub-target, the jsonl loader one time in eight since it touches the disk.
#[derive(Debug, Arbitrary)]
pub(super) struct CodecBundle {
    card: CardGen,
    body: BodyGen,
    intro: IntroGen,
    announce: AnnounceGen,
    peer_fields: FieldsGen,
    knock_fields: FieldsGen,
    refusal_code: CodeGen,
    version_refusal: VersionRefusalGen,
    dispatch_error: DispatchErrorGen,
    pending: Unlikely<JsonlGen>,
    wire_path: WirePathGen,
    list_page: ListPageGen,
    fetch_reply: FetchReplyGen,
    access_reply: AccessReplyGen,
    access_fields: AccessFieldsGen,
    access_request: AccessRequestGen,
    artifact_request: ArtifactRequestGen,
    artifact_list_page: ArtifactListPageGen,
    artifact_manifest: ManifestReplyGen,
    artifact_file_reply: ArtifactFileReplyGen,
}

impl CodecBundle {
    pub(super) fn into_tagged_inputs(self) -> Vec<Vec<u8>> {
        let mut inputs = vec![
            tagged(TAG_CARD, packed(&self.card.into_value())),
            tagged(TAG_BODY, packed(&self.body.into_value())),
            tagged(TAG_INTRO, packed(&self.intro.into_value())),
            tagged(TAG_ANNOUNCE, self.announce.into_bytes()),
            tagged(TAG_PEER_FIELDS, packed(&self.peer_fields.into_value())),
            tagged(TAG_KNOCK_FIELDS, packed(&self.knock_fields.into_value())),
            tagged(TAG_REFUSAL_CODE, packed(&self.refusal_code.into_value())),
            tagged(
                TAG_VERSION_REFUSAL,
                packed(&self.version_refusal.into_value()),
            ),
            tagged(
                TAG_DISPATCH_ERROR,
                packed(&self.dispatch_error.into_value()),
            ),
            tagged(TAG_WIRE_PATH, self.wire_path.into_text().into_bytes()),
            tagged(TAG_LIST_PAGE, packed(&self.list_page.into_value())),
            tagged(TAG_FETCH_REPLY, packed(&self.fetch_reply.into_value())),
            tagged(TAG_ACCESS_REPLY, packed(&self.access_reply.into_value())),
            tagged(TAG_ACCESS_FIELDS, packed(&self.access_fields.into_value())),
            tagged(
                TAG_ACCESS_REQUEST,
                packed(&self.access_request.into_value()),
            ),
            tagged(
                TAG_ARTIFACT_REQUEST,
                packed(&self.artifact_request.into_value()),
            ),
            tagged(
                TAG_ARTIFACT_LIST_PAGE,
                packed(&self.artifact_list_page.into_value()),
            ),
            tagged(
                TAG_ARTIFACT_MANIFEST,
                packed(&self.artifact_manifest.into_value()),
            ),
            tagged(
                TAG_ARTIFACT_FILE_REPLY,
                packed(&self.artifact_file_reply.into_value()),
            ),
        ];
        if let Some(pending) = self.pending.0 {
            inputs.push(tagged(TAG_PENDING, pending.into_text().into_bytes()));
        }
        inputs
    }
}

/// Random inputs are `packed` values under the depth clamp, so they always decode; only a
/// damaged corpus file reaches the `None` arm, and that is a violation, not a pass.
fn with_value(payload: &[u8], check: fn(&Value) -> Result<(), String>) -> Result<(), String> {
    match unpack_whole(payload) {
        Some(value) => check(&value),
        None => Err(
            "a codec payload must be exactly one msgpack value within the nesting budget; this one did not decode"
                .to_string(),
        ),
    }
}

/// A tag byte selecting the sub-target, then that decoder's wire bytes.
pub(super) fn check_codec_bytes(fx: &CodecFixture, bytes: &[u8]) -> Result<(), String> {
    let Some((tag, payload)) = bytes.split_first() else {
        return Err("a codec input starts with its sub-target tag byte".to_string());
    };
    match *tag {
        TAG_CARD => with_value(payload, check_card),
        TAG_BODY => with_value(payload, check_body),
        TAG_INTRO => with_value(payload, check_intro),
        TAG_ANNOUNCE => check_announce(payload),
        TAG_PEER_FIELDS => with_value(payload, check_peer_fields),
        TAG_KNOCK_FIELDS => with_value(payload, check_knock_fields),
        TAG_REFUSAL_CODE => with_value(payload, check_refusal_code),
        TAG_VERSION_REFUSAL => with_value(payload, check_version_refusal),
        TAG_DISPATCH_ERROR => with_value(payload, check_dispatch_error),
        TAG_PENDING => check_pending(fx, payload),
        TAG_WIRE_PATH => check_wire_path(payload),
        TAG_LIST_PAGE => with_value(payload, check_list_page),
        TAG_FETCH_REPLY => with_value(payload, check_fetch_reply),
        TAG_ACCESS_REPLY => with_value(payload, check_access_reply),
        TAG_ACCESS_FIELDS => with_value(payload, check_access_fields),
        TAG_ACCESS_REQUEST => with_value(payload, check_access_request),
        TAG_ARTIFACT_REQUEST => with_value(payload, check_artifact_request),
        TAG_ARTIFACT_LIST_PAGE => with_value(payload, check_artifact_list_page),
        TAG_ARTIFACT_MANIFEST => with_value(payload, check_artifact_manifest),
        TAG_ARTIFACT_FILE_REPLY => with_value(payload, check_artifact_file_reply),
        other => Err(format!("unknown codec tag {other:#04x}")),
    }
}

// --- status card -----------------------------------------------------------------------

#[derive(Debug, Arbitrary)]
struct StateGen {
    code: Likely<UintField>,
    since_secs: Unlikely<UintField>,
    shape: Shape,
    replace: Unlikely<Scalar>,
}

#[derive(Debug, Arbitrary)]
struct RepoGen {
    name: Likely<TextField>,
    branch: Unlikely<TextField>,
    shape: Shape,
    replace: Unlikely<Scalar>,
}

#[derive(Debug, Arbitrary)]
struct TodoGen {
    goal: Unlikely<TextField>,
    done: Likely<UintField>,
    total: Likely<UintField>,
    shape: Shape,
    replace: Unlikely<Scalar>,
}

fn sub_map(map: Value, replace: Unlikely<Scalar>) -> Value {
    replace.0.map_or(map, Scalar::into_value)
}

#[derive(Debug, Arbitrary)]
struct CardGen {
    v: Likely<Version1>,
    display_name: Unlikely<TextField>,
    objective: Unlikely<TextField>,
    state: Likely<StateGen>,
    repo: Unlikely<RepoGen>,
    todo: Unlikely<TodoGen>,
    snapshot_age_secs: Unlikely<UintField>,
    served_at_secs: Likely<UintField>,
    shape: Shape,
    replace: Unlikely<ArbValue>,
}

impl CardGen {
    fn into_value(self) -> Value {
        let state = |state: StateGen| {
            let map = state.shape.map(vec![
                (key("code"), present(state.code, uint)),
                (key("since_secs"), rare(state.since_secs, uint)),
            ]);
            sub_map(map, state.replace)
        };
        let repo = |repo: RepoGen| {
            let map = repo.shape.map(vec![
                (key("name"), present(repo.name, text)),
                (key("branch"), rare(repo.branch, text)),
            ]);
            sub_map(map, repo.replace)
        };
        let todo = |todo: TodoGen| {
            let map = todo.shape.map(vec![
                (key("goal"), rare(todo.goal, text)),
                (key("done"), present(todo.done, uint)),
                (key("total"), present(todo.total, uint)),
            ]);
            sub_map(map, todo.replace)
        };
        let map = self.shape.map(vec![
            (key("v"), present(self.v, version1)),
            (key("display_name"), rare(self.display_name, text)),
            (key("objective"), rare(self.objective, text)),
            (key("state"), present(self.state, state)),
            (key("repo"), rare(self.repo, repo)),
            (key("todo"), rare(self.todo, todo)),
            (key("snapshot_age_secs"), rare(self.snapshot_age_secs, uint)),
            (key("served_at_secs"), present(self.served_at_secs, uint)),
        ]);
        or_replaced(map, self.replace)
    }
}

#[derive(Debug)]
enum CardClass {
    Malformed,
    Unsupported(u64),
    /// `v` = 1 in a map: a card or a `Malformed` refusal of some later field.
    Readable,
}

/// Not a map, or the first `v` missing, nil, not a `uint` or 0, is malformed; `v` above
/// `STATUS_CARD_VERSION` is the version refusal (first wins).
fn expect_card(value: &Value) -> CardClass {
    let Some(entries) = value.as_map() else {
        return CardClass::Malformed;
    };
    match first(entries, "v").and_then(Value::as_u64) {
        None | Some(0) => CardClass::Malformed,
        Some(found) if found > STATUS_CARD_VERSION => CardClass::Unsupported(found),
        Some(_) => CardClass::Readable,
    }
}

fn check_card(value: &Value) -> Result<(), String> {
    let observed = StatusCard::from_value(value);
    match (expect_card(value), &observed) {
        (CardClass::Malformed, Err(StatusError::Malformed(_))) => Ok(()),
        (
            CardClass::Unsupported(found),
            Err(StatusError::UnsupportedVersion {
                found: seen,
                supported,
            }),
        ) => ensure(*seen == found && *supported == STATUS_CARD_VERSION, || {
            format!(
                "card version refusal names found={found} supported={STATUS_CARD_VERSION}, got {observed:?}"
            )
        }),
        (CardClass::Readable, Err(StatusError::Malformed(_))) => Ok(()),
        (CardClass::Readable, Ok(card)) => {
            let entries = value
                .as_map()
                .ok_or_else(|| "a Readable card is a map".to_string())?;
            numbers_as_sent(entries, card)?;
            let reencoded = card.to_value();
            ensure(
                StatusCard::from_value(&reencoded) == Ok(card.clone()),
                || {
                    format!(
                        "card decode(encode(card)) must equal card; card {card:?}, re-read {:?}",
                        StatusCard::from_value(&reencoded)
                    )
                },
            )?;
            ensure(packed(&reencoded) == packed(&card.to_value()), || {
                "encoding a card twice must give the same bytes".to_string()
            })?;
            no_duplicate_keys(&reencoded)
        }
        (class, observed) => Err(format!(
            "card: the predicate says {class:?}, the decoder says {observed:?}"
        )),
    }
}

/// The card's numbers against the generated input: `state.code`, `since_secs`,
/// `snapshot_age_secs` and `served_at_secs` are kept verbatim, while `todo.done` and
/// `todo.total` saturate to `u32::MAX`. A value that is nil or not a uint is the decoder's
/// call and is not checked here.
fn numbers_as_sent(entries: &[(Value, Value)], card: &StatusCard) -> Result<(), String> {
    let sent_u64 = |map: &str, key: &str| {
        first(entries, map)
            .and_then(Value::as_map)
            .and_then(|nested| first(nested, key))
            .and_then(Value::as_u64)
    };
    let top_u64 = |key: &str| first(entries, key).and_then(Value::as_u64);
    let kept = [
        (
            "state.code",
            sent_u64("state", "code"),
            Some(card.state.code),
        ),
        (
            "state.since_secs",
            sent_u64("state", "since_secs"),
            card.state.since_secs,
        ),
        (
            "snapshot_age_secs",
            top_u64("snapshot_age_secs"),
            card.snapshot_age_secs,
        ),
        (
            "served_at_secs",
            top_u64("served_at_secs"),
            Some(card.served_at_secs),
        ),
    ];
    for (field, sent, decoded) in kept {
        let Some(sent) = sent else {
            continue;
        };
        ensure(decoded == Some(sent), || {
            format!("card `{field}` {sent} must be kept as sent, got {decoded:?}")
        })?;
    }
    let todo = card.todo.as_ref();
    let todo_fields = [
        ("done", todo.map(|todo| todo.done)),
        ("total", todo.map(|todo| todo.total)),
    ];
    for (key, decoded) in todo_fields {
        let Some(sent) = sent_u64("todo", key) else {
            continue;
        };
        let saturated = u32::try_from(sent).unwrap_or(u32::MAX);
        ensure(decoded == Some(saturated), || {
            format!("card `todo.{key}` {sent} must read as {saturated}, got {decoded:?}")
        })?;
    }
    Ok(())
}

// --- wire path (the file part name grammar) --------------------------------------------

/// The rule ids `WirePath::parse` may refuse with, as the `invalid_path` reply carries
/// them; a new rule is a wire vocabulary change and lands here deliberately.
pub(super) const WIRE_PATH_RULES: [&str; 14] = [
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
];

/// One run of a generated path: plain name characters, the separators and punctuation
/// the rules look at, characters from the ranges that trip NFC, the invisible and the
/// control checks, and the names Windows reserves.
#[derive(Debug, Arbitrary)]
enum PathPiece {
    Word(u8, u8),
    Slash,
    Backslash,
    Colon,
    Dot,
    DotDot,
    Space,
    Control(u8),
    Latin(u8),
    Combining(u8),
    Cjk(u8),
    Invisible(u8),
    Reserved(u8),
    Any(char),
}

impl PathPiece {
    fn push_onto(self, text: &mut String) {
        const WORD: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_-";
        const CONTROLS: [char; 4] = ['\0', '\u{7}', '\n', '\u{7f}'];
        const LATIN: [char; 4] = ['\u{e9}', '\u{fc}', '\u{f1}', '\u{c5}'];
        const COMBINING: [char; 3] = ['\u{301}', '\u{308}', '\u{30a}'];
        const CJK: [char; 3] = ['\u{4e2d}', '\u{6587}', '\u{3042}'];
        const INVISIBLE: [char; 5] = ['\u{200B}', '\u{200D}', '\u{202E}', '\u{2028}', '\u{FEFF}'];
        const RESERVED: [&str; 6] = ["CON", "con", "NUL", "COM1", "lpt9", "AUX"];
        match self {
            Self::Word(start, len) => {
                let start = usize::from(start) % WORD.len();
                for i in 0..usize::from(len % 8) + 1 {
                    text.push(char::from(WORD[(start + i) % WORD.len()]));
                }
            }
            Self::Slash => text.push('/'),
            Self::Backslash => text.push('\\'),
            Self::Colon => text.push(':'),
            Self::Dot => text.push('.'),
            Self::DotDot => text.push_str(".."),
            Self::Space => text.push(' '),
            Self::Control(i) => text.push(CONTROLS[usize::from(i) % CONTROLS.len()]),
            Self::Latin(i) => text.push(LATIN[usize::from(i) % LATIN.len()]),
            Self::Combining(i) => text.push(COMBINING[usize::from(i) % COMBINING.len()]),
            Self::Cjk(i) => text.push(CJK[usize::from(i) % CJK.len()]),
            Self::Invisible(i) => text.push(INVISIBLE[usize::from(i) % INVISIBLE.len()]),
            Self::Reserved(i) => text.push_str(RESERVED[usize::from(i) % RESERVED.len()]),
            Self::Any(c) => text.push(c),
        }
    }
}

/// A path from pieces, or one built to straddle the byte or the segment cap.
#[derive(Debug, Arbitrary)]
enum WirePathGen {
    Pieces(Vec<PathPiece>),
    Long(u8),
    ManySegments(u8),
}

impl WirePathGen {
    fn into_text(self) -> String {
        match self {
            Self::Pieces(pieces) => {
                let mut text = String::new();
                for piece in pieces.into_iter().take(4 * MAX_CHILDREN) {
                    piece.push_onto(&mut text);
                }
                text
            }
            Self::Long(n) => "a".repeat(WIRE_PATH_MAX_BYTES - 2 + usize::from(n) % 4),
            Self::ManySegments(n) => {
                vec!["a"; WIRE_PATH_MAX_SEGMENTS - 2 + usize::from(n) % 4].join("/")
            }
        }
    }
}

/// Every refusal names a rule in `WIRE_PATH_RULES`; every accepted path is relative, has
/// no empty, `.` or `..` segment, and maps to a path of plain components only, one per
/// segment, so what the inbox joins under its root is what the peer named.
fn check_wire_path(payload: &[u8]) -> Result<(), String> {
    let Ok(text) = std::str::from_utf8(payload) else {
        return Err("a wire path payload is UTF-8 text; this one did not decode".to_string());
    };
    match WirePath::parse(text) {
        Err(invalid) => ensure(WIRE_PATH_RULES.contains(&invalid.rule), || {
            format!(
                "wire path: `{}` is not one of the {} rule ids the grammar names",
                invalid.rule,
                WIRE_PATH_RULES.len()
            )
        }),
        Ok(path) => {
            ensure(
                path.segments()
                    .all(|segment| !matches!(segment, "" | "." | "..")),
                || {
                    format!(
                        "wire path: an accepted path has no empty, `.` or `..` segment, got {text:?}"
                    )
                },
            )?;
            let relative = path.to_relative_path();
            ensure(relative.is_relative(), || {
                format!("wire path: an accepted path is relative, got {relative:?}")
            })?;
            let components = relative.components().collect::<Vec<_>>();
            ensure(
                components.len() == path.segments().count()
                    && components
                        .iter()
                        .all(|component| matches!(component, Component::Normal(_))),
                || {
                    format!(
                        "wire path: one plain component per segment, got {components:?} for {text:?}"
                    )
                },
            )
        }
    }
}

// --- /list page and /fetch reply (sections 10.14 and 10.15) ----------------------------

const FETCH_STATUSES: [&str; 5] = [
    "ok",
    "not_modified",
    "not_shared",
    "invalid_path",
    "too_large",
];

/// A word from a closed vocabulary, a word outside it, or no `str` at all.
#[derive(Debug, Arbitrary)]
enum WordGen {
    Known(u8),
    Unknown(String),
    Odd(Scalar),
}

impl WordGen {
    fn into_value(self, words: &[&str]) -> Value {
        match self {
            Self::Known(i) => Value::from(words[usize::from(i) % words.len()]),
            Self::Unknown(word) => Value::from(word),
            Self::Odd(odd) => odd.into_value(),
        }
    }
}

/// Text under a cap: any text, a run built to straddle the cap, or no `str` at all.
#[derive(Debug, Arbitrary)]
enum CappedTextGen {
    Text(String),
    Edge(u8),
    Odd(Scalar),
}

impl CappedTextGen {
    fn into_value(self, cap: usize) -> Value {
        match self {
            Self::Text(text) => Value::from(text),
            Self::Edge(n) => Value::from("a".repeat(cap - 2 + usize::from(n) % 4)),
            Self::Odd(odd) => odd.into_value(),
        }
    }
}

fn bin32(field: Bin32Field) -> Value {
    field.into_value(|bytes| Value::Binary(bytes.to_vec()))
}

fn wire_path(path: WirePathGen) -> Value {
    Value::from(path.into_text())
}

#[derive(Debug, Arbitrary)]
struct EntryGen {
    path: Likely<Field<WirePathGen>>,
    size: Likely<UintField>,
    sha256: Likely<Bin32Field>,
    mtime: Likely<F64Field>,
    shape: Shape,
    replace: Unlikely<Scalar>,
}

impl EntryGen {
    fn into_value(self) -> Value {
        let map = self.shape.map(vec![
            (
                key("path"),
                present(self.path, |path| path.into_value(wire_path)),
            ),
            (key("size"), present(self.size, uint)),
            (key("sha256"), present(self.sha256, bin32)),
            (
                key("mtime"),
                present(self.mtime, |mtime| mtime.into_value(Value::F64)),
            ),
        ]);
        sub_map(map, self.replace)
    }
}

/// The `entries` list: a few entries, one repeated to straddle `LIST_PAGE_SIZE`, or no
/// list at all.
#[derive(Debug, Arbitrary)]
enum EntriesGen {
    List(Vec<EntryGen>),
    Repeated(u8, Box<EntryGen>),
    NotAList(Scalar),
}

impl EntriesGen {
    fn into_value(self) -> Value {
        match self {
            Self::List(entries) => Value::Array(
                entries
                    .into_iter()
                    .take(MAX_CHILDREN)
                    .map(EntryGen::into_value)
                    .collect(),
            ),
            Self::Repeated(n, entry) => Value::Array(vec![
                entry.into_value();
                LIST_PAGE_SIZE - 2 + usize::from(n) % 4
            ]),
            Self::NotAList(odd) => odd.into_value(),
        }
    }
}

#[derive(Debug, Arbitrary)]
struct ListPageGen {
    v: Likely<Version1>,
    entries: Likely<EntriesGen>,
    next: Unlikely<CappedTextGen>,
    shape: Shape,
    replace: Unlikely<ArbValue>,
}

impl ListPageGen {
    fn into_value(self) -> Value {
        let map = self.shape.map(vec![
            (key("v"), present(self.v, version1)),
            (
                key("entries"),
                present(self.entries, EntriesGen::into_value),
            ),
            (
                key("next"),
                rare(self.next, |next| next.into_value(CURSOR_MAX_BYTES)),
            ),
        ]);
        or_replaced(map, self.replace)
    }
}

#[derive(Debug)]
enum ListClass<'a> {
    Malformed(&'static str),
    /// A page: `kept` of the first `LIST_PAGE_SIZE` elements pass the entry table.
    Readable {
        kept: usize,
        next: Option<&'a str>,
    },
}

/// The `/list` reply table as a predicate: a map carrying `v` = 1, `entries` an array,
/// `next` absent, nil or a `str` within `CURSOR_MAX_BYTES`; then the first
/// `LIST_PAGE_SIZE` elements held to the entry table, the rest of the page kept whatever
/// they are.
fn expect_list_page(value: &Value) -> ListClass<'_> {
    let Some(entries) = value.as_map() else {
        return ListClass::Malformed("map");
    };
    if first(entries, "v").and_then(Value::as_u64) != Some(PEER_WIRE_VERSION) {
        return ListClass::Malformed("v");
    }
    let Some(listed) = first(entries, "entries").and_then(Value::as_array) else {
        return ListClass::Malformed("entries");
    };
    let next = match first(entries, "next") {
        None => None,
        Some(cursor) => match cursor.as_str() {
            Some(cursor) if cursor.len() <= CURSOR_MAX_BYTES => Some(cursor),
            _ => return ListClass::Malformed("next"),
        },
    };
    let kept = listed
        .iter()
        .take(LIST_PAGE_SIZE)
        .filter(|entry| expect_entry(entry))
        .count();
    ListClass::Readable { kept, next }
}

/// The entry table: a map whose `path` is a `str` the wire path grammar accepts, `size` a
/// `uint`, `sha256` a 32-byte `bin` and `mtime` a finite number.
fn expect_entry(value: &Value) -> bool {
    let Some(entries) = value.as_map() else {
        return false;
    };
    first(entries, "path")
        .and_then(Value::as_str)
        .is_some_and(|path| WirePath::parse(path).is_ok())
        && first(entries, "size").and_then(Value::as_u64).is_some()
        && bin32_of(first(entries, "sha256")).is_some()
        && first(entries, "mtime")
            .and_then(Value::as_f64)
            .is_some_and(f64::is_finite)
}

/// A 32-byte `bin` and nothing else; `Value::as_slice` would take a `str` as well.
fn bin32_of(value: Option<&Value>) -> Option<[u8; 32]> {
    match value? {
        Value::Binary(bytes) => bytes.as_slice().try_into().ok(),
        _ => None,
    }
}

fn check_list_page(value: &Value) -> Result<(), String> {
    let observed = SharesPage::from_value(value, "fuzz");
    match (expect_list_page(value), &observed) {
        (ListClass::Malformed(key), Err(FileShareError::Malformed(got))) => {
            ensure(*got == key, || {
                format!("list page: the refusal names `{key}`, the decoder said `{got}`")
            })
        }
        (ListClass::Readable { kept, next }, Ok(page)) => {
            ensure(page.entries.len() == kept, || {
                format!(
                    "list page: {kept} of the first {LIST_PAGE_SIZE} elements pass the entry table, the page kept {}",
                    page.entries.len()
                )
            })?;
            ensure(page.next.as_deref() == next, || {
                format!(
                    "list page: next is the cursor sent, {next:?}, got {:?}",
                    page.next
                )
            })?;
            ensure(
                page.entries
                    .iter()
                    .all(|entry| WirePath::parse(&entry.path).is_ok() && entry.mtime.is_finite()),
                || "list page: every kept entry names a wire path and a finite mtime".to_string(),
            )
        }
        (class, observed) => Err(format!(
            "list page: the predicate says {class:?}, the decoder says {observed:?}"
        )),
    }
}

#[derive(Debug, Arbitrary)]
struct FetchReplyGen {
    v: Likely<Version1>,
    status: Likely<WordGen>,
    payload: Vec<u8>,
    bytes: Likely<Expected>,
    size: Likely<Expected>,
    sha256: Likely<Expected>,
    rule: Likely<WordGen>,
    limit: Likely<UintField>,
    shape: Shape,
    replace: Unlikely<ArbValue>,
    dispatch: Unlikely<DispatchErrorGen>,
}

impl FetchReplyGen {
    /// `bytes`, `size` and `sha256` are honest about `payload` unless a field goes odd,
    /// so an `ok` reply is read to the end about as often as it is refused part-way.
    fn into_value(self) -> Value {
        if let Some(dispatch) = self.dispatch.0 {
            return dispatch.into_value();
        }
        let digest = Sha256::digest(&self.payload).to_vec();
        let len = self.payload.len() as u64;
        let map = self.shape.map(vec![
            (key("v"), present(self.v, version1)),
            (
                key("status"),
                present(self.status, |status| status.into_value(&FETCH_STATUSES)),
            ),
            (
                key("bytes"),
                present(self.bytes, |bytes| {
                    bytes.into_value(|()| Value::Binary(self.payload))
                }),
            ),
            (
                key("size"),
                present(self.size, |size| size.into_value(|()| Value::from(len))),
            ),
            (
                key("sha256"),
                present(self.sha256, |sha256| {
                    sha256.into_value(|()| Value::Binary(digest))
                }),
            ),
            (
                key("rule"),
                present(self.rule, |rule| rule.into_value(&WIRE_PATH_RULES)),
            ),
            (key("limit"), present(self.limit, uint)),
        ]);
        or_replaced(map, self.replace)
    }
}

#[derive(Debug)]
enum FetchClass {
    NotServed,
    Malformed(&'static str),
    Oversize(usize),
    Corrupt,
    UnknownStatus,
    Readable(FetchReply),
}

/// The `/fetch` reply table as a predicate, in the requester's gate order: a dispatch
/// error is `NotServed`; then the map and `v`, `status` a `str` naming one of the five.
/// An `ok` reply is judged `bytes`, their count against `MAX_FETCH_FILE_BYTES`, `size`,
/// `sha256`, then the digest; `invalid_path` keeps a rule the grammar names and reads any
/// other `str` as `unknown`; `too_large` carries a `uint`.
fn expect_fetch_reply(value: &Value) -> FetchClass {
    if expect_dispatch_error(value).is_some() {
        return FetchClass::NotServed;
    }
    let Some(entries) = value.as_map() else {
        return FetchClass::Malformed("map");
    };
    if first(entries, "v").and_then(Value::as_u64) != Some(PEER_WIRE_VERSION) {
        return FetchClass::Malformed("v");
    }
    let Some(status) = first(entries, "status").and_then(Value::as_str) else {
        return FetchClass::Malformed("status");
    };
    match status {
        "ok" => {
            let Some(Value::Binary(bytes)) = first(entries, "bytes") else {
                return FetchClass::Malformed("bytes");
            };
            if bytes.len() as u64 > MAX_FETCH_FILE_BYTES {
                return FetchClass::Oversize(bytes.len());
            }
            if first(entries, "size").and_then(Value::as_u64) != Some(bytes.len() as u64) {
                return FetchClass::Malformed("size");
            }
            let Some(sha256) = bin32_of(first(entries, "sha256")) else {
                return FetchClass::Malformed("sha256");
            };
            if <[u8; 32]>::from(Sha256::digest(bytes)) != sha256 {
                return FetchClass::Corrupt;
            }
            FetchClass::Readable(FetchReply::Ok {
                bytes: bytes.clone(),
                size: bytes.len() as u64,
                sha256,
            })
        }
        "not_modified" => match bin32_of(first(entries, "sha256")) {
            Some(sha256) => FetchClass::Readable(FetchReply::NotModified { sha256 }),
            None => FetchClass::Malformed("sha256"),
        },
        "not_shared" => FetchClass::Readable(FetchReply::NotShared),
        "invalid_path" => match first(entries, "rule").and_then(Value::as_str) {
            Some(rule) if WIRE_PATH_RULES.contains(&rule) => {
                FetchClass::Readable(FetchReply::InvalidPath {
                    rule: rule.to_string(),
                })
            }
            Some(_) => FetchClass::Readable(FetchReply::InvalidPath {
                rule: "unknown".to_string(),
            }),
            None => FetchClass::Malformed("rule"),
        },
        "too_large" => match first(entries, "limit").and_then(Value::as_u64) {
            Some(limit) => FetchClass::Readable(FetchReply::TooLarge { limit }),
            None => FetchClass::Malformed("limit"),
        },
        _ => FetchClass::UnknownStatus,
    }
}

fn check_fetch_reply(value: &Value) -> Result<(), String> {
    let observed = read_fetch_reply(value);
    match (expect_fetch_reply(value), &observed) {
        (FetchClass::NotServed, Err(FileShareError::NotServed)) => Ok(()),
        (FetchClass::Malformed(key), Err(FileShareError::Malformed(got))) => {
            ensure(*got == key, || {
                format!("fetch reply: the refusal names `{key}`, the decoder said `{got}`")
            })
        }
        (FetchClass::Oversize(len), Err(FileShareError::Oversize { len: got })) => {
            ensure(*got == len, || {
                format!("fetch reply: the oversize refusal names {len} bytes, got {got}")
            })
        }
        (FetchClass::Corrupt, Err(FileShareError::Corrupt)) => Ok(()),
        (FetchClass::UnknownStatus, Err(FileShareError::UnknownStatus)) => Ok(()),
        (FetchClass::Readable(expected), Ok(reply)) => ensure(*reply == expected, || {
            format!("fetch reply: the reply reads as {expected:?}, the decoder gave {reply:?}")
        }),
        (class, observed) => Err(format!(
            "fetch reply: the predicate says {class:?}, the decoder says {observed:?}"
        )),
    }
}

// --- /access reply, request body and LXMF fields ---------------------------------------

/// The id every generated access reply is read against: a reply naming it is this
/// request's, any other id is a malformed reply.
pub(super) const SENT_ID: &str = "acc-1";
const ACCESS_STATUSES: [&str; 3] = ["pending", "granted", "refused"];
const ACCESS_REFUSALS: [&str; 2] = ["duplicate", "too_many_pending"];

/// The refusals `decode_access` can emit: the map and version gates, the key shapes, then
/// `validate_access`'s rules.
const ACCESS_REQUEST_REASONS: [&str; 11] = [
    "the body is not a map",
    "v is missing or not the supported version",
    "id is missing or not text",
    "paths is missing or not a list",
    "a path is not text",
    "reason is not text",
    "id is not a wire id",
    "paths names more than the cap allows",
    "a path is not a wire path",
    "paths is empty",
    "reason is longer than the cap allows",
];

/// The refusals `decode_access_message` can emit: the custom data and `name_hash` gates,
/// the key shapes, then `validate_access`'s rules with the reason read from the content.
const ACCESS_FIELDS_REASONS: [&str; 11] = [
    "custom data is missing or not a map",
    "name_hash is missing or not binary",
    "name_hash is not 10 bytes",
    "id is missing or not text",
    "paths is missing or not a list",
    "a path is not text",
    "id is not a wire id",
    "paths names more than the cap allows",
    "a path is not a wire path",
    "paths is empty",
    "reason is longer than the cap allows",
];

#[derive(Debug, Arbitrary)]
struct AccessReplyGen {
    v: Likely<Version1>,
    id: Likely<Expected>,
    status: Likely<WordGen>,
    expires: Likely<F64Field>,
    reason: Likely<WordGen>,
    shape: Shape,
    replace: Unlikely<ArbValue>,
    dispatch: Unlikely<DispatchErrorGen>,
}

impl AccessReplyGen {
    fn into_value(self) -> Value {
        if let Some(dispatch) = self.dispatch.0 {
            return dispatch.into_value();
        }
        let map = self.shape.map(vec![
            (key("v"), present(self.v, version1)),
            (
                key("id"),
                present(self.id, |id| id.into_value(|()| Value::from(SENT_ID))),
            ),
            (
                key("status"),
                present(self.status, |status| status.into_value(&ACCESS_STATUSES)),
            ),
            (
                key("expires"),
                present(self.expires, |expires| expires.into_value(Value::F64)),
            ),
            (
                key("reason"),
                present(self.reason, |reason| reason.into_value(&ACCESS_REFUSALS)),
            ),
        ]);
        or_replaced(map, self.replace)
    }
}

#[derive(Debug)]
enum AccessReplyClass {
    NotServed,
    Malformed(&'static str),
    UnknownStatus,
    Readable(AccessOutcome),
}

/// The `/access` reply table as a predicate, in the requester's gate order: a dispatch
/// error is `NotServed`, then the map and `v`, the `id` sent, `status` a `str` naming one
/// of the three; `granted` carries a number, `refused` one of the two reasons or it is
/// the unknown status.
fn expect_access_reply(value: &Value) -> AccessReplyClass {
    if expect_dispatch_error(value).is_some() {
        return AccessReplyClass::NotServed;
    }
    let Some(entries) = value.as_map() else {
        return AccessReplyClass::Malformed("the body is not a map");
    };
    if first(entries, "v").and_then(Value::as_u64) != Some(PEER_WIRE_VERSION) {
        return AccessReplyClass::Malformed("v is missing or not the supported version");
    }
    if first(entries, "id").and_then(Value::as_str) != Some(SENT_ID) {
        return AccessReplyClass::Malformed("id is missing or not the one sent");
    }
    let Some(status) = first(entries, "status").and_then(Value::as_str) else {
        return AccessReplyClass::Malformed("status is missing or not text");
    };
    match status {
        "pending" => AccessReplyClass::Readable(AccessOutcome::Pending),
        "granted" => match first(entries, "expires").and_then(Value::as_f64) {
            Some(expires) => AccessReplyClass::Readable(AccessOutcome::Granted { expires }),
            None => AccessReplyClass::Malformed("expires is missing or not a number"),
        },
        "refused" => match first(entries, "reason").and_then(Value::as_str) {
            Some("duplicate") => {
                AccessReplyClass::Readable(AccessOutcome::Refused(AccessRefusal::Duplicate))
            }
            Some("too_many_pending") => {
                AccessReplyClass::Readable(AccessOutcome::Refused(AccessRefusal::TooManyPending))
            }
            _ => AccessReplyClass::UnknownStatus,
        },
        _ => AccessReplyClass::UnknownStatus,
    }
}

/// Equality on the wire, so a NaN `expires` compares equal to itself.
fn same_outcome(a: &AccessOutcome, b: &AccessOutcome) -> bool {
    match (a, b) {
        (AccessOutcome::Granted { expires: x }, AccessOutcome::Granted { expires: y }) => {
            x.to_bits() == y.to_bits()
        }
        _ => a == b,
    }
}

fn check_access_reply(value: &Value) -> Result<(), String> {
    let observed = read_access_reply(value, SENT_ID);
    match (expect_access_reply(value), &observed) {
        (AccessReplyClass::NotServed, Err(AccessError::NotServed(_))) => Ok(()),
        (AccessReplyClass::Malformed(reason), Err(AccessError::Malformed(got))) => {
            ensure(*got == reason, || {
                format!("access reply: the refusal is `{reason}`, the decoder said `{got}`")
            })
        }
        (AccessReplyClass::UnknownStatus, Err(AccessError::UnknownStatus)) => Ok(()),
        (AccessReplyClass::Readable(expected), Ok(outcome)) => {
            ensure(same_outcome(outcome, &expected), || {
                format!(
                    "access reply: the reply reads as {expected:?}, the decoder gave {outcome:?}"
                )
            })?;
            let reencoded = access_reply(SENT_ID, outcome);
            let back = read_access_reply(&reencoded, SENT_ID);
            ensure(
                back.as_ref().is_ok_and(|back| same_outcome(back, outcome)),
                || {
                    format!(
                        "access reply round trip: read(access_reply(o)) must equal o for {outcome:?}, re-read {back:?}"
                    )
                },
            )?;
            ensure(
                packed(&reencoded) == packed(&access_reply(SENT_ID, outcome)),
                || "encoding an access reply twice must give the same bytes".to_string(),
            )?;
            no_duplicate_keys(&reencoded)
        }
        (class, observed) => Err(format!(
            "access reply: the predicate says {class:?}, the decoder says {observed:?}"
        )),
    }
}

/// The `paths` list: wire paths, one repeated to straddle `ACCESS_MAX_PATHS`, or no list
/// at all.
#[derive(Debug, Arbitrary)]
enum PathsGen {
    List(Vec<Field<WirePathGen>>),
    Repeated(u8, WirePathGen),
    NotAList(Scalar),
}

impl PathsGen {
    fn into_value(self) -> Value {
        match self {
            Self::List(paths) => Value::Array(
                paths
                    .into_iter()
                    .take(MAX_CHILDREN)
                    .map(|path| path.into_value(wire_path))
                    .collect(),
            ),
            Self::Repeated(n, path) => Value::Array(vec![
                wire_path(path);
                ACCESS_MAX_PATHS - 2 + usize::from(n) % 4
            ]),
            Self::NotAList(odd) => odd.into_value(),
        }
    }
}

#[derive(Debug, Arbitrary)]
struct AccessRequestGen {
    v: Likely<Version1>,
    id: Likely<IdGen>,
    paths: Likely<PathsGen>,
    reason: Unlikely<CappedTextGen>,
    shape: Shape,
    replace: Unlikely<ArbValue>,
}

impl AccessRequestGen {
    fn into_value(self) -> Value {
        let map = self.shape.map(vec![
            (key("v"), present(self.v, version1)),
            (key("id"), present(self.id, IdGen::into_value)),
            (key("paths"), present(self.paths, PathsGen::into_value)),
            (
                key("reason"),
                rare(self.reason, |reason| {
                    reason.into_value(ACCESS_REASON_MAX_CHARS)
                }),
            ),
        ]);
        or_replaced(map, self.replace)
    }
}

/// `ACCESS_TYPE` two times in three, as `str` or `bin`; otherwise any tag.
#[derive(Debug, Arbitrary)]
enum AccessTag {
    Str,
    Bin,
    Any(TypeTag),
}

impl AccessTag {
    fn into_value(self) -> Value {
        match self {
            Self::Str => TypeTag::AccessStr.into_value(),
            Self::Bin => TypeTag::AccessBin.into_value(),
            Self::Any(tag) => tag.into_value(),
        }
    }
}

#[derive(Debug, Arbitrary)]
struct AccessDataGen {
    name_hash: Likely<NameHashGen>,
    id: Likely<IdGen>,
    paths: Likely<PathsGen>,
    shape: Shape,
    replace: Unlikely<Scalar>,
}

/// An LXMF `fields` map: the custom type under `0xFB`, the access data under `0xFC`.
#[derive(Debug, Arbitrary)]
struct AccessFieldsGen {
    tag: Likely<AccessTag>,
    data: Likely<AccessDataGen>,
    shape: Shape,
    replace: Unlikely<ArbValue>,
}

impl AccessFieldsGen {
    fn into_value(self) -> Value {
        let data = |data: AccessDataGen| {
            let map = data.shape.map(vec![
                (
                    key("name_hash"),
                    present(data.name_hash, NameHashGen::into_value),
                ),
                (key("id"), present(data.id, IdGen::into_value)),
                (key("paths"), present(data.paths, PathsGen::into_value)),
            ]);
            sub_map(map, data.replace)
        };
        let map = self.shape.map(vec![
            (
                Value::from(FIELD_CUSTOM_TYPE),
                present(self.tag, AccessTag::into_value),
            ),
            (Value::from(FIELD_CUSTOM_DATA), present(self.data, data)),
        ]);
        or_replaced(map, self.replace)
    }
}

/// The request table's `id`, `paths` and `reason` rows as both routes hold them: the wire
/// id when every row passes. The path cap is judged on the list as sent, and a non-empty
/// list of wire paths cannot lose every entry to repeat-dropping, so the floor is
/// non-emptiness; the reason is cleaned as peer text before it is counted.
fn expect_access_rows<'a>(entries: &'a [(Value, Value)], reason: &str) -> Option<&'a str> {
    let id = first(entries, "id")
        .and_then(Value::as_str)
        .filter(|id| is_wire_id(id))?;
    let paths = first(entries, "paths").and_then(Value::as_array)?;
    let listed = !paths.is_empty()
        && paths.len() <= ACCESS_MAX_PATHS
        && paths.iter().all(|path| {
            path.as_str()
                .is_some_and(|path| WirePath::parse(path).is_ok())
        });
    let reasoned = display_text(reason, usize::MAX)
        .is_none_or(|cleaned| cleaned.chars().count() <= ACCESS_REASON_MAX_CHARS);
    (listed && reasoned).then_some(id)
}

/// The `/access` request table as a predicate: a map carrying `v` = 1, `reason` absent,
/// nil or a `str`, then the rows both routes share.
fn expect_access_request(value: &Value) -> Option<&str> {
    let entries = value.as_map()?;
    if first(entries, "v").and_then(Value::as_u64) != Some(PEER_WIRE_VERSION) {
        return None;
    }
    let reason = match first(entries, "reason") {
        None => "",
        Some(reason) => reason.as_str()?,
    };
    expect_access_rows(entries, reason)
}

/// What both routes promise of an admitted request: a wire id, one to `ACCESS_MAX_PATHS`
/// wire paths with no exact repeat, and a reason that is cleaned peer text within the cap.
fn check_valid_access(request: &ValidAccess) -> Result<(), String> {
    ensure(is_wire_id(&request.id), || {
        format!("access request: the id is a wire id, got {:?}", request.id)
    })?;
    ensure(
        !request.paths.is_empty() && request.paths.len() <= ACCESS_MAX_PATHS,
        || {
            format!(
                "access request: one to {ACCESS_MAX_PATHS} paths, got {}",
                request.paths.len()
            )
        },
    )?;
    ensure(
        request
            .paths
            .iter()
            .all(|path| WirePath::parse(path).is_ok()),
        || {
            format!(
                "access request: every path is a wire path, got {:?}",
                request.paths
            )
        },
    )?;
    ensure(
        request
            .paths
            .iter()
            .enumerate()
            .all(|(index, path)| !request.paths[..index].contains(path)),
        || {
            format!(
                "access request: exact repeats are dropped, got {:?}",
                request.paths
            )
        },
    )?;
    ensure(
        request.reason.chars().count() <= ACCESS_REASON_MAX_CHARS
            && display_text(&request.reason, usize::MAX).unwrap_or_default() == request.reason,
        || {
            format!(
                "access request: the reason is cleaned peer text within {ACCESS_REASON_MAX_CHARS} characters, got {:?}",
                request.reason
            )
        },
    )
}

fn check_access_request(value: &Value) -> Result<(), String> {
    let observed = decode_access(value);
    match (expect_access_request(value), &observed) {
        (None, Err(reason)) => ensure(ACCESS_REQUEST_REASONS.contains(reason), || {
            format!("access request: `{reason}` is not a refusal the request table names")
        }),
        (Some(id), Ok(request)) => {
            ensure(request.id == id, || {
                format!(
                    "access request: the id is the one sent, {id:?}, got {:?}",
                    request.id
                )
            })?;
            check_valid_access(request)?;
            let reencoded = access_body(request);
            let back = decode_access(&reencoded);
            ensure(back.as_ref() == Ok(request), || {
                format!(
                    "access request round trip: decode(access_body(r)) must equal r for {request:?}, re-read {back:?}"
                )
            })?;
            no_duplicate_keys(&reencoded)
        }
        (expected, observed) => Err(format!(
            "access request: the predicate reads {expected:?}, the decoder {observed:?}"
        )),
    }
}

fn check_access_fields(fields: &Value) -> Result<(), String> {
    let observed = decode_access_message(&inbound_with(fields.clone()));
    let rows = || custom_data(fields).and_then(|data| expect_access_rows(data, INBOUND_CONTENT));
    match (expect_typed(fields, ACCESS_TYPE), &observed) {
        (None, AccessMessage::NotAnAccess) => Ok(()),
        (Some(name_hash), AccessMessage::Malformed(reason)) => {
            ensure(ACCESS_FIELDS_REASONS.contains(reason), || {
                format!("access fields: `{reason}` is not a refusal the access table names")
            })?;
            ensure(name_hash.is_none() || rows().is_none(), || {
                format!(
                    "access fields: a typed message with a 10-byte name_hash whose rows pass is an access request, refused as `{reason}`"
                )
            })
        }
        (Some(Some(expected)), AccessMessage::Access { name_hash, request }) => {
            ensure(*name_hash == expected, || {
                "access fields: the request's name_hash is the 10-byte bin under the custom data"
                    .to_string()
            })?;
            ensure(rows() == Some(request.id.as_str()), || {
                format!(
                    "access fields: an admitted request passes the rows under its own id, got {request:?}"
                )
            })?;
            check_valid_access(request)?;
            let message = access_message(request, &OriginName(expected));
            let fields = message
                .fields
                .ok_or_else(|| "access_message types its fields".to_string())?;
            let back = decode_access_message(&inbound_message(message.content, fields.clone()));
            ensure(back == observed, || {
                format!(
                    "access fields round trip: decode(access_message(r)) must equal r for {request:?}, re-read {back:?}"
                )
            })?;
            no_duplicate_keys(&fields)
        }
        (expected, observed) => Err(format!(
            "access fields: typed={expected:?} by the predicate, decoded as {observed:?}"
        )),
    }
}

// --- /artifact request, list page, manifest and file reply -----------------------------

const ARTIFACT_OPS: [&str; 3] = ["list", "manifest", "file"];
const ARTIFACT_FILE_STATUSES: [&str; 3] = ["not_modified", "gone", "not_shared"];
const ARTIFACT_KINDS: [&str; 4] = ["markdown", "code", "html", "svg"];
const ARTIFACT_VIAS: [&str; 2] = ["published", "lent"];

/// Sixteen lowercase hex digits, any text, or no `str` at all.
#[derive(Debug, Arbitrary)]
enum ArtifactIdGen {
    Hex(u64),
    Text(String),
    Odd(Scalar),
}

impl ArtifactIdGen {
    fn into_value(self) -> Value {
        match self {
            Self::Hex(n) => Value::from(format!("{n:016x}")),
            Self::Text(text) => Value::from(text),
            Self::Odd(odd) => odd.into_value(),
        }
    }
}

/// A version, format, size or `latest`: 1, a small count with 0 among them, any `u64`,
/// or no `uint` at all.
#[derive(Debug, Arbitrary)]
enum SmallUintGen {
    One,
    Small(u8),
    Any(u64),
    Odd(Scalar),
}

impl SmallUintGen {
    fn into_value(self) -> Value {
        match self {
            Self::One => Value::from(1u64),
            Self::Small(n) => Value::from(n),
            Self::Any(n) => Value::from(n),
            Self::Odd(odd) => odd.into_value(),
        }
    }
}

/// An RFC 3339 time, any text, or no `str` at all.
#[derive(Debug, Arbitrary)]
enum Rfc3339Gen {
    Fixed,
    Text(String),
    Odd(Scalar),
}

impl Rfc3339Gen {
    fn into_value(self) -> Value {
        match self {
            Self::Fixed => Value::from("2026-09-21T14:13:20Z"),
            Self::Text(text) => Value::from(text),
            Self::Odd(odd) => odd.into_value(),
        }
    }
}

#[derive(Debug, Arbitrary)]
struct ArtifactRequestGen {
    v: Likely<Version1>,
    op: Likely<WordGen>,
    cursor: Unlikely<CappedTextGen>,
    id: Likely<ArtifactIdGen>,
    version: Likely<SmallUintGen>,
    name: Likely<CappedTextGen>,
    if_sha256: Unlikely<Bin32Field>,
    shape: Shape,
    replace: Unlikely<ArbValue>,
}

impl ArtifactRequestGen {
    fn into_value(self) -> Value {
        let map = self.shape.map(vec![
            (key("v"), present(self.v, version1)),
            (
                key("op"),
                present(self.op, |op| op.into_value(&ARTIFACT_OPS)),
            ),
            (
                key("cursor"),
                rare(self.cursor, |cursor| cursor.into_value(CURSOR_MAX_BYTES)),
            ),
            (key("id"), present(self.id, ArtifactIdGen::into_value)),
            (
                key("version"),
                present(self.version, SmallUintGen::into_value),
            ),
            (
                key("name"),
                present(self.name, |name| name.into_value(NAME_MAX)),
            ),
            (key("if_sha256"), rare(self.if_sha256, bin32)),
        ]);
        or_replaced(map, self.replace)
    }
}

/// A version as every artifact codec reads one: a `uint` from 1 that fits a `u32`.
fn artifact_version_in(entries: &[(Value, Value)], name: &str) -> Option<u32> {
    first(entries, name)?
        .as_u64()
        .and_then(|version| u32::try_from(version).ok())
        .filter(|version| *version >= 1)
}

fn artifact_id_in(entries: &[(Value, Value)]) -> Option<ArtifactId> {
    ArtifactId::parse(first(entries, "id")?.as_str()?).ok()
}

/// Absent reads as no cursor; anything but a cursor-shaped `str` is refused by `name`.
fn optional_cursor(
    entries: &[(Value, Value)],
    name: &'static str,
) -> Result<Option<String>, &'static str> {
    match first(entries, name) {
        None => Ok(None),
        Some(cursor) => cursor
            .as_str()
            .filter(|cursor| is_cursor_shaped(cursor))
            .map(|cursor| Some(cursor.to_string()))
            .ok_or(name),
    }
}

/// A file name is one segment of at most `NAME_MAX` letters, digits, '.', '_' or '-' that
/// starts with a letter or digit, holds no "..", does not end with '.' and is not a reserved
/// Windows name.
fn artifact_file_name_in(entries: &[(Value, Value)]) -> Option<String> {
    first(entries, "name")?
        .as_str()
        .filter(|name| {
            name.len() <= NAME_MAX
                && name.starts_with(|c: char| c.is_ascii_alphanumeric())
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
                && !name.contains("..")
                && !name.ends_with('.')
                && !is_windows_reserved_name(name)
        })
        .map(str::to_string)
}

/// The `/artifact` request table as a predicate: the map, `v` = 1, `op` one of the three;
/// `list` takes an optional cursor, `manifest` an id, and `file` an id, a version, a name
/// and an optional 32-byte `if_sha256`, judged in that order.
fn expect_artifact_request(value: &Value) -> Result<ArtifactRequest, &'static str> {
    let entries = value.as_map().ok_or("map")?;
    if first(entries, "v").and_then(Value::as_u64) != Some(PEER_WIRE_VERSION) {
        return Err("v");
    }
    match first(entries, "op").and_then(Value::as_str).ok_or("op")? {
        "list" => Ok(ArtifactRequest::List {
            cursor: optional_cursor(entries, "cursor")?,
        }),
        "manifest" => Ok(ArtifactRequest::Manifest {
            id: artifact_id_in(entries).ok_or("id")?,
        }),
        "file" => Ok(ArtifactRequest::File {
            id: artifact_id_in(entries).ok_or("id")?,
            version: artifact_version_in(entries, "version").ok_or("version")?,
            name: artifact_file_name_in(entries).ok_or("name")?,
            if_sha256: match first(entries, "if_sha256") {
                None => None,
                Some(hash) => Some(bin32_of(Some(hash)).ok_or("if_sha256")?),
            },
        }),
        _ => Err("op"),
    }
}

/// The decoder agrees with the predicate, and whatever it accepts re-encodes to itself.
fn agree_and_round_trip<T: PartialEq + std::fmt::Debug>(
    codec: &str,
    expected: Result<T, ArtifactWireError>,
    observed: Result<T, ArtifactWireError>,
    re_read: impl FnOnce(&T) -> Result<T, ArtifactWireError>,
) -> Result<(), String> {
    ensure(observed == expected, || {
        format!("{codec}: the predicate says {expected:?}, the decoder says {observed:?}")
    })?;
    let Ok(decoded) = observed else {
        return Ok(());
    };
    let again = re_read(&decoded);
    ensure(again.as_ref() == Ok(&decoded), || {
        format!("{codec} round trip: decoding the re-encoded {decoded:?} gave {again:?}")
    })
}

fn check_artifact_request(value: &Value) -> Result<(), String> {
    agree_and_round_trip(
        "artifact request",
        expect_artifact_request(value).map_err(ArtifactWireError::Malformed),
        ArtifactRequest::from_value(value),
        |request| ArtifactRequest::from_value(&request.to_value()),
    )
}

#[derive(Debug, Arbitrary)]
struct ListedGen {
    id: Likely<ArtifactIdGen>,
    title: Likely<CappedTextGen>,
    kind: Likely<WordGen>,
    version: Likely<SmallUintGen>,
    updated: Likely<Rfc3339Gen>,
    via: Likely<WordGen>,
    shape: Shape,
    replace: Unlikely<Scalar>,
}

impl ListedGen {
    fn into_value(self) -> Value {
        let map = self.shape.map(vec![
            (key("id"), present(self.id, ArtifactIdGen::into_value)),
            (
                key("title"),
                present(self.title, |title| title.into_value(TITLE_MAX)),
            ),
            (
                key("kind"),
                present(self.kind, |kind| kind.into_value(&ARTIFACT_KINDS)),
            ),
            (
                key("version"),
                present(self.version, SmallUintGen::into_value),
            ),
            (
                key("updated"),
                present(self.updated, Rfc3339Gen::into_value),
            ),
            (
                key("via"),
                present(self.via, |via| via.into_value(&ARTIFACT_VIAS)),
            ),
        ]);
        sub_map(map, self.replace)
    }
}

/// The `artifacts` list: a few entries, one repeated to straddle `LIST_PAGE_MAX`, or no
/// list at all.
#[derive(Debug, Arbitrary)]
enum ListedEntriesGen {
    List(Vec<ListedGen>),
    Repeated(u8, Box<ListedGen>),
    NotAList(Scalar),
}

impl ListedEntriesGen {
    fn into_value(self) -> Value {
        match self {
            Self::List(entries) => Value::Array(
                entries
                    .into_iter()
                    .take(MAX_CHILDREN)
                    .map(ListedGen::into_value)
                    .collect(),
            ),
            Self::Repeated(n, entry) => Value::Array(vec![
                entry.into_value();
                LIST_PAGE_MAX - 2 + usize::from(n) % 4
            ]),
            Self::NotAList(odd) => odd.into_value(),
        }
    }
}

#[derive(Debug, Arbitrary)]
struct ArtifactListPageGen {
    v: Likely<Version1>,
    artifacts: Likely<ListedEntriesGen>,
    next: Unlikely<CappedTextGen>,
    shape: Shape,
    replace: Unlikely<ArbValue>,
    dispatch: Unlikely<DispatchErrorGen>,
}

impl ArtifactListPageGen {
    fn into_value(self) -> Value {
        if let Some(dispatch) = self.dispatch.0 {
            return dispatch.into_value();
        }
        let map = self.shape.map(vec![
            (key("v"), present(self.v, version1)),
            (
                key("artifacts"),
                present(self.artifacts, ListedEntriesGen::into_value),
            ),
            (
                key("next"),
                rare(self.next, |next| next.into_value(CURSOR_MAX_BYTES)),
            ),
        ]);
        or_replaced(map, self.replace)
    }
}

/// A list or manifest reply is held to the ordinary request bound as encoded, before
/// anything in it is read.
fn expect_request_bound(value: &Value) -> Result<(), ArtifactWireError> {
    let len = packed(value).len();
    if len > MAX_REQUEST_PAYLOAD_BYTES {
        return Err(ArtifactWireError::TooLarge { len });
    }
    Ok(())
}

/// The gate every `/artifact` reply passes: a dispatch error is `NotServed`, then the map
/// and `v` = 1.
fn expect_artifact_reply(value: &Value) -> Result<&[(Value, Value)], ArtifactWireError> {
    if expect_dispatch_error(value).is_some() {
        return Err(ArtifactWireError::NotServed);
    }
    let entries = value.as_map().ok_or(ArtifactWireError::Malformed("map"))?;
    if first(entries, "v").and_then(Value::as_u64) != Some(PEER_WIRE_VERSION) {
        return Err(ArtifactWireError::Malformed("v"));
    }
    Ok(entries)
}

/// The list entry table: an id, a title `clean_title` passes unchanged, a kind this
/// build knows, a version, an RFC 3339 `updated` and `via` one of the two.
fn expect_listed(value: &Value) -> Option<ListedArtifact> {
    let entries = value.as_map()?;
    let updated = first(entries, "updated")?
        .as_str()
        .filter(|updated| parse_rfc3339(updated).is_some())?;
    let via = match first(entries, "via")?.as_str()? {
        "published" => Via::Published,
        "lent" => Via::Lent,
        _ => return None,
    };
    Some(ListedArtifact {
        artifact: ArtifactSummary {
            id: artifact_id_in(entries)?,
            title: clean_title(first(entries, "title")?.as_str()?).ok()?,
            kind: Kind::parse(first(entries, "kind")?.as_str()?)?,
            version: artifact_version_in(entries, "version")?,
        },
        updated: updated.to_string(),
        via,
    })
}

/// The list reply table: the bound, the reply gate, `artifacts` an array, `next` absent
/// or a cursor; then the first `LIST_PAGE_MAX` elements held to the entry table, an entry
/// that fails it skipped.
fn expect_artifact_list_page(value: &Value) -> Result<ArtifactPage, ArtifactWireError> {
    expect_request_bound(value)?;
    let entries = expect_artifact_reply(value)?;
    let listed = first(entries, "artifacts")
        .and_then(Value::as_array)
        .ok_or(ArtifactWireError::Malformed("artifacts"))?;
    let next = optional_cursor(entries, "next").map_err(ArtifactWireError::Malformed)?;
    Ok(ArtifactPage {
        artifacts: listed
            .iter()
            .take(LIST_PAGE_MAX)
            .filter_map(expect_listed)
            .collect(),
        next,
    })
}

fn check_artifact_list_page(value: &Value) -> Result<(), String> {
    agree_and_round_trip(
        "artifact list page",
        expect_artifact_list_page(value),
        ArtifactPage::from_value(value, "fuzz"),
        |page| ArtifactPage::from_value(&page.to_value(), "fuzz"),
    )
}

/// A `sha256` as a manifest spells it: 64 lowercase hex digits, any text, or no `str`.
#[derive(Debug, Arbitrary)]
enum Sha256HexGen {
    Hex([u8; 32]),
    Text(String),
    Odd(Scalar),
}

impl Sha256HexGen {
    fn into_value(self) -> Value {
        match self {
            Self::Hex(bytes) => Value::from(hex_lower(&bytes)),
            Self::Text(text) => Value::from(text),
            Self::Odd(odd) => odd.into_value(),
        }
    }
}

#[derive(Debug, Arbitrary)]
struct ManifestFileGen {
    name: Likely<CappedTextGen>,
    size: Likely<SmallUintGen>,
    sha256: Likely<Sha256HexGen>,
    shape: Shape,
    replace: Unlikely<Scalar>,
}

impl ManifestFileGen {
    fn into_value(self) -> Value {
        let map = self.shape.map(vec![
            (
                key("name"),
                present(self.name, |name| name.into_value(NAME_MAX)),
            ),
            (key("size"), present(self.size, SmallUintGen::into_value)),
            (
                key("sha256"),
                present(self.sha256, Sha256HexGen::into_value),
            ),
        ]);
        sub_map(map, self.replace)
    }
}

/// The `entry`: the first file's name, so a generated manifest can pass the check, or
/// any other text.
#[derive(Debug, Arbitrary)]
enum ManifestEntryGen {
    FirstFile,
    Other(CappedTextGen),
}

#[derive(Debug, Arbitrary)]
struct ManifestGen {
    format: Likely<SmallUintGen>,
    id: Likely<ArtifactIdGen>,
    version: Likely<SmallUintGen>,
    title: Likely<CappedTextGen>,
    kind: Likely<WordGen>,
    language: Unlikely<CappedTextGen>,
    entry: Likely<ManifestEntryGen>,
    files: Likely<Vec<ManifestFileGen>>,
    created: Likely<Rfc3339Gen>,
    updated: Likely<Rfc3339Gen>,
    shape: Shape,
    replace: Unlikely<Scalar>,
}

impl ManifestGen {
    fn into_value(self) -> Value {
        let files: Option<Vec<Value>> = self.files.0.map(|files| {
            files
                .into_iter()
                .take(MAX_CHILDREN)
                .map(ManifestFileGen::into_value)
                .collect()
        });
        let first_name = files
            .as_ref()
            .and_then(|files| files.first())
            .and_then(Value::as_map)
            .and_then(|file| first(file, "name"))
            .cloned()
            .unwrap_or_else(|| Value::from("index.md"));
        let map = self.shape.map(vec![
            (
                key("format"),
                present(self.format, SmallUintGen::into_value),
            ),
            (key("id"), present(self.id, ArtifactIdGen::into_value)),
            (
                key("version"),
                present(self.version, SmallUintGen::into_value),
            ),
            (
                key("title"),
                present(self.title, |title| title.into_value(TITLE_MAX)),
            ),
            (
                key("kind"),
                present(self.kind, |kind| kind.into_value(&ARTIFACT_KINDS)),
            ),
            (
                key("language"),
                rare(self.language, |language| language.into_value(LANGUAGE_MAX)),
            ),
            (
                key("entry"),
                present(self.entry, |entry| match entry {
                    ManifestEntryGen::FirstFile => first_name,
                    ManifestEntryGen::Other(text) => text.into_value(NAME_MAX),
                }),
            ),
            (key("files"), files.map(Value::Array)),
            (
                key("created"),
                present(self.created, Rfc3339Gen::into_value),
            ),
            (
                key("updated"),
                present(self.updated, Rfc3339Gen::into_value),
            ),
        ]);
        sub_map(map, self.replace)
    }
}

#[derive(Debug, Arbitrary)]
struct ManifestReplyGen {
    v: Likely<Version1>,
    manifest: Likely<ManifestGen>,
    shape: Shape,
    replace: Unlikely<ArbValue>,
    dispatch: Unlikely<DispatchErrorGen>,
}

impl ManifestReplyGen {
    fn into_value(self) -> Value {
        if let Some(dispatch) = self.dispatch.0 {
            return dispatch.into_value();
        }
        let map = self.shape.map(vec![
            (key("v"), present(self.v, version1)),
            (
                key("manifest"),
                present(self.manifest, ManifestGen::into_value),
            ),
        ]);
        or_replaced(map, self.replace)
    }
}

/// The manifest map read into the shape `CheckedManifest::check` takes: every key the
/// type it names, `language` optional; anything else is not a manifest at all.
fn expect_raw_manifest(entries: &[(Value, Value)]) -> Option<RawManifest> {
    let text = |name: &str| first(entries, name)?.as_str().map(str::to_string);
    let number = |name: &str| u32::try_from(first(entries, name)?.as_u64()?).ok();
    let language = match first(entries, "language") {
        None => None,
        Some(language) => Some(language.as_str()?.to_string()),
    };
    let files = first(entries, "files")?
        .as_array()?
        .iter()
        .map(|file| {
            let file = file.as_map()?;
            Some(RawFile {
                name: first(file, "name")?.as_str()?.to_string(),
                size: first(file, "size")?.as_u64()?,
                sha256: first(file, "sha256")?.as_str()?.to_string(),
            })
        })
        .collect::<Option<Vec<_>>>()?;
    Some(RawManifest {
        format: number("format")?,
        id: text("id")?,
        version: number("version")?,
        title: text("title")?,
        kind: text("kind")?,
        language,
        entry: text("entry")?,
        files,
        created: text("created")?,
        updated: text("updated")?,
    })
}

/// The manifest reply table: the bound, the reply gate, `manifest` a map of the manifest
/// shape, then the manifest rules themselves.
fn expect_artifact_manifest(value: &Value) -> Result<CheckedManifest, ArtifactWireError> {
    expect_request_bound(value)?;
    let entries = expect_artifact_reply(value)?;
    let raw = first(entries, "manifest")
        .and_then(Value::as_map)
        .and_then(|manifest| expect_raw_manifest(manifest))
        .ok_or(ArtifactWireError::Malformed("manifest"))?;
    CheckedManifest::check(raw, &Origin::Local).map_err(ArtifactWireError::Manifest)
}

fn check_artifact_manifest(value: &Value) -> Result<(), String> {
    agree_and_round_trip(
        "artifact manifest reply",
        expect_artifact_manifest(value),
        read_manifest_reply(value, &Origin::Local),
        |manifest| read_manifest_reply(&manifest_reply(manifest), &Origin::Local),
    )
}

#[derive(Debug, Arbitrary)]
struct ArtifactFileReplyGen {
    v: Likely<Version1>,
    status: Option<WordGen>,
    name: Likely<CappedTextGen>,
    payload: Vec<u8>,
    bytes: Likely<Expected>,
    size: Likely<Expected>,
    sha256: Likely<Expected>,
    latest: Likely<SmallUintGen>,
    shape: Shape,
    replace: Unlikely<ArbValue>,
    dispatch: Unlikely<DispatchErrorGen>,
}

impl ArtifactFileReplyGen {
    /// `bytes`, `size` and `sha256` are honest about `payload` unless a field goes odd, so
    /// a reply with no status is read to the end about as often as it is refused.
    fn into_value(self) -> Value {
        if let Some(dispatch) = self.dispatch.0 {
            return dispatch.into_value();
        }
        let digest = Sha256::digest(&self.payload).to_vec();
        let len = self.payload.len() as u64;
        let map = self.shape.map(vec![
            (key("v"), present(self.v, version1)),
            (
                key("status"),
                self.status
                    .map(|status| status.into_value(&ARTIFACT_FILE_STATUSES)),
            ),
            (
                key("name"),
                present(self.name, |name| name.into_value(NAME_MAX)),
            ),
            (
                key("size"),
                present(self.size, |size| size.into_value(|()| Value::from(len))),
            ),
            (
                key("sha256"),
                present(self.sha256, |sha256| {
                    sha256.into_value(|()| Value::Binary(digest))
                }),
            ),
            (
                key("bytes"),
                present(self.bytes, |bytes| {
                    bytes.into_value(|()| Value::Binary(self.payload))
                }),
            ),
            (
                key("latest"),
                present(self.latest, SmallUintGen::into_value),
            ),
        ]);
        or_replaced(map, self.replace)
    }
}

/// The file reply table: the reply gate, then a `status` naming one of the three, or no
/// status and the file itself, judged `name`, `bytes`, their count against `FILE_MAX`,
/// `size`, `sha256`, then the digest.
fn expect_artifact_file_reply(value: &Value) -> Result<FileReply, ArtifactWireError> {
    let entries = expect_artifact_reply(value)?;
    let Some(status) = first(entries, "status") else {
        return expect_artifact_file_bytes(entries);
    };
    match status
        .as_str()
        .ok_or(ArtifactWireError::Malformed("status"))?
    {
        "not_modified" => Ok(FileReply::NotModified),
        "gone" => Ok(FileReply::Gone {
            latest: artifact_version_in(entries, "latest")
                .ok_or(ArtifactWireError::Malformed("latest"))?,
        }),
        "not_shared" => Ok(FileReply::NotShared),
        _ => Err(ArtifactWireError::UnknownStatus),
    }
}

fn expect_artifact_file_bytes(entries: &[(Value, Value)]) -> Result<FileReply, ArtifactWireError> {
    let name = artifact_file_name_in(entries).ok_or(ArtifactWireError::Malformed("name"))?;
    let Some(Value::Binary(bytes)) = first(entries, "bytes") else {
        return Err(ArtifactWireError::Malformed("bytes"));
    };
    if bytes.len() as u64 > FILE_MAX {
        return Err(ArtifactWireError::Oversize { len: bytes.len() });
    }
    if first(entries, "size").and_then(Value::as_u64) != Some(bytes.len() as u64) {
        return Err(ArtifactWireError::Malformed("size"));
    }
    let sha256 =
        bin32_of(first(entries, "sha256")).ok_or(ArtifactWireError::Malformed("sha256"))?;
    if <[u8; 32]>::from(Sha256::digest(bytes)) != sha256 {
        return Err(ArtifactWireError::Corrupt);
    }
    Ok(FileReply::Bytes {
        name,
        bytes: bytes.clone(),
        sha256,
    })
}

fn check_artifact_file_reply(value: &Value) -> Result<(), String> {
    agree_and_round_trip(
        "artifact file reply",
        expect_artifact_file_reply(value),
        FileReply::from_value(value),
        |reply| FileReply::from_value(&reply.to_value()),
    )
}

// --- /message body ---------------------------------------------------------------------

const BODY_REASONS: [&str; 9] = [
    "the body is not a map",
    "v is missing or not the supported version",
    "kind is missing or unknown",
    "id is missing, blank, too long or outside the id alphabet",
    "in_reply_to is not a message id",
    "in_reply_to is missing on a reply",
    "title is not text or is too long",
    "content is missing, not text or too long",
    "fields is not a map",
];

const KINDS: [&str; 4] = ["message", "ask", "reply", "bulletin"];

#[derive(Debug, Arbitrary)]
struct KindGen {
    known: u8,
    as_bin: bool,
    odd: Unlikely<Scalar>,
}

impl KindGen {
    fn into_value(self) -> Value {
        if let Some(odd) = self.odd.0 {
            return odd.into_value();
        }
        let name = KINDS[usize::from(self.known) % KINDS.len()];
        if self.as_bin {
            Value::Binary(name.as_bytes().to_vec())
        } else {
            Value::from(name)
        }
    }
}

#[derive(Debug, Arbitrary)]
struct IdGen {
    raw: String,
    len: u8,
    alphabet_only: bool,
    as_bin: bool,
    odd: Unlikely<Scalar>,
}

impl IdGen {
    fn into_value(self) -> Value {
        if let Some(odd) = self.odd.0 {
            return odd.into_value();
        }
        let mut id: String = if self.alphabet_only {
            self.raw
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-'))
                .collect()
        } else {
            self.raw
        };
        if id.is_empty() {
            id.push_str("id");
        }
        let cap = usize::from(self.len) % 80;
        if let Some((cut, _)) = id.char_indices().nth(cap) {
            id.truncate(cut);
        }
        if self.as_bin {
            Value::Binary(id.into_bytes())
        } else {
            Value::from(id)
        }
    }
}

#[derive(Debug, Arbitrary)]
struct TsGen {
    secs: f64,
    odd: Unlikely<Scalar>,
}

impl TsGen {
    fn into_value(self) -> Value {
        self.odd.0.map_or(Value::F64(self.secs), Scalar::into_value)
    }
}

#[derive(Debug, Arbitrary)]
enum FieldsValue {
    Map(Vec<(String, ArbValue)>),
    /// Maps nested `n % 16` deep, straddling `PEER_FIELDS_MAX_DEPTH`.
    Deep(u8),
    Any(ArbValue),
}

impl FieldsValue {
    fn into_value(self) -> Value {
        match self {
            Self::Map(entries) => Value::Map(
                entries
                    .into_iter()
                    .take(MAX_CHILDREN)
                    .map(|(name, value)| (Value::from(name), value.into_value()))
                    .collect(),
            ),
            Self::Deep(n) => (0..usize::from(n) % 16).fold(Value::from(1u64), |inner, _| {
                Value::Map(vec![(key("k"), inner)])
            }),
            Self::Any(value) => value.into_value(),
        }
    }
}

const DISPOSITIONS: [&str; 4] = ["answered", "escalated", "refused", "budget_exhausted"];

#[derive(Debug, Arbitrary)]
enum DispositionGen {
    Known(u8),
    Unknown(String),
    Odd(Scalar),
}

impl DispositionGen {
    fn into_value(self) -> Value {
        match self {
            Self::Known(i) => Value::from(DISPOSITIONS[usize::from(i) % DISPOSITIONS.len()]),
            Self::Unknown(name) => Value::from(name),
            Self::Odd(odd) => odd.into_value(),
        }
    }
}

const PART_TYPES: [&str; 4] = ["text", "data", "file", "artifact"];

/// One `parts` element: a well-formed part of each shape, a known type missing its
/// fields, a type this build does not know, or no map at all.
#[derive(Debug, Arbitrary)]
enum PartGen {
    Text(TextField),
    Data(ArbValue),
    Inline {
        name: TextField,
        bytes: Vec<u8>,
        honest_hash: bool,
    },
    Reference {
        name: TextField,
        path: TextField,
        size: u64,
    },
    Artifact {
        id: ArtifactIdGen,
        title: CappedTextGen,
        kind: WordGen,
        version: SmallUintGen,
    },
    MissingFields(u8),
    UnknownType(String, Vec<(String, Scalar)>),
    NotAMap(Scalar),
}

impl PartGen {
    fn into_value(self) -> Value {
        let typed = |name: &str, mut rest: Vec<(Value, Value)>| {
            rest.insert(0, (key("type"), Value::from(name)));
            Value::Map(rest)
        };
        match self {
            Self::Text(field) => typed("text", vec![(key("text"), text(field))]),
            Self::Data(value) => typed("data", vec![(key("data"), value.into_value())]),
            Self::Inline {
                name,
                bytes,
                honest_hash,
            } => {
                let sha256 = if honest_hash {
                    Sha256::digest(&bytes).to_vec()
                } else {
                    vec![0; 32]
                };
                typed(
                    "file",
                    vec![
                        (key("name"), text(name)),
                        (key("size"), Value::from(bytes.len() as u64)),
                        (key("sha256"), Value::Binary(sha256)),
                        (key("bytes"), Value::Binary(bytes)),
                    ],
                )
            }
            Self::Reference { name, path, size } => typed(
                "file",
                vec![
                    (key("name"), text(name)),
                    (key("size"), Value::from(size)),
                    (key("sha256"), Value::Binary(vec![9; 32])),
                    (key("ref"), Value::Map(vec![(key("path"), text(path))])),
                ],
            ),
            Self::Artifact {
                id,
                title,
                kind,
                version,
            } => typed(
                "artifact",
                vec![
                    (key("id"), id.into_value()),
                    (key("title"), title.into_value(TITLE_MAX)),
                    (key("kind"), kind.into_value(&ARTIFACT_KINDS)),
                    (key("version"), version.into_value()),
                ],
            ),
            Self::MissingFields(i) => {
                typed(PART_TYPES[usize::from(i) % PART_TYPES.len()], Vec::new())
            }
            Self::UnknownType(name, entries) => typed(
                &name,
                entries
                    .into_iter()
                    .take(MAX_CHILDREN)
                    .map(|(name, value)| (Value::from(name), value.into_value()))
                    .collect(),
            ),
            Self::NotAMap(odd) => odd.into_value(),
        }
    }
}

/// The `parts` value: a list, one part repeated to past `MAX_PARTS`, or no list at all.
#[derive(Debug, Arbitrary)]
enum PartsGen {
    List(Vec<PartGen>),
    Repeated(u8, PartGen),
    NotAList(Scalar),
}

impl PartsGen {
    fn into_value(self) -> Value {
        match self {
            Self::List(parts) => Value::Array(
                parts
                    .into_iter()
                    .take(MAX_CHILDREN)
                    .map(PartGen::into_value)
                    .collect(),
            ),
            Self::Repeated(n, part) => {
                Value::Array(vec![part.into_value(); usize::from(n) % (3 * MAX_PARTS)])
            }
            Self::NotAList(odd) => odd.into_value(),
        }
    }
}

/// What a decoded body promises of its optional keys on either route: a `thread` is an id
/// or absent, a disposition is carried by a reply and only a reply, `retry_after` only by
/// a reply whose disposition is `Refused` or `BudgetExhausted`, and `parts` keeps at most
/// what was listed, counting a non-list as one dropped and otherwise every element past
/// the first `MAX_PARTS` as dropped and, within them, every element of a known `type`
/// either read or dropped, an unknown one neither. Nothing in these keys refuses a body;
/// that is the reason lists' job to check.
struct DecodedExtras<'a> {
    kind: PeerKind,
    thread: Option<&'a str>,
    disposition: Option<Disposition>,
    retry_after: Option<u32>,
    parts: usize,
    dropped_parts: u32,
}

impl<'a> DecodedExtras<'a> {
    fn of_body(body: &'a PeerBody) -> Self {
        Self {
            kind: body.kind,
            thread: body.thread.as_deref(),
            disposition: body.disposition,
            retry_after: body.retry_after,
            parts: body.parts.len(),
            dropped_parts: body.dropped_parts,
        }
    }

    fn of_peer(peer: &'a LxmfPeer) -> Self {
        Self {
            kind: peer.kind,
            thread: peer.thread.as_deref(),
            disposition: peer.disposition,
            retry_after: peer.retry_after,
            parts: peer.parts.len(),
            dropped_parts: peer.dropped_parts,
        }
    }
}

/// A decoded reply always names the message it answers and a decoded bulletin never
/// names one.
fn check_in_reply_to_per_kind(kind: PeerKind, in_reply_to: Option<&str>) -> Result<(), String> {
    ensure(
        kind != PeerKind::Reply || in_reply_to.is_some_and(is_wire_id),
        || format!("message body: a decoded reply carries in_reply_to, got {in_reply_to:?}"),
    )?;
    ensure(kind != PeerKind::Bulletin || in_reply_to.is_none(), || {
        format!("message body: a decoded bulletin reads in_reply_to as absent, got {in_reply_to:?}")
    })
}

fn check_extras(entries: &[(Value, Value)], extras: &DecodedExtras<'_>) -> Result<(), String> {
    ensure(extras.thread.is_none_or(is_wire_id), || {
        format!(
            "message body: a thread that is not a message id reads as absent, got {:?}",
            extras.thread
        )
    })?;
    let is_reply = extras.kind == PeerKind::Reply;
    ensure(extras.disposition.is_some() == is_reply, || {
        format!(
            "message body: a reply always has a disposition and nothing else carries one, got {:?} on {:?}",
            extras.disposition, extras.kind
        )
    })?;
    let may_wait = matches!(
        extras.disposition,
        Some(Disposition::Refused | Disposition::BudgetExhausted)
    );
    ensure(extras.retry_after.is_none() || may_wait, || {
        format!(
            "message body: only a refused or budget_exhausted reply carries retry_after, got {:?} on {:?} {:?}",
            extras.retry_after, extras.kind, extras.disposition
        )
    })?;
    let parts = first(entries, "parts");
    let items = parts.and_then(Value::as_array);
    let past_the_cap = items.map_or(0, |items| items.len().saturating_sub(MAX_PARTS));
    let known_typed = items.map_or(0, |items| {
        items
            .iter()
            .take(MAX_PARTS)
            .filter(|item| {
                item.as_map()
                    .and_then(|entries| first(entries, "type"))
                    .is_some_and(|kind| match kind {
                        Value::String(text) => PART_TYPES
                            .iter()
                            .any(|known| known.as_bytes() == text.as_bytes()),
                        _ => false,
                    })
            })
            .count()
    });
    ensure(extras.parts <= known_typed, || {
        format!(
            "message body: {} parts decoded from the first {MAX_PARTS} elements, which name {known_typed} known types",
            extras.parts
        )
    })?;
    let expected_dropped = if parts.is_some_and(|value| !value.is_array()) {
        1
    } else {
        u32::try_from(known_typed - extras.parts + past_the_cap).map_err(|err| err.to_string())?
    };
    ensure(extras.dropped_parts == expected_dropped, || {
        format!(
            "message body: a parts that is not a list counts one dropped, else every element past the first {MAX_PARTS} and every known type within them not read; got {} for {parts:?}",
            extras.dropped_parts
        )
    })
}

#[derive(Debug, Arbitrary)]
struct BodyGen {
    v: Likely<Version1>,
    kind: Likely<KindGen>,
    id: Likely<IdGen>,
    in_reply_to: Unlikely<IdGen>,
    title: Unlikely<TextField>,
    content: Likely<TextField>,
    fields: Unlikely<FieldsValue>,
    ts: Likely<TsGen>,
    thread: Unlikely<IdGen>,
    disposition: Unlikely<DispositionGen>,
    retry_after: Unlikely<UintField>,
    parts: Unlikely<PartsGen>,
    shape: Shape,
    replace: Unlikely<ArbValue>,
}

impl BodyGen {
    fn into_value(self) -> Value {
        let map = self.shape.map(vec![
            (key("v"), present(self.v, version1)),
            (key("kind"), present(self.kind, KindGen::into_value)),
            (key("id"), present(self.id, IdGen::into_value)),
            (
                key("in_reply_to"),
                rare(self.in_reply_to, IdGen::into_value),
            ),
            (key("title"), rare(self.title, text)),
            (key("content"), present(self.content, text)),
            (key("fields"), rare(self.fields, FieldsValue::into_value)),
            (key("ts"), present(self.ts, TsGen::into_value)),
            (key("thread"), rare(self.thread, IdGen::into_value)),
            (
                key("disposition"),
                rare(self.disposition, DispositionGen::into_value),
            ),
            (key("retry_after"), rare(self.retry_after, uint)),
            (key("parts"), rare(self.parts, PartsGen::into_value)),
        ]);
        or_replaced(map, self.replace)
    }
}

/// The body gate: not a map first, then the first `v` not equal to 1.
fn expect_body_gate(value: &Value) -> Option<&'static str> {
    let Some(entries) = value.as_map() else {
        return Some(BODY_REASONS[0]);
    };
    (first(entries, "v").and_then(Value::as_u64) != Some(PEER_WIRE_VERSION))
        .then_some(BODY_REASONS[1])
}

fn check_body(value: &Value) -> Result<(), String> {
    let gate = expect_body_gate(value);
    match from_received_body(&ReceivedBody::from_value(value)) {
        Err(reason) => {
            ensure(BODY_REASONS.contains(&reason), || {
                format!("message body: `{reason}` is not one of the refusals the body table names")
            })?;
            match gate {
                Some(expected) => ensure(reason == expected, || {
                    format!(
                        "message body: the first failure decides; expected `{expected}`, got `{reason}`"
                    )
                }),
                None => Ok(()),
            }
        }
        Ok((body, sizes)) => {
            ensure(gate.is_none(), || {
                format!(
                    "message body: a body that is not a map or not version 1 must be refused, got {body:?}"
                )
            })?;
            let entries = value
                .as_map()
                .ok_or_else(|| "message body: a decoded body came from a map".to_string())?;
            let sent_ts = first(entries, "ts")
                .and_then(Value::as_f64)
                .filter(|ts| ts.is_finite());
            ensure(body.timestamp == sent_ts, || {
                format!(
                    "message body: ts reads as the finite number sent or as absent; expected {sent_ts:?}, got {:?} for {:?}",
                    body.timestamp,
                    first(entries, "ts")
                )
            })?;
            check_in_reply_to_per_kind(body.kind, body.in_reply_to.as_deref())?;
            check_extras(entries, &DecodedExtras::of_body(&body))?;
            let peer = OutboundPeer {
                kind: body.kind,
                id: body.id.clone(),
                in_reply_to: body.in_reply_to.clone(),
                title: body.title.clone(),
                content: body.content.clone(),
                fields: body.fields.clone(),
                parts: body.parts.clone(),
                thread: body.thread.clone(),
                disposition: body.disposition,
                retry_after: body.retry_after,
            };
            let ts = body.timestamp.unwrap_or(0.0);
            let again = from_request_body(&to_request_body(&peer, ts));
            let re_sent = PeerBody {
                dropped_parts: 0,
                timestamp: Some(ts),
                ..body.clone()
            };
            ensure(again.as_ref() == Ok(&re_sent), || {
                format!(
                    "message body round trip: from_request_body(to_request_body(body)) must equal body with nothing dropped; got {again:?} for {body:?}"
                )
            })?;
            check_admission(&body.parts, &sizes.parts, body.dropped_parts)
        }
    }
}

/// The sizes as read of the parts `admitted` kept, matched in order against the parts
/// read, since admission only ever drops.
fn kept_sizes<'a>(
    parts: &[RawPart],
    sizes: &'a [PartSizes],
    admitted: &[RawPart],
) -> Result<Vec<&'a PartSizes>, String> {
    let mut read = parts.iter().zip(sizes);
    admitted
        .iter()
        .map(|part| {
            read.by_ref()
                .find(|(candidate, _)| *candidate == part)
                .map(|(_, sizes)| sizes)
                .ok_or_else(|| format!("message parts: {part:?} was admitted but not read"))
        })
        .collect()
}

/// The receiver's part admission on what a codec read, with no inbox to stage into: what
/// `admit_parts` keeps fits every cap on the sizes the parts arrived at and the message
/// keeps only what passed, every file name and reference still a wire path, no inline
/// file kept as a path, and every part the sender attached either kept or counted.
fn check_admission(
    parts: &[RawPart],
    wire: &PartsWire,
    dropped_on_read: u32,
) -> Result<(), String> {
    let source_destination = "0b".repeat(ADDRESS_HASH_SIZE);
    ensure(wire.sizes.len() == parts.len(), || {
        format!(
            "message parts: {} parts read but {} measured",
            parts.len(),
            wire.sizes.len()
        )
    })?;
    let (admitted, dropped) = admit_parts(
        parts.to_vec(),
        wire,
        &PartLimits::default(),
        &source_destination,
    );
    ensure(admitted.len() <= MAX_PARTS, || {
        format!(
            "message parts: at most {MAX_PARTS} parts are admitted, got {}",
            admitted.len()
        )
    })?;
    let kept = kept_sizes(parts, &wire.sizes, &admitted)?;
    let received = wire.header + kept.iter().map(|sizes| sizes.element).sum::<usize>();
    ensure(received <= MAX_PARTS_BYTES, || {
        format!(
            "message parts: the admitted parts took {received} bytes as received, over {MAX_PARTS_BYTES}"
        )
    })?;
    let inline_total: u64 = kept.iter().map(|sizes| sizes.inline).sum();
    ensure(inline_total <= MAX_INLINE_FILE_TOTAL, || {
        format!("message parts: {inline_total} inline bytes admitted, over {MAX_INLINE_FILE_TOTAL}")
    })?;
    let listed = u32::try_from(parts.len()).map_err(|err| err.to_string())?;
    let kept_by_admission = u32::try_from(admitted.len()).map_err(|err| err.to_string())?;
    ensure(kept_by_admission + dropped == listed, || {
        format!(
            "message parts: {listed} parts read, {kept_by_admission} admitted and {dropped} dropped"
        )
    })?;

    let message = PeerMessage::new_with_fields(
        RawPeerMessage {
            source_identity: "0a".repeat(ADDRESS_HASH_SIZE),
            source_destination,
            destination: "0c".repeat(ADDRESS_HASH_SIZE),
            title: None,
            content: "hello".to_string(),
            content_lossy: false,
            fields: None,
            timestamp: FIXED_NOW_SECS as f64,
            message_id: "m-1".to_string(),
            in_reply_to: None,
            kind: PeerKind::Message,
            via: PeerVia::Direct,
            thread: None,
            disposition: None,
            retry_after: None,
            parts: parts.to_vec(),
            dropped_parts: dropped_on_read,
        },
        None,
        wire,
        &PartLimits::default(),
        None,
    );
    ensure(message.parts.len() <= admitted.len(), || {
        format!(
            "message parts: the message keeps {} parts of {} admitted",
            message.parts.len(),
            admitted.len()
        )
    })?;
    for part in &message.parts {
        let Part::File {
            name,
            staged,
            reference,
            ..
        } = part
        else {
            continue;
        };
        ensure(WirePath::parse(name).is_ok(), || {
            format!("message parts: a kept file name is a wire path, got {name:?}")
        })?;
        ensure(
            reference
                .as_deref()
                .is_none_or(|path| WirePath::parse(path).is_ok()),
            || format!("message parts: a kept file reference is a wire path, got {reference:?}"),
        )?;
        ensure(staged.is_none(), || {
            format!("message parts: nothing is staged without an inbox, got {staged:?}")
        })?;
    }
    let kept = u32::try_from(message.parts.len()).map_err(|err| err.to_string())?;
    ensure(
        kept + message.dropped_parts == listed + dropped_on_read,
        || {
            format!(
                "message parts: {listed} read and {dropped_on_read} unreadable, but {kept} kept and {} dropped",
                message.dropped_parts
            )
        },
    )
}

// --- /knock body -----------------------------------------------------------------------

#[derive(Debug, Arbitrary)]
struct IntroGen {
    intro: Likely<TextField>,
    shape: Shape,
    replace: Unlikely<ArbValue>,
}

impl IntroGen {
    fn into_value(self) -> Value {
        let map = self
            .shape
            .map(vec![(key("intro"), present(self.intro, text))]);
        or_replaced(map, self.replace)
    }
}

fn check_intro(value: &Value) -> Result<(), String> {
    let observed = intro_from_request_body(Some(value));
    let expected = value
        .as_map()
        .and_then(|entries| {
            entries
                .iter()
                .find(|(name, _)| name.as_str() == Some("intro"))
                .and_then(|(_, intro)| intro.as_str())
        })
        .and_then(|intro| display_text(intro, KNOCK_INTRO_MAX_CHARS));
    ensure(observed == expected, || {
        format!(
            "knock body: the intro is the first `str` `intro` of a map, cleaned, else none; expected {expected:?}, got {observed:?}"
        )
    })?;
    let Some(intro) = observed else {
        return Ok(());
    };
    ensure(intro.chars().count() <= KNOCK_INTRO_MAX_CHARS, || {
        format!("knock body: a read intro is at most {KNOCK_INTRO_MAX_CHARS} characters")
    })?;
    ensure(
        display_text(&intro, KNOCK_INTRO_MAX_CHARS).as_deref() == Some(intro.as_str()),
        || "knock body: display_text is idempotent on an intro it produced".to_string(),
    )
}

// --- announce app_data -----------------------------------------------------------------

#[derive(Debug, Arbitrary)]
enum NameGen {
    Text(String),
    Bytes(Vec<u8>),
    /// `64 + n % 4` ASCII bytes, straddling the cap.
    Long(u8),
    Empty,
    /// Valid text with one control or format character spliced in.
    Control(String, u8),
}

#[derive(Debug, Arbitrary)]
struct AnnounceGen {
    magic: Likely<()>,
    version: u16,
    name: NameGen,
}

impl AnnounceGen {
    fn into_bytes(self) -> Vec<u8> {
        let mut out = Vec::new();
        match self.magic.0 {
            Some(()) => out.extend_from_slice(&ANNOUNCE_MAGIC),
            None => {
                let mut wrong = ANNOUNCE_MAGIC;
                wrong[ANNOUNCE_MAGIC.len() - 1] ^= 0x01;
                out.extend_from_slice(&wrong);
            }
        }
        out.extend_from_slice(&self.version.to_be_bytes());
        match self.name {
            NameGen::Text(name) => out.extend_from_slice(name.as_bytes()),
            NameGen::Bytes(bytes) => out.extend_from_slice(&bytes),
            NameGen::Long(n) => out.extend(std::iter::repeat_n(
                b'a',
                MAX_DISPLAY_NAME_BYTES + usize::from(n) % 4,
            )),
            NameGen::Empty => {}
            NameGen::Control(name, which) => {
                let controls = ['\u{7}', '\u{200B}', '\u{202E}', '\u{2028}', '\u{FEFF}'];
                let mut name = name;
                name.push(controls[usize::from(which) % controls.len()]);
                out.extend_from_slice(name.as_bytes());
            }
        }
        out
    }
}

/// The announce layout: length and magic, a big-endian version, a name of at most 64
/// bytes that is UTF-8 with no control or invisible character, an empty name is no name,
/// and every byte from 7 on is the name.
fn expect_announce(bytes: &[u8]) -> Option<(u16, Option<&str>)> {
    let (magic, rest) = bytes.split_at_checked(ANNOUNCE_MAGIC.len())?;
    if magic != ANNOUNCE_MAGIC {
        return None;
    }
    let (version, name) = rest.split_at_checked(2)?;
    let version = u16::from_be_bytes([version[0], version[1]]);
    if name.len() > MAX_DISPLAY_NAME_BYTES {
        return None;
    }
    let name = std::str::from_utf8(name).ok()?;
    if name.chars().any(is_control_or_invisible) {
        return None;
    }
    Some((version, (!name.is_empty()).then_some(name)))
}

fn check_announce(bytes: &[u8]) -> Result<(), String> {
    let observed = AnnounceAppData::decode(bytes);
    let expected = expect_announce(bytes);
    match (&expected, &observed) {
        (None, None) => Ok(()),
        (Some((version, name)), Some(decoded)) => {
            ensure(
                decoded.version == *version && decoded.display_name.as_deref() == *name,
                || {
                    format!(
                        "announce: expected version {version} name {name:?}, decoded {decoded:?}"
                    )
                },
            )?;
            let reencoded = decoded
                .encode()
                .map_err(|err| format!("announce: encode refused a name decode accepted: {err}"))?;
            ensure(reencoded == bytes, || {
                "announce: encode(decode(bytes)) must be the same bytes".to_string()
            })
        }
        _ => Err(format!(
            "announce: the predicate says {expected:?}, the decoder says {observed:?}"
        )),
    }
}

// --- LXMF custom fields (sections 8.6 and 10.8) ----------------------------------------

const PEER_REASONS: [&str; 8] = [
    "custom data is missing or not a map",
    "name_hash is missing or not binary",
    "name_hash is not 10 bytes",
    "kind is missing or unknown",
    "id is missing or blank",
    "id is too long or has characters outside the id alphabet",
    "in_reply_to is not a message id",
    "in_reply_to is missing on a reply",
];

const KNOCK_REASONS: [&str; 3] = [
    "custom data is missing or not a map",
    "name_hash is missing or not binary",
    "name_hash is not 10 bytes",
];

#[derive(Debug, Arbitrary)]
enum TypeTag {
    PeerStr,
    PeerBin,
    KnockStr,
    KnockBin,
    AccessStr,
    AccessBin,
    Other(Scalar),
}

impl TypeTag {
    fn into_value(self) -> Value {
        match self {
            Self::PeerStr => Value::from(PEER_MESSAGE_TYPE),
            Self::PeerBin => Value::Binary(PEER_MESSAGE_TYPE.as_bytes().to_vec()),
            Self::KnockStr => Value::from(KNOCK_TYPE),
            Self::KnockBin => Value::Binary(KNOCK_TYPE.as_bytes().to_vec()),
            Self::AccessStr => Value::from(ACCESS_TYPE),
            Self::AccessBin => Value::Binary(ACCESS_TYPE.as_bytes().to_vec()),
            Self::Other(odd) => odd.into_value(),
        }
    }
}

#[derive(Debug, Arbitrary)]
struct DataGen {
    name_hash: Likely<NameHashGen>,
    kind: Unlikely<KindGen>,
    id: Unlikely<IdGen>,
    in_reply_to: Unlikely<IdGen>,
    fields: Unlikely<FieldsValue>,
    thread: Unlikely<IdGen>,
    disposition: Unlikely<DispositionGen>,
    retry_after: Unlikely<UintField>,
    parts: Unlikely<PartsGen>,
    shape: Shape,
    replace: Unlikely<Scalar>,
}

/// An LXMF `fields` map: the custom type under `0xFB`, the custom data under `0xFC`.
#[derive(Debug, Arbitrary)]
struct FieldsGen {
    tag: Likely<TypeTag>,
    data: Likely<DataGen>,
    shape: Shape,
    replace: Unlikely<ArbValue>,
}

impl FieldsGen {
    fn into_value(self) -> Value {
        let data = |data: DataGen| {
            let map = data.shape.map(vec![
                (
                    key("name_hash"),
                    present(data.name_hash, NameHashGen::into_value),
                ),
                (key("kind"), rare(data.kind, KindGen::into_value)),
                (key("id"), rare(data.id, IdGen::into_value)),
                (
                    key("in_reply_to"),
                    rare(data.in_reply_to, IdGen::into_value),
                ),
                (key("fields"), rare(data.fields, FieldsValue::into_value)),
                (key("thread"), rare(data.thread, IdGen::into_value)),
                (
                    key("disposition"),
                    rare(data.disposition, DispositionGen::into_value),
                ),
                (key("retry_after"), rare(data.retry_after, uint)),
                (key("parts"), rare(data.parts, PartsGen::into_value)),
            ]);
            sub_map(map, data.replace)
        };
        let map = self.shape.map(vec![
            (
                Value::from(FIELD_CUSTOM_TYPE),
                present(self.tag, TypeTag::into_value),
            ),
            (Value::from(FIELD_CUSTOM_DATA), present(self.data, data)),
        ]);
        or_replaced(map, self.replace)
    }
}

/// `None` when the fields do not carry `tag` under `0xFB` as `str` or `bin`; otherwise
/// the 10-byte `name_hash` of the first `0xFC` map, when there is one.
fn expect_typed(fields: &Value, tag: &str) -> Option<Option<[u8; NAME_HASH_LEN]>> {
    let entries = fields.as_map()?;
    let field = |number: u8| {
        entries
            .iter()
            .find(|(name, _)| name.as_u64() == Some(u64::from(number)))
            .map(|(_, value)| value)
    };
    let typed = match field(FIELD_CUSTOM_TYPE)? {
        Value::String(text) => text.as_str() == Some(tag),
        Value::Binary(bytes) => bytes == tag.as_bytes(),
        _ => false,
    };
    if !typed {
        return None;
    }
    let name_hash = field(FIELD_CUSTOM_DATA)
        .and_then(Value::as_map)
        .and_then(|data| {
            data.iter()
                .find(|(name, _)| name.as_str() == Some("name_hash"))
                .map(|(_, value)| value)
        })
        .and_then(|value| match value {
            Value::Binary(bytes) => <[u8; NAME_HASH_LEN]>::try_from(bytes.as_slice()).ok(),
            _ => None,
        });
    Some(name_hash)
}

/// The first `0xFC` map's entries, when the fields carry one.
fn custom_data(fields: &Value) -> Option<&[(Value, Value)]> {
    fields
        .as_map()?
        .iter()
        .find(|(name, _)| name.as_u64() == Some(u64::from(FIELD_CUSTOM_DATA)))
        .and_then(|(_, value)| value.as_map())
        .map(Vec::as_slice)
}

/// The content every generated LXMF message carries, the reason of an access request.
const INBOUND_CONTENT: &str = "hello";

pub(super) fn inbound_with(fields: Value) -> InboundMessage {
    inbound_message(INBOUND_CONTENT.as_bytes().to_vec(), fields)
}

fn inbound_message(content: Vec<u8>, fields: Value) -> InboundMessage {
    InboundMessage {
        transient_id: [1u8; 32],
        message_id: [2u8; 32],
        source_identity_hash: "0a".repeat(ADDRESS_HASH_SIZE),
        source_delivery_hash: "0b".repeat(ADDRESS_HASH_SIZE),
        timestamp: 1_700_000_000.0,
        title: None,
        content: Some(content),
        fields: Some(fields),
        raw_fields: None,
        stamp_value: None,
    }
}

fn check_peer_fields(fields: &Value) -> Result<(), String> {
    let (observed, sizes) = decode_received_peer_lxmf(&inbound_with(fields.clone()));
    match (expect_typed(fields, PEER_MESSAGE_TYPE), &observed) {
        (None, PeerLxmf::NotAPeer) => Ok(()),
        (Some(_), PeerLxmf::Malformed(reason)) => ensure(PEER_REASONS.contains(reason), || {
            format!("peer fields: `{reason}` is not a refusal the peer message table names")
        }),
        (Some(Some(expected)), PeerLxmf::Peer(peer)) => {
            ensure(peer.name_hash == expected, || {
                "peer fields: the peer's name_hash is the 10-byte bin under the custom data"
                    .to_string()
            })?;
            let data = custom_data(fields)
                .ok_or_else(|| "peer fields: a peer came from a custom data map".to_string())?;
            check_in_reply_to_per_kind(peer.kind, peer.in_reply_to.as_deref())?;
            check_extras(data, &DecodedExtras::of_peer(peer))?;
            check_admission(&peer.parts, &sizes.parts, peer.dropped_parts)
        }
        (expected, observed) => Err(format!(
            "peer fields: typed={expected:?} by the predicate, decoded as {observed:?}"
        )),
    }
}

fn check_knock_fields(fields: &Value) -> Result<(), String> {
    let observed = decode_knock_message(&inbound_with(fields.clone()));
    match (expect_typed(fields, KNOCK_TYPE), &observed) {
        (None, KnockMessage::NotAKnock) => Ok(()),
        (Some(_), KnockMessage::Malformed(reason)) => {
            ensure(KNOCK_REASONS.contains(reason), || {
                format!("knock fields: `{reason}` is not a refusal the knock message table names")
            })
        }
        (Some(Some(expected)), KnockMessage::Knock { name_hash, .. }) => {
            ensure(*name_hash == expected, || {
                "knock fields: the knock's name_hash is the 10-byte bin under the custom data"
                    .to_string()
            })
        }
        (expected, observed) => Err(format!(
            "knock fields: typed={expected:?} by the predicate, decoded as {observed:?}"
        )),
    }
}

// --- client-side decoders: refusal code, version refusal, dispatch error ---------------

const REFUSAL_CODES: [u64; 8] = [0xf0, 0xf1, 0xf3, 0xf4, 0xf5, 0xf6, 0xfd, 0xfe];

#[derive(Debug, Arbitrary)]
enum CodeGen {
    Known(u8),
    Byte(u8),
    Uint(u64),
    Any(ArbValue),
}

impl CodeGen {
    fn into_value(self) -> Value {
        match self {
            Self::Known(i) => Value::from(REFUSAL_CODES[usize::from(i) % REFUSAL_CODES.len()]),
            Self::Byte(n) => Value::from(n),
            Self::Uint(n) => Value::from(n),
            Self::Any(value) => value.into_value(),
        }
    }
}

fn check_refusal_code(value: &Value) -> Result<(), String> {
    let observed = RefusalCode::from_wire(value);
    let expected = value.as_u64().filter(|code| REFUSAL_CODES.contains(code));
    match (expected, observed) {
        (None, None) => Ok(()),
        (Some(code), Some(refusal)) => ensure(
            refusal.to_wire() == Value::from(code)
                && RefusalCode::from_wire(&refusal.to_wire()) == Some(refusal),
            || {
                format!(
                    "refusal code: to_wire must give back the bare uint {code:#x} and read as the same code"
                )
            },
        ),
        _ => Err(format!(
            "refusal code: a uint among the eight codes and nothing else is a refusal; {value} read as {observed:?}"
        )),
    }
}

#[derive(Debug, Arbitrary)]
enum RefusalTag {
    Right,
    Other(Scalar),
}

#[derive(Debug, Arbitrary)]
enum FoundGen {
    Nil,
    Version(u16),
    Odd(Scalar),
}

#[derive(Debug, Arbitrary)]
struct VersionRefusalGen {
    refusal: Likely<RefusalTag>,
    found: Likely<FoundGen>,
    min: Likely<U16Field>,
    max: Likely<U16Field>,
    shape: Shape,
    replace: Unlikely<ArbValue>,
}

impl VersionRefusalGen {
    fn into_value(self) -> Value {
        let map = self.shape.map(vec![
            (
                key("refusal"),
                present(self.refusal, |tag| match tag {
                    RefusalTag::Right => Value::from("unsupported_version"),
                    RefusalTag::Other(odd) => odd.into_value(),
                }),
            ),
            (
                key("found"),
                present(self.found, |found| match found {
                    FoundGen::Nil => Value::Nil,
                    FoundGen::Version(v) => Value::from(v),
                    FoundGen::Odd(odd) => odd.into_value(),
                }),
            ),
            (key("min"), present(self.min, |n| n.into_value(Value::from))),
            (key("max"), present(self.max, |n| n.into_value(Value::from))),
        ]);
        or_replaced(map, self.replace)
    }
}

fn u16_of(value: &Value) -> Option<u16> {
    u16::try_from(value.as_u64()?).ok()
}

/// The version refusal as a predicate: a map whose first `refusal` is the string, first
/// `found` is nil or a `uint` fitting u16, first `min` and `max` `uint`s fitting u16;
/// anything looser is a body.
fn expect_version_refusal(value: &Value) -> Option<VersionRefusal> {
    let entries = value.as_map()?;
    let field = |name: &str| {
        entries
            .iter()
            .find(|(name_value, _)| name_value.as_str() == Some(name))
            .map(|(_, value)| value)
    };
    if field("refusal")?.as_str()? != "unsupported_version" {
        return None;
    }
    let found = match field("found")? {
        Value::Nil => None,
        other => Some(u16_of(other)?),
    };
    Some(VersionRefusal {
        found,
        min: u16_of(field("min")?)?,
        max: u16_of(field("max")?)?,
    })
}

fn check_version_refusal(value: &Value) -> Result<(), String> {
    let observed = VersionRefusal::from_value(value);
    let expected = expect_version_refusal(value);
    ensure(observed == expected, || {
        format!("version refusal: the predicate reads {expected:?}, the decoder {observed:?}")
    })?;
    match observed {
        Some(refusal) => ensure(
            VersionRefusal::from_value(&refusal.to_value()) == Some(refusal.clone()),
            || {
                format!(
                    "version refusal round trip: from_value(to_value(r)) must equal r for {refusal:?}"
                )
            },
        ),
        None => Ok(()),
    }
}

#[derive(Debug, Arbitrary)]
enum ErrorTag {
    UnknownPath,
    NoProvider,
    Other(Scalar),
}

#[derive(Debug, Arbitrary)]
enum PathHashGen {
    Hex([u8; ADDRESS_HASH_SIZE]),
    Upper([u8; ADDRESS_HASH_SIZE]),
    Short([u8; ADDRESS_HASH_SIZE - 1]),
    Long([u8; ADDRESS_HASH_SIZE + 1]),
    Odd(Scalar),
}

#[derive(Debug, Arbitrary)]
enum PathTextGen {
    Status,
    Message,
    Knock,
    List,
    Fetch,
    Access,
    Other(String),
    Odd(Scalar),
}

#[derive(Debug, Arbitrary)]
struct DispatchErrorGen {
    error: Likely<ErrorTag>,
    path_hash: Likely<PathHashGen>,
    path: Likely<PathTextGen>,
    shape: Shape,
    replace: Unlikely<ArbValue>,
}

impl DispatchErrorGen {
    fn into_value(self) -> Value {
        let map = self.shape.map(vec![
            (
                key("error"),
                present(self.error, |tag| match tag {
                    ErrorTag::UnknownPath => Value::from("unknown_path"),
                    ErrorTag::NoProvider => Value::from("no_provider"),
                    ErrorTag::Other(odd) => odd.into_value(),
                }),
            ),
            (
                key("path_hash"),
                present(self.path_hash, |hash| match hash {
                    PathHashGen::Hex(bytes) => Value::from(hex_lower(&bytes)),
                    PathHashGen::Upper(bytes) => {
                        Value::from(hex_lower(&bytes).to_ascii_uppercase())
                    }
                    PathHashGen::Short(bytes) => Value::from(hex_lower(&bytes)),
                    PathHashGen::Long(bytes) => Value::from(hex_lower(&bytes)),
                    PathHashGen::Odd(odd) => odd.into_value(),
                }),
            ),
            (
                key("path"),
                present(self.path, |path| match path {
                    PathTextGen::Status => Value::from(STATUS_PATH),
                    PathTextGen::Message => Value::from(MESSAGE_PATH),
                    PathTextGen::Knock => Value::from(KNOCK_PATH),
                    PathTextGen::List => Value::from(LIST_PATH),
                    PathTextGen::Fetch => Value::from(FETCH_PATH),
                    PathTextGen::Access => Value::from(ACCESS_PATH),
                    PathTextGen::Other(path) => Value::from(path),
                    PathTextGen::Odd(odd) => odd.into_value(),
                }),
            ),
        ]);
        or_replaced(map, self.replace)
    }
}

/// The dispatch error as a predicate: `error` a `str` naming one of the two kinds; for
/// `unknown_path` the map holds only `error` and `path_hash`, once each, and `path_hash` is
/// exactly 32 lowercase hex digits; for `no_provider` `path` is one of the known paths
/// (`KNOWN_PATHS`), first occurrence winning.
fn expect_dispatch_error(value: &Value) -> Option<DispatchError> {
    let entries = value.as_map()?;
    let field = |name: &str| {
        entries
            .iter()
            .find(|(name_value, _)| name_value.as_str() == Some(name))
            .and_then(|(_, value)| value.as_str())
    };
    match field("error")? {
        "unknown_path" => {
            let path_hash = field("path_hash")?;
            let mut keys: Vec<Option<&str>> = entries
                .iter()
                .map(|(name_value, _)| name_value.as_str())
                .collect();
            keys.sort_unstable();
            let only_the_two_keys = keys == [Some("error"), Some("path_hash")];
            let lower_hex = path_hash.len() == 2 * ADDRESS_HASH_SIZE
                && path_hash
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
            (only_the_two_keys && lower_hex).then(|| DispatchError::UnknownPath {
                path_hash: path_hash.to_string(),
            })
        }
        "no_provider" => {
            let path = field("path")?;
            KNOWN_PATHS
                .contains(&path)
                .then(|| DispatchError::NoProvider {
                    path: path.to_string(),
                })
        }
        _ => None,
    }
}

fn check_dispatch_error(value: &Value) -> Result<(), String> {
    let observed = DispatchError::from_value(value);
    let expected = expect_dispatch_error(value);
    ensure(observed == expected, || {
        format!("dispatch error: the predicate reads {expected:?}, the decoder {observed:?}")
    })?;
    match observed {
        Some(error) => ensure(
            DispatchError::from_value(&error.to_value()) == Some(error.clone()),
            || {
                format!(
                    "dispatch error round trip: from_value(to_value(e)) must equal e for {error:?}"
                )
            },
        ),
        None => Ok(()),
    }
}

// --- pending question store, jsonl -----------------------------------------------------

const MAX_LINES: usize = 24;

#[derive(Debug, Arbitrary)]
struct RecordGen {
    id: u32,
    question: String,
    /// Seconds before `FIXED_NOW_SECS`, modulo twice the TTL so half the records have expired.
    age_secs: u32,
    timeout_secs: u16,
    answered: bool,
    with_reply: bool,
}

impl RecordGen {
    fn record(self) -> PendingRecord {
        let age = u64::from(self.age_secs) % (2 * PENDING_TTL.as_secs());
        let sent_at = UNIX_EPOCH + Duration::from_secs(FIXED_NOW_SECS - age);
        let id = format!("q{:08x}", self.id);
        let reply = self.with_reply.then(|| {
            PeerMessage::fixture()
                .with_source_identity("0a".repeat(ADDRESS_HASH_SIZE))
                .with_source_destination("0b".repeat(ADDRESS_HASH_SIZE))
                .with_destination("0c".repeat(ADDRESS_HASH_SIZE))
                .with_content("answer")
                .with_message_id(format!("r{:08x}", self.id))
                .with_in_reply_to(Some(id.clone()))
                .with_kind(PeerKind::Reply)
        });
        PendingRecord {
            version: PENDING_RECORD_VERSION,
            id: id.clone(),
            peer_destination: "0b".repeat(ADDRESS_HASH_SIZE),
            peer_identity: "0a".repeat(ADDRESS_HASH_SIZE),
            thread: id,
            question: self.question.chars().take(40).collect(),
            sent_at: Rfc3339::at(sent_at),
            timeout_at: Rfc3339::at(sent_at + Duration::from_secs(u64::from(self.timeout_secs))),
            state: if self.answered {
                PendingState::Answered
            } else {
                PendingState::Open
            },
            reply,
            kind: CorrelationKind::Ask,
            profile: None,
            sent_by: SentBy::Human,
        }
    }
}

#[derive(Debug, Arbitrary)]
enum LineGen {
    Record(RecordGen),
    Blank,
    Garbage(String),
    Version(RecordGen, u8),
    Stamp(RecordGen, String),
    Missing(RecordGen, u8),
    Unknown(RecordGen, String),
}

impl LineGen {
    fn into_line(self) -> String {
        let json = |record: RecordGen| serde_json::to_value(record.record()).unwrap();
        let object = match self {
            Self::Record(record) => json(record),
            Self::Blank => return "  ".to_string(),
            Self::Garbage(text) => return text.replace(['\n', '\r'], " "),
            Self::Version(record, version) => {
                let mut object = json(record);
                object["version"] = serde_json::Value::from(version);
                object
            }
            Self::Stamp(record, stamp) => {
                let mut object = json(record);
                object["sent_at"] = serde_json::Value::from(stamp);
                object
            }
            Self::Missing(record, which) => {
                let mut object = json(record);
                if let Some(map) = object.as_object_mut() {
                    let keys: Vec<String> = map.keys().cloned().collect();
                    if let Some(name) = keys.get(usize::from(which) % keys.len().max(1)) {
                        map.remove(name);
                    }
                }
                object
            }
            Self::Unknown(record, name) => {
                let mut object = json(record);
                object[name] = serde_json::Value::from(42);
                object
            }
        };
        serde_json::to_string(&object).unwrap()
    }
}

#[derive(Debug, Arbitrary)]
struct JsonlGen {
    lines: Vec<LineGen>,
}

impl JsonlGen {
    fn into_text(self) -> String {
        let mut text = String::new();
        for line in self.lines.into_iter().take(MAX_LINES) {
            text.push_str(&line.into_line());
            text.push('\n');
        }
        text
    }
}

/// The file rule of `JsonlStore::list`: every non-blank line is a current-version pending record
/// with an RFC 3339 `sent_at`, or the whole file is refused naming the first line that is not.
fn expect_pending(text: &str) -> Result<Vec<PendingRecord>, usize> {
    text.lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
        .map(|(index, line)| {
            serde_json::from_str::<PendingRecord>(line)
                .ok()
                .filter(|record| {
                    record.version == PENDING_RECORD_VERSION && record.sent_at.time().is_some()
                })
                .ok_or(index + 1)
        })
        .collect()
}

fn check_pending(fx: &CodecFixture, payload: &[u8]) -> Result<(), String> {
    let text = String::from_utf8_lossy(payload);
    let store = PendingStore::new(&fx.tmp.path, "fuzz");
    fs::create_dir_all(store.path().parent().unwrap()).unwrap();
    fs::write(store.path(), text.as_bytes()).unwrap();
    let observed = store.load_pending(fx.now);
    match (expect_pending(&text), observed) {
        (Err(line), Err(err)) => ensure(
            format!("{err:#}").contains(&format!("line {line} ")),
            || format!("the refusal must name the first bad line ({line}): {err:#}"),
        ),
        (Ok(records), Ok(loaded)) => ensure(
            loaded.len() <= records.len()
                && loaded.iter().all(|record| {
                    record.version == PENDING_RECORD_VERSION
                        && (record.state != PendingState::Answered || record.reply.is_some())
                        && records.contains(record)
                }),
            || {
                format!(
                    "load_pending returns a subset of the file's current-version records, each awaiting a reply or carrying its reply; file {}, loaded {}",
                    records.len(),
                    loaded.len()
                )
            },
        ),
        (Err(line), Ok(loaded)) => Err(format!(
            "the loader accepted a file whose line {line} is not a current-version pending record with an RFC 3339 sent_at; loaded {}",
            loaded.len()
        )),
        (Ok(records), Err(err)) => Err(format!(
            "the loader refused a file of {} valid records: {err:#}",
            records.len()
        )),
    }
}
