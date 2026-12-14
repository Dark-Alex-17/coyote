//! Outbound LXMF store-and-forward: handing one message to a propagation node so it can be
//! fetched later by a recipient that is offline now. This is the client side of the
//! reference `LXMRouter` propagation path and nothing more: no node discovery, no fetching,
//! no retry bookkeeping.
//!
//! Upstream `pack_propagation_transient_with_rng` encrypts to the recipient's long-term
//! identity key (`lxmf-core/src/message/wire.rs:335-358`), where the reference prefers the
//! latest announced ratchet (`LXMessage.py:445-446`). Python recipients still decrypt such
//! a message through their identity-key fallback, so this is a forward-secrecy gap, not an
//! interop one.

use crate::mesh::destination_address;
use crate::mesh::request::{
    DEFAULT_LINK_TIMEOUT, Deadline, NAME_HASH_LEN, RefusalCode, RequestError, SizeBranch,
    open_link, short,
};

use lxmf_core::announce::{pn_stamp_cost_from_app_data, validate_pn_announce_data};
use lxmf_core::constants::APP_NAME;
use lxmf_core::identity::PrivateIdentity;
use lxmf_core::message::{Payload, WireMessage};
use lxmf_core::stamp::{
    PROPAGATION_STAMP_SIZE, generate_propagation_stamp_with_value_until_cancelled,
};
use rns_transport::PacketContext;
use rns_transport::destination::link::{Link, LinkEvent, LinkEventData, LinkId, LinkStatus};
use rns_transport::destination::{DestinationDesc, DestinationName, SingleOutputDestination};
use rns_transport::error::RnsError;
use rns_transport::hash::{AddressHash, Hash};
use rns_transport::identity::Identity;
use rns_transport::identity_bridge::{to_core_identity, to_transport_identity};
use rns_transport::rand_core::OsRng;
use rns_transport::resource::{OutboundFailure, OutboundResult};
use rns_transport::transport::{SendPacketOutcome, Transport};
use std::fmt;
use std::io::Cursor;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::broadcast;
use tokio::time::{Instant, sleep_until, timeout};
use tokio_util::sync::CancellationToken;

/// The highest announced stamp cost this node will mine for when posting; `prepare_envelope`
/// refuses a node above it. Announces above it are still filed, because fetching mines
/// nothing: fetched bodies carry no propagation stamp (`LXMRouter.py:1771`), so a node too
/// dear to post to is still worth fetching from. The reference clamps an operator's
/// configured cost only from below (`PROPAGATION_COST_MIN = 13`, default
/// `PROPAGATION_COST = 22.5`, `LXMRouter.py:65-67, 165`; `lxmd.py:186-191`), so an announce
/// may demand anything, each extra bit doubling the expected 2^cost hashes, and the
/// reference client mines whatever it says up to `RNS.Transport.STAMP_COST_CAP = 100`
/// (`LXMRouter.py:495-521`), a bound on the stamp search space rather than on effort. The
/// only effort ceiling the reference applies is on peering, `MAX_PEERING_COST`
/// (`LXMRouter.py:64, 2345-2350`); 26 is its LXMF 0.9.6 value, kept here as the propagation
/// ceiling although LXMF 1.3.2 raised it to 31.5, and it still clears the 23 a default
/// 1.3.2 node announces. Costs below 13 are accepted as announced: a reference node cannot
/// announce them, and refusing them would buy nothing.
pub(crate) const MAX_ACCEPTED_STAMP_COST: u32 = 26;

/// Bounds the wait for the node to finish receiving an envelope sent as a resource; a
/// transfer still unacknowledged after this is reported as timed out. The reference scales
/// its waits with the link RTT; a fixed bound is simpler and enough for a LAN or a relay
/// hop, and `PropagationOptions` overrides it.
pub(crate) const PROPAGATION_TRANSFER_TIMEOUT: Duration = Duration::from_secs(60);

/// How long after a completed send the link is watched for the node's rejection signal
/// before the transfer is reported as accepted. The reference answers an invalid stamp on a
/// packet with `[ERROR_INVALID_STAMP]` and a teardown (`LXMRouter.py:2597-2599`), and a
/// stamp it accepts with a packet proof only. The proof is not read as acceptance: a node
/// on the Rust transport proves every link packet before its application sees it
/// (`link_sections/new.rs:323-324`), so only a rejection or the window passing decides.
/// Fixed rather than RTT-scaled for the same reason as `PROPAGATION_TRANSFER_TIMEOUT`.
pub(crate) const PROPAGATION_REJECT_WINDOW: Duration = Duration::from_secs(2);

/// Bounds the cancel sent for a resource a post gave up on before its outcome resolved;
/// the transport is asked once and, past this, the out-link is reset instead if it is
/// still the one registered for the node. The reset is deliberately left unbounded, since
/// it must finish before the post returns.
const PROPAGATION_CANCEL_GRACE: Duration = Duration::from_secs(2);

/// Aspect of the destination a propagation node serves clients on (`LXMRouter.py:635`) and
/// a client posts to (`LXMRouter.py:3294`).
const PROPAGATION_ASPECT: &str = "propagation";
/// Aspect of the destination a message is addressed to and fetched for (`LXMRouter.py:421,
/// 1709`).
const DELIVERY_ASPECT: &str = "delivery";
/// The reference's kilobyte, used wherever it compares a transfer against an announced
/// limit (`LXMRouter.py:2319, 2560`).
const LIMIT_KB_BYTES: u64 = 1000;
/// Names the exchange in the timeouts a post reports.
const PROPAGATION_PATH_LABEL: &str = "lxmf.propagation";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PropagationNodeError {
    NotAPropagationNode,
    /// The app_data does not have the layout `LXMF.pn_announce_data_is_valid` demands
    /// (`LXMF.py:239-271`), or a validated slot holds a value out of range; the text says
    /// which.
    InvalidAnnounce(String),
    NegativeStampCost(i64),
}

impl fmt::Display for PropagationNodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAPropagationNode => {
                write!(
                    f,
                    "The announced destination is not an LXMF propagation node"
                )
            }
            Self::InvalidAnnounce(reason) => {
                write!(f, "The propagation node announce is malformed: {reason}")
            }
            Self::NegativeStampCost(cost) => {
                write!(
                    f,
                    "The propagation node announces a negative stamp cost ({cost})"
                )
            }
        }
    }
}

impl std::error::Error for PropagationNodeError {}

/// Not `Debug`: upstream `DestinationDesc` is not, and its identity is what a log line
/// should never carry in full anyway.
#[derive(Clone)]
pub(crate) struct PropagationNode {
    pub destination: DestinationDesc,
    /// The stamp cost every posted message must meet, slot `[5][0]` of the announce
    /// (`LXMRouter.py:397`). LXMF 1.3.2 announces the cost there rounded up to whole bits
    /// and the fractional one in slot `[7]` (`:391, 399`), so a stamp mined at this cost
    /// also meets the node's own target.
    pub stamp_cost: u32,
    /// The node's per-transfer limit in its kilobytes, slot `[3]` (`LXMRouter.py:395`).
    pub per_transfer_limit_kb: u64,
    /// Slot `[2]`, `propagation_node and not from_static_only` (`LXMRouter.py:389`):
    /// whether the node takes posted messages from anyone. It does not gate fetching:
    /// `from_static_only` only guards inbound propagation resources (`LXMRouter.py:2546,
    /// 2629`) and `message_get_request` never reads it (`LXMRouter.py:1704-1706`), so a
    /// node announcing `false` here still serves `/get`.
    pub propagation_enabled: bool,
}

