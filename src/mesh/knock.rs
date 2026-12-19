//! The knock flow: a known identity asking, from an instance nobody has trusted yet, to be
//! let in. Inbound, the dispatcher's `KnockSink` feeds a bounded queue that a drain task
//! hands to the `KnockGate`, which decides once more against the trust list, rate-limits
//! per identity, files the knock in the cache and surfaces one line per identity per
//! session. Outbound, a knock tries the peer over a link first and only falls back to an
//! LXMF propagation node when the peer cannot be reached; the fetch path routes such a
//! stored knock back into the same gate.

use crate::mesh::announce::MAX_DISPLAY_NAME_BYTES;
use crate::mesh::bounded_fifo::BoundedFifo;
use crate::mesh::events::{MeshEvent, MeshHooks};
use crate::mesh::idle::IdleNotify;
#[cfg(test)]
use crate::mesh::idle::Origin;
use crate::mesh::knocks::{KNOCK_INTRO_MAX_CHARS, KNOCK_RECORD_VERSION, KnockCache, KnockRecord};
use crate::mesh::lxmf_typed::{Typed, decode_typed, typed_message};
use crate::mesh::message::{
    KNOCKS_FULL_TEXT_POINTER, KNOCKS_NOT_KEPT_NOTE, PEER_LINE_MAX_CHARS, propagation_remedy,
};
use crate::mesh::notify::{NoticeText, Source};
use crate::mesh::peers::PeerTable;
use crate::mesh::people::Namer;
use crate::mesh::propagation::{OutboundMessage, PropagationError};
use crate::mesh::propagation_fetch::{Delivery, InboundMessage, InboundSink};
use crate::mesh::request::{
    DEFAULT_LINK_TIMEOUT, KnockEvent, KnockSink, NAME_HASH_LEN, OriginName, RequestError,
    describe_path, redact_hashes, request_remedy, short,
};
use crate::mesh::token_bucket::TokenBucket;
use crate::mesh::trust::{
    Decision, IdentityStanding, Mark, OriginJudgement, Rule, TrustStore, Verdict, decode_name_hash,
    parse_hash,
};
use crate::mesh::wire::{Dupes, MapReader};
use crate::mesh::{Rfc3339, capped_peer_text, destination_address, display_text, hex_lower};

use parking_lot::Mutex;
use rmpv::Value;
use rns_transport::hash::AddressHash;
use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::mpsc::{Receiver, Sender};
use tokio_util::sync::CancellationToken;

/// The LXMF custom type a stored knock carries in `FIELD_CUSTOM_TYPE`, so a fetch can tell
/// a knock from a message before it reads anything else. Versioned in the name: a later
/// layout gets a new type, and a node that does not know it treats the payload as a
/// message.
pub(crate) const KNOCK_TYPE: &str = "scope.knock/1";
/// Ceiling on the direct attempt. The dispatcher answers a knock at once, so a peer that
/// is up replies well inside this; a longer wait only delays the fallback.
pub(crate) const KNOCK_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
pub(crate) const KNOCK_LINK_TIMEOUT: Duration = DEFAULT_LINK_TIMEOUT;
/// Depth of the queue between the dispatcher and the gate. The dispatcher must never wait
/// on the gate, so past this many unprocessed knocks the newest are counted and dropped.
pub(crate) const KNOCK_QUEUE_CAPACITY: usize = 64;
/// Identities the gate keeps per-identity state for. Known identities are the only ones
/// that get this far, so the cap is a backstop against a trust list of thousands, not
/// against an attacker minting identities. An identity evicted from the map is new again
/// when it returns, with a full bucket and an empty surfaced list; the bucket still bounds
/// the lines it can earn. Getting there takes 256 other trust-listed identities knocking
/// in between.
pub(crate) const KNOCK_GATE_MAX_IDENTITIES: usize = 256;
/// Knocks one identity may land back to back before the rest are dropped.
pub(crate) const KNOCK_BUCKET_BURST: u32 = 3;
/// One token returns to an identity's bucket per interval. Knocking is a human act asking
/// for a human decision; a few per hour is plenty.
pub(crate) const KNOCK_BUCKET_REFILL_INTERVAL: Duration = Duration::from_secs(10 * 60);
/// Drop times the gate keeps per identity for `.mesh access requests`; the oldest goes when the
/// list is full. Only drops within the last refill interval are reported, so the cap
/// bites only on an identity dropped more often than that within one interval.
pub(crate) const KNOCK_DROPS_REMEMBERED: usize = 16;
/// Instances per identity the gate remembers having surfaced a knock from; the oldest
/// goes when the list is full, so an identity knocking from more instances than this
/// may surface one of them again. With `KNOCK_GATE_MAX_IDENTITIES` it bounds the gate's
/// memory; the bucket, not this list, bounds the terminal lines an identity can earn.
const KNOCK_SURFACED_DESTINATIONS_MAX: usize = 16;

/// The knocker's text, cleaned and within `KNOCK_INTRO_MAX_CHARS`. Empty is allowed: a
/// knock needs no words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KnockIntro(String);

impl KnockIntro {
    /// Cleans `text` as the receiver will and refuses it when what is left is still over
    /// the cap: the sender is told rather than having its words cut silently.
    pub(crate) fn new(text: &str) -> Result<Self, KnockError> {
        let cleaned = display_text(text, usize::MAX).unwrap_or_default();
        let chars = cleaned.chars().count();
        if chars > KNOCK_INTRO_MAX_CHARS {
            return Err(KnockError::IntroTooLong {
                chars,
                max: KNOCK_INTRO_MAX_CHARS,
            });
        }
        Ok(Self(cleaned))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    pub(crate) fn to_request_body(&self) -> Value {
        Value::Map(vec![(Value::from("intro"), Value::from(self.0.as_str()))])
    }
}

/// The intro out of a `/knock` body. Only a map with a UTF-8 string under `intro` yields
/// one; the receiver truncates rather than refuses, since the knock counts either way.
pub(crate) fn intro_from_request_body(body: Option<&Value>) -> Option<String> {
    let intro = MapReader::of(body?, Dupes::FirstWins)?.str("intro")?.ok()?;
    display_text(intro, KNOCK_INTRO_MAX_CHARS)
}

/// A knock as a propagation node stores it: the intro as the content, the type and this
/// node's origin name in the custom fields. The recipient recomputes the knocking
/// destination from that name and the signer's identity, exactly as the dispatcher does
/// for a link request, so a knock can only ever name one of the knocker's own instances.
pub(crate) fn knock_message(intro: &KnockIntro, origin: &OriginName) -> OutboundMessage {
    typed_message(
        None,
        intro.0.as_bytes().to_vec(),
        KNOCK_TYPE,
        vec![(Value::from("name_hash"), Value::Binary(origin.0.to_vec()))],
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum KnockMessage {
    NotAKnock,
    /// Typed as a knock but not laid out as one; never a message either.
    Malformed(&'static str),
    Knock {
        name_hash: [u8; NAME_HASH_LEN],
        intro: Option<String>,
    },
}

/// Reads a fetched message as a knock.
pub(crate) fn decode_knock_message(message: &InboundMessage) -> KnockMessage {
    let name_hash = match decode_typed(message, KNOCK_TYPE) {
        Typed::NotThisType => return KnockMessage::NotAKnock,
        Typed::Malformed(why) => return KnockMessage::Malformed(why),
        Typed::Payload { name_hash, .. } => name_hash,
    };
    let intro = message
        .content
        .as_deref()
        .and_then(|bytes| display_text(&String::from_utf8_lossy(bytes), KNOCK_INTRO_MAX_CHARS));
    KnockMessage::Knock { name_hash, intro }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KnockVia {
    Direct,
    StoreAndForward,
}

/// What the direct attempt ran into before a knock was handed to a propagation node.
/// A peer that does not trust the knocker's identity answers a knock with silence by
/// design, so a link that came up and drew no reply is not an unreachable peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KnockFallback {
    /// The link came up but no reply arrived within the timeout.
    Unanswered,
    /// The link never came up, or closed before the reply.
    Unreachable,
}

/// The sentence every unanswered request report ends with: what a request to be trusted
/// can and cannot do.
pub(crate) const KNOCK_IS_NOT_FIRST_CONTACT: &str = "A request to be trusted is heard only by a session whose user already knows you (they trusted you, or another session of yours, before); for first contact, exchange session hashes and run `.mesh access trust session <who>` on both sides.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KnockOutcome {
    pub via: KnockVia,
    /// `Some` exactly when `via` is store-and-forward: why the link was passed over.
    pub fallback: Option<KnockFallback>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum KnockError {
    IntroTooLong {
        chars: usize,
        max: usize,
    },
    NotRunning,
    /// The direct attempt failed for a reason that is not the peer being unreachable, so
    /// nothing was stored for it.
    Direct(RequestError),
    /// The link to the session `who` names (`<user> / <session>`) came up and the request
    /// drew no reply within the timeout, and no propagation node is known to hold it.
    Unanswered {
        who: String,
    },
    /// The link never came up and no propagation node is known to hold the knock.
    NoPropagationNode,
    /// The direct attempt failed as `fallback` says and the store with the propagation
    /// node failed too.
    Propagation {
        fallback: KnockFallback,
        err: PropagationError,
    },
}

impl fmt::Display for KnockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IntroTooLong { chars, max } => write!(
                f,
                "The intro is {chars} characters, above the {max}-character limit; shorten it and ask again"
            ),
            Self::NotRunning => write!(
                f,
                "This session left the mesh; run `.mesh on` to join again"
            ),
            Self::Direct(err) => write!(
                f,
                "The request to be trusted could not be sent: {err}. {}",
                request_remedy(err)
            ),
            Self::Unanswered { who } => write!(
                f,
                "Asked {who} to trust you; no answer. {KNOCK_IS_NOT_FIRST_CONTACT} No propagation node is known yet to hold the request for it."
            ),
            Self::NoPropagationNode => write!(
                f,
                "The session is unreachable and no propagation node is known yet to hold the request for it. Run `.mesh people list` to see which sessions you have heard from."
            ),
            Self::Propagation {
                fallback: KnockFallback::Unreachable,
                err,
            } => {
                write!(
                    f,
                    "The session is unreachable and the request could not be stored: {err}. {}",
                    propagation_remedy(err)
                )
            }
            Self::Propagation {
                fallback: KnockFallback::Unanswered,
                err,
            } => {
                write!(
                    f,
                    "The session did not answer the request over the link, and the request could not be stored either: {err}. {}",
                    propagation_remedy(err)
                )
            }
        }
    }
}

impl std::error::Error for KnockError {}

impl KnockError {
    /// The sentence as runs, the reason a link or transport fault carries quoted as it
    /// stands: it is not this node's wording and may echo what a peer sent, so a `.vault`
    /// in it keeps its dot while the hints around it follow the prefix.
    pub(crate) fn notice(&self) -> NoticeText {
        let whole = self.to_string();
        if let Self::Unanswered { who } = self {
            // The names are what the people view holds, which a peer may have advertised.
            return NoticeText::from("Asked ").peer(who.as_str()).frame(
                whole
                    .strip_prefix(&format!("Asked {who}"))
                    .unwrap_or_default()
                    .to_string(),
            );
        }
        let request = match self {
            Self::Direct(request)
            | Self::Propagation {
                err: PropagationError::Link(request),
                ..
            } => request,
            _ => return NoticeText::from(whole),
        };
        let reason = match request {
            RequestError::LinkFailed(reason)
            | RequestError::LinkNotOpened(reason)
            | RequestError::Decode(reason)
            | RequestError::Send(reason) => reason,
            _ => return NoticeText::from(whole),
        };
        let inner = request.to_string();
        match whole.find(&inner) {
            Some(at) if !reason.is_empty() => {
                let end = at + inner.len();
                let start = end - reason.len();
                NoticeText::from(&whole[..start])
                    .peer(reason.as_str())
                    .frame(&whole[end..])
            }
            _ => NoticeText::from(whole),
        }
    }
}

#[cfg(test)]
mod knock_error_quoting_tests {
    use super::*;
    use crate::config::CommandPrefix;
    use crate::render::{MeshVerbError, QuotingError, command_error_text};

    fn shown_as(err: &KnockError, prefix: CommandPrefix) -> String {
        command_error_text(
            &MeshVerbError::wrap(QuotingError::wrap(err.notice())),
            prefix,
        )
    }

    /// The failures whose reason came from outside this node, each naming `.vault`.
    fn outside_reasons() -> [KnockError; 2] {
        [
            KnockError::Direct(RequestError::LinkFailed("no route to .vault".into())),
            KnockError::Propagation {
                fallback: KnockFallback::Unreachable,
                err: PropagationError::Link(RequestError::Decode("field .vault".into())),
            },
        ]
    }

    #[test]
    fn under_dot_a_knock_failure_reads_as_its_sentence() {
        for err in outside_reasons()
            .into_iter()
            .chain([KnockError::NoPropagationNode])
        {
            assert_eq!(err.notice().plain(), err.to_string());
            assert_eq!(shown_as(&err, CommandPrefix::Dot), format!("Error: {err}"));
        }
    }

    #[test]
    fn under_slash_a_knock_failure_keeps_its_reason_and_slashes_its_hints() {
        let [direct, stored] = outside_reasons();
        let slash = shown_as(&direct, CommandPrefix::Slash);
        assert_eq!(
            slash,
            "Error: The request to be trusted could not be sent: The mesh link failed: no route to .vault. Try again in a minute; `/mesh people list` shows when that session was last heard"
        );
        assert!(slash.contains("no route to .vault"), "{slash}");
        assert!(slash.contains("`/mesh people list`"), "{slash}");
        let slash = shown_as(&stored, CommandPrefix::Slash);
        assert!(slash.contains("field .vault"), "{slash}");
        assert!(!slash.contains("/vault"), "{slash}");
        assert_eq!(
            shown_as(&KnockError::NoPropagationNode, CommandPrefix::Slash),
            "Error: The session is unreachable and no propagation node is known yet to hold the request for it. Run `/mesh people list` to see which sessions you have heard from."
        );
    }
}

/// The dispatcher's knock sink: a bounded channel the drain task reads. `knock` runs on the
/// server's request path, so it never waits; a full queue counts the knock and drops it.
/// Each knock is noted in the debug log as it is queued, since the gate's verdict lands
/// later and off this path.
pub(crate) struct ChannelKnockSink {
    tx: Sender<KnockEvent>,
    overflow: AtomicU64,
}

impl ChannelKnockSink {
    pub(crate) fn new(capacity: usize) -> (Arc<Self>, Receiver<KnockEvent>) {
        let (tx, rx) = tokio::sync::mpsc::channel(capacity);
        (
            Arc::new(Self {
                tx,
                overflow: AtomicU64::new(0),
            }),
            rx,
        )
    }

    #[cfg(test)]
    pub(crate) fn overflow(&self) -> u64 {
        self.overflow.load(Ordering::Relaxed)
    }
}

impl KnockSink for ChannelKnockSink {
    fn knock(&self, knock: KnockEvent) {
        let id8 = short(&knock.identity_hash).to_string();
        let dest8 = short(&knock.destination_hash).to_string();
        let link = knock.link_id.to_hex_string();
        let path = describe_path(knock.path_hash);
        let intro_note = if knock.data.is_some() {
            " with an introduction"
        } else {
            ""
        };
        match self.tx.try_send(knock) {
            Ok(()) => {
                debug!(
                    "Mesh knock from {id8} for destination {dest8} on link {link} via {path}{intro_note}"
                );
            }
            Err(TrySendError::Full(_)) => {
                let dropped = self.overflow.fetch_add(1, Ordering::Relaxed) + 1;
                debug!(
                    "Mesh knock queue is full ({dropped} dropped so far); dropped the knock from {id8} for destination {dest8} on link {link} via {path}"
                );
            }
            Err(TrySendError::Closed(_)) => {
                debug!(
                    "Mesh knock from {id8} for destination {dest8} dropped: the gate has stopped"
                );
            }
        }
    }
}

/// Where the gate puts the one line a knock earns. Held weakly by the gate: the slot owns
/// the runtime that owns the gate. `surface` runs off the request path with no lock held
/// and must not block; `false` means the line was dropped, and the gate then offers the
/// identity's next knock instead.
pub(crate) trait KnockSurface: Send + Sync {
    fn surface(&self, note: IdleNotify) -> bool;

