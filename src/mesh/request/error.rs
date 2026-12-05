use crate::mesh::display_text;
use crate::mesh::message::left_mesh_hint_when;
use crate::mesh::notify::NoticeText;
use crate::mesh::people::{WHO_MAX_CHARS, hash_after};
use crate::mesh::protocol::describe_version;
use crate::mesh::request::short;

use serde::Serialize;
use serde::ser::SerializeStruct;
use std::fmt;
use std::time::Duration;

/// Callers match on this, so it is a closed set rather than `anyhow`; `?` into an
/// `anyhow::Result` still works through `std::error::Error`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RequestError {
    /// The request went out on an active link and no part of a response arrived within
    /// `after`; the link may still be up.
    Timeout { path: String, after: Duration },
    /// The link to the peer did not come up within `after`, so nothing was asked.
    /// `recently_seen` is set by the caller that knows the peer table, when the peer had
    /// announced within `PEER_STALE_AFTER`: the message then says it may have left.
    /// `retried_to` names the destination when the link was tried a second time, on a
    /// route just asked for or a first contact after a path request: the message then
    /// says a far session can take longer, never that it may have left.
    LinkActivationTimeout {
        path: String,
        after: Duration,
        recently_seen: bool,
        retried_to: Option<String>,
    },
    /// The first try's link did not come up in time, the retry put the request on a link
    /// that did, and no answer came within `after`: the request left this node late and
    /// may have arrived, so it is not handed to a propagation node as well.
    LateLinkUnanswered { path: String, after: Duration },
    /// This node's own wait ran out before the request left it: the link lock stayed
    /// held, or the transport did not take the request, within `after`.
    LocalTimeout { path: String, after: Duration },
    /// The identity proof could not be put on the link within `after`, so the peer was
    /// never asked.
    IdentifyTimeout { path: String, after: Duration },
    /// The peer began a response but it had not finished arriving within `after`.
    ResponseIncomplete { path: String, after: Duration },
    /// The request was too large for one packet and went out as a resource whose upload
    /// had not completed within `after`, so the peer never had the whole request to answer.
    RequestIncomplete { path: String, after: Duration },
    /// The link was up but the request or its proof could not be put on it, or its
    /// answer failed in a way other than the link dropping under it.
    LinkFailed(String),
    /// The answer had begun to arrive as a resource when the transfer failed, as it does
    /// when the link to the peer drops mid-response; none of it was kept. Its own variant
    /// so the REPL can say what was cut off without the transport's words.
    LinkDropped,
    /// The link was never established: no path to the peer, or the transport refused to
    /// open or activate it. Reads as `LinkFailed` does; only callers that track whether
    /// the peer is reachable tell the two apart.
    LinkNotOpened(String),
    /// The link closed while the request was pending, or was gone by the time we replied.
    LinkClosed,
    /// The encoded request frame exceeds `MAX_REQUEST_PAYLOAD_BYTES` and was not sent at
    /// all, or the peer's response exceeds the path's response cap and the transport
    /// refused it, at its advertisement or after assembly. The transport never reports
    /// the refused size, so `len` for a response is one over `max`.
    Oversize { len: usize, max: usize },
    /// The peer's answer was refused because it would exceed `max`; the library does not
    /// report how large the refused answer was.
    ResponseOversize { max: usize },
    /// Bytes that are not a well-formed request or response frame.
    Decode(String),
    /// The transport refused to build or hand over the packet or resource.
    Send(String),
    /// The responder answered with one of the LXMF refusal sentinels instead of a body.
    Refused(RefusalCode),
    /// One side does not speak the other's protocol version. `found` is the version the
    /// refusing side saw from the other party (`None` when it saw none it could read) and
    /// `min..=max` is the refusing side's window: from the wire the refusing side is the
    /// peer, so `max` is the newest protocol it speaks; from this node's own pre-flight
    /// gate it is this node, and `found` is what the peer announced.
    UnsupportedVersion {
        found: Option<u16>,
        min: u16,
        max: u16,
    },
    /// The mesh node has been stopped.
    NotRunning,
    /// The node stopped while the request was pending.
    Shutdown,
}