impl PropagationNode {
    /// Reads a node out of its announce. `app_data` must have the reference layout
    /// `[False, timebase, enabled, per_transfer_kb, per_sync_kb, [cost, flex, peering], {}]`,
    /// to which LXMF 1.3.2 appends the unrounded costs as slot `[7]` (`LXMRouter.py:387-401`);
    /// the layout check is upstream's and reads nothing past `[6]`, the sign check on the
    /// cost is ours. No ceiling is applied here: that belongs to posting, in
    /// `prepare_envelope`.
    pub(crate) fn from_announce(
        destination: &DestinationDesc,
        app_data: &[u8],
    ) -> Result<Self, PropagationNodeError> {
        let expected = DestinationName::new(APP_NAME, PROPAGATION_ASPECT);
        if destination.name.as_name_hash_slice() != expected.as_name_hash_slice() {
            return Err(PropagationNodeError::NotAPropagationNode);
        }
        validate_pn_announce_data(app_data)
            .map_err(|err| PropagationNodeError::InvalidAnnounce(err.to_string()))?;
        // Unreachable once validation passed: it requires `[5]` to hold three integers.
        let cost = pn_stamp_cost_from_app_data(Some(app_data)).ok_or_else(|| {
            PropagationNodeError::InvalidAnnounce("stamp cost is not an integer".to_string())
        })?;
        if cost < 0 {
            return Err(PropagationNodeError::NegativeStampCost(cost));
        }
        let stamp_cost = u32::try_from(cost).map_err(|_| {
            PropagationNodeError::InvalidAnnounce("stamp cost does not fit a u32".to_string())
        })?;
        let slots = match rmpv::decode::read_value(&mut Cursor::new(app_data)) {
            Ok(rmpv::Value::Array(slots)) => slots,
            _ => {
                return Err(PropagationNodeError::InvalidAnnounce(
                    "not a msgpack array".to_string(),
                ));
            }
        };
        let propagation_enabled = slots.get(2).and_then(rmpv::Value::as_bool).ok_or_else(|| {
            PropagationNodeError::InvalidAnnounce("propagation is not a boolean".to_string())
        })?;
        let per_transfer_limit_kb =
            slots.get(3).and_then(rmpv::Value::as_u64).ok_or_else(|| {
                PropagationNodeError::InvalidAnnounce(
                    "per-transfer limit is not a non-negative integer".to_string(),
                )
            })?;
        Ok(Self {
            destination: *destination,
            stamp_cost,
            per_transfer_limit_kb,
            propagation_enabled,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PropagationError {
    /// The cancellation token fired while the stamp was being mined or the node awaited. A
    /// resource still in flight at that point is cancelled on a best-effort basis, and the
    /// out-link reset when the cancel cannot complete.
    Cancelled,
    /// The stamp search ran out of nonces, which no attainable cost does.
    StampExhausted,
    /// The node's announced cost is above `MAX_ACCEPTED_STAMP_COST`; nothing was mined or
    /// sent.
    StampCostAboveCeiling { cost: u32, max: u32 },
    /// The envelope would exceed the node's announced per-transfer limit; nothing was mined
    /// or sent. The node itself refuses an incoming resource above its per-sync limit
    /// (`LXMRouter.py:2559-2563`), which is never below the per-transfer one
    /// (`LXMRouter.py:185-186`), so the announced limit is the conservative bound.
    Oversize { len: usize, max: usize },
    /// The message could not be signed, encrypted or packed.
    Encode(String),
    /// The link machinery failed: establishment, a send the transport refused, a bounded
    /// wait that expired (a resource still in flight is then cancelled on a best-effort
    /// basis, and the out-link reset when the cancel cannot complete), or a link that
    /// closed under the transfer.
    Link(RequestError),
    /// The transport reported the resource failed, rejected or cancelled.
    TransferFailed,
    /// The node closed the link after receiving the message. The reference does this for a
    /// resource whose stamp it rejects (`LXMRouter.py:2791-2792`), so retrying with the
    /// same stamp is pointless.
    ClosedAfterTransfer,
    /// The verdict watch fell `skipped` link events behind and the node's answer may have
    /// been among them; the message may or may not have been stored.
    VerdictLost { skipped: u64 },
    /// The node answered the transfer with one of its refusal sentinels
    /// (`LXMPeer.ERROR_*`, `LXMPeer.py:24-31`).
    RejectedByNode(RefusalCode),
}

impl fmt::Display for PropagationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => write!(f, "The propagation attempt was cancelled"),
            Self::StampExhausted => write!(f, "No propagation stamp could be found"),
            Self::StampCostAboveCeiling { cost, max } => write!(
                f,
                "The propagation node demands stamp cost {cost}, above the {max} this session will mine"
            ),
            Self::Oversize { len, max } => write!(
                f,
                "The propagation envelope is {len} bytes, above the propagation node's {max}-byte limit"
            ),
            Self::Encode(reason) => write!(f, "The message could not be packed: {reason}"),
            Self::Link(RequestError::Timeout { after, .. }) => write!(
                f,
                "The propagation node did not finish the transfer within {:.1}s",
                after.as_secs_f64()
            ),
            Self::Link(RequestError::LinkActivationTimeout { after, .. }) => write!(
                f,
                "No mesh link to the propagation node came up within {:.1}s",
                after.as_secs_f64()
            ),
            Self::Link(RequestError::LocalTimeout { after, .. }) => write!(
                f,
                "Your session could not hand the message to its own link to the propagation node within {:.1}s",
                after.as_secs_f64()
            ),
            Self::Link(RequestError::IdentifyTimeout { after, .. }) => write!(
                f,
                "Your session could not prove who it is to the propagation node within {:.1}s",
                after.as_secs_f64()
            ),
            Self::Link(RequestError::ResponseIncomplete { after, .. }) => write!(
                f,
                "The propagation node started to answer, but the answer had not finished arriving within {:.1}s",
                after.as_secs_f64()
            ),
            Self::Link(err) => write!(f, "{err}"),
            Self::TransferFailed => {
                write!(f, "The transfer to the propagation node did not complete")
            }
            Self::ClosedAfterTransfer => write!(
                f,
                "The propagation node closed the link after receiving the message"
            ),
            Self::VerdictLost { skipped } => write!(
                f,
                "The propagation node's answer was lost among {skipped} skipped link events"
            ),
            Self::RejectedByNode(code) => {
                write!(f, "The propagation node rejected the message: {code}")
            }
        }
    }
}

impl std::error::Error for PropagationError {}

impl PropagationError {
    /// This error with the node's destination hash `hex`, where a link error's own text
    /// spells it (`no known path to destination <hex>`), replaced by `label`, the node as
    /// the user knows it: a propagation node is never named by its bare hash.
    pub(crate) fn naming_node(self, hex: &str, label: &str) -> Self {
        match self {
            Self::Link(err) => Self::Link(naming_node_in(err, hex, label)),
            other => other,
        }
    }
}

/// `err` with the propagation node's destination hash `hex`, where its own text spells it
/// (`no known path to destination <hex>`), replaced by `label`; any other error as it is.
pub(crate) fn naming_node_in(err: RequestError, hex: &str, label: &str) -> RequestError {
    let rename = |text: String| {
        text.replace(&format!("destination {hex}"), label)
            .replace(hex, label)
    };
    match err {
        RequestError::LinkNotOpened(text) => RequestError::LinkNotOpened(rename(text)),
        RequestError::LinkFailed(text) => RequestError::LinkFailed(rename(text)),
        RequestError::Send(text) => RequestError::Send(rename(text)),
        other => other,
    }
}

impl From<RequestError> for PropagationError {
    fn from(err: RequestError) -> Self {
        Self::Link(err)
    }
}

impl From<lxmf_core::LxmfError> for PropagationError {
    fn from(err: lxmf_core::LxmfError) -> Self {
        Self::Encode(err.to_string())
    }
}

/// What a caller wants delivered; the timestamp and the addressing are filled in here.
pub(crate) struct OutboundMessage {
    pub title: Option<Vec<u8>>,
    pub content: Vec<u8>,
    pub fields: Option<rmpv::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MinedStamp {
    pub stamp: Vec<u8>,
    pub value: u32,
}

/// `path_requested` says the caller already sent a path request for the node during this
/// post, so a link that finds no path fails without asking again. `foreground` marks a
/// post for a command the user typed.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PropagationOptions {
    pub link_timeout: Duration,
    pub transfer_timeout: Duration,
    pub reject_window: Duration,
    pub path_requested: bool,
    pub foreground: bool,
}

impl Default for PropagationOptions {
    fn default() -> Self {
        Self {
            link_timeout: DEFAULT_LINK_TIMEOUT,
            transfer_timeout: PROPAGATION_TRANSFER_TIMEOUT,
            reject_window: PROPAGATION_REJECT_WINDOW,
            path_requested: false,
            foreground: false,
        }
    }
}

/// Mined and ready to send. The tests also read the stamp's value; production only logs it.
pub(crate) struct PreparedEnvelope {
    pub envelope: Vec<u8>,
    /// `sha256` of the encrypted message before the stamp, the id the node stores it under.
    pub transient_id: [u8; 32],
    #[cfg(test)]
    pub stamp_value: u32,
}

/// The `lxmf.delivery` destination hash of `identity`: what a message names as its source
/// and destination, and what the node later serves a fetch for (`LXMRouter.py:421, 1709`).
pub(crate) fn lxmf_delivery_hash(identity: &Identity) -> AddressHash {
    SingleOutputDestination::new(*identity, DestinationName::new(APP_NAME, DELIVERY_ASPECT))
        .desc
        .address_hash
}

/// `lxmf_delivery_hash` for an identity known only by its address hash, as a peer table
/// row without a key knows it.
pub(crate) fn lxmf_delivery_hash_of(identity_hash: &AddressHash) -> AddressHash {
    let name = DestinationName::new(APP_NAME, DELIVERY_ASPECT);
    let name_hash = <[u8; NAME_HASH_LEN]>::try_from(name.as_name_hash_slice())
        .expect("a destination name hash is NAME_HASH_LEN bytes");
    destination_address(&name_hash, identity_hash)
}

/// The `lxmf.propagation` destination `identity` announces as a propagation node.
pub(crate) fn propagation_node_destination(identity: Identity) -> DestinationDesc {
    SingleOutputDestination::new(identity, DestinationName::new(APP_NAME, PROPAGATION_ASPECT)).desc
}

/// A signed message from `sender` to the recipient whose delivery hash is
/// `recipient_delivery`, laid out as `LXMessage.pack` does (`LXMessage.py:377-401`). A
/// missing title goes as empty bytes and missing fields as an empty map, which is what the
/// reference constructor substitutes (`LXMessage.py:130, 223-224`); Python consumers call
/// `title.decode` on what arrives (`LXMessage.py:206-207`), so a msgpack nil would crash
/// them. Fields other than a map are refused for the same reason: reference readers treat
/// the slot as a dict (`LXMessage.py:223-224`).
pub(crate) fn build_signed_message(
    sender: &PrivateIdentity,
    recipient_delivery: &AddressHash,
    message: &OutboundMessage,
    timestamp: f64,
) -> Result<WireMessage, PropagationError> {
    let source = lxmf_delivery_hash(&to_transport_identity(sender.as_identity()));
    if matches!(&message.fields, Some(fields) if !matches!(fields, rmpv::Value::Map(_))) {
        return Err(PropagationError::Encode(
            "message fields must be a msgpack map".to_string(),
        ));
    }
    let payload = Payload::new(
        timestamp,
        Some(message.content.clone()),
        Some(message.title.clone().unwrap_or_default()),
        Some(
            message
                .fields
                .clone()
                .unwrap_or_else(|| rmpv::Value::Map(Vec::new())),
        ),
        None,
    );
    let mut wire = WireMessage::new(
        address_bytes(recipient_delivery),
        address_bytes(&source),
        payload,
    );
    wire.sign(sender)?;
    Ok(wire)
}

fn address_bytes(hash: &AddressHash) -> [u8; 16] {
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(hash.as_slice());
    bytes
}

/// Which way an envelope of `len` bytes travels over a link whose MDU is `mdu`: the same
/// test RNS `Link.request` makes. The reference client uses the stricter
/// `LINK_PACKET_MAX_CONTENT = MDU - LXMF_OVERHEAD` (`LXMessage.py:90, 453-459`); the node
/// accepts both representations (`LXMRouter.py:2573-2599, 2673-2804`), so the physical
/// bound is the one that matters.
pub(crate) fn representation_for(len: usize, mdu: usize) -> SizeBranch {
    if len <= mdu {
        SizeBranch::Packet
    } else {
        SizeBranch::Resource
    }
}

/// Searches for a stamp over `transient_id` reaching `cost` on a blocking thread, giving up
/// when `cancel` fires. The search polls the token every 1024 nonces
/// (`lxmf-core/src/stamp/mod.rs:95-124`). Dropping the future also stops the search: the
/// blocking thread watches a child token that a guard cancels on drop, since a blocking
/// task outlives the future that spawned it otherwise.
pub(crate) async fn mine_propagation_stamp(
    transient_id: [u8; 32],
    cost: u32,
    cancel: CancellationToken,
) -> Result<MinedStamp, PropagationError> {
    let scoped = cancel.child_token();
    let _guard = scoped.clone().drop_guard();
    let mined = tokio::task::spawn_blocking(move || {
        generate_propagation_stamp_with_value_until_cancelled(&transient_id, cost, || {
            scoped.is_cancelled()
        })
    })
    .await
    .map_err(|err| {
        if err.is_cancelled() {
            PropagationError::Cancelled
        } else {
            PropagationError::Encode(format!("stamp mining task panicked: {err}"))
        }
    })?;
    match mined {
        Some((stamp, value)) => Ok(MinedStamp { stamp, value }),
        None if cancel.is_cancelled() => Err(PropagationError::Cancelled),
        None => Err(PropagationError::StampExhausted),
    }
}

/// Signs, encrypts and stamps `message` for `node`, without touching the network. The
/// order is fixed by the wire format: the transient id is the hash of the encrypted message
/// (`LXMessage.py:447-451`), the stamp is mined over that id, and the envelope carries both
/// (`LXMRouter.py:2573-2583`). Encrypting again would mint a fresh ephemeral key and a
/// different id, so the encrypted bytes are made once and reused. The cost ceiling and the
/// size check run before any mining so an envelope this node would not stamp, or the node
/// would refuse, costs no work.
pub(crate) async fn prepare_envelope(
    sender: &PrivateIdentity,
    recipient: &Identity,
    node: &PropagationNode,
    message: &OutboundMessage,
    cancel: CancellationToken,
) -> Result<PreparedEnvelope, PropagationError> {
    if node.stamp_cost > MAX_ACCEPTED_STAMP_COST {
        return Err(PropagationError::StampCostAboveCeiling {
            cost: node.stamp_cost,
            max: MAX_ACCEPTED_STAMP_COST,
        });
    }
    let timestamp = unix_now()?;
    let wire = build_signed_message(sender, &lxmf_delivery_hash(recipient), message, timestamp)?;
    let (lxmf_data, transient_id) =
        wire.pack_propagation_transient_with_rng(&to_core_identity(recipient), OsRng)?;
    let placeholder = [0u8; PROPAGATION_STAMP_SIZE];
    let len =
        WireMessage::pack_propagation_envelope(timestamp, &lxmf_data, Some(&placeholder))?.len();
    let max = usize::try_from(node.per_transfer_limit_kb.saturating_mul(LIMIT_KB_BYTES))
        .unwrap_or(usize::MAX);
    if len > max {
        return Err(PropagationError::Oversize { len, max });
    }
    let node_hex = node.destination.address_hash.to_hex_string();
    debug!(
        "Mesh propagation node {} demands stamp cost {}",
        short(&node_hex),
        node.stamp_cost
    );
    let mined = mine_propagation_stamp(transient_id, node.stamp_cost, cancel).await?;
    debug!(
        "Mesh propagation stamp of value {} mined for transient {}",
        mined.value,
        short(&crate::mesh::hex_lower(&transient_id))
    );
    let envelope =
        WireMessage::pack_propagation_envelope(timestamp, &lxmf_data, Some(&mined.stamp))?;
    Ok(PreparedEnvelope {
        envelope,
        transient_id,
        #[cfg(test)]
        stamp_value: mined.value,
    })
}

/// Hands one message to `node` for later delivery to `recipient`. The link is opened (or
/// reused) without identifying on it, as the reference client does when posting
/// (`LXMRouter.py:3285-3297`; identify is for fetching, `:592`), and left up afterwards:
/// the transport reuses it for the next message, as the reference does under
/// `P_LINK_MAX_INACTIVITY`. A packet's acceptance is inferred, not proven: one that drew
/// no rejection inside the watch window counts as delivered (see
/// `PROPAGATION_REJECT_WINDOW` for why its proof is not read). A resource is confirmed
/// received by the transport's outcome for it, and then watched for the same window, since
/// the reference tears the link down after proving a resource whose stamp it rejects
/// (`LXMRouter.py:2791-2792`).
///
/// Calls for the same node must be serialised by the caller: the refusal sentinel and the
/// teardown carry no message id and the out-link is shared, so two concurrent posts could
/// not tell whose verdict arrived (the reference holds one `for_lxmessage` per link,
/// `LXMRouter.py:3297`). That serialisation is enough because a resource the post leaves
/// unresolved, on any exit, is cancelled or its out-link reset before this returns, so no
/// later post can read its teardown. `propagation_enabled` is deliberately not checked
/// here; the node picker owns that decision.
pub(crate) async fn propagate(
    transport: &Transport,
    sender: &PrivateIdentity,
    recipient: &Identity,
    node: &PropagationNode,
    message: &OutboundMessage,
    cancel: CancellationToken,
    options: &PropagationOptions,
) -> Result<(), PropagationError> {
    let prepared = prepare_envelope(sender, recipient, node, message, cancel.clone()).await?;
    send_envelope(transport, node, &prepared, cancel, options).await
}

/// Puts a prepared envelope in front of `node` and waits for its verdict. The link events
/// are subscribed right before the send so no answer to it can slip past. The envelope is
/// borrowed so a retry can resend the same transient id and stamp, as the reference does
/// by caching its encrypted form across attempts (`LXMessage.py:444-446`). A node with no
/// path is asked for one inside the link, a wait `cancel` does not end; a caller that must
/// stay cancellable asks first and sets `path_requested` in `options`.
pub(crate) async fn send_envelope(
    transport: &Transport,
    node: &PropagationNode,
    prepared: &PreparedEnvelope,
    cancel: CancellationToken,
    options: &PropagationOptions,
) -> Result<(), PropagationError> {
    let link = open_link(
        transport,
        &node.destination,
        PROPAGATION_PATH_LABEL,
        Deadline::after(options.link_timeout).with_path_requested(options.path_requested),
    )
    .await?;
    send_on_link(transport, node, &link, prepared, cancel, options).await
}

/// `send_envelope` once the link is open. Split out so a test can close the link in the
/// gap between opening it and watching it.
async fn send_on_link(
    transport: &Transport,
    node: &PropagationNode,
    link: &Arc<tokio::sync::Mutex<Link>>,
    prepared: &PreparedEnvelope,
    cancel: CancellationToken,
    options: &PropagationOptions,
) -> Result<(), PropagationError> {
    let mut started = None;
    let mut sent = None;
    let mut resolved = false;
    let transfer = async {
        let (link_id, mdu) = {
            let link = link.lock().await;
            (*link.id(), link.link_mdu())
        };
        let envelope_len = prepared.envelope.len();
        let representation = representation_for(envelope_len, mdu);
        let node_hex = node.destination.address_hash.to_hex_string();
        debug!(
            "Sending mesh transient {} to propagation node {} as a {representation:?} ({envelope_len} bytes, link MDU {mdu})",
            short(&crate::mesh::hex_lower(&prepared.transient_id)),
            short(&node_hex)
        );
        let mut link_events = transport.out_link_events();
        still_active(link.lock().await.status())?;
        match representation {
            SizeBranch::Packet => send_packet(transport, link, &prepared.envelope).await?,
            SizeBranch::Resource => {
                // Marked before the call: the transport tracks the resource and sends its
                // advertisement before the call returns the hash.
                started = Some(link_id);
                // Compression on, as plain `send_resource` has it, so the wire is the same.
                let sent_resource = transport
                    .send_resource_with_outcome(&link_id, prepared.envelope.clone(), None, true)
                    .await;
                let (hash, outcome) = match sent_resource {
                    Ok(sent_resource) => sent_resource,
                    Err(err) => {
                        // The transport concludes a resource whose send returned an error,
                        // so only a call interrupted before returning leaves one behind.
                        started = None;
                        return Err(
                            RequestError::Send(format!("propagation resource: {err}")).into()
                        );
                    }
                };
                sent = Some(hash);
                let outcome = async {
                    let result = outcome.await;
                    resolved = true;
                    result
                };
                drain_during_transfer(outcome, &mut link_events, link_id).await?;
                debug!(
                    "Mesh propagation resource {} was received on link {}",
                    short(&crate::mesh::hex_lower(hash.as_slice())),
                    link_id.to_hex_string()
                );
            }
        }
        Ok::<_, PropagationError>((link_events, link_id))
    };
    let transferred = tokio::select! {
        biased;
        () = cancel.cancelled() => Err(PropagationError::Cancelled),
        transfer = timeout(options.transfer_timeout, transfer) => transfer.unwrap_or_else(|_| {
            Err(RequestError::Timeout {
                path: PROPAGATION_PATH_LABEL.to_string(),
                after: options.transfer_timeout,
            }
            .into())
        }),
    };
    let (link_events, link_id) = match transferred {
        Ok(sent) => sent,
        Err(err) => {
            // A resource left running here would hand its teardown to the next post.
            let destination = &node.destination.address_hash;
            match abandon_action(started, sent, resolved, &err) {
                Abandon::Nothing => {}
                Abandon::Cancel(link_id, hash) => {
                    abandon_transfer(transport, link_id, hash, destination).await;
                }
                Abandon::Reset(link_id) => {
                    reset_after_abandon(transport, link_id, destination, CancelResult::Unsettled)
                        .await;
                }
            }
            return Err(err);
        }
    };
    watch_reject_window(link_events, link_id, options.reject_window, &cancel).await
}

/// What a failed post owes a resource it may have left running on the link.
#[derive(Debug, PartialEq, Eq)]
enum Abandon {
    Nothing,
    Cancel(LinkId, Hash),
    /// The resource may be tracked on the link but its hash never came back, so there is
    /// nothing to name in a cancel.
    Reset(LinkId),
}

/// `started` is the link a resource send was begun on and not concluded by an error the
/// send returned, `sent` its hash once the transport returned it, and `resolved` whether
/// its outcome produced the verdict. An unresolved closed link can only be a close seen on
/// that link, and the link's resource state goes with it.
fn abandon_action(
    started: Option<LinkId>,
    sent: Option<Hash>,
    resolved: bool,
    err: &PropagationError,
) -> Abandon {
    let Some(link_id) = started else {
        return Abandon::Nothing;
    };
    if resolved || *err == PropagationError::Link(RequestError::LinkClosed) {
        return Abandon::Nothing;
    }
    match sent {
        Some(hash) => Abandon::Cancel(link_id, hash),
        None => Abandon::Reset(link_id),
    }
}

/// A link that closed before its events were subscribed left no event for the watch to
/// read, so its status is the only sign of it; a close after the subscribe is buffered.
fn still_active(status: LinkStatus) -> Result<(), RequestError> {
    if status == LinkStatus::Active {
        Ok(())
    } else {
        Err(RequestError::LinkClosed)
    }
}

/// Cancels a resource the post gave up on, so the node does not store a message the caller
/// was told failed. When the cancel errs or outlasts `PROPAGATION_CANCEL_GRACE`, the
/// out-link to `destination` is reset instead if it is still `link_id`, so the next post
/// opens a fresh link rather than reading this transfer's teardown as its own verdict. A
/// cancel that finds no such link settles it: the link went, and its resource state with
/// it. The reset itself is not bounded: it has to finish before the caller's posting slot
/// is released.
async fn abandon_transfer(
    transport: &Transport,
    link_id: LinkId,
    hash: Hash,
    destination: &AddressHash,
) {
    let cancelled = timeout(
        PROPAGATION_CANCEL_GRACE,
        transport.cancel_resource(&link_id, hash),
    )
    .await
    .ok();
    let (outcome, cancel) = cancel_outcome(cancelled);
    debug!(
        "Mesh propagation resource {} abandoned on link {}: {outcome}",
        short(&crate::mesh::hex_lower(hash.as_slice())),
        link_id.to_hex_string()
    );
    reset_after_abandon(transport, link_id, destination, cancel).await;
}

/// How the cancel for an abandoned resource ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CancelResult {
    /// The transport took the cancel, had nothing left to cancel, or no longer knew the
    /// link.
    Settled,
    /// The cancel failed or outlasted its grace, or there was no hash to name in one.
    Unsettled,
}

