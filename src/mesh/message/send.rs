use crate::config::mesh_config::MAX_INLINE_FILE_TOTAL;
use crate::mesh::announce::PATH_REQUEST_TIMEOUT;
use crate::mesh::card::DISPLAY_NAME_MAX_CHARS;
use crate::mesh::decline::{DeclineKind, DeclineLog, PeerDecline};
use crate::mesh::events::MeshEvent;
#[cfg(test)]
use crate::mesh::hex_lower;
use crate::mesh::message::wire::{
    MAX_PARTS, MAX_PARTS_BYTES, OutboundPeer, PEER_FIELDS_MAX_BYTES, PEER_FIELDS_MAX_DEPTH,
    PeerKind, PeerVia, is_received_reply, kept_fields, peer_lxmf_message, to_request_body,
};
use crate::mesh::message::{
    BROADCAST_MAX_CONCURRENCY, FAREWELL_BUDGET, FAREWELL_CONTENT, FAREWELL_MAX_CONCURRENCY,
    FAREWELL_PATH_READ_SHARE, PEER_LINK_TIMEOUT, PEER_REQUEST_TIMEOUT, PRESENCE_LEAVING,
};
use crate::mesh::node::MeshRuntime;
use crate::mesh::peers::PeerRecord;
use crate::mesh::propagation::{PropagationError, PropagationNode, PropagationOptions};
use crate::mesh::propagation_nodes::NodePurpose;
use crate::mesh::protocol::describe_version;
use crate::mesh::request::{
    MESSAGE_PATH, RefusalCode, RequestError, RequestOptions, left_mesh_hint_when, redact_hashes,
    refusal_remedy, request_remedy, short,
};
use crate::mesh::trust::{Decision, same_hash};
use crate::mesh::{age_text, canonical_hash, display_text};