impl RequestError {
    /// `true` when the peer answered `NoAccess`, the one refusal byte every refused rule
    /// shares, so the request was heard and turned away rather than lost. The wire does not
    /// say which rule: the peer's owner lifts a default-closed refusal with `.mesh access trust`
    /// and a block of this instance with `.mesh access unblock`; a refusal after this identity's
    /// key change is lifted the same way as the first, by trusting the new destination.
    pub(crate) fn is_access_refusal(&self) -> bool {
        matches!(self, Self::Refused(RefusalCode::NoAccess))
    }

    /// `true` for the link failures and the silent peer that send a direct attempt to the
    /// propagation node. `LinkDropped` is one: an answer cut off on its way back is a link
    /// failure, and storing the message keeps it from being lost at the price of a copy
    /// the peer may already hold. A wait that ran out on this side or with the answer
    /// still arriving is not.
    pub(crate) fn falls_back_to_store(&self) -> bool {
        matches!(
            self,
            Self::Timeout { .. }
                | Self::RequestIncomplete { .. }
                | Self::LinkActivationTimeout { .. }
                | Self::LinkFailed(_)
                | Self::LinkDropped
                | Self::LinkNotOpened(_)
                | Self::LinkClosed
        )
    }

    /// `true` for a wait that ran out for a reason other than the peer's silence: the link
    /// never came up, this node's own side was slow, the request or an answer was still
    /// in transfer. None of these says anything about the peer's trust, and a retry is the
    /// step.
    pub(crate) fn is_retryable_wait(&self) -> bool {
        matches!(
            self,
            Self::LinkActivationTimeout { .. }
                | Self::LocalTimeout { .. }
                | Self::IdentifyTimeout { .. }
                | Self::ResponseIncomplete { .. }
                | Self::RequestIncomplete { .. }
        )
    }
}

impl fmt::Display for RequestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout { path, after } => write!(
                f,
                "No response to the mesh request {path} within {:.1}s",
                after.as_secs_f64()
            ),
            Self::LinkActivationTimeout {
                after,
                recently_seen,
                retried_to,
                ..
            } => {
                if let Some(who) = retried_to {
                    // Every caller ends this message with its own full stop.
                    return write!(
                        f,
                        "No mesh link to {who} came up within {} s. Far sessions (several hops, a public gateway) can take longer; try once more",
                        after.as_secs_f64().round()
                    );
                }
                write!(
                    f,
                    "No mesh link to that session came up within {:.1}s",
                    after.as_secs_f64()
                )?;
                let hint = left_mesh_hint_when(*recently_seen).trim_end_matches('.');
                if !hint.is_empty() {
                    write!(f, ".{hint}")?;
                }
                Ok(())
            }
            Self::LateLinkUnanswered { after, .. } => write!(
                f,
                "The request went out on a mesh link that came up late, and no answer came within {} s; it may have arrived",
                after.as_secs_f64().round()
            ),
            Self::LocalTimeout { after, .. } => write!(
                f,
                "Your session could not hand the request to its own mesh link within {:.1}s",
                after.as_secs_f64()
            ),
            Self::IdentifyTimeout { after, .. } => write!(
                f,
                "Your session could not prove who it is to that session within {:.1}s",
                after.as_secs_f64()
            ),
            Self::ResponseIncomplete { after, .. } => write!(
                f,
                "That session started to answer, but the answer had not finished arriving within {:.1}s",
                after.as_secs_f64()
            ),
            Self::RequestIncomplete { after, .. } => write!(
                f,
                "The request was too large for one packet, and its upload to that session had not finished within {:.1}s, so it never had all of it to answer",
                after.as_secs_f64()
            ),
            Self::LinkFailed(reason) | Self::LinkNotOpened(reason) => {
                write!(f, "The mesh link failed: {reason}")
            }
            Self::LinkDropped => write!(
                f,
                "The mesh link dropped before the answer finished arriving, so nothing of it was kept"
            ),
            Self::LinkClosed => write!(f, "The mesh link closed before the request completed"),
            Self::Oversize { len, max } => write!(
                f,
                "The mesh request payload is {len} bytes, above the {max}-byte limit"
            ),
            Self::ResponseOversize { max } => write!(
                f,
                "That session's answer is larger than the {max}-byte limit for this request"
            ),
            Self::Decode(reason) => write!(f, "Malformed mesh request frame: {reason}"),
            Self::Send(reason) => write!(f, "The mesh transport could not send: {reason}"),
            Self::Refused(code) => write!(f, "That session refused the request: {code}"),
            Self::UnsupportedVersion { found, min, max } => write!(
                f,
                "Protocol version {} is outside the supported range {min}..={max}",
                describe_version(*found)
            ),
            Self::NotRunning => write!(
                f,
                "This session left the mesh; run `.mesh on` to join again"
            ),
            Self::Shutdown => write!(
                f,
                "This session left the mesh while the request was pending"
            ),
        }
    }
}