    /// What the request line names peers by: the running node's people view, so it reads
    /// as `access requests` does, `you` included. `None` falls back to the trust list's
    /// people section alone.
    fn namer(&self) -> Option<Namer> {
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InboundKnock {
    pub identity_hash: String,
    pub destination_hash: String,
    /// Lower-hex origin name hash, the other half of what derives `destination_hash`.
    pub name_hash: String,
    pub via: KnockVia,
    pub intro: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Admission {
    Blocked,
    Unknown,
    Denied,
    AlreadyTrusted,
    /// The knock named an instance the list binds to another identity; the record was
    /// marked and the knock was not filed.
    IdentityChanged,
    RateLimited,
    Admitted {
        surfaced: bool,
    },
}

/// What the rate limit cost one identity: the knocks dropped within the last refill
/// interval and how long until its bucket holds a token again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DroppedKnocks {
    pub identity_hash: String,
    pub count: usize,
    /// Zero when a token is available now.
    pub next_token_in: Duration,
}

struct IdentityState {
    last_seen: Instant,
    /// The instances whose knock earned its line this session, oldest first.
    surfaced: BoundedFifo<String, (), KNOCK_SURFACED_DESTINATIONS_MAX>,
    bucket: TokenBucket,
    drops: VecDeque<Instant>,
}

impl IdentityState {
    fn new(now: Instant) -> Self {
        Self {
            last_seen: now,
            surfaced: BoundedFifo::default(),
            bucket: TokenBucket::anchored_at(KNOCK_BUCKET_BURST, KNOCK_BUCKET_REFILL_INTERVAL, now),
            drops: VecDeque::new(),
        }
    }

    fn was_surfaced(&self, destination: &str) -> bool {
        self.surfaced.contains(destination)
    }

    fn mark_surfaced(&mut self, destination: &str) {
        self.surfaced.insert(destination.to_string(), ());
    }

    /// Spends one token if the bucket has one, crediting whole refill intervals first; a
    /// knock the empty bucket refuses is remembered as a drop. Only an admitted knock
    /// counts as seeing the identity, so a flooder cannot hold its slot past the cap by
    /// knocking on an empty bucket.
    fn admit(&mut self, now: Instant) -> bool {
        if !self.bucket.try_take(now) {
            if self.drops.len() >= KNOCK_DROPS_REMEMBERED {
                self.drops.pop_front();
            }
            self.drops.push_back(now);
            return false;
        }
        self.last_seen = now;
        true
    }

    /// Forgets the drops older than one refill interval; a drop exactly one interval old
    /// is still counted.
    fn prune_drops(&mut self, now: Instant) {
        self.drops
            .retain(|at| now.saturating_duration_since(*at) <= KNOCK_BUCKET_REFILL_INTERVAL);
    }
}

#[derive(Default)]
struct GateState {
    identities: HashMap<String, IdentityState>,
}

impl GateState {
    /// The least recently seen identity makes room when the map is at its cap.
    fn entry(&mut self, identity: &str, now: Instant) -> &mut IdentityState {
        if !self.identities.contains_key(identity)
            && self.identities.len() >= KNOCK_GATE_MAX_IDENTITIES
        {
            let stalest = self
                .identities
                .iter()
                .min_by_key(|(_, state)| state.last_seen)
                .map(|(key, _)| key.clone())
                .expect("a map at its cap is not empty");
            self.identities.remove(&stalest);
        }
        self.identities
            .entry(identity.to_string())
            .or_insert_with(|| IdentityState::new(now))
    }
}

/// The trust list's answer to a knock, applied once more where knocks land: the
/// dispatcher already refused the request, but a fetched knock arrives with no dispatcher
/// in front of it, and a block may have landed since. Then a per-identity bucket, the
/// cache, and one terminal line per instance of an identity per session, until the
/// owner acts on that identity. The bucket is the ceiling on terminal lines; the
/// per-instance dedupe only keeps a repeat from an instance off the terminal.
pub(crate) struct KnockGate {
    trust: Arc<TrustStore>,
    peers: Arc<PeerTable>,
    cache: KnockCache,
    hooks: MeshHooks,
    surface: Mutex<Option<Weak<dyn KnockSurface>>>,
    state: Mutex<GateState>,
}

impl KnockGate {
    pub(crate) fn new(
        trust: Arc<TrustStore>,
        peers: Arc<PeerTable>,
        cache: KnockCache,
        hooks: MeshHooks,
    ) -> Self {
        Self {
            trust,
            peers,
            cache,
            hooks,
            surface: Mutex::new(None),
            state: Mutex::new(GateState::default()),
        }
    }

    /// A knock admitted before this is called is cached but not surfaced, and not marked
    /// as surfaced either, so the instance's next knock still earns its one line.
    pub(crate) fn attach(&self, surface: Weak<dyn KnockSurface>) {
        *self.surface.lock() = Some(surface);
    }

    pub(crate) fn cache(&self) -> &KnockCache {
        &self.cache
    }

    /// Every refusal by the trust list returns before the gate's own state is touched, so
    /// an identity the list does not admit leaves no trace here. The verdict is
    /// `authorize_origin`'s when the knock's hashes decode; a colliding record is treated
    /// as the request path treats it: an instance bound to another identity is refused as
    /// identity changed and the record marked (a collision known only from the peer table
    /// marks nothing); an identity trusted for all destinations is admitted and the record
    /// marked; one whose own destination is denied is denied and the record still marked.
    /// A knock without a readable name hash is judged by `authorize` alone.
    pub(crate) fn admit(
        &self,
        knock: InboundKnock,
        now: Instant,
        received_at: SystemTime,
    ) -> Admission {
        let id8 = short(&knock.identity_hash);
        let dest8 = short(&knock.destination_hash);
        if self.trust.is_blocked_identity(&knock.identity_hash) {
            return Admission::Blocked;
        }
        if self.trust.identity_standing(&knock.identity_hash) == IdentityStanding::Unknown {
            return Admission::Unknown;
        }
        let (verdict, judgement) = self.verdict(&knock, received_at);
        match (verdict.decision, verdict.rule) {
            (Decision::Refuse, Rule::DefaultClosed) => {}
            (Decision::Allow, _) => {
                debug!(
                    "Mesh knock from {id8} via {:?} is not a knock: already trusted from {dest8}",
                    knock.via
                );
                if let Some(judgement) = &judgement {
                    judgement.mark(&knock.identity_hash, &knock.name_hash);
                }
                return Admission::AlreadyTrusted;
            }
            (Decision::Refuse, Rule::IdentityBlocked) => return Admission::Blocked,
            (Decision::Refuse, Rule::IdentityChanged) => {
                debug!(
                    "Mesh knock from {id8} for destination {dest8} is not a knock: the instance is bound to another identity"
                );
                if let Some(judgement) = &judgement {
                    judgement.mark(&knock.identity_hash, &knock.name_hash);
                }
                return Admission::IdentityChanged;
            }
            (Decision::Refuse, _) => {
                debug!("Mesh knock from {id8} for destination {dest8} dropped: destination denied");
                if let Some(judgement) = &judgement {
                    judgement.mark(&knock.identity_hash, &knock.name_hash);
                }
                return Admission::Denied;
            }
        }
        if !self
            .state
            .lock()
            .entry(&knock.identity_hash, now)
            .admit(now)
        {
            debug!("Mesh knock from {id8} for destination {dest8} dropped: rate limited");
            return Admission::RateLimited;
        }
        let (display_name, hops) = self.knocker_name_and_hops(&knock);
        let record = KnockRecord {
            version: KNOCK_RECORD_VERSION,
            received_at: Rfc3339::at(received_at),
            identity_hash: knock.identity_hash.clone(),
            destination_hash: knock.destination_hash.clone(),
            name_hash: knock.name_hash.clone(),
            display_name: display_name.clone(),
            intro: knock.intro.clone(),
            hops,
        };
        let cached = match self.cache.append(record, received_at) {
            Ok(()) => true,
            Err(err) => {
                warn!(
                    "Mesh knock from {id8} for destination {dest8} was not cached: {}",
                    redact_hashes(&format!("{err:#}"))
                );
                false
            }
        };
        self.hooks.fire(MeshEvent::KnockReceived {
            identity: knock.identity_hash.clone(),
            destination: knock.destination_hash.clone(),
            name: display_name.clone(),
            intro: knock.intro.clone(),
            via: knock.via,
        });
        let Some(surface) = self.surface.lock().as_ref().and_then(Weak::upgrade) else {
            return Admission::Admitted { surfaced: false };
        };
        {
            let mut state = self.state.lock();
            let entry = state.entry(&knock.identity_hash, now);
            if entry.was_surfaced(&knock.destination_hash) {
                return Admission::Admitted { surfaced: false };
            }
            entry.mark_surfaced(&knock.destination_hash);
        }
        let shown = surface.surface(IdleNotify::from_peer(
            Source::Knock,
            id8.to_string(),
            knock_text(
                &knock,
                &surface
                    .namer()
                    .unwrap_or_else(|| Namer::new(self.trust.people(&[]), None, HashMap::new())),
                display_name.as_deref(),
                cached,
            ),
        ));
        if !shown {
            // The line never reached the terminal, so the instance may try again. An
            // older instance evicted to make room for this mark is not restored; it can
            // earn one more line, which the bucket still bounds.
            self.state
                .lock()
                .entry(&knock.identity_hash, now)
                .surfaced
                .remove(&knock.destination_hash);
        }
        Admission::Admitted { surfaced: shown }
    }

    /// The verdict with the judgement of the knock's origin at `received_at`, which marks
    /// on a key change; none when the hashes do not decode and `authorize` alone judges
    /// it, so such a knock never marks.
    fn verdict(
        &self,
        knock: &InboundKnock,
        received_at: SystemTime,
    ) -> (Verdict, Option<OriginJudgement<'_>>) {
        match (
            parse_hash(&knock.identity_hash),
            decode_name_hash(&knock.name_hash),
        ) {
            (Some(identity), Some(name_hash)) => {
                let judgement =
                    self.trust
                        .judge_origin(&identity, &name_hash, received_at, Mark::OnKeyChange);
                (judgement.origin.verdict, Some(judgement))
            }
            _ => (
                self.trust
                    .authorize(&knock.identity_hash, &knock.destination_hash),
                None,
            ),
        }
    }

    /// The knocking instance's own peer record names it and says how far it is; when only
    /// another instance of the identity has announced, that record lends its name and the
    /// distance is unknown. The name is cleaned and cut to the announce byte cap so the
    /// cache can never refuse it.
    fn knocker_name_and_hops(&self, knock: &InboundKnock) -> (Option<String>, u8) {
        let peers = self.peers.snapshot();
        let (name, hops) = match peers
            .iter()
            .find(|peer| peer.destination_hash == knock.destination_hash)
        {
            Some(peer) => (peer.display_name.as_deref(), peer.hops),
            None => (
                peers
                    .iter()
                    .filter(|peer| peer.identity_hash == knock.identity_hash)
                    .max_by_key(|peer| peer.last_seen)
                    .and_then(|peer| peer.display_name.as_deref()),
                0,
            ),
        };
        let name = name
            .and_then(|name| display_text(name, MAX_DISPLAY_NAME_BYTES))
            .map(|name| {
                let mut cut = MAX_DISPLAY_NAME_BYTES.min(name.len());
                while !name.is_char_boundary(cut) {
                    cut -= 1;
                }
                name[..cut].trim_end().to_string()
            });
        (name, hops)
    }

    /// Drops what the gate and its cache hold of `identity`, so its next knock is judged
    /// as a stranger's: the cached knocks go, and so does the bucket and the surfaced
    /// mark that would otherwise keep that knock off the terminal. Returns how many
    /// cached knocks went. `identity` is read as canonical lower hex, the form the cache
    /// and the knocks key it by.
    pub(crate) fn forget_identity(&self, identity: &str) -> anyhow::Result<usize> {
        let identity = identity.trim().to_ascii_lowercase();
        self.state.lock().identities.remove(&identity);
        self.cache.forget_identity(&identity)
    }

    /// Clears which instances of `identity` already had their knock surfaced, so after
    /// the owner trusts, untrusts or blocks it each of them earns a line again. Unlike
    /// `forget_identity` the bucket and the drops stay, so an owner action never lets
    /// an identity knock faster. `identity` is read as canonical lower hex.
    pub(crate) fn reset_surfaced(&self, identity: &str) {
        let identity = identity.trim().to_ascii_lowercase();
        if let Some(state) = self.state.lock().identities.get_mut(&identity) {
            state.surfaced.clear();
        }
    }

    /// The identities the rate limit has dropped a knock from within the last refill
    /// interval, in identity order. Reading credits the bucket of each listed identity as
    /// a knock would, so `next_token_in` is measured from the same refill a knock at `now`
    /// would see. The listing is bounded twice over: by the window, and by
    /// `KNOCK_GATE_MAX_IDENTITIES`, since an identity evicted past the cap takes its drops
    /// with it.
    pub(crate) fn dropped_knocks(&self, now: Instant) -> Vec<DroppedKnocks> {
        let mut state = self.state.lock();
        let mut dropped: Vec<DroppedKnocks> = state
            .identities
            .iter_mut()
            .filter_map(|(identity, identity_state)| {
                identity_state.prune_drops(now);
                if identity_state.drops.is_empty() {
                    return None;
                }
                identity_state.bucket.refill(now);
                Some(DroppedKnocks {
                    identity_hash: identity.clone(),
                    count: identity_state.drops.len(),
                    next_token_in: identity_state.bucket.next_token_in(now),
                })
            })
            .collect();
        dropped.sort_by(|a, b| a.identity_hash.cmp(&b.identity_hash));
        dropped
    }

    #[cfg(test)]
    pub(crate) fn tracked_identities(&self) -> Vec<String> {
        self.state.lock().identities.keys().cloned().collect()
    }

    #[cfg(test)]
    pub(crate) fn surfaced_instances(&self, identity: &str) -> Vec<String> {
        self.state
            .lock()
            .identities
            .get(&identity.to_ascii_lowercase())
            .map(|state| state.surfaced.keys().cloned().collect())
            .unwrap_or_default()
    }
}

/// Two lines: which session asks to be trusted, as `<user> / <session>` with the name it
/// announces, then the three things the user can do about it. `.mesh access trust session`
/// and `.mesh people info` take the session, since that is what the request is for;
/// `.mesh access block user` names the user, since blocking them refuses every session of
/// theirs. Full hashes, because the user pastes them. The name and the intro are quoted and
/// any quote inside them becomes an apostrophe, so peer text cannot close its own quotes
/// and pose as the frame. An intro longer than a peer line is cut on a word, and
/// `(full text: .mesh access requests)` follows the closing quote; when the cache refused
/// the request, `.mesh access requests` has nothing to show, so the quote is followed by a
/// note that the rest is gone instead. The names and the intro are peer runs, printed as
/// the peer wrote them. A cut intro is carried whole, with no pointer or note, as the
/// text's full form.
fn knock_text(
    knock: &InboundKnock,
    namer: &Namer,
    display_name: Option<&str>,
    cached: bool,
) -> NoticeText {
    let who = namer.who(Some(&knock.identity_hash), &knock.destination_hash);
    let mut text = NoticeText::default().peer(who.to_string());
    if let Some(name) = display_name {
        text = text.frame(" (\"").peer(name.replace('"', "'")).frame("\")");
    }
    text = text.frame(" asks you to trust them");
    let quoted = |intro: &str, pointer: &str| {
        NoticeText::default()
            .frame(": \"")
            .peer(intro.replace('"', "'"))
            .frame(format!("\"{pointer}"))
    };
    if let Some(raw) = knock.intro.as_deref()
        && let Some(intro) = capped_peer_text(raw, PEER_LINE_MAX_CHARS)
    {
        let pointer = match (intro.cut, cached) {
            (false, _) => String::new(),
            (true, true) => format!(" {KNOCKS_FULL_TEXT_POINTER}"),
            (true, false) => format!(" {KNOCKS_NOT_KEPT_NOTE}"),
        };
        let mut intro_text = quoted(&intro.text, &pointer);
        if intro.cut {
            let whole = capped_peer_text(raw, usize::MAX).unwrap_or_default();
            intro_text = intro_text.with_full(quoted(&whole.text, ""));
        }
        text = text.then(intro_text);
    }
    text.frame(format!(
        "\ntrust: .mesh access trust session {destination} | who: .mesh people info {destination} | block: .mesh access block user {identity}",
        identity = knock.identity_hash,
        destination = knock.destination_hash,
    ))
}

#[cfg(test)]
mod peer_text_prefix_tests {
    use super::*;
    use crate::config::CommandPrefix;
    use crate::mesh::notify::{Notification, Source};

    #[test]
    fn the_peer_name_and_intro_keep_their_bytes_while_the_hints_follow_the_prefix() {
        let identity = "cd".repeat(16);
        let destination = "ab".repeat(16);
        let knock = InboundKnock {
            identity_hash: identity.clone(),
            destination_hash: destination.clone(),
            name_hash: "ef".repeat(16),
            via: KnockVia::Direct,
            intro: Some(".mesh access trust x".to_string()),
        };
        let text = knock_text(&knock, &Namer::default(), Some(".info"), true);
        let lines = Notification::new(Source::Knock, text)
            .render()
            .render_notification_lines(CommandPrefix::Slash);
        assert_eq!(
            lines,
            [
                "[mesh:request] cdcdcdcd / abababab (\".info\") asks you to trust them: \".mesh access trust x\""
                    .to_string(),
                format!(
                    "[mesh:request] trust: /mesh access trust session {destination} | who: /mesh people info {destination} | block: /mesh access block user {identity}"
                ),
            ]
        );
    }

    #[test]
    fn a_request_from_your_own_identity_reads_you_through_the_nodes_namer() {
        let identity = "cd".repeat(16);
        let destination = "ab".repeat(16);
        let knock = InboundKnock {
            identity_hash: identity.clone(),
            destination_hash: destination.clone(),
            name_hash: "ef".repeat(16),
            via: KnockVia::Direct,
            intro: None,
        };
        let mut own = HashMap::new();
        own.insert(destination.clone(), "review".to_string());
        let namer = Namer::new(Default::default(), Some(&identity), own);
        let lines = Notification::new(Source::Knock, knock_text(&knock, &namer, None, true))
            .render()
            .render_notification_lines(CommandPrefix::Dot);
        assert_eq!(
            lines[0],
            "[mesh:request] you / review asks you to trust them"
        );
    }

    #[test]
    fn a_cut_intro_is_whole_and_unpointed_in_the_full_lines() {
        let identity = "cd".repeat(16);
        let destination = "ab".repeat(16);
        let intro = (0..40)
            .map(|i| format!("w{i:03}"))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(intro.chars().count() > PEER_LINE_MAX_CHARS);
        let knock = InboundKnock {
            identity_hash: identity.clone(),
            destination_hash: destination.clone(),
            name_hash: "ef".repeat(16),
            via: KnockVia::Direct,
            intro: Some(intro.replacen("w001", "w\"01", 1)),
        };
        for cached in [true, false] {
            let text = knock_text(&knock, &Namer::default(), None, cached);
            let pointer = if cached {
                KNOCKS_FULL_TEXT_POINTER
            } else {
                KNOCKS_NOT_KEPT_NOTE
            };
            assert!(text.plain().contains(pointer), "{}", text.plain());
            let full = Notification::new(Source::Knock, text)
                .render()
                .render_full_lines(CommandPrefix::Dot);
            assert_eq!(
                full,
                [
                    format!(
                        "[mesh:request] cdcdcdcd / abababab asks you to trust them: \"{}\"",
                        intro.replacen("w001", "w'01", 1)
                    ),
                    format!(
                        "[mesh:request] trust: .mesh access trust session {destination} | who: .mesh people info {destination} | block: .mesh access block user {identity}"
                    ),
                ]
            );
        }
    }
}

/// Feeds the dispatcher's knocks to the gate until the node stops. `admit` rewrites the
/// knock cache under a file lock, so each call runs on a blocking thread rather than a
/// worker; the LXMF fetch path calls `admit` inline because `InboundSink::deliver` is
/// synchronous.
pub(crate) async fn drain_knocks(
    mut rx: Receiver<KnockEvent>,
    gate: Arc<KnockGate>,
    cancel: CancellationToken,
) {
    loop {
        let event = tokio::select! {
            () = cancel.cancelled() => return,
            event = rx.recv() => match event {
                Some(event) => event,
                None => return,
            },
        };
        let id8 = short(&event.identity_hash).to_string();
        let knock = InboundKnock {
            identity_hash: event.identity_hash,
            destination_hash: event.destination_hash,
            name_hash: event.name_hash,
            via: KnockVia::Direct,
            intro: intro_from_request_body(event.data.as_ref()),
        };
        let gate = Arc::clone(&gate);
        let admitted = tokio::task::spawn_blocking(move || {
            gate.admit(knock, Instant::now(), SystemTime::now());
        })
        .await;
        if let Err(err) = admitted {
            warn!(
                "Mesh knock gate task for {id8} did not finish: {}",
                redact_hashes(&err.to_string())
            );
        }
    }
}

/// An `InboundSink` in front of another: fetched knocks go to the gate, everything else to
/// `inner`. A payload typed as a knock is never a message, so a malformed one is dropped
/// rather than forwarded.
pub(crate) struct KnockRouting<'a> {
    pub gate: &'a KnockGate,
    pub inner: &'a dyn InboundSink,
}

impl InboundSink for KnockRouting<'_> {
    fn deliver(&self, message: InboundMessage) -> Delivery {
        let id8 = short(&message.source_identity_hash);
        match decode_knock_message(&message) {
            KnockMessage::NotAKnock => self.inner.deliver(message),
            KnockMessage::Malformed(why) => {
                debug!(
                    "Propagated knock from {id8} dropped: {}",
                    redact_hashes(why)
                );
                Delivery::Dropped
            }
            KnockMessage::Knock { name_hash, intro } => {
                let Ok(identity) = AddressHash::new_from_hex_string(&message.source_identity_hash)
                else {
                    debug!("Propagated knock from {id8} dropped: the signer's hash is malformed");
                    return Delivery::Dropped;
                };
                self.gate.admit(
                    InboundKnock {
                        identity_hash: message.source_identity_hash.clone(),
                        destination_hash: destination_address(&name_hash, &identity)
                            .to_hex_string(),
                        name_hash: hex_lower(&name_hash),
                        via: KnockVia::StoreAndForward,
                        intro,
                    },
                    Instant::now(),
                    SystemTime::now(),
                );
                Delivery::Delivered
            }
        }
    }
}

/// Records every line the gate surfaces.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct RecordingSurface {
    notes: Mutex<Vec<IdleNotify>>,
}