use futures_util::{StreamExt, stream};
use parking_lot::Mutex;
use rns_transport::destination::DestinationDesc;
use rns_transport::hash::AddressHash;
use serde::Serialize;
use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SendError {
    /// Unknown to the peer table, known but untrusted, denied or blocked: one text for
    /// all four, since telling them apart tells the model nothing it can act on.
    /// `heard` is false when it is a session hash the peer table holds no row for, which
    /// the trust command would refuse too, so the text then offers the command only once
    /// it has been heard.
    NotTrusted {
        destination: String,
        heard: bool,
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
    /// A task or its params broke a rule of the work protocol or of the worker's card;
    /// the text names the rule and, for a param, the param. Nothing is sent.
    InvalidWork(String),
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
    /// The peer said it left `age` ago (as `age_text` reads it), its message was not
    /// delivered over a link, and no propagation node is known to hold it. `who` names
    /// it by the owner's own names or its hashes.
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
            Self::NotTrusted {
                destination,
                heard: true,
            } => write!(
                f,
                "Session {destination} is not trusted for messaging. Trust it first with `.mesh access trust session {destination}`; `.mesh people list` lists the sessions you have seen."
            ),
            Self::NotTrusted {
                destination,
                heard: false,
            } => write!(
                f,
                "Session {destination} is not trusted for messaging and has not been heard on the mesh yet; once it shows in `.mesh people list`, trust it with `.mesh access trust session {destination}`."
            ),
            Self::UnknownDestination {
                destination,
                recently_seen,
            } => write!(
                f,
                "{}{} Nothing was queued for it: you hold no key for that session yet, and a mailbox server can hold a message for it only once the session has been seen online, which brings its key. Try again after it is seen online; `.mesh people list` shows when it was last seen.",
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
            Self::InvalidWork(reason) => write!(f, "The task was not sent: {reason}."),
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
                    "{d} Nothing was queued, because no mailbox server is known yet to hold the message for it; `.mesh people list` lists the sessions you have seen."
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
                "That session is unreachable and no mailbox server is known yet to hold the message for it. Run `.mesh people list` to list the sessions you have seen."
            ),
            Self::LeftNoPropagationNode { who, age, .. } => write!(
                f,
                "{who} left {age} and no mailbox server is known to hold the message, so it was not sent. It is delivered once a mailbox server is seen or that session is back; .mesh people list shows both."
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
        "Try again in a minute; `.mesh people list` shows when that session was last seen";
    const ANOTHER_NODE: &str =
        "Try again when another mailbox server is seen; `.mesh people list` lists them";
    match err {
        PropagationError::Oversize { .. } => {
            "The limit is the mailbox server's; shorten the message or send fewer parts so the envelope fits, then send it again"
        }
        PropagationError::StampCostAboveCeiling { .. } => {
            "This Coyote mines no stamp above that ceiling; send it once that session is seen again (`.mesh people list`), when it goes over a direct connection and needs no stamp"
        }
        PropagationError::Encode(_) => {
            "The message could not be packed by this Coyote, so the mailbox server never saw it; report it"
        }
        PropagationError::StampExhausted => {
            "The stamp search gave up, which no attainable cost makes it do; report it"
        }
        PropagationError::ClosedAfterTransfer
        | PropagationError::RejectedByNode(RefusalCode::InvalidStamp) => {
            "The mailbox server refused the stamp; sending it again mines a fresh one"
        }
        PropagationError::RejectedByNode(RefusalCode::InvalidKey | RefusalCode::InvalidData) => {
            "The mailbox server could not read the envelope, so sending it again meets the same answer; report it"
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
            "Cancelled before the mailbox server confirmed it, so it may have been stored anyway; send it again only if a second copy is acceptable"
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
            Self::InvalidWork(_) => "invalid_work",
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
            Self::NotTrusted { destination, .. } | Self::UnknownDestination { destination, .. } => {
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
    /// For a message a propagation node holds: how the peer had gone, if it had, which the
    /// sender is told instead of a bare `store-and-forward`.
    pub departed: Option<Departure>,
}

/// How a peer had gone: it said it was leaving the mesh, which lasts until it announces
/// again or is heard over a link, or its link failed and no path to it was held after
/// the send, read from rnsd or this node's own paths. The path was dropped and asked for
/// only when the failed try recovered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Departure {
    /// Its farewell arrived at this time, by this node's clock. Until it announces again
    /// or reaches this node over one, it is tried over a link only on a path heard since.
    Left(SystemTime),
    /// No path to it is held; `last_seen` is its latest announce.
    NoRoute { last_seen: SystemTime },
}

impl Departure {
    /// What the peer's row says about it: its own farewell first, then no route when
    /// `routed` is false. `None` for a peer that is neither.
    pub(crate) fn of(peer: &PeerRecord, routed: bool) -> Option<Self> {
        match peer.left_at {
            Some(at) => Some(Self::Left(at)),
            None if !routed => Some(Self::NoRoute {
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
                " has no route (its last connection failed and it has not been seen since, and a relay that restarted cannot reach it until it is seen again; last seen {})",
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
pub(crate) const HELD_FOR_DEPARTED: &str = "; held at the mailbox server, delivered to any of ";
/// The end of `held_sentence`, after the second naming.
pub(crate) const HELD_FOR_DEPARTED_END: &str = "'s sessions when one syncs";
/// The words after the peer's status when a held reply is reported: a held reply is
/// taken only by the session whose question or thread it answers.
pub(crate) const HELD_REPLY_FOR_DEPARTED: &str =
    "; held at the mailbox server, delivered to the session that asked when it syncs";

/// Why a send or access request to a peer that said it left was not tried over a link,
/// as the debug log says it.
pub(crate) const NO_LINK_TRIED_TO_A_LEFT_PEER: &str =
    "it said it left the mesh and has not been seen since, so no connection was tried";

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
            (self.no_propagation_node, "no mailbox server"),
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
pub(super) fn farewell_sent_at(timestamp: Option<f64>, received_at: SystemTime) -> SystemTime {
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
            retired_hops: None,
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
        assert_eq!(skips.summary(1), " (no mailbox server)");
        assert_eq!(skips.summary(3), " (1 no mailbox server)");
        skips.add(FarewellSkip::NoStoredKey, 2);
        skips.add(FarewellSkip::PostFailed, 1);
        skips.add(FarewellSkip::SendFailed, 1);
        assert_eq!(
            skips.summary(5),
            " (2 no stored key, 1 no mailbox server, 1 post failed, 1 send failed)"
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
                    heard: true,
                },
                Some(format!("Session {typed}")),
            ),
            (
                SendError::NotTrusted {
                    destination: typed.clone(),
                    heard: false,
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

impl MeshRuntime {
    /// Sends `message` to the trusted instance at `destination_hex`. The link is tried
    /// first; a peer that cannot be reached gets the message held by a propagation node
    /// until it next fetches. Outside the tests every send says whether it is a first
    /// contact or a reply, through the variants below. Compiled only for the unix test
    /// fixtures, which are its only callers.
    #[cfg(all(test, unix))]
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

    /// `send_peer` for a reply to a message this node admitted from `proven_identity`.
    /// A sender the peer table has no row for is asked for on the mesh when the trust
    /// list allows that identity there, and the row that comes back must be its.
    pub(crate) async fn send_peer_reply(
        &self,
        destination_hex: &str,
        proven_identity: &str,
        message: &OutboundPeer,
    ) -> Result<SendOutcome, SendError> {
        self.send_peer_with_proof(
            destination_hex,
            message,
            self.peer_send_options(),
            Some(proven_identity),
        )
        .await
    }

    /// `send_peer` for a send the user typed, whose request is a foreground one.
    /// `first_contact` says the command just asked the mesh for the unheard peer, so a
    /// link that does not come up is tried once more. `proven_identity` is the sender's
    /// when the send replies to a message this node admitted, as for `send_peer_reply`.
    pub(crate) async fn send_peer_foreground(
        &self,
        destination_hex: &str,
        message: &OutboundPeer,
        first_contact: bool,
        proven_identity: Option<&str>,
    ) -> Result<SendOutcome, SendError> {
        let mut options = self.peer_send_options();
        options.request.foreground = true;
        options.request.first_contact = first_contact;
        self.send_peer_with_proof(destination_hex, message, options, proven_identity)
            .await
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
    /// per node at a time. A peer that said it left the mesh is tried over a link while
    /// the send may be stored only when a path to it was heard since it left; with a
    /// path held from before, or none, its message is stored at once. The outcome of a
    /// stored send says how the peer had gone, if it had.
    pub(crate) async fn send_peer_with(
        &self,
        destination_hex: &str,
        message: &OutboundPeer,
        options: PeerSendOptions,
    ) -> Result<SendOutcome, SendError> {
        self.send_peer_with_proof(destination_hex, message, options, None)
            .await
    }

    async fn send_peer_with_proof(
        &self,
        destination_hex: &str,
        message: &OutboundPeer,
        options: PeerSendOptions,
        proven_identity: Option<&str>,
    ) -> Result<SendOutcome, SendError> {
        let outcome = self
            .send_peer_inner(destination_hex, message, options, proven_identity, false)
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

    /// `farewell_leg` is true only for a farewell, whose outcome never says how the peer
    /// had gone: it skips the path-table read after a failed link, which beside an rnsd
    /// that does not answer would take the whole farewell budget from the post, and its
    /// link is tried once, with no path dropped or asked for, before the post.
    /// `proven_identity`, when given, replaces the trust list's general rule for asking
    /// the mesh about a peer with no row: it is asked for only when that identity is
    /// trusted there, and any row must belong to that identity.
    pub(super) async fn send_peer_inner(
        &self,
        destination_hex: &str,
        message: &OutboundPeer,
        options: PeerSendOptions,
        proven_identity: Option<&str>,
        farewell_leg: bool,
    ) -> Result<SendOutcome, SendError> {
        // The error text names the destination, so a value that is not a hash is
        // cleaned before it can carry anything into a hook or the model's view. It is
        // no session that could be heard, so it gets the with-row text.
        let Some(destination) = canonical_hash(destination_hex) else {
            return Err(SendError::NotTrusted {
                destination: display_text(destination_hex, 64).unwrap_or_default(),
                heard: true,
            });
        };
        let not_trusted = |heard| SendError::NotTrusted {
            destination: destination.clone(),
            heard,
        };
        let may_ask = || match proven_identity {
            Some(identity) => {
                self.trust().authorize(identity, &destination).decision == Decision::Allow
            }
            None => self.trust().may_be_asked_for(&destination),
        };
        let peer = match self.peers().get(&destination) {
            Some(peer) => peer,
            None if may_ask() => {
                self.peer_asking_if_unheard(&destination)
                    .await
                    .map_err(|miss| SendError::Unheard {
                        destination: destination.clone(),
                        miss,
                    })?
                    .0
            }
            None => return Err(not_trusted(false)),
        };
        let proven_elsewhere =
            proven_identity.is_some_and(|proven| !same_hash(&peer.identity_hash, proven));
        if proven_elsewhere
            || self
                .trust()
                .authorize(&peer.identity_hash, &destination)
                .decision
                != Decision::Allow
        {
            return Err(not_trusted(true));
        }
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
        // A peer that said it left is tried over a link only on a path heard since then,
        // which is read only when it decides the try. A send that may go only over a link
        // still tries it, and so does a bulletin, whose fan-out reports each recipient on
        // its own row; a farewell is a bulletin, so its legs pay no read.
        let skips_link = match peer.left_at {
            Some(left_at) if options.store_and_forward && message.kind != PeerKind::Bulletin => {
                !self.path_heard_since(&destination, left_at).await
            }
            _ => false,
        };
        let attempt = if skips_link {
            None
        } else {
            let body = to_request_body(message, unix_now());
            Some(if farewell_leg {
                self.request_without_recovery(&desc, MESSAGE_PATH, body, request)
                    .await
            } else {
                self.request(&desc, MESSAGE_PATH, body, request).await
            })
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
        // A failed link dropped the path and asked for a new one only if its try
        // recovered, which it does not inside the drop-ask cooldown or for a farewell
        // leg; otherwise rnsd's held path stands. Either way, whether a path is held now
        // says whether the peer still has a route.
        let departed = Departure::of(
            &peer,
            farewell_leg
                || peer.left_at.is_some()
                || unreachable.is_none()
                || self.path_known(&destination).await,
        );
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

    /// Every trusted instance a path is held to, from one `routed` read: who a bulletin
    /// goes to. `None` once the node has stopped.
    pub(super) async fn bulletin_audience(&self) -> Option<Vec<PeerRecord>> {
        let transport = self.transport_handle().await?;
        let trusted: Vec<(PeerRecord, AddressHash)> = self.trusted_peers(false).collect();
        if trusted.is_empty() {
            return Some(Vec::new());
        }
        let hashes: Vec<AddressHash> = trusted.iter().map(|(_, hash)| *hash).collect();
        let routed = self.routes(&transport).routed(&hashes).await;
        Some(
            trusted
                .into_iter()
                .filter(|(_, hash)| routed.contains_key(hash))
                .map(|(peer, _)| peer)
                .collect(),
        )
    }

    /// The listed peers the trust list allows, with their parsed destination hashes, in
    /// listing order. Lazy, so each `authorize` runs as its peer is reached; with
    /// `exclude_left` an instance that said it left is skipped before `authorize` sees
    /// it, since that call reloads the trust list.
    pub(super) fn trusted_peers(
        &self,
        exclude_left: bool,
    ) -> impl Iterator<Item = (PeerRecord, AddressHash)> {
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
    /// each, the path read cut off at `FAREWELL_PATH_READ_SHARE` and the fan-out at
    /// `FAREWELL_BUDGET` so a leave never waits longer on them. An instance a path is
    /// held to, as one `routed` read tells (this node's own paths when rnsd has not
    /// answered in time), is sent it over a link, and handed to the propagation node when
    /// the link fails as it would for any message; one without a path is handed straight
    /// to the propagation node, with no path request waited on, one copy per identity as
    /// `farewell_audience` builds them.
    /// Nothing is retried, and an instance that has said it left itself is told nothing.
    /// No hook fires: the farewell is presence, not a bulletin the owner sent.
    pub(crate) async fn send_farewell(&self) -> FarewellOutcome {
        let start = tokio::time::Instant::now();
        let deadline = start + FAREWELL_BUDGET;
        let Some(transport) = self.transport_handle().await else {
            return FarewellOutcome::default();
        };
        let trusted: Vec<(PeerRecord, AddressHash)> = self.trusted_peers(true).collect();
        if trusted.is_empty() {
            return FarewellOutcome::default();
        }
        let hashes: Vec<AddressHash> = trusted.iter().map(|(_, hash)| *hash).collect();
        let read_by = (start + FAREWELL_PATH_READ_SHARE).min(deadline);
        let routed = self.routes(&transport).routed_by(&hashes, read_by).await;
        let candidates: Vec<_> = trusted
            .into_iter()
            .map(|(peer, hash)| {
                let has_path = routed.contains(&hash);
                (peer, hash, has_path)
            })
            .collect();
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
        // because the default reject window alone is as long as the whole budget;
        // `deadline` is what enforces the budget.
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
                    self.send_peer_inner(&leg.peer.destination_hash, message, options, None, true)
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
        let finished = tokio::time::timeout_at(deadline, fan_out).await.is_ok();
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

    /// `resolve_destination_cached`, or else the key the peer table kept from the peer's
    /// announce once it proves it derives the destination, for a request whose link asks
    /// for the path itself.
    pub(crate) async fn resolve_destination_kept(
        &self,
        destination_hex: &str,
    ) -> Option<DestinationDesc> {
        if let Some(desc) = self.resolve_destination_cached(destination_hex).await {
            return Some(desc);
        }
        let destination = canonical_hash(destination_hex)?;
        self.peers().get(&destination)?.verified_destination()
    }

    /// Which of `wanted` hold a path, each with its hop count, from one `Routes::routed`
    /// read; none once the node has stopped.
    pub(crate) async fn routed(&self, wanted: &[AddressHash]) -> HashMap<AddressHash, u8> {
        match self.transport_handle().await {
            Some(transport) => self.routes(&transport).routed(wanted).await,
            None => HashMap::new(),
        }
    }

    /// Whether a path to `destination_hex` is held: rnsd's answer, read from its path
    /// table, or this node's own path when rnsd cannot be read.
    pub(crate) async fn path_known(&self, destination_hex: &str) -> bool {
        let Some(hash) = canonical_hash(destination_hex)
            .and_then(|hex| AddressHash::new_from_hex_string(&hex).ok())
        else {
            return false;
        };
        self.routed(&[hash]).await.contains_key(&hash)
    }

    /// Whether a path to `destination_hex` was heard after `since`, from one
    /// `Routes::heard_since` read; false once the node has stopped.
    pub(crate) async fn path_heard_since(&self, destination_hex: &str, since: SystemTime) -> bool {
        let Some(hash) = canonical_hash(destination_hex)
            .and_then(|hex| AddressHash::new_from_hex_string(&hex).ok())
        else {
            return false;
        };
        match self.transport_handle().await {
            Some(transport) => self.routes(&transport).heard_since(&hash, since).await,
            None => false,
        }
    }

    /// How the peer at `destination_hex` had gone, as its row reads now and given whether
    /// it is `routed`: `None` for one that has not said it left and is routed, or that has
    /// no row.
    pub(crate) fn departure(&self, destination_hex: &str, routed: bool) -> Option<Departure> {
        let hex = canonical_hash(destination_hex)?;
        Departure::of(&self.peers().get(&hex)?, routed)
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
            retired_hops: None,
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
        "Session {} did not answer within {} s: it may not be running, it may be on a network you have not joined, or it may not have been seen online yet (after a relay restart nothing can reach it until it is). Check the address, or wait until it shows in `.mesh people list`.",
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
                "Session 4b4b4b4b did not answer within {} s: it may not be running, it may be on a network you have not joined, or it may not have been seen online yet (after a relay restart nothing can reach it until it is). Check the address, or wait until it shows in `.mesh people list`.",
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
        "could not be reached: no answer came within {} s while looking for it (a relay that restarted cannot reach it until it is seen again). It may be offline or on a network you cannot reach.",
        PATH_REQUEST_TIMEOUT.as_secs()
    )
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
                "no answer from \"{who}\": most likely it has not trusted this session ({own}). Its user can run .mesh access trust session {own} (or .mesh access unblock session {own} if they blocked this session). Nothing was queued, because no mailbox server is known yet to hold the message for it; `.mesh people list` lists the sessions you have seen.",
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