impl std::error::Error for RequestError {}

/// The refusal sentinels a Reticulum responder returns as the bare response value instead
/// of a body. They are LXMF's `LXMPeer.ERROR_*` constants (`LXMPeer.py`, lines 24-31;
/// `ERROR_NO_IDENTITY = 0xf0`, `ERROR_NO_ACCESS = 0xf1`): a propagation node returns them
/// from its request handlers (`LXMRouter.py:1428-1429`) and the requesting router compares
/// the response against them before looking for a body (`LXMRouter.py:1508,1514`). On the
/// wire each is a msgpack unsigned integer (`0xcc` + one byte, since all are above 127).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum RefusalCode {
    NoIdentity = 0xf0,
    NoAccess = 0xf1,
    InvalidKey = 0xf3,
    InvalidData = 0xf4,
    InvalidStamp = 0xf5,
    Throttled = 0xf6,
    NotFound = 0xfd,
    Timeout = 0xfe,
}

impl RefusalCode {
    pub(super) const ALL: [RefusalCode; 8] = [
        RefusalCode::NoIdentity,
        RefusalCode::NoAccess,
        RefusalCode::InvalidKey,
        RefusalCode::InvalidData,
        RefusalCode::InvalidStamp,
        RefusalCode::Throttled,
        RefusalCode::NotFound,
        RefusalCode::Timeout,
    ];

    /// `Some` when `value` is an integer equal to one of the codes; any other value,
    /// including other integers, is a body.
    pub(crate) fn from_wire(value: &rmpv::Value) -> Option<Self> {
        let code = value.as_u64()?;
        Self::ALL.into_iter().find(|c| *c as u64 == code)
    }

    pub(crate) fn to_wire(self) -> rmpv::Value {
        rmpv::Value::from(self as u8)
    }

    /// `true` for the two sentinels a responder returns when it declines to serve the
    /// requester at all (`NoIdentity`, `NoAccess`), as opposed to faulting what it sent;
    /// another responder may well take the same request.
    pub(crate) fn declines_the_requester(self) -> bool {
        matches!(self, Self::NoIdentity | Self::NoAccess)
    }
}

/// The next step after a request failed over the link, for the `Direct` arms of the
/// send, knock and access errors. A link that failed, timed out or closed is the peer
/// being out of reach for the moment, so a retry is the step; a frame over the limit
/// wants a smaller message; a reply this Coyote could not read, or a version neither
/// side speaks, names the other Coyote; a transport fault is this build's to report.
/// The callers route most of these elsewhere before wrapping (the link failures to a
/// propagation fallback, `NotRunning` and `Shutdown` to their own arm), so those rows
/// serve only a caller that wraps without the remap.
pub(crate) fn request_remedy(err: &RequestError) -> &'static str {
    match err {
        RequestError::LinkActivationTimeout {
            retried_to: Some(_),
            ..
        } => "`.mesh people list` shows when it was last heard",
        RequestError::LateLinkUnanswered { .. } => {
            "Check for a reply (`.mesh messaging inbox`) before you send it again"
        }
        RequestError::Timeout { .. }
        | RequestError::LinkActivationTimeout { .. }
        | RequestError::LocalTimeout { .. }
        | RequestError::IdentifyTimeout { .. }
        | RequestError::ResponseIncomplete { .. }
        | RequestError::RequestIncomplete { .. }
        | RequestError::LinkFailed(_)
        | RequestError::LinkDropped
        | RequestError::LinkNotOpened(_)
        | RequestError::LinkClosed => {
            "Try again in a minute; `.mesh people list` shows when that session was last heard"
        }
        RequestError::Oversize { .. } => {
            "Shorten the message or send fewer parts so the frame fits the limit, then send it again"
        }
        RequestError::ResponseOversize { .. } => {
            "That session sent more than this request allows; if it repeats, it may run a different Coyote"
        }
        RequestError::Decode(_) => {
            "That session answered in a form this Coyote could not read; it may run a different Coyote"
        }
        RequestError::Send(_) => "Try again; if it repeats, report it",
        RequestError::Refused(code) => refusal_remedy(*code),
        RequestError::UnsupportedVersion { .. } => {
            "One of the two needs upgrading before they can talk; `.mesh people list` names which"
        }
        RequestError::NotRunning | RequestError::Shutdown => "Run `.mesh on`, then try again",
    }
}

