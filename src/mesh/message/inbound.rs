use crate::mesh::hex_lower;
use crate::mesh::inbox::InboxStaging;
use crate::mesh::limits::PeerRefusal;
use crate::mesh::message::send::{farewell_sent_at, is_farewell};
use crate::mesh::message::wire::{
    Arrival, CoreRefusal, DecodeOptions, DecodedBody, Disposition, OutboundPeer, PartLimits,
    PeerKind, PeerLxmf, PeerMessage, PeerVia, RawPeerMessage, ReceivedBody, decode_peer_lxmf,
    decode_received_peer_lxmf_with, from_received_body_with, is_cancel_notice, kept_fields,
    received_reply,
};
use crate::mesh::pending::{sibling_owner, sibling_task_owner};
use crate::mesh::propagation_fetch::{Delivery, HoldPolicy, InboundMessage, InboundSink};
use crate::mesh::request::{
    AdmittedRequest, Handler, RefusalCode, Reply, Settlement, redact_hashes, short,
};
use crate::mesh::trust::{Decision, StoredOrigin, TrustStore};

use async_trait::async_trait;
use std::path::PathBuf;
use std::sync::{Arc, Weak};
use std::time::SystemTime;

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

/// How a message handed to a `WorkInbox` arrived. `received_at` is this node's clock when
/// it was taken in, which the intake judges a task's expiry against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Origin {
    pub via: PeerVia,
    pub received_at: SystemTime,
}

/// The reply a work inbox owes once its acknowledgement is out. `refusal` is set when the
/// reply refuses the task, so a store-and-forward requester is told once per reason and
/// window and the owner hears of it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Followup {
    pub reply: OutboundPeer,
    pub refusal: Option<PeerRefusal>,
}

/// A work inbox's verdict on one routed message. On a link `Silent` leaves it
/// unacknowledged, `Refuse` answers `InvalidData` and `Acked` acknowledges `ack_id`; any
/// `followup` goes to `PeerSurface::send_work_followup` after the acknowledgement.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum IntakeDecision {
    Silent,
    Refuse(CoreRefusal),
    Acked {
        ack_id: String,
        followup: Option<Box<Followup>>,
    },
}

/// Who a followup goes to: the task's signer and the instance it came from, both
/// lowercase hex, and the route it arrived by.
#[derive(Debug, Clone)]
pub(crate) struct WorkRequester {
    pub identity: String,
    pub destination: String,
    pub via: PeerVia,
}

/// Takes the tasks and cancel notices a worker receives, once the sender has been
/// admitted. Runs on a blocking thread on a link and in place on the fetch task.
pub(crate) trait WorkInbox: Send + Sync {
    fn route(&self, message: PeerMessage, origin: Origin) -> IntakeDecision;
    /// Whether the reply `reply_id` to `task_id` is still owed, asked just before it is
    /// sent: a terminal reply only while its task still holds it unsent, any other reply
    /// always. Runs on a blocking thread.
    fn reply_owed(&self, task_id: &str, reply_id: &str) -> bool;
    /// Nothing more is owed for the reply `reply_id` to `task_id`: it went out, or the
    /// store-and-forward cap withheld it. Runs on a blocking thread.
    fn reply_settled(&self, task_id: &str, reply_id: &str);
}

/// Sends a reply to the requester instance `destination`, lowercase hex. Blocks until the
/// send is done, so it is called only on a blocking thread.
pub(crate) trait ReplySender: Send + Sync {
    fn send(&self, destination: &str, reply: OutboundPeer) -> anyhow::Result<()>;
}

/// The work inbox for a message, when there is one and the message is work: a task, or a
/// cancel notice judged on the fields that survived the caps.
fn work_inbox_for(
    inbox: Option<Arc<dyn WorkInbox>>,
    kind: PeerKind,
    in_reply_to: Option<&str>,
    fields: Option<&serde_json::Value>,
) -> Option<Arc<dyn WorkInbox>> {
    inbox.filter(|_| kind == PeerKind::Task || is_cancel_notice(kind, in_reply_to, fields))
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
    /// Set only on a worker: a `task` decodes and goes here with any cancel notice,
    /// instead of to `deliver_peer`. Without one a `task` is refused as an unknown kind,
    /// uncounted.
    fn work_inbox(&self) -> Option<Arc<dyn WorkInbox>> {
        None
    }
    /// Sends what a work inbox owes after acknowledging a task, and tells the inbox once
    /// it is settled. Called where nothing may block, so the send runs elsewhere.
    fn send_work_followup(self: Arc<Self>, _requester: WorkRequester, _followup: Followup) {}
}

/// The followup an acknowledgement on a link owes, carried out once the acknowledgement
/// is sent so the requester never reads the reply before it. One that was not sent still
/// carries it out: the task is admitted, and a resend is acknowledged with nothing more.
struct WorkFollowup {
    surface: Weak<dyn PeerSurface>,
    owed: Option<(WorkRequester, Followup)>,
}

impl WorkFollowup {
    fn carry_out(&mut self) {
        let Some((requester, followup)) = self.owed.take() else {
            return;
        };
        if let Some(surface) = self.surface.upgrade() {
            surface.send_work_followup(requester, followup);
        }
    }
}