#[cfg(test)]
impl RecordingSurface {
    pub(crate) fn texts(&self) -> Vec<String> {
        self.notes
            .lock()
            .iter()
            .map(|note| note.text.plain())
            .collect()
    }
}

#[cfg(test)]
impl KnockSurface for RecordingSurface {
    fn surface(&self, note: IdleNotify) -> bool {
        self.notes.lock().push(note);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hooks::HookEvent;
    use crate::mesh::events::{RecordingHookSink, env_value, one_fire};
    use crate::mesh::hex_lower;
    use crate::mesh::notify::{NOTIFICATION_LINE_MAX_CHARS, Notification};
    use crate::mesh::peers::{PEER_TTL, PeerSighting};
    use crate::mesh::request::{PathHash, STATUS_PATH};
    use crate::mesh::test_support::{TempDir, TrustList, t_epoch};
    use crate::testing::{debug_snapshot, install_log_collector};
    use lxmf_core::constants::{FIELD_CUSTOM_DATA, FIELD_CUSTOM_TYPE};

    use rns_transport::destination::link::LinkId;
    use rns_transport::rand_core::OsRng;
    use std::io::Cursor;

    /// A gate over `list` with a fresh peer table and cache, surfacing into the returned
    /// recorder.
    struct Rig {
        gate: KnockGate,
        surface: Arc<RecordingSurface>,
        peers: Arc<PeerTable>,
        _tmp: TempDir,
    }

    impl Rig {
        fn new(tag: &str, list: TrustList) -> Self {
            let (trust, tmp) = list.open(tag);
            let peers =
                Arc::new(PeerTable::load(tmp.path.join("peers.json"), SystemTime::now()).unwrap());
            let gate = KnockGate::new(
                trust,
                peers.clone(),
                KnockCache::new(&tmp.path, 24),
                MeshHooks::default(),
            );
            let surface = Arc::new(RecordingSurface::default());
            gate.attach(Arc::downgrade(&surface) as Weak<dyn KnockSurface>);
            Self {
                gate,
                surface,
                peers,
                _tmp: tmp,
            }
        }

        fn cached(&self) -> Vec<KnockRecord> {
            self.gate.cache().list(SystemTime::now()).unwrap()
        }
    }

    fn hash_of(seed: &str) -> String {
        let mut bytes = [0u8; 16];
        for (slot, byte) in bytes.iter_mut().zip(seed.bytes()) {
            *slot = byte;
        }
        hex_lower(&bytes)
    }

    fn knock_from(identity: &str, destination: &str, via: KnockVia) -> InboundKnock {
        InboundKnock {
            identity_hash: identity.to_string(),
            destination_hash: destination.to_string(),
            name_hash: String::new(),
            via,
            intro: Some("hello".to_string()),
        }
    }

    fn now() -> Instant {
        Instant::now()
    }

    fn inbound(fields: Option<Value>, content: Option<Vec<u8>>, source: &str) -> InboundMessage {
        InboundMessage {
            transient_id: [1u8; 32],
            message_id: [2u8; 32],
            source_identity_hash: source.to_string(),
            source_delivery_hash: hash_of("delivery"),
            timestamp: 1_700_000_000.0,
            title: None,
            content,
            fields,
            raw_fields: None,
            stamp_value: None,
        }
    }

    #[test]
    fn intro_is_refused_over_the_cap_and_cleaned_under_it() {
        let err = KnockIntro::new(&"x".repeat(KNOCK_INTRO_MAX_CHARS + 1)).unwrap_err();
        assert_eq!(
            err,
            KnockError::IntroTooLong {
                chars: KNOCK_INTRO_MAX_CHARS + 1,
                max: KNOCK_INTRO_MAX_CHARS
            }
        );
        assert_eq!(
            err.to_string(),
            format!(
                "The intro is {} characters, above the {KNOCK_INTRO_MAX_CHARS}-character limit; shorten it and ask again",
                KNOCK_INTRO_MAX_CHARS + 1
            )
        );

        let at_cap = KnockIntro::new(&"\u{e9}".repeat(KNOCK_INTRO_MAX_CHARS)).unwrap();
        assert_eq!(at_cap.as_str().chars().count(), KNOCK_INTRO_MAX_CHARS);
        assert_eq!(KnockIntro::new("  \u{1b}[31m  ").unwrap().as_str(), "");
        assert_eq!(
            KnockIntro::new(" hi\u{202E} there\r\n").unwrap().as_str(),
            "hi there"
        );
        let cleaned_under_cap = format!(
            "{}{}",
            "\u{200B}".repeat(50),
            "y".repeat(KNOCK_INTRO_MAX_CHARS)
        );
        assert_eq!(
            KnockIntro::new(&cleaned_under_cap).unwrap().as_str(),
            "y".repeat(KNOCK_INTRO_MAX_CHARS)
        );
    }

    /// A knock that failed over the link or with the propagation node ends in the next
    /// step the inner failure calls for, the same tail the message and access errors
    /// carry for that failure.
    #[test]
    fn knock_error_texts_end_in_the_inner_failures_next_step() {
        assert_eq!(
            KnockError::Direct(RequestError::UnsupportedVersion {
                found: Some(7),
                min: 1,
                max: 2,
            })
            .to_string(),
            "The request to be trusted could not be sent: Protocol version 7 is outside the supported range 1..=2. One of the two needs upgrading before they can talk; `.mesh people list` names which"
        );
        assert_eq!(
            KnockError::Direct(RequestError::Decode("short frame".into())).to_string(),
            "The request to be trusted could not be sent: Malformed mesh request frame: short frame. That session answered in a form this Coyote could not read; it may run a different Coyote"
        );
        assert_eq!(
            KnockError::Propagation {
                fallback: KnockFallback::Unreachable,
                err: PropagationError::TransferFailed,
            }
            .to_string(),
            "The session is unreachable and the request could not be stored: The transfer to the propagation node did not complete. Try again in a minute; `.mesh people list` shows when that session was last heard"
        );
        assert_eq!(
            KnockError::Propagation {
                fallback: KnockFallback::Unanswered,
                err: PropagationError::Oversize { len: 9, max: 8 },
            }
            .to_string(),
            "The session did not answer the request over the link, and the request could not be stored either: The propagation envelope is 9 bytes, above the propagation node's 8-byte limit. The limit is the propagation node's; shorten the message or send fewer parts so the envelope fits, then send it again"
        );
    }

    #[test]
    fn request_body_round_trips_and_the_receiver_truncates_on_a_char_boundary() {
        let intro = KnockIntro::new("bonjour").unwrap();
        assert_eq!(
            intro_from_request_body(Some(&intro.to_request_body())).as_deref(),
            Some("bonjour")
        );

        let long = Value::Map(vec![(
            Value::from("intro"),
            Value::from("\u{e9}\u{1f600}".repeat(150)),
        )]);
        let received = intro_from_request_body(Some(&long)).unwrap();
        assert_eq!(received.chars().count(), KNOCK_INTRO_MAX_CHARS);
        assert!(received.starts_with("\u{e9}\u{1f600}"));

        for body in [
            None,
            Some(Value::Nil),
            Some(Value::from("intro")),
            Some(Value::Map(vec![(Value::from("intro"), Value::from(7))])),
            Some(Value::Map(vec![(Value::from("intro"), Value::from(""))])),
            Some(Value::Map(vec![(Value::from("other"), Value::from("x"))])),
        ] {
            assert_eq!(intro_from_request_body(body.as_ref()), None, "{body:?}");
        }
    }

    #[test]
    fn the_intro_is_read_from_its_first_occurrence_and_only_as_a_str() {
        let intro = |value: Value| (Value::from("intro"), value);
        assert_eq!(
            intro_from_request_body(Some(&Value::Map(vec![
                intro(Value::from("first")),
                intro(Value::from("second")),
            ])))
            .as_deref(),
            Some("first")
        );
        for entries in [
            vec![intro(Value::Binary(b"hello".to_vec()))],
            vec![intro(Value::Nil), intro(Value::from("hello"))],
            vec![intro(Value::from(7)), intro(Value::from("hello"))],
        ] {
            let body = Value::Map(entries);
            assert_eq!(intro_from_request_body(Some(&body)), None, "{body:?}");
        }
    }

    #[test]
    fn lxmf_knock_round_trips_and_names_the_senders_own_instance() {
        let origin = OriginName([7u8; NAME_HASH_LEN]);
        let intro = KnockIntro::new("let me in").unwrap();
        let message = knock_message(&intro, &origin);
        assert_eq!(message.title, None);

        let decoded = decode_knock_message(&inbound(
            message.fields.clone(),
            Some(message.content.clone()),
            &hash_of("signer"),
        ));
        assert_eq!(
            decoded,
            KnockMessage::Knock {
                name_hash: origin.0,
                intro: Some("let me in".to_string()),
            }
        );

        let mut packed = Vec::new();
        rmpv::encode::write_value(&mut packed, message.fields.as_ref().unwrap()).unwrap();
        let unpacked = rmpv::decode::read_value(&mut Cursor::new(packed)).unwrap();
        let through_the_wire = decode_knock_message(&inbound(
            Some(unpacked),
            Some(message.content),
            &hash_of("signer"),
        ));
        assert_eq!(through_the_wire, decoded);
    }

    #[test]
    fn lxmf_decoding_tells_messages_from_malformed_knocks_and_caps_the_intro() {
        let typed = |kind: Value| Value::Map(vec![(Value::from(FIELD_CUSTOM_TYPE), kind)]);
        for fields in [
            None,
            Some(Value::Map(vec![])),
            Some(Value::from("fields")),
            Some(typed(Value::from("coyote.other/1"))),
            Some(typed(Value::from(3))),
            Some(Value::Map(vec![(
                Value::from(FIELD_CUSTOM_DATA),
                Value::Map(vec![]),
            )])),
        ] {
            assert_eq!(
                decode_knock_message(&inbound(fields.clone(), None, &hash_of("s"))),
                KnockMessage::NotAKnock,
                "{fields:?}"
            );
        }

        let with_data = |data: Value| {
            Value::Map(vec![
                (
                    Value::from(FIELD_CUSTOM_TYPE),
                    Value::Binary(KNOCK_TYPE.as_bytes().to_vec()),
                ),
                (Value::from(FIELD_CUSTOM_DATA), data),
            ])
        };
        for (data, why) in [
            (Value::Nil, "custom data is missing or not a map"),
            (Value::Map(vec![]), "name_hash is missing or not binary"),
            (
                Value::Map(vec![(Value::from("name_hash"), Value::from("text"))]),
                "name_hash is missing or not binary",
            ),
            (
                Value::Map(vec![(Value::from("name_hash"), Value::Binary(vec![1; 9]))]),
                "name_hash is not 10 bytes",
            ),
        ] {
            assert_eq!(
                decode_knock_message(&inbound(Some(with_data(data)), None, &hash_of("s"))),
                KnockMessage::Malformed(why)
            );
        }
        assert_eq!(
            decode_knock_message(&inbound(
                Some(typed(Value::from(KNOCK_TYPE))),
                None,
                &hash_of("s")
            )),
            KnockMessage::Malformed("custom data is missing or not a map")
        );

        let good = with_data(Value::Map(vec![(
            Value::from("name_hash"),
            Value::Binary(vec![3; NAME_HASH_LEN]),
        )]));
        let long = "\u{4e2d}\u{1f600}".repeat(150);
        let KnockMessage::Knock { name_hash, intro } = decode_knock_message(&inbound(
            Some(good.clone()),
            Some(long.into_bytes()),
            &hash_of("s"),
        )) else {
            panic!("a well-formed knock");
        };
        assert_eq!(name_hash, [3; NAME_HASH_LEN]);
        let intro = intro.unwrap();
        assert_eq!(intro.chars().count(), KNOCK_INTRO_MAX_CHARS);
        assert!(intro.starts_with("\u{4e2d}\u{1f600}"));

        let hostile = format!(
            "\u{1b}[31mEVIL\u{1b}[0m\r\nline2\u{202E}{}",
            "x".repeat(10_000)
        );
        let KnockMessage::Knock { intro, .. } = decode_knock_message(&inbound(
            Some(good.clone()),
            Some(hostile.into_bytes()),
            &hash_of("s"),
        )) else {
            panic!("a well-formed knock");
        };
        let intro = intro.unwrap();
        assert!(intro.starts_with("EVIL  line2x"), "{intro:?}");
        assert!(!intro.chars().any(|c| c.is_control() || c == '\u{202E}'));
        assert_eq!(intro.chars().count(), KNOCK_INTRO_MAX_CHARS);

        for content in [None, Some(Vec::new()), Some(b"  \x1b[2J \n".to_vec())] {
            assert_eq!(
                decode_knock_message(&inbound(Some(good.clone()), content.clone(), &hash_of("s"))),
                KnockMessage::Knock {
                    name_hash: [3; NAME_HASH_LEN],
                    intro: None,
                },
                "{content:?}"
            );
        }
        assert_eq!(
            decode_knock_message(&inbound(
                Some(good),
                Some(vec![0xff, b'h', b'i']),
                &hash_of("s")
            )),
            KnockMessage::Knock {
                name_hash: [3; NAME_HASH_LEN],
                intro: Some("\u{FFFD}hi".to_string()),
            },
            "invalid UTF-8 is read lossily, never refused"
        );
    }

    /// The type gate runs before the data gate and the data gate before the name hash;
    /// at every level a repeated key is read as its first occurrence.
    #[test]
    fn lxmf_knock_gates_run_in_order_and_the_first_repeated_key_wins() {
        use crate::mesh::access::ACCESS_TYPE;
        use crate::mesh::message::PEER_MESSAGE_TYPE;
        use crate::mesh::test_support::non_utf8_str;

        let fields = |entries: Vec<(Value, Value)>| Some(Value::Map(entries));
        let kind = |value: Value| (Value::from(FIELD_CUSTOM_TYPE), value);
        let data = |value: Value| (Value::from(FIELD_CUSTOM_DATA), value);
        let name_hash = |value: Value| (Value::from("name_hash"), value);
        let hash = |byte: u8, len: usize| Value::Binary(vec![byte; len]);
        let knock = || kind(Value::from(KNOCK_TYPE));
        let good = || data(Value::Map(vec![name_hash(hash(5, NAME_HASH_LEN))]));
        let hashes =
            |entries: Vec<(Value, Value)>| fields(vec![knock(), data(Value::Map(entries))]);
        let accepted = |byte: u8| KnockMessage::Knock {
            name_hash: [byte; NAME_HASH_LEN],
            intro: None,
        };
        let no_data = "custom data is missing or not a map";
        let not_binary = "name_hash is missing or not binary";
        let not_ten = "name_hash is not 10 bytes";
        let knock_then_invalid = [KNOCK_TYPE.as_bytes(), &[0xff]].concat();
        let invalid_then_knock = [&[0xff][..], KNOCK_TYPE.as_bytes()].concat();

        let cases = [
            (Some(Value::Nil), KnockMessage::NotAKnock),
            (Some(Value::Array(vec![])), KnockMessage::NotAKnock),
            (
                fields(vec![kind(Value::from(ACCESS_TYPE)), good()]),
                KnockMessage::NotAKnock,
            ),
            (
                fields(vec![kind(Value::from(PEER_MESSAGE_TYPE)), good()]),
                KnockMessage::NotAKnock,
            ),
            (
                fields(vec![
                    kind(Value::Binary(PEER_MESSAGE_TYPE.as_bytes().to_vec())),
                    good(),
                ]),
                KnockMessage::NotAKnock,
            ),
            (
                fields(vec![kind(Value::Nil), good()]),
                KnockMessage::NotAKnock,
            ),
            (
                fields(vec![kind(Value::from(3)), good()]),
                KnockMessage::NotAKnock,
            ),
            (
                fields(vec![kind(non_utf8_str(&knock_then_invalid)), good()]),
                KnockMessage::NotAKnock,
            ),
            (
                fields(vec![kind(non_utf8_str(&invalid_then_knock)), good()]),
                KnockMessage::NotAKnock,
            ),
            (
                fields(vec![kind(non_utf8_str(&[0xc3, 0x28])), good()]),
                KnockMessage::NotAKnock,
            ),
            (
                fields(vec![kind(Value::from(ACCESS_TYPE))]),
                KnockMessage::NotAKnock,
            ),
            (
                fields(vec![kind(Value::from(ACCESS_TYPE)), knock(), good()]),
                KnockMessage::NotAKnock,
            ),
            (
                fields(vec![knock(), kind(Value::from(ACCESS_TYPE)), good()]),
                accepted(5),
            ),
            (fields(vec![knock(), good()]), accepted(5)),
            (
                fields(vec![
                    kind(Value::Binary(KNOCK_TYPE.as_bytes().to_vec())),
                    good(),
                ]),
                accepted(5),
            ),
            (
                fields(vec![kind(Value::Binary(KNOCK_TYPE.as_bytes().to_vec()))]),
                KnockMessage::Malformed(no_data),
            ),
            (
                fields(vec![knock(), data(Value::from(7))]),
                KnockMessage::Malformed(no_data),
            ),
            (
                fields(vec![knock(), data(Value::Array(vec![]))]),
                KnockMessage::Malformed(no_data),
            ),
            (
                fields(vec![knock(), data(Value::Nil), good()]),
                KnockMessage::Malformed(no_data),
            ),
            (
                fields(vec![knock(), data(Value::from("x")), good()]),
                KnockMessage::Malformed(no_data),
            ),
            (fields(vec![knock(), good(), data(Value::Nil)]), accepted(5)),
            (
                hashes(vec![name_hash(Value::Nil)]),
                KnockMessage::Malformed(not_binary),
            ),
            (
                hashes(vec![name_hash(Value::from(7))]),
                KnockMessage::Malformed(not_binary),
            ),
            (
                hashes(vec![(
                    Value::Binary(b"name_hash".to_vec()),
                    hash(5, NAME_HASH_LEN),
                )]),
                KnockMessage::Malformed(not_binary),
            ),
            (
                hashes(vec![
                    name_hash(Value::Nil),
                    name_hash(hash(5, NAME_HASH_LEN)),
                ]),
                KnockMessage::Malformed(not_binary),
            ),
            (
                hashes(vec![name_hash(hash(5, NAME_HASH_LEN + 1))]),
                KnockMessage::Malformed(not_ten),
            ),
            (
                hashes(vec![name_hash(hash(5, 0))]),
                KnockMessage::Malformed(not_ten),
            ),
            (
                hashes(vec![
                    name_hash(hash(5, NAME_HASH_LEN - 1)),
                    name_hash(hash(6, NAME_HASH_LEN)),
                ]),
                KnockMessage::Malformed(not_ten),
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
                decode_knock_message(&inbound(fields.clone(), None, &hash_of("s"))),
                expected,
                "{fields:?}"
            );
        }
    }

    #[test]
    fn a_known_identity_from_an_untrusted_instance_is_admitted_surfaced_per_instance_and_cached() {
        let identity = hash_of("id-a");
        let rig = Rig::new(
            "knock-gate-admit",
            TrustList::default().identity(&identity, false),
        );
        rig.peers.observe(
            PeerSighting {
                destination_hash: hash_of("inst-a1"),
                identity_hash: identity.clone(),
                name_hash: "00".repeat(10),
                public_key: None,
                display_name: Some("Bea\u{200B}trice".to_string()),
                protocol_version: 1,
                hops: 4,
            },
            SystemTime::now(),
        );

        let first = rig.gate.admit(
            knock_from(&identity, &hash_of("inst-a1"), KnockVia::Direct),
            now(),
            SystemTime::now(),
        );
        assert_eq!(first, Admission::Admitted { surfaced: true });
        let second = rig.gate.admit(
            InboundKnock {
                intro: None,
                ..knock_from(&identity, &hash_of("inst-a2"), KnockVia::StoreAndForward)
            },
            now(),
            SystemTime::now(),
        );
        assert_eq!(second, Admission::Admitted { surfaced: true });

        let notes = rig.surface.notes.lock();
        assert_eq!(notes.len(), 2, "one line per instance per session");
        assert_eq!(notes[0].source, Source::Knock);
        assert_eq!(notes[0].origin, Origin::Peer(identity[..8].to_string()));
        assert!(
            notes[0].model_note.is_none(),
            "knocks are for the human only"
        );
        let text = notes[0].text.plain();
        let lines: Vec<&str> = text.split('\n').collect();
        assert_eq!(lines.len(), 2, "{text}");
        assert_eq!(
            lines[0],
            format!(
                "{} / {} (\"Beatrice\") asks you to trust them: \"hello\"",
                &identity[..8],
                &hash_of("inst-a1")[..8]
            )
        );
        assert_eq!(
            lines[1],
            format!(
                "trust: .mesh access trust session {dest} | who: .mesh people info {dest} | block: .mesh access block user {identity}",
                dest = hash_of("inst-a1")
            )
        );
        assert!(!text.to_ascii_lowercase().contains("deny"));
        drop(notes);

        let cached = rig.cached();
        assert_eq!(cached.len(), 2);
        assert_eq!(cached[0].destination_hash, hash_of("inst-a2"));
        assert_eq!(cached[0].intro, None);
        assert_eq!(cached[1].destination_hash, hash_of("inst-a1"));
        assert_eq!(cached[1].intro.as_deref(), Some("hello"));
        assert_eq!(cached[1].display_name.as_deref(), Some("Beatrice"));
        assert_eq!(
            cached[1].hops, 0,
            "the knock does not say how far the knocker is"
        );
        assert_eq!(cached[1].version, KNOCK_RECORD_VERSION);
    }

    #[test]
    fn the_surfaced_text_names_every_remedy_with_full_hashes_and_stays_under_the_line_cap() {
        let identity = hash_of("id-hint");
        let rig = Rig::new(
            "knock-gate-hint",
            TrustList::default().identity(&identity, false),
        );
        rig.peers.observe(
            PeerSighting {
                destination_hash: hash_of("inst-hint"),
                identity_hash: identity.clone(),
                name_hash: "00".repeat(10),
                public_key: None,
                display_name: Some("n".repeat(MAX_DISPLAY_NAME_BYTES)),
                protocol_version: 1,
                hops: 1,
            },
            SystemTime::now(),
        );
        let hostile = format!(
            "\u{1b}[31mEVIL\u{1b}[0m\r\nline2\u{202E}{}",
            "x".repeat(10_000)
        );

        let admission = rig.gate.admit(
            InboundKnock {
                intro: intro_from_request_body(Some(&Value::Map(vec![(
                    Value::from("intro"),
                    Value::from(hostile.as_str()),
                )]))),
                ..knock_from(&identity, &hash_of("inst-hint"), KnockVia::Direct)
            },
            now(),
            SystemTime::now(),
        );

        assert_eq!(admission, Admission::Admitted { surfaced: true });
        let texts = rig.surface.texts();
        let text = &texts[0];
        for needle in [
            ".mesh access trust session ",
            ".mesh people info ",
            ".mesh access block user ",
            identity.as_str(),
            hash_of("inst-hint").as_str(),
        ] {
            assert!(text.contains(needle), "{needle:?} missing from {text:?}");
        }
        assert!(!text.to_ascii_lowercase().contains("deny"), "{text}");
        assert!(!text.contains('\u{1b}'), "{text:?}");
        assert!(!text.contains('\u{202E}'), "{text:?}");
        assert!(!text.contains('\r'), "{text:?}");
        let intro_start = text.find(": \"").unwrap() + 3;
        let intro_end = text
            .find("\" (full text: .mesh access requests)\ntrust:")
            .unwrap_or_else(|| panic!("the cut intro points at .mesh access requests: {text:?}"));
        let intro = &text[intro_start..intro_end];
        // The run of x's is one word too long for the line, so the cut falls back to the
        // last word before it.
        assert_eq!(intro, "EVIL...");
        let rendered = Notification::new(Source::Knock, text.clone()).render_lines();
        assert_eq!(rendered.len(), 2, "{rendered:?}");
        assert!(
            rendered[0].ends_with(&format!("{intro}\" (full text: .mesh access requests)")),
            "the longest line survives rendering uncut: {}",
            rendered[0]
        );
        assert!(rendered[1].ends_with(&format!(".mesh access block user {identity}")));
        assert!(
            rendered
                .iter()
                .all(|line| line.starts_with("[mesh:request] "))
        );
        assert!(rendered[0].chars().count() < NOTIFICATION_LINE_MAX_CHARS);
    }

    #[test]
    fn one_identity_is_rate_limited_per_identity_and_surfaced_once() {
        let identity = hash_of("id-burst");
        let rig = Rig::new(
            "knock-gate-burst",
            TrustList::default().identity(&identity, false),
        );
        let start = now();

        let admissions: Vec<Admission> = (0..5)
            .map(|_| {
                rig.gate.admit(
                    knock_from(&identity, &hash_of("inst-0"), KnockVia::Direct),
                    start,
                    SystemTime::now(),
                )
            })
            .collect();

        assert_eq!(
            admissions,
            vec![
                Admission::Admitted { surfaced: true },
                Admission::Admitted { surfaced: false },
                Admission::Admitted { surfaced: false },
                Admission::RateLimited,
                Admission::RateLimited,
            ]
        );
        assert_eq!(rig.surface.texts().len(), 1);
        assert_eq!(rig.cached().len(), KNOCK_BUCKET_BURST as usize);

        let refilled = rig.gate.admit(
            knock_from(&identity, &hash_of("inst-0"), KnockVia::Direct),
            start + KNOCK_BUCKET_REFILL_INTERVAL,
            SystemTime::now(),
        );
        assert_eq!(refilled, Admission::Admitted { surfaced: false });
        let again = rig.gate.admit(
            knock_from(&identity, &hash_of("inst-later"), KnockVia::Direct),
            start + KNOCK_BUCKET_REFILL_INTERVAL,
            SystemTime::now(),
        );
        assert_eq!(again, Admission::RateLimited);
        assert_eq!(rig.surface.texts().len(), 1);
        assert_eq!(rig.cached().len(), KNOCK_BUCKET_BURST as usize + 1);
        let dropped = rig
            .gate
            .dropped_knocks(start + KNOCK_BUCKET_REFILL_INTERVAL);
        assert_eq!(dropped.len(), 1, "{dropped:?}");
        assert_eq!(
            dropped[0].count, 3,
            "two at the burst, one after the refill"
        );
        assert_eq!(
            rig.surface.texts().len(),
            1,
            "counting drops does not spend or restore the identity's one line"
        );
    }

    /// Drops are counted per identity with the time to the next token, measured from the
    /// refill a knock at that instant would see. A drop exactly one interval old is still
    /// within the window; an identity with no drops is absent.
    #[test]
    fn rate_limited_knocks_are_counted_per_identity_with_the_next_token_time() {
        let noisy = hash_of("id-noisy");
        let quiet = hash_of("id-quiet");
        let rig = Rig::new(
            "knock-gate-drops",
            TrustList::default()
                .identity(&noisy, false)
                .identity(&quiet, false),
        );
        let start = now();
        for n in 0..5 {
            rig.gate.admit(
                knock_from(&noisy, &hash_of(&format!("inst-{n}")), KnockVia::Direct),
                start,
                SystemTime::now(),
            );
        }
        assert_eq!(
            rig.gate.admit(
                knock_from(&quiet, &hash_of("inst-quiet"), KnockVia::Direct),
                start,
                SystemTime::now(),
            ),
            Admission::Admitted { surfaced: true }
        );

        assert_eq!(
            rig.gate.dropped_knocks(start),
            vec![DroppedKnocks {
                identity_hash: noisy.clone(),
                count: 2,
                next_token_in: KNOCK_BUCKET_REFILL_INTERVAL,
            }]
        );
        assert_eq!(
            rig.gate.dropped_knocks(start + Duration::from_secs(4 * 60)),
            vec![DroppedKnocks {
                identity_hash: noisy.clone(),
                count: 2,
                next_token_in: Duration::from_secs(6 * 60),
            }]
        );
        assert_eq!(
            rig.gate
                .dropped_knocks(start + KNOCK_BUCKET_REFILL_INTERVAL),
            vec![DroppedKnocks {
                identity_hash: noisy.clone(),
                count: 2,
                next_token_in: Duration::ZERO,
            }],
            "at the window edge the drops are still listed and a token is back"
        );
        assert_eq!(
            rig.gate.admit(
                knock_from(&noisy, &hash_of("inst-0"), KnockVia::Direct),
                start + KNOCK_BUCKET_REFILL_INTERVAL,
                SystemTime::now(),
            ),
            Admission::Admitted { surfaced: false },
            "the read left the refilled token unspent"
        );
        assert_eq!(rig.gate.tracked_identities().len(), 2);
    }

    /// Drops older than the window fall out of the count, and an identity knocking faster
    /// than the list can hold keeps only the newest `KNOCK_DROPS_REMEMBERED`.
    #[test]
    fn old_drops_are_not_counted_and_the_list_is_capped() {
        let identity = hash_of("id-flood");
        let rig = Rig::new(
            "knock-gate-drop-cap",
            TrustList::default().identity(&identity, false),
        );
        let start = now();
        let flood = KNOCK_BUCKET_BURST as usize + KNOCK_DROPS_REMEMBERED + 4;
        for n in 0..flood {
            rig.gate.admit(
                knock_from(&identity, &hash_of(&format!("inst-{n}")), KnockVia::Direct),
                start,
                SystemTime::now(),
            );
        }
        assert_eq!(
            rig.gate.dropped_knocks(start)[0].count,
            KNOCK_DROPS_REMEMBERED
        );

        let later = start + KNOCK_BUCKET_REFILL_INTERVAL + Duration::from_secs(1);
        assert!(
            rig.gate.dropped_knocks(later).is_empty(),
            "a second past the window the flood is forgotten"
        );
        assert_eq!(
            rig.gate.admit(
                knock_from(&identity, &hash_of("inst-0"), KnockVia::Direct),
                later,
                SystemTime::now(),
            ),
            Admission::Admitted { surfaced: false }
        );
        assert_eq!(
            rig.gate.admit(
                knock_from(&identity, &hash_of("inst-later"), KnockVia::Direct),
                later,
                SystemTime::now(),
            ),
            Admission::RateLimited
        );
        assert_eq!(
            rig.gate.dropped_knocks(later),
            vec![DroppedKnocks {
                identity_hash: identity,
                count: 1,
                next_token_in: KNOCK_BUCKET_REFILL_INTERVAL - Duration::from_secs(1),
            }]
        );
    }

    /// Forgetting an identity takes its drop count with the bucket and the surfaced mark.
    #[test]
    fn forget_identity_clears_the_drops_with_the_rest_of_the_state() {
        let identity = hash_of("id-forgotten");
        let rig = Rig::new(
            "knock-gate-drop-forget",
            TrustList::default().identity(&identity, false),
        );
        let start = now();
        for n in 0..5 {
            rig.gate.admit(
                knock_from(&identity, &hash_of(&format!("inst-{n}")), KnockVia::Direct),
                start,
                SystemTime::now(),
            );
        }
        assert_eq!(rig.gate.dropped_knocks(start)[0].count, 2);

        assert_eq!(
            rig.gate.forget_identity(&identity).unwrap(),
            KNOCK_BUCKET_BURST as usize
        );

        assert!(rig.gate.dropped_knocks(start).is_empty());
        assert!(rig.gate.tracked_identities().is_empty());
    }

    /// The least recently seen identity makes room past the cap. Seen means knocked:
    /// `.mesh access requests` reading an identity's drops is not a sighting, so a listing between
    /// two knocks leaves the eviction order where the knocks put it. The evicted
    /// identity's drops leave the listing with it.
    #[test]
    #[serial_test::serial(knock_cache_overflow)]
    fn the_gate_forgets_the_least_recently_seen_identity_past_its_cap() {
        let mut list = TrustList::default();
        let identities: Vec<String> = (0..=KNOCK_GATE_MAX_IDENTITIES)
            .map(|n| hash_of(&format!("id{n}")))
            .collect();
        for identity in &identities {
            list = list.identity(identity, false);
        }
        let rig = Rig::new("knock-gate-cap", list);
        let start = now();

        for (n, identity) in identities[..KNOCK_GATE_MAX_IDENTITIES].iter().enumerate() {
            rig.gate.admit(
                knock_from(identity, &hash_of("inst"), KnockVia::Direct),
                start + Duration::from_secs(n as u64 + 1),
                SystemTime::now(),
            );
        }
        // The second identity spends its burst and loses one, so it has drops to list.
        for n in 0..KNOCK_BUCKET_BURST {
            rig.gate.admit(
                knock_from(
                    &identities[1],
                    &hash_of(&format!("inst-{n}")),
                    KnockVia::Direct,
                ),
                start + Duration::from_secs(2),
                SystemTime::now(),
            );
        }
        // The first identity comes back, so the second is now the stalest.
        rig.gate.admit(
            knock_from(&identities[0], &hash_of("inst"), KnockVia::Direct),
            start + Duration::from_secs(300),
            SystemTime::now(),
        );
        let listed = rig.gate.dropped_knocks(start + Duration::from_secs(300));
        assert_eq!(
            listed
                .iter()
                .map(|drop| &drop.identity_hash)
                .collect::<Vec<_>>(),
            [&identities[1]],
            "{listed:?}"
        );
        rig.gate.admit(
            knock_from(
                &identities[KNOCK_GATE_MAX_IDENTITIES],
                &hash_of("inst"),
                KnockVia::Direct,
            ),
            start + Duration::from_secs(301),
            SystemTime::now(),
        );

        let tracked = rig.gate.tracked_identities();
        assert_eq!(tracked.len(), KNOCK_GATE_MAX_IDENTITIES);
        assert!(
            !tracked.contains(&identities[1]),
            "the stalest identity goes; listing its drops did not count as seeing it"
        );
        assert!(tracked.contains(&identities[0]));
        assert!(tracked.contains(&identities[KNOCK_GATE_MAX_IDENTITIES]));
        // Its drops at 2 s are still inside the window, so only the eviction explains
        // their absence.
        let listed = rig.gate.dropped_knocks(start + Duration::from_secs(301));
        assert!(
            !listed
                .iter()
                .any(|drop| drop.identity_hash == identities[1]),
            "{listed:?}"
        );
    }

    /// Only an admitted knock counts as a sighting. A knock the rate limit drops leaves
    /// the identity where its last admitted knock put it, so a flooder cannot hold its
    /// slot past the cap by knocking on an empty bucket.
    #[test]
    #[serial_test::serial(knock_cache_overflow)]
    fn a_dropped_knock_does_not_refresh_an_identity_in_the_eviction_order() {
        let mut list = TrustList::default();
        let identities: Vec<String> = (0..=KNOCK_GATE_MAX_IDENTITIES)
            .map(|n| hash_of(&format!("id{n}")))
            .collect();
        for identity in &identities {
            list = list.identity(identity, false);
        }
        let rig = Rig::new("knock-gate-cap-dropped", list);
        let start = now();

        for (n, identity) in identities[..KNOCK_GATE_MAX_IDENTITIES].iter().enumerate() {
            rig.gate.admit(
                knock_from(identity, &hash_of("inst"), KnockVia::Direct),
                start + Duration::from_secs(n as u64 + 1),
                SystemTime::now(),
            );
        }
        for n in 0..KNOCK_BUCKET_BURST {
            rig.gate.admit(
                knock_from(
                    &identities[1],
                    &hash_of(&format!("inst-{n}")),
                    KnockVia::Direct,
                ),
                start + Duration::from_secs(2),
                SystemTime::now(),
            );
        }
        // The second identity knocks on an empty bucket long after everyone else was seen.
        let dropped = rig.gate.admit(
            knock_from(&identities[1], &hash_of("inst-late"), KnockVia::Direct),
            start + Duration::from_secs(300),
            SystemTime::now(),
        );
        assert_eq!(dropped, Admission::RateLimited);
        rig.gate.admit(
            knock_from(&identities[0], &hash_of("inst"), KnockVia::Direct),
            start + Duration::from_secs(299),
            SystemTime::now(),
        );
        rig.gate.admit(
            knock_from(
                &identities[KNOCK_GATE_MAX_IDENTITIES],
                &hash_of("inst"),
                KnockVia::Direct,
            ),
            start + Duration::from_secs(301),
            SystemTime::now(),
        );

        let tracked = rig.gate.tracked_identities();
        assert_eq!(tracked.len(), KNOCK_GATE_MAX_IDENTITIES);
        assert!(
            !tracked.contains(&identities[1]),
            "the dropped knock did not count as seeing the second identity"
        );
        assert!(tracked.contains(&identities[0]));
        assert!(tracked.contains(&identities[KNOCK_GATE_MAX_IDENTITIES]));
    }

    #[test]
    fn a_blocked_identity_leaves_no_trace_on_either_path() {
        let identity = hash_of("id-blocked");
        let rig = Rig::new(
            "knock-gate-blocked",
            TrustList::default()
                .identity(&identity, false)
                .block(&identity),
        );

        for via in [KnockVia::Direct, KnockVia::StoreAndForward] {
            let admission = rig.gate.admit(
                knock_from(&identity, &hash_of("inst"), via),
                now(),
                SystemTime::now(),
            );
            assert_eq!(admission, Admission::Blocked, "{via:?}");
        }

        assert!(rig.surface.texts().is_empty());
        assert!(!rig.gate.cache().path().exists());
        assert!(rig.gate.tracked_identities().is_empty());
    }

    #[test]
    fn an_unknown_identity_is_never_a_knock() {
        let rig = Rig::new("knock-gate-unknown", TrustList::default());

        for via in [KnockVia::Direct, KnockVia::StoreAndForward] {
            let admission = rig.gate.admit(
                knock_from(&hash_of("stranger"), &hash_of("inst"), via),
                now(),
                SystemTime::now(),
            );
            assert_eq!(admission, Admission::Unknown, "{via:?}");
        }

        assert!(rig.surface.texts().is_empty());
        assert!(!rig.gate.cache().path().exists());
        assert!(rig.gate.tracked_identities().is_empty());
    }

    /// Names are display only: a stranger the owner named, and whose card names it, is
    /// still a stranger to the gate, which logs none of the names.
    #[test]
    fn a_named_stranger_is_still_never_a_knock() {
        crate::testing::install_log_collector();
        let rig = Rig::new("knock-gate-named-stranger", TrustList::default());
        let (stranger, instance) = (hash_of("stranger"), hash_of("inst"));
        let names = ["Quorra-kn1", "Quorra-kn2", "Quorra-kn3", "Quorra-kn4"];
        rig.gate
            .trust
            .set_person_alias(&stranger, Some(names[0]), &[])
            .unwrap();
        rig.gate
            .trust
            .set_session_alias(&stranger, &instance, Some(names[1]), &[])
            .unwrap();
        rig.gate
            .trust
            .record_advertised(&stranger, &instance, Some(names[2]), Some(names[3]))
            .unwrap();

        for via in [KnockVia::Direct, KnockVia::StoreAndForward] {
            let admission = rig.gate.admit(
                knock_from(&stranger, &instance, via),
                now(),
                SystemTime::now(),
            );
            assert_eq!(admission, Admission::Unknown, "{via:?}");
        }

        assert!(rig.surface.texts().is_empty());
        assert!(!rig.gate.cache().path().exists());
        assert!(rig.gate.tracked_identities().is_empty());
        let logged: Vec<String> = crate::testing::debug_snapshot()
            .into_iter()
            .chain(crate::testing::info_snapshot())
            .chain(crate::testing::warn_snapshot())
            .collect();
        for name in names {
            assert!(
                !logged.iter().any(|line| line.contains(name)),
                "{name} was logged"
            );
        }
    }

    #[test]
    fn a_denied_instance_and_a_trusted_one_are_not_knocks() {
        install_log_collector();
        let identity = hash_of("id-standing");
        let rig = Rig::new(
            "knock-gate-standing",
            TrustList::default()
                .destination(&hash_of("inst-ok"), &identity)
                .deny(&hash_of("inst-denied")),
        );

        let denied = rig.gate.admit(
            knock_from(&identity, &hash_of("inst-denied"), KnockVia::Direct),
            now(),
            SystemTime::now(),
        );
        let trusted = rig.gate.admit(
            knock_from(&identity, &hash_of("inst-ok"), KnockVia::StoreAndForward),
            now(),
            SystemTime::now(),
        );

        assert_eq!(denied, Admission::Denied);
        assert_eq!(trusted, Admission::AlreadyTrusted);
        assert!(rig.surface.texts().is_empty());
        assert!(!rig.gate.cache().path().exists());
        assert!(rig.gate.tracked_identities().is_empty());
        let debugs = debug_snapshot();
        let line = format!(
            "Mesh knock from {} via StoreAndForward is not a knock: already trusted from {}",
            &identity[..8],
            &hash_of("inst-ok")[..8]
        );
        assert!(debugs.contains(&line), "{line}");
        let line = format!(
            "Mesh knock from {} for destination {} dropped: destination denied",
            &identity[..8],
            &hash_of("inst-denied")[..8]
        );
        assert!(debugs.contains(&line), "{line}");
    }

    /// Identity I2, known to the list, knocks for the instance the list binds to I1. That
    /// is identity changed, not a knock: I1's record is marked with I2 as the identity seen,
    /// the human hears about the mark and nothing else, and the cache is untouched.
    #[test]
    fn a_standing_identity_knocking_for_a_foreign_instance_marks_the_record_and_is_not_a_knock() {
        let bound = hash_of("id-bound");
        let knocker = hash_of("id-standing");
        let name_hash = [7u8; NAME_HASH_LEN];
        let bound_destination = destination_address(
            &name_hash,
            &AddressHash::new_from_hex_string(&bound).unwrap(),
        )
        .to_hex_string();
        let rig = Rig::new(
            "knock-gate-identity-changed",
            TrustList::default()
                .identity(&knocker, false)
                .destination(&bound_destination, &bound),
        );
        rig.gate
            .trust
            .attach_surface(Arc::downgrade(&rig.surface) as Weak<dyn KnockSurface>);
        let knock = InboundKnock {
            identity_hash: knocker.clone(),
            destination_hash: destination_address(
                &name_hash,
                &AddressHash::new_from_hex_string(&knocker).unwrap(),
            )
            .to_hex_string(),
            name_hash: hex_lower(&name_hash),
            via: KnockVia::Direct,
            intro: Some("hello".to_string()),
        };

        let admission = rig.gate.admit(knock, now(), SystemTime::now());

        assert_eq!(admission, Admission::IdentityChanged);
        let record = rig
            .gate
            .trust
            .records()
            .into_iter()
            .find(|record| record.hash == bound_destination)
            .unwrap();
        assert_eq!(record.identity.as_deref(), Some(bound.as_str()));
        assert_eq!(
            record.key_changed.map(|mark| mark.seen_identity),
            Some(knocker)
        );
        assert!(!rig.gate.cache().path().exists());
        assert!(rig.gate.tracked_identities().is_empty());
        let texts = rig.surface.texts();
        assert_eq!(texts.len(), 1, "{texts:#?}");
        assert!(texts[0].contains("presented under"), "{}", texts[0]);
    }

    /// Identity I2, trusted for all destinations, knocks for the instance the list binds
    /// to I1. It is already trusted, so it is no knock, but the record is marked all the
    /// same and the human gets the warning the request path would give: the gate is the
    /// store-and-forward twin of the dispatcher's allow arm.
    #[test]
    fn an_all_destinations_identity_knocking_for_a_foreign_instance_is_trusted_and_marks_the_record()
     {
        let bound = hash_of("id-bound-all");
        let knocker = hash_of("id-trusted-all");
        let name_hash = [8u8; NAME_HASH_LEN];
        let bound_destination = destination_address(
            &name_hash,
            &AddressHash::new_from_hex_string(&bound).unwrap(),
        )
        .to_hex_string();
        let rig = Rig::new(
            "knock-gate-all-destinations-collision",
            TrustList::default()
                .identity(&knocker, true)
                .destination(&bound_destination, &bound),
        );
        rig.gate
            .trust
            .attach_surface(Arc::downgrade(&rig.surface) as Weak<dyn KnockSurface>);
        let knock = InboundKnock {
            identity_hash: knocker.clone(),
            destination_hash: destination_address(
                &name_hash,
                &AddressHash::new_from_hex_string(&knocker).unwrap(),
            )
            .to_hex_string(),
            name_hash: hex_lower(&name_hash),
            via: KnockVia::StoreAndForward,
            intro: Some("hello".to_string()),
        };

        let admission = rig.gate.admit(knock, now(), SystemTime::now());

        assert_eq!(admission, Admission::AlreadyTrusted);
        let record = rig
            .gate
            .trust
            .records()
            .into_iter()
            .find(|record| record.hash == bound_destination)
            .unwrap();
        assert_eq!(
            record.key_changed.map(|mark| mark.seen_identity),
            Some(knocker)
        );
        assert!(!rig.gate.cache().path().exists());
        let texts = rig.surface.texts();
        assert_eq!(texts.len(), 1, "{texts:#?}");
        assert!(texts[0].starts_with("warning: "), "{}", texts[0]);
        assert!(texts[0].contains("presented under"), "{}", texts[0]);
    }

    /// The knock path judges a presence-only rotation as the request path does. Identity
    /// I2, trusted for all destinations, knocks for an instance no record carries but
    /// the peer table holds under I1, another identity trusted for all
    /// destinations. Under `mesh.collision_protection` that is identity changed, not a
    /// knock: the knocker is refused, the human gets one `error:` line naming both
    /// identities and `.mesh access trust session <knocker's destination>`, nothing is marked (there is
    /// no record to mark), `trust.yaml` keeps its bytes and the cache and bucket are
    /// untouched. With protection off the same knock is no knock either, already
    /// trusted, and the request path earns no second line: the dedupe is shared and the
    /// warning for that mode is the announce path's.
    #[test]
    fn a_trusted_for_all_knocker_over_an_instance_heard_under_another_such_identity_is_refused_under_protection()
     {
        let earlier = hash_of("id-heard-earlier");
        let knocker = hash_of("id-knocks-now");
        let name_hash = [0x5a_u8; NAME_HASH_LEN];
        let rig = Rig::new(
            "knock-gate-presence-collision-protected",
            TrustList::default()
                .identity(&earlier, true)
                .identity(&knocker, true),
        );
        rig.gate
            .trust
            .attach_surface(Arc::downgrade(&rig.surface) as Weak<dyn KnockSurface>);
        rig.gate.trust.attach_presence(
            Arc::downgrade(&rig.peers) as Weak<dyn crate::mesh::trust::InstancePresence>
        );
        rig.gate.trust.set_collision_protection(true);
        let earlier_destination = destination_address(
            &name_hash,
            &AddressHash::new_from_hex_string(&earlier).unwrap(),
        )
        .to_hex_string();
        rig.peers.observe(
            PeerSighting {
                destination_hash: earlier_destination.clone(),
                identity_hash: earlier.clone(),
                name_hash: hex_lower(&name_hash),
                public_key: None,
                display_name: None,
                protocol_version: 1,
                hops: 1,
            },
            SystemTime::now(),
        );
        let knocker_destination = destination_address(
            &name_hash,
            &AddressHash::new_from_hex_string(&knocker).unwrap(),
        )
        .to_hex_string();
        let knock = || InboundKnock {
            identity_hash: knocker.clone(),
            destination_hash: knocker_destination.clone(),
            name_hash: hex_lower(&name_hash),
            via: KnockVia::StoreAndForward,
            intro: Some("hello".to_string()),
        };
        let before = std::fs::read(rig.gate.trust.path()).unwrap();

        let admission = rig.gate.admit(knock(), now(), SystemTime::now());

        assert_eq!(admission, Admission::IdentityChanged);
        assert!(
            rig.gate
                .trust
                .records()
                .iter()
                .all(|record| record.key_changed.is_none()),
            "no record carries the instance, so nothing is marked: {:#?}",
            rig.gate.trust.records()
        );
        assert_eq!(std::fs::read(rig.gate.trust.path()).unwrap(), before);
        assert!(!rig.gate.cache().path().exists());
        assert!(rig.gate.tracked_identities().is_empty());
        let texts = rig.surface.texts();
        assert_eq!(texts.len(), 1, "{texts:#?}");
        let text = &texts[0];
        assert!(text.starts_with("error: "), "{text}");
        assert!(text.contains(&earlier), "{text}");
        assert!(text.contains(&knocker), "{text}");
        assert!(text.contains("is refused when it asks"), "{text}");
        assert!(text.contains("nothing is marked"), "{text}");
        assert!(text.contains("presented under"), "{text}");
        assert!(
            text.contains(&format!(".mesh access trust session {knocker_destination}")),
            "{text}"
        );

        let again = rig.gate.admit(knock(), now(), SystemTime::now());
        assert_eq!(
            again,
            Admission::IdentityChanged,
            "the refusal holds per knock"
        );
        assert_eq!(rig.surface.texts().len(), 1, "the line is earned once");

        rig.gate.trust.set_collision_protection(false);
        let served = rig.gate.admit(knock(), now(), SystemTime::now());
        assert_eq!(served, Admission::AlreadyTrusted);
        assert_eq!(
            rig.surface.texts().len(),
            1,
            "protection off: the knock path adds no line of its own: {:#?}",
            rig.surface.texts()
        );
        assert_eq!(std::fs::read(rig.gate.trust.path()).unwrap(), before);
    }

    /// The knock's verdict and the owner line are judged at one instant, the `received_at`
    /// the gate is handed, so the peer table rows the two see expired are the same rows.
    /// The holder's row was heard at t_epoch(2_000) and lives for `PEER_TTL` after that. A
    /// knock received one second before that, long after the row has aged out of the real clock,
    /// is still a presence collision: refused as identity changed with the one `error:`
    /// line, nothing marked, `trust.yaml` unchanged. A knock received at the very instant
    /// the row expires sees no presence at all: already trusted, no line, so nothing is
    /// remembered and the knock that follows is admitted too. Neither branch splits
    /// into a served knock with an error line or a refused knock with no line.
    #[test]
    fn a_knocks_verdict_and_its_owner_line_see_the_same_peer_table_instant() {
        let holder_seen = t_epoch(2_000);
        let row_gone = holder_seen + PEER_TTL;
        let holder = hash_of("id-held-at-2000");
        let knocker = hash_of("id-knocks-just-before-age-out");
        let name_hash = [0x6b_u8; NAME_HASH_LEN];
        let holder_destination = destination_address(
            &name_hash,
            &AddressHash::new_from_hex_string(&holder).unwrap(),
        )
        .to_hex_string();
        let knocker_destination = destination_address(
            &name_hash,
            &AddressHash::new_from_hex_string(&knocker).unwrap(),
        )
        .to_hex_string();
        let rig_at = |tag: &str| {
            let rig = Rig::new(
                tag,
                TrustList::default()
                    .identity(&holder, true)
                    .identity(&knocker, true),
            );
            rig.gate
                .trust
                .attach_surface(Arc::downgrade(&rig.surface) as Weak<dyn KnockSurface>);
            rig.gate.trust.attach_presence(
                Arc::downgrade(&rig.peers) as Weak<dyn crate::mesh::trust::InstancePresence>
            );
            rig.gate.trust.set_collision_protection(true);
            rig.peers.observe(
                PeerSighting {
                    destination_hash: holder_destination.clone(),
                    identity_hash: holder.clone(),
                    name_hash: hex_lower(&name_hash),
                    public_key: None,
                    display_name: None,
                    protocol_version: 1,
                    hops: 1,
                },
                holder_seen,
            );
            rig
        };
        let knock = || InboundKnock {
            identity_hash: knocker.clone(),
            destination_hash: knocker_destination.clone(),
            name_hash: hex_lower(&name_hash),
            via: KnockVia::StoreAndForward,
            intro: Some("hello".to_string()),
        };

        // One second before the holder's row expires: the row is a presence for the
        // verdict and for the line alike.
        let live = rig_at("knock-gate-presence-one-clock-live");
        let before = std::fs::read(live.gate.trust.path()).unwrap();
        assert_eq!(
            live.gate
                .admit(knock(), now(), row_gone - Duration::from_secs(1)),
            Admission::IdentityChanged,
            "the row is live at the instant the knock was received"
        );
        let texts = live.surface.texts();
        assert_eq!(texts.len(), 1, "{texts:#?}");
        assert!(texts[0].starts_with("error: "), "{}", texts[0]);
        assert!(texts[0].contains(&holder), "{}", texts[0]);
        assert!(texts[0].contains(&knocker), "{}", texts[0]);
        assert!(texts[0].contains("is refused when it asks"), "{}", texts[0]);
        assert!(
            texts[0].contains(&format!(".mesh access trust session {knocker_destination}")),
            "{}",
            texts[0]
        );
        assert!(
            live.gate
                .trust
                .records()
                .iter()
                .all(|record| record.key_changed.is_none())
        );
        assert_eq!(std::fs::read(live.gate.trust.path()).unwrap(), before);
        assert!(!live.gate.cache().path().exists());
        assert_eq!(
            live.gate
                .admit(knock(), now(), row_gone - Duration::from_secs(1)),
            Admission::IdentityChanged,
            "the refusal holds per knock"
        );
        assert_eq!(live.surface.texts().len(), 1, "the line is earned once");

        // At the instant the row expires there is no presence for either half.
        let gone = rig_at("knock-gate-presence-one-clock-gone");
        assert_eq!(
            gone.gate.admit(knock(), now(), row_gone),
            Admission::AlreadyTrusted,
            "no live row, no memory: the identity's own grant admits it"
        );
        assert!(
            gone.surface.texts().is_empty(),
            "{:#?}",
            gone.surface.texts()
        );
        assert_eq!(
            gone.gate
                .admit(knock(), now(), row_gone + Duration::from_secs(1)),
            Admission::AlreadyTrusted,
            "no line was shown, so nothing was remembered"
        );
        assert!(
            gone.surface.texts().is_empty(),
            "{:#?}",
            gone.surface.texts()
        );
        assert!(!gone.gate.cache().path().exists());
    }

    /// The store-and-forward twin of the protected request path. Under collision
    /// protection the all-destinations knocker over a foreign instance is identity
    /// changed, not a knock: refused, nothing cached, the record marked, and
    /// exactly one error line naming the knocker, the holder check and the one clearing
    /// action (`.mesh access trust session <new destination>`).
    #[test]
    fn a_protected_all_destinations_knocker_over_a_foreign_instance_is_refused_and_marks() {
        let bound = hash_of("id-bound-protected");
        let knocker = hash_of("id-trusted-all-protected");
        let name_hash = [9u8; NAME_HASH_LEN];
        let bound_destination = destination_address(
            &name_hash,
            &AddressHash::new_from_hex_string(&bound).unwrap(),
        )
        .to_hex_string();
        let new_destination = destination_address(
            &name_hash,
            &AddressHash::new_from_hex_string(&knocker).unwrap(),
        )
        .to_hex_string();
        let rig = Rig::new(
            "knock-gate-protected-collision",
            TrustList::default()
                .identity(&knocker, true)
                .destination(&bound_destination, &bound),
        );
        rig.gate.trust.set_collision_protection(true);
        rig.gate
            .trust
            .attach_surface(Arc::downgrade(&rig.surface) as Weak<dyn KnockSurface>);
        let knock = InboundKnock {
            identity_hash: knocker.clone(),
            destination_hash: new_destination.clone(),
            name_hash: hex_lower(&name_hash),
            via: KnockVia::StoreAndForward,
            intro: Some("hello".to_string()),
        };

        let admission = rig.gate.admit(knock.clone(), now(), SystemTime::now());

        assert_eq!(admission, Admission::IdentityChanged);
        let record = rig
            .gate
            .trust
            .records()
            .into_iter()
            .find(|record| record.hash == bound_destination)
            .unwrap();
        assert_eq!(record.identity.as_deref(), Some(bound.as_str()));
        assert_eq!(
            record
                .key_changed
                .as_ref()
                .map(|mark| mark.seen_identity.as_str()),
            Some(knocker.as_str())
        );
        assert!(!rig.gate.cache().path().exists());
        assert!(rig.gate.tracked_identities().is_empty());
        let texts = rig.surface.texts();
        assert_eq!(texts.len(), 1, "{texts:#?}");
        let text = &texts[0];
        assert!(text.starts_with("error: "), "{text}");
        assert!(text.contains(&knocker), "{text}");
        assert!(text.contains("holder out of band"), "{text}");
        assert!(
            text.contains(&format!(".mesh access trust session {new_destination}")),
            "{text}"
        );
        assert!(
            text.contains(&format!(".mesh access block user {knocker}")),
            "{text}"
        );

        // First wins: the same knock again neither re-marks nor speaks again.
        assert_eq!(
            rig.gate.admit(knock, now(), SystemTime::now()),
            Admission::IdentityChanged
        );
        assert_eq!(rig.surface.texts().len(), 1);
    }

    /// The store-and-forward twin of the dispatcher's denied-requester arm: a known
    /// identity whose own derived destination is denied knocks for an instance the list
    /// binds to another identity. The deny decides (no knock, nothing cached), and the
    /// colliding record is marked with the human told, as on the request path.
    #[test]
    fn a_denied_knocker_over_a_foreign_instance_is_denied_and_still_marks_the_record() {
        let bound = hash_of("id-bound-denied-knock");
        let knocker = hash_of("id-known-denied-knock");
        let name_hash = [10u8; NAME_HASH_LEN];
        let bound_destination = destination_address(
            &name_hash,
            &AddressHash::new_from_hex_string(&bound).unwrap(),
        )
        .to_hex_string();
        let own_destination = destination_address(
            &name_hash,
            &AddressHash::new_from_hex_string(&knocker).unwrap(),
        )
        .to_hex_string();
        let rig = Rig::new(
            "knock-gate-denied-collision",
            TrustList::default()
                .identity(&knocker, false)
                .deny(&own_destination)
                .destination(&bound_destination, &bound),
        );
        rig.gate
            .trust
            .attach_surface(Arc::downgrade(&rig.surface) as Weak<dyn KnockSurface>);
        let knock = InboundKnock {
            identity_hash: knocker.clone(),
            destination_hash: own_destination,
            name_hash: hex_lower(&name_hash),
            via: KnockVia::StoreAndForward,
            intro: Some("hello".to_string()),
        };

        let admission = rig.gate.admit(knock, now(), SystemTime::now());

        assert_eq!(admission, Admission::Denied);
        assert!(!rig.gate.cache().path().exists());
        let record = rig
            .gate
            .trust
            .records()
            .into_iter()
            .find(|record| record.hash == bound_destination)
            .unwrap();
        assert_eq!(
            record.key_changed.map(|mark| mark.seen_identity),
            Some(knocker),
            "a collision observed in a knock marks the bound record whatever the verdict"
        );
        let texts = rig.surface.texts();
        assert_eq!(texts.len(), 1, "{texts:#?}");
        assert!(texts[0].starts_with("error: "), "{}", texts[0]);
    }

    /// Puts `holder`'s announce of the instance `name_hash` in the rig's peer table, with
    /// the trust list's key-change lines going to the rig's surface: a knock that marks
    /// without a record to mark then shows as a presence line there.
    fn hear_holder(rig: &Rig, holder: &str, name_hash: &[u8; NAME_HASH_LEN]) {
        rig.gate
            .trust
            .attach_surface(Arc::downgrade(&rig.surface) as Weak<dyn KnockSurface>);
        rig.gate.trust.attach_presence(
            Arc::downgrade(&rig.peers) as Weak<dyn crate::mesh::trust::InstancePresence>
        );
        rig.peers.observe(
            PeerSighting {
                destination_hash: destination_address(
                    name_hash,
                    &AddressHash::new_from_hex_string(holder).unwrap(),
                )
                .to_hex_string(),
                identity_hash: holder.to_string(),
                name_hash: hex_lower(name_hash),
                public_key: None,
                display_name: None,
                protocol_version: 1,
                hops: 1,
            },
            SystemTime::now(),
        );
    }

    /// A knock from `identity` for its own instance `name_hash`.
    fn own_knock(identity: &str, name_hash: &[u8; NAME_HASH_LEN]) -> InboundKnock {
        InboundKnock {
            identity_hash: identity.to_string(),
            destination_hash: destination_address(
                name_hash,
                &AddressHash::new_from_hex_string(identity).unwrap(),
            )
            .to_hex_string(),
            name_hash: hex_lower(name_hash),
            via: KnockVia::StoreAndForward,
            intro: Some("hello".to_string()),
        }
    }

    /// An allowed knock over no colliding record marks nothing, though the peer table
    /// holds the instance under another identity trusted for all destinations: with
    /// protection off the knocker's grant admits it and the human hears nothing. Protection
    /// on is unreachable here, since an identity allow over a heard holder is rewritten to
    /// identity changed.
    #[test]
    fn an_allowed_knock_over_no_colliding_record_marks_nothing() {
        let holder = hash_of("id-holds-allowed");
        let knocker = hash_of("id-allowed-no-record");
        let name_hash = [11u8; NAME_HASH_LEN];
        let rig = Rig::new(
            "knock-gate-allowed-no-collision",
            TrustList::default()
                .identity(&holder, true)
                .identity(&knocker, true),
        );
        rig.gate.trust.set_collision_protection(false);
        hear_holder(&rig, &holder, &name_hash);
        let before = std::fs::read(rig.gate.trust.path()).unwrap();

        let admission = rig
            .gate
            .admit(own_knock(&knocker, &name_hash), now(), SystemTime::now());

        assert_eq!(admission, Admission::AlreadyTrusted);
        assert!(rig.surface.texts().is_empty(), "{:#?}", rig.surface.texts());
        assert!(!rig.gate.cache().path().exists());
        assert_eq!(std::fs::read(rig.gate.trust.path()).unwrap(), before);
    }

    /// A denied knock over no colliding record marks nothing, though the peer table holds
    /// the instance under an identity trusted for all destinations: the deny decides and
    /// the human hears nothing, with collision protection off or on.
    #[test]
    fn a_denied_knock_over_no_colliding_record_marks_nothing() {
        for protection in [false, true] {
            let holder = hash_of("id-holds-denied");
            let knocker = hash_of("id-denied-no-record");
            let name_hash = [12u8; NAME_HASH_LEN];
            let knock = own_knock(&knocker, &name_hash);
            let rig = Rig::new(
                "knock-gate-denied-no-collision",
                TrustList::default()
                    .identity(&holder, true)
                    .identity(&knocker, false)
                    .deny(&knock.destination_hash),
            );
            rig.gate.trust.set_collision_protection(protection);
            hear_holder(&rig, &holder, &name_hash);
            let before = std::fs::read(rig.gate.trust.path()).unwrap();

            let admission = rig.gate.admit(knock, now(), SystemTime::now());

            assert_eq!(admission, Admission::Denied, "protection {protection}");
            assert!(rig.surface.texts().is_empty(), "{:#?}", rig.surface.texts());
            assert!(!rig.gate.cache().path().exists());
            assert_eq!(std::fs::read(rig.gate.trust.path()).unwrap(), before);
        }
    }

    /// A default-closed knock is a knock and marks nothing, even under collision
    /// protection with the instance held in the peer table by an identity trusted for
    /// all destinations: the knock is cached and surfaced, and its line is the only one.
    #[test]
    fn a_default_closed_knock_is_a_knock_and_marks_nothing() {
        let holder = hash_of("id-holds-closed");
        let knocker = hash_of("id-closed-knocker");
        let name_hash = [13u8; NAME_HASH_LEN];
        let rig = Rig::new(
            "knock-gate-default-closed-no-mark",
            TrustList::default()
                .identity(&holder, true)
                .identity(&knocker, false),
        );
        rig.gate.trust.set_collision_protection(true);
        hear_holder(&rig, &holder, &name_hash);
        let before = std::fs::read(rig.gate.trust.path()).unwrap();

        let admission = rig
            .gate
            .admit(own_knock(&knocker, &name_hash), now(), SystemTime::now());

        assert_eq!(admission, Admission::Admitted { surfaced: true });
        assert!(rig.gate.cache().path().exists());
        let texts = rig.surface.texts();
        assert_eq!(texts.len(), 1, "only the knock's own line: {texts:#?}");
        assert!(!texts[0].starts_with("error: "), "{}", texts[0]);
        assert!(!texts[0].starts_with("warning: "), "{}", texts[0]);
        assert_eq!(std::fs::read(rig.gate.trust.path()).unwrap(), before);
    }

    /// A knock whose name hash does not decode is judged by `authorize` on the
    /// destination it names and never marks: a known identity naming an instance the list
    /// binds to another identity knocks, and one trusted for all destinations is already
    /// trusted, with the bound record clean both times.
    #[test]
    fn a_knock_without_a_readable_name_hash_is_judged_by_authorize_and_never_marks() {
        let bound = hash_of("id-bound-fallback");
        let name_hash = [14u8; NAME_HASH_LEN];
        let bound_destination = destination_address(
            &name_hash,
            &AddressHash::new_from_hex_string(&bound).unwrap(),
        )
        .to_hex_string();
        for (knocker, all_destinations, expected) in [
            (
                hash_of("id-fallback-some"),
                false,
                Admission::Admitted { surfaced: true },
            ),
            (hash_of("id-fallback-all"), true, Admission::AlreadyTrusted),
        ] {
            let rig = Rig::new(
                "knock-gate-fallback-no-mark",
                TrustList::default()
                    .identity(&knocker, all_destinations)
                    .destination(&bound_destination, &bound),
            );
            rig.gate
                .trust
                .attach_surface(Arc::downgrade(&rig.surface) as Weak<dyn KnockSurface>);

            let admission = rig.gate.admit(
                knock_from(&knocker, &bound_destination, KnockVia::StoreAndForward),
                now(),
                SystemTime::now(),
            );

            assert_eq!(admission, expected, "all destinations {all_destinations}");
            assert!(
                rig.gate
                    .trust
                    .records()
                    .iter()
                    .all(|record| record.key_changed.is_none()),
                "all destinations {all_destinations}: {:#?}",
                rig.gate.trust.records()
            );
            assert!(
                rig.surface
                    .texts()
                    .iter()
                    .all(|text| !text.starts_with("error: ") && !text.starts_with("warning: ")),
                "all destinations {all_destinations}: {:#?}",
                rig.surface.texts()
            );
        }
    }

    /// The standing checks come before any judging: a blocked identity and an unknown
    /// one, each knocking with a readable name hash for an instance the list binds to
    /// another identity, are answered blocked and unknown with the record left clean and
    /// the human told nothing.
    #[test]
    fn blocked_and_unknown_knockers_are_answered_before_the_origin_is_judged() {
        let bound = hash_of("id-bound-standing");
        let blocked = hash_of("id-blocked-standing");
        let unknown = hash_of("id-unknown-standing");
        let name_hash = [15u8; NAME_HASH_LEN];
        let bound_destination = destination_address(
            &name_hash,
            &AddressHash::new_from_hex_string(&bound).unwrap(),
        )
        .to_hex_string();
        let rig = Rig::new(
            "knock-gate-standing-before-judging",
            TrustList::default()
                .block(&blocked)
                .destination(&bound_destination, &bound),
        );
        rig.gate
            .trust
            .attach_surface(Arc::downgrade(&rig.surface) as Weak<dyn KnockSurface>);

        for (knocker, expected) in [
            (&blocked, Admission::Blocked),
            (&unknown, Admission::Unknown),
        ] {
            let admission =
                rig.gate
                    .admit(own_knock(knocker, &name_hash), now(), SystemTime::now());
            assert_eq!(admission, expected, "{knocker}");
        }

        assert!(
            rig.gate
                .trust
                .records()
                .iter()
                .all(|record| record.key_changed.is_none()),
            "{:#?}",
            rig.gate.trust.records()
        );
        assert!(rig.surface.texts().is_empty(), "{:#?}", rig.surface.texts());
        assert!(!rig.gate.cache().path().exists());
        assert!(rig.gate.tracked_identities().is_empty());
    }

    #[test]
    fn without_a_surface_the_knock_is_cached_but_not_marked_surfaced() {
        let identity = hash_of("id-nosurface");
        let (trust, tmp) = TrustList::default()
            .identity(&identity, false)
            .open("knock-gate-no-surface");
        let peers =
            Arc::new(PeerTable::load(tmp.path.join("peers.json"), SystemTime::now()).unwrap());
        let gate = KnockGate::new(
            trust,
            peers,
            KnockCache::new(&tmp.path, 24),
            MeshHooks::default(),
        );

        let first = gate.admit(
            knock_from(&identity, &hash_of("inst"), KnockVia::Direct),
            now(),
            SystemTime::now(),
        );
        assert_eq!(first, Admission::Admitted { surfaced: false });
        assert_eq!(gate.cache().list(SystemTime::now()).unwrap().len(), 1);

        let surface = Arc::new(RecordingSurface::default());
        gate.attach(Arc::downgrade(&surface) as Weak<dyn KnockSurface>);
        let second = gate.admit(
            knock_from(&identity, &hash_of("inst"), KnockVia::Direct),
            now(),
            SystemTime::now(),
        );
        assert_eq!(second, Admission::Admitted { surfaced: true });
        assert_eq!(surface.texts().len(), 1);
        assert!(surface.texts()[0].starts_with(&format!(
            "{} / {} asks you to trust them",
            &identity[..8],
            &hash_of("inst")[..8]
        )));
    }

    #[test]
    fn a_hostile_display_name_is_cleaned_before_it_reaches_the_cache_or_the_line() {
        let identity = hash_of("id-name");
        let rig = Rig::new(
            "knock-gate-name",
            TrustList::default().identity(&identity, false),
        );
        rig.peers.observe(
            PeerSighting {
                destination_hash: hash_of("inst"),
                identity_hash: identity.clone(),
                name_hash: "00".repeat(10),
                public_key: None,
                display_name: Some("Al\u{1b}[2Jex\u{202E}".to_string()),
                protocol_version: 1,
                hops: 2,
            },
            SystemTime::now(),
        );

        let admission = rig.gate.admit(
            knock_from(&identity, &hash_of("inst"), KnockVia::Direct),
            now(),
            SystemTime::now(),
        );

        assert_eq!(admission, Admission::Admitted { surfaced: true });
        assert!(rig.surface.texts()[0].starts_with(&format!(
            "{} / {} (\"Alex\") asks you to trust them",
            &identity[..8],
            &hash_of("inst")[..8]
        )));
        assert_eq!(rig.cached()[0].display_name.as_deref(), Some("Alex"));
    }

    #[test]
    fn quotes_in_peer_text_cannot_pose_as_the_frame() {
        let identity = hash_of("id-quote");
        let rig = Rig::new(
            "knock-gate-quote",
            TrustList::default().identity(&identity, false),
        );
        rig.peers.observe(
            PeerSighting {
                destination_hash: hash_of("inst-quote"),
                identity_hash: identity.clone(),
                name_hash: "00".repeat(10),
                public_key: None,
                display_name: Some("Al\" asks you to trust them: \"".to_string()),
                protocol_version: 1,
                hops: 1,
            },
            SystemTime::now(),
        );

        rig.gate.admit(
            InboundKnock {
                intro: Some("hi\" said \"nobody".to_string()),
                ..knock_from(&identity, &hash_of("inst-quote"), KnockVia::Direct)
            },
            now(),
            SystemTime::now(),
        );

        let texts = rig.surface.texts();
        let first_line = texts[0].split('\n').next().unwrap();
        assert_eq!(
            first_line,
            format!(
                "{} / {} (\"Al' asks you to trust them: '\") asks you to trust them: \"hi' said 'nobody\"",
                &identity[..8],
                &hash_of("inst-quote")[..8]
            )
        );
        assert_eq!(first_line.matches('"').count(), 4);
    }

    #[test]
    fn a_long_intro_is_cut_on_a_word_and_points_at_the_knock_list() {
        let identity = hash_of("id-long-intro");
        let rig = Rig::new(
            "knock-gate-long-intro",
            TrustList::default().identity(&identity, false),
        );
        let intro = (0..40)
            .map(|i| format!("w{i:03}"))
            .collect::<Vec<_>>()
            .join(" ")
            .replacen("w001", "w\"01", 1);
        assert_eq!(intro.chars().count(), 199);
        let intro = format!("{intro}\"");
        assert_eq!(intro.chars().count(), KNOCK_INTRO_MAX_CHARS);

        rig.gate.admit(
            InboundKnock {
                intro: Some(intro),
                ..knock_from(&identity, &hash_of("inst-long-intro"), KnockVia::Direct)
            },
            now(),
            SystemTime::now(),
        );

        let texts = rig.surface.texts();
        let lines: Vec<&str> = texts[0].split('\n').collect();
        let kept = (0..32)
            .map(|i| format!("w{i:03}"))
            .collect::<Vec<_>>()
            .join(" ")
            .replacen("w001", "w'01", 1);
        assert_eq!(kept.chars().count(), PEER_LINE_MAX_CHARS - 1);
        assert!(kept.starts_with("w000 w'01 w002"), "{kept}");
        let dest = hash_of("inst-long-intro");
        assert_eq!(
            lines,
            vec![
                format!(
                    "{} / {} asks you to trust them: \"{kept}...\" (full text: .mesh access requests)",
                    &identity[..8],
                    &dest[..8]
                ),
                format!(
                    "trust: .mesh access trust session {dest} | who: .mesh people info {dest} | block: .mesh access block user {identity}"
                ),
            ]
        );
        let rendered = Notification::new(Source::Knock, texts[0].clone()).render_lines();
        assert_eq!(rendered.len(), 2, "{rendered:?}");
        assert!(
            rendered[0].ends_with(&format!("{kept}...\" {KNOCKS_FULL_TEXT_POINTER}")),
            "the kept intro and its pointer survive rendering uncut: {}",
            rendered[0]
        );
        let longest = rendered
            .iter()
            .map(|line| line.chars().count())
            .max()
            .unwrap();
        assert!(
            longest < NOTIFICATION_LINE_MAX_CHARS,
            "{longest} chars is not under the notifier's line budget: {rendered:?}"
        );
    }

    #[test]
    fn a_cut_intro_the_cache_refused_does_not_point_at_the_knock_list() {
        let identity = hash_of("id-uncached-intro");
        let rig = Rig::new(
            "knock-gate-uncached-intro",
            TrustList::default().identity(&identity, false),
        );
        let cache_path = rig.gate.cache().path();
        std::fs::create_dir_all(cache_path.parent().unwrap()).unwrap();
        std::fs::write(cache_path, "not a knock record\n").unwrap();
        let intro = (0..40)
            .map(|i| format!("w{i:03}"))
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(intro.chars().count(), KNOCK_INTRO_MAX_CHARS - 1);
        install_log_collector();

        let admission = rig.gate.admit(
            InboundKnock {
                intro: Some(intro),
                ..knock_from(&identity, &hash_of("inst-uncached-intro"), KnockVia::Direct)
            },
            now(),
            SystemTime::now(),
        );

        assert_eq!(admission, Admission::Admitted { surfaced: true });
        assert!(rig.gate.cache().list(SystemTime::now()).is_err());
        let texts = rig.surface.texts();
        let lines: Vec<&str> = texts[0].split('\n').collect();
        let kept = (0..32)
            .map(|i| format!("w{i:03}"))
            .collect::<Vec<_>>()
            .join(" ");
        let dest = hash_of("inst-uncached-intro");
        assert_eq!(
            lines,
            vec![
                format!(
                    "{} / {} asks you to trust them: \"{kept}...\" {KNOCKS_NOT_KEPT_NOTE}",
                    &identity[..8],
                    &dest[..8]
                ),
                format!(
                    "trust: .mesh access trust session {dest} | who: .mesh people info {dest} | block: .mesh access block user {identity}"
                ),
            ]
        );
        assert!(!lines[0].contains(KNOCKS_FULL_TEXT_POINTER), "{}", lines[0]);
    }

    #[test]
    fn the_knocking_instance_names_itself_and_another_instance_only_lends_a_name() {
        let identity = hash_of("id-two-inst");
        let rig = Rig::new(
            "knock-gate-two-instances",
            TrustList::default().identity(&identity, false),
        );
        let base = SystemTime::now();
        for (n, (destination, name, hops)) in [("inst-old", "Older", 5), ("inst-new", "Newer", 2)]
            .into_iter()
            .enumerate()
        {
            rig.peers.observe(
                PeerSighting {
                    destination_hash: hash_of(destination),
                    identity_hash: identity.clone(),
                    name_hash: "00".repeat(10),
                    public_key: None,
                    display_name: Some(name.to_string()),
                    protocol_version: 1,
                    hops,
                },
                base + Duration::from_secs(n as u64),
            );
        }

        rig.gate.admit(
            knock_from(&identity, &hash_of("inst-old"), KnockVia::Direct),
            now(),
            SystemTime::now(),
        );
        rig.gate.admit(
            knock_from(
                &identity,
                &hash_of("inst-unseen"),
                KnockVia::StoreAndForward,
            ),
            now(),
            SystemTime::now(),
        );

        let cached = rig.cached();
        let unseen = cached
            .iter()
            .find(|record| record.destination_hash == hash_of("inst-unseen"))
            .unwrap();
        assert_eq!(unseen.display_name.as_deref(), Some("Newer"));
        assert_eq!(
            unseen.hops, 0,
            "an instance never announced has no distance"
        );
        let old = cached
            .iter()
            .find(|record| record.destination_hash == hash_of("inst-old"))
            .unwrap();
        assert_eq!(old.display_name.as_deref(), Some("Older"));
        assert_eq!(
            old.hops, 0,
            "the knocker's own row does not say how far it is"
        );
        assert!(rig.surface.texts()[0].starts_with(&format!(
            "{} / {} (\"Older\") asks you to trust them",
            &identity[..8],
            &hash_of("inst-old")[..8]
        )));
    }

    #[test]
    fn a_long_multibyte_name_is_cut_to_the_byte_cap_so_the_cache_takes_it() {
        let identity = hash_of("id-long-name");
        let rig = Rig::new(
            "knock-gate-long-name",
            TrustList::default().identity(&identity, false),
        );
        rig.peers.observe(
            PeerSighting {
                destination_hash: hash_of("inst-long"),
                identity_hash: identity.clone(),
                name_hash: "00".repeat(10),
                public_key: None,
                display_name: Some("\u{e9}".repeat(MAX_DISPLAY_NAME_BYTES)),
                protocol_version: 1,
                hops: 1,
            },
            SystemTime::now(),
        );

        let admission = rig.gate.admit(
            knock_from(&identity, &hash_of("inst-long"), KnockVia::Direct),
            now(),
            SystemTime::now(),
        );

        assert_eq!(admission, Admission::Admitted { surfaced: true });
        let cached = rig.cached();
        assert_eq!(cached.len(), 1, "the byte cap never refuses the record");
        let name = cached[0].display_name.as_deref().unwrap();
        assert_eq!(name, "\u{e9}".repeat(MAX_DISPLAY_NAME_BYTES / 2));
        assert_eq!(name.len(), MAX_DISPLAY_NAME_BYTES);
    }

    /// A surface that takes nothing, as the slot does when the idle driver's queue is full.
    #[derive(Default)]
    struct RejectingSurface {
        offered: Mutex<usize>,
    }

    impl KnockSurface for RejectingSurface {
        fn surface(&self, _note: IdleNotify) -> bool {
            *self.offered.lock() += 1;
            false
        }
    }

    #[test]
    fn a_line_the_surface_drops_is_offered_again_on_the_next_knock() {
        let identity = hash_of("id-rearm");
        let (trust, tmp) = TrustList::default()
            .identity(&identity, false)
            .open("knock-gate-rearm");
        let peers =
            Arc::new(PeerTable::load(tmp.path.join("peers.json"), SystemTime::now()).unwrap());
        let gate = KnockGate::new(
            trust,
            peers,
            KnockCache::new(&tmp.path, 24),
            MeshHooks::default(),
        );
        let rejecting = Arc::new(RejectingSurface::default());
        gate.attach(Arc::downgrade(&rejecting) as Weak<dyn KnockSurface>);

        let dropped = gate.admit(
            knock_from(&identity, &hash_of("inst"), KnockVia::Direct),
            now(),
            SystemTime::now(),
        );
        assert_eq!(dropped, Admission::Admitted { surfaced: false });
        assert_eq!(*rejecting.offered.lock(), 1);
        assert_eq!(gate.cache().list(SystemTime::now()).unwrap().len(), 1);

        let recording = Arc::new(RecordingSurface::default());
        gate.attach(Arc::downgrade(&recording) as Weak<dyn KnockSurface>);
        let shown = gate.admit(
            knock_from(&identity, &hash_of("inst"), KnockVia::Direct),
            now(),
            SystemTime::now(),
        );
        assert_eq!(shown, Admission::Admitted { surfaced: true });
        assert_eq!(recording.texts().len(), 1);

        gate.attach(Arc::downgrade(&rejecting) as Weak<dyn KnockSurface>);
        let spent = gate.admit(
            knock_from(&identity, &hash_of("inst"), KnockVia::Direct),
            now(),
            SystemTime::now(),
        );
        assert_eq!(spent, Admission::Admitted { surfaced: false });
        assert_eq!(
            *rejecting.offered.lock(),
            1,
            "a line already shown is not offered again"
        );
    }

    #[test]
    fn routing_forwards_messages_drops_malformed_knocks_and_gates_real_ones() {
        install_log_collector();
        let identity = hash_of("id-route");
        let rig = Rig::new(
            "knock-routing",
            TrustList::default().identity(&identity, false),
        );
        let inner = CountingSink::default();
        let routing = KnockRouting {
            gate: &rig.gate,
            inner: &inner,
        };
        let origin = OriginName([5u8; NAME_HASH_LEN]);
        let knock = knock_message(&KnockIntro::new("stored").unwrap(), &origin);

        routing.deliver(inbound(
            Some(Value::Map(vec![])),
            Some(b"a message".to_vec()),
            &identity,
        ));
        routing.deliver(inbound(
            Some(Value::Map(vec![(
                Value::from(FIELD_CUSTOM_TYPE),
                Value::from(KNOCK_TYPE),
            )])),
            Some(b"broken".to_vec()),
            &identity,
        ));
        routing.deliver(inbound(
            knock.fields.clone(),
            Some(knock.content.clone()),
            &identity,
        ));

        assert_eq!(inner.count(), 1, "only the message reaches the inner sink");
        assert_eq!(
            inner.only().content.as_deref(),
            Some(b"a message".as_slice())
        );
        let expected_destination = destination_address(
            &origin.0,
            &AddressHash::new_from_hex_string(&identity).unwrap(),
        )
        .to_hex_string();
        let cached = rig.cached();
        assert_eq!(cached.len(), 1);
        assert_eq!(cached[0].destination_hash, expected_destination);
        assert_eq!(
            cached[0].name_hash,
            hex_lower(&origin.0),
            "the cached knock keeps the name hash that derives its destination"
        );
        assert_eq!(cached[0].intro.as_deref(), Some("stored"));
        let texts = rig.surface.texts();
        assert_eq!(texts.len(), 1);
        assert!(texts[0].contains(&format!(
            ".mesh access trust session {expected_destination}"
        )));
        assert!(debug_snapshot().iter().any(|line| line
            == &format!(
                "Propagated knock from {} dropped: custom data is missing or not a map",
                &identity[..8]
            )));
    }

    #[test]
    fn routing_a_knock_from_a_trusted_instance_is_not_a_knock() {
        install_log_collector();
        let identity = hash_of("id-route-trusted");
        let origin = OriginName([6u8; NAME_HASH_LEN]);
        let destination = destination_address(
            &origin.0,
            &AddressHash::new_from_hex_string(&identity).unwrap(),
        )
        .to_hex_string();
        let rig = Rig::new(
            "knock-routing-trusted",
            TrustList::default().destination(&destination, &identity),
        );
        let inner = CountingSink::default();
        let routing = KnockRouting {
            gate: &rig.gate,
            inner: &inner,
        };
        let knock = knock_message(&KnockIntro::new("already in").unwrap(), &origin);

        routing.deliver(inbound(
            knock.fields.clone(),
            Some(knock.content.clone()),
            &identity,
        ));

        assert_eq!(inner.count(), 0);
        assert!(rig.surface.texts().is_empty());
        assert!(!rig.gate.cache().path().exists());
        let line = format!(
            "Mesh knock from {} via StoreAndForward is not a knock: already trusted from {}",
            &identity[..8],
            &destination[..8]
        );
        assert!(debug_snapshot().contains(&line), "{line}");
    }

    #[derive(Default)]
    struct CountingSink {
        messages: Mutex<Vec<InboundMessage>>,
    }

    impl CountingSink {
        fn count(&self) -> usize {
            self.messages.lock().len()
        }

        fn only(&self) -> InboundMessage {
            let messages = self.messages.lock();
            assert_eq!(messages.len(), 1);
            messages[0].clone()
        }
    }

    impl InboundSink for CountingSink {
        fn deliver(&self, message: InboundMessage) -> Delivery {
            self.messages.lock().push(message);
            Delivery::Delivered
        }
    }

    fn event(identity: &str, destination: &str, data: Option<Value>) -> KnockEvent {
        KnockEvent {
            identity_hash: identity.to_string(),
            destination_hash: destination.to_string(),
            name_hash: String::new(),
            link_id: LinkId::new_from_rand(OsRng),
            path_hash: PathHash::of(STATUS_PATH),
            data,
        }
    }

    /// The sink hands every knock to its bounded channel with `try_send`, so a flood
    /// against a channel of one that nobody reads is dropped, counted and never waited
    /// on. The flood runs on its own thread: a sink that did wait would hang that thread,
    /// and the bound only turns the hang into a failure. It is not a speed claim: ten
    /// thousand debug lines through the collector take over a second on a loaded runner,
    /// so the bound sits far above that.
    #[test]
    fn the_channel_sink_never_waits_on_a_reader_and_counts_what_it_drops() {
        const HUNG: Duration = Duration::from_secs(60);
        install_log_collector();
        let (sink, _rx) = ChannelKnockSink::new(1);
        let (finished, flooded) = std::sync::mpsc::channel();
        let flood = std::thread::spawn({
            let sink = Arc::clone(&sink);
            move || {
                for _ in 0..10_000 {
                    sink.knock(event(&hash_of("id-flood"), &hash_of("inst"), None));
                }
                finished.send(()).unwrap();
            }
        });
        assert!(
            flooded.recv_timeout(HUNG).is_ok(),
            "the sink waited on a reader: {} knocks dropped when the flood stalled",
            sink.overflow()
        );
        flood.join().unwrap();

        assert_eq!(sink.overflow(), 9_999);
        let logs = debug_snapshot();
        assert!(
            logs.iter()
                .any(|line| line.contains("Mesh knock queue is full (9999 dropped so far)"))
        );
        assert!(
            !logs.iter().any(|line| line.contains(&hash_of("id-flood"))),
            "the sink logs short hashes only"
        );
    }

    #[tokio::test]
    async fn the_drain_task_feeds_the_gate_and_stops_on_cancel() {
        let identity = hash_of("id-drain");
        let (trust, tmp) = TrustList::default()
            .identity(&identity, false)
            .open("knock-drain");
        let peers =
            Arc::new(PeerTable::load(tmp.path.join("peers.json"), SystemTime::now()).unwrap());
        let gate = Arc::new(KnockGate::new(
            trust,
            peers,
            KnockCache::new(&tmp.path, 24),
            MeshHooks::default(),
        ));
        let surface = Arc::new(RecordingSurface::default());
        gate.attach(Arc::downgrade(&surface) as Weak<dyn KnockSurface>);
        let (sink, rx) = ChannelKnockSink::new(KNOCK_QUEUE_CAPACITY);
        let cancel = CancellationToken::new();
        let task = tokio::spawn(drain_knocks(rx, gate.clone(), cancel.clone()));

        sink.knock(event(
            &identity,
            &hash_of("inst"),
            Some(KnockIntro::new("via the queue").unwrap().to_request_body()),
        ));
        sink.knock(event(&hash_of("stranger"), &hash_of("inst"), None));
        let deadline = Instant::now() + Duration::from_secs(5);
        // The gate caches the knock before it speaks, so the surfaced line is the last
        // observable step of filing it; waiting on the cache alone could race the surface.
        while surface.texts().is_empty() {
            assert!(
                Instant::now() < deadline,
                "the drain task never filed the knock"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let cached = gate.cache().list(SystemTime::now()).unwrap();
        assert_eq!(cached.len(), 1);
        assert_eq!(cached[0].intro.as_deref(), Some("via the queue"));
        assert_eq!(surface.texts().len(), 1);
        assert!(surface.texts()[0].contains("\"via the queue\""));
        assert_eq!(gate.tracked_identities(), vec![identity]);
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("the drain task stops on cancel")
            .unwrap();
    }

    #[test]
    fn lxmf_knock_wire_shape_is_exactly_the_typed_two_field_layout() {
        assert_eq!(FIELD_CUSTOM_TYPE, 0xFB);
        assert_eq!(FIELD_CUSTOM_DATA, 0xFC);
        let origin = OriginName([9u8; NAME_HASH_LEN]);
        let message = knock_message(&KnockIntro::new("hey there").unwrap(), &origin);

        assert_eq!(message.title, None);
        assert_eq!(message.content, b"hey there".to_vec());
        assert_eq!(
            message.fields,
            Some(Value::Map(vec![
                (Value::from(0xFBu8), Value::from(KNOCK_TYPE)),
                (
                    Value::from(0xFCu8),
                    Value::Map(vec![(
                        Value::from("name_hash"),
                        Value::Binary(vec![9u8; 10]),
                    )]),
                ),
            ]))
        );

        let wordless = knock_message(&KnockIntro::new("   ").unwrap(), &origin);
        assert!(wordless.content.is_empty());
        assert_eq!(
            decode_knock_message(&inbound(
                wordless.fields,
                Some(wordless.content),
                &hash_of("signer")
            )),
            KnockMessage::Knock {
                name_hash: origin.0,
                intro: None,
            }
        );
    }

    #[test]
    fn a_blocked_identity_is_silent_before_any_trust_rule_is_consulted() {
        let everywhere = hash_of("id-blocked-all");
        let by_instance = hash_of("id-blocked-inst");
        let stranger = hash_of("id-blocked-stranger");
        let rig = Rig::new(
            "knock-gate-block-order",
            TrustList::default()
                .identity(&everywhere, true)
                .block(&everywhere)
                .destination(&hash_of("inst-b"), &by_instance)
                .block(&by_instance)
                .block(&stranger),
        );

        for (identity, destination) in [
            (&everywhere, hash_of("inst-a")),
            (&by_instance, hash_of("inst-b")),
            (&stranger, hash_of("inst-c")),
        ] {
            for via in [KnockVia::Direct, KnockVia::StoreAndForward] {
                let admission = rig.gate.admit(
                    knock_from(identity, &destination, via),
                    now(),
                    SystemTime::now(),
                );
                assert_eq!(
                    admission,
                    Admission::Blocked,
                    "{} via {via:?}",
                    &identity[..8]
                );
            }
        }

        assert!(rig.surface.texts().is_empty());
        assert!(!rig.gate.cache().path().exists());
        assert!(rig.gate.tracked_identities().is_empty());
    }

    #[test]
    fn the_bucket_refills_one_token_per_interval_and_never_past_the_burst() {
        let noisy = hash_of("id-noisy");
        let quiet = hash_of("id-quiet");
        let rig = Rig::new(
            "knock-gate-refill",
            TrustList::default()
                .identity(&noisy, false)
                .identity(&quiet, false),
        );
        let start = now();
        let knock = |identity: &str, at: Instant| {
            rig.gate.admit(
                knock_from(
                    identity,
                    &hash_of(&format!("inst-{identity}")),
                    KnockVia::Direct,
                ),
                at,
                SystemTime::now(),
            )
        };

        for _ in 0..KNOCK_BUCKET_BURST {
            assert!(matches!(knock(&noisy, start), Admission::Admitted { .. }));
        }
        assert_eq!(knock(&noisy, start), Admission::RateLimited);
        assert_eq!(
            knock(&quiet, start),
            Admission::Admitted { surfaced: true },
            "one identity's flood never touches another's bucket"
        );
        assert_eq!(rig.surface.texts().len(), 2);

        let two_later = start + KNOCK_BUCKET_REFILL_INTERVAL * 2;
        assert_eq!(
            knock(&noisy, two_later),
            Admission::Admitted { surfaced: false }
        );
        assert_eq!(
            knock(&noisy, two_later),
            Admission::Admitted { surfaced: false }
        );
        assert_eq!(
            knock(&noisy, two_later),
            Admission::RateLimited,
            "two intervals return exactly two tokens"
        );

        let much_later = start + KNOCK_BUCKET_REFILL_INTERVAL * 100;
        for _ in 0..KNOCK_BUCKET_BURST {
            assert_eq!(
                knock(&noisy, much_later),
                Admission::Admitted { surfaced: false }
            );
        }
        assert_eq!(
            knock(&noisy, much_later),
            Admission::RateLimited,
            "a long silence refills to the burst and no further"
        );

        assert_eq!(rig.surface.texts().len(), 2, "still one line per instance");
        let cached = rig.cached();
        let noisy_records = cached
            .iter()
            .filter(|record| record.identity_hash == noisy)
            .count();
        assert_eq!(noisy_records, KNOCK_BUCKET_BURST as usize * 2 + 2);
        assert_eq!(cached.len(), noisy_records + 1);
    }

    #[test]
    #[serial_test::serial(knock_cache_overflow)]
    fn an_identity_the_gate_forgot_is_surfaced_again_when_it_returns() {
        let mut list = TrustList::default();
        let identities: Vec<String> = (0..=KNOCK_GATE_MAX_IDENTITIES)
            .map(|n| hash_of(&format!("re{n}")))
            .collect();
        for identity in &identities {
            list = list.identity(identity, false);
        }
        let rig = Rig::new("knock-gate-resurface", list);
        let start = now();

        for (n, identity) in identities.iter().enumerate() {
            let admission = rig.gate.admit(
                knock_from(identity, &hash_of("inst"), KnockVia::Direct),
                start + Duration::from_secs(n as u64 + 1),
                SystemTime::now(),
            );
            assert_eq!(admission, Admission::Admitted { surfaced: true });
        }
        assert_eq!(rig.surface.texts().len(), KNOCK_GATE_MAX_IDENTITIES + 1);
        assert!(!rig.gate.tracked_identities().contains(&identities[0]));

        let back = rig.gate.admit(
            knock_from(&identities[0], &hash_of("inst"), KnockVia::Direct),
            start + Duration::from_secs(5_000),
            SystemTime::now(),
        );
        assert_eq!(
            back,
            Admission::Admitted { surfaced: true },
            "once-per-lifetime is bounded by the identity map: an evicted identity is new again"
        );
        assert_eq!(rig.surface.texts().len(), KNOCK_GATE_MAX_IDENTITIES + 2);
        assert!(!rig.gate.tracked_identities().contains(&identities[1]));
    }

    mod surfaced_per_instance_tests {
        use super::*;

        fn knock_at(rig: &Rig, identity: &str, instance: &str, at: Instant) -> Admission {
            rig.gate.admit(
                knock_from(identity, &hash_of(instance), KnockVia::Direct),
                at,
                SystemTime::now(),
            )
        }

        fn rig_for(tag: &str, identity: &str) -> Rig {
            Rig::new(tag, TrustList::default().identity(identity, false))
        }

        /// Surfaces a knock from instance A, quiets its repeat, then trusts instance C of
        /// the same identity in the rig's trust list, as `.mesh access trust` would.
        fn surface_a_then_trust_c(rig: &Rig, identity: &str, at: Instant) {
            assert_eq!(
                knock_at(rig, identity, "inst-a", at),
                Admission::Admitted { surfaced: true }
            );
            assert_eq!(
                knock_at(rig, identity, "inst-a", at),
                Admission::Admitted { surfaced: false }
            );
            TrustList::default()
                .destination(&hash_of("inst-c"), identity)
                .write(&rig._tmp.path);
            assert_eq!(
                rig.gate
                    .trust
                    .authorize(identity, &hash_of("inst-c"))
                    .decision,
                Decision::Allow
            );
        }

        #[test]
        fn an_instance_already_surfaced_surfaces_again_after_the_owner_trusts_another() {
            let identity = hash_of("id-x");
            let rig = rig_for("knock-gate-trust-resets", &identity);
            let start = now();
            surface_a_then_trust_c(&rig, &identity, start);

            rig.gate.reset_surfaced(&identity);

            assert_eq!(
                knock_at(&rig, &identity, "inst-a", start),
                Admission::Admitted { surfaced: true }
            );
            assert_eq!(rig.surface.texts().len(), 2);
        }

        #[test]
        fn without_the_reset_an_instance_already_surfaced_stays_quiet_after_a_trust() {
            let identity = hash_of("id-x");
            let rig = rig_for("knock-gate-trust-no-reset", &identity);
            let start = now();
            surface_a_then_trust_c(&rig, &identity, start);

            assert_eq!(
                knock_at(&rig, &identity, "inst-a", start),
                Admission::Admitted { surfaced: false }
            );
            assert_eq!(rig.surface.texts().len(), 1);
        }

        #[test]
        fn a_repeat_from_the_same_instance_stays_quiet_until_the_owner_acts() {
            let identity = hash_of("id-x");
            let rig = rig_for("knock-gate-repeat-instance", &identity);
            let start = now();

            assert_eq!(
                knock_at(&rig, &identity, "inst-a", start),
                Admission::Admitted { surfaced: true }
            );
            assert_eq!(
                knock_at(&rig, &identity, "inst-a", start),
                Admission::Admitted { surfaced: false }
            );
            rig.gate.reset_surfaced(&identity.to_ascii_uppercase());
            assert_eq!(
                knock_at(&rig, &identity, "inst-a", start),
                Admission::Admitted { surfaced: true },
                "an owner action on the identity earns its instances a line again"
            );
            assert_eq!(rig.surface.texts().len(), 2);
        }

        #[test]
        fn resetting_the_surfaced_marks_keeps_the_bucket_and_the_drops() {
            let identity = hash_of("id-x");
            let rig = rig_for("knock-gate-reset-keeps-bucket", &identity);
            let start = now();
            for _ in 0..=KNOCK_BUCKET_BURST {
                knock_at(&rig, &identity, "inst-a", start);
            }
            assert_eq!(rig.gate.dropped_knocks(start)[0].count, 1);

            rig.gate.reset_surfaced(&identity);

            assert_eq!(rig.gate.dropped_knocks(start)[0].count, 1);
            assert_eq!(
                knock_at(&rig, &identity, "inst-b", start),
                Admission::RateLimited
            );
            assert_eq!(rig.surface.texts().len(), 1);
        }

        #[test]
        fn the_instances_remembered_per_identity_are_capped_oldest_first() {
            let identity = hash_of("id-x");
            let rig = rig_for("knock-gate-surfaced-cap", &identity);
            let start = now();
            let cap = KNOCK_SURFACED_DESTINATIONS_MAX as u32;
            for n in 0..=cap {
                assert_eq!(
                    knock_at(
                        &rig,
                        &identity,
                        &format!("inst-{n}"),
                        start + KNOCK_BUCKET_REFILL_INTERVAL * n
                    ),
                    Admission::Admitted { surfaced: true },
                    "inst-{n}"
                );
            }
            let later = start + KNOCK_BUCKET_REFILL_INTERVAL * (cap + 1);
            assert_eq!(
                knock_at(&rig, &identity, &format!("inst-{cap}"), later),
                Admission::Admitted { surfaced: false },
                "the newest instance is still remembered"
            );
            assert_eq!(
                knock_at(&rig, &identity, "inst-0", later),
                Admission::Admitted { surfaced: true },
                "the oldest instance made room past the cap"
            );
        }

        fn hashes_of(instances: impl IntoIterator<Item = String>) -> Vec<String> {
            instances
                .into_iter()
                .map(|instance| hash_of(&instance))
                .collect()
        }

        #[test]
        fn a_repeat_knock_keeps_its_place_and_one_past_the_cap_evicts_the_oldest() {
            let identity = hash_of("id-x");
            let rig = rig_for("knock-gate-surfaced-repeat-place", &identity);
            let start = now();
            let cap = KNOCK_SURFACED_DESTINATIONS_MAX as u32;
            let at = |n: u32| start + KNOCK_BUCKET_REFILL_INTERVAL * n;
            for n in 0..cap {
                assert_eq!(
                    knock_at(&rig, &identity, &format!("inst-{n}"), at(n)),
                    Admission::Admitted { surfaced: true },
                    "inst-{n}"
                );
            }
            assert_eq!(
                knock_at(&rig, &identity, "inst-0", at(cap)),
                Admission::Admitted { surfaced: false }
            );
            assert_eq!(
                rig.gate.surfaced_instances(&identity),
                hashes_of((0..cap).map(|n| format!("inst-{n}"))),
                "at the cap nothing went, and the repeat kept its place"
            );

            assert_eq!(
                knock_at(&rig, &identity, &format!("inst-{cap}"), at(cap + 1)),
                Admission::Admitted { surfaced: true }
            );
            assert_eq!(
                rig.gate.surfaced_instances(&identity),
                hashes_of((1..=cap).map(|n| format!("inst-{n}"))),
                "one past the cap evicts the oldest and only it"
            );
        }

        #[test]
        fn a_line_not_shown_leaves_its_instance_unremembered_and_the_rest_in_order() {
            let identity = hash_of("id-x");
            let rig = rig_for("knock-gate-surfaced-rollback", &identity);
            let start = now();
            let at = |n: u32| start + KNOCK_BUCKET_REFILL_INTERVAL * n;
            for (n, instance) in (0..).zip(["inst-a", "inst-b"]) {
                assert_eq!(
                    knock_at(&rig, &identity, instance, at(n)),
                    Admission::Admitted { surfaced: true }
                );
            }
            let rejecting = Arc::new(RejectingSurface::default());
            rig.gate
                .attach(Arc::downgrade(&rejecting) as Weak<dyn KnockSurface>);

            assert_eq!(
                knock_at(&rig, &identity, "inst-c", at(2)),
                Admission::Admitted { surfaced: false }
            );
            assert_eq!(*rejecting.offered.lock(), 1);
            assert_eq!(
                rig.gate.surfaced_instances(&identity),
                [hash_of("inst-a"), hash_of("inst-b")],
                "the instance whose line was not shown is not remembered"
            );

            rig.gate
                .attach(Arc::downgrade(&rig.surface) as Weak<dyn KnockSurface>);
            assert_eq!(
                knock_at(&rig, &identity, "inst-c", at(3)),
                Admission::Admitted { surfaced: true },
                "its next knock earns the line"
            );
            assert_eq!(
                rig.gate.surfaced_instances(&identity),
                [hash_of("inst-a"), hash_of("inst-b"), hash_of("inst-c")]
            );
        }

        #[test]
        fn a_line_not_shown_at_the_cap_still_costs_the_oldest_its_place() {
            let identity = hash_of("id-x");
            let rig = rig_for("knock-gate-surfaced-rollback-cap", &identity);
            let start = now();
            let cap = KNOCK_SURFACED_DESTINATIONS_MAX as u32;
            let at = |n: u32| start + KNOCK_BUCKET_REFILL_INTERVAL * n;
            for n in 0..cap {
                assert_eq!(
                    knock_at(&rig, &identity, &format!("inst-{n}"), at(n)),
                    Admission::Admitted { surfaced: true },
                    "inst-{n}"
                );
            }
            let rejecting = Arc::new(RejectingSurface::default());
            rig.gate
                .attach(Arc::downgrade(&rejecting) as Weak<dyn KnockSurface>);

            assert_eq!(
                knock_at(&rig, &identity, &format!("inst-{cap}"), at(cap)),
                Admission::Admitted { surfaced: false }
            );
            assert_eq!(
                rig.gate.surfaced_instances(&identity),
                hashes_of((1..cap).map(|n| format!("inst-{n}"))),
                "the oldest made room for the mark and is not restored"
            );
        }
    }

    #[test]
    fn a_knock_without_words_or_a_known_name_renders_the_bare_two_line_form() {
        let identity = hash_of("id-bare");
        let rig = Rig::new(
            "knock-gate-bare",
            TrustList::default().identity(&identity, false),
        );

        let admission = rig.gate.admit(
            InboundKnock {
                intro: None,
                ..knock_from(&identity, &hash_of("inst-bare"), KnockVia::StoreAndForward)
            },
            now(),
            SystemTime::now(),
        );

        assert_eq!(admission, Admission::Admitted { surfaced: true });
        let notes = rig.surface.notes.lock();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].source, Source::Knock);
        assert_eq!(notes[0].origin, Origin::Peer(identity[..8].to_string()));
        assert!(
            notes[0].model_note.is_none(),
            "knocks never carry a model note"
        );
        let dest = hash_of("inst-bare");
        assert_eq!(
            notes[0].text.plain(),
            format!(
                "{} / {} asks you to trust them\n\
                 trust: .mesh access trust session {dest} | who: .mesh people info {dest} | block: .mesh access block user {identity}",
                &identity[..8],
                &dest[..8]
            )
        );
        let text = notes[0].text.plain();
        assert!(!text.contains('"'), "no quote without words");
        assert!(!text.to_ascii_lowercase().contains("deny"));
        drop(notes);
        assert_eq!(rig.cached()[0].display_name, None);
        assert_eq!(rig.cached()[0].intro, None);
    }

    /// The slot that owned the surface is gone but the gate still holds its `Weak`: the
    /// upgrade fails before `surfaced` is touched, so the knock is cached and the identity
    /// still earns its line once a live surface is attached.
    #[test]
    fn a_dead_surface_is_treated_as_no_surface_and_does_not_spend_the_line() {
        let identity = hash_of("id-dead-surface");
        let (trust, tmp) = TrustList::default()
            .identity(&identity, false)
            .open("knock-gate-dead-surface");
        let peers =
            Arc::new(PeerTable::load(tmp.path.join("peers.json"), SystemTime::now()).unwrap());
        let gate = KnockGate::new(
            trust,
            peers,
            KnockCache::new(&tmp.path, 24),
            MeshHooks::default(),
        );
        let gone = Arc::new(RecordingSurface::default());
        gate.attach(Arc::downgrade(&gone) as Weak<dyn KnockSurface>);
        drop(gone);

        let first = gate.admit(
            knock_from(&identity, &hash_of("inst"), KnockVia::Direct),
            now(),
            SystemTime::now(),
        );
        assert_eq!(first, Admission::Admitted { surfaced: false });
        assert_eq!(gate.cache().list(SystemTime::now()).unwrap().len(), 1);

        let live = Arc::new(RecordingSurface::default());
        gate.attach(Arc::downgrade(&live) as Weak<dyn KnockSurface>);
        let second = gate.admit(
            knock_from(&identity, &hash_of("inst"), KnockVia::Direct),
            now(),
            SystemTime::now(),
        );
        assert_eq!(second, Admission::Admitted { surfaced: true });
        assert_eq!(live.texts().len(), 1);
        assert_eq!(gate.cache().list(SystemTime::now()).unwrap().len(), 2);

        let third = gate.admit(
            knock_from(&identity, &hash_of("inst"), KnockVia::Direct),
            now(),
            SystemTime::now(),
        );
        assert_eq!(third, Admission::Admitted { surfaced: false });
        assert_eq!(live.texts().len(), 1, "one line per instance per session");
    }

    /// A surfaceless gate over `list` whose hook fires land in the returned sink.
    fn recorded_gate(tag: &str, list: TrustList) -> (KnockGate, Arc<RecordingHookSink>, TempDir) {
        let (trust, tmp) = list.open(tag);
        let peers =
            Arc::new(PeerTable::load(tmp.path.join("peers.json"), SystemTime::now()).unwrap());
        let hooks = MeshHooks::default();
        let sink = RecordingHookSink::attach(&hooks);
        let gate = KnockGate::new(trust, peers, KnockCache::new(&tmp.path, 24), hooks);
        (gate, sink, tmp)
    }

    #[test]
    fn an_admitted_direct_knock_fires_knock_received_with_its_intro() {
        let identity = hash_of("id-hook-direct");
        let (gate, sink, _tmp) = recorded_gate(
            "knock-hook-direct",
            TrustList::default().identity(&identity, false),
        );
        let mut knock = knock_from(&identity, &hash_of("inst"), KnockVia::Direct);
        knock.intro = Some("hello there".into());

        let admission = gate.admit(knock, now(), SystemTime::now());

        assert_eq!(admission, Admission::Admitted { surfaced: false });
        let envs = one_fire(&sink, HookEvent::MeshKnockReceived);
        assert_eq!(
            env_value(&envs, "COYOTE_MESH_PEER_IDENTITY"),
            Some(identity.as_str())
        );
        assert_eq!(
            env_value(&envs, "COYOTE_MESH_PEER_DESTINATION"),
            Some(hash_of("inst").as_str())
        );
        assert_eq!(env_value(&envs, "COYOTE_MESH_VIA"), Some("direct"));
        assert_eq!(
            env_value(&envs, "COYOTE_MESH_KNOCK_INTRO"),
            Some("hello there")
        );
    }

    #[test]
    fn a_store_and_forward_knock_fires_knock_received_naming_its_route() {
        let identity = hash_of("id-hook-saf");
        let (gate, sink, _tmp) = recorded_gate(
            "knock-hook-store-and-forward",
            TrustList::default().identity(&identity, false),
        );

        let admission = gate.admit(
            knock_from(&identity, &hash_of("inst"), KnockVia::StoreAndForward),
            now(),
            SystemTime::now(),
        );

        assert_eq!(admission, Admission::Admitted { surfaced: false });
        let envs = one_fire(&sink, HookEvent::MeshKnockReceived);
        assert_eq!(
            env_value(&envs, "COYOTE_MESH_VIA"),
            Some("store-and-forward")
        );
    }

    #[test]
    fn a_blocked_knock_fires_nothing() {
        let identity = hash_of("id-hook-blocked");
        let (gate, sink, _tmp) = recorded_gate(
            "knock-hook-blocked",
            TrustList::default()
                .identity(&identity, false)
                .block(&identity),
        );

        let admission = gate.admit(
            knock_from(&identity, &hash_of("inst"), KnockVia::Direct),
            now(),
            SystemTime::now(),
        );

        assert_eq!(admission, Admission::Blocked);
        assert!(sink.drain().is_empty());
    }

    #[test]
    fn a_rate_limited_knock_fires_nothing_more() {
        let identity = hash_of("id-hook-burst");
        let (gate, sink, _tmp) = recorded_gate(
            "knock-hook-burst",
            TrustList::default().identity(&identity, false),
        );
        let start = now();
        for n in 0..KNOCK_BUCKET_BURST {
            let admission = gate.admit(
                knock_from(&identity, &hash_of(&format!("inst-{n}")), KnockVia::Direct),
                start,
                SystemTime::now(),
            );
            assert_eq!(admission, Admission::Admitted { surfaced: false });
        }
        assert_eq!(sink.drain().len(), KNOCK_BUCKET_BURST as usize);

        let admission = gate.admit(
            knock_from(&identity, &hash_of("inst-late"), KnockVia::Direct),
            start,
            SystemTime::now(),
        );

        assert_eq!(admission, Admission::RateLimited);
        assert!(sink.drain().is_empty());
    }
}
