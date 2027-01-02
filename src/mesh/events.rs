//! The `mesh.*` hook events and the seam they leave the mesh through. The node, slot,
//! trust store and knock gate build a `MeshEvent` and hand it to a shared `MeshHooks`
//! handle; whoever owns the config installs the `MeshHookSink` that resolves and runs the
//! hooks. Every env key is spelled here and nowhere else, and `MESH_HOOK_ENVS` is the
//! allow-list `fire` applies before a value leaves: hashes are full lower-hex, peer text
//! goes through `display_text`, and message, bulletin and brief content never appear.

use crate::hooks::HookEvent;
use crate::mesh::card::DISPLAY_NAME_MAX_CHARS;
use crate::mesh::knock::KnockVia;
use crate::mesh::knocks::KNOCK_INTRO_MAX_CHARS;
use crate::mesh::limits::RefusalReason;
use crate::mesh::message::{BulletinTally, PEER_TITLE_MAX_CHARS, PeerKind, PeerVia};
use crate::mesh::node::Closer;
use crate::mesh::peers::PeerChange;
use crate::mesh::protocol::Compatibility;
use crate::mesh::trust::{RevokeReason, Tier, TrustGranted, TrustObserver, TrustRevoked};
use crate::mesh::work::fields::{FailureReason, SessionFlag};
use crate::mesh::{canonical_hash, display_text};

use arc_swap::ArcSwapOption;
use std::sync::Arc;