/// The log line and result for a cancel that answered with `cancelled`, or `None` when it
/// outlasted `PROPAGATION_CANCEL_GRACE`. The transport answers `InvalidArgument` for a
/// link it does not know.
fn cancel_outcome(cancelled: Option<Result<bool, RnsError>>) -> (String, CancelResult) {
    match cancelled {
        Some(Ok(true)) => ("cancel sent".to_string(), CancelResult::Settled),
        Some(Ok(false)) => ("nothing left to cancel".to_string(), CancelResult::Settled),
        Some(Err(RnsError::InvalidArgument)) => {
            ("link already gone".to_string(), CancelResult::Settled)
        }
        Some(Err(err)) => (format!("cancel failed: {err}"), CancelResult::Unsettled),
        None => ("cancel timed out".to_string(), CancelResult::Unsettled),
    }
}

/// Whether an abandoned resource's out-link is reset: only when its cancel did not settle
/// and the `abandoned` link is still the one `registered` for the node. Any other link is
/// one a later post may be using, and the abandoned link's teardown carries an id no watch
/// on it reads.
fn should_reset(registered: Option<LinkId>, abandoned: LinkId, cancel: CancelResult) -> bool {
    cancel == CancelResult::Unsettled && registered == Some(abandoned)
}

async fn reset_after_abandon(
    transport: &Transport,
    abandoned: LinkId,
    destination: &AddressHash,
    cancel: CancelResult,
) {
    // The transport's only lookup by destination that opens nothing. A backchannel
    // in-link it may return never has an out-link's id, and a closed out-link it skips
    // is one no post reuses.
    let registered = match transport.delivery_link(destination).await {
        Some(link) => Some(*link.lock().await.id()),
        None => None,
    };
    if !should_reset(registered, abandoned, cancel) {
        return;
    }
    // The reset has no time bound; this line shows where a wedged one stopped.
    debug!(
        "Resetting the mesh propagation out-link to {} after an abandoned resource",
        short(&destination.to_hex_string())
    );
    transport.reset_out_link(destination).await;
    warn!(
        "Mesh propagation out-link to {} reset after an abandoned resource",
        short(&destination.to_hex_string())
    );
}

async fn send_packet(
    transport: &Transport,
    link: &Arc<tokio::sync::Mutex<Link>>,
    envelope: &[u8],
) -> Result<(), PropagationError> {
    let packet = link
        .lock()
        .await
        .data_packet(envelope)
        .map_err(|err| RequestError::Send(format!("propagation packet: {err}")))?;
    match transport
        .send_link_packet_on_bound_iface(link, packet)
        .await
    {
        SendPacketOutcome::SentDirect => Ok(()),
        outcome => Err(RequestError::LinkFailed(format!(
            "propagation packet not sent: {outcome:?}"
        ))
        .into()),
    }
}

/// The transport's verdict on a resource as this module reports it. A link that went away
/// under the transfer is a closed link, as it is for any other exchange; every other way a
/// resource stops short of its proof is a failed transfer.
fn verdict_for_outcome(result: OutboundResult) -> Result<(), PropagationError> {
    match result {
        OutboundResult::Complete => Ok(()),
        OutboundResult::Failed(OutboundFailure::LinkClosed) => Err(RequestError::LinkClosed.into()),
        _ => Err(PropagationError::TransferFailed),
    }
}

/// Waits for a resource's outcome while reading `link_events`, so the receiver later handed
/// to `watch_reject_window` has not fallen behind over a long transfer. On `link_id` a
/// refusal sentinel rejects the message and a close is a closed link. Falling behind here
/// loses no transfer verdict, since the outcome still carries it; a sentinel skipped here
/// only leaves the post to the outcome. The outcome is polled first so a close that
/// follows the proof is left for the window to read as the node's rejection. Takes no transport so it can be driven from synthetic futures.
async fn drain_during_transfer(
    outcome: impl Future<Output = OutboundResult>,
    link_events: &mut broadcast::Receiver<LinkEventData>,
    link_id: LinkId,
) -> Result<(), PropagationError> {
    tokio::pin!(outcome);
    loop {
        tokio::select! {
            biased;
            result = &mut outcome => return verdict_for_outcome(result),
            event = link_events.recv() => match event {
                Ok(event) if event.id == link_id => {
                    if let Some(code) = refusal_on(&event.event, link_id) {
                        return Err(PropagationError::RejectedByNode(code));
                    }
                    if matches!(event.event, LinkEvent::Closed) {
                        return Err(RequestError::LinkClosed.into());
                    }
                }
                Ok(_) => {}
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    debug!("Mesh propagation transfer watch skipped {skipped} link events");
                }
                Err(broadcast::error::RecvError::Closed) => return Err(RequestError::Shutdown.into()),
            },
        }
    }
}

/// Watches `link_id` for `window` after a completed send: a refusal sentinel rejects the
/// message, the link closing is `ClosedAfterTransfer`, and silence accepts it when the
/// window passes. A packet proof is not a verdict (see `PROPAGATION_REJECT_WINDOW`). The
/// reference tears the link down after a rejected resource without sending a sentinel
/// (`LXMRouter.py:2791-2792`), so the close is the verdict there. Falling behind the link
/// events fails closed as `VerdictLost`, since the skipped events may have held the answer.
/// Takes no transport so it can be driven from synthetic channels.
async fn watch_reject_window(
    mut link_events: broadcast::Receiver<LinkEventData>,
    link_id: LinkId,
    window: Duration,
    cancel: &CancellationToken,
) -> Result<(), PropagationError> {
    let until = Instant::now() + window;
    loop {
        tokio::select! {
            // A buffered verdict must beat the window expiring.
            biased;
            () = cancel.cancelled() => return Err(PropagationError::Cancelled),
            event = link_events.recv() => match event {
                Ok(event) if event.id == link_id => {
                    if let Some(code) = refusal_on(&event.event, link_id) {
                        return Err(PropagationError::RejectedByNode(code));
                    }
                    if matches!(event.event, LinkEvent::Closed) {
                        return Err(PropagationError::ClosedAfterTransfer);
                    }
                }
                Ok(_) => {}
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    return Err(PropagationError::VerdictLost { skipped });
                }
                Err(broadcast::error::RecvError::Closed) => return Err(RequestError::Shutdown.into()),
            },
            () = sleep_until(until) => return Ok(()),
        }
    }
}

/// The refusal sentinel `event` carries, if it is a signalling packet holding one.
fn refusal_on(event: &LinkEvent, link_id: LinkId) -> Option<RefusalCode> {
    let LinkEvent::Data(payload) = event else {
        return None;
    };
    if payload.context() != PacketContext::None {
        return None;
    }
    let code = refusal_in(payload.as_slice())?;
    debug!(
        "Mesh link {} carried a propagation refusal: {code}",
        link_id.to_hex_string()
    );
    Some(code)
}

/// The refusal sentinel in a signalling packet, `msgpack([code])`
/// (`LXMRouter.py:3039-3049`); anything else on the link is not a verdict.
fn refusal_in(bytes: &[u8]) -> Option<RefusalCode> {
    match rmpv::decode::read_value(&mut Cursor::new(bytes)).ok()? {
        rmpv::Value::Array(items) => RefusalCode::from_wire(items.first()?),
        _ => None,
    }
}

fn unix_now() -> Result<f64, PropagationError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs_f64())
        .map_err(|_| PropagationError::Encode("system clock is before the UNIX epoch".to_string()))
}

/// `LXMRouter.get_propagation_node_app_data` (`LXMRouter.py:387-401`), slot for slot as
/// LXMF 1.3.2 announces it, for every test that needs a node's announce. The costs are
/// whole, so slot `[5]` already holds the ceiling of the fractional slot `[7]`.
#[cfg(test)]
pub(crate) fn pn_announce_slots(
    enabled: bool,
    cost: i64,
    per_transfer_kb: i64,
) -> Vec<rmpv::Value> {
    vec![
        rmpv::Value::Boolean(false),
        rmpv::Value::from(1_700_000_000i64),
        rmpv::Value::Boolean(enabled),
        rmpv::Value::from(per_transfer_kb),
        rmpv::Value::from(per_transfer_kb * 40),
        rmpv::Value::Array(vec![
            rmpv::Value::from(cost),
            rmpv::Value::from(3),
            rmpv::Value::from(18),
        ]),
        rmpv::Value::Map(vec![]),
        rmpv::Value::Array(vec![
            rmpv::Value::F64(cost as f64),
            rmpv::Value::F64(3.0),
            rmpv::Value::F64(18.0),
        ]),
    ]
}