/// The next step after a peer refused a request with `code`. A throttled or timed-out
/// peer takes the same request later; a peer that could not read what was sent meets a
/// retry with the same answer; a name it does not know wants checking. The two codes
/// that decline the requester are lifted only on the peer's side; no caller wraps
/// `NoAccess` (the send and access paths turn it into a `RemoteRefusal`, the knock
/// counts it as heard), so that row serves only a code that slipped past.
pub(crate) fn refusal_remedy(code: RefusalCode) -> &'static str {
    match code {
        RefusalCode::Throttled => "Wait a minute and try again",
        RefusalCode::Timeout => "Try again in a minute",
        RefusalCode::NoIdentity | RefusalCode::NoAccess => {
            "That session has not trusted this one; nothing on your side lifts that"
        }
        RefusalCode::InvalidKey | RefusalCode::InvalidData | RefusalCode::InvalidStamp => {
            "That session could not read what was sent, so sending it again meets the same answer; report it"
        }
        RefusalCode::NotFound => "That session has nothing under that name; check it and try again",
    }
}

impl fmt::Display for RefusalCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::NoIdentity => "no identity",
            Self::NoAccess => "no access",
            Self::InvalidKey => "invalid key",
            Self::InvalidData => "invalid data",
            Self::InvalidStamp => "invalid stamp",
            Self::Throttled => "throttled",
            Self::NotFound => "not found",
            Self::Timeout => "timeout",
        };
        write!(f, "{name} (0x{:02x})", *self as u8)
    }
}

/// A peer's `NoAccess` answer to a request this node's own trust gate let through. The
/// peer knows this identity but has not trusted the instance that asked, so the remedy is
/// on its side, and every surface (REPL, hook, tool result) says so with the same words.
/// The display name is the only peer-written text; `new` cleans it, and the fields stay
/// private so nothing else can file a raw one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RemoteRefusal {
    destination: String,
    display_name: Option<String>,
    own_destination: String,
}

impl RemoteRefusal {
    /// `display_name` is how this node names the peer, `<user> / <session>`.
    pub(crate) fn new(
        destination: &str,
        display_name: Option<&str>,
        own_destination: String,
    ) -> Self {
        Self {
            destination: destination.to_string(),
            display_name: display_name.and_then(|name| display_text(name, WHO_MAX_CHARS)),
            own_destination,
        }
    }

    /// The same refusal with the peer named `<user> / <session>`, as `NoAnswer::named`
    /// names it.
    pub(crate) fn named(mut self, display_name: Option<&str>) -> Self {
        self.display_name = display_name.and_then(|name| display_text(name, WHO_MAX_CHARS));
        self
    }

    /// The sentence as the terminal shows it, the peer's name its only peer run.
    pub(crate) fn notice(&self) -> NoticeText {
        name_quoted(&self.to_string(), self.display_name.as_deref())
    }

    /// The sentence without the session's name, for a line that has named it already.
    pub(crate) fn unnamed_text(&self) -> String {
        let full = self.to_string();
        full.strip_prefix(&self.named_peer())
            .map(|rest| rest.trim_start().to_string())
            .unwrap_or(full)
    }