/// Runs the hooks for one event. Called from request handlers, the announce task and
/// under the trust store's lock, so it must not block. Mesh events carry no payload, so
/// `payload` is always `None`. Mesh events are node-level: only the global `hooks:` map
/// applies and no agent whitelist is consulted, even when an agent's `mesh__*` tool call
/// triggered the fire.
pub(crate) trait MeshHookSink: Send + Sync {
    fn fire(&self, event: HookEvent, extras: Vec<(&'static str, String)>, payload: Option<String>);
}

/// A cheap shared handle on the installed sink. Every mesh component holds a clone of
/// the same handle, so a sink set before or after the node starts is seen by all of them.
#[derive(Clone, Default)]
pub(crate) struct MeshHooks(Arc<ArcSwapOption<Arc<dyn MeshHookSink>>>);

impl MeshHooks {
    pub(crate) fn set(&self, sink: Arc<dyn MeshHookSink>) {
        self.0.store(Some(Arc::new(sink)));
    }

    pub(crate) fn clear(&self) {
        self.0.store(None);
    }

    pub(crate) fn current(&self) -> Option<Arc<dyn MeshHookSink>> {
        self.0.load_full().map(|sink| Arc::clone(&*sink))
    }

    pub(crate) fn same_handle(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    pub(crate) fn fire(&self, event: MeshEvent) {
        let Some(sink) = self.0.load_full() else {
            return;
        };
        let hook_event = event.hook_event();
        let allowed = allowed_envs(hook_event);
        let mut envs = event.envs();
        envs.retain(|(key, _)| allowed.contains(key));
        sink.fire(hook_event, envs, None);
    }
}

/// This node as `mesh.started` and `mesh.stopped` describe it.
pub(crate) struct NodeFacts {
    pub instance_id: String,
    pub destination: String,
    pub identity: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Routed {
    Envoy,
    Inbox,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BriefUpdateSource {
    User,
    Digest,
    Session,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AccessDecision {
    Granted,
    Denied,
}

impl AccessDecision {
    /// The status word the decision reply and the hook's `COYOTE_MESH_DECISION` both
    /// carry: `granted` or `denied`.
    pub(crate) fn wire_name(self) -> &'static str {
        match self {
            Self::Granted => "granted",
            Self::Denied => "denied",
        }
    }
}

pub(crate) enum MeshEvent {
    Started(NodeFacts),
    Stopped(NodeFacts),
    PeerDiscovered {
        destination: String,
        identity: String,
        name: Option<String>,
        hops: u8,
        protocol_version: u16,
        compatibility: Compatibility,
        change: PeerChange,
    },
    KnockReceived {
        identity: String,
        destination: String,
        name: Option<String>,
        intro: Option<String>,
        via: KnockVia,
    },
    TrustGranted {
        tier: Tier,
        identity: String,
        destination: Option<String>,
    },
    TrustRevoked {
        tier: Tier,
        identity: Option<String>,
        destination: Option<String>,
        reason: RevokeReason,
    },
    MessageReceived {
        kind: PeerKind,
        id: String,
        in_reply_to: Option<String>,
        identity: String,
        destination: String,
        title: Option<String>,
        via: PeerVia,
        routed: Routed,
    },
    MessageSent {
        kind: PeerKind,
        id: String,
        destination: Option<String>,
        via: PeerVia,
    },
    MessageFailed {
        kind: PeerKind,
        id: String,
        destination: Option<String>,
        class: &'static str,
        error: String,
    },
    BulletinReceived {
        id: String,
        identity: String,
        destination: String,
        title: Option<String>,
        via: PeerVia,
        /// The bulletin's `fields.presence` when it is one this node acts on: `leaving`
        /// on a farewell. `None` on every other bulletin.
        presence: Option<&'static str>,
    },
    BulletinSent {
        id: String,
        tally: BulletinTally,
    },
    BriefUpdated {
        source: BriefUpdateSource,
        chars: usize,
    },
    FetchServed {
        identity: String,
        destination: String,
        size: u64,
        hash_prefix: String,
    },
    AccessRequested {
        identity: String,
        destination: String,
        access_id: String,
        path_count: usize,
    },
    AccessDecided {
        identity: String,
        destination: String,
        access_id: String,
        decision: AccessDecision,
    },
    TaskReceived {
        id: String,
        identity: String,
        destination: String,
        expires_at_secs: Option<u64>,
        queue_depth: usize,
    },
    /// `profile` is always the owner-configured profile name the task matched, never the
    /// string the peer asked for.
    TaskAccepted {
        id: String,
        identity: String,
        destination: String,
        profile: String,
        session: SessionFlag,
        queue_depth: usize,
    },
    /// `profile` is `None` when no configured profile matched.
    TaskRefused {
        id: String,
        identity: String,
        destination: String,
        profile: Option<String>,
        reason: RefusalReason,
    },
    /// `session` is `None` when the record names no session it was accepted into.
    TaskStarted {
        id: String,
        identity: String,
        destination: String,
        profile: String,
        session: Option<SessionFlag>,
    },
    /// `failure` is `None` when the task answered.
    TaskFinished {
        id: String,
        identity: String,
        destination: String,
        profile: String,
        failure: Option<FailureReason>,
        duration_ms: u64,
        tokens: u64,
    },
    /// `duration_ms` is `None` when the task was cancelled before it started.
    TaskCancelled {
        id: String,
        identity: String,
        destination: String,
        profile: String,
        duration_ms: Option<u64>,
    },
    SteerHanded {
        identity: String,
        destination: String,
        id: String,
    },
    SteerAnswered {
        identity: String,
        destination: String,
        id: String,
        closer: Closer,
    },
    SteerOverBound {
        identity: String,
        destination: String,
        id: String,
        max: u32,
    },
}

const INSTANCE_ID: &str = "COYOTE_MESH_INSTANCE_ID";
const DESTINATION: &str = "COYOTE_MESH_DESTINATION";
const IDENTITY: &str = "COYOTE_MESH_IDENTITY";
const PEER_DESTINATION: &str = "COYOTE_MESH_PEER_DESTINATION";
const PEER_IDENTITY: &str = "COYOTE_MESH_PEER_IDENTITY";
const PEER_NAME: &str = "COYOTE_MESH_PEER_NAME";
const HOPS: &str = "COYOTE_MESH_HOPS";
const PEER_PROTOCOL_VERSION: &str = "COYOTE_MESH_PEER_PROTOCOL_VERSION";
const PEER_COMPATIBLE: &str = "COYOTE_MESH_PEER_COMPATIBLE";
const FIRST_SEEN: &str = "COYOTE_MESH_FIRST_SEEN";
const KNOCK_INTRO: &str = "COYOTE_MESH_KNOCK_INTRO";
const VIA: &str = "COYOTE_MESH_VIA";
const TRUST_TIER: &str = "COYOTE_MESH_TRUST_TIER";
const TRUST_REASON: &str = "COYOTE_MESH_TRUST_REASON";
const MESSAGE_KIND: &str = "COYOTE_MESH_MESSAGE_KIND";
const MESSAGE_ID: &str = "COYOTE_MESH_MESSAGE_ID";
const IN_REPLY_TO: &str = "COYOTE_MESH_IN_REPLY_TO";
const MESSAGE_TITLE: &str = "COYOTE_MESH_MESSAGE_TITLE";
const PRESENCE: &str = "COYOTE_MESH_PRESENCE";
const ROUTED: &str = "COYOTE_MESH_ROUTED";
const ERROR_CLASS: &str = "COYOTE_MESH_ERROR_CLASS";
const ERROR: &str = "COYOTE_MESH_ERROR";
const RECIPIENTS: &str = "COYOTE_MESH_RECIPIENTS";
const DELIVERED: &str = "COYOTE_MESH_DELIVERED";
const STORED: &str = "COYOTE_MESH_STORED";
const UNREACHABLE: &str = "COYOTE_MESH_UNREACHABLE";
const REFUSED: &str = "COYOTE_MESH_REFUSED";
const THROTTLED: &str = "COYOTE_MESH_THROTTLED";
const RETRY_LATER: &str = "COYOTE_MESH_RETRY_LATER";
const BRIEF_SOURCE: &str = "COYOTE_MESH_BRIEF_SOURCE";
const BRIEF_CHARS: &str = "COYOTE_MESH_BRIEF_CHARS";
const SIZE: &str = "COYOTE_MESH_SIZE";
const HASH_PREFIX: &str = "COYOTE_MESH_HASH_PREFIX";
const ACCESS_ID: &str = "COYOTE_MESH_ACCESS_ID";
const PATH_COUNT: &str = "COYOTE_MESH_PATH_COUNT";
const DECISION: &str = "COYOTE_MESH_DECISION";
const TASK_ID: &str = "COYOTE_MESH_TASK_ID";
const TASK_PROFILE: &str = "COYOTE_MESH_TASK_PROFILE";
const TASK_SESSION: &str = "COYOTE_MESH_TASK_SESSION";
const TASK_EXPIRES_AT_SECS: &str = "COYOTE_MESH_TASK_EXPIRES_AT_SECS";
const QUEUE_DEPTH: &str = "COYOTE_MESH_QUEUE_DEPTH";
const TASK_REFUSAL: &str = "COYOTE_MESH_TASK_REFUSAL";
const TASK_OUTCOME: &str = "COYOTE_MESH_TASK_OUTCOME";
const TASK_FAILURE: &str = "COYOTE_MESH_TASK_FAILURE";
const TASK_DURATION_MS: &str = "COYOTE_MESH_TASK_DURATION_MS";
const TASK_TOKENS: &str = "COYOTE_MESH_TASK_TOKENS";
const CLOSER: &str = "COYOTE_MESH_CLOSER";
const STEER_MAX: &str = "COYOTE_MESH_MAX";

const ERROR_MAX_CHARS: usize = 512;

const NODE_ENVS: &[&str] = &[INSTANCE_ID, DESTINATION, IDENTITY];

/// Every env each event may set. `fire` drops anything else, and the tests hold
/// `MeshEvent::envs` to exactly these keys.
pub(crate) const MESH_HOOK_ENVS: &[(HookEvent, &[&str])] = &[
    (HookEvent::MeshStarted, NODE_ENVS),
    (HookEvent::MeshStopped, NODE_ENVS),
    (
        HookEvent::MeshPeerDiscovered,
        &[
            PEER_DESTINATION,
            PEER_IDENTITY,
            PEER_NAME,
            HOPS,
            PEER_PROTOCOL_VERSION,
            PEER_COMPATIBLE,
            FIRST_SEEN,
        ],
    ),
    (
        HookEvent::MeshKnockReceived,
        &[PEER_IDENTITY, PEER_DESTINATION, PEER_NAME, KNOCK_INTRO, VIA],
    ),
    (
        HookEvent::MeshTrustGranted,
        &[TRUST_TIER, PEER_IDENTITY, PEER_DESTINATION],
    ),
    (
        HookEvent::MeshTrustRevoked,
        &[TRUST_TIER, PEER_IDENTITY, PEER_DESTINATION, TRUST_REASON],
    ),
    (
        HookEvent::MeshMessageReceived,
        &[
            MESSAGE_KIND,
            MESSAGE_ID,
            IN_REPLY_TO,
            PEER_IDENTITY,
            PEER_DESTINATION,
            MESSAGE_TITLE,
            VIA,
            ROUTED,
        ],
    ),
    (
        HookEvent::MeshMessageSent,
        &[MESSAGE_KIND, MESSAGE_ID, PEER_DESTINATION, VIA],
    ),
    (
        HookEvent::MeshMessageFailed,
        &[
            MESSAGE_KIND,
            MESSAGE_ID,
            PEER_DESTINATION,
            ERROR_CLASS,
            ERROR,
        ],
    ),
    (
        HookEvent::MeshBulletinReceived,
        &[
            MESSAGE_KIND,
            MESSAGE_ID,
            PEER_IDENTITY,
            PEER_DESTINATION,
            MESSAGE_TITLE,
            VIA,
            PRESENCE,
        ],
    ),
    (
        HookEvent::MeshBulletinSent,
        &[
            MESSAGE_ID,
            RECIPIENTS,
            DELIVERED,
            STORED,
            UNREACHABLE,
            REFUSED,
            THROTTLED,
            RETRY_LATER,
        ],
    ),
    (HookEvent::MeshBriefUpdated, &[BRIEF_SOURCE, BRIEF_CHARS]),
    (
        HookEvent::MeshFetchServed,
        &[PEER_IDENTITY, PEER_DESTINATION, SIZE, HASH_PREFIX],
    ),
    (
        HookEvent::MeshAccessRequested,
        &[PEER_IDENTITY, PEER_DESTINATION, ACCESS_ID, PATH_COUNT],
    ),
    (
        HookEvent::MeshAccessDecided,
        &[PEER_IDENTITY, PEER_DESTINATION, ACCESS_ID, DECISION],
    ),
    (
        HookEvent::MeshTaskReceived,
        &[
            TASK_ID,
            PEER_IDENTITY,
            PEER_DESTINATION,
            TASK_EXPIRES_AT_SECS,
            QUEUE_DEPTH,
        ],
    ),
    (
        HookEvent::MeshTaskAccepted,
        &[
            TASK_ID,
            PEER_IDENTITY,
            PEER_DESTINATION,
            TASK_PROFILE,
            TASK_SESSION,
            QUEUE_DEPTH,
        ],
    ),
    (
        HookEvent::MeshTaskRefused,
        &[
            TASK_ID,
            PEER_IDENTITY,
            PEER_DESTINATION,
            TASK_PROFILE,
            TASK_REFUSAL,
        ],
    ),
    (
        HookEvent::MeshTaskStarted,
        &[
            TASK_ID,
            PEER_IDENTITY,
            PEER_DESTINATION,
            TASK_PROFILE,
            TASK_SESSION,
        ],
    ),
    (
        HookEvent::MeshTaskFinished,
        &[
            TASK_ID,
            PEER_IDENTITY,
            PEER_DESTINATION,
            TASK_PROFILE,
            TASK_OUTCOME,
            TASK_FAILURE,
            TASK_DURATION_MS,
            TASK_TOKENS,
        ],
    ),
    (
        HookEvent::MeshTaskCancelled,
        &[
            TASK_ID,
            PEER_IDENTITY,
            PEER_DESTINATION,
            TASK_PROFILE,
            TASK_DURATION_MS,
        ],
    ),
    (
        HookEvent::MeshSteerHanded,
        &[PEER_IDENTITY, PEER_DESTINATION, MESSAGE_ID],
    ),
    (
        HookEvent::MeshSteerAnswered,
        &[PEER_IDENTITY, PEER_DESTINATION, MESSAGE_ID, CLOSER],
    ),
    (
        HookEvent::MeshSteerOverBound,
        &[PEER_IDENTITY, PEER_DESTINATION, MESSAGE_ID, STEER_MAX],
    ),
];

fn allowed_envs(event: HookEvent) -> &'static [&'static str] {
    MESH_HOOK_ENVS
        .iter()
        .find(|(known, _)| *known == event)
        .map_or(&[], |(_, keys)| keys)
}

fn peer_via(via: PeerVia) -> &'static str {
    match via {
        PeerVia::Direct => "direct",
        PeerVia::StoreAndForward => "store-and-forward",
    }
}

fn knock_via(via: KnockVia) -> &'static str {
    match via {
        KnockVia::Direct => "direct",
        KnockVia::StoreAndForward => "store-and-forward",
    }
}

fn closer_name(closer: Closer) -> &'static str {
    match closer {
        Closer::Owner => "user",
        Closer::Model => "model",
        Closer::Envoy => "envoy",
    }
}

fn push_text(
    envs: &mut Vec<(&'static str, String)>,
    key: &'static str,
    text: Option<&str>,
    max_chars: usize,
) {
    if let Some(text) = text.and_then(|text| display_text(text, max_chars)) {
        envs.push((key, text));
    }
}

fn push_opt(envs: &mut Vec<(&'static str, String)>, key: &'static str, value: Option<String>) {
    if let Some(value) = value {
        envs.push((key, value));
    }
}

fn push_task(envs: &mut Vec<(&'static str, String)>, id: &str, identity: &str, destination: &str) {
    envs.push((TASK_ID, id.to_string()));
    envs.push((PEER_IDENTITY, identity.to_string()));
    envs.push((PEER_DESTINATION, destination.to_string()));
}

impl MeshEvent {
    pub(crate) fn hook_event(&self) -> HookEvent {
        match self {
            Self::Started(_) => HookEvent::MeshStarted,
            Self::Stopped(_) => HookEvent::MeshStopped,
            Self::PeerDiscovered { .. } => HookEvent::MeshPeerDiscovered,
            Self::KnockReceived { .. } => HookEvent::MeshKnockReceived,
            Self::TrustGranted { .. } => HookEvent::MeshTrustGranted,
            Self::TrustRevoked { .. } => HookEvent::MeshTrustRevoked,
            Self::MessageReceived { .. } => HookEvent::MeshMessageReceived,
            Self::MessageSent { .. } => HookEvent::MeshMessageSent,
            Self::MessageFailed { .. } => HookEvent::MeshMessageFailed,
            Self::BulletinReceived { .. } => HookEvent::MeshBulletinReceived,
            Self::BulletinSent { .. } => HookEvent::MeshBulletinSent,
            Self::BriefUpdated { .. } => HookEvent::MeshBriefUpdated,
            Self::FetchServed { .. } => HookEvent::MeshFetchServed,
            Self::AccessRequested { .. } => HookEvent::MeshAccessRequested,
            Self::AccessDecided { .. } => HookEvent::MeshAccessDecided,
            Self::TaskReceived { .. } => HookEvent::MeshTaskReceived,
            Self::TaskAccepted { .. } => HookEvent::MeshTaskAccepted,
            Self::TaskRefused { .. } => HookEvent::MeshTaskRefused,
            Self::TaskStarted { .. } => HookEvent::MeshTaskStarted,
            Self::TaskFinished { .. } => HookEvent::MeshTaskFinished,
            Self::TaskCancelled { .. } => HookEvent::MeshTaskCancelled,
            Self::SteerHanded { .. } => HookEvent::MeshSteerHanded,
            Self::SteerAnswered { .. } => HookEvent::MeshSteerAnswered,
            Self::SteerOverBound { .. } => HookEvent::MeshSteerOverBound,
        }
    }

    /// An `Option` that is `None` sets nothing.
    pub(crate) fn envs(&self) -> Vec<(&'static str, String)> {
        let mut envs = Vec::new();
        match self {
            Self::Started(node) | Self::Stopped(node) => {
                envs.push((INSTANCE_ID, node.instance_id.clone()));
                envs.push((DESTINATION, node.destination.clone()));
                envs.push((IDENTITY, node.identity.clone()));
            }
            Self::PeerDiscovered {
                destination,
                identity,
                name,
                hops,
                protocol_version,
                compatibility,
                change,
            } => {
                envs.push((PEER_DESTINATION, destination.clone()));
                envs.push((PEER_IDENTITY, identity.clone()));
                push_text(
                    &mut envs,
                    PEER_NAME,
                    name.as_deref(),
                    DISPLAY_NAME_MAX_CHARS,
                );
                envs.push((HOPS, hops.to_string()));
                envs.push((PEER_PROTOCOL_VERSION, protocol_version.to_string()));
                envs.push((
                    PEER_COMPATIBLE,
                    (*compatibility == Compatibility::Compatible).to_string(),
                ));
                envs.push((FIRST_SEEN, (*change == PeerChange::Added).to_string()));
            }
            Self::KnockReceived {
                identity,
                destination,
                name,
                intro,
                via,
            } => {
                envs.push((PEER_IDENTITY, identity.clone()));
                envs.push((PEER_DESTINATION, destination.clone()));
                push_text(
                    &mut envs,
                    PEER_NAME,
                    name.as_deref(),
                    DISPLAY_NAME_MAX_CHARS,
                );
                push_text(
                    &mut envs,
                    KNOCK_INTRO,
                    intro.as_deref(),
                    KNOCK_INTRO_MAX_CHARS,
                );
                envs.push((VIA, knock_via(*via).to_string()));
            }
            Self::TrustGranted {
                tier,
                identity,
                destination,
            } => {
                envs.push((TRUST_TIER, tier.as_str().to_string()));
                envs.push((PEER_IDENTITY, identity.clone()));
                push_opt(&mut envs, PEER_DESTINATION, destination.clone());
            }
            Self::TrustRevoked {
                tier,
                identity,
                destination,
                reason,
            } => {
                envs.push((TRUST_TIER, tier.as_str().to_string()));
                push_opt(&mut envs, PEER_IDENTITY, identity.clone());
                push_opt(&mut envs, PEER_DESTINATION, destination.clone());
                envs.push((TRUST_REASON, reason.as_str().to_string()));
            }
            Self::MessageReceived {
                kind,
                id,
                in_reply_to,
                identity,
                destination,
                title,
                via,
                routed,
            } => {
                envs.push((MESSAGE_KIND, kind.to_string()));
                envs.push((MESSAGE_ID, id.clone()));
                push_opt(&mut envs, IN_REPLY_TO, in_reply_to.clone());
                envs.push((PEER_IDENTITY, identity.clone()));
                envs.push((PEER_DESTINATION, destination.clone()));
                push_text(
                    &mut envs,
                    MESSAGE_TITLE,
                    title.as_deref(),
                    PEER_TITLE_MAX_CHARS,
                );
                envs.push((VIA, peer_via(*via).to_string()));
                let routed = match routed {
                    Routed::Envoy => "envoy",
                    Routed::Inbox => "inbox",
                };
                envs.push((ROUTED, routed.to_string()));
            }
            Self::MessageSent {
                kind,
                id,
                destination,
                via,
            } => {
                envs.push((MESSAGE_KIND, kind.to_string()));
                envs.push((MESSAGE_ID, id.clone()));
                push_opt(&mut envs, PEER_DESTINATION, destination.clone());
                envs.push((VIA, peer_via(*via).to_string()));
            }
            Self::MessageFailed {
                kind,
                id,
                destination,
                class,
                error,
            } => {
                envs.push((MESSAGE_KIND, kind.to_string()));
                envs.push((MESSAGE_ID, id.clone()));
                push_opt(&mut envs, PEER_DESTINATION, destination.clone());
                envs.push((ERROR_CLASS, class.to_string()));
                push_text(&mut envs, ERROR, Some(error.as_str()), ERROR_MAX_CHARS);
            }
            Self::BulletinReceived {
                id,
                identity,
                destination,
                title,
                via,
                presence,
            } => {
                envs.push((MESSAGE_KIND, PeerKind::Bulletin.to_string()));
                envs.push((MESSAGE_ID, id.clone()));
                envs.push((PEER_IDENTITY, identity.clone()));
                envs.push((PEER_DESTINATION, destination.clone()));
                push_text(
                    &mut envs,
                    MESSAGE_TITLE,
                    title.as_deref(),
                    PEER_TITLE_MAX_CHARS,
                );
                envs.push((VIA, peer_via(*via).to_string()));
                push_opt(&mut envs, PRESENCE, presence.map(str::to_string));
            }
            Self::BulletinSent { id, tally } => {
                envs.push((MESSAGE_ID, id.clone()));
                envs.push((RECIPIENTS, tally.recipients.to_string()));
                envs.push((DELIVERED, tally.delivered.to_string()));
                envs.push((STORED, tally.stored.to_string()));
                envs.push((UNREACHABLE, tally.unreachable.to_string()));
                envs.push((REFUSED, tally.refused.to_string()));
                envs.push((THROTTLED, tally.throttled.to_string()));
                envs.push((RETRY_LATER, tally.retry_later.to_string()));
            }
            Self::BriefUpdated { source, chars } => {
                let source = match source {
                    BriefUpdateSource::User => "user",
                    BriefUpdateSource::Digest => "digest",
                    BriefUpdateSource::Session => "session",
                };
                envs.push((BRIEF_SOURCE, source.to_string()));
                envs.push((BRIEF_CHARS, chars.to_string()));
            }
            Self::FetchServed {
                identity,
                destination,
                size,
                hash_prefix,
            } => {
                envs.push((PEER_IDENTITY, identity.clone()));
                envs.push((PEER_DESTINATION, destination.clone()));
                envs.push((SIZE, size.to_string()));
                envs.push((HASH_PREFIX, hash_prefix.clone()));
            }
            Self::AccessRequested {
                identity,
                destination,
                access_id,
                path_count,
            } => {
                envs.push((PEER_IDENTITY, identity.clone()));
                envs.push((PEER_DESTINATION, destination.clone()));
                envs.push((ACCESS_ID, access_id.clone()));
                envs.push((PATH_COUNT, path_count.to_string()));
            }
            Self::AccessDecided {
                identity,
                destination,
                access_id,
                decision,
            } => {
                envs.push((PEER_IDENTITY, identity.clone()));
                envs.push((PEER_DESTINATION, destination.clone()));
                envs.push((ACCESS_ID, access_id.clone()));
                envs.push((DECISION, decision.wire_name().to_string()));
            }
            Self::TaskReceived {
                id,
                identity,
                destination,
                expires_at_secs,
                queue_depth,
            } => {
                push_task(&mut envs, id, identity, destination);
                push_opt(
                    &mut envs,
                    TASK_EXPIRES_AT_SECS,
                    expires_at_secs.map(|secs| secs.to_string()),
                );
                envs.push((QUEUE_DEPTH, queue_depth.to_string()));
            }
            Self::TaskAccepted {
                id,
                identity,
                destination,
                profile,
                session,
                queue_depth,
            } => {
                push_task(&mut envs, id, identity, destination);
                envs.push((TASK_PROFILE, profile.clone()));
                envs.push((TASK_SESSION, session.as_str().to_string()));
                envs.push((QUEUE_DEPTH, queue_depth.to_string()));
            }
            Self::TaskRefused {
                id,
                identity,
                destination,
                profile,
                reason,
            } => {
                push_task(&mut envs, id, identity, destination);
                push_opt(&mut envs, TASK_PROFILE, profile.clone());
                envs.push((TASK_REFUSAL, reason.as_str().to_string()));
            }
            Self::TaskStarted {
                id,
                identity,
                destination,
                profile,
                session,
            } => {
                push_task(&mut envs, id, identity, destination);
                envs.push((TASK_PROFILE, profile.clone()));
                push_opt(
                    &mut envs,
                    TASK_SESSION,
                    session.map(|session| session.as_str().to_string()),
                );
            }
            Self::TaskFinished {
                id,
                identity,
                destination,
                profile,
                failure,
                duration_ms,
                tokens,
            } => {
                push_task(&mut envs, id, identity, destination);
                envs.push((TASK_PROFILE, profile.clone()));
                let outcome = if failure.is_some() {
                    "failed"
                } else {
                    "answered"
                };
                envs.push((TASK_OUTCOME, outcome.to_string()));
                push_opt(
                    &mut envs,
                    TASK_FAILURE,
                    failure.map(|failure| failure.as_str().to_string()),
                );
                envs.push((TASK_DURATION_MS, duration_ms.to_string()));
                envs.push((TASK_TOKENS, tokens.to_string()));
            }
            Self::TaskCancelled {
                id,
                identity,
                destination,
                profile,
                duration_ms,
            } => {
                push_task(&mut envs, id, identity, destination);
                envs.push((TASK_PROFILE, profile.clone()));
                push_opt(
                    &mut envs,
                    TASK_DURATION_MS,
                    duration_ms.map(|ms| ms.to_string()),
                );
            }
            Self::SteerHanded {
                identity,
                destination,
                id,
            } => {
                envs.push((PEER_IDENTITY, identity.clone()));
                envs.push((PEER_DESTINATION, destination.clone()));
                envs.push((MESSAGE_ID, id.clone()));
            }
            Self::SteerAnswered {
                identity,
                destination,
                id,
                closer,
            } => {
                envs.push((PEER_IDENTITY, identity.clone()));
                envs.push((PEER_DESTINATION, destination.clone()));
                envs.push((MESSAGE_ID, id.clone()));
                envs.push((CLOSER, closer_name(*closer).to_string()));
            }
            Self::SteerOverBound {
                identity,
                destination,
                id,
                max,
            } => {
                envs.push((PEER_IDENTITY, identity.clone()));
                envs.push((PEER_DESTINATION, destination.clone()));
                envs.push((MESSAGE_ID, id.clone()));
                envs.push((STEER_MAX, max.to_string()));
            }
        }
        envs
    }
}

/// The trust store's observer: each grant and revocation becomes a `mesh.trust.*` event.
/// A destination hash that is not canonical is dropped rather than forwarded. Only this
/// process's own mutations arrive here; a change another process made to the shared
/// `trust.yaml` fired its events there.
pub(crate) struct TrustHookObserver(pub(crate) MeshHooks);

impl TrustObserver for TrustHookObserver {
    fn granted(&self, event: TrustGranted) {
        self.0.fire(MeshEvent::TrustGranted {
            tier: event.tier,
            identity: event.identity_hash,
            destination: event.destination_hash.as_deref().and_then(canonical_hash),
        });
    }

    fn revoked(&self, event: TrustRevoked) {
        self.0.fire(MeshEvent::TrustRevoked {
            tier: event.tier,
            identity: event.identity_hash,
            destination: event.destination_hash.as_deref().and_then(canonical_hash),
            reason: event.reason,
        });
    }
}

#[cfg(test)]
pub(crate) type RecordedFire = (HookEvent, Vec<(&'static str, String)>);

/// Keeps every fire it is handed, for tests at the fire sites.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct RecordingHookSink(parking_lot::Mutex<Vec<RecordedFire>>);

#[cfg(test)]
impl RecordingHookSink {
    pub(crate) fn attach(hooks: &MeshHooks) -> Arc<Self> {
        let sink = Arc::new(Self::default());
        hooks.set(Arc::clone(&sink) as Arc<dyn MeshHookSink>);
        sink
    }

    pub(crate) fn drain(&self) -> Vec<RecordedFire> {
        std::mem::take(&mut *self.0.lock())
    }

    pub(crate) fn snapshot(&self) -> Vec<RecordedFire> {
        self.0.lock().clone()
    }
}

#[cfg(test)]
impl MeshHookSink for RecordingHookSink {
    fn fire(&self, event: HookEvent, extras: Vec<(&'static str, String)>, payload: Option<String>) {
        assert!(payload.is_none(), "mesh events carry no payload");
        self.0.lock().push((event, extras));
    }
}

/// The value of `key` in one recorded fire.
#[cfg(test)]
pub(crate) fn env_value<'a>(envs: &'a [(&'static str, String)], key: &str) -> Option<&'a str> {
    envs.iter()
        .find(|(known, _)| *known == key)
        .map(|(_, value)| value.as_str())
}

/// Drains the sink, asserting it holds exactly one fire of `event`, and returns its envs.
#[cfg(test)]
pub(crate) fn one_fire(sink: &RecordingHookSink, event: HookEvent) -> Vec<(&'static str, String)> {
    let mut fired = sink.drain();
    assert_eq!(fired.len(), 1, "{fired:?}");
    let (fired_event, envs) = fired.remove(0);
    assert_eq!(fired_event, event);
    envs
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::destination_address;
    use crate::mesh::identity::fingerprint;
    use crate::mesh::request::NAME_HASH_LEN;
    use lxmf_core::identity::PrivateIdentity;
    use rns_transport::identity_bridge::to_transport_private_identity;
    use std::collections::BTreeSet;

    /// One event per variant with every `Option` set, all hashes derived from `identity`.
    fn fixtures(identity: &PrivateIdentity) -> Vec<MeshEvent> {
        let fingerprint = fingerprint(identity);
        let destination = destination_address(
            &[7u8; NAME_HASH_LEN],
            to_transport_private_identity(identity).address_hash(),
        )
        .to_hex_string();
        let node = || NodeFacts {
            instance_id: "inst-1".to_string(),
            destination: destination.clone(),
            identity: fingerprint.clone(),
        };
        vec![
            MeshEvent::Started(node()),
            MeshEvent::Stopped(node()),
            MeshEvent::PeerDiscovered {
                destination: destination.clone(),
                identity: fingerprint.clone(),
                name: Some("Bea".to_string()),
                hops: 2,
                protocol_version: 1,
                compatibility: Compatibility::Compatible,
                change: PeerChange::Added,
            },
            MeshEvent::KnockReceived {
                identity: fingerprint.clone(),
                destination: destination.clone(),
                name: Some("Bea".to_string()),
                intro: Some("hello".to_string()),
                via: KnockVia::Direct,
            },
            MeshEvent::TrustGranted {
                tier: Tier::Destination,
                identity: fingerprint.clone(),
                destination: Some(destination.clone()),
            },
            MeshEvent::TrustRevoked {
                tier: Tier::Destination,
                identity: Some(fingerprint.clone()),
                destination: Some(destination.clone()),
                reason: RevokeReason::Prune,
            },
            MeshEvent::MessageReceived {
                kind: PeerKind::Reply,
                id: "m-1".to_string(),
                in_reply_to: Some("q-1".to_string()),
                identity: fingerprint.clone(),
                destination: destination.clone(),
                title: Some("Re: plan".to_string()),
                via: PeerVia::StoreAndForward,
                routed: Routed::Inbox,
            },
            MeshEvent::MessageSent {
                kind: PeerKind::Ask,
                id: "m-2".to_string(),
                destination: Some(destination.clone()),
                via: PeerVia::Direct,
            },
            MeshEvent::MessageFailed {
                kind: PeerKind::Message,
                id: "m-3".to_string(),
                destination: Some(destination.clone()),
                class: "not_trusted",
                error: "not trusted".to_string(),
            },
            MeshEvent::BulletinReceived {
                id: "b-1".to_string(),
                identity: fingerprint.clone(),
                destination: destination.clone(),
                title: Some("news".to_string()),
                via: PeerVia::Direct,
                presence: Some(crate::mesh::message::PRESENCE_LEAVING),
            },
            MeshEvent::BulletinSent {
                id: "b-2".to_string(),
                tally: BulletinTally {
                    recipients: 6,
                    delivered: 1,
                    stored: 1,
                    unreachable: 1,
                    refused: 1,
                    throttled: 1,
                    retry_later: 1,
                },
            },
            MeshEvent::BriefUpdated {
                source: BriefUpdateSource::Digest,
                chars: 42,
            },
            MeshEvent::FetchServed {
                identity: fingerprint.clone(),
                destination: destination.clone(),
                size: 1_024,
                hash_prefix: "0123456789abcdef".to_string(),
            },
            MeshEvent::AccessRequested {
                identity: fingerprint.clone(),
                destination: destination.clone(),
                access_id: "a-1".to_string(),
                path_count: 3,
            },
            MeshEvent::AccessDecided {
                identity: fingerprint.clone(),
                destination: destination.clone(),
                access_id: "a-1".to_string(),
                decision: AccessDecision::Granted,
            },
            MeshEvent::TaskReceived {
                id: "t-1".to_string(),
                identity: fingerprint.clone(),
                destination: destination.clone(),
                expires_at_secs: Some(1_700_000_000),
                queue_depth: 2,
            },
            MeshEvent::TaskAccepted {
                id: "t-1".to_string(),
                identity: fingerprint.clone(),
                destination: destination.clone(),
                profile: "review".to_string(),
                session: SessionFlag::Resumed,
                queue_depth: 1,
            },
            MeshEvent::TaskRefused {
                id: "t-2".to_string(),
                identity: fingerprint.clone(),
                destination: destination.clone(),
                profile: Some("review".to_string()),
                reason: RefusalReason::WorkQueueFull,
            },
            MeshEvent::TaskStarted {
                id: "t-1".to_string(),
                identity: fingerprint.clone(),
                destination: destination.clone(),
                profile: "review".to_string(),
                session: Some(SessionFlag::Fresh),
            },
            MeshEvent::TaskFinished {
                id: "t-1".to_string(),
                identity: fingerprint.clone(),
                destination: destination.clone(),
                profile: "review".to_string(),
                failure: Some(FailureReason::RunTimeout),
                duration_ms: 1_500,
                tokens: 900,
            },
            MeshEvent::TaskCancelled {
                id: "t-3".to_string(),
                identity: fingerprint.clone(),
                destination: destination.clone(),
                profile: "review".to_string(),
                duration_ms: Some(250),
            },
            MeshEvent::SteerHanded {
                identity: fingerprint.clone(),
                destination: destination.clone(),
                id: "s-1".to_string(),
            },
            MeshEvent::SteerAnswered {
                identity: fingerprint.clone(),
                destination: destination.clone(),
                id: "s-1".to_string(),
                closer: Closer::Model,
            },
            MeshEvent::SteerOverBound {
                identity: fingerprint.clone(),
                destination: destination.clone(),
                id: "s-2".to_string(),
                max: 4,
            },
        ]
    }

    fn keys(envs: &[(&'static str, String)]) -> BTreeSet<&'static str> {
        envs.iter().map(|(key, _)| *key).collect()
    }

    #[test]
    fn every_event_maps_to_its_own_mesh_hook_and_exactly_its_allowed_envs() {
        let identity = PrivateIdentity::from_private_key_bytes(&[9u8; 64]).unwrap();
        let fixtures = fixtures(&identity);
        assert_eq!(fixtures.len(), MESH_HOOK_ENVS.len());
        assert_eq!(fixtures.len(), 24);

        let mut seen = BTreeSet::new();
        for event in &fixtures {
            let hook_event = event.hook_event();
            assert!(
                hook_event.as_str().starts_with("mesh."),
                "{}",
                hook_event.as_str()
            );
            assert!(
                seen.insert(hook_event.as_str()),
                "{} twice",
                hook_event.as_str()
            );
            let expected: BTreeSet<&str> = allowed_envs(hook_event).iter().copied().collect();
            assert!(
                !expected.is_empty(),
                "{} has no allow-list row",
                hook_event.as_str()
            );
            assert_eq!(
                keys(&event.envs()),
                expected,
                "{} envs drifted from MESH_HOOK_ENVS",
                hook_event.as_str()
            );
        }
        for (event, _) in MESH_HOOK_ENVS {
            assert!(
                crate::hooks::HookEvent::ALL.contains(event),
                "{} is not in HookEvent::ALL",
                event.as_str()
            );
        }
    }

    #[test]
    fn no_env_value_carries_the_private_key() {
        let identity = PrivateIdentity::from_private_key_bytes(&[9u8; 64]).unwrap();
        let private_hex = identity.to_hex_string();
        let public = fingerprint(&identity);
        assert_eq!(private_hex.len(), 128);
        let windows: Vec<&str> = (0..=private_hex.len() - 8)
            .map(|at| &private_hex[at..at + 8])
            .filter(|window| !public.contains(window))
            .collect();
        assert!(!windows.is_empty());

        for event in fixtures(&identity) {
            for (key, value) in event.envs() {
                assert!(!value.contains(&private_hex), "{key} carries the key");
                for window in &windows {
                    assert!(
                        !value.contains(window),
                        "{key}={value} carries {window} of the private key"
                    );
                }
            }
        }
    }

    #[test]
    fn task_events_set_exactly_their_keys_and_none_names_task_content() {
        let identity = PrivateIdentity::from_private_key_bytes(&[9u8; 64]).unwrap();
        let common = [
            "COYOTE_MESH_TASK_ID",
            "COYOTE_MESH_PEER_IDENTITY",
            "COYOTE_MESH_PEER_DESTINATION",
        ];
        let expected: [(&str, &[&str]); 6] = [
            (
                "mesh.task.received",
                &[
                    "COYOTE_MESH_TASK_EXPIRES_AT_SECS",
                    "COYOTE_MESH_QUEUE_DEPTH",
                ],
            ),
            (
                "mesh.task.accepted",
                &[
                    "COYOTE_MESH_TASK_PROFILE",
                    "COYOTE_MESH_TASK_SESSION",
                    "COYOTE_MESH_QUEUE_DEPTH",
                ],
            ),
            (
                "mesh.task.refused",
                &["COYOTE_MESH_TASK_PROFILE", "COYOTE_MESH_TASK_REFUSAL"],
            ),
            (
                "mesh.task.started",
                &["COYOTE_MESH_TASK_PROFILE", "COYOTE_MESH_TASK_SESSION"],
            ),
            (
                "mesh.task.finished",
                &[
                    "COYOTE_MESH_TASK_PROFILE",
                    "COYOTE_MESH_TASK_OUTCOME",
                    "COYOTE_MESH_TASK_FAILURE",
                    "COYOTE_MESH_TASK_DURATION_MS",
                    "COYOTE_MESH_TASK_TOKENS",
                ],
            ),
            (
                "mesh.task.cancelled",
                &["COYOTE_MESH_TASK_PROFILE", "COYOTE_MESH_TASK_DURATION_MS"],
            ),
        ];
        let task_rows: Vec<_> = MESH_HOOK_ENVS
            .iter()
            .filter(|(event, _)| event.as_str().starts_with("mesh.task."))
            .collect();
        assert_eq!(task_rows.len(), expected.len());
        for (name, own) in expected {
            let (event, row) = task_rows
                .iter()
                .find(|(event, _)| event.as_str() == name)
                .unwrap_or_else(|| panic!("{name} has no allow-list row"));
            let want: BTreeSet<&str> = common.iter().chain(own).copied().collect();
            let got: BTreeSet<&str> = row.iter().copied().collect();
            assert_eq!(got, want, "{name}");
            let fixture = fixtures(&identity)
                .into_iter()
                .find(|fixture| fixture.hook_event() == *event)
                .unwrap();
            assert_eq!(keys(&fixture.envs()), want, "{name}");
            for key in row.iter() {
                for banned in [
                    "CONTENT", "PARAM", "PATH", "ARTIFACT", "PROGRESS", "TITLE", "TEXT", "OUTPUT",
                ] {
                    assert!(!key.contains(banned), "{name} sets {key}");
                }
            }
        }
    }

    #[test]
    fn task_events_omit_unset_options() {
        let envs = MeshEvent::TaskReceived {
            id: "t-1".to_string(),
            identity: "id".to_string(),
            destination: "dest".to_string(),
            expires_at_secs: None,
            queue_depth: 0,
        }
        .envs();
        assert_eq!(env_value(&envs, TASK_EXPIRES_AT_SECS), None);
        assert_eq!(env_value(&envs, QUEUE_DEPTH), Some("0"));

        let envs = MeshEvent::TaskRefused {
            id: "t-2".to_string(),
            identity: "id".to_string(),
            destination: "dest".to_string(),
            profile: None,
            reason: RefusalReason::NoProfile,
        }
        .envs();
        assert_eq!(env_value(&envs, TASK_PROFILE), None);
        assert_eq!(env_value(&envs, TASK_REFUSAL), Some("no_profile"));

        let envs = MeshEvent::TaskFinished {
            id: "t-1".to_string(),
            identity: "id".to_string(),
            destination: "dest".to_string(),
            profile: "review".to_string(),
            failure: None,
            duration_ms: 10,
            tokens: 20,
        }
        .envs();
        assert_eq!(env_value(&envs, TASK_OUTCOME), Some("answered"));
        assert_eq!(env_value(&envs, TASK_FAILURE), None);

        let envs = MeshEvent::TaskFinished {
            id: "t-1".to_string(),
            identity: "id".to_string(),
            destination: "dest".to_string(),
            profile: "review".to_string(),
            failure: Some(FailureReason::Cancelled),
            duration_ms: 10,
            tokens: 20,
        }
        .envs();
        assert_eq!(env_value(&envs, TASK_OUTCOME), Some("failed"));
        assert_eq!(env_value(&envs, TASK_FAILURE), Some("cancelled"));

        let envs = MeshEvent::TaskCancelled {
            id: "t-3".to_string(),
            identity: "id".to_string(),
            destination: "dest".to_string(),
            profile: "review".to_string(),
            duration_ms: None,
        }
        .envs();
        assert_eq!(env_value(&envs, TASK_DURATION_MS), None);
        assert_eq!(env_value(&envs, TASK_PROFILE), Some("review"));

        let envs = MeshEvent::TaskStarted {
            id: "t-1".to_string(),
            identity: "id".to_string(),
            destination: "dest".to_string(),
            profile: "review".to_string(),
            session: None,
        }
        .envs();
        assert_eq!(env_value(&envs, TASK_SESSION), None);
        assert_eq!(env_value(&envs, TASK_PROFILE), Some("review"));
    }

    #[test]
    fn optional_envs_are_omitted_and_peer_text_is_cleaned() {
        let envs = MeshEvent::KnockReceived {
            identity: "id".to_string(),
            destination: "dest".to_string(),
            name: None,
            intro: Some(" \u{1b}[31mhi\u{202E} there\r\n".to_string()),
            via: KnockVia::StoreAndForward,
        }
        .envs();
        assert_eq!(env_value(&envs, PEER_NAME), None);
        assert_eq!(env_value(&envs, KNOCK_INTRO), Some("hi there"));
        assert_eq!(env_value(&envs, VIA), Some("store-and-forward"));

        let envs = MeshEvent::TrustRevoked {
            tier: Tier::Identity,
            identity: Some("id".to_string()),
            destination: None,
            reason: RevokeReason::Block,
        }
        .envs();
        assert_eq!(env_value(&envs, TRUST_TIER), Some("identity"));
        assert_eq!(env_value(&envs, PEER_DESTINATION), None);
        assert_eq!(env_value(&envs, TRUST_REASON), Some("block"));

        let envs = MeshEvent::PeerDiscovered {
            destination: "dest".to_string(),
            identity: "id".to_string(),
            name: Some("   ".to_string()),
            hops: 1,
            protocol_version: 7,
            compatibility: Compatibility::Incompatible { found: 7 },
            change: PeerChange::Refreshed,
        }
        .envs();
        assert_eq!(env_value(&envs, PEER_NAME), None);
        assert_eq!(env_value(&envs, PEER_COMPATIBLE), Some("false"));
        assert_eq!(env_value(&envs, FIRST_SEEN), Some("false"));

        let envs = MeshEvent::MessageFailed {
            kind: PeerKind::Message,
            id: "m-9".to_string(),
            destination: None,
            class: "not_trusted",
            error: "boom \u{1b}]0;x\u{7} done".to_string(),
        }
        .envs();
        assert_eq!(env_value(&envs, PEER_DESTINATION), None);
        assert_eq!(env_value(&envs, ERROR_CLASS), Some("not_trusted"));
        let error = env_value(&envs, ERROR).unwrap();
        assert!(!error.contains('\u{1b}'), "{error:?}");
        assert!(!error.contains('\u{7}'), "{error:?}");
        assert!(error.starts_with("boom"), "{error:?}");
        assert!(error.ends_with("done"), "{error:?}");

        let envs = MeshEvent::MessageFailed {
            kind: PeerKind::Message,
            id: "m-10".to_string(),
            destination: None,
            class: "direct",
            error: " \u{1b}[2J ".to_string(),
        }
        .envs();
        assert_eq!(env_value(&envs, ERROR), None);
    }

    #[test]
    fn every_closer_names_who_settled_the_steer() {
        let closer_of = |closer| {
            let envs = MeshEvent::SteerAnswered {
                identity: "id".to_string(),
                destination: "dest".to_string(),
                id: "s-1".to_string(),
                closer,
            }
            .envs();
            env_value(&envs, CLOSER).map(str::to_string)
        };
        assert_eq!(closer_of(Closer::Owner).as_deref(), Some("user"));
        assert_eq!(closer_of(Closer::Model).as_deref(), Some("model"));
        assert_eq!(closer_of(Closer::Envoy).as_deref(), Some("envoy"));

        let envs = MeshEvent::SteerOverBound {
            identity: "id".to_string(),
            destination: "dest".to_string(),
            id: "s-2".to_string(),
            max: 3,
        }
        .envs();
        assert_eq!(env_value(&envs, STEER_MAX), Some("3"));
        assert_eq!(env_value(&envs, MESSAGE_ID), Some("s-2"));
    }

    #[test]
    fn the_handle_drops_events_without_a_sink_and_shares_one_across_clones() {
        let hooks = MeshHooks::default();
        hooks.fire(MeshEvent::BriefUpdated {
            source: BriefUpdateSource::User,
            chars: 1,
        });

        let twin = hooks.clone();
        let sink = RecordingHookSink::attach(&hooks);
        twin.fire(MeshEvent::BriefUpdated {
            source: BriefUpdateSource::User,
            chars: 3,
        });
        let fired = sink.drain();
        assert_eq!(fired.len(), 1);
        assert_eq!(fired[0].0, HookEvent::MeshBriefUpdated);
        assert_eq!(env_value(&fired[0].1, BRIEF_SOURCE), Some("user"));
        assert_eq!(env_value(&fired[0].1, BRIEF_CHARS), Some("3"));

        hooks.clear();
        twin.fire(MeshEvent::BriefUpdated {
            source: BriefUpdateSource::Digest,
            chars: 5,
        });
        assert!(sink.snapshot().is_empty());
    }

    #[test]
    fn the_trust_observer_maps_both_directions() {
        let hooks = MeshHooks::default();
        let sink = RecordingHookSink::attach(&hooks);
        let observer = TrustHookObserver(hooks);
        observer.granted(TrustGranted {
            tier: Tier::Identity,
            identity_hash: "id".to_string(),
            destination_hash: None,
        });
        let destination = "AB".repeat(16);
        observer.revoked(TrustRevoked {
            tier: Tier::Destination,
            identity_hash: Some("id".to_string()),
            destination_hash: Some(destination),
            reason: RevokeReason::Untrust,
        });
        observer.revoked(TrustRevoked {
            tier: Tier::Destination,
            identity_hash: Some("id".to_string()),
            destination_hash: Some("dest".to_string()),
            reason: RevokeReason::Untrust,
        });
        let fired = sink.drain();
        assert_eq!(fired.len(), 3, "{fired:?}");
        assert_eq!(fired[0].0, HookEvent::MeshTrustGranted);
        assert_eq!(env_value(&fired[0].1, TRUST_TIER), Some("identity"));
        assert_eq!(env_value(&fired[0].1, PEER_DESTINATION), None);
        assert_eq!(fired[1].0, HookEvent::MeshTrustRevoked);
        assert_eq!(
            env_value(&fired[1].1, PEER_DESTINATION),
            Some("ab".repeat(16).as_str())
        );
        assert_eq!(env_value(&fired[1].1, TRUST_REASON), Some("untrust"));
        assert_eq!(
            env_value(&fired[2].1, PEER_DESTINATION),
            None,
            "a hash that is not canonical is dropped"
        );
    }
}