impl Settlement for WorkFollowup {
    fn sent(mut self: Box<Self>) {
        self.carry_out();
    }
}

impl Drop for WorkFollowup {
    fn drop(&mut self) {
        self.carry_out();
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
        let surface = self.surface.upgrade();
        let inbox = surface.as_ref().and_then(|surface| surface.work_inbox());
        let options = DecodeOptions {
            accept_tasks: inbox.is_some(),
        };
        let (mut body, sizes) = match from_received_body_with(&received, options) {
            Ok(read) => read,
            Err(why) => {
                debug!(
                    "Mesh message from {id8} (instance {dest8}) on link {link} refused: {}",
                    redact_hashes(why)
                );
                return Reply::Code(RefusalCode::InvalidData);
            }
        };
        let Some(surface) = surface else {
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
        let work = work_inbox_for(inbox, kind, body.in_reply_to.as_deref(), fields.as_ref());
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
        // loop with the delivery. `None` is a plain delivery.
        let delivered = tokio::task::spawn_blocking(move || {
            let message = PeerMessage::new_with_fields(
                raw,
                fields,
                &sizes.parts,
                &surface.part_limits(),
                surface.inbox_staging().as_ref(),
            );
            match work {
                Some(inbox) => Some(inbox.route(
                    message,
                    Origin {
                        via: PeerVia::Direct,
                        received_at,
                    },
                )),
                None => {
                    surface.deliver_peer(message);
                    None
                }
            }
        })
        .await;
        match delivered {
            Ok(None) => Reply::Value(received_reply(&id)),
            Ok(Some(IntakeDecision::Silent)) => Reply::Silent,
            Ok(Some(IntakeDecision::Refuse(refusal))) => {
                debug!(
                    "Mesh {kind} {id} from {id8} (instance {dest8}) refused by the work inbox with InvalidData: {refusal:?}"
                );
                Reply::Code(RefusalCode::InvalidData)
            }
            Ok(Some(IntakeDecision::Acked {
                ack_id,
                followup: None,
            })) => Reply::Value(received_reply(&ack_id)),
            Ok(Some(IntakeDecision::Acked {
                ack_id,
                followup: Some(followup),
            })) => {
                let requester = WorkRequester {
                    identity: identity_hex,
                    destination: destination_hex,
                    via: PeerVia::Direct,
                };
                Reply::Settled {
                    value: received_reply(&ack_id),
                    settlement: Box::new(WorkFollowup {
                        surface: self.surface.clone(),
                        owed: Some((requester, *followup)),
                    }),
                }
            }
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
        let inbox = self
            .surface
            .as_ref()
            .and_then(|surface| surface.work_inbox());
        let options = DecodeOptions {
            accept_tasks: inbox.is_some(),
        };
        let (peer, sizes) = decode_received_peer_lxmf_with(&message, options);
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
        let work = work_inbox_for(inbox, kind, raw.in_reply_to.as_deref(), fields.as_ref());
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
        if let Some(inbox) = work {
            debug!(
                "Propagated {kind} {} from {id8} (instance {dest8}) handed to the work inbox",
                peer.message_id
            );
            let origin = Origin {
                via: PeerVia::StoreAndForward,
                received_at: now,
            };
            let requester = WorkRequester {
                identity: peer.source_identity.clone(),
                destination: peer.source_destination.clone(),
                via: PeerVia::StoreAndForward,
            };
            return match inbox.route(peer, origin) {
                IntakeDecision::Silent => Delivery::Dropped,
                IntakeDecision::Refuse(_) | IntakeDecision::Acked { followup: None, .. } => {
                    Delivery::Delivered
                }
                IntakeDecision::Acked {
                    followup: Some(followup),
                    ..
                } => {
                    Arc::clone(surface).send_work_followup(requester, *followup);
                    Delivery::Delivered
                }
            };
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
/// another session had, is that session's, and so is a message naming a task another
/// session sent and still awaits, which is how a worker's progress notice arrives: each
/// is left on the node for its session, as `pending::sibling_owner` and
/// `pending::sibling_task_owner` decide from the sessions' own files on `cache_dir`.
/// Every other message, one this session owns and one no session owns are taken here as
/// before.
pub(crate) struct RepliesForOtherSessions {
    pub cache_dir: PathBuf,
    pub instance_id: String,
}

impl HoldPolicy for RepliesForOtherSessions {
    fn leave_on_node(&self, message: &InboundMessage) -> Option<String> {
        let PeerLxmf::Peer(peer) = decode_peer_lxmf(message) else {
            return None;
        };
        let in_reply_to = peer.in_reply_to.as_deref()?;
        match peer.kind {
            PeerKind::Reply => {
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
            PeerKind::Message => {
                let owner = sibling_task_owner(
                    &self.cache_dir,
                    &self.instance_id,
                    in_reply_to,
                    &message.source_identity_hash,
                    SystemTime::now(),
                )?;
                Some(format!(
                    "session {}, whose task message {} reports on",
                    short(&owner),
                    peer.id
                ))
            }
            _ => None,
        }
    }
}