    /// What the model can still do about it, for a tool result's `next_action`. A
    /// default-closed refusal already filed the request as a request to be trusted on the
    /// peer, so nothing here is left to send; a peer that blocked this session, or one
    /// that saw your key change, filed none, and the wire does not say which it was.
    pub(crate) fn next_action(&self) -> String {
        format!(
            "Nothing on your side unblocks it: ask the user of {} to run .mesh access trust session {}; unless they blocked this session or saw your key change, the request already reached them as a request to be trusted (.mesh access requests on their side).",
            self.named_peer(),
            self.own_destination
        )
    }

    fn named_peer(&self) -> String {
        named_peer(&self.destination, self.display_name.as_deref())
    }
}

/// The peer as the sentences name it: `"<user> / <session>" (<dest8>)`, without the
/// hash when the name already ends on it (a session with no name of its own reads
/// `<user> / <dest8>`), or the short hash alone when no name was given.
fn named_peer(destination: &str, display_name: Option<&str>) -> String {
    let dest8 = short(destination);
    match display_name {
        Some(name) => {
            let quoted = format!("\"{}\"", name.replace('"', "'"));
            format!("{quoted}{}", hash_after(name, destination))
        }
        None => dest8.to_string(),
    }
}

/// As a tool result carries it: the `kind` a tool gives any refusal, the sentence, and
/// what the model can still do.
impl Serialize for RemoteRefusal {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut state = serializer.serialize_struct("RemoteRefusal", 3)?;
        state.serialize_field("kind", "refused")?;
        state.serialize_field("message", &self.to_string())?;
        state.serialize_field("next_action", &self.next_action())?;
        state.end()
    }
}

/// The name is quoted and any quote inside it becomes an apostrophe, as `knock_text`
/// does, so peer text cannot close its own quotes and pose as the sentences after it,
/// which are this node's own.
impl fmt::Display for RemoteRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.named_peer())?;
        write!(
            f,
            " refused the request: it has not trusted this session ({own}). Its user can run .mesh access trust session {own} (or .mesh access unblock session {own} if they blocked this session). (You do trust them.)",
            own = self.own_destination
        )
    }
}

/// `sentence` with the first quoted `display_name` in it, as the sentences quote it, kept
/// as a peer run and the rest as this node's own text, so every command in it follows
/// the prefix while the name stays as written.
fn name_quoted(sentence: &str, display_name: Option<&str>) -> NoticeText {
    let Some(name) = display_name.map(|name| name.replace('"', "'")) else {
        return NoticeText::from(sentence);
    };
    match sentence.split_once(&format!("\"{name}\"")) {
        Some((before, after)) => NoticeText::from(format!("{before}\""))
            .peer(name)
            .frame(format!("\"{after}")),
        None => NoticeText::from(sentence),
    }
}

/// A peer that opened the link and then said nothing to a request. A Coyote answers
/// every identity it trusts, even with a refusal, and stays silent to one it does not
/// know or has blocked, so silence after the link came up most likely means the remedy
/// is on the peer's side, as for a `RemoteRefusal`; a lost answer reads the same, which
/// is why the sentence hedges.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NoAnswer {
    destination: String,
    display_name: Option<String>,
    own_destination: String,
}

impl NoAnswer {
    pub(crate) fn new(destination: &str, own_destination: String) -> Self {
        Self {
            destination: destination.to_string(),
            display_name: None,
            own_destination,
        }
    }

    /// The same silence with the peer named `<user> / <session>`, as `RemoteRefusal`
    /// names it.
    pub(crate) fn named(mut self, display_name: Option<&str>) -> Self {
        self.display_name = display_name.and_then(|name| display_text(name, WHO_MAX_CHARS));
        self
    }

    /// The sentence as the terminal shows it, as `RemoteRefusal::notice` builds it.
    pub(crate) fn notice(&self) -> NoticeText {
        name_quoted(&self.to_string(), self.display_name.as_deref())
    }

    /// The sentence without the session's name, for a line that has named it already.
    pub(crate) fn unnamed_text(&self) -> String {
        self.to_string().replacen(
            &format!("no answer from {}:", self.named_peer()),
            "no answer:",
            1,
        )
    }

    fn named_peer(&self) -> String {
        named_peer(&self.destination, self.display_name.as_deref())
    }