#[cfg(test)]
pub(crate) fn pn_announce_app_data(enabled: bool, cost: i64, per_transfer_kb: i64) -> Vec<u8> {
    let mut out = Vec::new();
    rmpv::encode::write_value(
        &mut out,
        &rmpv::Value::Array(pn_announce_slots(enabled, cost, per_transfer_kb)),
    )
    .unwrap();
    out
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    #[cfg(unix)]
    use crate::mesh::node::transport_config;
    #[cfg(unix)]
    use crate::mesh::test_support::{INTEROP_TIMEOUT, closed_port, wait_until};
    #[cfg(unix)]
    use rns_transport::destination::SingleInputDestination;
    #[cfg(unix)]
    use rns_transport::identity::PrivateIdentity as TransportIdentity;
    #[cfg(unix)]
    use rns_transport::iface::tcp_server::TcpServer;
    #[cfg(unix)]
    use rns_transport::resource::{ResourceComplete, ResourceEvent, ResourceEventKind};
    #[cfg(unix)]
    use std::sync::atomic::{AtomicBool, Ordering};
    #[cfg(unix)]
    use tokio::sync::mpsc;
    #[cfg(unix)]
    use tokio::task::JoinHandle;

    /// `(timestamp, [transient payloads])`, the envelope `LXMessage.py:451` packs.
    pub(crate) fn decode_envelope(bytes: &[u8]) -> (f64, Vec<Vec<u8>>) {
        let value = rmpv::decode::read_value(&mut Cursor::new(bytes)).unwrap();
        let rmpv::Value::Array(outer) = value else {
            panic!("envelope is not an array: {value}");
        };
        assert_eq!(outer.len(), 2, "{outer:?}");
        let timestamp = outer[0].as_f64().expect("envelope timestamp is a float");
        let rmpv::Value::Array(inner) = &outer[1] else {
            panic!("envelope messages are not an array: {}", outer[1]);
        };
        let elements = inner
            .iter()
            .map(|element| match element {
                rmpv::Value::Binary(bytes) => bytes.clone(),
                other => panic!("envelope element is not binary: {other}"),
            })
            .collect();
        (timestamp, elements)
    }

    /// The one message in a stored envelope, decrypted as `recipient`'s node would on a
    /// fetch. The stamp is split off unchecked.
    #[cfg(unix)]
    pub(crate) fn stored_message(envelope: &[u8], recipient: &PrivateIdentity) -> WireMessage {
        let (_, elements) = decode_envelope(envelope);
        assert_eq!(elements.len(), 1, "one message per transfer");
        let element = &elements[0];
        let (lxmf_data, _) = element.split_at(element.len() - PROPAGATION_STAMP_SIZE);
        WireMessage::unpack_paper(lxmf_data, recipient).unwrap()
    }

    /// What the fake node saw arrive on its propagation destination.
    #[cfg(unix)]
    pub(crate) enum Received {
        Packet {
            context: PacketContext,
            bytes: Vec<u8>,
        },
        Resource(ResourceComplete),
    }

    #[cfg(unix)]
    impl Received {
        pub(crate) fn bytes(&self) -> &[u8] {
            match self {
                Self::Packet { bytes, .. } => bytes,
                Self::Resource(complete) => &complete.data,
            }
        }
    }

    /// A bare transport serving `lxmf.propagation`: it records what arrives and, when
    /// told to, answers each arrival with the reference's stamp refusal or tears the
    /// link down. It is a listening post, not a propagation node.
    #[cfg(unix)]
    pub(crate) struct FakeNode {
        pub(crate) transport: Arc<Transport>,
        pub(crate) dest: Arc<tokio::sync::Mutex<SingleInputDestination>>,
        pub(crate) desc: DestinationDesc,
        pub(crate) iface: AddressHash,
        pub(crate) received: mpsc::UnboundedReceiver<Received>,
        pub(crate) reject: Arc<AtomicBool>,
        pub(crate) teardown: Arc<AtomicBool>,
        pub(crate) drain: JoinHandle<()>,
        pub(crate) port: u16,
    }

    #[cfg(unix)]
    impl FakeNode {
        /// Listens with `client_mtu` on its server side, which the poster's `TcpClient`
        /// must match.
        pub(crate) async fn listen(client_mtu: usize) -> Self {
            let port = closed_port().await;
            let transport = Arc::new(Transport::new(transport_config(
                "pn",
                &TransportIdentity::new_from_rand(OsRng),
                false,
            )));
            let tcp = TcpServer::new(format!("127.0.0.1:{port}"), transport.iface_manager())
                .with_client_mtu(client_mtu);
            let status = tcp.runtime_status_handle();
            let iface = transport
                .iface_manager()
                .lock()
                .await
                .spawn(tcp, TcpServer::spawn);
            wait_until("the fake node to listen", || {
                status.to_json()["listener_state"].as_str() == Some("listening")
            })
            .await;
            let dest = transport
                .add_destination(
                    TransportIdentity::new_from_rand(OsRng),
                    DestinationName::new("lxmf", PROPAGATION_ASPECT),
                )
                .await;
            let desc = dest.lock().await.desc;
            let (tx, received) = mpsc::unbounded_channel();
            let reject = Arc::new(AtomicBool::new(false));
            let teardown = Arc::new(AtomicBool::new(false));
            let drain = tokio::spawn(drain(
                transport.clone(),
                transport.in_link_events(),
                transport.resource_events(),
                tx,
                reject.clone(),
                teardown.clone(),
            ));
            Self {
                transport,
                dest,
                desc,
                iface,
                received,
                reject,
                teardown,
                drain,
                port,
            }
        }

        pub(crate) async fn announce(&self, app_data: &[u8]) {
            let packet = self
                .dest
                .lock()
                .await
                .announce(OsRng, Some(app_data))
                .unwrap();
            self.transport.send_packet(packet).await;
        }

        pub(crate) async fn next_received(&mut self) -> Received {
            timeout(INTEROP_TIMEOUT, self.received.recv())
                .await
                .expect("the fake node must receive the transfer")
                .unwrap()
        }

        pub(crate) fn nothing_else_received(&mut self) {
            assert!(
                self.received.try_recv().is_err(),
                "the fake node received more than one transfer"
            );
        }

        pub(crate) async fn stop(self) {
            self.drain.abort();
            self.transport
                .iface_manager()
                .lock()
                .await
                .stop_interface(self.iface);
        }
    }

    /// Forwards data packets and completed resources on the node's in-links, and sends
    /// `msgpack([ERROR_INVALID_STAMP])` back on the same link when `reject` is set, as
    /// `LXMRouter.propagation_packet` does (`LXMRouter.py:2597-2599`), or tears the link
    /// down when `teardown` is set, as `LXMRouter.propagation_resource_concluded` does
    /// for a rejected resource (`LXMRouter.py:2791-2792`).
    #[cfg(unix)]
    async fn drain(
        transport: Arc<Transport>,
        mut link_events: broadcast::Receiver<LinkEventData>,
        mut resource_events: broadcast::Receiver<ResourceEvent>,
        tx: mpsc::UnboundedSender<Received>,
        reject: Arc<AtomicBool>,
        teardown: Arc<AtomicBool>,
    ) {
        loop {
            let (link_id, received) = tokio::select! {
                event = link_events.recv() => match event {
                    Ok(LinkEventData { id, event: LinkEvent::Data(payload), .. }) => (
                        id,
                        Received::Packet {
                            context: payload.context(),
                            bytes: payload.as_slice().to_vec(),
                        },
                    ),
                    Ok(_) => continue,
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => return,
                },
                event = resource_events.recv() => match event {
                    Ok(ResourceEvent { link_id, kind: ResourceEventKind::Complete(complete), .. }) => {
                        (link_id, Received::Resource(complete))
                    }
                    Ok(_) => continue,
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => return,
                },
            };
            if reject.load(Ordering::SeqCst) {
                let mut signal = Vec::new();
                rmpv::encode::write_value(
                    &mut signal,
                    &rmpv::Value::Array(vec![RefusalCode::InvalidStamp.to_wire()]),
                )
                .unwrap();
                let link = transport
                    .find_in_link(&link_id)
                    .await
                    .expect("the in-link the transfer arrived on is still up");
                let packet = link.lock().await.data_packet(&signal).unwrap();
                transport
                    .send_link_packet_on_bound_iface(&link, packet)
                    .await;
            }
            if teardown.load(Ordering::SeqCst) {
                let link = transport
                    .find_in_link(&link_id)
                    .await
                    .expect("the in-link the transfer arrived on is still up");
                let packet = link
                    .lock()
                    .await
                    .teardown()
                    .expect("an active in-link yields a teardown packet");
                transport
                    .send_link_packet_on_bound_iface(&link, packet)
                    .await;
            }
            if tx.send(received).is_err() {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::decode_envelope;
    use super::*;
    use crate::mesh::session_destination_name;
    use crate::mesh::test_support::rust_sources;
    use crate::testing::{debug_snapshot, install_log_collector};

    use lxmf_core::stamp::validate_propagation_stamp;
    use rns_transport::identity::PrivateIdentity as TransportIdentity;
    use sha2::{Digest, Sha256};
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant as StdInstant;
    use tokio::time::{MissedTickBehavior, interval, sleep, timeout};

    /// A link error that spells the node's destination hash names the node by its label
    /// instead; another error is left as it is.
    #[test]
    fn a_link_error_names_the_propagation_node_by_its_label_never_its_hash() {
        let hex = "9af2fd9114dc43947dbcfb810276a19c";
        let label = "propagation node 9af2fd91 (configured)";
        let no_path = PropagationError::Link(RequestError::LinkNotOpened(format!(
            "no known path to destination {hex}"
        )))
        .naming_node(hex, label);
        assert_eq!(
            no_path.to_string(),
            "The mesh link failed: no known path to propagation node 9af2fd91 (configured)"
        );
        let no_link = PropagationError::Link(RequestError::LinkNotOpened(format!(
            "no link to destination {hex}: the transport said no"
        )))
        .naming_node(hex, label);
        assert!(!no_link.to_string().contains(hex), "{no_link}");
        assert!(no_link.to_string().contains(label), "{no_link}");
        assert_eq!(
            PropagationError::TransferFailed.naming_node(hex, label),
            PropagationError::TransferFailed
        );
        let sync = crate::mesh::propagation_fetch::SyncError::Link(RequestError::LinkNotOpened(
            format!("no known path to destination {hex}"),
        ))
        .naming_node(hex, label);
        assert!(
            matches!(&sync, crate::mesh::propagation_fetch::SyncError::Link(RequestError::LinkNotOpened(text)) if text == "no known path to propagation node 9af2fd91 (configured)"),
            "{sync:?}"
        );
    }

    /// A cost every mine reaches within a handful of nonces.
    const CHEAP_COST: u32 = 1;
    /// A cost no mine reaches inside a test's lifetime: 2^60 expected hashes.
    const ENDLESS_COST: u32 = 60;
    /// A cost a debug build mines in roughly half a second (measured at 0.1-0.8 s), so a
    /// run of them fills the window the not-blocked test measures over.
    const MEASURED_COST: u32 = 16;
    /// The reference's default per-transfer limit, `PROPAGATION_LIMIT` (`LXMRouter.py:68`).
    const DEFAULT_LIMIT_KB: i64 = 256;

    /// Every timed-out wait on the way to a propagation node names the node, never the
    /// peer the message is for, and never the raw request path.
    #[test]
    fn timed_out_waits_name_the_propagation_node() {
        let (path, after) = ("lxmf.propagation".to_string(), Duration::from_secs(10));
        for err in [
            RequestError::Timeout {
                path: path.clone(),
                after,
            },
            RequestError::LinkActivationTimeout {
                path: path.clone(),
                after,
                recently_seen: false,
                retried_to: None,
            },
            RequestError::LocalTimeout {
                path: path.clone(),
                after,
            },
            RequestError::IdentifyTimeout {
                path: path.clone(),
                after,
            },
            RequestError::ResponseIncomplete {
                path: path.clone(),
                after,
            },
        ] {
            let text = PropagationError::Link(err).to_string();
            assert!(text.contains("propagation node"), "{text}");
            assert!(!text.contains("peer"), "{text}");
            assert!(!text.contains(&path), "{text}");
        }
    }

    fn app_data_from(slots: Vec<rmpv::Value>) -> Vec<u8> {
        let mut out = Vec::new();
        rmpv::encode::write_value(&mut out, &rmpv::Value::Array(slots)).unwrap();
        out
    }

    fn pn_slots(cost: i64, per_transfer_kb: i64) -> Vec<rmpv::Value> {
        pn_announce_slots(true, cost, per_transfer_kb)
    }

    fn pn_app_data(cost: i64, per_transfer_kb: i64) -> Vec<u8> {
        app_data_from(pn_slots(cost, per_transfer_kb))
    }

    fn desc_for(identity: &TransportIdentity, aspects: &str) -> DestinationDesc {
        SingleOutputDestination::new(
            *identity.as_identity(),
            DestinationName::new("lxmf", aspects),
        )
        .desc
    }

    fn propagation_desc() -> DestinationDesc {
        desc_for(&TransportIdentity::new_from_rand(OsRng), PROPAGATION_ASPECT)
    }

    fn node_with(cost: u32, per_transfer_limit_kb: u64) -> PropagationNode {
        PropagationNode {
            destination: propagation_desc(),
            stamp_cost: cost,
            per_transfer_limit_kb,
            propagation_enabled: true,
        }
    }

    fn parse_error(destination: &DestinationDesc, app_data: &[u8]) -> PropagationNodeError {
        match PropagationNode::from_announce(destination, app_data) {
            Ok(node) => panic!(
                "expected a parse error, got a node charging {}",
                node.stamp_cost
            ),
            Err(err) => err,
        }
    }

    fn message(content: &[u8]) -> OutboundMessage {
        OutboundMessage {
            title: Some(b"hello".to_vec()),
            content: content.to_vec(),
            fields: None,
        }
    }

    fn recipient_of(identity: &PrivateIdentity) -> Identity {
        to_transport_identity(identity.as_identity())
    }

    /// Node hash prefix as the demand log names it.
    fn logged_node(node: &PropagationNode) -> String {
        format!(
            "Mesh propagation node {} demands stamp cost",
            short(&node.destination.address_hash.to_hex_string())
        )
    }

    #[test]
    fn signed_message_verifies_for_the_sender_only_and_names_delivery_hashes() {
        let sender = PrivateIdentity::new_from_rand(OsRng);
        let recipient = PrivateIdentity::new_from_rand(OsRng);
        let stranger = PrivateIdentity::new_from_rand(OsRng);
        let recipient_delivery = lxmf_delivery_hash(&recipient_of(&recipient));

        let wire = build_signed_message(
            &sender,
            &recipient_delivery,
            &message(b"content"),
            1_700_000_000.5,
        )
        .unwrap();
        let unpacked = WireMessage::unpack(&wire.pack().unwrap()).unwrap();
        assert_eq!(unpacked.verify(sender.as_identity()), Ok(true));
        assert_eq!(unpacked.verify(stranger.as_identity()), Ok(false));

        let expected_destination = SingleOutputDestination::new(
            recipient_of(&recipient),
            DestinationName::new("lxmf", "delivery"),
        )
        .desc
        .address_hash;
        let expected_source = SingleOutputDestination::new(
            recipient_of(&sender),
            DestinationName::new("lxmf", "delivery"),
        )
        .desc
        .address_hash;
        assert_eq!(&unpacked.destination[..], expected_destination.as_slice());
        assert_eq!(&unpacked.source[..], expected_source.as_slice());
        assert_ne!(
            &unpacked.destination[..],
            recipient.address_hash().as_slice()
        );
        assert_eq!(
            unpacked.payload.content.as_deref().map(Vec::as_slice),
            Some(&b"content"[..])
        );
        assert_eq!(
            unpacked.payload.title.as_deref().map(Vec::as_slice),
            Some(&b"hello"[..])
        );
    }

    /// `LXMessage.pack` sends `[timestamp, b"", content, {}]` for a message built without
    /// a title or fields, and its readers `decode` the title, so nil is not an option.
    #[test]
    fn a_missing_title_and_fields_go_as_empty_bytes_and_an_empty_map() {
        let sender = PrivateIdentity::new_from_rand(OsRng);
        let recipient = PrivateIdentity::new_from_rand(OsRng);
        let bare = OutboundMessage {
            title: None,
            content: b"hi".to_vec(),
            fields: None,
        };

        let wire = build_signed_message(
            &sender,
            &lxmf_delivery_hash(&recipient_of(&recipient)),
            &bare,
            1_700_000_000.0,
        )
        .unwrap();
        let unpacked = WireMessage::unpack(&wire.pack().unwrap()).unwrap();
        assert_eq!(
            unpacked.payload.title.as_deref().map(Vec::as_slice),
            Some(&[][..])
        );
        assert_eq!(unpacked.payload.fields, Some(rmpv::Value::Map(vec![])));

        // fixarray(4), float64 timestamp, bin8 of 0 bytes, bin8 "hi", fixmap(0).
        let mut expected = vec![0x94, 0xcb];
        expected.extend_from_slice(&1_700_000_000.0f64.to_be_bytes());
        expected.extend_from_slice(&[0xc4, 0x00, 0xc4, 0x02, b'h', b'i', 0x80]);
        assert_eq!(
            unpacked.payload.to_msgpack_without_stamp().unwrap(),
            expected
        );
    }

    #[test]
    fn fields_that_are_not_a_map_are_refused_before_signing() {
        let sender = PrivateIdentity::new_from_rand(OsRng);
        let recipient = PrivateIdentity::new_from_rand(OsRng);
        let odd = OutboundMessage {
            title: None,
            content: b"hi".to_vec(),
            fields: Some(rmpv::Value::Integer(7.into())),
        };
        let outcome = build_signed_message(
            &sender,
            &lxmf_delivery_hash(&recipient_of(&recipient)),
            &odd,
            1_700_000_000.0,
        );
        assert!(matches!(outcome, Err(PropagationError::Encode(_))));
    }

    #[test]
    fn from_announce_reads_the_reference_layout() {
        let desc = propagation_desc();
        let node = PropagationNode::from_announce(&desc, &pn_app_data(20, 128)).unwrap();
        assert_eq!(node.stamp_cost, 20);
        assert_eq!(node.per_transfer_limit_kb, 128);
        assert!(node.propagation_enabled);
        assert_eq!(node.destination.address_hash, desc.address_hash);

        let mut disabled = pn_slots(20, 128);
        disabled[2] = rmpv::Value::Boolean(false);
        let node = PropagationNode::from_announce(&desc, &app_data_from(disabled)).unwrap();
        assert!(!node.propagation_enabled);
    }

    #[test]
    fn from_announce_reads_the_rounded_up_cost_a_default_lxmf_1_3_2_node_announces() {
        let mut slots = pn_slots(23, DEFAULT_LIMIT_KB);
        slots[5] = rmpv::Value::Array(vec![
            rmpv::Value::from(23),
            rmpv::Value::from(3),
            rmpv::Value::from(24),
        ]);
        slots[7] = rmpv::Value::Array(vec![
            rmpv::Value::F64(22.5),
            rmpv::Value::F64(3.0),
            rmpv::Value::F64(23.2),
        ]);
        assert_eq!(slots.len(), 8);
        let node =
            PropagationNode::from_announce(&propagation_desc(), &app_data_from(slots)).unwrap();
        assert_eq!(node.stamp_cost, 23);
        assert_eq!(node.per_transfer_limit_kb, 256);
        assert!(node.propagation_enabled);
    }

    #[tokio::test]
    async fn a_stamp_mined_at_the_announced_cost_validates_at_that_cost() {
        let node =
            PropagationNode::from_announce(&propagation_desc(), &pn_app_data(20, 128)).unwrap();
        assert_eq!(node.stamp_cost, 20);
        // A payload whose cost-20 stamp lies at nonce 567 (value 21), found by scanning
        // constant payloads offline, so the mine here is deterministic and quick; random
        // ids are mined in `mining_does_not_starve_the_runtime`. It has to be longer than
        // the validator's minimum message length.
        let lxmf_data = [10u8; 128];
        let transient_id: [u8; 32] = Sha256::digest(lxmf_data).into();

        let mined = mine_propagation_stamp(transient_id, node.stamp_cost, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(mined.stamp.len(), PROPAGATION_STAMP_SIZE);
        assert!(mined.value >= 20, "value {}", mined.value);

        let mut transient = lxmf_data.to_vec();
        transient.extend_from_slice(&mined.stamp);
        let value = validate_propagation_stamp(&transient, 20).unwrap();
        assert_eq!(value, mined.value);
        assert!(value >= 20);
        // This fixture overshoots by one bit, so it validates at 21 too and fails at 22.
        assert_eq!(validate_propagation_stamp(&transient, 21), Some(value));
        assert_eq!(validate_propagation_stamp(&transient, 22), None);
    }

    #[test]
    fn from_announce_refuses_negative_costs_and_files_any_other() {
        let desc = propagation_desc();
        assert_eq!(
            parse_error(&desc, &pn_app_data(-1, DEFAULT_LIMIT_KB)),
            PropagationNodeError::NegativeStampCost(-1)
        );
        let above_ceiling =
            PropagationNode::from_announce(&desc, &pn_app_data(27, DEFAULT_LIMIT_KB)).unwrap();
        assert_eq!(above_ceiling.stamp_cost, 27);
        let at_ceiling =
            PropagationNode::from_announce(&desc, &pn_app_data(26, DEFAULT_LIMIT_KB)).unwrap();
        assert_eq!(at_ceiling.stamp_cost, MAX_ACCEPTED_STAMP_COST);
        let below_reference_minimum =
            PropagationNode::from_announce(&desc, &pn_app_data(0, DEFAULT_LIMIT_KB)).unwrap();
        assert_eq!(below_reference_minimum.stamp_cost, 0);
        let overflowing = parse_error(
            &desc,
            &pn_app_data(i64::from(u32::MAX) + 1, DEFAULT_LIMIT_KB),
        );
        assert_eq!(
            overflowing,
            PropagationNodeError::InvalidAnnounce("stamp cost does not fit a u32".to_string())
        );
    }

    #[test]
    fn from_announce_refuses_malformed_app_data() {
        let desc = propagation_desc();
        let malformed = |app_data: &[u8]| match parse_error(&desc, app_data) {
            PropagationNodeError::InvalidAnnounce(reason) => reason,
            other => panic!("expected a malformed announce, got {other:?}"),
        };

        let mut out = Vec::new();
        rmpv::encode::write_value(&mut out, &rmpv::Value::from(7)).unwrap();
        assert!(!malformed(&out).is_empty());

        let short_array = app_data_from(vec![rmpv::Value::Boolean(false); 5]);
        assert!(!malformed(&short_array).is_empty());

        let mut no_costs = pn_slots(20, DEFAULT_LIMIT_KB);
        no_costs[5] = rmpv::Value::Nil;
        assert!(!malformed(&app_data_from(no_costs)).is_empty());
        let mut short_costs = pn_slots(20, DEFAULT_LIMIT_KB);
        short_costs[5] = rmpv::Value::Array(vec![rmpv::Value::from(20)]);
        assert!(!malformed(&app_data_from(short_costs)).is_empty());

        assert!(!malformed(b"\xc1not msgpack").is_empty());
        assert!(!malformed(&pn_app_data(20, -5)).is_empty());
    }

    #[test]
    fn from_announce_refuses_a_destination_that_is_not_a_propagation_node() {
        let identity = TransportIdentity::new_from_rand(OsRng);
        let other =
            SingleOutputDestination::new(*identity.as_identity(), session_destination_name("x"))
                .desc;
        assert_eq!(
            parse_error(&other, &pn_app_data(20, DEFAULT_LIMIT_KB)),
            PropagationNodeError::NotAPropagationNode
        );
        let delivery = desc_for(&identity, DELIVERY_ASPECT);
        assert_eq!(
            parse_error(&delivery, &pn_app_data(20, DEFAULT_LIMIT_KB)),
            PropagationNodeError::NotAPropagationNode
        );
    }

    #[test]
    fn mesh_module_never_names_the_default_stamp_cost() {
        // Assembled at runtime so this test's own text does not match the probe.
        let needle = ["DEFAULT_PROPAGATION", "_STAMP_COST"].concat();
        let sources = rust_sources();
        for path in &sources {
            let source = fs::read_to_string(path).unwrap();
            assert!(
                !source.contains(&needle),
                "{} must not reference {needle}",
                path.display()
            );
        }
        assert!(
            sources.iter().any(|path| path.ends_with("propagation.rs")),
            "the scan must cover this module"
        );
    }

    #[test]
    fn representation_is_a_packet_up_to_the_mdu_and_a_resource_above() {
        let mdu = 431;
        assert_eq!(representation_for(mdu - 1, mdu), SizeBranch::Packet);
        assert_eq!(representation_for(mdu, mdu), SizeBranch::Packet);
        assert_eq!(representation_for(mdu + 1, mdu), SizeBranch::Resource);
    }

    #[test]
    fn refusal_is_read_from_signalling_packets_only() {
        let mut rejected = Vec::new();
        rmpv::encode::write_value(
            &mut rejected,
            &rmpv::Value::Array(vec![RefusalCode::InvalidStamp.to_wire()]),
        )
        .unwrap();
        assert_eq!(rejected, [0x91, 0xcc, 0xf5]);
        assert_eq!(refusal_in(&rejected), Some(RefusalCode::InvalidStamp));

        let bare_code = RefusalCode::InvalidStamp.to_wire();
        let mut bare = Vec::new();
        rmpv::encode::write_value(&mut bare, &bare_code).unwrap();
        assert_eq!(refusal_in(&bare), None);
        let mut other = Vec::new();
        rmpv::encode::write_value(&mut other, &rmpv::Value::Array(vec![rmpv::Value::from(7)]))
            .unwrap();
        assert_eq!(refusal_in(&other), None);
        assert_eq!(refusal_in(&[]), None);
        assert_eq!(refusal_in(b"\xc1"), None);
    }

    /// Under `current_thread` a mine run inline would starve the ticker; `Skip` keeps a
    /// starved ticker from making its count up in a burst afterwards. Together they make
    /// the tick count tell an offloaded mine from an inline one.
    ///
    /// The period must be coarser than any platform timer: Windows wakes sleepers on a
    /// ~15.6 ms system tick, so a 10 ms interval fires at most ~64 % of `elapsed / TICK`
    /// times even on an idle runtime, under the half-count bar (91 of 198 when measured).
    /// At 50 ms the same granularity costs at most one 15.6 ms slot per tick (~80 % of
    /// the count), and the half-count bar tolerates a full period of scheduling delay on
    /// every tick besides. An inline mine would hold the count to about one tick per mine,
    /// a few over the window against a bar of at least five, while
    /// `mining_stops_with_cancelled_when_the_token_fires` stays the deterministic proof.
    /// `MINIMUM_RUN` is a floor on the window, not its length: the last mine finishes
    /// past it, so the window is long enough for the count to mean something anywhere.
    #[tokio::test(flavor = "current_thread")]
    async fn mining_does_not_starve_the_runtime() {
        const TICK: Duration = Duration::from_millis(50);
        const MINIMUM_RUN: Duration = Duration::from_millis(500);
        let ticks = Arc::new(AtomicUsize::new(0));
        let counter = ticks.clone();
        let ticker = tokio::spawn(async move {
            let mut ticker = interval(TICK);
            ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
            loop {
                ticker.tick().await;
                counter.fetch_add(1, Ordering::SeqCst);
            }
        });

        let started = StdInstant::now();
        let mut mined = 0u8;
        while started.elapsed() < MINIMUM_RUN {
            let transient_id: [u8; 32] = Sha256::digest([mined; 64]).into();
            let stamp =
                mine_propagation_stamp(transient_id, MEASURED_COST, CancellationToken::new())
                    .await
                    .unwrap();
            assert!(stamp.value >= MEASURED_COST);
            mined += 1;
        }
        let elapsed = started.elapsed();
        let counted = ticks.load(Ordering::SeqCst);
        ticker.abort();

        let expected = usize::try_from(elapsed.as_millis() / TICK.as_millis()).unwrap();
        assert!(
            counted >= expected / 2,
            "the ticker ran {counted} times in {elapsed:?} across {mined} mines; expected at least {}",
            expected / 2
        );
    }

    /// Under `current_thread` an inline mine would block the `sleep` and the cancel for
    /// good, so this doubles as a deterministic proof that the search is offloaded.
    #[tokio::test(flavor = "current_thread")]
    async fn mining_stops_with_cancelled_when_the_token_fires() {
        let cancel = CancellationToken::new();
        let mine = tokio::spawn(mine_propagation_stamp(
            [7u8; 32],
            ENDLESS_COST,
            cancel.clone(),
        ));
        sleep(Duration::from_millis(50)).await;
        cancel.cancel();
        let outcome = timeout(Duration::from_secs(1), mine)
            .await
            .expect("a cancelled mine must return promptly")
            .unwrap();
        assert_eq!(outcome, Err(PropagationError::Cancelled));
    }

    /// With a single blocking thread, a search that outlived its dropped future would
    /// hold that thread and starve the second mine.
    #[test]
    fn dropping_the_mining_future_stops_the_search() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let abandoned = timeout(
                Duration::from_millis(50),
                mine_propagation_stamp([8u8; 32], ENDLESS_COST, CancellationToken::new()),
            )
            .await;
            assert!(abandoned.is_err(), "an endless mine finished");

            let next = timeout(
                Duration::from_secs(1),
                mine_propagation_stamp([8u8; 32], CHEAP_COST, CancellationToken::new()),
            )
            .await
            .expect("the dropped mine must have freed the blocking thread")
            .unwrap();
            assert!(next.value >= CHEAP_COST);
        });
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mining_stops_when_the_runtime_stops() {
        use crate::mesh::node::{MeshSlot, SHUTDOWN_GRACE};
        use crate::mesh::test_support::started_runtime;

        let started = started_runtime("propagation-cancel").await;
        let mine = tokio::spawn(mine_propagation_stamp(
            [9u8; 32],
            ENDLESS_COST,
            started.runtime.cancellation_token(),
        ));
        sleep(Duration::from_millis(50)).await;

        let slot = Arc::new(MeshSlot::default());
        slot.install(started.runtime.clone()).unwrap();
        assert!(slot.stop().await.unwrap());
        let outcome = timeout(SHUTDOWN_GRACE + Duration::from_secs(1), mine)
            .await
            .expect("stopping the node must cancel the mine")
            .unwrap();
        assert_eq!(outcome, Err(PropagationError::Cancelled));
        started.relay_handle.abort();
    }

    #[tokio::test]
    async fn preparing_an_envelope_logs_the_demanded_cost_and_stamps_the_transient() {
        install_log_collector();
        let sender = PrivateIdentity::new_from_rand(OsRng);
        let recipient = PrivateIdentity::new_from_rand(OsRng);
        let node = node_with(CHEAP_COST, DEFAULT_LIMIT_KB as u64);

        let prepared = prepare_envelope(
            &sender,
            &recipient_of(&recipient),
            &node,
            &message(b"short"),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(prepared.stamp_value >= CHEAP_COST);

        let needle = logged_node(&node);
        let demand = debug_snapshot()
            .into_iter()
            .find(|line| line.contains(&needle))
            .unwrap_or_else(|| panic!("no debug line contains {needle:?}"));
        assert_eq!(demand, format!("{needle} {CHEAP_COST}"));

        let (_, elements) = decode_envelope(&prepared.envelope);
        assert_eq!(elements.len(), 1);
        let unpacked = unpack_transient(&elements[0], &recipient, CHEAP_COST, &prepared);
        assert_eq!(unpacked.verify(sender.as_identity()), Ok(true));
    }

    #[tokio::test]
    async fn oversize_envelopes_are_refused_before_any_mining() {
        install_log_collector();
        let sender = PrivateIdentity::new_from_rand(OsRng);
        let recipient = PrivateIdentity::new_from_rand(OsRng);
        // The dearest cost the ceiling lets through: 2^26 expected hashes, well past the
        // bound below, so mining before the size check would still fail the test.
        let node = node_with(MAX_ACCEPTED_STAMP_COST, 1);

        let started = StdInstant::now();
        let outcome = prepare_envelope(
            &sender,
            &recipient_of(&recipient),
            &node,
            &message(&[b'x'; 2000]),
            CancellationToken::new(),
        )
        .await;
        assert!(started.elapsed() < Duration::from_secs(1));
        match outcome {
            Err(PropagationError::Oversize { len, max }) => {
                assert_eq!(max, 1000);
                assert!(len > 2000 && len < 2300, "envelope of {len} bytes");
            }
            Err(other) => panic!("expected Oversize, got {other:?}"),
            Ok(_) => panic!("an oversize envelope was prepared"),
        }
        let needle = logged_node(&node);
        assert!(
            !debug_snapshot().iter().any(|line| line.contains(&needle)),
            "no stamp may be demanded for an envelope the node would refuse"
        );
    }

    #[tokio::test]
    async fn costs_above_the_ceiling_are_refused_before_any_mining() {
        install_log_collector();
        let sender = PrivateIdentity::new_from_rand(OsRng);
        let recipient = PrivateIdentity::new_from_rand(OsRng);
        let node = node_with(MAX_ACCEPTED_STAMP_COST + 1, 256);

        let started = StdInstant::now();
        let outcome = prepare_envelope(
            &sender,
            &recipient_of(&recipient),
            &node,
            &message(b"hi"),
            CancellationToken::new(),
        )
        .await;
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(
            outcome.err(),
            Some(PropagationError::StampCostAboveCeiling { cost: 27, max: 26 })
        );
        let needle = logged_node(&node);
        assert!(
            !debug_snapshot().iter().any(|line| line.contains(&needle)),
            "no stamp may be demanded at a cost this node will not mine"
        );
    }

    /// Checks the stamp, splits it off, checks the addressing and the transient id, and
    /// decrypts the message as the recipient's node would for a fetch.
    fn unpack_transient(
        element: &[u8],
        recipient: &PrivateIdentity,
        cost: u32,
        prepared: &PreparedEnvelope,
    ) -> WireMessage {
        let value = validate_propagation_stamp(element, cost)
            .unwrap_or_else(|| panic!("the stamp does not reach cost {cost}"));
        assert_eq!(value, prepared.stamp_value);
        let (lxmf_data, stamp) = element.split_at(element.len() - PROPAGATION_STAMP_SIZE);
        assert_eq!(stamp.len(), PROPAGATION_STAMP_SIZE);
        let transient_id: [u8; 32] = Sha256::digest(lxmf_data).into();
        assert_eq!(transient_id, prepared.transient_id);
        assert_eq!(
            &lxmf_data[..16],
            lxmf_delivery_hash(&recipient_of(recipient)).as_slice()
        );
        WireMessage::unpack_paper(lxmf_data, recipient).unwrap()
    }

    /// `drain_during_transfer` and `watch_reject_window` driven from a hand-built event
    /// stream with no transport behind it, and `verdict_for_outcome` over the transport's
    /// resource verdicts.
    mod verdict {
        use super::*;
        use rns_transport::destination::link::LinkPayload;
        use rns_transport::hash::Hash;
        use rns_transport::resource::RejectReason;

        const WINDOW: Duration = Duration::from_millis(100);
        /// A window no test is meant to reach.
        const FAR: Duration = Duration::from_secs(10);
        /// Generous room over `WINDOW`, but far short of `FAR`.
        const PROMPT: Duration = Duration::from_secs(2);

        struct Watch {
            link_tx: broadcast::Sender<LinkEventData>,
            link_rx: broadcast::Receiver<LinkEventData>,
            link_id: LinkId,
            cancel: CancellationToken,
        }

        impl Watch {
            fn new() -> Self {
                Self::with_capacity(16)
            }

            fn with_capacity(capacity: usize) -> Self {
                let (link_tx, link_rx) = broadcast::channel(capacity);
                Self {
                    link_tx,
                    link_rx,
                    link_id: AddressHash::new_from_rand(OsRng),
                    cancel: CancellationToken::new(),
                }
            }

            fn link(&self, id: LinkId, event: LinkEvent) {
                send_link_event(&self.link_tx, id, event);
            }

            async fn transfer(
                &mut self,
                outcome: impl Future<Output = OutboundResult>,
            ) -> Result<(), PropagationError> {
                timeout(
                    PROMPT,
                    drain_during_transfer(outcome, &mut self.link_rx, self.link_id),
                )
                .await
                .expect("the transfer watch must return promptly")
            }

            /// The sender stays alive for the whole watch, so silence is silence and not a
            /// closed channel.
            async fn run(self, window: Duration) -> Result<(), PropagationError> {
                watch_reject_window(self.link_rx, self.link_id, window, &self.cancel).await
            }
        }

        fn send_link_event(tx: &broadcast::Sender<LinkEventData>, id: LinkId, event: LinkEvent) {
            let sent = tx
                .send(LinkEventData {
                    id,
                    address_hash: AddressHash::new_from_rand(OsRng),
                    event,
                    close_reason: None,
                })
                .is_ok();
            assert!(sent, "the watch's link receiver is gone");
        }

        fn data(bytes: &[u8], context: PacketContext) -> LinkEvent {
            LinkEvent::Data(Box::new(LinkPayload::new_from_slice_with_context(
                bytes, context,
            )))
        }

        fn refusal() -> Vec<u8> {
            let mut bytes = Vec::new();
            rmpv::encode::write_value(
                &mut bytes,
                &rmpv::Value::Array(vec![RefusalCode::InvalidStamp.to_wire()]),
            )
            .unwrap();
            bytes
        }

        #[tokio::test]
        async fn a_completed_transfer_is_accepted_after_one_silent_window() {
            assert_eq!(verdict_for_outcome(OutboundResult::Complete), Ok(()));
            let watch = Watch::new();
            let started = StdInstant::now();
            assert_eq!(watch.run(WINDOW).await, Ok(()));
            let elapsed = started.elapsed();
            assert!(elapsed >= WINDOW && elapsed < PROMPT, "{elapsed:?}");
        }

        #[test]
        fn a_failed_rejected_or_cancelled_transfer_fails() {
            for result in [
                OutboundResult::Failed(OutboundFailure::NotSent),
                OutboundResult::Failed(OutboundFailure::RetriesExhausted),
                OutboundResult::Failed(OutboundFailure::Segmenting),
                OutboundResult::Rejected(RejectReason::PeerCancelled),
                OutboundResult::Cancelled,
            ] {
                assert_eq!(
                    verdict_for_outcome(result.clone()),
                    Err(PropagationError::TransferFailed),
                    "{result:?}"
                );
            }
        }

        #[tokio::test]
        async fn a_close_after_the_transfer_is_the_nodes_rejection() {
            let watch = Watch::new();
            watch.link(watch.link_id, LinkEvent::Closed);
            assert_eq!(
                watch.run(FAR).await,
                Err(PropagationError::ClosedAfterTransfer)
            );
        }

        #[test]
        fn a_close_during_the_transfer_is_a_closed_link() {
            assert_eq!(
                verdict_for_outcome(OutboundResult::Failed(OutboundFailure::LinkClosed)),
                Err(PropagationError::Link(RequestError::LinkClosed))
            );
        }

        #[tokio::test]
        async fn a_refusal_sentinel_rejects_the_message() {
            let watch = Watch::new();
            watch.link(watch.link_id, data(&refusal(), PacketContext::None));
            assert_eq!(
                watch.run(FAR).await,
                Err(PropagationError::RejectedByNode(RefusalCode::InvalidStamp))
            );
        }

        /// A node on the Rust transport proves the packet before its application reads it,
        /// so the refusal that follows the proof must still be seen.
        #[tokio::test]
        async fn a_packet_proof_does_not_end_the_window() {
            let watch = Watch::new();
            watch.link(
                watch.link_id,
                LinkEvent::PacketProven {
                    packet_hash: Hash::new_from_rand(OsRng),
                },
            );
            watch.link(watch.link_id, data(&refusal(), PacketContext::None));
            assert_eq!(
                watch.run(FAR).await,
                Err(PropagationError::RejectedByNode(RefusalCode::InvalidStamp))
            );
        }

        #[tokio::test]
        async fn other_links_and_non_signalling_data_are_not_verdicts() {
            let watch = Watch::new();
            let other = AddressHash::new_from_rand(OsRng);
            watch.link(other, LinkEvent::Closed);
            watch.link(other, data(&refusal(), PacketContext::None));
            watch.link(watch.link_id, data(&refusal(), PacketContext::Response));
            watch.link(watch.link_id, LinkEvent::Activated);
            watch.link(
                watch.link_id,
                LinkEvent::PacketProven {
                    packet_hash: Hash::new_from_rand(OsRng),
                },
            );
            let started = StdInstant::now();
            assert_eq!(watch.run(WINDOW).await, Ok(()));
            assert!(started.elapsed() >= WINDOW);
        }

        #[tokio::test]
        async fn cancelling_inside_the_window_is_cancelled() {
            let watch = Watch::new();
            let cancel = watch.cancel.clone();
            tokio::spawn(async move {
                sleep(Duration::from_millis(50)).await;
                cancel.cancel();
            });
            let started = StdInstant::now();
            assert_eq!(watch.run(FAR).await, Err(PropagationError::Cancelled));
            assert!(started.elapsed() < PROMPT);
        }

        #[tokio::test]
        async fn lagging_inside_the_window_loses_the_verdict() {
            let watch = Watch::with_capacity(1);
            for _ in 0..3 {
                watch.link(watch.link_id, LinkEvent::Activated);
            }
            assert_eq!(
                watch.run(FAR).await,
                Err(PropagationError::VerdictLost { skipped: 2 })
            );
        }

        #[tokio::test]
        async fn a_sentinel_during_the_transfer_rejects_the_message() {
            let mut watch = Watch::new();
            watch.link(watch.link_id, data(&refusal(), PacketContext::None));
            assert_eq!(
                watch.transfer(std::future::pending()).await,
                Err(PropagationError::RejectedByNode(RefusalCode::InvalidStamp))
            );
        }

        #[tokio::test]
        async fn a_close_seen_during_the_transfer_is_a_closed_link() {
            let mut watch = Watch::new();
            let other = AddressHash::new_from_rand(OsRng);
            watch.link(other, LinkEvent::Closed);
            watch.link(watch.link_id, LinkEvent::Closed);
            assert_eq!(
                watch.transfer(std::future::pending()).await,
                Err(PropagationError::Link(RequestError::LinkClosed))
            );
        }

        #[tokio::test]
        async fn a_lag_during_the_transfer_does_not_hide_a_later_sentinel() {
            let mut watch = Watch::with_capacity(1);
            for _ in 0..3 {
                watch.link(watch.link_id, LinkEvent::Activated);
            }
            let link_tx = watch.link_tx.clone();
            let link_id = watch.link_id;
            tokio::spawn(async move {
                sleep(Duration::from_millis(50)).await;
                send_link_event(&link_tx, link_id, data(&refusal(), PacketContext::None));
            });
            assert_eq!(
                watch.transfer(std::future::pending()).await,
                Err(PropagationError::RejectedByNode(RefusalCode::InvalidStamp))
            );
        }

        /// The lag is read off during the transfer, so the window that follows starts
        /// level with the stream and still sees the sentinel.
        #[tokio::test]
        async fn a_lag_during_the_transfer_leaves_the_window_able_to_reject() {
            let mut watch = Watch::with_capacity(1);
            for _ in 0..3 {
                watch.link(watch.link_id, LinkEvent::Activated);
            }
            let (complete, outcome) = tokio::sync::oneshot::channel();
            tokio::spawn(async move {
                sleep(Duration::from_millis(50)).await;
                complete.send(OutboundResult::Complete).unwrap();
            });
            let outcome = async { outcome.await.unwrap() };
            assert_eq!(watch.transfer(outcome).await, Ok(()));
            watch.link(watch.link_id, data(&refusal(), PacketContext::None));
            assert_eq!(
                watch.run(FAR).await,
                Err(PropagationError::RejectedByNode(RefusalCode::InvalidStamp))
            );
        }

        #[tokio::test]
        async fn a_failed_outcome_during_the_transfer_is_its_verdict() {
            let mut watch = Watch::new();
            let outcome = std::future::ready(OutboundResult::Failed(OutboundFailure::LinkClosed));
            assert_eq!(
                watch.transfer(outcome).await,
                Err(PropagationError::Link(RequestError::LinkClosed))
            );
        }

        #[tokio::test]
        async fn a_close_buffered_behind_the_proof_is_left_for_the_window() {
            let mut watch = Watch::new();
            watch.link(watch.link_id, LinkEvent::Closed);
            let outcome = std::future::ready(OutboundResult::Complete);
            assert_eq!(watch.transfer(outcome).await, Ok(()));
            assert_eq!(
                watch.run(FAR).await,
                Err(PropagationError::ClosedAfterTransfer)
            );
        }

        #[test]
        fn a_resource_left_unresolved_is_cancelled_or_its_link_reset() {
            let link_id = AddressHash::new_from_rand(OsRng);
            let hash = Hash::new_from_rand(OsRng);
            let unresolved_exits = [
                PropagationError::Cancelled,
                PropagationError::Link(RequestError::Timeout {
                    path: PROPAGATION_PATH_LABEL.to_string(),
                    after: Duration::from_secs(1),
                }),
                PropagationError::RejectedByNode(RefusalCode::InvalidStamp),
                PropagationError::Link(RequestError::Shutdown),
            ];
            for err in &unresolved_exits {
                assert_eq!(
                    abandon_action(Some(link_id), Some(hash), false, err),
                    Abandon::Cancel(link_id, hash),
                    "{err:?}"
                );
                assert_eq!(
                    abandon_action(Some(link_id), None, false, err),
                    Abandon::Reset(link_id),
                    "{err:?}"
                );
                assert_eq!(
                    abandon_action(Some(link_id), Some(hash), true, err),
                    Abandon::Nothing,
                    "{err:?}"
                );
                assert_eq!(
                    abandon_action(None, None, false, err),
                    Abandon::Nothing,
                    "{err:?}"
                );
            }
            assert_eq!(
                abandon_action(
                    Some(link_id),
                    Some(hash),
                    false,
                    &PropagationError::Link(RequestError::LinkClosed)
                ),
                Abandon::Nothing
            );
            assert_eq!(
                abandon_action(
                    Some(link_id),
                    Some(hash),
                    true,
                    &PropagationError::TransferFailed
                ),
                Abandon::Nothing
            );
            // A resource send that returned an error has cleared its `started` marker.
            assert_eq!(
                abandon_action(
                    None,
                    None,
                    false,
                    &PropagationError::Link(RequestError::Send("propagation resource".to_string()))
                ),
                Abandon::Nothing
            );
        }

        #[test]
        fn only_a_cancel_that_did_not_land_is_unsettled() {
            let settled = [
                Some(Ok(true)),
                Some(Ok(false)),
                Some(Err(RnsError::InvalidArgument)),
            ];
            for cancelled in settled {
                assert_eq!(cancel_outcome(cancelled).1, CancelResult::Settled);
            }
            for cancelled in [Some(Err(RnsError::ConnectionError)), None] {
                assert_eq!(cancel_outcome(cancelled).1, CancelResult::Unsettled);
            }
        }

        #[test]
        fn only_the_abandoned_link_still_registered_is_reset() {
            let abandoned = AddressHash::new_from_rand(OsRng);
            let other = AddressHash::new_from_rand(OsRng);
            assert!(should_reset(
                Some(abandoned),
                abandoned,
                CancelResult::Unsettled
            ));
            for registered in [Some(other), None] {
                assert!(!should_reset(
                    registered,
                    abandoned,
                    CancelResult::Unsettled
                ));
            }
            for registered in [Some(abandoned), Some(other), None] {
                assert!(!should_reset(registered, abandoned, CancelResult::Settled));
            }
        }

        #[test]
        fn only_an_active_link_is_still_open() {
            assert_eq!(still_active(LinkStatus::Active), Ok(()));
            for status in [
                LinkStatus::Pending,
                LinkStatus::Handshake,
                LinkStatus::Stale,
                LinkStatus::Closed,
            ] {
                assert_eq!(
                    still_active(status),
                    Err(RequestError::LinkClosed),
                    "{status:?}"
                );
            }
        }

        #[test]
        fn every_error_reads_as_its_sentence() {
            let cases = [
                (
                    PropagationError::Cancelled,
                    "The propagation attempt was cancelled",
                ),
                (
                    PropagationError::StampExhausted,
                    "No propagation stamp could be found",
                ),
                (
                    PropagationError::StampCostAboveCeiling { cost: 30, max: 26 },
                    "The propagation node demands stamp cost 30, above the 26 this session will mine",
                ),
                (
                    PropagationError::Oversize {
                        len: 2048,
                        max: 1000,
                    },
                    "The propagation envelope is 2048 bytes, above the propagation node's 1000-byte limit",
                ),
                (
                    PropagationError::Encode("bad fields".to_string()),
                    "The message could not be packed: bad fields",
                ),
                (
                    PropagationError::Link(RequestError::Timeout {
                        path: PROPAGATION_PATH_LABEL.to_string(),
                        after: Duration::from_millis(1500),
                    }),
                    "The propagation node did not finish the transfer within 1.5s",
                ),
                (
                    PropagationError::Link(RequestError::LinkClosed),
                    "The mesh link closed before the request completed",
                ),
                (
                    PropagationError::TransferFailed,
                    "The transfer to the propagation node did not complete",
                ),
                (
                    PropagationError::ClosedAfterTransfer,
                    "The propagation node closed the link after receiving the message",
                ),
                (
                    PropagationError::VerdictLost { skipped: 2 },
                    "The propagation node's answer was lost among 2 skipped link events",
                ),
                (
                    PropagationError::RejectedByNode(RefusalCode::InvalidStamp),
                    "The propagation node rejected the message: invalid stamp (0xf5)",
                ),
            ];
            for (err, sentence) in cases {
                assert_eq!(err.to_string(), sentence, "{err:?}");
            }
        }
    }

    #[cfg(unix)]
    mod network {
        use super::*;
        use crate::mesh::node::{SHUTDOWN_GRACE, transport_config};
        use crate::mesh::propagation::test_support::{FakeNode, Received};
        use crate::mesh::tcp_client_state::TcpClientState;

        use rns_transport::destination::link::LinkStatus;
        use rns_transport::iface::tcp_client::TcpClient;
        use rns_transport::resource::{LINK_PACKET_MDU, ResourceEvent, ResourceEventKind};
        use rns_transport::transport::AnnounceEvent;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::{TcpListener, TcpStream};
        use tokio::task::JoinHandle;

        const POLL: Duration = Duration::from_millis(100);
        const INTEROP_TIMEOUT: Duration = Duration::from_secs(15);
        /// Reticulum's original 500-byte MTU, at which the link MDU is 431 and a small
        /// message can reach the packet/resource boundary.
        const LEGACY_LINK_MTU: usize = 500;

        async fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
            let deadline = Instant::now() + INTEROP_TIMEOUT;
            while !condition() {
                assert!(Instant::now() < deadline, "timed out waiting for {what}");
                sleep(POLL).await;
            }
        }

        /// The posting side: a bare transport joined to the fake node over TCP.
        struct Client {
            transport: Arc<Transport>,
            announces: broadcast::Receiver<AnnounceEvent>,
            iface: AddressHash,
            iface_task: JoinHandle<()>,
        }

        impl Client {
            async fn connect(port: u16) -> Self {
                let transport = Arc::new(Transport::new(transport_config(
                    "client",
                    &TransportIdentity::new_from_rand(OsRng),
                    false,
                )));
                let announces = transport.recv_announces().await;
                let tcp = TcpClient::new(format!("127.0.0.1:{port}")).with_mtu(LEGACY_LINK_MTU);
                let status = tcp.runtime_status_handle();
                let context = transport.iface_manager().lock().await.new_context(tcp);
                let iface = *context.channel.address();
                let iface_task = tokio::spawn(TcpClient::spawn(context));
                wait_until("the client to connect", || {
                    TcpClientState::of(&status) == TcpClientState::Connected
                })
                .await;
                Self {
                    transport,
                    announces,
                    iface,
                    iface_task,
                }
            }

            /// The announce for `hash` as the transport delivers it: the learned destination
            /// and the app_data that came with it.
            async fn learn(&mut self, hash: &AddressHash) -> (DestinationDesc, Vec<u8>) {
                let deadline = Instant::now() + INTEROP_TIMEOUT;
                loop {
                    let event = tokio::time::timeout_at(deadline, self.announces.recv())
                        .await
                        .expect("the client must hear the fake node's announce")
                        .unwrap();
                    let desc = event.destination.lock().await.desc;
                    if desc.address_hash == *hash {
                        return (desc, event.app_data.as_slice().to_vec());
                    }
                }
            }

            async fn stop(self) {
                let _ = timeout(SHUTDOWN_GRACE, self.transport.stop_interface(self.iface)).await;
                self.iface_task.abort();
            }
        }

        /// A byte relay between the poster and the fake node whose node-bound direction can
        /// be held. While it is held nothing the poster sends reaches the node, however
        /// fast the runner is, so a test can freeze a transfer in flight by construction
        /// instead of racing it against a clock.
        struct Relay {
            port: u16,
            node_bound: Arc<tokio::sync::Mutex<()>>,
            /// Node-bound chunks read from the poster, held or not.
            chunks: Arc<AtomicUsize>,
            accept: JoinHandle<()>,
        }

        impl Relay {
            async fn start(node_port: u16) -> Self {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let port = listener.local_addr().unwrap().port();
                let node_bound = Arc::new(tokio::sync::Mutex::new(()));
                let chunks = Arc::new(AtomicUsize::new(0));
                let gate = node_bound.clone();
                let counter = chunks.clone();
                let accept = tokio::spawn(async move {
                    loop {
                        let (poster, _) = listener.accept().await.unwrap();
                        let node = TcpStream::connect(("127.0.0.1", node_port)).await.unwrap();
                        tokio::spawn(Self::forward(poster, node, gate.clone(), counter.clone()));
                    }
                });
                Self {
                    port,
                    node_bound,
                    chunks,
                    accept,
                }
            }

            /// Copies bytes both ways until either side closes; each node-bound chunk
            /// waits for the gate first.
            async fn forward(
                poster: TcpStream,
                node: TcpStream,
                gate: Arc<tokio::sync::Mutex<()>>,
                chunks: Arc<AtomicUsize>,
            ) {
                let (mut from_poster, mut to_poster) = poster.into_split();
                let (mut from_node, mut to_node) = node.into_split();
                let node_bound = async {
                    let mut buf = [0u8; 4096];
                    loop {
                        let n = from_poster.read(&mut buf).await?;
                        if n == 0 {
                            break Ok::<(), std::io::Error>(());
                        }
                        chunks.fetch_add(1, Ordering::SeqCst);
                        let _open = gate.lock().await;
                        to_node.write_all(&buf[..n]).await?;
                    }
                };
                let poster_bound = tokio::io::copy(&mut from_node, &mut to_poster);
                let _ = tokio::select! {
                    outcome = node_bound => outcome,
                    outcome = poster_bound => outcome.map(|_| ()),
                };
            }

            /// Holds the node-bound direction until the guard is dropped.
            async fn hold(&self) -> tokio::sync::OwnedMutexGuard<()> {
                self.node_bound.clone().lock_owned().await
            }
        }

        /// Everything one end-to-end post needs: the two transports, the node as the client
        /// learned it from the announce, and fresh sender and recipient identities.
        struct Post {
            node: FakeNode,
            client: Client,
            /// Present when the client reaches the node through a [`Relay`].
            relay: Option<Relay>,
            learned: PropagationNode,
            sender: PrivateIdentity,
            recipient: PrivateIdentity,
            options: PropagationOptions,
            /// Handed to every `send_envelope`, so a test can cancel a post in flight.
            cancel: CancellationToken,
        }

        impl Post {
            async fn start(cost: i64, per_transfer_kb: i64) -> Self {
                Self::start_with(cost, per_transfer_kb, false).await
            }

            /// A post whose client connects through a [`Relay`] rather than to the node
            /// directly.
            async fn start_relayed(cost: i64, per_transfer_kb: i64) -> Self {
                Self::start_with(cost, per_transfer_kb, true).await
            }

            async fn start_with(cost: i64, per_transfer_kb: i64, relayed: bool) -> Self {
                let node = FakeNode::listen(LEGACY_LINK_MTU).await;
                let relay = if relayed {
                    Some(Relay::start(node.port).await)
                } else {
                    None
                };
                let mut client =
                    Client::connect(relay.as_ref().map_or(node.port, |relay| relay.port)).await;
                node.announce(&pn_app_data(cost, per_transfer_kb)).await;
                let (desc, app_data) = client.learn(&node.desc.address_hash).await;
                let learned = PropagationNode::from_announce(&desc, &app_data).unwrap();
                Self {
                    node,
                    client,
                    relay,
                    learned,
                    sender: PrivateIdentity::new_from_rand(OsRng),
                    recipient: PrivateIdentity::new_from_rand(OsRng),
                    // A post the node accepts spends the whole window waiting; loopback
                    // needs far less of it than a real link.
                    options: PropagationOptions {
                        reject_window: Duration::from_millis(300),
                        ..Default::default()
                    },
                    cancel: CancellationToken::new(),
                }
            }

            /// Posts `message` the way `propagate` does and keeps the envelope that went
            /// out, so the test can check what the node received against it.
            async fn propagate(
                &self,
                message: &OutboundMessage,
            ) -> Result<PreparedEnvelope, PropagationError> {
                let prepared = prepare_envelope(
                    &self.sender,
                    &recipient_of(&self.recipient),
                    &self.learned,
                    message,
                    CancellationToken::new(),
                )
                .await?;
                send_envelope(
                    &self.client.transport,
                    &self.learned,
                    &prepared,
                    self.cancel.clone(),
                    &self.options,
                )
                .await?;
                Ok(prepared)
            }

            /// Decodes what the node received and checks it against the envelope and the
            /// message that were sent.
            fn check_received(
                &self,
                bytes: &[u8],
                prepared: &PreparedEnvelope,
                message: &OutboundMessage,
            ) {
                assert_eq!(bytes.len(), prepared.envelope.len());
                let (timestamp, elements) = decode_envelope(bytes);
                assert!(timestamp > 1_700_000_000.0, "{timestamp}");
                assert_eq!(elements.len(), 1, "one message per transfer");
                let unpacked = unpack_transient(
                    &elements[0],
                    &self.recipient,
                    self.learned.stamp_cost,
                    prepared,
                );
                assert_eq!(unpacked.verify(self.sender.as_identity()), Ok(true));
                assert_eq!(
                    unpacked.payload.content.as_deref().map(Vec::as_slice),
                    Some(message.content.as_slice())
                );
                assert_eq!(
                    unpacked.payload.title.as_deref().map(Vec::as_slice),
                    Some(message.title.as_deref().unwrap_or_default())
                );
                assert_eq!(
                    unpacked.payload.fields,
                    Some(
                        message
                            .fields
                            .clone()
                            .unwrap_or_else(|| rmpv::Value::Map(vec![]))
                    )
                );
                assert_eq!(
                    &unpacked.source[..],
                    lxmf_delivery_hash(&recipient_of(&self.sender)).as_slice()
                );
            }

            async fn stop(self) {
                self.client.stop().await;
                if let Some(relay) = &self.relay {
                    relay.accept.abort();
                }
                self.node.stop().await;
            }
        }

        /// The envelope length a message of `content_len` bytes produces; every part of
        /// the envelope apart from the ciphertext is fixed-width, so it is a function of
        /// the content alone.
        fn envelope_len_for(
            sender: &PrivateIdentity,
            recipient: &Identity,
            content_len: usize,
        ) -> usize {
            let wire = build_signed_message(
                sender,
                &lxmf_delivery_hash(recipient),
                &OutboundMessage {
                    title: None,
                    content: vec![b'x'; content_len],
                    fields: None,
                },
                1_700_000_000.0,
            )
            .unwrap();
            let (lxmf_data, _) = wire
                .pack_propagation_transient_with_rng(&to_core_identity(recipient), OsRng)
                .unwrap();
            WireMessage::pack_propagation_envelope(
                1_700_000_000.0,
                &lxmf_data,
                Some(&[0u8; PROPAGATION_STAMP_SIZE]),
            )
            .unwrap()
            .len()
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_short_message_travels_as_a_link_packet_the_node_can_decode() {
            let mut post = Post::start(1, DEFAULT_LIMIT_KB).await;
            assert_eq!(post.learned.stamp_cost, 1);
            assert_eq!(post.learned.per_transfer_limit_kb, 256);
            let message = message(b"a short propagated message");

            let prepared = post.propagate(&message).await.unwrap();
            assert!(prepared.envelope.len() <= LINK_PACKET_MDU);

            match post.node.next_received().await {
                Received::Packet { context, bytes, .. } => {
                    assert_eq!(context, PacketContext::None);
                    post.check_received(&bytes, &prepared, &message);
                }
                Received::Resource(_) => panic!("a short message must travel as a packet"),
            }
            post.node.nothing_else_received();
            post.stop().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_long_message_travels_as_a_raw_resource_the_node_can_decode() {
            let mut post = Post::start(1, DEFAULT_LIMIT_KB).await;
            let message = message(&[b'y'; 2000]);

            let prepared = post.propagate(&message).await.unwrap();
            assert!(prepared.envelope.len() > LINK_PACKET_MDU);

            match post.node.next_received().await {
                Received::Resource(complete) => {
                    assert!(!complete.is_request);
                    assert!(!complete.is_response);
                    assert_eq!(complete.request_id, None);
                    post.check_received(&complete.data, &prepared, &message);
                }
                Received::Packet { .. } => panic!("a long message must travel as a resource"),
            }
            post.node.nothing_else_received();
            post.stop().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn envelope_sizes_either_side_of_the_mdu_pick_packet_and_resource() {
            let mut post = Post::start(1, DEFAULT_LIMIT_KB).await;
            let recipient = recipient_of(&post.recipient);
            let mdu = LINK_PACKET_MDU;
            assert_eq!(mdu, 431);

            // The envelope is 142 bytes of fixed framing plus a 16-byte-padded ciphertext
            // of the msgpack payload (empty title and map included), so its length steps
            // by 16 as the content grows.
            let largest_fitting = (1..600)
                .rev()
                .find(|&len| envelope_len_for(&post.sender, &recipient, len) <= mdu)
                .unwrap();
            let fitting_len = envelope_len_for(&post.sender, &recipient, largest_fitting);
            let overflowing_len = envelope_len_for(&post.sender, &recipient, largest_fitting + 1);
            assert!(
                fitting_len <= mdu && mdu < overflowing_len,
                "{fitting_len} / {overflowing_len}"
            );
            assert!(
                mdu - fitting_len < 16,
                "the fitting envelope is {fitting_len} bytes"
            );
            assert_eq!((fitting_len - 142) % 16, 0, "{fitting_len}");
            assert_eq!(overflowing_len, fitting_len + 16);

            for (content_len, expected_len, expected) in [
                (largest_fitting, fitting_len, SizeBranch::Packet),
                (largest_fitting + 1, overflowing_len, SizeBranch::Resource),
            ] {
                let message = OutboundMessage {
                    title: None,
                    content: vec![b'x'; content_len],
                    fields: None,
                };
                let prepared = post.propagate(&message).await.unwrap();
                assert_eq!(prepared.envelope.len(), expected_len);
                match (post.node.next_received().await, expected) {
                    (Received::Packet { bytes, context, .. }, SizeBranch::Packet) => {
                        assert_eq!(context, PacketContext::None);
                        post.check_received(&bytes, &prepared, &message);
                    }
                    (Received::Resource(complete), SizeBranch::Resource) => {
                        post.check_received(&complete.data, &prepared, &message);
                    }
                    (Received::Packet { .. }, SizeBranch::Resource) => {
                        panic!("{content_len} bytes of content arrived as a packet")
                    }
                    (Received::Resource(_), SizeBranch::Packet) => {
                        panic!("{content_len} bytes of content arrived as a resource")
                    }
                }
            }
            post.stop().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_refusal_sentinel_from_the_node_rejects_the_message() {
            let mut post = Post::start(1, DEFAULT_LIMIT_KB).await;
            post.options = PropagationOptions::default();
            post.node.reject.store(true, Ordering::SeqCst);

            let outcome = post.propagate(&message(b"rejected")).await.err();
            assert_eq!(
                outcome,
                Some(PropagationError::RejectedByNode(RefusalCode::InvalidStamp))
            );
            assert!(matches!(
                post.node.next_received().await,
                Received::Packet { .. }
            ));
            post.stop().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_teardown_after_a_received_resource_is_the_nodes_rejection() {
            let mut post = Post::start(1, DEFAULT_LIMIT_KB).await;
            post.node.teardown.store(true, Ordering::SeqCst);

            let outcome = post.propagate(&message(&[b'y'; 2000])).await.err();
            assert_eq!(outcome, Some(PropagationError::ClosedAfterTransfer));
            assert!(matches!(
                post.node.next_received().await,
                Received::Resource(_)
            ));
            post.stop().await;
        }

        /// The deadline overtakes the transfer by construction: the relay holds every
        /// node-bound byte, so the advertisement never reaches the node and the transfer
        /// cannot progress however fast the runner is; racing a short deadline against a
        /// large delivery instead loses on a fast runner, where the node completes before
        /// the cancel lands. The only work still under the deadline is the transport
        /// accepting the envelope, about 0.1 s for 100 KB on a slow debug build against a
        /// 1 s deadline; the deadline stays under the transport's 2 s advertisement retry
        /// so no retry can fail the transfer first.
        ///
        /// The cancel is the poster's own `cancel_resource`, which the transport reports
        /// as `OutboundCancelled` (`ResourceManager::cancel_outgoing`); `OutboundRejected`
        /// is the far end's RCL and cannot occur here, since the node has seen nothing.
        /// Once the hold lifts the node reads the advertisement and, right behind it on
        /// the same stream, the initiator's cancel, so it reports the transfer as
        /// `remote_cancelled` rather than completing it: not one part was sent before the
        /// poster dropped the resource.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_transfer_the_deadline_overtakes_is_cancelled_at_the_transport() {
            const TRANSFER_TIMEOUT: Duration = Duration::from_secs(1);
            let mut post = Post::start_relayed(1, 2000).await;

            // Bring the link up before the hold: the transport reuses an active out-link,
            // so the held post spends its deadline on the transfer alone.
            post.propagate(&message(b"warm")).await.unwrap();
            assert!(matches!(
                post.node.next_received().await,
                Received::Packet { .. }
            ));

            post.options.transfer_timeout = TRANSFER_TIMEOUT;
            let mut client_events = post.client.transport.resource_events();
            let mut node_events = post.node.transport.resource_events();
            let held = post.relay.as_ref().unwrap().hold().await;

            let outcome = post.propagate(&message(&[b'z'; 100_000])).await.err();
            assert_eq!(
                outcome,
                Some(PropagationError::Link(RequestError::Timeout {
                    path: PROPAGATION_PATH_LABEL.to_string(),
                    after: TRANSFER_TIMEOUT,
                }))
            );
            let cancelled = cancelled_at_the_client(&mut client_events).await;
            post.node.nothing_else_received();

            drop(held);
            assert_eq!(cancelled_at_the_node(&mut node_events).await, cancelled);
            post.node.nothing_else_received();
            post.stop().await;
        }

        /// The node would tear the link down over the first resource if it ever completed
        /// it, so the second post sees `ClosedAfterTransfer` or a closed link unless the
        /// abandoned resource was cancelled before the first post returned.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn an_abandoned_resource_cannot_hand_its_teardown_to_the_next_post() {
            const TRANSFER_TIMEOUT: Duration = Duration::from_secs(1);
            let mut post = Post::start_relayed(1, 2000).await;

            post.propagate(&message(b"warm")).await.unwrap();
            assert!(matches!(
                post.node.next_received().await,
                Received::Packet { .. }
            ));

            post.options.transfer_timeout = TRANSFER_TIMEOUT;
            let mut node_events = post.node.transport.resource_events();
            post.node.teardown.store(true, Ordering::SeqCst);
            let held = post.relay.as_ref().unwrap().hold().await;
            let outcome = post.propagate(&message(&[b'z'; 100_000])).await.err();
            assert_eq!(
                outcome,
                Some(PropagationError::Link(RequestError::Timeout {
                    path: PROPAGATION_PATH_LABEL.to_string(),
                    after: TRANSFER_TIMEOUT,
                }))
            );

            drop(held);
            cancelled_at_the_node(&mut node_events).await;
            post.node.teardown.store(false, Ordering::SeqCst);
            let second = timeout(INTEROP_TIMEOUT, post.propagate(&message(b"second")))
                .await
                .expect("the second post must end inside the interop bound");
            assert!(second.is_ok(), "{:?}", second.err());
            assert!(matches!(
                post.node.next_received().await,
                Received::Packet { .. }
            ));
            post.node.nothing_else_received();
            post.stop().await;
        }

        /// A failed cancel on a link the node is no longer reached by leaves the live
        /// out-link alone, as does a reset for that link; a reset for the live link
        /// closes it. A cancel that fails on the live link cannot be driven here, so the
        /// reset is asked for directly.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn an_abandon_resets_only_its_own_out_link() {
            let mut post = Post::start(1, DEFAULT_LIMIT_KB).await;
            post.propagate(&message(b"warm")).await.unwrap();
            assert!(matches!(
                post.node.next_received().await,
                Received::Packet { .. }
            ));
            let link = open_link(
                &post.client.transport,
                &post.learned.destination,
                PROPAGATION_PATH_LABEL,
                Deadline::after(post.options.link_timeout),
            )
            .await
            .unwrap();
            let link_id = *link.lock().await.id();
            assert!(
                post.client
                    .transport
                    .find_out_link(&link_id)
                    .await
                    .is_some()
            );

            abandon_transfer(
                &post.client.transport,
                LinkId::new_from_rand(OsRng),
                Hash::new_from_rand(OsRng),
                &post.learned.destination.address_hash,
            )
            .await;
            reset_after_abandon(
                &post.client.transport,
                LinkId::new_from_rand(OsRng),
                &post.learned.destination.address_hash,
                CancelResult::Unsettled,
            )
            .await;
            assert!(
                post.client
                    .transport
                    .find_out_link(&link_id)
                    .await
                    .is_some()
            );
            assert_eq!(link.lock().await.status(), LinkStatus::Active);

            reset_after_abandon(
                &post.client.transport,
                link_id,
                &post.learned.destination.address_hash,
                CancelResult::Unsettled,
            )
            .await;
            assert!(
                post.client
                    .transport
                    .find_out_link(&link_id)
                    .await
                    .is_none()
            );
            assert_eq!(link.lock().await.status(), LinkStatus::Closed);
            post.stop().await;
        }

        /// The relay holds the advertisement back, so the resource is still unresolved
        /// when the node's refusal reaches the poster; the refusal must not leave it
        /// running on the link.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_sentinel_during_a_resource_cancels_the_resource() {
            let mut post = Post::start_relayed(1, 2000).await;
            post.propagate(&message(b"warm")).await.unwrap();
            assert!(matches!(
                post.node.next_received().await,
                Received::Packet { .. }
            ));
            let link_id = *open_link(
                &post.client.transport,
                &post.learned.destination,
                PROPAGATION_PATH_LABEL,
                Deadline::after(post.options.link_timeout),
            )
            .await
            .unwrap()
            .lock()
            .await
            .id();

            let mut client_events = post.client.transport.resource_events();
            let mut node_events = post.node.transport.resource_events();
            let relay = post.relay.as_ref().unwrap();
            let held = relay.hold().await;
            let before = relay.chunks.load(Ordering::SeqCst);
            let chunks = relay.chunks.clone();
            let node_transport = post.node.transport.clone();
            // The advertisement leaves the poster after its link events are subscribed,
            // so a refusal sent once it is seen is buffered for the transfer watch.
            let refuse = tokio::spawn(async move {
                wait_until("the advertisement to reach the relay", || {
                    chunks.load(Ordering::SeqCst) > before
                })
                .await;
                let mut signal = Vec::new();
                rmpv::encode::write_value(
                    &mut signal,
                    &rmpv::Value::Array(vec![RefusalCode::InvalidStamp.to_wire()]),
                )
                .unwrap();
                let link = node_transport
                    .find_in_link(&link_id)
                    .await
                    .expect("the node still has the in-link");
                let packet = link.lock().await.data_packet(&signal).unwrap();
                node_transport
                    .send_link_packet_on_bound_iface(&link, packet)
                    .await;
            });

            let outcome = timeout(INTEROP_TIMEOUT, post.propagate(&message(&[b'z'; 100_000])))
                .await
                .expect("the refused post must end inside the interop bound")
                .err();
            assert_eq!(
                outcome,
                Some(PropagationError::RejectedByNode(RefusalCode::InvalidStamp))
            );
            refuse.await.unwrap();
            let cancelled = cancelled_at_the_client(&mut client_events).await;

            drop(held);
            assert_eq!(cancelled_at_the_node(&mut node_events).await, cancelled);
            post.node.nothing_else_received();
            post.stop().await;
        }

        /// A link that closes after it is opened but before its events are subscribed
        /// leaves no `Closed` event for the post to read, and the transport still sends a
        /// packet onto it, so only its status keeps the post from reading as delivered.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_link_closed_before_the_watch_is_a_closed_link() {
            let mut post = Post::start(1, DEFAULT_LIMIT_KB).await;
            post.propagate(&message(b"warm")).await.unwrap();
            assert!(matches!(
                post.node.next_received().await,
                Received::Packet { .. }
            ));
            let link = open_link(
                &post.client.transport,
                &post.learned.destination,
                PROPAGATION_PATH_LABEL,
                Deadline::after(post.options.link_timeout),
            )
            .await
            .unwrap();
            post.client
                .transport
                .reset_out_link(&post.learned.destination.address_hash)
                .await;

            let prepared = prepare_envelope(
                &post.sender,
                &recipient_of(&post.recipient),
                &post.learned,
                &message(b"late"),
                CancellationToken::new(),
            )
            .await
            .unwrap();
            let outcome = send_on_link(
                &post.client.transport,
                &post.learned,
                &link,
                &prepared,
                post.cancel.clone(),
                &post.options,
            )
            .await;
            assert_eq!(
                outcome,
                Err(PropagationError::Link(RequestError::LinkClosed))
            );
            post.stop().await;
        }

        /// The relay holds the resource in flight, so only the token can end the post
        /// before the default transfer timeout. The cancel comes once the advertisement
        /// has reached the relay, so it lands on a transfer the transport tracks, and the
        /// time is taken from the cancel to the post's return.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn cancelling_a_held_transfer_is_cancelled_promptly() {
            const PROMPT: Duration = Duration::from_secs(10);
            let mut post = Post::start_relayed(1, 2000).await;

            post.propagate(&message(b"warm")).await.unwrap();
            assert!(matches!(
                post.node.next_received().await,
                Received::Packet { .. }
            ));

            // Signing, encrypting and stamping run before the send and are not what the
            // token interrupts, so they are done before the clock starts.
            let prepared = prepare_envelope(
                &post.sender,
                &recipient_of(&post.recipient),
                &post.learned,
                &message(&[b'z'; 100_000]),
                CancellationToken::new(),
            )
            .await
            .unwrap();
            let mut client_events = post.client.transport.resource_events();
            let relay = post.relay.as_ref().unwrap();
            let held = relay.hold().await;
            let before = relay.chunks.load(Ordering::SeqCst);
            let chunks = relay.chunks.clone();
            let cancel = post.cancel.clone();
            let canceller = tokio::spawn(async move {
                wait_until("the advertisement to reach the relay", || {
                    chunks.load(Ordering::SeqCst) > before
                })
                .await;
                let at = StdInstant::now();
                cancel.cancel();
                at
            });
            let (outcome, cancelled_at, returned) = {
                let send = send_envelope(
                    &post.client.transport,
                    &post.learned,
                    &prepared,
                    post.cancel.clone(),
                    &post.options,
                );
                tokio::pin!(send);
                // The canceller is awaited beside the post, so one that panics fails the
                // test at once instead of leaving the post to run out its transfer timeout.
                let mut canceller = canceller;
                tokio::select! {
                    joined = &mut canceller => {
                        let cancelled_at = joined.expect("the canceller panicked");
                        let outcome = send.await.err();
                        (outcome, cancelled_at, StdInstant::now())
                    }
                    outcome = &mut send => {
                        // The cancel can end the post before its task hands back when.
                        let returned = StdInstant::now();
                        let cancelled_at = canceller.await.expect("the canceller panicked");
                        (outcome.err(), cancelled_at, returned)
                    }
                }
            };
            let elapsed = returned.saturating_duration_since(cancelled_at);
            assert_eq!(outcome, Some(PropagationError::Cancelled));
            assert!(
                elapsed < PROMPT && PROMPT < post.options.transfer_timeout,
                "{elapsed:?}"
            );
            cancelled_at_the_client(&mut client_events).await;
            post.node.nothing_else_received();
            drop(held);
            post.stop().await;
        }

        /// Waits for the client transport to report a resource cancelled and returns its
        /// hash; any other end to the transfer fails the test.
        async fn cancelled_at_the_client(events: &mut broadcast::Receiver<ResourceEvent>) -> Hash {
            timeout(Duration::from_secs(2), async {
                loop {
                    match events.recv().await {
                        Ok(ResourceEvent {
                            hash,
                            kind: ResourceEventKind::OutboundCancelled,
                            ..
                        }) => break hash,
                        Ok(ResourceEvent {
                            kind:
                                kind @ (ResourceEventKind::OutboundComplete
                                | ResourceEventKind::OutboundFailed
                                | ResourceEventKind::OutboundRejected { .. }),
                            ..
                        }) => panic!("the client transport ended the transfer with {kind:?}"),
                        Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                        Err(broadcast::error::RecvError::Closed) => {
                            panic!("the client transport went away")
                        }
                    }
                }
            })
            .await
            .expect("the client transport must report the cancelled resource")
        }

        /// Waits for the node to report a transfer `remote_cancelled` and returns its hash;
        /// a completed transfer fails the test.
        async fn cancelled_at_the_node(events: &mut broadcast::Receiver<ResourceEvent>) -> Hash {
            timeout(INTEROP_TIMEOUT, async {
                loop {
                    match events.recv().await {
                        Ok(ResourceEvent {
                            hash,
                            kind: ResourceEventKind::InboundFailed(failure),
                            ..
                        }) => {
                            assert_eq!(failure.reason, "remote_cancelled");
                            break hash;
                        }
                        Ok(ResourceEvent {
                            kind: ResourceEventKind::Complete(_),
                            ..
                        }) => panic!("the node completed a transfer the client had cancelled"),
                        Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                        Err(broadcast::error::RecvError::Closed) => {
                            panic!("the node transport went away")
                        }
                    }
                }
            })
            .await
            .expect("the node must see the initiator's cancel")
        }
    }
}