    /// What the model can still do about it, for a tool result's `next_action`. A peer
    /// that stays silent filed no knock, so unlike a refusal nothing reached its owner.
    pub(crate) fn next_action(&self) -> String {
        format!(
            "Nothing on your side lifts it: ask the user of {} to run .mesh access trust session {} (or .mesh access unblock session {} if they blocked this session); that session did not answer, so nothing reached them.",
            self.named_peer(),
            self.own_destination,
            self.own_destination
        )
    }
}

/// As a tool result carries it, in the same three fields as a `RemoteRefusal`.
impl Serialize for NoAnswer {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut state = serializer.serialize_struct("NoAnswer", 3)?;
        state.serialize_field("kind", "no_answer")?;
        state.serialize_field("message", &self.to_string())?;
        state.serialize_field("next_action", &self.next_action())?;
        state.end()
    }
}

impl fmt::Display for NoAnswer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "no answer from {}: most likely it has not trusted this session ({own}). Its user can run .mesh access trust session {own} (or .mesh access unblock session {own} if they blocked this session).",
            self.named_peer(),
            own = self.own_destination
        )
    }
}

#[cfg(test)]
mod no_answer_tests {
    use super::*;

    #[test]
    fn no_answer_names_the_peer_and_the_command_its_owner_runs() {
        let peer = "bb".repeat(16);
        let own = "aa".repeat(16);
        let no_answer = NoAnswer::new(&peer, own.clone());

        assert_eq!(
            no_answer.to_string(),
            format!(
                "no answer from bbbbbbbb: most likely it has not trusted this session ({own}). Its user can run .mesh access trust session {own} (or .mesh access unblock session {own} if they blocked this session)."
            )
        );
        let next = no_answer.next_action();
        assert!(next.is_ascii(), "{next}");
        assert!(
            next.contains(&format!(".mesh access trust session {own}")),
            "{next}"
        );
        assert!(!next.contains("knock"), "silence filed no knock: {next}");
    }

    #[test]
    fn a_link_that_never_came_up_says_so_and_shares_the_retry() {
        let err = RequestError::LinkActivationTimeout {
            path: "/message".to_string(),
            after: Duration::from_secs(10),
            recently_seen: false,
            retried_to: None,
        };

        assert_eq!(
            err.to_string(),
            "No mesh link to that session came up within 10.0s"
        );
        assert_eq!(
            request_remedy(&err),
            request_remedy(&RequestError::LinkClosed)
        );
    }

    /// A peer heard within the stale window that no link reaches has likely left: the
    /// message says so between the timeout and the caller's remedy.
    #[test]
    fn a_link_that_never_came_up_to_a_recent_peer_says_it_may_have_left() {
        let err = RequestError::LinkActivationTimeout {
            path: "/status".to_string(),
            after: Duration::from_secs(10),
            recently_seen: true,
            retried_to: None,
        };

        assert_eq!(
            format!("{err}. {}.", request_remedy(&err)),
            "No mesh link to that session came up within 10.0s. It may have left the mesh; a session that crashes or loses its network says nothing. Try again in a minute; `.mesh people list` shows when that session was last heard."
        );
    }

    /// A wait that ran out on this side, or with an answer still arriving, names neither
    /// the request path nor the peer's trust, and shares the retry.
    #[test]
    fn waits_short_of_silence_read_plainly_and_share_the_retry() {
        let after = Duration::from_secs(15);
        let path = "/status".to_string();
        let waits = [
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
            RequestError::RequestIncomplete {
                path: path.clone(),
                after,
            },
        ];
        for err in waits {
            let text = err.to_string();
            assert!(err.is_retryable_wait(), "{err:?}");
            assert!(text.is_ascii(), "{text}");
            assert!(!text.contains(&path), "{text}");
            assert!(!text.contains("trust"), "{text}");
            assert_eq!(
                request_remedy(&err),
                "Try again in a minute; `.mesh people list` shows when that session was last heard"
            );
        }
        assert!(!RequestError::Timeout { path, after }.is_retryable_wait());
    }

    /// A link that failed, before or after the peer answered, reaches the propagation
    /// node; an answer still arriving when the wait ran out does not.
    #[test]
    fn a_failed_link_falls_back_to_store_and_an_answer_still_arriving_does_not() {
        let (path, after) = ("/message".to_string(), Duration::from_secs(15));
        assert!(RequestError::LinkDropped.falls_back_to_store());
        assert!(
            !RequestError::ResponseIncomplete {
                path: path.clone(),
                after
            }
            .falls_back_to_store()
        );
        assert!(RequestError::LinkClosed.falls_back_to_store());
        assert!(RequestError::LinkFailed("reset".to_string()).falls_back_to_store());
        assert!(RequestError::Timeout { path, after }.falls_back_to_store());
    }

    #[test]
    fn a_refusal_and_a_silence_each_carry_their_own_next_action() {
        let peer = "bb".repeat(16);
        let own = "aa".repeat(16);

        assert_eq!(
            RemoteRefusal::new(&peer, Some("Bea"), own.clone()).next_action(),
            format!(
                "Nothing on your side unblocks it: ask the user of \"Bea\" (bbbbbbbb) to run .mesh access trust session {own}; unless they blocked this session or saw your key change, the request already reached them as a request to be trusted (.mesh access requests on their side)."
            )
        );
        assert_eq!(
            RemoteRefusal::new(&peer, None, own.clone()).next_action(),
            format!(
                "Nothing on your side unblocks it: ask the user of bbbbbbbb to run .mesh access trust session {own}; unless they blocked this session or saw your key change, the request already reached them as a request to be trusted (.mesh access requests on their side)."
            )
        );
        assert_eq!(
            NoAnswer::new(&peer, own.clone()).next_action(),
            format!(
                "Nothing on your side lifts it: ask the user of bbbbbbbb to run .mesh access trust session {own} (or .mesh access unblock session {own} if they blocked this session); that session did not answer, so nothing reached them."
            )
        );
        assert_eq!(
            NoAnswer::new(&peer, own.clone())
                .named(Some("Bea"))
                .next_action(),
            format!(
                "Nothing on your side lifts it: ask the user of \"Bea\" (bbbbbbbb) to run .mesh access trust session {own} (or .mesh access unblock session {own} if they blocked this session); that session did not answer, so nothing reached them."
            )
        );
    }

    #[test]
    fn a_refusal_drops_the_name_and_a_silence_keeps_its_no_answer_lead() {
        let peer = "bb".repeat(16);
        let own = "aa".repeat(16);
        let refused = format!(
            "refused the request: it has not trusted this session ({own}). Its user can run .mesh access trust session {own} (or .mesh access unblock session {own} if they blocked this session). (You do trust them.)"
        );
        let silent = format!(
            "no answer: most likely it has not trusted this session ({own}). Its user can run .mesh access trust session {own} (or .mesh access unblock session {own} if they blocked this session)."
        );

        assert_eq!(
            RemoteRefusal::new(&peer, Some("Bea"), own.clone()).unnamed_text(),
            refused
        );
        assert_eq!(
            RemoteRefusal::new(&peer, None, own.clone()).unnamed_text(),
            refused
        );
        assert_eq!(NoAnswer::new(&peer, own.clone()).unnamed_text(), silent);
        assert_eq!(
            NoAnswer::new(&peer, own.clone())
                .named(Some("Bea"))
                .unnamed_text(),
            silent
        );
    }

    #[test]
    fn a_refusal_and_a_silence_serialise_kind_then_message_then_next_action() {
        let peer = "bb".repeat(16);
        let own = "aa".repeat(16);
        let in_order = |kind: &str, message: String, next_action: String| {
            format!(
                "{{\"kind\":\"{kind}\",\"message\":{},\"next_action\":{}}}",
                serde_json::to_string(&message).unwrap(),
                serde_json::to_string(&next_action).unwrap()
            )
        };

        for refusal in [
            RemoteRefusal::new(&peer, Some("Bea"), own.clone()),
            RemoteRefusal::new(&peer, None, own.clone()),
        ] {
            assert_eq!(
                serde_json::to_string(&refusal).unwrap(),
                in_order("refused", refusal.to_string(), refusal.next_action())
            );
        }
        for silence in [
            NoAnswer::new(&peer, own.clone()),
            NoAnswer::new(&peer, own.clone()).named(Some("Bea")),
        ] {
            assert_eq!(
                serde_json::to_string(&silence).unwrap(),
                in_order("no_answer", silence.to_string(), silence.next_action())
            );
        }
    }
}
