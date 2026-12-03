//! The user's trust list and the verdicts it gives.
//!
//! # Key changes
//!
//! Reticulum binds a destination hash to its identity: `dest = trunc16(H(name_hash(10) ||
//! identity_hash(16)))` (`destination_address`). Upstream checks that derivation and the
//! announce signature before an announce reaches this module, and the request dispatcher derives
//! the destination from the envelope's origin name hash plus the identity proven on the
//! link. A trusted destination hash therefore can never be presented under a different
//! identity on either path; the `same_hash` branch in `authorize` is defensive only.
//!
//! A peer that rotates its identity keeps its instance id (its name hash) and so announces a
//! new destination hash under the new identity. The detectable signal of a key change is a
//! name hash that re-derives one of our trusted destination records under a different
//! identity: record `R` (destination `D`, bound identity `I1`) conflicts with an announce or
//! request carrying (identity `I2`, name hash `N`) iff `destination_address(N, I1) == D` and
//! `I1 != I2`.
//!
//! Instance ids are public, so anyone who has heard the peer can announce
//! `scope.session.<instance_id>` under their own identity: the signal is forgeable by any
//! stranger. Hence the mark never alters the existing grant (`I1` still proves its own key
//! and stays trusted for `D`); the new identity stands on its own record, a stranger when
//! it has none; the human is told once per record while the mark stands; the first
//! conflicting identity is what the mark records, and later conflicts against an
//! already-marked record write nothing, so an attacker cannot drive disk churn; the wording
//! says "presented under another identity", never "rotated"; and nothing is ever re-bound
//! or re-trusted on its own. Every colliding record is marked, a denied one and one whose
//! seen identity is trusted for all destinations included; only a blocked identity seen, or
//! one that already holds its own record for the instance (both bindings then being the
//! human's), marks nothing. While the record stands, the mark is cleared only by the human
//! trusting the new destination, which is the one answer that confirms the new key; a
//! confirmed `.mesh trust --prune` removes a stale marked record with the rest, and the dry
//! run shows the mark.
//!
//! Whether the colliding identity is served depends on its own standing and on
//! `mesh.collision_protection`: off, an identity trusted for all destinations is served
//! and the human gets a warning; on, the collision rung is judged before identity allow
//! and it is refused with an error until the human trusts its new destination. A
//! destination allow admits in either mode, and a collision no allow admits is refused by
//! rule identity changed rather than default closed, so no knock invites the human to
//! trust the new key as a stranger.
//!
//! An identity trusted for all destinations carries no per-instance record, so its
//! rotation is detected only against the peer table, best effort, and nothing is marked.
//! With protection off the presenter is served and the line is a warning. On, an
//! identity-allow verdict takes the instance's first-heard live row under such an identity
//! for its holder, the presenter's own row counted, and refuses every other such identity
//! by rule identity changed until the human trusts its new destination; the holder is
//! never refused, whichever presented first. The refusal arms a memo for the instance for
//! the node's lifetime (bounded by `PRESENCE_SURFACED_CAP`), whether or not its line was
//! shown, so the holder's row ageing out of the table does not lift it. The memo refuses
//! only while its holder is trusted for all destinations, so untrusting the holder admits
//! the new key and re-trusting it refuses again; trusting the new destination, or blocking
//! the holder or a refused key, clears it. Each refused identity is told once per
//! instance; strangers presenting the instance share one line per instance and key it was
//! heard under.
//!
//! The listings label a refused identity by its grant. The collision rung judges what
//! this node serves: the requests, knocks, stored messages and stored access requests it
//! receives. What it sends or broadcasts is gated by plain `authorize` and does not change
//! with the setting.
//!
//! The store-and-forward peer-MESSAGE path (`src/mesh/message.rs`) and ACCESS path
//! (`src/mesh/access.rs`) judge through `authorize_origin` and mark like the link, knock
//! and announce paths: a rotated peer's stored message or access request is served or
//! dropped by the same verdict and earns the same line.
//!
//! On the link and store-and-forward paths a freshly rotated peer has no standing and is
//! silenced before any verdict, so its name hash is never seen there.
//! `Rule::IdentityChanged` fires at the verdict stage only when a proven identity that has
//! standing (for another instance, say) names an instance whose destination is bound to a
//! different identity.

use crate::mesh::announce::is_control_or_invisible;
use crate::mesh::envoy_sessions::{EnvoyMemoryError, EnvoyMemorySink, RememberedOf};
use crate::mesh::idle::{IdleNotify, Origin};
use crate::mesh::instances;
use crate::mesh::knock::KnockSurface;
use crate::mesh::lock::acquire_mesh_lock;
use crate::mesh::node::MeshSlot;
use crate::mesh::notify::{NoticeText, Source};
use crate::mesh::peers::{PeerRecord, PeerTable};
use crate::mesh::people::{self, Namer, People, PersonEntry, Slot};
use crate::mesh::request::NAME_HASH_LEN;
use crate::mesh::schema::{Format, Remedy, Store, Undecoded};
use crate::mesh::{
    canonical_hash, decode_hex, destination_address, hex_lower, mesh_config_dir, parse_rfc3339,
    redact_hashes, rfc3339_utc, short, write_atomically,
};
use crate::utils::fs::{EXCLUSIVE_LOCK_WAIT, ExclusiveLock};

use anyhow::{Context, Result, anyhow, bail};
use arc_swap::ArcSwapOption;
use parking_lot::{Mutex, MutexGuard};
use rns_transport::hash::AddressHash;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use subtle::ConstantTimeEq;

pub(crate) const TRUST_FILE_VERSION: u64 = 2;
/// Written ahead of the YAML so the file explains itself to whoever opens it. The parser
/// never sees it: YAML comments are skipped, so a file without it reads the same.
const TRUST_FILE_HEADER: &str = "\
# Coyote's mesh trust list. .mesh access trust, revoke, block, unblock and forget edit\n\
# it; a hand edit is read on the next look.\n\
# version: the file format.\n\
# identities: the identities this session knows. all_destinations: true trusts every instance\n\
#   of that identity; all_destinations: false only means its other instances may knock.\n\
# destinations: the instances (one per destination) this session trusts and serves.\n\
# denied_destinations: instances refused by .mesh access block session <session>.\n\
# blocked_identities: identities refused outright by\n\
#   .mesh access block user <user>.\n\
# self_trust_seeded: true once your own identity got its own grant (or was\n\
#   blocked), so it is never granted again; .mesh access revoke user takes the\n\
#   grant back.\n\
# people: display names by identity, never read for trust: alias is the name you gave,\n\
#   advertised the one their status card gave, and sessions holds both per destination.\n\
# Every entry has added_at and note; identities and destinations also have last_seen_at,\n\
#   a destination names its identity, key_changed on a destination records the other\n\
#   identity its name was heard under, and label marks the grant your own identity holds.\n";
/// The trust list is the human's own decisions, so a refusal says what starting fresh costs.
const TRUST_STORE: Store = Store {
    store: "trust list",
    record: "trust list",
    version: TRUST_FILE_VERSION,
    remedy: Remedy::UserFile("is the trust list, and a fresh one trusts nobody"),
};

pub(crate) const MESH_OFF: &str =
    "Mesh is off, so the trust list cannot be changed. Run `.mesh on` first.";

/// The label `seed_self_trust` gives the node's own identity.
pub(crate) const SELF_TRUST_LABEL: &str = "this node";

/// A stamp taken within this long of the file's mtime is not trusted to detect the next
/// write: filesystems round mtime to a second (ext3, FAT, HFS+) or two (FAT), so a write
/// landing in the same tick with the same length leaves the stamp unchanged. Until the
/// stamp is retaken past the window, every look re-reads the bytes.
const MTIME_SETTLE: Duration = Duration::from_secs(2);

/// What a trust mutation needs from a running mesh: proof it is on, and the peer table
/// that turns a destination into its announced identity, with the knock cache as the
/// fallback for an instance that asked to be trusted before it was heard announcing.
pub(crate) trait LiveMesh {
    /// `None` while the mesh is off.
    fn peers(&self) -> Option<Arc<PeerTable>>;

    /// The knock the cache holds for `destination_hash`, when the peer table has not heard
    /// it announce.
    fn knock(&self, destination_hash: &str, now: SystemTime) -> Option<KnockProof> {
        let _ = (destination_hash, now);
        None
    }
}

/// The hashes a cached knock carries, which prove its destination the same way an announce
/// does: the name hash and identity must derive it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KnockProof {
    pub identity_hash: String,
    /// Lower-hex; empty when the knock was cached before the name hash was kept.
    pub name_hash: String,
    pub last_seen: SystemTime,
}

impl LiveMesh for MeshSlot {
    fn peers(&self) -> Option<Arc<PeerTable>> {
        self.get().map(|runtime| runtime.peers())
    }

    fn knock(&self, destination_hash: &str, now: SystemTime) -> Option<KnockProof> {
        let knocks = match self.get()?.knock_gate().cache().list(now) {
            Ok(knocks) => knocks,
            Err(err) => {
                debug!(
                    "knock cache unreadable while resolving a destination to trust: {}",
                    redact_hashes(&format!("{err:#}"))
                );
                return None;
            }
        };
        knocks
            .into_iter()
            .find(|knock| knock.destination_hash == destination_hash)
            .map(|knock| KnockProof {
                identity_hash: knock.identity_hash,
                name_hash: knock.name_hash,
                last_seen: parse_rfc3339(&knock.received_at).unwrap_or(now),
            })
    }
}

/// A timestamp that is RFC 3339 UTC seconds on disk, floored to the second at construction
/// so a record compares equal to its reloaded self. Parsing happens at load, so a
/// hand-edited value that is not a timestamp fails the whole load instead of one query.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Stamp(SystemTime);

impl Stamp {
    fn new(at: SystemTime) -> Self {
        let secs = at.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        Self(UNIX_EPOCH + Duration::from_secs(secs))
    }
}

impl Serialize for Stamp {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&rfc3339_utc(self.0))
    }
}

impl<'de> Deserialize<'de> for Stamp {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        parse_rfc3339(&text).map(Stamp).ok_or_else(|| {
            serde::de::Error::custom(format!("'{text}' is not an RFC 3339 timestamp"))
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TrustFile {
    version: u64,
    #[serde(default)]
    identities: BTreeMap<String, IdentityEntry>,
    #[serde(default)]
    destinations: BTreeMap<String, DestinationEntry>,
    #[serde(default)]
    denied_destinations: BTreeMap<String, OverlayEntry>,
    #[serde(default)]
    blocked_identities: BTreeMap<String, OverlayEntry>,
    /// Display names only: no access decision, knock or dispatch reads this section.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    people: BTreeMap<String, PersonEntry>,
    /// Set once this node's own identity was given its `this node` grant, or passed over
    /// because it is blocked, so an untrust or unblock of it is never undone at a restart.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    self_trust_seeded: bool,
}

impl Default for TrustFile {
    fn default() -> Self {
        Self {
            version: TRUST_FILE_VERSION,
            identities: BTreeMap::new(),
            destinations: BTreeMap::new(),
            denied_destinations: BTreeMap::new(),
            blocked_identities: BTreeMap::new(),
            people: BTreeMap::new(),
            self_trust_seeded: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct IdentityEntry {
    added_at: Stamp,
    last_seen_at: Stamp,
    /// Read from older files and moved into `people` on load; written only as the
    /// `this node` mark of this node's own grant, which is not a name.
    #[serde(default, skip_serializing_if = "is_not_self_label")]
    label: Option<String>,
    note: Option<String>,
    /// The `--identity` flag: every destination this identity announces is accepted.
    all_destinations: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DestinationEntry {
    identity: String,
    added_at: Stamp,
    last_seen_at: Stamp,
    /// Read from older files and moved into `people` on load; never written.
    #[serde(default, skip_serializing)]
    label: Option<String>,
    note: Option<String>,
    /// Set once this destination's name hash was seen under an identity other than
    /// `identity`. A current-version file written without it loads with it absent. A
    /// field added with a default stays inside the version, since a file without it reads
    /// as before; a change an older reader would misread bumps `TRUST_FILE_VERSION`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    key_changed: Option<KeyChanged>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyChanged {
    seen_identity: String,
    at: Stamp,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OverlayEntry {
    added_at: Stamp,
    note: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tier {
    Identity,
    Destination,
}

impl Tier {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Identity => "identity",
            Self::Destination => "destination",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RevokeReason {
    Untrust,
    Block,
    Prune,
}

impl RevokeReason {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Untrust => "untrust",
            Self::Block => "block",
            Self::Prune => "prune",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TrustGranted {
    pub tier: Tier,
    pub identity_hash: String,
    /// Set on the destination tier only.
    pub destination_hash: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TrustRevoked {
    pub tier: Tier,
    /// A pruned destination carries the identity its record was bound to.
    pub identity_hash: Option<String>,
    pub destination_hash: Option<String>,
    pub reason: RevokeReason,
}

/// Told about every record the store's mutation API adds or removes, once the write
/// has landed. Called with the store's state mutex held: an implementation must not
/// block or call back into the store. A record another Coyote process added or removed
/// is loaded here by the reload and told to nobody: that process told its observer, and
/// two processes on one config dir share one hooks config, so telling it again would
/// double every event.
pub(crate) trait TrustObserver: Send + Sync {
    fn granted(&self, event: TrustGranted);
    fn revoked(&self, event: TrustRevoked);
}

/// What one mutation did to the file, for the debug line and the observer.
enum TrustMutation {
    TrustDestination {
        destination: String,
        identity: String,
        change: TrustChange,
    },
    /// `granted` is whether identity-tier trust was conferred: the record was created
    /// with `all_destinations`, or an existing binding-only record had the flag set.
    /// A repeat `trust_identity` reports `Updated` to the caller and fires nothing.
    TrustIdentity {
        identity: String,
        granted: bool,
    },
    UntrustDestination {
        destination: String,
        identity: String,
    },
    /// `was_granting` is whether the identity record carried `all_destinations`; a
    /// binding-only record held no identity-tier trust to revoke. `removed` is the
    /// on-disk destination records bound to it, each of them revoked; the identity record
    /// stays, granting nothing.
    UntrustIdentity {
        identity: String,
        was_granting: bool,
        removed: Vec<String>,
    },
    /// This node's identity moved from `old` to `new`: `retired` is whether `old`'s grant
    /// for all destinations was withdrawn, `granted` whether `new` was given one.
    RotateSelf {
        old: String,
        new: String,
        retired: bool,
        granted: bool,
    },
    /// Everything the list held of the identity: its record, the records bound to it
    /// (`removed`, the on-disk ones), their denies and its block.
    ForgetIdentity {
        identity: String,
        was_granting: bool,
        removed: Vec<String>,
    },
    BlockIdentity {
        identity: String,
        was_granting: bool,
        removed: Vec<String>,
    },
    UnblockIdentity {
        identity: String,
    },
    /// `removed` is the identity of the destination record the deny took with it, if any;
    /// a deny on its own removes nothing and is not a revocation.
    Deny {
        destination: String,
        removed: Option<String>,
    },
    Undeny {
        destination: String,
    },
    /// Each stale destination with the identity its record named.
    Prune {
        stale: Vec<(String, String)>,
    },
    /// The destinations whose name hash was presented under `seen_identity`, an identity
    /// other than the one each is bound to.
    KeyChanged {
        destinations: Vec<String>,
        seen_identity: String,
    },
    /// A name of the identity or of one of its sessions in the people section changed.
    /// Names decide nothing, so nobody is notified.
    Names {
        identity: String,
    },
}

/// Every hash is truncated with `short`, as a log line requires.
impl fmt::Display for TrustMutation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TrustDestination { destination, .. } => {
                write!(f, "trust destination {}", short(destination))
            }
            Self::TrustIdentity { identity, .. } => {
                write!(f, "trust identity {}", short(identity))
            }
            Self::UntrustDestination { destination, .. } => {
                write!(f, "untrust destination {}", short(destination))
            }
            Self::UntrustIdentity { identity, .. } => {
                write!(f, "untrust identity {}", short(identity))
            }
            Self::RotateSelf { old, new, .. } => {
                write!(f, "rotate own identity {} to {}", short(old), short(new))
            }
            Self::ForgetIdentity {
                identity, removed, ..
            } => write!(
                f,
                "forget identity {} (+{} destinations)",
                short(identity),
                removed.len()
            ),
            Self::BlockIdentity {
                identity, removed, ..
            } => write!(
                f,
                "block identity {} (+{} destinations)",
                short(identity),
                removed.len()
            ),
            Self::UnblockIdentity { identity } => {
                write!(f, "unblock identity {}", short(identity))
            }
            Self::Deny { destination, .. } => write!(f, "deny {}", short(destination)),
            Self::Undeny { destination } => write!(f, "undeny {}", short(destination)),
            Self::Prune { stale } => write!(f, "prune {} destinations", stale.len()),
            Self::KeyChanged {
                destinations,
                seen_identity,
            } => write!(
                f,
                "key change marked on {} destinations presented under identity {}",
                destinations.len(),
                short(seen_identity)
            ),
            Self::Names { identity } => write!(f, "names of identity {}", short(identity)),
        }
    }
}

impl TrustMutation {
    fn notify(self, observer: &dyn TrustObserver) {
        let revoked = |tier, identity_hash, destination_hash, reason| TrustRevoked {
            tier,
            identity_hash,
            destination_hash,
            reason,
        };
        match self {
            Self::TrustDestination {
                destination,
                identity,
                change: TrustChange::Added,
            } => observer.granted(TrustGranted {
                tier: Tier::Destination,
                identity_hash: identity,
                destination_hash: Some(destination),
            }),
            Self::TrustIdentity {
                identity,
                granted: true,
                ..
            } => observer.granted(TrustGranted {
                tier: Tier::Identity,
                identity_hash: identity,
                destination_hash: None,
            }),
            Self::UntrustDestination {
                destination,
                identity,
            } => observer.revoked(revoked(
                Tier::Destination,
                Some(identity),
                Some(destination),
                RevokeReason::Untrust,
            )),
            Self::UntrustIdentity {
                identity,
                was_granting,
                removed,
            }
            | Self::ForgetIdentity {
                identity,
                was_granting,
                removed,
            } => revoke_identity(
                observer,
                identity,
                was_granting,
                removed,
                RevokeReason::Untrust,
            ),
            Self::RotateSelf {
                old,
                new,
                retired,
                granted,
            } => {
                if retired {
                    observer.revoked(revoked(
                        Tier::Identity,
                        Some(old),
                        None,
                        RevokeReason::Untrust,
                    ));
                }
                if granted {
                    observer.granted(TrustGranted {
                        tier: Tier::Identity,
                        identity_hash: new,
                        destination_hash: None,
                    });
                }
            }
            Self::BlockIdentity {
                identity,
                was_granting,
                removed,
            } => revoke_identity(
                observer,
                identity,
                was_granting,
                removed,
                RevokeReason::Block,
            ),
            Self::Deny {
                destination,
                removed: Some(identity),
            } => observer.revoked(revoked(
                Tier::Destination,
                Some(identity),
                Some(destination),
                RevokeReason::Block,
            )),
            Self::Prune { stale } => {
                for (destination, identity) in stale {
                    observer.revoked(revoked(
                        Tier::Destination,
                        Some(identity),
                        Some(destination),
                        RevokeReason::Prune,
                    ));
                }
            }
            Self::TrustDestination {
                change: TrustChange::Updated,
                ..
            }
            | Self::TrustIdentity { granted: false, .. }
            | Self::Deny { removed: None, .. }
            | Self::Undeny { .. }
            | Self::UnblockIdentity { .. }
            | Self::KeyChanged { .. }
            | Self::Names { .. } => {}
        }
    }
}

/// Tells `observer` the identity-tier grant went, when `was_granting`, then each
/// destination record in `removed`.
fn revoke_identity(
    observer: &dyn TrustObserver,
    identity: String,
    was_granting: bool,
    removed: Vec<String>,
    reason: RevokeReason,
) {
    if was_granting {
        observer.revoked(TrustRevoked {
            tier: Tier::Identity,
            identity_hash: Some(identity.clone()),
            destination_hash: None,
            reason,
        });
    }
    for destination in removed {
        observer.revoked(TrustRevoked {
            tier: Tier::Destination,
            identity_hash: Some(identity.clone()),
            destination_hash: Some(destination),
            reason,
        });
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TrustRecord {
    pub tier: Tier,
    pub hash: String,
    /// The identity a destination is bound to; `None` on identity records.
    pub identity: Option<String>,
    pub label: Option<String>,
    pub note: Option<String>,
    pub added_at: SystemTime,
    pub last_seen_at: SystemTime,
    pub all_destinations: bool,
    pub denied: bool,
    pub session: bool,
    /// Set on a destination record whose name hash was seen under another identity.
    pub key_changed: Option<KeyChange>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KeyChange {
    /// The first identity other than the bound one the name hash was seen under.
    pub seen_identity: String,
    pub at: SystemTime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OverlayRecord {
    pub hash: String,
    pub added_at: SystemTime,
    pub note: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct TrustOptions {
    pub label: Option<String>,
    pub note: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TrustChange {
    Added,
    Updated,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TrustOutcome {
    pub identity_hash: String,
    pub destination_hash: String,
    pub change: TrustChange,
    /// The other records the trusted instance's name hash re-derives under their bound
    /// identities: the instance was trusted under another key before. Their key-change
    /// marks are cleared; the records themselves, a deny on them included, stay.
    pub superseded: Vec<BindingConflict>,
    /// Whether a deny record on the destination went with the same write.
    pub deny_lifted: bool,
}

/// What `untrust_destination` did, or with `dry_run` would do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UntrustOutcome {
    /// The identity the removed record was bound to; its own record stays.
    pub identity: String,
    /// A deny stood on the destination and stands still: `undeny_destination` lifts it.
    pub deny_stays: bool,
}

/// What `untrust_identity` took back, or for a dry run would.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RevokedUser {
    /// The identity held a grant for all destinations.
    pub was_granting: bool,
    /// Every destination record bound to the identity, on disk and for the session.
    pub removed: Vec<String>,
}

/// What `rotate_self_trust` did, or for `self_trust_rotation` would do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SelfTrustRotation {
    /// The old identity's grant for all destinations was withdrawn.
    pub retired: bool,
    /// The new identity was granted every destination as `this node`.
    pub granted: bool,
    /// The old identity is blocked, so it held no grant to move.
    pub blocked_old: bool,
    /// The new identity is blocked, so it was not granted.
    pub blocked_new: bool,
}

/// What `deny_destination` did, or with `dry_run` would do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DenyOutcome {
    /// The identity the destination resolves to through its record, its session twin or
    /// a verified peer table row; `None` for a hash heard from nowhere.
    pub identity: Option<String>,
    /// A trust record (on disk or for the session) held the destination and went.
    pub record_removed: bool,
    /// The deny stood already; with no record to remove and no note, nothing is written.
    pub already_denied: bool,
}

/// What serves a destination once `undeny_destination` lifts its deny, as `authorize`
/// rules it: its own record, the grant of the identity it resolves to (through its
/// record, its session twin or a verified peer table row), or nothing until trust is
/// granted again. `IdentityBlocked` names the identity whose block refuses it whatever
/// record it keeps; `Unresolved` is a destination nothing binds to an identity, so what
/// serves it is known only once it announces: an identity grant may cover it then.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ServedBy {
    OwnRecord,
    IdentityGrant(String),
    IdentityBlocked(String),
    Nothing,
    Unresolved,
}

/// What `forget_identity` erased, or with `dry_run` would erase. Empty when the list
/// held nothing of the identity.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Forgotten {
    pub identity_record: bool,
    /// Every destination record bound to the identity, on disk and for the session.
    pub instances: Vec<String>,
    /// Every deny on a destination of the identity, whether or not a record held it.
    pub denies: Vec<String>,
    pub blocked: bool,
    /// The people section held names of the identity or of its sessions, which revoke
    /// and block leave in place.
    pub names: bool,
}

impl Forgotten {
    pub(crate) fn is_empty(&self) -> bool {
        !self.identity_record
            && self.instances.is_empty()
            && self.denies.is_empty()
            && !self.blocked
            && !self.names
    }
}

/// A trusted destination record whose name hash `binding_conflicts` was asked about
/// re-derives under its bound identity, which is not the identity asked about. `denied`
/// when a deny record stands on the destination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BindingConflict {
    pub destination_hash: String,
    pub bound_identity: String,
    pub label: Option<String>,
    pub denied: bool,
    pub already_marked: bool,
}

/// One record `note_key_change` marked: the first sighting of its name hash under another
/// identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MarkedKeyChange {
    pub destination_hash: String,
    pub bound_identity: String,
    pub seen_identity: String,
    pub label: Option<String>,
    pub denied: bool,
}

/// How the identity that presented a collision was answered; picks the line the human
/// gets. `Served` is the warning, `Refused` the error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeyChangeOutcome {
    Served,
    Refused,
}

/// The line the owner gets says how the identity fares when it asks, so a collision is
/// told as the identity's request would be answered.
impl From<Decision> for KeyChangeOutcome {
    fn from(decision: Decision) -> Self {
        match decision {
            Decision::Allow => Self::Served,
            Decision::Refuse => Self::Refused,
        }
    }
}

/// `authorize_origin`'s answer: the verdict, the destination it judged, and the records
/// the origin's name hash collides with, so the caller marks only when there is something
/// to mark. `collisions` is empty whenever the verdict is a destination allow or a block:
/// the identity then holds the instance itself, or the human has already answered it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OriginVerdict {
    pub verdict: Verdict,
    pub destination: AddressHash,
    pub collisions: Vec<BindingConflict>,
}

/// When `OriginJudgement::mark` hands the verdict to `note_key_change`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mark {
    /// Whatever the verdict: an announce is where a rotation with no record shows, so a
    /// served presenter over no record still has its peer table rows looked at.
    Always,
    /// Only when there is a colliding record to mark, or an identity-changed refusal,
    /// which over no record is a presence collision. A request served over no record pays
    /// nothing more than its verdict. A refusal's own rule gate (identity changed or
    /// destination denied) is redundant with this test: `collision_refuses` rewrites a
    /// default-closed verdict with collisions to identity changed, so a default-closed
    /// refusal that survives carries none, and a block is never scanned for collisions.
    /// A caller may mark any refusal.
    OnKeyChange,
}

/// `judge_origin`'s answer: the verdict, and the owner line it may owe, held until the
/// caller reaches the point that line belongs at. A request logs its refusal before the
/// line is told; a judgement dropped without `mark` tells nothing.
#[must_use = "a judgement marks nothing until `mark` is called"]
pub(crate) struct OriginJudgement<'a> {
    pub origin: OriginVerdict,
    trust: &'a TrustStore,
    now: SystemTime,
    mark: Mark,
}

impl OriginJudgement<'_> {
    /// The instant the verdict was judged at, for a caller that stamps the request it
    /// admits with the same clock reading.
    pub(crate) fn now(&self) -> SystemTime {
        self.now
    }

    /// Asks `note_key_change` for the owner line when the judgement's `Mark` says it is
    /// due. The caller names the identity and instance as it always has; the instant is
    /// the one the verdict was judged at, so the line sees the peer table the verdict saw.
    pub(crate) fn mark(&self, identity_hash: &str, name_hash: &str) {
        let OriginVerdict {
            verdict,
            collisions,
            ..
        } = &self.origin;
        debug_assert!(
            !(verdict.decision == Decision::Allow && verdict.rule == Rule::IdentityChanged),
            "an identity change is always a refusal"
        );
        let due = match self.mark {
            Mark::Always => true,
            Mark::OnKeyChange => !collisions.is_empty() || verdict.rule == Rule::IdentityChanged,
        };
        if due {
            self.trust.note_key_change(
                identity_hash,
                name_hash,
                KeyChangeOutcome::from(verdict.decision),
                self.now,
            );
        }
    }
}

/// `admit_stored_origin`'s answer for a stored message or access request, in the order the
/// checks run: a signer hash that does not parse, a drop at the identity tier, or the
/// judgement of the origin.
#[must_use = "a judged origin marks nothing unless this answer is matched and its judgement marked"]
pub(crate) enum StoredOrigin<'a> {
    Malformed,
    Dropped(DropReason),
    Judged(OriginJudgement<'a>),
}

/// The peer table as the trust list sees it: a presence cache that may hold an instance
/// under an identity other than the one now presenting it. An identity trusted for all
/// destinations has no per-instance record, so this is the only place its rotation shows.
pub(crate) trait InstancePresence: Send + Sync {
    /// Every cached row announcing the instance `name_hash` (lower hex), the earliest
    /// first heard first and ties broken by destination hash; a row expired at `now` is
    /// not a presence.
    fn heard_rows(&self, name_hash: &str, now: SystemTime) -> Vec<PresenceRow>;
}

/// One peer table row holding an instance; `first_seen` decides who the presence rung
/// takes for the instance's holder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PresenceRow {
    pub destination_hash: String,
    pub identity_hash: String,
    pub first_seen: SystemTime,
}

/// Bound on the presence rung's memos and, separately, on the (name hash, holder) pairs
/// whose shared line has been told; the oldest goes when either outgrows this. Every memo
/// stands for a refusal, so there is nothing cheaper to evict first: a memo forgotten lifts
/// the refusal it remembers until the rung refuses again.
pub(crate) const PRESENCE_SURFACED_CAP: usize = 4096;

/// A presence collision whose owner line is due: the holder's destination and identity,
/// and which dedupe entries this detection recorded, so a dropped line rolls back exactly
/// the dedupe it spent and nothing of the refusal.
struct PresenceLine {
    old_destination: String,
    old_identity: String,
    remembered: bool,
    told: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Offered {
    Shown,
    Dropped,
    NoSurface,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Decision {
    Allow,
    Refuse,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Rule {
    DestinationDenied,
    IdentityBlocked,
    DestinationTrusted,
    IdentityTrusted,
    /// The origin name hash re-derives a trusted destination under a different identity,
    /// or, under collision protection, has a first-heard holder in the peer table (or the
    /// presence rung's memo) under another identity trusted for all destinations; always a
    /// refusal.
    IdentityChanged,
    DefaultClosed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Verdict {
    pub decision: Decision,
    pub rule: Rule,
}

/// Where an identity stands at the identity tier. `Unknown` is the silent-drop case;
/// `Blocked` suppresses knocks; `Trusted` means its instances may knock, and only with
/// `all_destinations` are they allowed without a per-destination record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IdentityStanding {
    Unknown,
    Blocked,
    Trusted { all_destinations: bool },
}

/// Why a request is dropped at the identity tier, before anything else is judged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DropReason {
    Unknown,
    Blocked,
}

impl DropReason {
    /// The bare word message and access set in their "dropped: {standing} identity" lines.
    /// Dispatch's `dropped_for` keeps its own whole literals on purpose: it answers with a
    /// whole outcome, not a bare word.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Blocked => "blocked",
        }
    }
}

impl IdentityStanding {
    /// `None` when a request from this standing goes on to be judged.
    pub(crate) fn drop_reason(self) -> Option<DropReason> {
        match self {
            Self::Trusted { .. } => None,
            Self::Unknown => Some(DropReason::Unknown),
            Self::Blocked => Some(DropReason::Blocked),
        }
    }
}

#[derive(Debug, Default)]
struct State {
    file: TrustFile,
    /// What `trust.yaml` looked like when `file` was last loaded from it or written to
    /// it; `None` before any load, when the file does not exist.
    on_disk: Option<DiskStamp>,
    /// The bytes last read from or written to the file, whether or not they parsed, so a
    /// re-read inside the mtime window costs no parse.
    last_text: Option<String>,
    /// Why the bytes on disk are not `file`, when they do not parse: a mutation refuses
    /// rather than write over them. Cleared by the next load or write that succeeds, and
    /// by the file going missing. A repeat of the same failure is logged at debug only.
    last_reload_failure: Option<String>,
    session_identities: BTreeMap<String, IdentityEntry>,
    session_destinations: BTreeMap<String, DestinationEntry>,
    /// This node's own identity, as last passed to `set_own_identity` or
    /// `seed_self_trust`, or the new key of `rotate_self_trust`. Its grant covers only
    /// the node's own instances, so it is no reason to ask the network for a
    /// destination nothing has announced.
    own_identity: Option<String>,
    seen: BTreeMap<String, SystemTime>,
    /// Per instance the presence rung has refused someone for, its memo, with insertion
    /// order for eviction; and `(name hash, holder)` for every presence collision whose
    /// shared line was told, with its own insertion order. `remember_refusal` and
    /// `remember_shared_line` keep each pair in step.
    presence_memos: HashMap<String, PresenceMemo>,
    presence_memo_order: VecDeque<String>,
    presence_surfaced: HashSet<(String, String)>,
    presence_surfaced_order: VecDeque<(String, String)>,
}

/// `trust.yaml`'s size and mtime as of `taken_at`, which decides whether the stamp can be
/// trusted (`settled`) or the bytes must be compared.
#[derive(Debug, Clone, Copy)]
struct DiskStamp {
    modified: SystemTime,
    len: u64,
    taken_at: SystemTime,
}

impl DiskStamp {
    fn of(metadata: &fs::Metadata, taken_at: SystemTime) -> Option<Self> {
        Some(Self {
            modified: metadata.modified().ok()?,
            len: metadata.len(),
            taken_at,
        })
    }

    fn same_file(&self, other: &Self) -> bool {
        self.modified == other.modified && self.len == other.len
    }

    /// Measured against the local clock, so on a network filesystem whose server clock
    /// runs behind, a fresh stamp can look settled at once and a second write of the same
    /// length within one mtime tick would go unnoticed until the next write that moves the
    /// mtime or the length.
    fn settled(&self) -> bool {
        self.taken_at
            .duration_since(self.modified)
            .is_ok_and(|age| age >= MTIME_SETTLE)
    }
}

/// What one reload found for the caller to settle once the state lock is released.
#[derive(Debug, Default)]
struct Reloaded {
    /// Identities the other process forgot or blocked, whose envoy memory this process
    /// sweeps too.
    revoked: Vec<String>,
    /// Every grant, revoke, forget, block or unblock the other process made.
    changed: TrustChanges,
}

/// The users and sessions whose standing in the trust list a reload found changed: a
/// grant, a revoke, a forget, a block or an unblock another process made. A session's
/// record names its user too, so a change to it lists both.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct TrustChanges {
    pub identities: Vec<String>,
    pub destinations: Vec<String>,
}

impl TrustChanges {
    fn is_empty(&self) -> bool {
        self.identities.is_empty() && self.destinations.is_empty()
    }

    /// What changed between `before` and `after`, judged on what decides access alone:
    /// which users and sessions hold a grant (and whether a user's covers every
    /// session), which session a record is bound to, and which are blocked. A record's
    /// seen time or note moving is no change.
    fn between(before: &TrustFile, after: &TrustFile) -> Self {
        fn moved<'a, V, K: PartialEq>(
            before: &'a BTreeMap<String, V>,
            after: &'a BTreeMap<String, V>,
            key: impl Fn(&V) -> K,
        ) -> impl Iterator<Item = &'a String> {
            let gone_or_changed = before.iter().filter(move |(hash, entry)| {
                after
                    .get(*hash)
                    .is_none_or(|other| key(other) != key(entry))
            });
            let added = after.keys().filter(move |hash| !before.contains_key(*hash));
            gone_or_changed.map(|(hash, _)| hash).chain(added)
        }
        let mut identities: BTreeSet<String> = BTreeSet::new();
        let mut destinations: BTreeSet<String> = BTreeSet::new();
        identities.extend(
            moved(&before.identities, &after.identities, |entry| {
                entry.all_destinations
            })
            .cloned(),
        );
        identities.extend(
            moved(
                &before.blocked_identities,
                &after.blocked_identities,
                |_| (),
            )
            .cloned(),
        );
        for hash in moved(&before.destinations, &after.destinations, |entry| {
            entry.identity.to_ascii_lowercase()
        }) {
            destinations.insert(hash.clone());
            for file in [before, after] {
                if let Some(entry) = file.destinations.get(hash) {
                    identities.insert(entry.identity.to_ascii_lowercase());
                }
            }
        }
        destinations.extend(
            moved(
                &before.denied_destinations,
                &after.denied_destinations,
                |_| (),
            )
            .cloned(),
        );
        Self {
            identities: identities.into_iter().collect(),
            destinations: destinations.into_iter().collect(),
        }
    }
}

/// Told, with the trust store's state lock released, which users and sessions another
/// process on this config dir changed the standing of, as a reload of the shared trust
/// list found them. Any read of the store can reload it, so the sink must not wait on
/// a lock a caller of the store may hold.
pub(crate) trait SiblingTrustSink: Send + Sync {
    fn trust_changed_elsewhere(&self, changes: &TrustChanges);
}

/// The state mutex taken for one read, after `reload_if_changed`. Dropping it releases
/// the mutex and only then sweeps the envoy memory of every identity the reload revealed
/// revoked, as `forget_identity` and `block_identity` do for their own revocations: the
/// sweep touches the disk and takes the memory store's own locks.
struct Loaded<'a> {
    store: &'a TrustStore,
    state: Option<MutexGuard<'a, State>>,
    reloaded: Reloaded,
}

impl Deref for Loaded<'_> {
    type Target = State;

    fn deref(&self) -> &State {
        self.state
            .as_deref()
            .expect("the state lock is held until drop")
    }
}

impl DerefMut for Loaded<'_> {
    fn deref_mut(&mut self) -> &mut State {
        self.state
            .as_deref_mut()
            .expect("the state lock is held until drop")
    }
}

impl Drop for Loaded<'_> {
    fn drop(&mut self) {
        drop(self.state.take());
        for identity in &self.reloaded.revoked {
            self.store.forget_envoy_memory(identity);
        }
        if !self.reloaded.changed.is_empty() {
            self.store.tell_sibling_trust(&self.reloaded.changed);
        }
    }
}

/// `Loaded` under the exclusive file lock: what every mutation holds and the token
/// `commit` requires, so no write happens without the lock. Lock order is the file lock
/// first, the state mutex second; the mutex is released before the file lock.
struct Writing<'a> {
    lock: Option<ExclusiveLock>,
    loaded: Loaded<'a>,
}

impl Deref for Writing<'_> {
    type Target = State;

    fn deref(&self) -> &State {
        &self.loaded
    }
}

impl DerefMut for Writing<'_> {
    fn deref_mut(&mut self) -> &mut State {
        &mut self.loaded
    }
}

impl Drop for Writing<'_> {
    fn drop(&mut self) {
        drop(self.loaded.state.take());
        drop(self.lock.take());
    }
}

/// What the presence rung remembers of one instance for the node's lifetime, from the
/// first time it refused a presenter: the first-heard holder, the one identity trusted
/// for all destinations the rung never refuses the instance to; every other such identity
/// it has refused, which `.mesh block` of any of them clears along with the holder; and,
/// of those, the ones told their own line, so a dropped line can be offered again without
/// touching the refusal. Never written to disk, and process-local: a memo another process
/// answered by trusting the instance's new destination goes stale here, harmlessly, since
/// once that destination's record is loaded its holder is judged by the record and the
/// rung is not consulted for it.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct PresenceMemo {
    holder: String,
    refused: BTreeSet<String>,
    told: BTreeSet<String>,
}

/// Equality of two hashes that takes the same time whether they differ in the first byte
/// or the last. The length check folds into the same `Choice` rather than short-circuiting;
/// both sides are canonical 32-hex in practice, so it only ever guards a malformed input.
pub(crate) fn same_hash(left: &str, right: &str) -> bool {
    let (left, right) = (left.as_bytes(), right.as_bytes());
    let same_len = left.len().ct_eq(&right.len());
    let shorter = left.len().min(right.len());
    let same_prefix = left[..shorter].ct_eq(&right[..shorter]);
    bool::from(same_len & same_prefix)
}

/// The user's trust list, mirrored to `<config_dir>/mesh/trust.yaml`.
///
/// Only the mutation methods write the file, and each of them needs a running mesh: a
/// destination is trusted by proving, from the peer table's copy of its announce or from
/// its cached knock, which identity derived it. The file is shared live with every other
/// Coyote process on the config dir: each writer holds `mesh/trust.yaml.lock` for its
/// read-modify-write, and every query and mutation starts by `reload_if_changed`, one
/// `fs::metadata` call when nothing changed, a read and parse when another process wrote.
/// `mark_seen` and session trust live in memory only, so `last_seen_at` on disk is as of
/// the last mutation that touched a record while `records` reports the fresher in-memory
/// value; the node calls `mark_seen` for every announce it files. The one write an
/// announce or a request can cause is `note_key_change`, once per record: a mark that is
/// already set is never written again.
///
/// Nothing here removes a record on its own: removal is `untrust_*`, `block_identity` and
/// `prune_destinations`, all at the user's request; a record another process removed is
/// dropped here by the reload, with the same in-memory bookkeeping a local removal does.
pub(crate) struct TrustStore {
    path: PathBuf,
    lock_path: PathBuf,
    inner: Mutex<State>,
    observer: ArcSwapOption<Arc<dyn TrustObserver>>,
    /// Where a key-change line goes; held weakly because the slot owns the runtime that
    /// owns this store.
    surface: Mutex<Option<Weak<dyn KnockSurface>>>,
    /// The peer table, held weakly for the same reason.
    presence: Mutex<Option<Weak<dyn InstancePresence>>>,
    /// Where a revoked identity's remembered conversations go, held weakly for the same
    /// reason.
    envoy_memory: Mutex<Option<Weak<dyn EnvoyMemorySink>>>,
    /// Who hears the trust changes another process made; it holds the runtime weakly
    /// itself, so it is held here outright.
    sibling_trust: Mutex<Option<Arc<dyn SiblingTrustSink>>>,
    /// The cache dir whose instance registry names your own sessions in the lines this
    /// store writes, once a node attached it.
    instance_registry: Mutex<Option<PathBuf>>,
    collision_protection: AtomicBool,
    #[cfg(test)]
    stats: AtomicUsize,
    #[cfg(test)]
    reads: AtomicUsize,
}

impl fmt::Debug for TrustStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TrustStore")
            .field("path", &self.path)
            .field("observer", &self.observer.load().is_some())
            .finish_non_exhaustive()
    }
}

impl TrustStore {
    /// Loads `trust.yaml` under `config_dir`. A missing file is an empty list and nothing is
    /// created; a file that cannot be parsed is an error, never a partial list, because the
    /// trust list is the user's and must not be quietly narrowed or replaced.
    pub(crate) fn open(config_dir: &Path) -> Result<Self> {
        let path = mesh_config_dir(config_dir).join("trust.yaml");
        let (file, on_disk, last_text) = match fs::read_to_string(&path) {
            Ok(text) => {
                let file = parse_trust_file(&path, &text)?;
                let on_disk = fs::metadata(&path)
                    .ok()
                    .and_then(|metadata| DiskStamp::of(&metadata, SystemTime::now()));
                (file, on_disk, Some(text))
            }
            Err(err) if err.kind() == ErrorKind::NotFound => (TrustFile::default(), None, None),
            Err(err) => {
                return Err(err).with_context(|| {
                    format!("Failed to read mesh trust list '{}'", path.display())
                });
            }
        };
        Ok(Self {
            lock_path: path.with_added_extension("lock"),
            path,
            inner: Mutex::new(State {
                file,
                on_disk,
                last_text,
                ..State::default()
            }),
            observer: ArcSwapOption::empty(),
            surface: Mutex::new(None),
            presence: Mutex::new(None),
            envoy_memory: Mutex::new(None),
            sibling_trust: Mutex::new(None),
            instance_registry: Mutex::new(None),
            collision_protection: AtomicBool::new(false),
            #[cfg(test)]
            stats: AtomicUsize::new(0),
            #[cfg(test)]
            reads: AtomicUsize::new(0),
        })
    }

    /// The state for one read, reloaded if another process wrote the file. Never takes
    /// the file lock.
    fn loaded(&self) -> Loaded<'_> {
        let mut state = self.inner.lock();
        let reloaded = self.reload_if_changed(&mut state);
        Loaded {
            store: self,
            state: Some(state),
            reloaded,
        }
    }

    /// The state for one mutation: the file lock, waited for up to `EXCLUSIVE_LOCK_WAIT`,
    /// then the state mutex, then the reload, so the mutation applies to the list as it
    /// is on disk under the lock. Refused when the bytes on disk do not parse: the list
    /// is the user's and is not written over while it cannot be read.
    fn writing(&self) -> Result<Writing<'_>> {
        let lock = acquire_mesh_lock(&self.lock_path, "mesh trust file", EXCLUSIVE_LOCK_WAIT)?;
        let loaded = self.loaded();
        if let Some(why) = &loaded.last_reload_failure {
            bail!("{why} Nothing was written.");
        }
        Ok(Writing {
            lock: Some(lock),
            loaded,
        })
    }

    /// Brings `state.file` up to date with `trust.yaml` when another process wrote it.
    /// One `fs::metadata` call when the file is unchanged: its mtime and length match the
    /// stamp and the stamp was taken past `MTIME_SETTLE`. Otherwise the bytes are read
    /// and compared with the last ones, so a stamp retaken inside the window costs a read
    /// and no parse. New bytes are parsed; a file that does not parse leaves the loaded
    /// list standing and is warned about once per distinct failure, never panicked on and
    /// never read as an empty list. A file that is gone is read as `TrustStore::open`
    /// reads it, an empty list (see `vanished`). A reload that parses runs
    /// `State::take_over`, which does to the process-local state what the local mutation
    /// would have done; the trust observer hears nothing, since the process that made the
    /// change fired its events and both processes share one hooks config.
    fn reload_if_changed(&self, state: &mut State) -> Reloaded {
        #[cfg(test)]
        self.stats.fetch_add(1, Ordering::Relaxed);
        let now = SystemTime::now();
        let stamp = match fs::metadata(&self.path) {
            Ok(metadata) => DiskStamp::of(&metadata, now),
            Err(err) if err.kind() == ErrorKind::NotFound => {
                return self.vanished(state);
            }
            Err(err) => {
                self.note_reload_failure(
                    state,
                    format!(
                        "Failed to read metadata of mesh trust list '{}': {err}.",
                        self.path.display()
                    ),
                );
                return Reloaded::default();
            }
        };
        if let (Some(stamp), Some(known)) = (stamp, state.on_disk)
            && known.settled()
            && stamp.same_file(&known)
        {
            return Reloaded::default();
        }
        #[cfg(test)]
        self.reads.fetch_add(1, Ordering::Relaxed);
        let text = match fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(err) if err.kind() == ErrorKind::NotFound => {
                return self.vanished(state);
            }
            Err(err) => {
                self.note_reload_failure(
                    state,
                    format!(
                        "Failed to read mesh trust list '{}': {err}.",
                        self.path.display()
                    ),
                );
                return Reloaded::default();
            }
        };
        if state.last_text.as_deref() == Some(text.as_str()) {
            state.on_disk = stamp;
            return Reloaded::default();
        }
        state.on_disk = stamp;
        match parse_trust_file(&self.path, &text) {
            Ok(file) => {
                state.last_text = Some(text);
                state.last_reload_failure = None;
                let (revoked, changed) = state.take_over(file);
                debug!(
                    "Mesh trust list reloaded: another process wrote '{}'",
                    self.path.display()
                );
                Reloaded { revoked, changed }
            }
            Err(err) => {
                state.last_text = Some(text);
                self.note_reload_failure(state, format!("{err:#}"));
                Reloaded::default()
            }
        }
    }

    /// A missing file is an empty list, exactly as `TrustStore::open` reads it, so a
    /// running process and one started afresh on the same directory agree: the loaded
    /// records are revoked through `State::take_over` (session records stand, the envoy
    /// memory of every revoked identity is swept by the caller, no trust event fires) and
    /// nothing is written back; the next grant writes the new list from that empty base.
    /// Warned about once: afterwards the state carries no stamp and no bytes, and a
    /// missing file that was never loaded is simply an empty list. Whatever reappears at
    /// the path is parsed afresh.
    fn vanished(&self, state: &mut State) -> Reloaded {
        if state.on_disk.is_none() && state.last_text.is_none() {
            return Reloaded::default();
        }
        state.on_disk = None;
        state.last_text = None;
        state.last_reload_failure = None;
        let (revoked, changed) = state.take_over(TrustFile::default());
        warn!(
            "Mesh trust list '{}' disappeared; nobody is trusted until the next grant writes it afresh",
            self.path.display()
        );
        Reloaded { revoked, changed }
    }

    /// Warns once per distinct refusal; the same one again is a debug line. The refusal
    /// keeps its hashes for the message a mutation shows the user; the log gets them
    /// shortened.
    fn note_reload_failure(&self, state: &mut State, why: String) {
        let message = redact_hashes(&format!(
            "Mesh trust list on disk is not loaded; keeping the list loaded last: {why}"
        ));
        if state.last_reload_failure.as_deref() == Some(why.as_str()) {
            debug!("{message}");
        } else {
            warn!("{message}");
            state.last_reload_failure = Some(why);
        }
    }

    #[cfg(test)]
    pub(crate) fn stat_count(&self) -> usize {
        self.stats.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn read_count(&self) -> usize {
        self.reads.load(Ordering::Relaxed)
    }

    /// Installs who hears about grants and revocations; the one before it is dropped.
    pub(crate) fn set_observer(&self, observer: Arc<dyn TrustObserver>) {
        self.observer.store(Some(Arc::new(observer)));
    }

    /// Installs where `note_key_change` puts its one line per newly marked record. A mark
    /// made before this is called is on the record but was never surfaced.
    pub(crate) fn attach_surface(&self, surface: Weak<dyn KnockSurface>) {
        *self.surface.lock() = Some(surface);
    }

    /// Installs the presence cache `note_key_change` consults when no record collides, so
    /// the rotation of an identity trusted for all destinations is surfaced best effort.
    pub(crate) fn attach_presence(&self, presence: Weak<dyn InstancePresence>) {
        *self.presence.lock() = Some(presence);
    }

    /// Installs the envoy memory that `forget_identity` and `block_identity` tell to
    /// forget the identity's conversations.
    pub(crate) fn attach_envoy_memory(&self, sink: Weak<dyn EnvoyMemorySink>) {
        *self.envoy_memory.lock() = Some(sink);
    }

    /// Installs who hears the grants, revokes, forgets, blocks and unblocks another
    /// process on this config dir made, as a reload finds them.
    pub(crate) fn attach_sibling_trust(&self, sink: Arc<dyn SiblingTrustSink>) {
        *self.sibling_trust.lock() = Some(sink);
    }

    /// Called with the state lock released, as `forget_envoy_memory` is.
    fn tell_sibling_trust(&self, changes: &TrustChanges) {
        let Some(sink) = self.sibling_trust.lock().clone() else {
            return;
        };
        sink.trust_changed_elsewhere(changes);
    }

    /// Installs the cache dir whose instance registry names your own sessions in the
    /// key-change lines, as every other line names them.
    pub(crate) fn attach_instance_registry(&self, cache_dir: &Path) {
        *self.instance_registry.lock() = Some(cache_dir.to_path_buf());
    }

    /// Called with the state lock released: the memory store takes its own locks and
    /// touches the disk.
    fn forget_envoy_memory(&self, identity: &str) {
        let Some(sink) = self.envoy_memory.lock().as_ref().and_then(Weak::upgrade) else {
            return;
        };
        sink.forget_identity(identity);
    }

    /// How many envoy conversations `forget_identity` or `block_identity` would forget
    /// of `identity`, and how many stores could not be read to tell; `None` when no
    /// envoy memory is attached.
    pub(crate) fn remembered_envoy_threads(
        &self,
        identity: &str,
    ) -> Option<Result<RememberedOf, EnvoyMemoryError>> {
        let sink = self.envoy_memory.lock().as_ref().and_then(Weak::upgrade)?;
        Some(sink.remembered_of(identity))
    }

    /// `mesh.collision_protection`: on, the collision rung of `authorize_origin` precedes
    /// identity allow.
    pub(crate) fn set_collision_protection(&self, on: bool) {
        self.collision_protection.store(on, Ordering::Relaxed);
    }

    fn collision_protection(&self) -> bool {
        self.collision_protection.load(Ordering::Relaxed)
    }

    /// Records this node's own identity without writing anything, so a node that is
    /// still starting never takes its own grant for a reason to ask for a destination.
    pub(crate) fn set_own_identity(&self, identity_hash: &str) -> Result<()> {
        let identity = valid_hash("identity", identity_hash)?;
        self.inner.lock().own_identity = Some(identity);
        Ok(())
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// The one place the precedence lives: destination deny, then destination allow, then
    /// identity allow, then default-closed. A blocked identity is refused before either
    /// allow and reported under its own rule. A destination record only allows the identity
    /// it was proven to belong to. `authorize_origin` layers the one rule that needs the
    /// name hash, identity changed, between identity allow and default-closed, or before
    /// identity allow under collision protection.
    ///
    /// The map lookups are keyed on values the peer already knows and are not treated as a
    /// timing boundary. The destination binding is the one direct equality against a
    /// caller-supplied identity, and it runs in constant time (`same_hash`). Callers
    /// consume the verdict; none of them compares identities again.
    pub(crate) fn authorize(&self, identity_hash: &str, destination_hash: &str) -> Verdict {
        self.loaded().authorize(
            &identity_hash.to_ascii_lowercase(),
            &destination_hash.to_ascii_lowercase(),
        )
    }

    /// `authorize` for a request whose origin is known by name hash: the destination judged
    /// is the one `name_hash` and `identity` derive, and the records that name hash
    /// re-derives under another identity come back with the verdict. A default-closed
    /// verdict becomes `IdentityChanged` when there are any; so does an identity-allow
    /// verdict under collision protection; a destination deny stands, its collisions
    /// reported for marking. A destination allow and a block are never scanned: the
    /// identity then holds the instance itself, or the human has already answered it. The
    /// conflicting records' grants stay with the identities they are bound to.
    ///
    /// An identity-allow verdict under collision protection that no record collides with is
    /// judged once more against the peer table (`heard_under_trusted_for_all`): an instance
    /// heard there under another identity trusted for all destinations is a rotation with
    /// no record to mark, refused by rule identity changed with empty collisions. The
    /// refusal arms the instance's memo here, whatever becomes of the line
    /// `note_key_change` offers; from then on the memo names the holder without another
    /// look at the table, and the presenter stays refused while that holder is trusted for
    /// all destinations until `.mesh trust` of a destination of the instance, `.mesh block`
    /// of the holder or a refused presenter, eviction past `PRESENCE_SURFACED_CAP`, or a
    /// restart clears it. No other rule, and no unprotected store, reads the table here.
    /// `now` decides which rows have expired; every ingress hands the same instant to
    /// `note_key_change`, so the verdict and the line see the same rows.
    pub(crate) fn authorize_origin_at(
        &self,
        identity: &AddressHash,
        name_hash: &[u8; NAME_HASH_LEN],
        now: SystemTime,
    ) -> OriginVerdict {
        let destination = destination_address(name_hash, identity);
        let identity_hex = identity.to_hex_string();
        let mut state = self.loaded();
        let mut verdict = state.authorize(&identity_hex, &destination.to_hex_string());
        let collisions = match verdict.rule {
            Rule::IdentityTrusted | Rule::DefaultClosed | Rule::DestinationDenied => {
                state.binding_conflicts(&identity_hex, name_hash)
            }
            _ => Vec::new(),
        };
        let presence_refuses = verdict.rule == Rule::IdentityTrusted
            && self.collision_protection()
            && collisions.is_empty()
            && {
                let name_hash_hex = hex_lower(name_hash);
                match self.heard_under_trusted_for_all(
                    &state,
                    &name_hash_hex,
                    name_hash,
                    &identity_hex,
                    now,
                ) {
                    Some((_, holder)) => {
                        state.remember_refusal(&name_hash_hex, &holder, &identity_hex);
                        true
                    }
                    None => false,
                }
            };
        if self.collision_refuses(verdict.rule, &collisions) || presence_refuses {
            verdict = Verdict {
                decision: Decision::Refuse,
                rule: Rule::IdentityChanged,
            };
        }
        OriginVerdict {
            verdict,
            destination,
            collisions,
        }
    }

    /// `authorize_origin_at` judged once at `now`, with the owner line it may owe left to
    /// `OriginJudgement::mark` under `mark`, so each caller tells it at its own point
    /// in the request and at the same instant.
    pub(crate) fn judge_origin(
        &self,
        identity: &AddressHash,
        name_hash: &[u8; NAME_HASH_LEN],
        now: SystemTime,
        mark: Mark,
    ) -> OriginJudgement<'_> {
        OriginJudgement {
            origin: self.authorize_origin_at(identity, name_hash, now),
            trust: self,
            now,
            mark,
        }
    }

    /// The gate a stored message or access request passes before its origin is trusted:
    /// the signer's hash must parse and its identity stand trusted, and only then is the
    /// clock read and the origin judged, marking on a key change. Nothing is judged or
    /// marked for a malformed or dropped signer.
    pub(crate) fn admit_stored_origin(
        &self,
        signer_hex: &str,
        name_hash: &[u8; NAME_HASH_LEN],
        now: impl FnOnce() -> SystemTime,
    ) -> StoredOrigin<'_> {
        let Ok(identity) = AddressHash::new_from_hex_string(signer_hex) else {
            return StoredOrigin::Malformed;
        };
        if let Some(reason) = self.identity_standing(signer_hex).drop_reason() {
            return StoredOrigin::Dropped(reason);
        }
        StoredOrigin::Judged(self.judge_origin(&identity, name_hash, now(), Mark::OnKeyChange))
    }

    /// `authorize_origin_at` judged now.
    #[cfg(test)]
    pub(crate) fn authorize_origin(
        &self,
        identity: &AddressHash,
        name_hash: &[u8; NAME_HASH_LEN],
    ) -> OriginVerdict {
        self.authorize_origin_at(identity, name_hash, SystemTime::now())
    }

    /// The verdict half of a collision: whether `collisions`, found for a verdict under
    /// `rule`, refuse the identity. An identity with no grant of its own is refused by them
    /// outright; one trusted for all destinations only under collision protection.
    fn collision_refuses(&self, rule: Rule, collisions: &[BindingConflict]) -> bool {
        !collisions.is_empty()
            && match rule {
                Rule::DefaultClosed => true,
                Rule::IdentityTrusted => self.collision_protection(),
                _ => false,
            }
    }

    /// The detection half: the trusted destination records, on disk then session, that
    /// `name_hash` re-derives under their bound identity when that identity is not
    /// `identity_hash`. The instance they belong to has been seen under another key.
    pub(crate) fn binding_conflicts(
        &self,
        identity_hash: &str,
        name_hash: &[u8; NAME_HASH_LEN],
    ) -> Vec<BindingConflict> {
        self.loaded()
            .binding_conflicts(&identity_hash.to_ascii_lowercase(), name_hash)
    }

    #[cfg(test)]
    pub(crate) fn is_trusted_destination(
        &self,
        identity_hash: &str,
        destination_hash: &str,
    ) -> bool {
        self.authorize(identity_hash, destination_hash).decision == Decision::Allow
    }

    /// Whether a tool may ask the network for a destination it has not heard, before its
    /// identity is known: never for a denied destination, nor for one whose trust record
    /// is bound to a blocked identity. Otherwise a trust record for the destination
    /// suffices, and with none, any identity trusted for all destinations might own it,
    /// save this node's own: its seeded grant would otherwise make every node ask for
    /// every destination. The answer's identity still goes through `authorize`.
    pub(crate) fn may_be_asked_for(&self, destination_hash: &str) -> bool {
        self.loaded()
            .may_be_asked_for(&destination_hash.to_ascii_lowercase())
    }

    /// The identity-tier gate: known (on disk or for the session) and not blocked, so its
    /// instances may knock. It says nothing about which destinations are allowed; that is
    /// `authorize`.
    #[cfg(test)]
    pub(crate) fn is_trusted_identity(&self, identity_hash: &str) -> bool {
        matches!(
            self.identity_standing(identity_hash),
            IdentityStanding::Trusted { .. }
        )
    }

    /// A block wins over any record; a session-only record never carries `all_destinations`.
    pub(crate) fn identity_standing(&self, identity_hash: &str) -> IdentityStanding {
        self.loaded()
            .identity_standing(&identity_hash.to_ascii_lowercase())
    }

    /// `authorize` and `identity_standing` for every `(identity, destination)` pair, in
    /// the order given, judged on one load of the list so a whole peer table costs one
    /// reload check rather than two per row.
    pub(crate) fn verdicts<'a>(
        &self,
        pairs: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Vec<(Verdict, IdentityStanding)> {
        let state = self.loaded();
        pairs
            .into_iter()
            .map(|(identity, destination)| {
                let identity = identity.to_ascii_lowercase();
                let destination = destination.to_ascii_lowercase();
                (
                    state.authorize(&identity, &destination),
                    state.identity_standing(&identity),
                )
            })
            .collect()
    }

    /// Whether the trust list still has any record of `identity_hash`: trusted at the
    /// identity tier, or (a trust file edited by hand) bound to a destination record
    /// alone, on disk or for the session, and not blocked. What the envoy asks before
    /// writing a thread back for an identity whose standing may have changed while its
    /// run was going. An identity trusted for the session alone lapses with the process
    /// and no sweep runs for it, so its remembered threads are left to the age bound.
    pub(crate) fn knows_identity(&self, identity_hash: &str) -> bool {
        let identity = identity_hash.to_ascii_lowercase();
        let state = self.loaded();
        if state.file.blocked_identities.contains_key(&identity) {
            return false;
        }
        state.file.identities.contains_key(&identity)
            || state.session_identities.contains_key(&identity)
            || state
                .every_destination()
                .any(|(_, entry)| entry.identity == identity)
    }

    pub(crate) fn is_blocked_identity(&self, identity_hash: &str) -> bool {
        self.loaded()
            .file
            .blocked_identities
            .contains_key(&identity_hash.to_ascii_lowercase())
    }

    /// Every identity and destination record, disk first then session, each section in key
    /// order. A denied destination is still listed, flagged, so the user can see what a
    /// refusal is holding back; a deny with no record of its own is listed too, so the
    /// enumeration is the whole picture.
    pub(crate) fn records(&self) -> Vec<TrustRecord> {
        let state = self.loaded();
        let identity_records = |entries: &BTreeMap<String, IdentityEntry>, session: bool| {
            entries
                .iter()
                .map(|(hash, entry)| TrustRecord {
                    tier: Tier::Identity,
                    hash: hash.clone(),
                    identity: None,
                    label: state
                        .file
                        .person_label(hash)
                        .or_else(|| entry.label.clone()),
                    note: entry.note.clone(),
                    added_at: entry.added_at.0,
                    last_seen_at: entry.last_seen_at.0,
                    all_destinations: entry.all_destinations,
                    denied: false,
                    session,
                    key_changed: None,
                })
                .collect::<Vec<_>>()
        };
        let destination_records = |entries: &BTreeMap<String, DestinationEntry>, session: bool| {
            entries
                .iter()
                .map(|(hash, entry)| TrustRecord {
                    tier: Tier::Destination,
                    hash: hash.clone(),
                    identity: Some(entry.identity.clone()),
                    label: state.file.session_label(&entry.identity, hash),
                    note: entry.note.clone(),
                    added_at: entry.added_at.0,
                    last_seen_at: state.effective_last_seen(hash, entry),
                    all_destinations: false,
                    denied: state.file.denied_destinations.contains_key(hash),
                    session,
                    key_changed: entry.key_changed.as_ref().map(|mark| KeyChange {
                        seen_identity: mark.seen_identity.clone(),
                        at: mark.at.0,
                    }),
                })
                .collect::<Vec<_>>()
        };
        let mut records = identity_records(&state.file.identities, false);
        records.extend(destination_records(&state.file.destinations, false));
        records.extend(identity_records(&state.session_identities, true));
        records.extend(destination_records(&state.session_destinations, true));
        records.extend(
            state
                .file
                .denied_destinations
                .iter()
                .filter(|(hash, _)| {
                    !state.file.destinations.contains_key(*hash)
                        && !state.session_destinations.contains_key(*hash)
                })
                .map(|(hash, entry)| TrustRecord {
                    tier: Tier::Destination,
                    hash: hash.clone(),
                    identity: None,
                    label: None,
                    note: entry.note.clone(),
                    added_at: entry.added_at.0,
                    last_seen_at: entry.added_at.0,
                    all_destinations: false,
                    denied: true,
                    session: false,
                    key_changed: None,
                }),
        );
        records
    }

    pub(crate) fn blocked(&self) -> Vec<OverlayRecord> {
        overlay_records(&self.loaded().file.blocked_identities)
    }

    /// The deny overlay on its own; `records()` carries it as the `denied` flag.
    #[cfg(test)]
    pub(crate) fn denied(&self) -> Vec<OverlayRecord> {
        overlay_records(&self.loaded().file.denied_destinations)
    }

    /// The blocked destinations that belong to `identity_hash`, bound to it by record, by
    /// session twin or by a verified peer table row: what a grant to the identity leaves
    /// refused.
    pub(crate) fn denied_destinations_of(
        &self,
        mesh: &dyn LiveMesh,
        identity_hash: &str,
    ) -> Result<Vec<String>> {
        let peers = live(mesh)?;
        let identity = normalize_hash(identity_hash);
        let state = self.loaded();
        Ok(state
            .file
            .denied_destinations
            .keys()
            .filter(|hash| {
                resolve_identity(&state.file, &state, &peers, hash)
                    .is_some_and(|bound| same_hash(&bound, &identity))
            })
            .cloned()
            .collect())
    }

    /// Notes a fresh sighting of a trusted destination in memory only; the file keeps the
    /// value from the last mutation so announces never cause writes. The sighting counts
    /// only under the proof `records` and `prune_destinations` demand of an announce:
    /// `identity_hash` and `name_hash` must derive the destination, and that identity must
    /// be the one the record is bound to. A destination without a record, or an announce
    /// that fails the proof, is ignored, so a stranger reusing the hash cannot keep the
    /// record looking alive.
    pub(crate) fn mark_seen(
        &self,
        destination_hash: &str,
        identity_hash: &str,
        name_hash: &str,
        at: SystemTime,
    ) {
        let destination = destination_hash.to_ascii_lowercase();
        let mut state = self.loaded();
        let Some(bound) = state
            .destination(&destination)
            .map(|entry| entry.identity.clone())
        else {
            return;
        };
        let provable = verify_binding(&destination, identity_hash, name_hash, "the announce")
            .is_ok_and(|identity| same_hash(&identity.to_hex_string(), &bound));
        if !provable {
            return;
        }
        state
            .seen
            .entry(destination)
            .and_modify(|seen| *seen = (*seen).max(at))
            .or_insert(at);
    }

    /// Marks every destination record of the instance `name_hash` that is bound to an
    /// identity other than `identity_hash`, denied records and those whose seen identity is
    /// trusted for all destinations included, and surfaces one line per record newly
    /// marked, a warning or an error by `outcome`. A record already marked keeps its first
    /// sighting and is neither written nor reported again, so a repeated or forged announce
    /// costs nothing; session records are marked in memory only. The grant is untouched:
    /// the bound identity still proves its own key. An unreadable hash marks nothing, and
    /// neither does a blocked `identity_hash` (the human has already answered it) or one
    /// that already holds the instance.
    ///
    /// When no record collides the peer table is asked instead: an identity trusted for all
    /// destinations has no record to mark, so a row holding the instance under such an
    /// identity is surfaced once per (instance, identity the row holds it under) while the
    /// node runs, whatever identity presents it, and once more to each identity trusted for
    /// all destinations that presents it and is refused; nothing is written. A line no
    /// surface shows is offered again at the next presentation; the refusal stands either
    /// way, armed by the verdict and the detection here, not by the line.
    ///
    /// Called for every announce, so the detection runs without the file lock, like a
    /// query; only when a record is to be marked is the lock taken and the detection run
    /// again on the list as it is under it. A mark another process wrote is loaded as
    /// data and not surfaced again here: that process surfaced it.
    pub(crate) fn note_key_change(
        &self,
        identity_hash: &str,
        name_hash: &str,
        outcome: KeyChangeOutcome,
        now: SystemTime,
    ) -> Vec<MarkedKeyChange> {
        let (Some(seen), Some(name_hash_bytes)) =
            (parse_hash(identity_hash), decode_name_hash(name_hash))
        else {
            return Vec::new();
        };
        let name_hash = hex_lower(&name_hash_bytes);
        let seen_identity = seen.to_hex_string();
        let new_destination = destination_address(&name_hash_bytes, &seen).to_hex_string();
        let detect = |state: &State| -> Option<Vec<BindingConflict>> {
            if state.file.blocked_identities.contains_key(&seen_identity) {
                return None;
            }
            Some(state.binding_conflicts(&seen_identity, &name_hash_bytes))
        };
        let marked = {
            let mut state = self.loaded();
            let Some(conflicts) = detect(&state) else {
                return Vec::new();
            };
            if conflicts.is_empty() {
                let heard = self.presence_collision(
                    &mut state,
                    &name_hash,
                    &name_hash_bytes,
                    &seen_identity,
                    now,
                );
                drop(state);
                if let Some(line) = heard {
                    let namer = self.owner_namer();
                    let offered = self.offer_line(
                        &seen_identity,
                        &line.old_destination,
                        presence_collision_text(
                            &namer,
                            &line.old_destination,
                            &line.old_identity,
                            &seen_identity,
                            &new_destination,
                            outcome,
                        ),
                    );
                    if offered != Offered::Shown {
                        self.inner
                            .lock()
                            .forget_presence(&name_hash, &seen_identity, &line);
                    }
                    if offered == Offered::Dropped {
                        warn!(
                            "Mesh key-change notice for {} was dropped; nothing is marked, the refusal stands and the notice is offered again when the instance is next presented",
                            short(&line.old_destination)
                        );
                    }
                }
                return Vec::new();
            }
            if conflicts.iter().all(|conflict| conflict.already_marked) {
                return Vec::new();
            }
            drop(state);
            let mut state = match self.writing() {
                Ok(writing) => writing,
                Err(err) => {
                    warn!(
                        "Mesh trust list could not record a key change: {}",
                        redact_hashes(&format!("{err:#}"))
                    );
                    return Vec::new();
                }
            };
            let fresh: Vec<BindingConflict> = detect(&state)
                .unwrap_or_default()
                .into_iter()
                .filter(|conflict| !conflict.already_marked)
                .collect();
            if fresh.is_empty() {
                return Vec::new();
            }
            let mark = KeyChanged {
                seen_identity: seen_identity.clone(),
                at: Stamp::new(now),
            };
            let mut file = state.file.clone();
            let on_disk: Vec<String> = fresh
                .iter()
                .filter_map(|conflict| {
                    let entry = file.destinations.get_mut(&conflict.destination_hash)?;
                    entry.key_changed = Some(mark.clone());
                    Some(conflict.destination_hash.clone())
                })
                .collect();
            if !on_disk.is_empty() {
                let mutation = TrustMutation::KeyChanged {
                    destinations: on_disk,
                    seen_identity: seen_identity.clone(),
                };
                let summary = mutation.to_string();
                if let Err(err) = self.commit(&mut state, file, mutation) {
                    warn!(
                        "Mesh trust list could not record a key change: {}",
                        redact_hashes(&format!("{err:#}"))
                    );
                    return Vec::new();
                }
                info!("Mesh {summary}");
            }
            for conflict in &fresh {
                if let Some(entry) = state
                    .session_destinations
                    .get_mut(&conflict.destination_hash)
                {
                    entry.key_changed = Some(mark.clone());
                }
            }
            fresh
                .into_iter()
                .map(|conflict| MarkedKeyChange {
                    destination_hash: conflict.destination_hash,
                    bound_identity: conflict.bound_identity,
                    seen_identity: seen_identity.clone(),
                    label: conflict.label,
                    denied: conflict.denied,
                })
                .collect::<Vec<_>>()
        };
        self.surface_key_changes(&marked, &new_destination, outcome);
        marked
    }

    /// The `(destination, identity)` holding the instance `name_hash` that the presence
    /// rung refuses `seen_identity` for. The holder is the memo's when the instance has
    /// one; otherwise it is the identity under the earliest-heard live peer table row for
    /// the instance, `seen_identity`'s own row counted, among rows under identities trusted
    /// for all destinations: the rung guards the rotation of an identity-tier grant and no
    /// other. None when that holder is `seen_identity` itself or is no longer trusted for
    /// all destinations, or when `seen_identity` holds the instance by a record of its own.
    /// The memo's holder has its destination derived again, since its row may be gone. The
    /// table is not read while no identity is trusted for all destinations or a memo
    /// stands; a memo is only ever armed over a live foreign row, so there is no first
    /// refusal with no row to name a holder from.
    fn heard_under_trusted_for_all(
        &self,
        state: &State,
        name_hash: &str,
        name_hash_bytes: &[u8; NAME_HASH_LEN],
        seen_identity: &str,
        now: SystemTime,
    ) -> Option<(String, String)> {
        if !state.any_trusted_for_all() {
            return None;
        }
        if state.holds_instance(seen_identity, name_hash_bytes) {
            return None;
        }
        let (destination, holder) = match state.presence_memos.get(name_hash) {
            Some(memo) => {
                let destination = destination_address(name_hash_bytes, &parse_hash(&memo.holder)?);
                (destination.to_hex_string(), memo.holder.clone())
            }
            None => {
                let presence = self.presence.lock().as_ref().and_then(Weak::upgrade)?;
                presence
                    .heard_rows(name_hash, now)
                    .into_iter()
                    .find(|row| state.trusted_for_all(&row.identity_hash))
                    .map(|row| (row.destination_hash, row.identity_hash))?
            }
        };
        (!same_hash(&holder, seen_identity) && state.trusted_for_all(&holder))
            .then_some((destination, holder))
    }

    /// `heard_under_trusted_for_all` as the line it earns, deduped while the node runs. A
    /// presenter trusted for all destinations under collision protection is the one the
    /// rung refuses: the memo is armed for it here, as the verdict armed it, and it earns
    /// its own line once per instance, since the line names its remedies. Every other
    /// presenter shares one line per (instance, identity the row holds it under), since
    /// only the holder's own signed announces make such rows and any number of strangers
    /// may present the instance; a served presentation is no refusal and arms no memo. A
    /// refused presenter's line spends the shared line too. Nothing on disk changes.
    fn presence_collision(
        &self,
        state: &mut State,
        name_hash: &str,
        name_hash_bytes: &[u8; NAME_HASH_LEN],
        seen_identity: &str,
        now: SystemTime,
    ) -> Option<PresenceLine> {
        let (old_destination, old_identity) = self.heard_under_trusted_for_all(
            state,
            name_hash,
            name_hash_bytes,
            seen_identity,
            now,
        )?;
        let refused = self.collision_protection() && state.trusted_for_all(seen_identity);
        if refused {
            state.remember_refusal(name_hash, &old_identity, seen_identity);
        }
        let remembered = state.remember_shared_line((name_hash.to_string(), old_identity.clone()));
        let told = refused && state.tell_presence_line(name_hash, seen_identity);
        let due = if refused { told } else { remembered };
        if !due {
            return None;
        }
        debug!(
            "Mesh instance {} heard under identity {} is presented by identity {}; no record carries it",
            short(&old_destination),
            short(&old_identity),
            short(seen_identity)
        );
        Some(PresenceLine {
            old_destination,
            old_identity,
            remembered,
            told,
        })
    }

    /// One line per newly marked record, offered after the store lock is released. Nothing
    /// in the line comes from the peer: the label is the human's own, admitted by
    /// `check_text`, and the rest is hashes. A dropped line is not offered again; the mark
    /// stands and `.mesh peers` shows it.
    fn surface_key_changes(
        &self,
        marked: &[MarkedKeyChange],
        new_destination: &str,
        outcome: KeyChangeOutcome,
    ) {
        let namer = self.owner_namer();
        for change in marked {
            let offered = self.offer_line(
                &change.seen_identity,
                &change.destination_hash,
                key_change_text(&namer, change, new_destination, outcome),
            );
            if offered == Offered::Dropped {
                warn!(
                    "Mesh key-change notice for {} was dropped; the mark stands and .mesh people list shows it",
                    short(&change.destination_hash)
                );
            }
        }
    }

    fn offer_line(&self, seen_identity: &str, destination_hash: &str, text: NoticeText) -> Offered {
        let Some(surface) = self.surface.lock().as_ref().and_then(Weak::upgrade) else {
            debug!(
                "Mesh key change on destination {} was not surfaced: nothing is attached",
                short(destination_hash)
            );
            return Offered::NoSurface;
        };
        let shown = surface.surface(IdleNotify {
            source: Source::Mesh,
            origin: Origin::Peer(short(seen_identity).to_string()),
            text,
            model_note: None,
        });
        if shown {
            Offered::Shown
        } else {
            Offered::Dropped
        }
    }

    /// Trusts one destination by proving which identity announced it, and makes sure that
    /// identity has a record (without `all_destinations`, which only `trust_identity` sets).
    /// The identity comes from the announce's or the knock's own hashes, never from the
    /// caller. Trusting the new destination of an instance whose old records carry a
    /// key-change mark clears those marks: the human has confirmed the new key. Re-trusting
    /// a marked destination itself leaves its mark, since that answers nothing about the
    /// key it was seen under. The presence rung's memo for the instance, if one stands, is
    /// cleared for the same reason as the marks.
    pub(crate) fn trust_destination(
        &self,
        mesh: &dyn LiveMesh,
        destination_hash: &str,
        opts: TrustOptions,
        now: SystemTime,
    ) -> Result<TrustOutcome> {
        let peers = live(mesh)?;
        check_options(&opts)?;
        let peer = resolve_destination(mesh, &peers, destination_hash, now)?;
        let mut state = self.writing()?;
        let mut file = state.file.clone();
        refuse_if_blocked(&file, &peer.identity_hash)?;
        let TrustOptions { label, note } = opts;
        let change = match file.destinations.get_mut(&peer.destination_hash) {
            Some(entry) => {
                entry.identity = peer.identity_hash.clone();
                entry.last_seen_at = Stamp::new(peer.last_seen);
                apply_note(&mut entry.note, note);
                TrustChange::Updated
            }
            None => {
                file.destinations.insert(
                    peer.destination_hash.clone(),
                    DestinationEntry {
                        identity: peer.identity_hash.clone(),
                        added_at: Stamp::new(now),
                        last_seen_at: Stamp::new(peer.last_seen),
                        label: None,
                        note,
                        key_changed: None,
                    },
                );
                TrustChange::Added
            }
        };
        apply_label(
            &mut file,
            &peer.identity_hash,
            Some(&peer.destination_hash),
            label,
        );
        let superseded = decode_name_hash(&peer.name_hash)
            .map(|name_hash| state.binding_conflicts(&peer.identity_hash, &name_hash))
            .unwrap_or_default();
        for conflict in &superseded {
            if let Some(entry) = file.destinations.get_mut(&conflict.destination_hash) {
                entry.key_changed = None;
            }
        }
        file.identities
            .entry(peer.identity_hash.clone())
            .or_insert_with(|| identity_entry(now, peer.last_seen, false));
        let deny_lifted = file
            .denied_destinations
            .remove(&peer.destination_hash)
            .is_some();
        self.commit(
            &mut state,
            file,
            TrustMutation::TrustDestination {
                destination: peer.destination_hash.clone(),
                identity: peer.identity_hash.clone(),
                change,
            },
        )?;
        for conflict in &superseded {
            if let Some(entry) = state
                .session_destinations
                .get_mut(&conflict.destination_hash)
            {
                entry.key_changed = None;
            }
        }
        state.forget_presence_memo(&peer.name_hash);
        // Both now live on disk, so a session twin would list the same hash twice.
        state.session_destinations.remove(&peer.destination_hash);
        state.session_identities.remove(&peer.identity_hash);
        Ok(TrustOutcome {
            identity_hash: peer.identity_hash,
            destination_hash: peer.destination_hash,
            change,
            superseded,
            deny_lifted,
        })
    }

    /// Same proof as `trust_destination`, kept in memory only: the pair is forgotten when
    /// the process ends and never reaches `trust.yaml`. A hash already on disk gets no
    /// session twin: the disk record is the stronger one and lists once.
    #[cfg(test)]
    pub(crate) fn trust_destination_for_session(
        &self,
        mesh: &dyn LiveMesh,
        destination_hash: &str,
        now: SystemTime,
    ) -> Result<TrustOutcome> {
        let peers = live(mesh)?;
        let peer = resolve_destination(mesh, &peers, destination_hash, now)?;
        let mut state = self.loaded();
        refuse_if_blocked(&state.file, &peer.identity_hash)?;
        if state.file.destinations.contains_key(&peer.destination_hash) {
            return Ok(TrustOutcome {
                identity_hash: peer.identity_hash,
                destination_hash: peer.destination_hash,
                change: TrustChange::Updated,
                superseded: Vec::new(),
                deny_lifted: false,
            });
        }
        let change = match state.session_destinations.get_mut(&peer.destination_hash) {
            Some(entry) => {
                entry.identity = peer.identity_hash.clone();
                entry.last_seen_at = Stamp::new(peer.last_seen);
                TrustChange::Updated
            }
            None => {
                state.session_destinations.insert(
                    peer.destination_hash.clone(),
                    DestinationEntry {
                        identity: peer.identity_hash.clone(),
                        added_at: Stamp::new(now),
                        last_seen_at: Stamp::new(peer.last_seen),
                        label: None,
                        note: None,
                        key_changed: None,
                    },
                );
                TrustChange::Added
            }
        };
        if !state.file.identities.contains_key(&peer.identity_hash) {
            state
                .session_identities
                .entry(peer.identity_hash.clone())
                .or_insert_with(|| identity_entry(now, peer.last_seen, false));
        }
        state.forget_presence_memo(&peer.name_hash);
        Ok(TrustOutcome {
            identity_hash: peer.identity_hash,
            destination_hash: peer.destination_hash,
            change,
            superseded: Vec::new(),
            deny_lifted: false,
        })
    }

    /// Trusts every destination of an identity (`--identity`): the record's
    /// `all_destinations` flag is set, or the record is created with it set. Only peer rows
    /// whose destination the identity provably derives count towards `last_seen_at`; the
    /// identity column alone is a claim. Key-change marks naming this identity as the one
    /// seen stand: only trusting the new destination clears one. The grant carries no
    /// per-instance record, so a rotation of this identity is surfaced from the peer table
    /// when heard and never marked.
    pub(crate) fn trust_identity(
        &self,
        mesh: &dyn LiveMesh,
        identity_hash: &str,
        opts: TrustOptions,
        now: SystemTime,
    ) -> Result<TrustChange> {
        let peers = live(mesh)?;
        let identity = valid_hash("identity", identity_hash)?;
        check_options(&opts)?;
        let last_seen = peers
            .snapshot()
            .iter()
            .filter(|peer| {
                same_hash(&peer.identity_hash, &identity) && verified_identity(peer).is_ok()
            })
            .map(|peer| peer.last_seen)
            .max();
        let mut state = self.writing()?;
        let mut file = state.file.clone();
        refuse_if_blocked(&file, &identity)?;
        let TrustOptions { label, note } = opts;
        let (change, granted) = match file.identities.get_mut(&identity) {
            Some(entry) => {
                let granted = !entry.all_destinations;
                entry.all_destinations = true;
                if let Some(seen) = last_seen {
                    entry.last_seen_at = entry.last_seen_at.max(Stamp::new(seen));
                }
                apply_note(&mut entry.note, note);
                (TrustChange::Updated, granted)
            }
            None => {
                let mut entry = identity_entry(now, last_seen.unwrap_or(now), true);
                entry.note = note;
                file.identities.insert(identity.clone(), entry);
                (TrustChange::Added, true)
            }
        };
        apply_label(&mut file, &identity, None, label);
        self.commit(
            &mut state,
            file,
            TrustMutation::TrustIdentity {
                identity: identity.clone(),
                granted,
            },
        )?;
        // The identity now lives on disk, so a session twin would list the same hash twice.
        state.session_identities.remove(&identity);
        Ok(change)
    }

    /// Grants this node's own identity every destination, labelled `this node`, so the
    /// sessions sharing one config dir can message each other with no trust command. Done
    /// once per config dir: once `self_trust_seeded` is set nothing happens, so an untrust
    /// of the grant sticks. A `minted` key is a new identity and is seeded regardless. A
    /// blocked identity gets no grant but the marker all the same, so a later unblock does
    /// not grant it behind the user's back; a grant already there keeps its label. Returns
    /// whether a grant was written. Needs no running mesh: the node calls it while starting.
    pub(crate) fn seed_self_trust(
        &self,
        identity_hash: &str,
        minted: bool,
        now: SystemTime,
    ) -> Result<bool> {
        let identity = valid_hash("identity", identity_hash)?;
        let mut state = self.writing()?;
        state.own_identity = Some(identity.clone());
        if state.file.self_trust_seeded && !minted {
            return Ok(false);
        }
        let mut file = state.file.clone();
        file.self_trust_seeded = true;
        let granted = if file.blocked_identities.contains_key(&identity) {
            false
        } else {
            grant_self(&mut file, &identity, now)
        };
        if file == state.file {
            return Ok(false);
        }
        self.commit(
            &mut state,
            file,
            TrustMutation::TrustIdentity {
                identity: identity.clone(),
                granted,
            },
        )?;
        state.session_identities.remove(&identity);
        Ok(granted)
    }

    /// What `rotate_self_trust` away from `old_hash` would do, for the rotation's dry run.
    pub(crate) fn self_trust_rotation(&self, old_hash: &str) -> SelfTrustRotation {
        planned_self_trust_rotation(&self.loaded().file, &old_hash.to_ascii_lowercase())
    }

    /// Moves this node's own grant from the rotated-away `old_hash` to `new_hash` in one
    /// write; see `planned_self_trust_rotation` for when each half applies. The old grant
    /// is withdrawn as `untrust_identity` withdraws it: the record goes, or keeps only its
    /// binding while destination records name it. The new grant is labelled `this node`,
    /// and a blocked new identity gets none. The new key becomes the own identity whether
    /// or not it is granted, so its grant is never a reason to ask for a destination.
    pub(crate) fn rotate_self_trust(
        &self,
        old_hash: &str,
        new_hash: &str,
        now: SystemTime,
    ) -> Result<SelfTrustRotation> {
        let old = valid_hash("identity", old_hash)?;
        let new = valid_hash("identity", new_hash)?;
        let mut state = self.writing()?;
        let planned = planned_self_trust_rotation(&state.file, &old);
        let mut file = state.file.clone();
        file.self_trust_seeded = true;
        if planned.retired {
            let bound = file
                .destinations
                .values()
                .any(|entry| same_hash(&entry.identity, &old));
            match file.identities.get_mut(&old).filter(|_| bound) {
                Some(entry) => {
                    entry.all_destinations = false;
                    if entry.label.as_deref() == Some(SELF_TRUST_LABEL) {
                        entry.label = None;
                    }
                }
                None => {
                    file.identities.remove(&old);
                }
            }
        }
        let blocked_new = file.blocked_identities.contains_key(&new);
        let granted = if !planned.granted || blocked_new {
            false
        } else {
            grant_self(&mut file, &new, now)
        };
        let rotation = SelfTrustRotation {
            retired: planned.retired,
            granted,
            blocked_old: planned.blocked_old,
            blocked_new: planned.granted && blocked_new,
        };
        if file != state.file {
            self.commit(
                &mut state,
                file,
                TrustMutation::RotateSelf {
                    old,
                    new: new.clone(),
                    retired: rotation.retired,
                    granted,
                },
            )?;
            state.session_identities.remove(&new);
        }
        state.own_identity = Some(new);
        Ok(rotation)
    }

    /// Removes one destination record and nothing else: the identity record stays, and
    /// a deny on the destination stays too, since lifting a block is `undeny_destination`'s
    /// business. Refused when an identity grant covers the instance, because removing the
    /// record alone would change nothing: `deny_destination` refuses one instance of such
    /// an identity. The identity is read from the record, its session twin, or a verified
    /// peer table row, so the refusal can name it. `dry_run` reports the outcome and writes
    /// nothing.
    pub(crate) fn untrust_destination(
        &self,
        mesh: &dyn LiveMesh,
        destination_hash: &str,
        dry_run: bool,
    ) -> Result<UntrustOutcome> {
        let peers = live(mesh)?;
        let destination = normalize_hash(destination_hash);
        let mut state = self.writing()?;
        let mut file = state.file.clone();
        let resolved = resolve_identity(&file, &state, &peers, &destination);
        if let Some(identity) = &resolved
            && file
                .identities
                .get(identity)
                .is_some_and(|entry| entry.all_destinations)
        {
            let namer = namer_of(&file, state.own_identity.as_deref());
            bail!(
                "{} belongs to {}, whom you trust for every session, so revoking this session alone would change nothing. To refuse just this session, run .mesh access block session {destination}. To take back the trust in the user and every session of theirs, run .mesh access revoke user {identity}.",
                namer.who(Some(identity), &destination),
                namer.user(Some(identity))
            );
        }
        let on_disk = file.destinations.remove(&destination);
        let in_session = state.session_destinations.contains_key(&destination);
        let identity = match resolved {
            Some(identity) if on_disk.is_some() || in_session => identity,
            unbound => {
                let namer = namer_of(&file, state.own_identity.as_deref());
                return Err(nothing_to_untrust(
                    &file,
                    &namer,
                    &destination,
                    unbound.as_deref(),
                ));
            }
        };
        let deny_stays = file.denied_destinations.contains_key(&destination);
        if dry_run {
            return Ok(UntrustOutcome {
                identity,
                deny_stays,
            });
        }
        if on_disk.is_some() {
            let mutation = TrustMutation::UntrustDestination {
                destination: destination.clone(),
                identity: identity.clone(),
            };
            self.commit(&mut state, file, mutation)?;
        }
        state.forget_destination(&destination);
        Ok(UntrustOutcome {
            identity,
            deny_stays,
        })
    }

    /// Takes back every grant the identity holds: its grant for all destinations and
    /// every destination record bound to it, on disk and for the session, but for a
    /// blocked destination's record, which grants nothing and keeps the block tied to the
    /// identity. The identity
    /// record itself stays, granting nothing, where it was (on disk, or as a session
    /// twin), so the identity is known but not trusted: each of its destinations is
    /// refused by default, while its requests to be trusted are still filed. Denies on its
    /// destinations, its names in the people section and the envoy memory of it all stay;
    /// `forget_identity` is the sweep. Refused when the list holds no identity record and
    /// no destination bound to it, and when the record grants nothing and nothing is bound:
    /// there is nothing to take back. `dry_run` reports what would go and writes nothing.
    pub(crate) fn untrust_identity(
        &self,
        mesh: &dyn LiveMesh,
        identity_hash: &str,
        dry_run: bool,
    ) -> Result<RevokedUser> {
        live(mesh)?;
        let identity = normalize_hash(identity_hash);
        let mut state = self.writing()?;
        let mut file = state.file.clone();
        let on_disk = file.identities.contains_key(&identity);
        let in_session = state.session_identities.contains_key(&identity);
        let was_granting = file
            .identities
            .get(&identity)
            .or_else(|| state.session_identities.get(&identity))
            .is_some_and(|entry| entry.all_destinations);
        // A blocked session's record grants nothing, the block winning, and it is what ties
        // the block to its user for `forget_identity`, so it stays.
        let removed_on_disk: Vec<String> = file
            .destinations
            .iter()
            .filter(|(hash, entry)| {
                same_hash(&entry.identity, &identity)
                    && !file.denied_destinations.contains_key(*hash)
            })
            .map(|(hash, _)| hash.clone())
            .collect();
        for hash in &removed_on_disk {
            file.destinations.remove(hash);
        }
        let in_session_bound: Vec<String> = state
            .session_destinations
            .iter()
            .filter(|(_, entry)| same_hash(&entry.identity, &identity))
            .map(|(hash, _)| hash.clone())
            .collect();
        let mut removed = removed_on_disk.clone();
        removed.extend(in_session_bound.iter().cloned());
        // The file names the identity of every destination it binds, and a session
        // record has its session twin, so no record means nothing is bound either.
        if !on_disk && !in_session {
            return Err(nothing_to_untrust_identity(
                &namer_of(&file, state.own_identity.as_deref()),
                &identity,
                file.blocked_identities.contains_key(&identity),
            ));
        }
        if !was_granting && removed.is_empty() {
            bail!(
                "{} is known but not trusted already: no grant and no trusted session is recorded for them, so there is nothing to revoke. .mesh access trust user {identity} trusts them, .mesh access forget user {identity} erases them.",
                namer_of(&file, state.own_identity.as_deref()).user(Some(&identity))
            );
        }
        let outcome = RevokedUser {
            was_granting,
            removed,
        };
        if dry_run {
            return Ok(outcome);
        }
        if let Some(entry) = file.identities.get_mut(&identity) {
            entry.all_destinations = false;
        }
        if let Some(twin) = state.session_identities.get_mut(&identity) {
            twin.all_destinations = false;
        }
        if on_disk {
            self.commit(
                &mut state,
                file,
                TrustMutation::UntrustIdentity {
                    identity: identity.clone(),
                    was_granting,
                    removed: removed_on_disk,
                },
            )?;
        }
        for hash in &outcome.removed {
            state.forget_destination(hash);
        }
        Ok(outcome)
    }

    /// Suppresses an identity's knocks and drops its trust records, on disk and for the
    /// session; returns the removed destination hashes. Blocking is the one mutation that
    /// works on an identity the trust list has never seen. The block silences the identity;
    /// a key-change mark naming it as the one seen stands until the new destination is
    /// trusted. Every presence memo naming it, as holder or as a refused presenter, is
    /// cleared: the human has answered the collision it stood for. Whatever the envoy
    /// remembered of the identity's conversations goes too.
    pub(crate) fn block_identity(
        &self,
        mesh: &dyn LiveMesh,
        identity_hash: &str,
        note: Option<String>,
        now: SystemTime,
    ) -> Result<Vec<String>> {
        live(mesh)?;
        let identity = valid_hash("identity", identity_hash)?;
        check_text("note", note.as_deref())?;
        let removed = {
            let mut state = self.writing()?;
            let mut file = state.file.clone();
            let was_granting = file
                .identities
                .remove(&identity)
                .is_some_and(|entry| entry.all_destinations);
            let removed = remove_destinations_of(&mut file, &identity);
            upsert_overlay(&mut file.blocked_identities, identity.clone(), note, now);
            self.commit(
                &mut state,
                file,
                TrustMutation::BlockIdentity {
                    identity: identity.clone(),
                    was_granting,
                    removed: removed.clone(),
                },
            )?;
            state.forget_identity(&identity, &removed);
            state.forget_presence_memos_naming(&identity);
            removed
        };
        self.forget_envoy_memory(&identity);
        Ok(removed)
    }

    /// Removes the block only; trust has to be granted again explicitly. `dry_run` checks
    /// that there is one and writes nothing.
    pub(crate) fn unblock_identity(
        &self,
        mesh: &dyn LiveMesh,
        identity_hash: &str,
        dry_run: bool,
    ) -> Result<()> {
        live(mesh)?;
        let identity = normalize_hash(identity_hash);
        let mut state = self.writing()?;
        let mut file = state.file.clone();
        if file.blocked_identities.remove(&identity).is_none() {
            bail!(
                "{} is not blocked, so there is nothing to unblock; .mesh access block user {identity} blocks them, .mesh access trust user {identity} trusts every session of theirs.",
                namer_of(&file, state.own_identity.as_deref()).user(Some(&identity))
            );
        }
        if dry_run {
            return Ok(());
        }
        self.commit(
            &mut state,
            file,
            TrustMutation::UnblockIdentity { identity },
        )
    }

    /// Refuses one destination whatever its identity's standing: the deny is written and
    /// the destination's trust record, on disk or for the session, goes with it. Works on
    /// an instance of an identity trusted for all, which is its main use, and on a hash
    /// the trust list and the peer table have never seen. The identity is resolved for the
    /// caller's sentence through the record, its session twin or a verified peer table
    /// row. A deny that stands already with no record to remove writes nothing unless it
    /// carries a note, which is upserted. `dry_run` reports the outcome and writes nothing.
    pub(crate) fn deny_destination(
        &self,
        mesh: &dyn LiveMesh,
        destination_hash: &str,
        note: Option<String>,
        now: SystemTime,
        dry_run: bool,
    ) -> Result<DenyOutcome> {
        let peers = live(mesh)?;
        let destination = valid_hash("destination", destination_hash)?;
        check_text("note", note.as_deref())?;
        let mut state = self.writing()?;
        let mut file = state.file.clone();
        let identity = resolve_identity(&file, &state, &peers, &destination);
        let already_denied = file.denied_destinations.contains_key(&destination);
        let on_disk = file.destinations.remove(&destination);
        let record_removed =
            on_disk.is_some() || state.session_destinations.contains_key(&destination);
        let outcome = DenyOutcome {
            identity,
            record_removed,
            already_denied,
        };
        if dry_run || (already_denied && !record_removed && note.is_none()) {
            return Ok(outcome);
        }
        upsert_overlay(
            &mut file.denied_destinations,
            destination.clone(),
            note,
            now,
        );
        self.commit(
            &mut state,
            file,
            TrustMutation::Deny {
                destination: destination.clone(),
                removed: on_disk.map(|entry| entry.identity),
            },
        )?;
        state.forget_destination(&destination);
        Ok(outcome)
    }

    /// Writes the deny overlay alone, the destination's record kept: the shape earlier
    /// releases wrote when untrusting an instance of an identity trusted for all, which a
    /// file on disk can still hold. Tests seed it to cover that shape.
    #[cfg(test)]
    pub(crate) fn seed_deny(
        &self,
        mesh: &dyn LiveMesh,
        destination_hash: &str,
        now: SystemTime,
    ) -> Result<()> {
        live(mesh)?;
        let destination = valid_hash("destination", destination_hash)?;
        let mut state = self.writing()?;
        let mut file = state.file.clone();
        upsert_overlay(
            &mut file.denied_destinations,
            destination.clone(),
            None,
            now,
        );
        self.commit(
            &mut state,
            file,
            TrustMutation::Deny {
                destination,
                removed: None,
            },
        )
    }

    /// Removes the deny only, granting nothing: what serves the destination afterwards is
    /// whatever trust the list already holds for it, read the way `authorize` rules once
    /// the deny is gone (block, then its own record, then its identity's grant). `dry_run`
    /// checks that there is a deny and writes nothing.
    pub(crate) fn undeny_destination(
        &self,
        mesh: &dyn LiveMesh,
        destination_hash: &str,
        dry_run: bool,
    ) -> Result<ServedBy> {
        let peers = live(mesh)?;
        let destination = normalize_hash(destination_hash);
        let mut state = self.writing()?;
        let mut file = state.file.clone();
        let resolved = resolve_identity(&file, &state, &peers, &destination);
        if file.denied_destinations.remove(&destination).is_none() {
            let namer = namer_of(&file, state.own_identity.as_deref());
            let who = namer.who(resolved.as_deref(), &destination);
            if let Some(identity) =
                resolved.filter(|identity| file.blocked_identities.contains_key(identity))
            {
                bail!(
                    "{who} is not blocked, so there is nothing to unblock; its user {} is blocked: .mesh access unblock user {identity} first, then .mesh access trust session {destination} trusts it.",
                    namer.user(Some(&identity))
                );
            }
            bail!(
                "{who} is not blocked, so there is nothing to unblock; .mesh access block session {destination} blocks it, .mesh access trust session {destination} trusts it."
            );
        }
        let served_by = match resolved {
            Some(identity) if file.blocked_identities.contains_key(&identity) => {
                ServedBy::IdentityBlocked(identity)
            }
            Some(identity)
                if destination_in(&file, &state.session_destinations, &destination)
                    .is_some_and(|entry| same_hash(&entry.identity, &identity)) =>
            {
                ServedBy::OwnRecord
            }
            Some(identity)
                if file
                    .identities
                    .get(&identity)
                    .is_some_and(|entry| entry.all_destinations) =>
            {
                ServedBy::IdentityGrant(identity)
            }
            Some(_) => ServedBy::Nothing,
            None => ServedBy::Unresolved,
        };
        if dry_run {
            return Ok(served_by);
        }
        self.commit(&mut state, file, TrustMutation::Undeny { destination })?;
        Ok(served_by)
    }

    /// Erases everything the trust list holds of an identity, so it is a stranger again:
    /// its record, every destination record bound to it, every deny on a destination of
    /// its (bound by record, by session twin, or by a verified peer table row), its block,
    /// its names in the people section (which revoke and block leave in place) and the
    /// presence memos naming it. Whatever the envoy remembered of its conversations
    /// goes too. Never refuses for want of something to erase: the caller holds the knocks,
    /// which the list knows nothing of. `dry_run` reports what would go and writes nothing.
    pub(crate) fn forget_identity(
        &self,
        mesh: &dyn LiveMesh,
        identity_hash: &str,
        dry_run: bool,
    ) -> Result<Forgotten> {
        let peers = live(mesh)?;
        let identity = valid_hash("identity", identity_hash)?;
        let forgotten = {
            let mut state = self.writing()?;
            let mut file = state.file.clone();
            let on_disk = file.identities.remove(&identity);
            let identity_record =
                on_disk.is_some() || state.session_identities.contains_key(&identity);
            let removed = remove_destinations_of(&mut file, &identity);
            let mut instances = removed.clone();
            instances.extend(
                state
                    .session_destinations
                    .iter()
                    .filter(|(_, entry)| same_hash(&entry.identity, &identity))
                    .map(|(hash, _)| hash.clone()),
            );
            let denies: Vec<String> = file
                .denied_destinations
                .keys()
                .filter(|hash| {
                    instances.contains(hash)
                        || resolve_identity(&file, &state, &peers, hash)
                            .is_some_and(|bound| same_hash(&bound, &identity))
                })
                .cloned()
                .collect();
            for hash in &denies {
                file.denied_destinations.remove(hash);
            }
            let blocked = file.blocked_identities.remove(&identity).is_some();
            let names = file.people.remove(&identity).is_some();
            let forgotten = Forgotten {
                identity_record,
                instances,
                denies,
                blocked,
                names,
            };
            if dry_run {
                return Ok(forgotten);
            }
            if on_disk.is_some()
                || !removed.is_empty()
                || !forgotten.denies.is_empty()
                || blocked
                || names
            {
                self.commit(
                    &mut state,
                    file,
                    TrustMutation::ForgetIdentity {
                        identity: identity.clone(),
                        was_granting: on_disk.is_some_and(|entry| entry.all_destinations),
                        removed,
                    },
                )?;
            }
            state.forget_identity(&identity, &forgotten.instances);
            state.forget_presence_memos_naming(&identity);
            forgotten
        };
        self.forget_envoy_memory(&identity);
        Ok(forgotten)
    }

    /// Destination records not seen for `older_than`, judged on the freshest of the disk
    /// `last_seen_at`, the in-memory sighting and a peer-table announce whose identity is
    /// verified to be the record's; removed unless `dry_run`. A refused record is the
    /// operator's answer about that instance and is never pruned. Identities are never
    /// pruned: they are the user's statement about a person, not about an instance that
    /// may be gone.
    pub(crate) fn prune_destinations(
        &self,
        mesh: &dyn LiveMesh,
        older_than: Duration,
        now: SystemTime,
        dry_run: bool,
    ) -> Result<Vec<String>> {
        let peers = live(mesh)?;
        let mut state = self.writing()?;
        let stale: Vec<String> = state
            .file
            .destinations
            .iter()
            .filter(|(hash, _)| !state.file.denied_destinations.contains_key(*hash))
            .filter(|(hash, entry)| {
                let on_record = state.effective_last_seen(hash, entry);
                let last_seen = verified_announce(&peers, hash, entry)
                    .map_or(on_record, |announced| announced.max(on_record));
                // A sighting in the future (clock stepped back) reads as just seen.
                now.duration_since(last_seen).unwrap_or_default() >= older_than
            })
            .map(|(hash, _)| hash.clone())
            .collect();
        if dry_run || stale.is_empty() {
            return Ok(stale);
        }
        let mut file = state.file.clone();
        let pruned = stale
            .iter()
            .filter_map(|hash| {
                file.destinations
                    .remove(hash)
                    .map(|entry| (hash.clone(), entry.identity))
            })
            .collect();
        self.commit(&mut state, file, TrustMutation::Prune { stale: pruned })?;
        for hash in &stale {
            state.seen.remove(hash);
        }
        Ok(stale)
    }

    /// Writes `file` and only then makes it the current list, so a failed write leaves
    /// memory and disk agreeing on the previous state. The observer hears only about a
    /// list that is on disk. The stamp and bytes of what was written are remembered, so
    /// the next look never reloads this process's own write. Only a `Writing` can commit:
    /// the file lock is held for the whole read-modify-write.
    fn commit(
        &self,
        state: &mut Writing<'_>,
        file: TrustFile,
        mutation: TrustMutation,
    ) -> Result<()> {
        let yaml =
            serde_yaml::to_string(&file).context("Failed to serialize the mesh trust list")?;
        let text = format!("{TRUST_FILE_HEADER}{yaml}");
        write_atomically(&self.path, text.as_bytes())?;
        state.on_disk = fs::metadata(&self.path)
            .ok()
            .and_then(|metadata| DiskStamp::of(&metadata, SystemTime::now()));
        state.last_text = Some(text);
        state.last_reload_failure = None;
        state.file = file;
        debug!("Mesh trust list updated: {mutation}");
        // Trust events fire from the store's mutation API so every writer is covered; the
        // .mesh REPL verbs never fire them directly.
        if let Some(observer) = self.observer.load_full() {
            mutation.notify(&**observer);
        }
        Ok(())
    }
}

/// The people section: display names that no access decision, knock or dispatch reads.
/// Writing a name needs no running mesh and fires no trust event.
impl TrustStore {
    /// Every person's and session's winning name, judged against `own_sessions`, the
    /// local session names this node's owner runs under.
    pub(crate) fn people(&self, own_sessions: &[&str]) -> People {
        People::new(&self.loaded().file.people, own_sessions)
    }

    /// `people` with every advertised name left out, so a peer is named by its owner's
    /// aliases or its hashes alone: for text a model may be shown unfenced, where a name
    /// a peer advertised is peer-supplied free text and must not appear.
    pub(crate) fn owner_people(&self, own_sessions: &[&str]) -> People {
        let mut entries = self.loaded().file.people.clone();
        for entry in entries.values_mut() {
            entry.advertised = None;
            for session in entry.sessions.values_mut() {
                session.advertised = None;
            }
        }
        People::new(&entries, own_sessions)
    }

    /// Sets the owner's alias of the person `identity_hash`, or clears it with `None`.
    /// Refused when it breaks a naming rule or reads the same as another owner's alias
    /// or one of `own_sessions`. The identity needs no trust record: naming a stranger
    /// leaves it a stranger.
    pub(crate) fn set_person_alias(
        &self,
        identity_hash: &str,
        alias: Option<&str>,
        own_sessions: &[&str],
    ) -> Result<()> {
        self.set_owner_alias(identity_hash, None, alias, own_sessions)
    }

    /// The same for the session at `destination_hash` of the person `identity_hash`.
    pub(crate) fn set_session_alias(
        &self,
        identity_hash: &str,
        destination_hash: &str,
        alias: Option<&str>,
        own_sessions: &[&str],
    ) -> Result<()> {
        self.set_owner_alias(identity_hash, Some(destination_hash), alias, own_sessions)
    }

    fn set_owner_alias(
        &self,
        identity_hash: &str,
        destination_hash: Option<&str>,
        alias: Option<&str>,
        own_sessions: &[&str],
    ) -> Result<()> {
        let identity = valid_hash("identity", identity_hash)?;
        let destination = destination_hash
            .map(|hash| valid_hash("destination", hash))
            .transpose()?;
        let alias = alias.map(people::owner_alias).transpose()?;
        let mut state = self.writing()?;
        if let Some(alias) = &alias
            && people::owner_alias_taken(
                &state.file.people,
                &identity,
                destination.as_deref(),
                alias,
                own_sessions,
            )
        {
            bail!(people::NAME_TAKEN);
        }
        let mut file = state.file.clone();
        people::set_name(
            &mut file.people,
            &identity,
            destination.as_deref(),
            Slot::Alias,
            alias,
        );
        if file == state.file {
            return Ok(());
        }
        self.commit(&mut state, file, TrustMutation::Names { identity })
    }
}

/// What a peer's status card says it and its user are called.
impl TrustStore {
    /// Keeps what a status card from the session at `destination_hash` of `identity_hash`
    /// says it and its person are called, each cleaned first. Each replaces the one an
    /// earlier card gave, and a field the card left out clears it. An owner's alias is
    /// never touched. Writes only when something changed; returns whether it did.
    /// Nothing here checks the pair, so this unchecked form only seeds names in tests;
    /// the card path keeps names through `record_advertised_if_trusted`.
    #[cfg(test)]
    pub(crate) fn record_advertised(
        &self,
        identity_hash: &str,
        destination_hash: &str,
        person_name: Option<&str>,
        session: Option<&str>,
    ) -> Result<bool> {
        self.record_advertised_when(identity_hash, destination_hash, person_name, session, false)
    }

    /// `record_advertised` only while the trust list allows `identity_hash` at
    /// `destination_hash`, judged under the same write lock as the write, so a revoke or
    /// forget that lands first is never undone by a card read before it. `Ok(false)`, and
    /// nothing written, when the pair is not allowed.
    pub(crate) fn record_advertised_if_trusted(
        &self,
        identity_hash: &str,
        destination_hash: &str,
        person_name: Option<&str>,
        session: Option<&str>,
    ) -> Result<bool> {
        self.record_advertised_when(identity_hash, destination_hash, person_name, session, true)
    }

    fn record_advertised_when(
        &self,
        identity_hash: &str,
        destination_hash: &str,
        person_name: Option<&str>,
        session: Option<&str>,
        only_if_trusted: bool,
    ) -> Result<bool> {
        let identity = valid_hash("identity", identity_hash)?;
        let destination = valid_hash("destination", destination_hash)?;
        let mut state = self.writing()?;
        if only_if_trusted && state.authorize(&identity, &destination).decision != Decision::Allow {
            return Ok(false);
        }
        let mut file = state.file.clone();
        people::set_name(
            &mut file.people,
            &identity,
            None,
            Slot::Advertised,
            person_name.and_then(people::clean_advertised),
        );
        people::set_name(
            &mut file.people,
            &identity,
            Some(&destination),
            Slot::Advertised,
            session.and_then(people::clean_advertised),
        );
        if file == state.file {
            return Ok(false);
        }
        self.commit(&mut state, file, TrustMutation::Names { identity })?;
        Ok(true)
    }
}

impl State {
    /// Makes `file`, as another process wrote it, the current list, and does to the
    /// process-local state what the local mutations do: a hash now on disk loses its
    /// session twin, a destination record that is gone loses its sighting, and an
    /// identity the file no longer lists, or that is newly blocked, is forgotten along
    /// with its session destinations and, for a block, the presence memos naming it. The
    /// identity entries alone decide: `refuse_dangling_identities` keeps every bound
    /// destination's identity entry on disk, so an entry that stays while its grant is
    /// withdrawn reads as the untrust it is. Returns the forgotten identities for the
    /// envoy sweep the caller runs with the lock released. `seen` is kept for every
    /// record still standing.
    fn take_over(&mut self, file: TrustFile) -> (Vec<String>, TrustChanges) {
        let before = std::mem::replace(&mut self.file, file);
        let changed = TrustChanges::between(&before, &self.file);
        for hash in self.file.destinations.keys() {
            self.session_destinations.remove(hash);
        }
        for hash in self.file.identities.keys() {
            self.session_identities.remove(hash);
        }
        let gone: Vec<(String, String)> = before
            .destinations
            .iter()
            .filter(|(hash, _)| !self.file.destinations.contains_key(*hash))
            .map(|(hash, entry)| (hash.clone(), entry.identity.clone()))
            .collect();
        for (hash, _) in &gone {
            self.forget_destination(hash);
        }
        let revoked: BTreeSet<String> = before
            .identities
            .keys()
            .filter(|identity| !self.file.identities.contains_key(*identity))
            .chain(
                self.file
                    .blocked_identities
                    .keys()
                    .filter(|identity| !before.blocked_identities.contains_key(*identity)),
            )
            .cloned()
            .collect();
        for identity in &revoked {
            let removed: Vec<String> = gone
                .iter()
                .filter(|(_, bound)| same_hash(bound, identity))
                .map(|(hash, _)| hash.clone())
                .collect();
            self.forget_identity(identity, &removed);
            if self.file.blocked_identities.contains_key(identity) {
                self.forget_presence_memos_naming(identity);
            }
        }
        (revoked.into_iter().collect(), changed)
    }

    fn effective_last_seen(&self, destination_hash: &str, entry: &DestinationEntry) -> SystemTime {
        self.seen
            .get(destination_hash)
            .map_or(entry.last_seen_at.0, |seen| {
                (*seen).max(entry.last_seen_at.0)
            })
    }

    /// A destination that has just lost its record also loses its in-memory sighting, so a
    /// later re-trust starts from the peer table rather than the old overlay.
    fn forget_destination(&mut self, destination: &str) {
        self.session_destinations.remove(destination);
        self.seen.remove(destination);
    }

    /// `removed` is the on-disk destinations the caller already dropped; the session ones
    /// bound to `identity` go with them.
    fn forget_identity(&mut self, identity: &str, removed: &[String]) {
        self.session_identities.remove(identity);
        let in_session: Vec<String> = self
            .session_destinations
            .iter()
            .filter(|(_, entry)| same_hash(&entry.identity, identity))
            .map(|(hash, _)| hash.clone())
            .collect();
        for hash in removed.iter().chain(&in_session) {
            self.forget_destination(hash);
        }
    }

    /// `identity` is canonical lower hex; see `TrustStore::identity_standing`.
    fn identity_standing(&self, identity: &str) -> IdentityStanding {
        if self.file.blocked_identities.contains_key(identity) {
            return IdentityStanding::Blocked;
        }
        if let Some(entry) = self.file.identities.get(identity) {
            return IdentityStanding::Trusted {
                all_destinations: entry.all_destinations,
            };
        }
        if self.session_identities.contains_key(identity) {
            return IdentityStanding::Trusted {
                all_destinations: false,
            };
        }
        IdentityStanding::Unknown
    }

    /// The record of `destination`, on disk else for the session.
    fn destination(&self, destination: &str) -> Option<&DestinationEntry> {
        destination_in(&self.file, &self.session_destinations, destination)
    }

    /// Every destination record, those on disk first, then those for the session. A hash
    /// in both is yielded twice.
    fn every_destination(&self) -> impl Iterator<Item = (&String, &DestinationEntry)> {
        self.file
            .destinations
            .iter()
            .chain(&self.session_destinations)
    }

    /// `identity` and `destination` are canonical lower hex; see `TrustStore::authorize`.
    fn authorize(&self, identity: &str, destination: &str) -> Verdict {
        if self.file.denied_destinations.contains_key(destination) {
            return Verdict {
                decision: Decision::Refuse,
                rule: Rule::DestinationDenied,
            };
        }
        if self.file.blocked_identities.contains_key(identity) {
            return Verdict {
                decision: Decision::Refuse,
                rule: Rule::IdentityBlocked,
            };
        }
        let bound_to_identity = self
            .destination(destination)
            .is_some_and(|entry| same_hash(&entry.identity, identity));
        if bound_to_identity {
            return Verdict {
                decision: Decision::Allow,
                rule: Rule::DestinationTrusted,
            };
        }
        if self.trusted_for_all(identity) {
            return Verdict {
                decision: Decision::Allow,
                rule: Rule::IdentityTrusted,
            };
        }
        Verdict {
            decision: Decision::Refuse,
            rule: Rule::DefaultClosed,
        }
    }

    fn trusted_for_all(&self, identity: &str) -> bool {
        self.file
            .identities
            .get(identity)
            .is_some_and(|entry| entry.all_destinations)
    }

    fn any_trusted_for_all(&self) -> bool {
        self.file.identities.iter().any(|(identity, entry)| {
            entry.all_destinations && !self.file.blocked_identities.contains_key(identity)
        })
    }

    fn any_other_identity_trusted_for_all(&self) -> bool {
        self.file.identities.iter().any(|(identity, entry)| {
            entry.all_destinations
                && !self.file.blocked_identities.contains_key(identity)
                && !self
                    .own_identity
                    .as_deref()
                    .is_some_and(|own| same_hash(own, identity))
        })
    }

    /// `destination` is canonical lower hex; see `TrustStore::may_be_asked_for`.
    fn may_be_asked_for(&self, destination: &str) -> bool {
        if self.file.denied_destinations.contains_key(destination) {
            return false;
        }
        match self.destination(destination) {
            Some(entry) => self.authorize(&entry.identity, destination).decision == Decision::Allow,
            None => self.any_other_identity_trusted_for_all(),
        }
    }

    /// Records that the presence rung refused `presenter` the instance `name_hash` held by
    /// `holder`: arms the instance's memo if none stands, evicting the oldest memo past
    /// `PRESENCE_SURFACED_CAP`, and adds the presenter to the refused. A standing memo keeps
    /// its holder.
    fn remember_refusal(&mut self, name_hash: &str, holder: &str, presenter: &str) {
        if !self.presence_memos.contains_key(name_hash) {
            self.presence_memo_order.push_back(name_hash.to_string());
            if self.presence_memo_order.len() > PRESENCE_SURFACED_CAP
                && let Some(oldest) = self.presence_memo_order.pop_front()
            {
                self.presence_memos.remove(&oldest);
            }
        }
        self.presence_memos
            .entry(name_hash.to_string())
            .or_insert_with(|| PresenceMemo {
                holder: holder.to_string(),
                ..PresenceMemo::default()
            })
            .refused
            .insert(presenter.to_string());
    }

    /// Records `(name hash, holder)` as having had its shared line told, evicting the oldest
    /// pair past `PRESENCE_SURFACED_CAP`; false when the pair was told already.
    fn remember_shared_line(&mut self, key: (String, String)) -> bool {
        if !self.presence_surfaced.insert(key.clone()) {
            return false;
        }
        self.presence_surfaced_order.push_back(key);
        if self.presence_surfaced_order.len() > PRESENCE_SURFACED_CAP
            && let Some(oldest) = self.presence_surfaced_order.pop_front()
        {
            self.presence_surfaced.remove(&oldest);
        }
        true
    }

    /// Records that `presenter` was told the instance's memo refuses it; false when it had
    /// been told already, or when no memo stands to refuse it.
    fn tell_presence_line(&mut self, name_hash: &str, presenter: &str) -> bool {
        self.presence_memos
            .get_mut(name_hash)
            .is_some_and(|memo| memo.told.insert(presenter.to_string()))
    }

    /// Rolls back the dedupe one detection spent when its line was dropped: the shared
    /// line, if this detection told it, and the presenter's own, if this detection told
    /// it, so the next presentation offers the line again. The memo the detection armed
    /// stands: the refusal was never the line's.
    fn forget_presence(&mut self, name_hash: &str, presenter: &str, line: &PresenceLine) {
        if line.remembered {
            let key = (name_hash.to_string(), line.old_identity.clone());
            self.presence_surfaced.remove(&key);
            self.presence_surfaced_order.retain(|pair| pair != &key);
        }
        if line.told
            && let Some(memo) = self.presence_memos.get_mut(name_hash)
        {
            memo.told.remove(presenter);
        }
    }

    /// Clears the instance's memo: the human trusted a destination of it, which answers
    /// what the memo was waiting on.
    fn forget_presence_memo(&mut self, name_hash: &str) {
        if self.presence_memos.remove(name_hash).is_some() {
            self.presence_memo_order
                .retain(|instance| instance != name_hash);
        }
    }

    /// Clears every memo `identity` is the holder of or was refused by: the human blocked
    /// it, which answers every one of them.
    fn forget_presence_memos_naming(&mut self, identity: &str) {
        self.presence_memos.retain(|_, memo| {
            !same_hash(&memo.holder, identity) && !memo.refused.contains(identity)
        });
        let memos = &self.presence_memos;
        self.presence_memo_order
            .retain(|instance| memos.contains_key(instance));
    }

    /// `identity` is canonical lower hex. An entry whose bound identity does not parse is
    /// skipped: `open` refuses such a file, so none exists, but nothing here panics. Nothing
    /// conflicts once `identity` holds its own trusted record for the instance, both
    /// bindings then being the human's. A denied record conflicts like any other, and so
    /// does one whose `identity` is trusted for all destinations: the verdict decides what
    /// a conflict means, detection only reports it.
    fn binding_conflicts(
        &self,
        identity: &str,
        name_hash: &[u8; NAME_HASH_LEN],
    ) -> Vec<BindingConflict> {
        if self.holds_instance(identity, name_hash) {
            return Vec::new();
        }
        self.every_destination()
            .filter(|(_, entry)| !same_hash(&entry.identity, identity))
            .filter(|(hash, entry)| {
                parse_hash(&entry.identity).is_some_and(|bound| {
                    same_hash(
                        hash,
                        &destination_address(name_hash, &bound).to_hex_string(),
                    )
                })
            })
            .map(|(hash, entry)| BindingConflict {
                destination_hash: hash.clone(),
                bound_identity: entry.identity.clone(),
                label: self.file.session_label(&entry.identity, hash),
                denied: self.file.denied_destinations.contains_key(hash),
                already_marked: entry.key_changed.is_some(),
            })
            .collect()
    }

    /// Whether `identity` is bound, on disk or for the session, to the destination it
    /// derives from `name_hash`.
    fn holds_instance(&self, identity: &str, name_hash: &[u8; NAME_HASH_LEN]) -> bool {
        parse_hash(identity).is_some_and(|seen| {
            let own = destination_address(name_hash, &seen).to_hex_string();
            self.destination(&own)
                .is_some_and(|entry| same_hash(&entry.identity, identity))
        })
    }
}

/// Refuses in place, setting nothing aside, a list it cannot read at this version or with an entry to fix.
fn parse_trust_file(path: &Path, text: &str) -> Result<TrustFile> {
    let mut file: TrustFile = TRUST_STORE
        .decode_versioned(text.as_bytes(), Format::Yaml)
        .map_err(|undecoded| match undecoded {
            Undecoded::Unversioned(err) => {
                anyhow!(err).context(TRUST_STORE.unversioned_refusal(path, None))
            }
            Undecoded::Version(found) => anyhow!(TRUST_STORE.version_refusal(path, None, found)),
            Undecoded::Malformed(err) => anyhow!(err).context(format!(
                "Mesh trust list '{}' could not be parsed as version {TRUST_FILE_VERSION}. {}",
                path.display(),
                TRUST_STORE.remedy.sentence()
            )),
        })?;
    // An entry to fix is a key that is not canonical or a destination bound to an identity
    // the list does not hold.
    refuse_non_canonical_keys(path, &file)?;
    refuse_dangling_identities(path, &file)?;
    migrate_labels(&mut file);
    Ok(file)
}

/// Queries lower-case their inputs and look keys up verbatim, so a hand-edited key that is
/// not lower hex would never match and a deny or block written that way would be inert.
fn refuse_non_canonical_keys(path: &Path, file: &TrustFile) -> Result<()> {
    let hashes = file
        .identities
        .keys()
        .map(|hash| ("identities", hash))
        .chain(file.destinations.keys().map(|hash| ("destinations", hash)))
        .chain(
            file.destinations
                .values()
                .map(|entry| ("destinations (identity field)", &entry.identity)),
        )
        .chain(
            file.destinations
                .values()
                .filter_map(|entry| entry.key_changed.as_ref())
                .map(|mark| {
                    (
                        "destinations (key_changed.seen_identity field)",
                        &mark.seen_identity,
                    )
                }),
        )
        .chain(
            file.denied_destinations
                .keys()
                .map(|hash| ("denied_destinations", hash)),
        )
        .chain(
            file.blocked_identities
                .keys()
                .map(|hash| ("blocked_identities", hash)),
        )
        .chain(file.people.keys().map(|hash| ("people", hash)))
        .chain(file.people.values().flat_map(|person| {
            person
                .sessions
                .keys()
                .map(|hash| ("people (sessions field)", hash))
        }));
    for (section, hash) in hashes {
        if canonical_hash(hash).as_deref() != Some(hash.as_str()) {
            bail!(
                "Mesh trust list '{}' has a non-canonical hash '{hash}' under `{section}`: expected 32 lowercase hex characters. Fix the key, or move the file aside to start a fresh trust list.",
                path.display()
            );
        }
    }
    Ok(())
}

/// Every destination the store writes has its identity's record beside it, so a
/// destination bound to an identity the file does not list is a hand edit gone wrong.
fn refuse_dangling_identities(path: &Path, file: &TrustFile) -> Result<()> {
    for (destination, entry) in &file.destinations {
        if !file.identities.contains_key(&entry.identity) {
            bail!(
                "Mesh trust list '{}' binds destination {destination} to identity {} but has no such entry under `identities`. Fix the file, or move it aside to start a fresh trust list.",
                path.display(),
                entry.identity
            );
        }
    }
    Ok(())
}

fn live(mesh: &dyn LiveMesh) -> Result<Arc<PeerTable>> {
    mesh.peers().ok_or_else(|| anyhow!(MESH_OFF))
}

/// When the peer table's announce for `destination_hash` provably comes from the identity
/// the record is bound to, the time of that announce. A stranger reusing the hash, or an
/// announce that cannot be verified, is no evidence the trusted instance is still around.
fn verified_announce(
    peers: &PeerTable,
    destination_hash: &str,
    entry: &DestinationEntry,
) -> Option<SystemTime> {
    let record = peers.get(destination_hash)?;
    verified_identity(&record)
        .ok()
        .filter(|identity| same_hash(&identity.to_hex_string(), &entry.identity))
        .map(|_| record.last_seen)
}

fn normalize_hash(input: &str) -> String {
    input.trim().to_ascii_lowercase()
}

/// The lower-hex form of a hash the user typed, refused unless it is a well-formed address
/// hash so a typo cannot become a key in the file.
fn valid_hash(what: &str, input: &str) -> Result<String> {
    canonical_hash(&normalize_hash(input))
        .ok_or_else(|| anyhow!("'{input}' is not a valid {what} hash: expected 32 hex characters."))
}

pub(crate) fn parse_hash(text: &str) -> Option<AddressHash> {
    AddressHash::new_from_hex_string(&canonical_hash(text)?).ok()
}

fn check_options(opts: &TrustOptions) -> Result<()> {
    check_text("label", opts.label.as_deref())?;
    check_text("note", opts.note.as_deref())
}

/// The trust list is shown back to the user, so a label or note must not be able to carry a
/// terminal control sequence or a direction override into that listing, nor flood it.
fn check_text(field: &str, text: Option<&str>) -> Result<()> {
    if text.is_some_and(|text| text.chars().count() > 256) {
        bail!("The {field} is longer than 256 characters; nothing was changed.");
    }
    if text.is_some_and(|text| text.chars().any(is_control_or_invisible)) {
        bail!("The {field} contains control or invisible characters; nothing was changed.");
    }
    Ok(())
}

fn refuse_if_blocked(file: &TrustFile, identity: &str) -> Result<()> {
    if file.blocked_identities.contains_key(identity) {
        bail!(
            "{} is blocked. Run `.mesh access unblock user {identity}` first if you want to trust them.",
            namer_of(file, None).user(Some(identity))
        );
    }
    Ok(())
}

/// The namer the store's refusals name peers with: the people section alone, with `you`
/// for this node's own identity when it is known.
fn namer_of(file: &TrustFile, own_identity: Option<&str>) -> Namer {
    Namer::new(People::new(&file.people, &[]), own_identity, HashMap::new())
}

impl TrustStore {
    /// The namer the key-change lines name users and sessions with: your own aliases
    /// and hashes only, since nothing in those lines may come from the peer, with `you`
    /// for this node's own identity when it is known and the names your own sessions on
    /// this config dir run under, once a node attached the instance registry.
    fn owner_namer(&self) -> Namer {
        let own_identity = self.inner.lock().own_identity.clone();
        let registry = self.instance_registry.lock().clone();
        let own_sessions = registry
            .map(|cache_dir| instances::session_names(&cache_dir))
            .unwrap_or_default();
        Namer::new(
            self.owner_people(&[]),
            own_identity.as_deref(),
            own_sessions,
        )
    }
}

fn nothing_to_untrust(
    file: &TrustFile,
    namer: &Namer,
    destination: &str,
    identity: Option<&str>,
) -> anyhow::Error {
    let who = namer.who(identity, destination);
    if file.denied_destinations.contains_key(destination) {
        return anyhow!(
            "{who} is blocked and not trusted, so there is nothing to revoke; .mesh access unblock session {destination} lifts the block."
        );
    }
    if let Some(identity) =
        identity.filter(|identity| file.blocked_identities.contains_key(*identity))
    {
        return anyhow!(
            "{who} is not trusted, so there is nothing to revoke; its user {} is blocked: .mesh access unblock user {identity} first, then .mesh access trust session {destination} trusts it.",
            namer.user(Some(identity))
        );
    }
    anyhow!(
        "{who} is not trusted, so there is nothing to revoke; .mesh access block session {destination} blocks it, .mesh access trust session {destination} trusts it."
    )
}

/// Shared with the REPL's `access revoke user`, which reads the records between the
/// store's dry run and its write. A blocked identity holds no record by construction, so
/// the verbs the plain refusal names would both be wrong for it: `access trust user` is
/// refused while the block stands and `access block user` is already in effect.
pub(crate) fn nothing_to_untrust_identity(
    namer: &Namer,
    identity: &str,
    blocked: bool,
) -> anyhow::Error {
    let user = namer.user(Some(identity));
    if blocked {
        return anyhow!(
            "{user} is blocked and not trusted, so there is nothing to revoke; .mesh access unblock user {identity} lifts the block."
        );
    }
    anyhow!(
        "{user} is not trusted, so there is nothing to revoke; .mesh access trust user {identity} trusts every session of theirs, .mesh access block user {identity} blocks them."
    )
}

/// The record of `destination` in `file`, else in `session`. Takes the file separately
/// from the state, so a mutation can look it up in its working copy.
fn destination_in<'a>(
    file: &'a TrustFile,
    session: &'a BTreeMap<String, DestinationEntry>,
    destination: &str,
) -> Option<&'a DestinationEntry> {
    file.destinations
        .get(destination)
        .or_else(|| session.get(destination))
}

/// The identity `destination` is bound to: by its record, else its session twin, else a
/// peer table row whose binding verifies. A row whose identity column does not derive the
/// destination proves nothing and resolves to `None`.
fn resolve_identity(
    file: &TrustFile,
    state: &State,
    peers: &PeerTable,
    destination: &str,
) -> Option<String> {
    destination_in(file, &state.session_destinations, destination)
        .map(|entry| entry.identity.clone())
        .or_else(|| {
            let peer = peers.get(destination)?;
            verified_identity(&peer)
                .ok()
                .map(|identity| identity.to_hex_string())
        })
}

fn identity_entry(now: SystemTime, last_seen: SystemTime, all_destinations: bool) -> IdentityEntry {
    IdentityEntry {
        added_at: Stamp::new(now),
        last_seen_at: Stamp::new(last_seen),
        label: None,
        note: None,
        all_destinations,
    }
}

/// Gives this node's own `identity` its grant for every destination: an existing record
/// gains the flag and keeps its label, a new one is labelled `this node`. Returns whether
/// the grant is new. It does not check for a block: the caller refuses a blocked identity
/// first, since a blocked identity gets no grant.
fn grant_self(file: &mut TrustFile, identity: &str, now: SystemTime) -> bool {
    match file.identities.get_mut(identity) {
        Some(entry) => !std::mem::replace(&mut entry.all_destinations, true),
        None => {
            let mut entry = identity_entry(now, now, true);
            entry.label = Some(SELF_TRUST_LABEL.to_string());
            file.identities.insert(identity.to_string(), entry);
            true
        }
    }
}

/// The old key's grant for all destinations is useless once its private key is gone, so
/// it goes; the new key takes it over, or is seeded when no grant was ever seeded. A
/// user who withdrew the own grant stays opted out. The new key is not known yet, so
/// whether it is blocked is left to `rotate_self_trust`.
fn planned_self_trust_rotation(file: &TrustFile, old: &str) -> SelfTrustRotation {
    let retired = file
        .identities
        .get(old)
        .is_some_and(|entry| entry.all_destinations);
    SelfTrustRotation {
        retired,
        granted: retired || !file.self_trust_seeded,
        blocked_old: file.blocked_identities.contains_key(old),
        blocked_new: false,
    }
}

fn apply_note(note: &mut Option<String>, new: Option<String>) {
    if new.is_some() {
        *note = new;
    }
}

/// A trust verb's label is the owner's alias of the person, or of the session when a
/// destination is given, kept in the people section; a blank one clears it. It passed
/// `check_text` only, as a label always has: like a migrated label, an alias that breaks
/// a naming rule or collides is kept and simply not used for addressing.
fn apply_label(
    file: &mut TrustFile,
    identity: &str,
    destination: Option<&str>,
    label: Option<String>,
) {
    if let Some(label) = label {
        let alias = (!label.trim().is_empty()).then_some(label);
        people::set_name(&mut file.people, identity, destination, Slot::Alias, alias);
    }
}

fn is_not_self_label(label: &Option<String>) -> bool {
    label.as_deref() != Some(SELF_TRUST_LABEL)
}

/// Moves the labels an older file kept on its records into the people section, in memory
/// and idempotently: an identity's label becomes the owner's alias of the person, a
/// destination's the owner's alias of that session. The `this node` mark on this node's own
/// grant is not a name and stays where it is. An alias already in the people section wins
/// over a label. The next write persists the move.
fn migrate_labels(file: &mut TrustFile) {
    let mut moves = Vec::new();
    for (identity, entry) in &mut file.identities {
        if entry.label.as_deref() == Some(SELF_TRUST_LABEL) {
            continue;
        }
        if let Some(label) = entry.label.take() {
            moves.push((identity.clone(), None, label));
        }
    }
    for (destination, entry) in &mut file.destinations {
        if let Some(label) = entry.label.take() {
            moves.push((entry.identity.clone(), Some(destination.clone()), label));
        }
    }
    for (identity, destination, label) in moves {
        if label.trim().is_empty() {
            continue;
        }
        let existing = file
            .people
            .get(&identity)
            .and_then(|person| match &destination {
                None => person.alias.as_ref(),
                Some(destination) => person
                    .sessions
                    .get(destination)
                    .and_then(|session| session.alias.as_ref()),
            });
        if existing.is_none() {
            people::set_name(
                &mut file.people,
                &identity,
                destination.as_deref(),
                Slot::Alias,
                Some(label),
            );
        }
    }
}

impl TrustFile {
    /// The name the person goes by in the people section, as the trust listings label an
    /// identity record, as it was stored; a name hidden because it collides labels nothing.
    fn person_label(&self, identity: &str) -> Option<String> {
        let entry = self.people.get(identity)?;
        let alias = People::new(&self.people, &[]).person(identity)?.clone();
        stored_label(&alias, entry.alias.as_deref(), entry.advertised.as_deref())
    }

    /// The same for a session, as the trust listings label a destination record.
    fn session_label(&self, identity: &str, destination: &str) -> Option<String> {
        let names = self.people.get(identity)?.sessions.get(destination)?;
        let alias = People::new(&self.people, &[])
            .session(identity, destination)?
            .clone();
        stored_label(&alias, names.alias.as_deref(), names.advertised.as_deref())
    }
}

/// The stored text of the name that won, when it is shown at all.
fn stored_label(
    alias: &people::Alias,
    owner: Option<&str>,
    advertised: Option<&str>,
) -> Option<String> {
    if !alias.displayable() {
        return None;
    }
    match alias.source {
        people::AliasSource::Owner => owner,
        people::AliasSource::Advertised => advertised,
    }
    .map(str::to_string)
}

fn upsert_overlay(
    overlay: &mut BTreeMap<String, OverlayEntry>,
    hash: String,
    note: Option<String>,
    now: SystemTime,
) {
    match overlay.get_mut(&hash) {
        Some(entry) => {
            if note.is_some() {
                entry.note = note;
            }
        }
        None => {
            overlay.insert(
                hash,
                OverlayEntry {
                    added_at: Stamp::new(now),
                    note,
                },
            );
        }
    }
}

fn remove_destinations_of(file: &mut TrustFile, identity: &str) -> Vec<String> {
    let bound: Vec<String> = file
        .destinations
        .iter()
        .filter(|(_, entry)| entry.identity == identity)
        .map(|(hash, _)| hash.clone())
        .collect();
    for hash in &bound {
        file.destinations.remove(hash);
    }
    bound
}

fn overlay_records(overlay: &BTreeMap<String, OverlayEntry>) -> Vec<OverlayRecord> {
    overlay
        .iter()
        .map(|(hash, entry)| OverlayRecord {
            hash: hash.clone(),
            added_at: entry.added_at.0,
            note: entry.note.clone(),
        })
        .collect()
}

struct ResolvedPeer {
    destination_hash: String,
    identity_hash: String,
    /// Lower hex, verified to derive `destination_hash` with `identity_hash`.
    name_hash: String,
    last_seen: SystemTime,
}

/// Finds the announce behind `destination_hash` in the peer table, or failing that its
/// knock in the cache, and proves the identity it recorded derives that destination.
fn resolve_destination(
    mesh: &dyn LiveMesh,
    peers: &PeerTable,
    destination_hash: &str,
    now: SystemTime,
) -> Result<ResolvedPeer> {
    let destination = normalize_hash(destination_hash);
    if let Some(record) = peers.get(&destination) {
        let identity = verified_identity(&record)?;
        return Ok(ResolvedPeer {
            destination_hash: destination,
            identity_hash: identity.to_hex_string(),
            name_hash: record.name_hash.clone(),
            last_seen: record.last_seen,
        });
    }
    let Some(knock) = mesh.knock(&destination, now) else {
        bail!(
            "Session {destination} has not been heard and has not asked to be trusted. Run `.mesh people list` to see the sessions you have heard or `.mesh access requests` to see who asked to be trusted, and trust one of those."
        );
    };
    if knock.name_hash.is_empty() {
        bail!(
            "Session {destination} asked to be trusted before this version kept what proves its user, so its user cannot be verified; wait for it to ask again."
        );
    }
    let identity = verify_binding(
        &destination,
        &knock.identity_hash,
        &knock.name_hash,
        "the knock cache",
    )?;
    Ok(ResolvedPeer {
        destination_hash: destination,
        identity_hash: identity.to_hex_string(),
        name_hash: knock.name_hash,
        last_seen: knock.last_seen,
    })
}

/// Whether a peer row's destination re-derives from its identity column and name hash,
/// which is what makes the identity the row's own rather than a claim. Silent: a row that
/// fails is just not counted.
pub(crate) fn row_derives(record: &PeerRecord) -> bool {
    verified_identity(record).is_ok()
}

/// The identity column is data a peer sent; the derivation is what makes it the peer's own.
fn verified_identity(record: &PeerRecord) -> Result<AddressHash> {
    let destination = &record.destination_hash;
    if record.name_hash.is_empty() {
        bail!(
            "Session {destination} was recorded before its name hash was kept, so its identity cannot be verified yet. Wait for its next announce and try again."
        );
    }
    verify_binding(
        destination,
        &record.identity_hash,
        &record.name_hash,
        "the table of heard sessions",
    )
}

/// Reticulum's own derivation, run on the hashes `source` recorded: `identity_hash` is the
/// destination's owner only if it and `name_hash` derive `destination`.
fn verify_binding(
    destination: &str,
    identity_hash: &str,
    name_hash: &str,
    source: &str,
) -> Result<AddressHash> {
    let name_hash = decode_name_hash(name_hash).ok_or_else(|| {
        anyhow!("The session name hash {source} holds for session {destination} is unreadable; wait until it is heard again.")
    })?;
    let identity = parse_hash(identity_hash).ok_or_else(|| {
        anyhow!("The user hash {source} holds for session {destination} is unreadable; wait until it is heard again.")
    })?;
    let claimed = parse_hash(destination).ok_or_else(|| {
        anyhow!("'{destination}' is not a session hash: expected 32 hex characters.")
    })?;
    let expected = destination_address(&name_hash, &identity);
    if !bool::from(expected.as_slice().ct_eq(claimed.as_slice())) {
        bail!(
            "Session {destination} does not belong to user {} in {source} (that user's key would announce {}); nothing was trusted.",
            identity.to_hex_string(),
            expected.to_hex_string()
        );
    }
    Ok(identity)
}

pub(crate) fn decode_name_hash(hex: &str) -> Option<[u8; NAME_HASH_LEN]> {
    decode_hex(hex)?.try_into().ok()
}

/// The one line a key change earns, opening with a literal `warning: ` or `error: ` so
/// the severity reads without colour. It says "presented under", not "changed": anyone
/// who has heard the session can present it under their own key, so the human confirms
/// with them out of band before trusting the new session, which clears the mark, or
/// blocks the new key's user, which silences it. The same line serves a mark raised by an
/// announce and one raised by a link, a request to be trusted or a stored request, so it
/// names no path and speaks of what the new key gets when it asks, not of what it got.
/// The session is named `<user> / <session>` by `namer`, the human's own label in place
/// of the session when one was set, quoted as they wrote it; the users' keys and the
/// commands carry full hashes, because the human checks and pastes them.
fn key_change_text(
    namer: &Namer,
    change: &MarkedKeyChange,
    new_destination: &str,
    outcome: KeyChangeOutcome,
) -> NoticeText {
    let mut who = namer.who(Some(&change.bound_identity), &change.destination_hash);
    if let Some(label) = &change.label {
        who.session = label.clone();
    }
    let bound = &change.bound_identity;
    let seen = &change.seen_identity;
    let standing = if change.denied {
        "the old key stays refused"
    } else {
        "its grant stays with the old key"
    };
    let rest = match outcome {
        KeyChangeOutcome::Served => format!(
            "{} is bound to the key of user {bound} but was presented under the key of user \
             {seen}, whom you trust for every session, and is served while it asks; the record \
             is marked and {standing}. If they changed their key, confirm with its holder out \
             of band and run .mesh access trust session {new_destination} to clear the mark; \
             otherwise .mesh access block user {seen}",
            dest8_after(&who, &change.destination_hash)
        ),
        KeyChangeOutcome::Refused => format!(
            "{} is bound to the key of user {bound} but was presented under the key of user \
             {seen} and is refused when it asks; {standing} and the new key is a stranger. \
             Confirm with the key's holder out of band before granting anything: if they \
             changed their key, run .mesh access trust session {new_destination} to trust the \
             new key and clear the mark; otherwise .mesh access block user {seen} blocks it",
            dest8_after(&who, &change.destination_hash)
        ),
    };
    let lead = match outcome {
        KeyChangeOutcome::Served => "warning: session ",
        KeyChangeOutcome::Refused => "error: session ",
    };
    NoticeText::default()
        .frame(lead)
        .peer(who.to_string())
        .frame(rest)
}

/// What follows a session's `<user> / <session>` name in a key-change line: its short
/// hash in parentheses, unless the name already ends on it.
fn dest8_after(who: &people::Who, destination: &str) -> String {
    let dest8 = short(destination);
    if who.session.eq_ignore_ascii_case(dest8) {
        String::new()
    } else {
        format!(" ({dest8})")
    }
}

#[cfg(test)]
mod key_change_prefix_tests {
    use super::*;
    use crate::config::CommandPrefix;

    #[test]
    fn the_humans_label_keeps_its_dot_while_the_hints_slash() {
        let change = MarkedKeyChange {
            destination_hash: "ab".repeat(16),
            bound_identity: "cd".repeat(16),
            seen_identity: "ef".repeat(16),
            label: Some(".info".to_string()),
            denied: false,
        };
        for outcome in [KeyChangeOutcome::Served, KeyChangeOutcome::Refused] {
            let text = key_change_text(&Namer::default(), &change, &"12".repeat(16), outcome)
                .render(CommandPrefix::Slash);
            assert!(
                text.contains(&format!(
                    "session cdcdcdcd / .info (abababab) is bound to the key of user {} but was presented",
                    "cd".repeat(16)
                )),
                "{text}"
            );
            assert!(text.contains("run /mesh access trust "), "{text}");
            assert!(!text.contains("/info"), "{text}");
        }
    }

    #[test]
    fn key_change_line_shows_the_hash_unless_the_session_is_it() {
        let namer = Namer::default();
        for (label, who) in [
            (None, "cdcdcdcd / abababab"),
            (Some("laptop"), "cdcdcdcd / laptop (abababab)"),
            (Some("ABABABAB"), "cdcdcdcd / ABABABAB"),
        ] {
            assert_key_change_lines(&namer, label, who);
        }
    }

    #[test]
    fn a_slash_in_the_user_or_session_name_leaves_the_hash_rule_alone() {
        let mut entries = BTreeMap::new();
        entries.insert(
            "cd".repeat(16),
            PersonEntry {
                advertised: Some("ops / team".to_string()),
                ..PersonEntry::default()
            },
        );
        let named = Namer::new(people::People::new(&entries, &[]), None, HashMap::new());
        assert_key_change_lines(&named, None, "ops / team / abababab");
        assert_key_change_lines(
            &Namer::default(),
            Some("work / home"),
            "cdcdcdcd / work / home (abababab)",
        );
    }

    /// Only a session that is its short hash drops it; `people::hash_after`, which looks
    /// at the whole name's ending, would drop it here.
    #[test]
    fn a_session_name_ending_on_its_hash_still_shows_the_hash() {
        let who = "cdcdcdcd / work / abababab";
        assert_key_change_lines(
            &Namer::default(),
            Some("work / abababab"),
            &format!("{who} (abababab)"),
        );
        assert_eq!(people::hash_after(who, &"ab".repeat(16)), "");
    }

    #[test]
    fn presence_collision_line_omits_the_hash_the_session_already_is() {
        let line = |outcome| {
            presence_collision_text(
                &Namer::default(),
                &"ab".repeat(16),
                &"cd".repeat(16),
                &"ef".repeat(16),
                &"12".repeat(16),
                outcome,
            )
            .render(CommandPrefix::Slash)
        };
        assert_eq!(
            line(KeyChangeOutcome::Served),
            "warning: session cdcdcdcd / abababab was heard under the key of user \
             cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd, whom you trust for every session, and is now \
             presented under the key of user efefefefefefefefefefefefefefefef, also trusted for \
             every session, and is served while it asks because collision_protection is off; no \
             record carries the session, so nothing is marked. If they changed their key, \
             confirm with its holder out of band; otherwise /mesh access block user \
             efefefefefefefefefefefefefefefef"
        );
        assert_eq!(
            line(KeyChangeOutcome::Refused),
            "error: session cdcdcdcd / abababab was heard under the key of user \
             cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd, whom you trust for every session, and is now \
             presented under the key of user efefefefefefefefefefefefefefefef, which is refused \
             when it asks; no record carries the session, so nothing is marked. Confirm with the \
             key's holder out of band before granting anything: if they changed their key, run \
             /mesh access trust session 12121212121212121212121212121212; otherwise /mesh access \
             block user efefefefefefefefefefefefefefefef"
        );
    }

    /// Asserts both whole key-change lines for the session `ab..ab` bound to `cd..cd`
    /// and presented under `ef..ef`, labelled `label`, read as `who`.
    fn assert_key_change_lines(namer: &Namer, label: Option<&str>, who: &str) {
        let change = MarkedKeyChange {
            destination_hash: "ab".repeat(16),
            bound_identity: "cd".repeat(16),
            seen_identity: "ef".repeat(16),
            label: label.map(str::to_string),
            denied: false,
        };
        let line = |outcome| {
            key_change_text(namer, &change, &"12".repeat(16), outcome).render(CommandPrefix::Slash)
        };
        assert_eq!(
            line(KeyChangeOutcome::Served),
            format!(
                "warning: session {who} is bound to the key of user \
                 cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd but was presented under the key of user \
                 efefefefefefefefefefefefefefefef, whom you trust for every session, and is \
                 served while it asks; the record is marked and its grant stays with the old \
                 key. If they changed their key, confirm with its holder out of band and run \
                 /mesh access trust session 12121212121212121212121212121212 to clear the mark; \
                 otherwise /mesh access block user efefefefefefefefefefefefefefefef"
            )
        );
        assert_eq!(
            line(KeyChangeOutcome::Refused),
            format!(
                "error: session {who} is bound to the key of user \
                 cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd but was presented under the key of user \
                 efefefefefefefefefefefefefefefef and is refused when it asks; its grant stays \
                 with the old key and the new key is a stranger. Confirm with the key's holder \
                 out of band before granting anything: if they changed their key, run /mesh \
                 access trust session 12121212121212121212121212121212 to trust the new key and \
                 clear the mark; otherwise /mesh access block user \
                 efefefefefefefefefefefefefefefef blocks it"
            )
        );
    }
}

/// Both presence-collision lines: the session's old key.
pub(crate) const PRESENCE_HEARD_UNDER: &str = "was heard under the key of user";
/// Both presence-collision lines: the key the session now presents.
pub(crate) const PRESENCE_NOW_PRESENTED: &str = "is now presented under the key of user";
/// Both presence-collision lines: why no record changes.
pub(crate) const PRESENCE_NOTHING_MARKED: &str =
    "no record carries the session, so nothing is marked";
/// Both presence-collision lines: the hint to block the new key, with the unrendered `.`
/// command prefix that rendering respells.
pub(crate) const PRESENCE_BLOCK_HINT: &str = "otherwise .mesh access block";
/// The served presence-collision warning: why the session is still served.
pub(crate) const PRESENCE_SERVED: &str =
    "is served while it asks because collision_protection is off";
/// The refused presence-collision error: the session's outcome.
pub(crate) const PRESENCE_REFUSED: &str = "is refused when it asks";
/// The refused presence-collision error: the hint to trust the new session, with the
/// unrendered `.` command prefix that rendering respells.
pub(crate) const PRESENCE_TRUST_HINT: &str = "run .mesh access trust";

/// The line a collision found only in the peer table earns. No record carries the
/// session, so nothing is marked and the line says so; the warning names
/// `mesh.collision_protection`, since the presenter is served only while it is off. The
/// session and both users are named by `namer`, quoted as they stand.
fn presence_collision_text(
    namer: &Namer,
    old_destination: &str,
    old_identity: &str,
    seen_identity: &str,
    new_destination: &str,
    outcome: KeyChangeOutcome,
) -> NoticeText {
    let who = namer.who(Some(old_identity), old_destination);
    let dest8 = dest8_after(&who, old_destination);
    let (lead, rest) = match outcome {
        KeyChangeOutcome::Served => (
            "warning: session ",
            format!(
                "{dest8} {PRESENCE_HEARD_UNDER} {old_identity}, whom you trust for every \
                 session, and {PRESENCE_NOW_PRESENTED} {seen_identity}, also trusted for every \
                 session, and {PRESENCE_SERVED}; {PRESENCE_NOTHING_MARKED}. If they changed \
                 their key, confirm with its holder out of band; {PRESENCE_BLOCK_HINT} user \
                 {seen_identity}"
            ),
        ),
        KeyChangeOutcome::Refused => (
            "error: session ",
            format!(
                "{dest8} {PRESENCE_HEARD_UNDER} {old_identity}, whom you trust for every \
                 session, and {PRESENCE_NOW_PRESENTED} {seen_identity}, which \
                 {PRESENCE_REFUSED}; {PRESENCE_NOTHING_MARKED}. Confirm with the key's holder \
                 out of band before granting anything: if they changed their key, \
                 {PRESENCE_TRUST_HINT} session {new_destination}; {PRESENCE_BLOCK_HINT} user \
                 {seen_identity}"
            ),
        ),
    };
    NoticeText::default()
        .frame(lead)
        .peer(who.to_string())
        .frame(rest)
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{
        Announced, MeshOff, MeshOn, TempDir, announced, announced_as, fake_hash, siblings_of,
        t_epoch,
    };
    use super::*;
    use crate::hooks::HookEvent;
    use crate::mesh::events::{
        MeshHooks, RecordingHookSink, TrustHookObserver, env_value, one_fire,
    };
    use crate::mesh::knock::RecordingSurface;
    use crate::mesh::peers::{PEER_TTL, PeerSighting};
    use crate::mesh::session_destination_name;
    use crate::source_scan;
    use crate::testing::{install_log_collector, warn_snapshot};
    use crate::utils::fs::EXCLUSIVE_LOCK_RETRY;

    use rns_transport::identity::PrivateIdentity;
    use rns_transport::rand_core::OsRng;
    use std::sync::atomic::AtomicUsize;

    fn sighting(peer: &Announced) -> PeerSighting {
        PeerSighting {
            destination_hash: peer.destination_hash.clone(),
            identity_hash: peer.identity_hash.clone(),
            name_hash: peer.name_hash.clone(),
            public_key: None,
            display_name: Some("Bob".to_string()),
            protocol_version: 1,
            hops: 1,
        }
    }

    struct Fixture {
        store: TrustStore,
        mesh: MeshOn,
        tmp: TempDir,
    }

    impl Fixture {
        fn new(tag: &str) -> Self {
            let tmp = TempDir::new(tag);
            let store = TrustStore::open(&tmp.path).unwrap();
            let peers = PeerTable::load(tmp.path.join("peers.json"), t_epoch(1_000)).unwrap();
            Self {
                store,
                mesh: MeshOn(Arc::new(peers), Mutex::new(Vec::new())),
                tmp,
            }
        }

        fn announce(&self, peer: &Announced, at: SystemTime) {
            self.mesh.0.observe(sighting(peer), at);
        }

        /// Puts `peer`'s knock in the cache with the hashes it announced, `name_hash` aside.
        fn knocked(&self, peer: &Announced, name_hash: &str, at: SystemTime) {
            self.mesh.1.lock().push((
                peer.destination_hash.clone(),
                KnockProof {
                    identity_hash: peer.identity_hash.clone(),
                    name_hash: name_hash.to_string(),
                    last_seen: at,
                },
            ));
        }

        fn file_bytes(&self) -> Option<Vec<u8>> {
            fs::read(self.store.path()).ok()
        }

        fn reopen(&self) -> TrustStore {
            TrustStore::open(&self.tmp.path).unwrap()
        }

        /// Routes the store's trust events into a recording sink.
        fn observed(&self) -> Arc<RecordingHookSink> {
            let hooks = MeshHooks::default();
            let sink = RecordingHookSink::attach(&hooks);
            self.store.set_observer(Arc::new(TrustHookObserver(hooks)));
            sink
        }

        /// Attaches an envoy memory that records which identities it was told to forget.
        fn remembering(&self) -> Arc<RecordingMemory> {
            let memory = Arc::new(RecordingMemory::default());
            self.store
                .attach_envoy_memory(Arc::downgrade(&memory) as Weak<dyn EnvoyMemorySink>);
            memory
        }

        fn trust_identity(&self, identity_hash: &str, at: SystemTime) -> TrustChange {
            self.store
                .trust_identity(&self.mesh, identity_hash, TrustOptions::default(), at)
                .unwrap()
        }

        fn trust_destination(&self, peer: &Announced, at: SystemTime) -> TrustChange {
            self.store
                .trust_destination(
                    &self.mesh,
                    &peer.destination_hash,
                    TrustOptions::default(),
                    at,
                )
                .unwrap()
                .change
        }
    }

    fn sorted(mut hashes: Vec<String>) -> Vec<String> {
        hashes.sort();
        hashes
    }

    #[derive(Default)]
    struct RecordingMemory(Mutex<Vec<String>>);

    impl RecordingMemory {
        fn forgotten(&self) -> Vec<String> {
            self.0.lock().clone()
        }
    }

    impl EnvoyMemorySink for RecordingMemory {
        fn forget_identity(&self, identity: &str) {
            self.0.lock().push(identity.to_string());
        }

        fn remembered_of(&self, _identity: &str) -> Result<RememberedOf, EnvoyMemoryError> {
            Ok(RememberedOf::default())
        }
    }

    fn verdict(decision: Decision, rule: Rule) -> Verdict {
        Verdict { decision, rule }
    }

    /// The verdict the request dispatcher asks for: `peer`'s identity naming its own instance.
    fn origin_verdict(store: &TrustStore, peer: &Announced) -> Verdict {
        store
            .authorize_origin(
                &parse_hash(&peer.identity_hash).unwrap(),
                &decode_name_hash(&peer.name_hash).unwrap(),
            )
            .verdict
    }

    /// The outcome the announce path hands `note_key_change`: `peer`'s identity judged as
    /// its request would be.
    fn announce_outcome(store: &TrustStore, peer: &Announced) -> KeyChangeOutcome {
        match origin_verdict(store, peer).decision {
            Decision::Allow => KeyChangeOutcome::Served,
            Decision::Refuse => KeyChangeOutcome::Refused,
        }
    }

    fn record(store: &TrustStore, hash: &str) -> TrustRecord {
        store
            .records()
            .into_iter()
            .find(|record| record.hash == hash)
            .unwrap_or_else(|| panic!("no record for {hash}"))
    }

    fn superseded_destinations(outcome: &TrustOutcome) -> Vec<String> {
        outcome
            .superseded
            .iter()
            .map(|conflict| conflict.destination_hash.clone())
            .collect()
    }

    /// A trusted instance and the same instance announced under a fresh identity.
    fn trusted_then_rotated(fx: &Fixture) -> (Announced, Announced) {
        let old = announced("alpha");
        fx.announce(&old, t_epoch(2_000));
        fx.trust_destination(&old, t_epoch(3_000));
        let new = announced("alpha");
        assert_eq!(new.name_hash, old.name_hash);
        (old, new)
    }

    #[test]
    fn same_hash_is_constant_time_shaped() {
        let hash = fake_hash(0xab);
        let mut last_byte_differs = hash.clone();
        last_byte_differs.replace_range(31..32, "c");

        assert!(same_hash(&hash, &hash));
        assert!(!same_hash(&hash, &last_byte_differs));
        assert!(!same_hash("ab", "abc"));
        assert!(same_hash("", ""));
    }

    /// Every production compare of a typed address hash, of a destination against the one
    /// an identity derives, or of a presence holder or a `*_identity` hex string against
    /// another identity, in the `trust` and `message` modules (the latter holds none
    /// today), goes through `same_hash` or `ct_eq`, never through `==` or `!=`. Each
    /// module is read whole, its child files included. The holder of an instance is an
    /// identity hash wherever it is compared, on the verdict rung that refuses a presenter
    /// and in the sweep a block runs over the memos, so `holder` is a subject on its own.
    /// Keyed lookups of a hash the peer already knows (the knock cache, the peer table)
    /// and the membership scans over the user's own records bound to an identity
    /// (`knows_identity`, the sweeps an untrust or a block runs) are not a timing boundary
    /// and stay ordinary compares, which is why the bare `identity` operand of
    /// `entry.identity == identity` is not a subject. The scan reads production code only,
    /// so this test module's own probe literals are not matched.
    #[test]
    fn production_code_never_compares_hashes_with_the_equality_operators() {
        let mesh = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .join("mesh");
        let subjects = [
            "parse_hash(",
            "destination_address(",
            "address_hash",
            "holder",
            "_identity",
        ];
        let operators = [" == ", " != "];
        let shapes = [
            "expected != claimed",
            "expected == claimed",
            "claimed != expected",
            "claimed == expected",
            "== Some(destination_address(",
        ];
        let mut hits = Vec::new();
        for path in ["trust", "message"]
            .into_iter()
            .flat_map(|module| source_scan::module_files(&mesh, module))
        {
            let production = source_scan::production_code(&path);
            let lines: Vec<&str> = production.iter().map(|line| line.trim()).collect();
            for (index, line) in lines.iter().enumerate() {
                // A compare rustfmt split leaves its operator at one line's edge; probe it
                // joined with its other half.
                let neighbour = |offset: usize| lines.get(offset).copied().unwrap_or("");
                let joined = if operators.iter().any(|op| line.ends_with(op.trim())) {
                    [line, " ", neighbour(index + 1)].concat()
                } else if operators.iter().any(|op| line.starts_with(op.trim())) {
                    [neighbour(index.wrapping_sub(1)), " ", line].concat()
                } else {
                    line.to_string()
                };
                let compares = subjects.iter().any(|s| joined.contains(s))
                    && operators.iter().any(|op| joined.contains(op));
                if compares || shapes.iter().any(|shape| joined.contains(shape)) {
                    hits.push(format!(
                        "{}:{}: {line}",
                        path.strip_prefix(&mesh).unwrap_or(&path).display(),
                        index + 1
                    ));
                }
            }
        }
        assert!(
            hits.is_empty(),
            "compare hashes with same_hash or ct_eq, not == or !=:\n{}",
            hits.join("\n")
        );
    }

    #[test]
    fn open_of_missing_file_is_empty_and_creates_nothing() {
        let fx = Fixture::new("trust-missing");

        assert!(fx.store.records().is_empty());
        assert!(fx.store.blocked().is_empty());
        assert_eq!(
            fx.store.authorize(&fake_hash(0x1a), &fake_hash(0x2b)),
            verdict(Decision::Refuse, Rule::DefaultClosed)
        );
        assert!(!fx.tmp.path.join("mesh").exists());
        assert_eq!(fx.store.path(), fx.tmp.path.join("mesh").join("trust.yaml"));
    }

    #[test]
    fn trust_destination_records_the_identity_the_formula_proves() {
        let fx = Fixture::new("trust-formula-ok");
        let peer = announced("alpha");
        fx.announce(&peer, t_epoch(2_000) + Duration::from_millis(250));

        let outcome = fx
            .store
            .trust_destination(
                &fx.mesh,
                &peer.destination_hash.to_ascii_uppercase(),
                TrustOptions {
                    label: Some("Bob".to_string()),
                    note: None,
                },
                t_epoch(3_000) + Duration::from_millis(250),
            )
            .unwrap();

        assert_eq!(outcome.change, TrustChange::Added);
        assert_eq!(outcome.identity_hash, peer.identity_hash);
        assert_eq!(outcome.destination_hash, peer.destination_hash);
        let records = fx.store.records();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].tier, Tier::Identity);
        assert_eq!(records[0].hash, peer.identity_hash);
        assert!(!records[0].all_destinations);
        assert_eq!(records[1].tier, Tier::Destination);
        assert_eq!(records[1].hash, peer.destination_hash);
        assert_eq!(
            records[1].identity.as_deref(),
            Some(peer.identity_hash.as_str())
        );
        assert_eq!(records[1].label.as_deref(), Some("Bob"));
        assert_eq!(
            records[1].added_at,
            t_epoch(3_000),
            "stamps floor to the second"
        );
        assert_eq!(records[1].last_seen_at, t_epoch(2_000));
        assert_eq!(
            fx.store
                .authorize(&peer.identity_hash, &peer.destination_hash),
            verdict(Decision::Allow, Rule::DestinationTrusted)
        );

        let reopened = fx.reopen();
        assert_eq!(
            reopened.records(),
            records,
            "a committed record must equal its reloaded self even when the input had nanos"
        );
    }

    #[test]
    fn trust_destination_refuses_a_tampered_identity_column_and_writes_nothing() {
        let fx = Fixture::new("trust-formula-tampered");
        let peer = announced("alpha");
        let impostor = announced("beta");
        fx.mesh.0.observe(
            PeerSighting {
                identity_hash: impostor.identity_hash.clone(),
                ..sighting(&peer)
            },
            t_epoch(2_000),
        );

        let err = fx
            .store
            .trust_destination(
                &fx.mesh,
                &peer.destination_hash,
                TrustOptions::default(),
                t_epoch(3_000),
            )
            .unwrap_err()
            .to_string();

        assert!(err.contains(&peer.destination_hash), "{err}");
        assert!(err.contains(&impostor.identity_hash), "{err}");
        assert!(fx.store.records().is_empty());
        assert_eq!(fx.file_bytes(), None);
        assert!(!fx.store.is_trusted_identity(&impostor.identity_hash));
        assert!(!fx.store.is_trusted_identity(&peer.identity_hash));
    }

    #[test]
    fn trust_destination_refuses_a_forged_name_hash() {
        let fx = Fixture::new("trust-formula-name");
        let peer = announced("alpha");
        fx.mesh.0.observe(
            PeerSighting {
                name_hash: hex_lower(&[7; 10]),
                ..sighting(&peer)
            },
            t_epoch(2_000),
        );

        let err = fx
            .store
            .trust_destination(
                &fx.mesh,
                &peer.destination_hash,
                TrustOptions::default(),
                t_epoch(3_000),
            )
            .unwrap_err()
            .to_string();

        assert!(err.contains("does not belong to user"), "{err}");
        assert_eq!(fx.file_bytes(), None);
    }

    #[test]
    fn trust_mutation_renders_every_hash_truncated() {
        let identity = fake_hash(0xab);
        let destination = fake_hash(0xcd);
        let mutations = [
            TrustMutation::TrustDestination {
                destination: destination.clone(),
                identity: identity.clone(),
                change: TrustChange::Added,
            },
            TrustMutation::TrustIdentity {
                identity: identity.clone(),
                granted: true,
            },
            TrustMutation::UntrustDestination {
                destination: destination.clone(),
                identity: identity.clone(),
            },
            TrustMutation::UntrustIdentity {
                identity: identity.clone(),
                was_granting: true,
                removed: vec![destination.clone()],
            },
            TrustMutation::ForgetIdentity {
                identity: identity.clone(),
                was_granting: true,
                removed: vec![destination.clone()],
            },
            TrustMutation::BlockIdentity {
                identity: identity.clone(),
                was_granting: false,
                removed: vec![destination.clone()],
            },
            TrustMutation::UnblockIdentity {
                identity: identity.clone(),
            },
            TrustMutation::Deny {
                destination: destination.clone(),
                removed: Some(identity.clone()),
            },
            TrustMutation::Undeny {
                destination: destination.clone(),
            },
            TrustMutation::Prune {
                stale: vec![(destination.clone(), identity.clone())],
            },
            TrustMutation::KeyChanged {
                destinations: vec![destination.clone()],
                seen_identity: identity.clone(),
            },
        ];
        for mutation in &mutations {
            let rendered = mutation.to_string();
            assert!(!rendered.contains(&identity), "{rendered}");
            assert!(!rendered.contains(&destination), "{rendered}");
            let names_a_short_hash =
                rendered.contains(short(&identity)) || rendered.contains(short(&destination));
            assert_eq!(
                names_a_short_hash,
                !matches!(mutation, TrustMutation::Prune { .. }),
                "{rendered}"
            );
        }
    }

    #[test]
    fn trust_destination_of_unknown_peer_points_at_mesh_peers_and_knocks() {
        let fx = Fixture::new("trust-unknown");

        let err = fx
            .store
            .trust_destination(
                &fx.mesh,
                &fake_hash(0x9f),
                TrustOptions::default(),
                t_epoch(3_000),
            )
            .unwrap_err()
            .to_string();

        assert!(err.contains(".mesh people list"), "{err}");
        assert!(err.contains(".mesh access requests"), "{err}");
        assert!(err.contains("has not asked to be trusted"), "{err}");
        assert!(err.contains(&fake_hash(0x9f)), "{err}");
        assert_eq!(fx.file_bytes(), None);
    }

    #[test]
    fn trust_destination_accepts_a_knock_only_instance_the_formula_proves() {
        let fx = Fixture::new("trust-knock-only");
        let peer = announced("alpha");
        fx.knocked(&peer, &peer.name_hash, t_epoch(2_000));

        let outcome = fx
            .store
            .trust_destination(
                &fx.mesh,
                &peer.destination_hash,
                TrustOptions::default(),
                t_epoch(3_000),
            )
            .unwrap();

        assert_eq!(outcome.change, TrustChange::Added);
        assert_eq!(outcome.identity_hash, peer.identity_hash);
        assert_eq!(
            fx.store
                .authorize(&peer.identity_hash, &peer.destination_hash),
            verdict(Decision::Allow, Rule::DestinationTrusted)
        );
        let record = fx
            .store
            .records()
            .into_iter()
            .find(|record| record.hash == peer.destination_hash)
            .unwrap();
        assert_eq!(
            record.last_seen_at,
            t_epoch(2_000),
            "the knock is the sighting"
        );
    }

    #[test]
    fn trust_destination_refuses_a_knock_whose_hashes_do_not_derive_it() {
        let fx = Fixture::new("trust-knock-forged");
        let peer = announced("alpha");
        let other = announced("beta");
        fx.knocked(&peer, &other.name_hash, t_epoch(2_000));

        let err = fx
            .store
            .trust_destination(
                &fx.mesh,
                &peer.destination_hash,
                TrustOptions::default(),
                t_epoch(3_000),
            )
            .unwrap_err()
            .to_string();

        assert!(err.contains("does not belong to user"), "{err}");
        assert!(err.contains("knock cache"), "{err}");
        assert!(fx.store.records().is_empty());
        assert_eq!(fx.file_bytes(), None);
    }

    #[test]
    fn trust_destination_waits_for_a_knock_cached_without_its_name_hash() {
        let fx = Fixture::new("trust-knock-no-name-hash");
        let peer = announced("alpha");
        fx.knocked(&peer, "", t_epoch(2_000));

        let err = fx
            .store
            .trust_destination(
                &fx.mesh,
                &peer.destination_hash,
                TrustOptions::default(),
                t_epoch(3_000),
            )
            .unwrap_err()
            .to_string();

        assert!(
            err.contains("asked to be trusted before this version kept what proves its user"),
            "{err}"
        );
        assert!(err.contains("wait for it to ask again"), "{err}");
        assert_eq!(fx.file_bytes(), None);
    }

    #[test]
    fn the_peer_table_outranks_the_knock_cache_as_the_proof_source() {
        let fx = Fixture::new("trust-announce-over-knock");
        let peer = announced("alpha");
        let other = announced("beta");
        fx.announce(&peer, t_epoch(2_000));
        fx.knocked(&peer, &other.name_hash, t_epoch(2_500));

        let outcome = fx
            .store
            .trust_destination(
                &fx.mesh,
                &peer.destination_hash,
                TrustOptions::default(),
                t_epoch(3_000),
            )
            .unwrap();

        assert_eq!(outcome.identity_hash, peer.identity_hash);
        let record = fx
            .store
            .records()
            .into_iter()
            .find(|record| record.hash == peer.destination_hash)
            .unwrap();
        assert_eq!(
            record.last_seen_at,
            t_epoch(2_000),
            "the announce is the sighting"
        );
    }

    #[test]
    fn trust_destination_waits_for_a_peer_recorded_without_its_name_hash() {
        let fx = Fixture::new("trust-no-name-hash");
        let peer = announced("alpha");
        fx.mesh.0.observe(
            PeerSighting {
                name_hash: String::new(),
                ..sighting(&peer)
            },
            t_epoch(2_000),
        );

        let err = fx
            .store
            .trust_destination(
                &fx.mesh,
                &peer.destination_hash,
                TrustOptions::default(),
                t_epoch(3_000),
            )
            .unwrap_err()
            .to_string();

        assert!(err.contains("next announce"), "{err}");
        assert_eq!(fx.file_bytes(), None);
    }

    #[test]
    fn trust_destination_twice_updates_in_place_and_keeps_the_identity_record() {
        let fx = Fixture::new("trust-twice");
        let peer = announced("alpha");
        fx.announce(&peer, t_epoch(2_000));
        fx.store
            .trust_identity(
                &fx.mesh,
                &peer.identity_hash,
                TrustOptions {
                    label: Some("Bob".to_string()),
                    note: None,
                },
                t_epoch(2_500),
            )
            .unwrap();
        fx.store
            .trust_destination(
                &fx.mesh,
                &peer.destination_hash,
                TrustOptions::default(),
                t_epoch(3_000),
            )
            .unwrap();
        fx.announce(&peer, t_epoch(4_000));

        let outcome = fx
            .store
            .trust_destination(
                &fx.mesh,
                &peer.destination_hash,
                TrustOptions {
                    label: None,
                    note: Some("laptop".to_string()),
                },
                t_epoch(5_000),
            )
            .unwrap();

        assert_eq!(outcome.change, TrustChange::Updated);
        let records = fx.store.records();
        assert_eq!(records.len(), 2);
        assert!(
            records[0].all_destinations,
            "trust_destination must not clear --identity"
        );
        assert_eq!(records[0].label.as_deref(), Some("Bob"));
        assert_eq!(records[1].added_at, t_epoch(3_000));
        assert_eq!(records[1].last_seen_at, t_epoch(4_000));
        assert_eq!(records[1].note.as_deref(), Some("laptop"));
    }

    #[test]
    fn trust_identity_sets_the_flag_without_a_third_tier() {
        let fx = Fixture::new("trust-identity");
        let identity = fake_hash(0xab);

        let change = fx
            .store
            .trust_identity(
                &fx.mesh,
                &identity.to_ascii_uppercase(),
                TrustOptions::default(),
                t_epoch(3_000),
            )
            .unwrap();

        assert_eq!(change, TrustChange::Added);
        let records = fx.store.records();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].tier, Tier::Identity);
        assert_eq!(records[0].hash, identity);
        assert!(records[0].all_destinations);
        assert!(fx.store.is_trusted_identity(&identity));
        assert_eq!(
            fx.store.authorize(&identity, &fake_hash(0xcd)),
            verdict(Decision::Allow, Rule::IdentityTrusted)
        );
        let text = String::from_utf8(fx.file_bytes().unwrap()).unwrap();
        assert!(text.contains("all_destinations: true"), "{text}");
        assert!(!text.contains("tier"), "{text}");
    }

    #[test]
    fn trust_identity_refuses_a_malformed_hash() {
        let fx = Fixture::new("trust-identity-bad");

        let err = fx
            .store
            .trust_identity(&fx.mesh, "bob", TrustOptions::default(), t_epoch(3_000))
            .unwrap_err()
            .to_string();

        assert!(err.contains("32 hex"), "{err}");
        assert_eq!(fx.file_bytes(), None);
    }

    #[test]
    fn trust_identity_seeds_last_seen_only_from_rows_the_formula_proves() {
        let fx = Fixture::new("trust-identity-last-seen");
        let peer = announced("alpha");
        let impostor = announced("beta");
        fx.mesh.0.observe(
            PeerSighting {
                identity_hash: peer.identity_hash.clone(),
                ..sighting(&impostor)
            },
            t_epoch(9_000),
        );

        fx.store
            .trust_identity(
                &fx.mesh,
                &peer.identity_hash,
                TrustOptions::default(),
                t_epoch(3_000),
            )
            .unwrap();

        assert_eq!(
            fx.store.records()[0].last_seen_at,
            t_epoch(3_000),
            "a row that merely claims the identity must not move last_seen_at"
        );

        fx.announce(&peer, t_epoch(4_000));
        fx.store
            .trust_identity(
                &fx.mesh,
                &peer.identity_hash,
                TrustOptions::default(),
                t_epoch(5_000),
            )
            .unwrap();

        assert_eq!(fx.store.records()[0].last_seen_at, t_epoch(4_000));

        assert!(!fx.mesh.0.sweep(t_epoch(9_000) + PEER_TTL).is_empty());
        assert!(fx.mesh.0.snapshot().is_empty());
        fx.store
            .trust_identity(
                &fx.mesh,
                &peer.identity_hash,
                TrustOptions::default(),
                t_epoch(20_000),
            )
            .unwrap();

        assert_eq!(
            fx.store.records()[0].last_seen_at,
            t_epoch(4_000),
            "with no row to prove a sighting, a re-run must not fabricate one"
        );
    }

    #[test]
    fn labels_and_notes_refuse_control_characters() {
        let fx = Fixture::new("trust-text-hygiene");
        let peer = announced("alpha");
        fx.announce(&peer, t_epoch(2_000));
        let identity = fake_hash(0xaa);
        let bidi = "Bob\u{202e}".to_string();
        let newline = "two\nlines".to_string();

        let attempts: Vec<(&str, Result<()>)> = vec![
            (
                "label",
                fx.store
                    .trust_destination(
                        &fx.mesh,
                        &peer.destination_hash,
                        TrustOptions {
                            label: Some(bidi.clone()),
                            note: None,
                        },
                        t_epoch(3_000),
                    )
                    .map(drop),
            ),
            (
                "note",
                fx.store
                    .trust_destination(
                        &fx.mesh,
                        &peer.destination_hash,
                        TrustOptions {
                            label: None,
                            note: Some(newline.clone()),
                        },
                        t_epoch(3_000),
                    )
                    .map(drop),
            ),
            (
                "label",
                fx.store
                    .trust_identity(
                        &fx.mesh,
                        &identity,
                        TrustOptions {
                            label: Some(newline.clone()),
                            note: None,
                        },
                        t_epoch(3_000),
                    )
                    .map(drop),
            ),
            (
                "note",
                fx.store
                    .trust_identity(
                        &fx.mesh,
                        &identity,
                        TrustOptions {
                            label: None,
                            note: Some(bidi.clone()),
                        },
                        t_epoch(3_000),
                    )
                    .map(drop),
            ),
            (
                "note",
                fx.store
                    .deny_destination(
                        &fx.mesh,
                        &peer.destination_hash,
                        Some(bidi),
                        t_epoch(3_000),
                        false,
                    )
                    .map(drop),
            ),
            (
                "note",
                fx.store
                    .block_identity(&fx.mesh, &identity, Some(newline), t_epoch(3_000))
                    .map(drop),
            ),
        ];

        for (field, result) in attempts {
            let err = result
                .err()
                .unwrap_or_else(|| panic!("a {field} with control characters must be refused"))
                .to_string();
            assert!(err.contains(field), "{err}");
            assert!(err.contains("control"), "{err}");
        }
        let err = fx
            .store
            .trust_identity(
                &fx.mesh,
                &identity,
                TrustOptions {
                    label: Some("x".repeat(257)),
                    note: None,
                },
                t_epoch(3_000),
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("label is longer than 256"), "{err}");
        assert!(fx.store.records().is_empty());
        assert!(fx.store.denied().is_empty());
        assert!(fx.store.blocked().is_empty());
        assert_eq!(fx.file_bytes(), None);
    }

    #[test]
    fn labels_keep_a_variation_selector_and_refuse_a_soft_hyphen() {
        let fx = Fixture::new("trust-text-variation-selector");
        let identity = fake_hash(0xac);
        let heart = "Alex \u{2764}\u{FE0F}";

        let change = fx
            .store
            .trust_identity(
                &fx.mesh,
                &identity,
                TrustOptions {
                    label: Some(heart.to_string()),
                    note: Some("styled \u{9053}\u{E0100}".to_string()),
                },
                t_epoch(3_000),
            )
            .unwrap();

        assert_eq!(change, TrustChange::Added);
        let records = fx.reopen().records();
        assert_eq!(records.len(), 1);
        assert_eq!(
            records[0].label.as_deref(),
            Some(heart),
            "a variation selector is kept verbatim in the trust list"
        );
        assert_eq!(records[0].note.as_deref(), Some("styled \u{9053}\u{E0100}"));

        let err = fx
            .store
            .trust_identity(
                &fx.mesh,
                &identity,
                TrustOptions {
                    label: Some("so\u{00AD}ft".to_string()),
                    note: None,
                },
                t_epoch(3_100),
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("label"), "{err}");
        assert!(err.contains("control or invisible"), "{err}");
        let records = fx.reopen().records();
        assert_eq!(
            records[0].label.as_deref(),
            Some(heart),
            "nothing was changed"
        );
    }

    #[test]
    fn malformed_hashes_are_refused_without_panicking() {
        let fx = Fixture::new("trust-hash-shapes");
        let non_ascii_32_bytes = format!("\u{20ac}{}", "a".repeat(29));
        assert_eq!(non_ascii_32_bytes.len(), 32);
        let inputs = [
            non_ascii_32_bytes,
            "a".repeat(31),
            "a".repeat(33),
            format!("g{}", "a".repeat(31)),
        ];

        for input in &inputs {
            assert_eq!(canonical_hash(input), None, "{input:?}");
            let err = fx
                .store
                .trust_identity(&fx.mesh, input, TrustOptions::default(), t_epoch(3_000))
                .unwrap_err()
                .to_string();
            assert!(err.contains("32 hex"), "{input:?}: {err}");
            let err = fx
                .store
                .deny_destination(&fx.mesh, input, None, t_epoch(3_000), false)
                .unwrap_err()
                .to_string();
            assert!(err.contains("32 hex"), "{input:?}: {err}");
            assert!(
                fx.store
                    .trust_destination(&fx.mesh, input, TrustOptions::default(), t_epoch(3_000))
                    .is_err()
            );
        }
        assert_eq!(
            canonical_hash(&fake_hash(0xab).to_ascii_uppercase()),
            Some(fake_hash(0xab))
        );
        assert_eq!(fx.file_bytes(), None);
    }

    #[test]
    fn drop_reason_names_unknown_and_blocked_and_lets_both_trusted_forms_through() {
        assert_eq!(
            IdentityStanding::Unknown.drop_reason(),
            Some(DropReason::Unknown)
        );
        assert_eq!(
            IdentityStanding::Blocked.drop_reason(),
            Some(DropReason::Blocked)
        );
        for all_destinations in [true, false] {
            assert_eq!(
                IdentityStanding::Trusted { all_destinations }.drop_reason(),
                None
            );
        }
        assert_eq!(DropReason::Unknown.as_str(), "unknown");
        assert_eq!(DropReason::Blocked.as_str(), "blocked");
    }

    #[test]
    fn identity_standing_distinguishes_unknown_blocked_and_the_two_trusted_forms() {
        let fx = Fixture::new("trust-standing");
        let peer = announced("alpha");
        fx.announce(&peer, t_epoch(2_000));
        let other_dest = fake_hash(0xcd);

        assert_eq!(
            fx.store.identity_standing(&peer.identity_hash),
            IdentityStanding::Unknown
        );
        assert!(!fx.store.is_trusted_identity(&peer.identity_hash));

        fx.store
            .trust_destination(
                &fx.mesh,
                &peer.destination_hash,
                TrustOptions::default(),
                t_epoch(3_000),
            )
            .unwrap();

        assert_eq!(
            fx.store.identity_standing(&peer.identity_hash),
            IdentityStanding::Trusted {
                all_destinations: false
            }
        );
        assert_eq!(
            fx.store.authorize(&peer.identity_hash, &other_dest),
            verdict(Decision::Refuse, Rule::DefaultClosed)
        );
        assert!(
            fx.store.is_trusted_identity(&peer.identity_hash),
            "a known identity may knock from an untrusted destination; this is the knock case, not an allow"
        );

        fx.store
            .trust_identity(
                &fx.mesh,
                &peer.identity_hash,
                TrustOptions::default(),
                t_epoch(3_000),
            )
            .unwrap();

        assert_eq!(
            fx.store.identity_standing(&peer.identity_hash),
            IdentityStanding::Trusted {
                all_destinations: true
            }
        );
        assert_eq!(
            fx.store.authorize(&peer.identity_hash, &other_dest),
            verdict(Decision::Allow, Rule::IdentityTrusted)
        );

        fx.store
            .block_identity(&fx.mesh, &peer.identity_hash, None, t_epoch(4_000))
            .unwrap();

        assert_eq!(
            fx.store.identity_standing(&peer.identity_hash),
            IdentityStanding::Blocked
        );
        assert!(!fx.store.is_trusted_identity(&peer.identity_hash));
        assert_eq!(
            fx.store.authorize(&peer.identity_hash, &other_dest),
            verdict(Decision::Refuse, Rule::IdentityBlocked)
        );
        assert_eq!(
            fx.store
                .authorize(&peer.identity_hash, &peer.destination_hash),
            verdict(Decision::Refuse, Rule::IdentityBlocked)
        );

        let session = announced("beta");
        fx.announce(&session, t_epoch(4_000));
        fx.store
            .trust_destination_for_session(&fx.mesh, &session.destination_hash, t_epoch(4_000))
            .unwrap();
        assert_eq!(
            fx.store.identity_standing(&session.identity_hash),
            IdentityStanding::Trusted {
                all_destinations: false
            }
        );
    }

    /// `verdicts` answers each pair as `authorize` and `identity_standing` would, in the
    /// order asked, case-folded, and checks the file once for the whole batch.
    #[test]
    fn verdicts_match_the_single_lookups_pairwise_from_one_reload_check() {
        let fx = Fixture::new("trust-verdicts");
        let trusted = announced("alpha");
        let covered = announced("beta");
        let blocked = announced("gamma");
        let stranger = announced("delta");
        for peer in [&trusted, &covered, &blocked, &stranger] {
            fx.announce(peer, t_epoch(2_000));
        }
        fx.store
            .trust_destination(
                &fx.mesh,
                &trusted.destination_hash,
                TrustOptions::default(),
                t_epoch(3_000),
            )
            .unwrap();
        fx.store
            .trust_identity(
                &fx.mesh,
                &covered.identity_hash,
                TrustOptions::default(),
                t_epoch(3_000),
            )
            .unwrap();
        fx.store
            .block_identity(&fx.mesh, &blocked.identity_hash, None, t_epoch(3_000))
            .unwrap();
        fx.store
            .deny_destination(
                &fx.mesh,
                &stranger.destination_hash,
                None,
                t_epoch(3_000),
                false,
            )
            .unwrap();

        let peers = [&trusted, &covered, &blocked, &stranger];
        let expected: Vec<(Verdict, IdentityStanding)> = peers
            .iter()
            .map(|peer| {
                (
                    fx.store
                        .authorize(&peer.identity_hash, &peer.destination_hash),
                    fx.store.identity_standing(&peer.identity_hash),
                )
            })
            .collect();
        let upper: Vec<(String, String)> = peers
            .iter()
            .map(|peer| {
                (
                    peer.identity_hash.to_ascii_uppercase(),
                    peer.destination_hash.to_ascii_uppercase(),
                )
            })
            .collect();
        let stats = fx.store.stat_count();
        let verdicts = fx.store.verdicts(
            upper
                .iter()
                .map(|(identity, destination)| (identity.as_str(), destination.as_str())),
        );
        assert_eq!(
            fx.store.stat_count() - stats,
            1,
            "one reload check per batch"
        );
        assert_eq!(verdicts, expected);
        assert_eq!(
            verdicts
                .iter()
                .map(|(verdict, _)| verdict.rule)
                .collect::<Vec<_>>(),
            [
                Rule::DestinationTrusted,
                Rule::IdentityTrusted,
                Rule::IdentityBlocked,
                Rule::DestinationDenied
            ]
        );
        assert!(fx.store.verdicts(std::iter::empty()).is_empty());
    }

    #[test]
    fn file_is_versioned_yaml_with_stable_key_order() {
        let fx = Fixture::new("trust-yaml");
        let peer = announced("alpha");
        fx.announce(&peer, t_epoch(1_790_000_000));
        fx.store
            .trust_destination(
                &fx.mesh,
                &peer.destination_hash,
                TrustOptions {
                    label: Some("Bob".to_string()),
                    note: None,
                },
                t_epoch(1_790_000_000),
            )
            .unwrap();
        fx.store
            .deny_destination(
                &fx.mesh,
                &fake_hash(0xdd),
                Some("noisy".to_string()),
                t_epoch(1_790_000_000),
                false,
            )
            .unwrap();
        fx.store
            .block_identity(&fx.mesh, &fake_hash(0xbb), None, t_epoch(1_790_000_000))
            .unwrap();

        let text = String::from_utf8(fx.file_bytes().unwrap()).unwrap();

        let expected = format!(
            "{TRUST_FILE_HEADER}version: {TRUST_FILE_VERSION}\n\
             identities:\n  {id}:\n    added_at: {ts}\n    last_seen_at: {ts}\n    note: null\n    all_destinations: false\n\
             destinations:\n  {dest}:\n    identity: {id}\n    added_at: {ts}\n    last_seen_at: {ts}\n    note: null\n\
             denied_destinations:\n  {denied}:\n    added_at: {ts}\n    note: noisy\n\
             blocked_identities:\n  {blocked}:\n    added_at: {ts}\n    note: null\n\
             people:\n  {id}:\n    sessions:\n      {dest}:\n        alias: Bob\n",
            id = peer.identity_hash,
            dest = peer.destination_hash,
            denied = fake_hash(0xdd),
            blocked = fake_hash(0xbb),
            ts = rfc3339_utc(t_epoch(1_790_000_000)),
        );
        assert_eq!(text, expected);
        assert_eq!(
            siblings_of(fx.store.path()),
            ["trust.yaml", "trust.yaml.lock"],
            "the atomic write leaves no temp file behind"
        );
    }

    #[test]
    fn the_trust_file_header_is_ascii_comment_lines() {
        assert!(TRUST_FILE_HEADER.is_ascii());
        assert!(TRUST_FILE_HEADER.ends_with('\n'));
        for line in TRUST_FILE_HEADER.lines() {
            assert!(line.starts_with("# "), "{line:?}");
            assert!(line.len() <= 100, "{line:?}");
        }
        for section in [
            "version:",
            "identities:",
            "destinations:",
            "denied_destinations:",
            "blocked_identities:",
            "people:",
        ] {
            assert!(
                TRUST_FILE_HEADER.contains(&format!("# {section}")),
                "the header explains {section}"
            );
        }
        for key in [
            "added_at",
            "last_seen_at",
            "label",
            "note",
            "identity",
            "key_changed",
            "alias",
            "advertised",
            "sessions",
        ] {
            assert!(TRUST_FILE_HEADER.contains(key), "the header names {key}");
        }
    }

    #[test]
    fn a_written_trust_file_reloads_with_its_header() {
        let fx = Fixture::new("trust-header-reopen");
        let peer = announced("alpha");
        fx.announce(&peer, t_epoch(3_000));
        fx.trust_destination(&peer, t_epoch(3_000));
        let text = String::from_utf8(fx.file_bytes().unwrap()).unwrap();
        assert!(text.starts_with(TRUST_FILE_HEADER), "{text}");

        let reopened = fx.reopen();

        assert_eq!(
            reopened.authorize(&peer.identity_hash, &peer.destination_hash),
            verdict(Decision::Allow, Rule::DestinationTrusted)
        );
        assert_eq!(
            reopened.identity_standing(&peer.identity_hash),
            IdentityStanding::Trusted {
                all_destinations: false
            }
        );
        assert_eq!(listed(&reopened), listed(&fx.store));
    }

    mod self_trust_tests {
        use super::*;

        fn own_record(store: &TrustStore, identity: &str) -> Option<TrustRecord> {
            store
                .records()
                .into_iter()
                .find(|record| record.tier == Tier::Identity && record.hash == identity)
        }

        fn seeded_on_disk(fx: &Fixture) -> bool {
            let text = String::from_utf8(fx.file_bytes().unwrap()).unwrap();
            parse_trust_file(fx.store.path(), &text)
                .unwrap()
                .self_trust_seeded
        }

        #[test]
        fn a_version_2_file_without_the_marker_loads_unseeded_and_a_seeded_one_reloads_seeded() {
            let fx = Fixture::new("trust-self-seed-round-trip");
            let path = fx.store.path().to_path_buf();
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, format!("version: {TRUST_FILE_VERSION}\n")).unwrap();
            assert!(
                !parse_trust_file(&path, &fs::read_to_string(&path).unwrap())
                    .unwrap()
                    .self_trust_seeded
            );

            let identity = fake_hash(0x5e);
            assert!(
                fx.store
                    .seed_self_trust(&identity, false, t_epoch(2_000))
                    .unwrap()
            );

            let text = String::from_utf8(fx.file_bytes().unwrap()).unwrap();
            assert!(text.contains("\nself_trust_seeded: true\n"), "{text}");
            assert!(text.contains(&format!("version: {TRUST_FILE_VERSION}\n")));
            assert!(seeded_on_disk(&fx));
            let reopened = fx.reopen();
            assert!(
                !reopened
                    .seed_self_trust(&identity, false, t_epoch(3_000))
                    .unwrap()
            );
            assert_eq!(fx.file_bytes().unwrap(), text.into_bytes());
        }

        #[test]
        fn an_unseeded_list_is_written_without_the_marker() {
            let fx = Fixture::new("trust-self-seed-absent");
            fx.trust_identity(&fake_hash(0x11), t_epoch(2_000));

            let text = String::from_utf8(fx.file_bytes().unwrap()).unwrap();
            assert!(!text.contains("\nself_trust_seeded:"), "{text}");
        }

        #[test]
        fn a_minted_identity_is_granted_every_destination_as_this_node() {
            let fx = Fixture::new("trust-self-seed-mint");
            let sink = fx.observed();
            let identity = fake_hash(0x5e);

            assert!(
                fx.store
                    .seed_self_trust(&identity, true, t_epoch(2_000))
                    .unwrap()
            );

            assert_eq!(
                fx.store.identity_standing(&identity),
                IdentityStanding::Trusted {
                    all_destinations: true
                }
            );
            let record = own_record(&fx.store, &identity).unwrap();
            assert_eq!(record.label.as_deref(), Some(SELF_TRUST_LABEL));
            assert!(seeded_on_disk(&fx));
            let envs = one_fire(&sink, HookEvent::MeshTrustGranted);
            assert_eq!(env_value(&envs, "COYOTE_MESH_TRUST_TIER"), Some("identity"));
        }

        #[test]
        fn a_new_own_grant_is_added_and_last_seen_at_the_seed() {
            let fx = Fixture::new("trust-self-seed-stamps");
            let identity = fake_hash(0x5e);

            assert!(
                fx.store
                    .seed_self_trust(&identity, true, t_epoch(2_000))
                    .unwrap()
            );

            let record = own_record(&fx.store, &identity).unwrap();
            assert_eq!(record.added_at, t_epoch(2_000));
            assert_eq!(record.last_seen_at, t_epoch(2_000));
            assert!(record.all_destinations);
            assert_eq!(record.label.as_deref(), Some(SELF_TRUST_LABEL));
        }

        #[test]
        fn an_upgrade_seeds_once_and_an_untrust_is_not_undone() {
            let fx = Fixture::new("trust-self-seed-once");
            let identity = fake_hash(0x5e);

            assert!(
                fx.store
                    .seed_self_trust(&identity, false, t_epoch(2_000))
                    .unwrap()
            );
            assert!(
                !fx.store
                    .seed_self_trust(&identity, false, t_epoch(3_000))
                    .unwrap()
            );
            fx.store
                .untrust_identity(&fx.mesh, &identity, false)
                .unwrap();

            let reopened = fx.reopen();
            assert!(
                !reopened
                    .seed_self_trust(&identity, false, t_epoch(4_000))
                    .unwrap()
            );
            assert_eq!(
                reopened.identity_standing(&identity),
                IdentityStanding::Trusted {
                    all_destinations: false
                }
            );
            assert!(seeded_on_disk(&fx));
        }

        #[test]
        fn a_rotation_after_the_own_grant_was_untrusted_seeds_no_new_key() {
            let fx = Fixture::new("trust-self-seed-new-key");
            let old = fake_hash(0x5e);
            let new = fake_hash(0x6f);
            fx.store
                .seed_self_trust(&old, false, t_epoch(2_000))
                .unwrap();
            fx.store.untrust_identity(&fx.mesh, &old, false).unwrap();
            let expected = SelfTrustRotation {
                retired: false,
                granted: false,
                blocked_old: false,
                blocked_new: false,
            };
            assert_eq!(fx.store.self_trust_rotation(&old), expected);
            let before = fx.file_bytes().unwrap();

            assert_eq!(
                fx.store
                    .rotate_self_trust(&old, &new, t_epoch(3_000))
                    .unwrap(),
                expected
            );

            assert_eq!(fx.store.identity_standing(&new), IdentityStanding::Unknown);
            assert_eq!(fx.file_bytes().unwrap(), before);
        }

        #[test]
        fn a_blocked_identity_is_marked_seeded_and_granted_nothing() {
            let fx = Fixture::new("trust-self-seed-blocked");
            let identity = fake_hash(0x5e);
            fx.store
                .block_identity(&fx.mesh, &identity, None, t_epoch(1_500))
                .unwrap();

            assert!(
                !fx.store
                    .seed_self_trust(&identity, false, t_epoch(2_000))
                    .unwrap()
            );

            assert!(seeded_on_disk(&fx));
            assert!(own_record(&fx.store, &identity).is_none());
            fx.store
                .unblock_identity(&fx.mesh, &identity, false)
                .unwrap();
            assert!(
                !fx.store
                    .seed_self_trust(&identity, false, t_epoch(3_000))
                    .unwrap()
            );
            assert_eq!(
                fx.store.identity_standing(&identity),
                IdentityStanding::Unknown
            );
        }

        #[test]
        fn a_minted_key_that_is_blocked_is_granted_nothing() {
            let fx = Fixture::new("trust-self-seed-minted-blocked");
            let identity = fake_hash(0x5e);
            fx.store
                .block_identity(&fx.mesh, &identity, None, t_epoch(1_500))
                .unwrap();

            assert!(
                !fx.store
                    .seed_self_trust(&identity, true, t_epoch(2_000))
                    .unwrap()
            );

            assert!(own_record(&fx.store, &identity).is_none());
        }

        #[test]
        fn an_existing_grant_keeps_its_label_and_only_gains_the_marker() {
            let fx = Fixture::new("trust-self-seed-existing");
            let identity = fake_hash(0x5e);
            fx.store
                .trust_identity(
                    &fx.mesh,
                    &identity,
                    TrustOptions {
                        label: Some("laptop".to_string()),
                        note: None,
                    },
                    t_epoch(1_500),
                )
                .unwrap();
            let sink = fx.observed();

            assert!(
                !fx.store
                    .seed_self_trust(&identity, false, t_epoch(2_000))
                    .unwrap()
            );

            assert!(seeded_on_disk(&fx));
            assert_eq!(
                own_record(&fx.store, &identity).unwrap().label.as_deref(),
                Some("laptop")
            );
            assert!(sink.drain().is_empty(), "nothing new was granted");
        }

        #[test]
        fn a_binding_only_record_gains_the_grant_and_keeps_its_label() {
            let fx = Fixture::new("trust-self-seed-binding-only");
            let peer = announced("alpha");
            fx.announce(&peer, t_epoch(1_000));
            fx.trust_destination(&peer, t_epoch(1_500));

            assert!(
                fx.store
                    .seed_self_trust(&peer.identity_hash, false, t_epoch(2_000))
                    .unwrap()
            );

            assert_eq!(
                fx.store.identity_standing(&peer.identity_hash),
                IdentityStanding::Trusted {
                    all_destinations: true
                }
            );
            assert_eq!(
                own_record(&fx.store, &peer.identity_hash).unwrap().label,
                None
            );
        }
    }

    mod rotate_self_trust_tests {
        use super::*;

        const MOVED: SelfTrustRotation = SelfTrustRotation {
            retired: true,
            granted: true,
            blocked_old: false,
            blocked_new: false,
        };

        #[test]
        fn the_old_identity_is_unknown_and_the_new_one_is_this_node_with_both_hooks_fired() {
            let fx = Fixture::new("trust-rotate-self-moves");
            let (old, new) = (fake_hash(0x5e), fake_hash(0x6f));
            fx.store
                .seed_self_trust(&old, true, t_epoch(2_000))
                .unwrap();
            let sink = fx.observed();
            assert_eq!(fx.store.self_trust_rotation(&old), MOVED);

            assert_eq!(
                fx.store
                    .rotate_self_trust(&old, &new, t_epoch(3_000))
                    .unwrap(),
                MOVED
            );

            let reopened = fx.reopen();
            assert_eq!(reopened.identity_standing(&old), IdentityStanding::Unknown);
            assert_eq!(
                reopened.identity_standing(&new),
                IdentityStanding::Trusted {
                    all_destinations: true
                }
            );
            assert_eq!(
                record(&reopened, &new).label.as_deref(),
                Some(SELF_TRUST_LABEL)
            );
            let fired = sink.drain();
            let events: Vec<HookEvent> = fired.iter().map(|(event, _)| *event).collect();
            assert_eq!(
                events,
                [HookEvent::MeshTrustRevoked, HookEvent::MeshTrustGranted]
            );
            assert_eq!(
                env_value(&fired[0].1, "COYOTE_MESH_PEER_IDENTITY"),
                Some(old.as_str())
            );
            assert_eq!(
                env_value(&fired[1].1, "COYOTE_MESH_PEER_IDENTITY"),
                Some(new.as_str())
            );
        }

        #[test]
        fn the_first_contact_gate_still_refuses_an_unheard_destination_after_a_rotation() {
            let fx = Fixture::new("trust-rotate-self-gate");
            let (old, new, unheard) = (fake_hash(0x5e), fake_hash(0x6f), fake_hash(0x70));
            fx.store
                .seed_self_trust(&old, true, t_epoch(2_000))
                .unwrap();

            fx.store
                .rotate_self_trust(&old, &new, t_epoch(3_000))
                .unwrap();

            assert!(!fx.store.may_be_asked_for(&unheard));
        }

        /// The old key's row is still in the peer table under the instance's name hash, so
        /// a grant left on the old key would make it the holder the new key collides with.
        #[test]
        fn collision_protection_serves_the_new_keys_own_instance_after_a_rotation() {
            let fx = Fixture::new("trust-rotate-self-collision");
            fx.store
                .attach_presence(Arc::downgrade(&fx.mesh.0) as Weak<dyn InstancePresence>);
            fx.store.set_collision_protection(true);
            let old = announced("alpha");
            fx.announce(&old, t_epoch(2_000));
            fx.store
                .seed_self_trust(&old.identity_hash, true, t_epoch(2_000))
                .unwrap();
            let new = announced("alpha");
            assert_eq!(new.name_hash, old.name_hash);
            fx.announce(&new, t_epoch(4_000));

            fx.store
                .rotate_self_trust(&old.identity_hash, &new.identity_hash, t_epoch(4_000))
                .unwrap();

            let origin = fx.store.authorize_origin_at(
                &parse_hash(&new.identity_hash).unwrap(),
                &decode_name_hash(&new.name_hash).unwrap(),
                t_epoch(4_500),
            );
            assert_eq!(
                origin.verdict,
                verdict(Decision::Allow, Rule::IdentityTrusted)
            );
        }

        #[test]
        fn an_old_identity_with_bound_destinations_keeps_only_its_binding() {
            let fx = Fixture::new("trust-rotate-self-bound");
            let old = announced("alpha");
            fx.announce(&old, t_epoch(1_000));
            fx.trust_destination(&old, t_epoch(1_500));
            fx.store
                .seed_self_trust(&old.identity_hash, false, t_epoch(2_000))
                .unwrap();

            assert_eq!(
                fx.store
                    .rotate_self_trust(&old.identity_hash, &fake_hash(0x6f), t_epoch(3_000))
                    .unwrap(),
                MOVED
            );

            assert_eq!(
                fx.store.identity_standing(&old.identity_hash),
                IdentityStanding::Trusted {
                    all_destinations: false
                }
            );
            assert_eq!(record(&fx.store, &old.identity_hash).label, None);
        }

        #[test]
        fn a_blocked_old_identity_moves_no_grant_and_says_why() {
            let fx = Fixture::new("trust-rotate-self-blocked-old");
            let (old, new) = (fake_hash(0x5e), fake_hash(0x6f));
            fx.store
                .block_identity(&fx.mesh, &old, None, t_epoch(1_500))
                .unwrap();
            fx.store
                .seed_self_trust(&old, true, t_epoch(2_000))
                .unwrap();
            let expected = SelfTrustRotation {
                retired: false,
                granted: false,
                blocked_old: true,
                blocked_new: false,
            };
            assert_eq!(fx.store.self_trust_rotation(&old), expected);

            assert_eq!(
                fx.store
                    .rotate_self_trust(&old, &new, t_epoch(3_000))
                    .unwrap(),
                expected
            );

            assert_eq!(fx.store.identity_standing(&new), IdentityStanding::Unknown);
        }

        #[test]
        fn a_blocked_new_identity_is_retired_from_but_not_granted() {
            let fx = Fixture::new("trust-rotate-self-blocked-new");
            let (old, new) = (fake_hash(0x5e), fake_hash(0x6f));
            fx.store
                .seed_self_trust(&old, true, t_epoch(2_000))
                .unwrap();
            fx.store
                .block_identity(&fx.mesh, &new, None, t_epoch(2_500))
                .unwrap();

            assert_eq!(
                fx.store
                    .rotate_self_trust(&old, &new, t_epoch(3_000))
                    .unwrap(),
                SelfTrustRotation {
                    retired: true,
                    granted: false,
                    blocked_old: false,
                    blocked_new: true,
                }
            );

            assert_eq!(fx.store.identity_standing(&old), IdentityStanding::Unknown);
            assert!(fx.store.blocked().iter().any(|record| record.hash == new));
        }

        #[test]
        fn a_list_never_seeded_seeds_the_new_key() {
            let fx = Fixture::new("trust-rotate-self-unseeded");
            let (old, new) = (fake_hash(0x5e), fake_hash(0x6f));

            assert_eq!(
                fx.store
                    .rotate_self_trust(&old, &new, t_epoch(3_000))
                    .unwrap(),
                SelfTrustRotation {
                    retired: false,
                    granted: true,
                    blocked_old: false,
                    blocked_new: false,
                }
            );

            assert_eq!(
                fx.store.identity_standing(&new),
                IdentityStanding::Trusted {
                    all_destinations: true
                }
            );
        }

        #[test]
        fn the_new_keys_grant_is_added_and_last_seen_at_the_rotation() {
            let fx = Fixture::new("trust-rotate-self-stamps");
            let (old, new) = (fake_hash(0x5e), fake_hash(0x6f));
            fx.store
                .seed_self_trust(&old, true, t_epoch(2_000))
                .unwrap();

            assert_eq!(
                fx.store
                    .rotate_self_trust(&old, &new, t_epoch(3_000))
                    .unwrap(),
                MOVED
            );

            let granted = record(&fx.store, &new);
            assert_eq!(granted.added_at, t_epoch(3_000));
            assert_eq!(granted.last_seen_at, t_epoch(3_000));
            assert!(granted.all_destinations);
            assert_eq!(granted.label.as_deref(), Some(SELF_TRUST_LABEL));
        }

        #[test]
        fn a_new_key_bound_only_gains_the_grant_and_no_label() {
            let fx = Fixture::new("trust-rotate-self-binding-only");
            let old = fake_hash(0x5e);
            let new = announced("alpha");
            fx.announce(&new, t_epoch(1_000));
            fx.trust_destination(&new, t_epoch(1_500));
            fx.store
                .seed_self_trust(&old, true, t_epoch(2_000))
                .unwrap();
            let before = record(&fx.store, &new.identity_hash);

            assert_eq!(
                fx.store
                    .rotate_self_trust(&old, &new.identity_hash, t_epoch(3_000))
                    .unwrap(),
                MOVED
            );

            let granted = record(&fx.store, &new.identity_hash);
            assert!(granted.all_destinations);
            assert_eq!(granted.label, None);
            assert_eq!(
                (granted.added_at, granted.last_seen_at),
                (before.added_at, before.last_seen_at)
            );
            assert_eq!(
                (granted.added_at, granted.last_seen_at),
                (t_epoch(1_500), t_epoch(1_000))
            );
        }

        #[test]
        fn a_new_key_already_trusted_for_every_session_is_granted_nothing_new() {
            let fx = Fixture::new("trust-rotate-self-already-granted");
            let (old, new) = (fake_hash(0x5e), fake_hash(0x6f));
            fx.trust_identity(&new, t_epoch(1_500));
            fx.store
                .seed_self_trust(&old, true, t_epoch(2_000))
                .unwrap();

            assert_eq!(
                fx.store
                    .rotate_self_trust(&old, &new, t_epoch(3_000))
                    .unwrap(),
                SelfTrustRotation {
                    granted: false,
                    ..MOVED
                }
            );

            assert!(record(&fx.store, &new).all_destinations);
        }
    }

    #[test]
    fn open_refuses_a_newer_file_version_naming_the_path() {
        let tmp = TempDir::new("trust-newer");
        let path = mesh_config_dir(&tmp.path).join("trust.yaml");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let newer = TRUST_FILE_VERSION + 1;
        fs::write(
            &path,
            format!("version: {newer}\nidentities: {{}}\nfuture_section: {{}}\n"),
        )
        .unwrap();

        let err = TrustStore::open(&tmp.path).unwrap_err().to_string();

        assert!(err.contains(&path.display().to_string()), "{err}");
        assert!(err.contains(&format!("version {newer}")), "{err}");
        assert!(err.contains("upgrade Coyote"), "{err}");
        assert!(err.contains("move the file aside"), "{err}");
    }

    #[test]
    fn open_refuses_a_pre_baseline_file_version_as_having_no_migration() {
        let tmp = TempDir::new("trust-older");
        let path = mesh_config_dir(&tmp.path).join("trust.yaml");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "version: 0\nidentities: {}\n").unwrap();

        let err = TrustStore::open(&tmp.path).unwrap_err().to_string();

        assert!(err.contains(&path.display().to_string()), "{err}");
        assert!(err.contains("version 0"), "{err}");
        assert!(
            err.contains(&format!("version {TRUST_FILE_VERSION}")),
            "{err}"
        );
        assert!(err.contains("no migration"), "{err}");
        assert!(err.contains("move the file aside"), "{err}");
        assert!(!err.contains("upgrade Coyote"), "{err}");
    }

    /// A `trust.yaml` the pre-SCOPE build wrote (a well-formed version-1 file whose
    /// destination hashes derive from the old application name) is refused with a clear
    /// message, never opened as an empty trust list.
    #[test]
    fn open_refuses_a_well_formed_version_1_trust_file_written_before_scope() {
        assert_eq!(
            TRUST_FILE_VERSION, 2,
            "the SCOPE wire rename bumps the trust file 1 -> 2"
        );
        let tmp = TempDir::new("trust-pre-scope-v1");
        let path = mesh_config_dir(&tmp.path).join("trust.yaml");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let (identity, destination) = (fake_hash(0x1a), fake_hash(0x2b));
        let ts = "2026-01-01T00:00:00Z";
        let old = format!(
            "version: 1\n\
             identities:\n  {identity}:\n    added_at: {ts}\n    last_seen_at: {ts}\n    label: null\n    note: null\n    all_destinations: false\n\
             destinations:\n  {destination}:\n    identity: {identity}\n    added_at: {ts}\n    last_seen_at: {ts}\n    label: Bob\n    note: null\n"
        );
        fs::write(&path, &old).unwrap();

        let err = match TrustStore::open(&tmp.path) {
            Ok(store) => panic!(
                "a version-1 trust file must be refused, not opened with {} records",
                store.records().len()
            ),
            Err(err) => err.to_string(),
        };

        assert!(err.contains(&path.display().to_string()), "{err}");
        assert!(err.contains("version 1"), "{err}");
        assert!(err.contains("version 2"), "{err}");
        assert!(err.contains("no migration"), "{err}");
        assert!(err.contains("move the file aside"), "{err}");
        assert!(!err.contains("upgrade Coyote"), "{err}");
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            old,
            "a refused trust file is left as it was"
        );
    }

    #[test]
    fn open_refuses_a_file_without_a_version() {
        let tmp = TempDir::new("trust-unversioned");
        let path = mesh_config_dir(&tmp.path).join("trust.yaml");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "identities: {}\n").unwrap();

        let err = format!("{:#}", TrustStore::open(&tmp.path).unwrap_err());

        assert!(err.contains(&path.display().to_string()), "{err}");
        assert!(err.contains("`version`"), "{err}");
        assert!(err.contains("no readable `version` field"), "{err}");
        assert!(err.contains("move the file aside"), "{err}");
    }

    #[test]
    fn open_refuses_unknown_fields_and_bad_timestamps_rather_than_partially_loading() {
        let tmp = TempDir::new("trust-strict");
        let path = mesh_config_dir(&tmp.path).join("trust.yaml");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let identity = fake_hash(0x1a);
        let good = format!(
            "version: {TRUST_FILE_VERSION}\nidentities:\n  {identity}:\n    added_at: 2026-01-01T00:00:00Z\n    last_seen_at: 2026-01-01T00:00:00Z\n    label: null\n    note: null\n    all_destinations: true\n"
        );
        fs::write(&path, &good).unwrap();
        assert_eq!(TrustStore::open(&tmp.path).unwrap().records().len(), 1);

        fs::write(&path, format!("{good}    tier: identity\n")).unwrap();
        let err = format!("{:#}", TrustStore::open(&tmp.path).unwrap_err());
        assert!(
            err.contains(&format!(
                "could not be parsed as version {TRUST_FILE_VERSION}"
            )),
            "{err}"
        );
        assert!(err.contains("trusts nobody"), "{err}");
        assert!(err.contains("tier"), "{err}");

        fs::write(&path, good.replace("2026-01-01T00:00:00Z", "yesterday")).unwrap();
        let err = format!("{:#}", TrustStore::open(&tmp.path).unwrap_err());
        assert!(err.contains("RFC 3339"), "{err}");

        assert_eq!(
            fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1,
            "a refused file must be left where it is, not set aside"
        );
    }

    #[test]
    fn open_refuses_non_canonical_keys_rather_than_loading_an_inert_deny() {
        let tmp = TempDir::new("trust-canonical-keys");
        let path = mesh_config_dir(&tmp.path).join("trust.yaml");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let upper = fake_hash(0xdd).to_ascii_uppercase();
        fs::write(
            &path,
            format!(
                "version: {TRUST_FILE_VERSION}\ndenied_destinations:\n  {upper}:\n    added_at: 2026-01-01T00:00:00Z\n    note: null\n"
            ),
        )
        .unwrap();

        let err = TrustStore::open(&tmp.path).unwrap_err().to_string();

        assert!(err.contains(&path.display().to_string()), "{err}");
        assert!(err.contains("denied_destinations"), "{err}");
        assert!(err.contains(&upper), "{err}");
        assert!(err.contains("Fix the key"), "{err}");
        assert!(err.contains("move the file aside"), "{err}");

        let identity = fake_hash(0x1a);
        fs::write(
            &path,
            format!(
                "version: {TRUST_FILE_VERSION}\ndestinations:\n  {}:\n    identity: {}\n    added_at: 2026-01-01T00:00:00Z\n    last_seen_at: 2026-01-01T00:00:00Z\n    label: null\n    note: null\n",
                fake_hash(0x2b),
                identity.to_ascii_uppercase()
            ),
        )
        .unwrap();

        let err = TrustStore::open(&tmp.path).unwrap_err().to_string();

        assert!(err.contains("identity field"), "{err}");
    }

    #[test]
    fn open_refuses_a_destination_bound_to_an_identity_the_file_does_not_list() {
        let tmp = TempDir::new("trust-dangling-identity");
        let path = mesh_config_dir(&tmp.path).join("trust.yaml");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let (destination, missing) = (fake_hash(0x2b), fake_hash(0x1a));
        fs::write(
            &path,
            format!(
                "version: {TRUST_FILE_VERSION}\ndestinations:\n  {destination}:\n    identity: {missing}\n    added_at: 2026-01-01T00:00:00Z\n    last_seen_at: 2026-01-01T00:00:00Z\n    label: null\n    note: null\n"
            ),
        )
        .unwrap();

        let err = TrustStore::open(&tmp.path).unwrap_err().to_string();

        assert!(err.contains(&path.display().to_string()), "{err}");
        assert!(err.contains(&destination), "{err}");
        assert!(err.contains(&missing), "{err}");
        assert!(err.contains("`identities`"), "{err}");
        assert!(err.contains("Fix the file, or move it aside"), "{err}");
    }

    /// The whole error `TrustStore::open` gives for a trust list holding `bytes`, in the
    /// alternate form that follows a refusal with the parser's error, `{path}` standing
    /// for the file's path. The file is left as it was and nothing is set beside it.
    fn open_refusal(tag: &str, bytes: &[u8]) -> String {
        let tmp = TempDir::new(tag);
        let path = mesh_config_dir(&tmp.path).join("trust.yaml");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, bytes).unwrap();
        let err = TrustStore::open(&tmp.path).unwrap_err();
        assert_eq!(
            fs::read(&path).unwrap(),
            bytes,
            "the file is left as it was"
        );
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
        format!("{err:#}").replace(&path.display().to_string(), "{path}")
    }

    #[test]
    fn each_trust_list_refusal_reads_in_full() {
        const REMEDY: &str = "Fix the file or move the file aside to start fresh; it is the trust list, and a fresh one trusts nobody.";
        let unversioned = |err: &str| {
            format!(
                "Mesh trust list '{{path}}' has no readable `version` field, so its shape is unknown; this Coyote writes version 2. {REMEDY}: {err}"
            )
        };
        let not_parsed = |err: &str| {
            format!("Mesh trust list '{{path}}' could not be parsed as version 2. {REMEDY}: {err}")
        };
        let older = |found: u64| {
            format!(
                "Mesh trust list '{{path}}' is version {found} but this Coyote writes version 2. It predates this layout and no migration exists for versions before 2. {REMEDY}"
            )
        };
        let (identity, destination) = (fake_hash(0x1a), fake_hash(0x2b));
        let ts = "2026-01-01T00:00:00Z";
        let entry = format!(
            "identities:\n  {identity}:\n    added_at: {ts}\n    last_seen_at: {ts}\n    label: null\n    note: null\n    all_destinations: true\n"
        );
        for (tag, bytes, expected) in [
            (
                "trust-full-empty",
                String::new(),
                unversioned("missing field `version`"),
            ),
            (
                "trust-full-unversioned",
                "identities: {}\n".to_string(),
                unversioned("missing field `version`"),
            ),
            (
                "trust-full-garbage",
                "version: [\n".to_string(),
                unversioned("version: invalid type: sequence, expected u64 at line 1 column 10"),
            ),
            (
                "trust-full-older",
                "version: 0\nidentities: {}\n".to_string(),
                older(0),
            ),
            (
                "trust-full-pre-scope",
                format!("version: 1\n{entry}"),
                older(1),
            ),
            (
                "trust-full-newer",
                "version: 3\nidentities: {}\nfuture_section: {}\n".to_string(),
                format!(
                    "Mesh trust list '{{path}}' is version 3 but this Coyote writes version 2. A newer Coyote wrote it: upgrade Coyote to read it. {REMEDY}"
                ),
            ),
            (
                "trust-full-wrong-type",
                "version: 2\nidentities: 7\n".to_string(),
                not_parsed(
                    "identities: invalid type: integer `7`, expected a map at line 2 column 13",
                ),
            ),
            (
                "trust-full-unknown-field",
                format!("version: 2\n{entry}later: true\n"),
                not_parsed(
                    "unknown field `later`, expected one of `version`, `identities`, `destinations`, `denied_destinations`, `blocked_identities`, `people`, `self_trust_seeded` at line 9 column 1",
                ),
            ),
            (
                "trust-full-bad-timestamp",
                format!("version: 2\n{}", entry.replace(ts, "yesterday")),
                not_parsed(&format!(
                    "identities.{identity}: 'yesterday' is not an RFC 3339 timestamp at line 4 column 5"
                )),
            ),
            (
                "trust-full-non-canonical",
                format!(
                    "version: 2\ndenied_destinations:\n  {}:\n    added_at: {ts}\n    note: null\n",
                    destination.to_ascii_uppercase()
                ),
                format!(
                    "Mesh trust list '{{path}}' has a non-canonical hash '{}' under `denied_destinations`: expected 32 lowercase hex characters. Fix the key, or move the file aside to start a fresh trust list.",
                    destination.to_ascii_uppercase()
                ),
            ),
            (
                "trust-full-dangling",
                format!(
                    "version: 2\ndestinations:\n  {destination}:\n    identity: {}\n    added_at: {ts}\n    last_seen_at: {ts}\n    label: null\n    note: null\n",
                    fake_hash(0x3c)
                ),
                format!(
                    "Mesh trust list '{{path}}' binds destination {destination} to identity {} but has no such entry under `identities`. Fix the file, or move it aside to start a fresh trust list.",
                    fake_hash(0x3c)
                ),
            ),
        ] {
            assert_eq!(open_refusal(tag, bytes.as_bytes()), expected, "{tag}");
        }
        assert_eq!(
            open_refusal(
                "trust-full-not-utf8",
                b"version: 2\nidentities: {}\n# \xff\n"
            ),
            "Failed to read mesh trust list '{path}': stream did not contain valid UTF-8"
        );
    }

    /// The plain form, as a caller that shows only the outer error has it, is the refusal
    /// alone without the parser's error.
    #[test]
    fn a_trust_list_refusal_without_the_chain_is_the_refusal_alone() {
        for (tag, bytes, expected) in [
            (
                "trust-plain-unversioned",
                "identities: {}\n",
                "Mesh trust list '{path}' has no readable `version` field, so its shape is unknown; this Coyote writes version 2. Fix the file or move the file aside to start fresh; it is the trust list, and a fresh one trusts nobody.",
            ),
            (
                "trust-plain-wrong-type",
                "version: 2\nidentities: 7\n",
                "Mesh trust list '{path}' could not be parsed as version 2. Fix the file or move the file aside to start fresh; it is the trust list, and a fresh one trusts nobody.",
            ),
        ] {
            let tmp = TempDir::new(tag);
            let path = mesh_config_dir(&tmp.path).join("trust.yaml");
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, bytes).unwrap();
            let err = TrustStore::open(&tmp.path).unwrap_err().to_string();
            assert_eq!(
                err.replace(&path.display().to_string(), "{path}"),
                expected,
                "{tag}"
            );
        }
    }

    #[test]
    fn a_trust_list_that_cannot_be_read_names_the_error() {
        let tmp = TempDir::new("trust-full-unreadable");
        let path = mesh_config_dir(&tmp.path).join("trust.yaml");
        fs::create_dir_all(&path).unwrap();
        let cause = fs::read(&path).unwrap_err();

        assert_eq!(
            format!("{:#}", TrustStore::open(&tmp.path).unwrap_err()),
            format!(
                "Failed to read mesh trust list '{}': {cause}",
                path.display()
            )
        );
        assert!(path.is_dir(), "the path is left as it was");
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial(umask)]
    fn the_trust_file_is_written_owner_only_under_any_umask() {
        use std::os::unix::fs::PermissionsExt;
        let _umask = crate::testing::UmaskGuard::zero();
        let fx = Fixture::new("trust-mode");

        fx.trust_identity(&fake_hash(0x11), t_epoch(2_000));

        let mode = fs::metadata(fx.store.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn a_missing_trust_list_opens_empty_and_creates_nothing() {
        let tmp = TempDir::new("trust-full-missing");

        let store = TrustStore::open(&tmp.path).unwrap();

        assert!(store.records().is_empty());
        assert!(!mesh_config_dir(&tmp.path).exists());
    }

    #[test]
    fn session_trust_never_reaches_the_file() {
        let fx = Fixture::new("trust-session");
        let peer = announced("alpha");
        fx.announce(&peer, t_epoch(2_000));
        let other = announced("beta");
        fx.announce(&other, t_epoch(2_000));
        fx.store
            .trust_destination(
                &fx.mesh,
                &other.destination_hash,
                TrustOptions::default(),
                t_epoch(2_500),
            )
            .unwrap();
        let before = fx.file_bytes().unwrap();

        let outcome = fx
            .store
            .trust_destination_for_session(&fx.mesh, &peer.destination_hash, t_epoch(3_000))
            .unwrap();

        assert_eq!(outcome.identity_hash, peer.identity_hash);
        assert!(
            fx.store
                .is_trusted_destination(&peer.identity_hash, &peer.destination_hash)
        );
        assert!(fx.store.is_trusted_identity(&peer.identity_hash));
        assert_eq!(
            fx.store
                .authorize(&peer.identity_hash, &peer.destination_hash),
            verdict(Decision::Allow, Rule::DestinationTrusted)
        );
        assert_eq!(fx.file_bytes().unwrap(), before);
        let session: Vec<_> = fx
            .store
            .records()
            .into_iter()
            .filter(|record| record.session)
            .map(|record| record.hash)
            .collect();
        assert_eq!(
            session,
            vec![peer.identity_hash.clone(), peer.destination_hash.clone()]
        );

        let reopened = fx.reopen();
        assert!(!reopened.is_trusted_identity(&peer.identity_hash));
        assert!(!reopened.is_trusted_destination(&peer.identity_hash, &peer.destination_hash));
        assert!(reopened.is_trusted_identity(&other.identity_hash));
    }

    #[test]
    fn session_trust_still_needs_the_formula_to_hold() {
        let fx = Fixture::new("trust-session-forged");
        let peer = announced("alpha");
        fx.mesh.0.observe(
            PeerSighting {
                identity_hash: fake_hash(0xee),
                ..sighting(&peer)
            },
            t_epoch(2_000),
        );

        assert!(
            fx.store
                .trust_destination_for_session(&fx.mesh, &peer.destination_hash, t_epoch(3_000))
                .is_err()
        );
        assert!(fx.store.records().is_empty());
    }

    #[test]
    fn session_and_disk_never_list_the_same_hash_twice() {
        let fx = Fixture::new("trust-session-disk-overlap");
        let disk_first = announced("alpha");
        let session_first = announced("beta");
        fx.announce(&disk_first, t_epoch(2_000));
        fx.announce(&session_first, t_epoch(2_000));
        let unique_hashes = |records: &[TrustRecord]| {
            let mut hashes: Vec<&str> = records.iter().map(|r| r.hash.as_str()).collect();
            hashes.sort_unstable();
            hashes.dedup();
            hashes.len()
        };

        fx.store
            .trust_destination(
                &fx.mesh,
                &disk_first.destination_hash,
                TrustOptions::default(),
                t_epoch(2_500),
            )
            .unwrap();
        let outcome = fx
            .store
            .trust_destination_for_session(&fx.mesh, &disk_first.destination_hash, t_epoch(3_000))
            .unwrap();
        assert_eq!(outcome.change, TrustChange::Updated);

        fx.store
            .trust_destination_for_session(
                &fx.mesh,
                &session_first.destination_hash,
                t_epoch(3_000),
            )
            .unwrap();
        fx.announce(&session_first, t_epoch(4_000));
        let outcome = fx
            .store
            .trust_destination_for_session(
                &fx.mesh,
                &session_first.destination_hash,
                t_epoch(4_500),
            )
            .unwrap();
        assert_eq!(outcome.change, TrustChange::Updated);

        let records = fx.store.records();
        assert_eq!(records.len(), 4);
        assert_eq!(unique_hashes(&records), 4);
        assert!(
            records
                .iter()
                .filter(
                    |r| r.hash == disk_first.destination_hash || r.hash == disk_first.identity_hash
                )
                .all(|r| !r.session),
            "a hash on disk gets no session twin"
        );
        let session = records
            .iter()
            .find(|r| r.hash == session_first.destination_hash)
            .unwrap();
        assert!(session.session);
        assert_eq!(
            session.added_at,
            t_epoch(3_000),
            "a second session trust keeps added_at"
        );
        assert_eq!(session.last_seen_at, t_epoch(4_000));

        fx.store
            .trust_destination(
                &fx.mesh,
                &session_first.destination_hash,
                TrustOptions::default(),
                t_epoch(5_000),
            )
            .unwrap();

        let records = fx.store.records();
        assert_eq!(records.len(), 4);
        assert_eq!(unique_hashes(&records), 4);
        assert!(
            records.iter().all(|r| !r.session),
            "committing a session pair to disk drops its session twins"
        );

        let identity_later = announced("gamma");
        fx.announce(&identity_later, t_epoch(6_000));
        fx.store
            .trust_destination_for_session(
                &fx.mesh,
                &identity_later.destination_hash,
                t_epoch(6_500),
            )
            .unwrap();
        fx.store
            .trust_identity(
                &fx.mesh,
                &identity_later.identity_hash,
                TrustOptions::default(),
                t_epoch(7_000),
            )
            .unwrap();

        let records = fx.store.records();
        assert_eq!(records.len(), 6);
        assert_eq!(unique_hashes(&records), 6);
        let gamma_identity: Vec<&TrustRecord> = records
            .iter()
            .filter(|r| r.hash == identity_later.identity_hash)
            .collect();
        assert_eq!(
            gamma_identity.len(),
            1,
            "trusting an identity on disk drops its session twin"
        );
        assert!(!gamma_identity[0].session);
        assert!(gamma_identity[0].all_destinations);
        assert!(
            records
                .iter()
                .find(|r| r.hash == identity_later.destination_hash)
                .unwrap()
                .session,
            "the session destination is untouched by trusting its identity"
        );
    }

    #[test]
    fn authorize_is_default_closed_and_binds_destinations_to_their_identity() {
        let fx = Fixture::new("trust-authorize");
        let peer = announced("alpha");
        fx.announce(&peer, t_epoch(2_000));
        fx.store
            .trust_destination(
                &fx.mesh,
                &peer.destination_hash,
                TrustOptions::default(),
                t_epoch(3_000),
            )
            .unwrap();

        assert_eq!(
            fx.store
                .authorize(&peer.identity_hash, &peer.destination_hash),
            verdict(Decision::Allow, Rule::DestinationTrusted)
        );
        assert_eq!(
            fx.store.authorize(
                &peer.identity_hash.to_ascii_uppercase(),
                &peer.destination_hash.to_ascii_uppercase()
            ),
            verdict(Decision::Allow, Rule::DestinationTrusted)
        );
        assert_eq!(
            fx.store.authorize(&fake_hash(0xee), &peer.destination_hash),
            verdict(Decision::Refuse, Rule::DefaultClosed),
            "a destination record must not allow an identity it is not bound to"
        );
        assert_eq!(
            fx.store.authorize(&peer.identity_hash, &fake_hash(0xcd)),
            verdict(Decision::Refuse, Rule::DefaultClosed),
            "trusting one destination must not trust the identity's others"
        );
        assert!(fx.store.is_trusted_identity(&peer.identity_hash));
        assert!(
            !fx.store
                .is_trusted_destination(&peer.identity_hash, &fake_hash(0xcd))
        );
    }

    #[test]
    fn deny_outranks_block_which_outranks_both_allows_even_when_all_coexist() {
        let fx = Fixture::new("trust-precedence");
        let (identity, destination) = (fake_hash(0x1a), fake_hash(0x2b));
        let ts = "2026-01-01T00:00:00Z";
        fs::create_dir_all(fx.store.path().parent().unwrap()).unwrap();
        fs::write(
            fx.store.path(),
            format!(
                "version: {TRUST_FILE_VERSION}\n\
                 identities:\n  {identity}:\n    added_at: {ts}\n    last_seen_at: {ts}\n    label: null\n    note: null\n    all_destinations: true\n\
                 destinations:\n  {destination}:\n    identity: {identity}\n    added_at: {ts}\n    last_seen_at: {ts}\n    label: null\n    note: null\n\
                 denied_destinations:\n  {destination}:\n    added_at: {ts}\n    note: null\n\
                 blocked_identities:\n  {identity}:\n    added_at: {ts}\n    note: null\n"
            ),
        )
        .unwrap();
        let store = fx.reopen();
        let allow_records = |store: &TrustStore| {
            let mut hashes: Vec<String> = store.records().into_iter().map(|r| r.hash).collect();
            hashes.sort();
            hashes
        };
        let mut both = vec![identity.clone(), destination.clone()];
        both.sort();

        assert_eq!(
            store.authorize(&identity, &destination),
            verdict(Decision::Refuse, Rule::DestinationDenied)
        );
        assert_eq!(allow_records(&store), both);

        store
            .undeny_destination(&fx.mesh, &destination, false)
            .unwrap();

        assert_eq!(
            store.authorize(&identity, &destination),
            verdict(Decision::Refuse, Rule::IdentityBlocked),
            "a block must win over a destination record bound to the identity and over all_destinations"
        );
        assert!(!store.is_trusted_identity(&identity));
        assert!(!store.is_trusted_destination(&identity, &destination));
        assert_eq!(
            allow_records(&store),
            both,
            "the block is judged against surviving allow records, not against their absence"
        );
        assert_eq!(store.blocked().len(), 1);
    }

    #[test]
    fn deny_overlay_refuses_one_destination_of_a_trusted_identity_and_keeps_it_listed() {
        let fx = Fixture::new("trust-deny");
        let bystander = announced("alpha");
        fx.announce(&bystander, t_epoch(2_000));
        let identity = fake_hash(0xaa);
        let (a, b, c) = (fake_hash(0x0a), fake_hash(0x0b), fake_hash(0x0c));
        fx.store
            .trust_identity(&fx.mesh, &identity, TrustOptions::default(), t_epoch(3_000))
            .unwrap();
        for dest in [&a, &b, &c] {
            assert_eq!(
                fx.store.authorize(&identity, dest),
                verdict(Decision::Allow, Rule::IdentityTrusted)
            );
        }
        let peers_before = fx.mesh.0.snapshot();
        assert_eq!(peers_before.len(), 1);

        fx.store
            .deny_destination(
                &fx.mesh,
                &b,
                Some("noisy".to_string()),
                t_epoch(4_000),
                false,
            )
            .unwrap();

        assert_eq!(fx.mesh.0.snapshot(), peers_before);
        assert_eq!(
            fx.store.authorize(&identity, &b),
            verdict(Decision::Refuse, Rule::DestinationDenied)
        );
        assert!(!fx.store.is_trusted_destination(&identity, &b));
        assert_eq!(
            fx.store.authorize(&identity, &a),
            verdict(Decision::Allow, Rule::IdentityTrusted)
        );
        assert_eq!(
            fx.store.authorize(&identity, &c),
            verdict(Decision::Allow, Rule::IdentityTrusted)
        );
        assert!(fx.store.is_trusted_identity(&identity));
        assert_eq!(fx.store.denied().len(), 1);
        assert_eq!(fx.store.denied()[0].hash, b);
        assert_eq!(fx.store.denied()[0].note.as_deref(), Some("noisy"));
        let listed = fx
            .store
            .records()
            .into_iter()
            .find(|record| record.hash == b)
            .expect("a deny without a record of its own must still be listed");
        assert_eq!(listed.tier, Tier::Destination);
        assert!(listed.denied);
        assert_eq!(listed.identity, None);
        assert_eq!(listed.note.as_deref(), Some("noisy"));
        assert_eq!(listed.added_at, t_epoch(4_000));
        assert!(!listed.session);
        assert_eq!(fx.reopen().records(), fx.store.records());

        fx.store.undeny_destination(&fx.mesh, &b, false).unwrap();

        assert_eq!(fx.mesh.0.snapshot(), peers_before);
        assert_eq!(
            fx.store.authorize(&identity, &b),
            verdict(Decision::Allow, Rule::IdentityTrusted)
        );
        assert!(fx.store.denied().is_empty());
        assert!(fx.store.records().iter().all(|record| record.hash != b));
        assert!(fx.store.undeny_destination(&fx.mesh, &b, false).is_err());
    }

    mod may_be_asked_for_tests {
        use super::*;

        #[test]
        fn a_denied_destination_is_never_asked_for_even_under_an_identity_trusted_for_all() {
            let fx = Fixture::new("trust-ask-denied");
            let destination = fake_hash(0x51);
            fx.trust_identity(&fake_hash(0x52), t_epoch(2_000));
            assert!(fx.store.may_be_asked_for(&destination));

            fx.store
                .deny_destination(&fx.mesh, &destination, None, t_epoch(3_000), false)
                .unwrap();

            assert!(!fx.store.may_be_asked_for(&destination));
            assert!(!fx.store.may_be_asked_for(&destination.to_ascii_uppercase()));
        }

        /// Blocking through the store drops the identity's destination records, so the
        /// bound-and-blocked state only arises from a hand-edited or externally written
        /// file. Another identity trusted for all destinations is present so that only the
        /// binding can explain the refusal.
        #[test]
        fn a_destination_bound_to_a_blocked_identity_is_not_asked_for() {
            let fx = Fixture::new("trust-ask-bound-blocked");
            let (blocked, destination, other) = (fake_hash(0x61), fake_hash(0x62), fake_hash(0x63));
            let ts = "2026-01-01T00:00:00Z";
            fs::create_dir_all(fx.store.path().parent().unwrap()).unwrap();
            fs::write(
                fx.store.path(),
                format!(
                    "version: {TRUST_FILE_VERSION}\n\
                     identities:\n  {blocked}:\n    added_at: {ts}\n    last_seen_at: {ts}\n    label: null\n    note: null\n    all_destinations: false\n  {other}:\n    added_at: {ts}\n    last_seen_at: {ts}\n    label: null\n    note: null\n    all_destinations: true\n\
                     destinations:\n  {destination}:\n    identity: {blocked}\n    added_at: {ts}\n    last_seen_at: {ts}\n    label: null\n    note: null\n\
                     denied_destinations: {{}}\n\
                     blocked_identities:\n  {blocked}:\n    added_at: {ts}\n    note: null\n"
                ),
            )
            .unwrap();
            let store = fx.reopen();

            assert!(!store.may_be_asked_for(&destination));
            assert!(
                store.may_be_asked_for(&fake_hash(0x64)),
                "an unrecorded destination may still belong to the identity trusted for all"
            );
        }

        #[test]
        fn a_destination_bound_to_an_allowed_identity_is_asked_for() {
            let fx = Fixture::new("trust-ask-bound-allowed");
            let peer = announced("alpha");
            fx.announce(&peer, t_epoch(2_000));
            fx.trust_destination(&peer, t_epoch(3_000));

            assert!(fx.store.may_be_asked_for(&peer.destination_hash));
            assert!(
                fx.store
                    .may_be_asked_for(&peer.destination_hash.to_ascii_uppercase())
            );
        }

        #[test]
        fn an_unrecorded_destination_with_no_identity_trusted_for_all_is_not_asked_for() {
            let fx = Fixture::new("trust-ask-no-grant");
            let unrecorded = fake_hash(0x71);
            assert!(!fx.store.may_be_asked_for(&unrecorded));

            let peer = announced("alpha");
            fx.announce(&peer, t_epoch(2_000));
            fx.trust_destination(&peer, t_epoch(3_000));

            assert!(
                !fx.store.may_be_asked_for(&unrecorded),
                "a known identity trusted for one destination covers no other"
            );
        }

        #[test]
        fn an_unrecorded_destination_is_asked_for_once_some_identity_is_trusted_for_all() {
            let fx = Fixture::new("trust-ask-identity-tier");
            let unrecorded = fake_hash(0x81);
            fx.trust_identity(&fake_hash(0x82), t_epoch(2_000));

            assert!(fx.store.may_be_asked_for(&unrecorded));
        }

        #[test]
        fn the_own_identitys_grant_alone_is_no_reason_to_ask_for_an_unrecorded_destination() {
            let fx = Fixture::new("trust-ask-own-identity");
            let (own, unrecorded) = (fake_hash(0x83), fake_hash(0x84));
            assert!(
                fx.store
                    .seed_self_trust(&own, true, t_epoch(2_000))
                    .unwrap()
            );

            assert!(!fx.store.may_be_asked_for(&unrecorded));

            fx.trust_identity(&fake_hash(0x85), t_epoch(3_000));

            assert!(
                fx.store.may_be_asked_for(&unrecorded),
                "a foreign identity trusted for all may own the destination"
            );
        }

        /// An identity listed as trusted for all destinations but also blocked, which
        /// only a hand-edited file can hold, grants nothing, so it is no reason to ask.
        #[test]
        fn an_identity_trusted_for_all_but_blocked_is_no_reason_to_ask() {
            let fx = Fixture::new("trust-ask-identity-tier-blocked");
            let blocked = fake_hash(0x91);
            let ts = "2026-01-01T00:00:00Z";
            fs::create_dir_all(fx.store.path().parent().unwrap()).unwrap();
            fs::write(
                fx.store.path(),
                format!(
                    "version: {TRUST_FILE_VERSION}\n\
                     identities:\n  {blocked}:\n    added_at: {ts}\n    last_seen_at: {ts}\n    label: null\n    note: null\n    all_destinations: true\n\
                     destinations: {{}}\n\
                     denied_destinations: {{}}\n\
                     blocked_identities:\n  {blocked}:\n    added_at: {ts}\n    note: null\n"
                ),
            )
            .unwrap();
            let store = fx.reopen();

            assert!(!store.may_be_asked_for(&fake_hash(0x92)));
        }
    }

    #[test]
    fn deny_destination_takes_the_record_with_it_and_lists_the_deny_once() {
        let fx = Fixture::new("trust-deny-listed");
        let peer = announced("alpha");
        fx.announce(&peer, t_epoch(2_000));
        fx.store
            .trust_destination(
                &fx.mesh,
                &peer.destination_hash,
                TrustOptions::default(),
                t_epoch(3_000),
            )
            .unwrap();

        let outcome = fx
            .store
            .deny_destination(
                &fx.mesh,
                &peer.destination_hash,
                None,
                t_epoch(4_000),
                false,
            )
            .unwrap();

        assert_eq!(
            fx.store
                .authorize(&peer.identity_hash, &peer.destination_hash),
            verdict(Decision::Refuse, Rule::DestinationDenied)
        );
        assert_eq!(
            outcome,
            DenyOutcome {
                identity: Some(peer.identity_hash.clone()),
                record_removed: true,
                already_denied: false,
            }
        );
        let listed = fx
            .store
            .records()
            .into_iter()
            .filter(|record| record.hash == peer.destination_hash)
            .collect::<Vec<_>>();
        let [listed] = listed.as_slice() else {
            panic!("the denied destination must be listed exactly once, got {listed:?}");
        };
        assert!(listed.denied);
        assert_eq!(listed.identity, None, "the record went with the deny");
        assert!(
            fx.store.knows_identity(&peer.identity_hash),
            "the identity record the trust made stays"
        );
        assert_eq!(fx.reopen().records(), fx.store.records());
    }

    #[test]
    fn trust_destination_lifts_a_deny_in_the_same_write() {
        let fx = Fixture::new("trust-deny-lifted");
        let peer = announced("alpha");
        fx.announce(&peer, t_epoch(2_000));
        fx.store
            .deny_destination(
                &fx.mesh,
                &peer.destination_hash,
                None,
                t_epoch(2_000),
                false,
            )
            .unwrap();
        let plain = announced("beta");
        fx.announce(&plain, t_epoch(2_000));

        let outcome = fx
            .store
            .trust_destination(
                &fx.mesh,
                &peer.destination_hash,
                TrustOptions::default(),
                t_epoch(3_000),
            )
            .unwrap();

        assert_eq!(outcome.change, TrustChange::Added);
        assert!(outcome.deny_lifted);
        assert!(fx.store.denied().is_empty());
        assert_eq!(
            fx.store
                .authorize(&peer.identity_hash, &peer.destination_hash),
            verdict(Decision::Allow, Rule::DestinationTrusted)
        );
        assert_eq!(fx.reopen().denied(), fx.store.denied());

        let again = fx
            .store
            .trust_destination(
                &fx.mesh,
                &peer.destination_hash,
                TrustOptions::default(),
                t_epoch(4_000),
            )
            .unwrap();
        assert_eq!(again.change, TrustChange::Updated);
        assert!(!again.deny_lifted);

        let never_denied = fx
            .store
            .trust_destination(
                &fx.mesh,
                &plain.destination_hash,
                TrustOptions::default(),
                t_epoch(4_000),
            )
            .unwrap();
        assert_eq!(never_denied.change, TrustChange::Added);
        assert!(!never_denied.deny_lifted);
    }

    #[test]
    fn block_identity_removes_its_records_and_suppresses_it() {
        let fx = Fixture::new("trust-block");
        let peer = announced("alpha");
        fx.announce(&peer, t_epoch(2_000));
        let stranger = announced("beta");
        fx.announce(&stranger, t_epoch(2_000));
        fx.store
            .trust_identity(
                &fx.mesh,
                &peer.identity_hash,
                TrustOptions::default(),
                t_epoch(3_000),
            )
            .unwrap();
        fx.store
            .trust_destination(
                &fx.mesh,
                &peer.destination_hash,
                TrustOptions::default(),
                t_epoch(3_000),
            )
            .unwrap();
        fx.store
            .trust_destination(
                &fx.mesh,
                &stranger.destination_hash,
                TrustOptions::default(),
                t_epoch(3_000),
            )
            .unwrap();

        let removed = fx
            .store
            .block_identity(
                &fx.mesh,
                &peer.identity_hash,
                Some("spam".to_string()),
                t_epoch(4_000),
            )
            .unwrap();

        assert_eq!(removed, vec![peer.destination_hash.clone()]);
        assert!(fx.store.is_blocked_identity(&peer.identity_hash));
        assert!(!fx.store.is_trusted_identity(&peer.identity_hash));
        assert_eq!(
            fx.store
                .authorize(&peer.identity_hash, &peer.destination_hash),
            verdict(Decision::Refuse, Rule::IdentityBlocked)
        );
        let hashes: Vec<String> = fx.store.records().into_iter().map(|r| r.hash).collect();
        assert_eq!(
            hashes,
            vec![
                stranger.identity_hash.clone(),
                stranger.destination_hash.clone()
            ]
        );
        assert_eq!(fx.store.blocked().len(), 1);
        assert_eq!(fx.store.blocked()[0].hash, peer.identity_hash);
        assert_eq!(fx.store.blocked()[0].note.as_deref(), Some("spam"));
        assert!(fx.reopen().is_blocked_identity(&peer.identity_hash));

        let err = fx
            .store
            .trust_destination(
                &fx.mesh,
                &peer.destination_hash,
                TrustOptions::default(),
                t_epoch(5_000),
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains(".mesh access unblock"), "{err}");

        let before = fx.file_bytes();
        fx.store
            .unblock_identity(&fx.mesh, &peer.identity_hash, true)
            .unwrap();
        assert_eq!(fx.file_bytes(), before, "a dry run writes nothing");
        assert!(fx.store.is_blocked_identity(&peer.identity_hash));
        fx.store
            .unblock_identity(&fx.mesh, &peer.identity_hash, false)
            .unwrap();

        assert!(!fx.store.is_blocked_identity(&peer.identity_hash));
        assert!(
            !fx.store.is_trusted_identity(&peer.identity_hash),
            "unblock must not restore trust"
        );
        let err = fx
            .store
            .unblock_identity(&fx.mesh, &peer.identity_hash, false)
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            format!(
                "{} is not blocked, so there is nothing to unblock; .mesh access block user {} blocks them, .mesh access trust user {} trusts every session of theirs.",
                short(&peer.identity_hash),
                peer.identity_hash,
                peer.identity_hash
            )
        );
    }

    #[test]
    fn block_identity_clears_its_session_trust_too() {
        let fx = Fixture::new("trust-block-session");
        let peer = announced("alpha");
        fx.announce(&peer, t_epoch(2_000));
        fx.store
            .trust_destination_for_session(&fx.mesh, &peer.destination_hash, t_epoch(3_000))
            .unwrap();

        fx.store
            .block_identity(&fx.mesh, &peer.identity_hash, None, t_epoch(4_000))
            .unwrap();

        assert!(fx.store.records().is_empty());
        assert!(!fx.store.is_trusted_identity(&peer.identity_hash));
        assert!(
            !fx.store
                .is_trusted_destination(&peer.identity_hash, &peer.destination_hash)
        );
    }

    /// `untrust_destination` takes one record and keeps the identity known; `untrust_identity`
    /// takes the grant and every record bound to the identity, with or without a grant,
    /// and reports both, while the identity record stays on disk granting nothing: the
    /// identity is known but not trusted. With nothing left to take back it is refused.
    /// A record it took is a fresh grant when trusted again: the old sighting goes with it.
    #[test]
    fn untrust_destination_keeps_the_identity_and_untrust_identity_keeps_it_known() {
        let fx = Fixture::new("trust-untrust");
        let first = announced("alpha");
        fx.announce(&first, t_epoch(2_000));
        fx.store
            .trust_destination(
                &fx.mesh,
                &first.destination_hash,
                TrustOptions::default(),
                t_epoch(3_000),
            )
            .unwrap();
        let identity = fake_hash(0xaa);
        fx.store
            .trust_identity(&fx.mesh, &identity, TrustOptions::default(), t_epoch(3_000))
            .unwrap();
        let session = announced("beta");
        fx.announce(&session, t_epoch(2_000));
        fx.store
            .trust_destination_for_session(&fx.mesh, &session.destination_hash, t_epoch(3_000))
            .unwrap();
        fx.store.mark_seen(
            &first.destination_hash,
            &first.identity_hash,
            &first.name_hash,
            t_epoch(9_000),
        );

        fx.store
            .untrust_destination(&fx.mesh, &format!(" {}", first.destination_hash), false)
            .unwrap();
        fx.store
            .untrust_destination(&fx.mesh, &session.destination_hash, false)
            .unwrap();

        let mut hashes: Vec<String> = fx.store.records().into_iter().map(|r| r.hash).collect();
        hashes.sort();
        let mut expected = vec![
            identity.clone(),
            first.identity_hash.clone(),
            session.identity_hash.clone(),
        ];
        expected.sort();
        assert_eq!(hashes, expected);
        assert!(
            !fx.store
                .is_trusted_destination(&session.identity_hash, &session.destination_hash),
            "a session-trusted destination must be gone after untrust_destination"
        );
        assert!(
            fx.store
                .untrust_destination(&fx.mesh, &first.destination_hash, false)
                .is_err()
        );

        fx.announce(&first, t_epoch(4_000));
        fx.store
            .trust_destination(
                &fx.mesh,
                &first.destination_hash,
                TrustOptions::default(),
                t_epoch(4_000),
            )
            .unwrap();
        let retrusted = fx
            .store
            .records()
            .into_iter()
            .find(|record| record.hash == first.destination_hash)
            .unwrap();
        assert_eq!(
            retrusted.last_seen_at,
            t_epoch(4_000),
            "a re-trust must not inherit the sighting of the removed record"
        );
        fx.store.mark_seen(
            &first.destination_hash,
            &first.identity_hash,
            &first.name_hash,
            t_epoch(9_000),
        );
        let before = fx.file_bytes();
        assert_eq!(
            fx.store
                .untrust_identity(&fx.mesh, &first.identity_hash, true)
                .unwrap(),
            RevokedUser {
                was_granting: false,
                removed: vec![first.destination_hash.clone()],
            },
            "a record that grants nothing still has its bound session taken back"
        );
        assert_eq!(fx.file_bytes(), before, "a dry run writes nothing");
        fx.trust_identity(&first.identity_hash, t_epoch(4_500));
        let revoked = fx
            .store
            .untrust_identity(&fx.mesh, &first.identity_hash.to_ascii_uppercase(), false)
            .unwrap();

        assert_eq!(
            revoked,
            RevokedUser {
                was_granting: true,
                removed: vec![first.destination_hash.clone()],
            },
            "the grant and the bound record both go"
        );
        assert_eq!(
            fx.store.identity_standing(&first.identity_hash),
            IdentityStanding::Trusted {
                all_destinations: false
            },
            "the identity record stays, granting nothing: known but not trusted"
        );
        let mut hashes: Vec<String> = fx.store.records().into_iter().map(|r| r.hash).collect();
        hashes.sort();
        let mut expected = vec![
            identity.clone(),
            session.identity_hash.clone(),
            first.identity_hash.clone(),
        ];
        expected.sort();
        assert_eq!(hashes, expected);
        let on_disk: Vec<String> = fx
            .store
            .records()
            .into_iter()
            .filter(|record| !record.session)
            .map(|record| record.hash)
            .collect();
        assert!(on_disk.contains(&first.identity_hash));
        assert_eq!(
            fx.reopen()
                .records()
                .into_iter()
                .map(|record| record.hash)
                .collect::<Vec<_>>(),
            on_disk,
            "the file keeps the identity record that grants nothing"
        );
        let err = fx
            .store
            .untrust_identity(&fx.mesh, &first.identity_hash, false)
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            format!(
                "{} is known but not trusted already: no grant and no trusted session is recorded for them, so there is nothing to revoke. .mesh access trust user {} trusts them, .mesh access forget user {} erases them.",
                short(&first.identity_hash),
                first.identity_hash,
                first.identity_hash
            )
        );
        assert!(fx.store.knows_identity(&first.identity_hash));
        fx.store
            .trust_destination(
                &fx.mesh,
                &first.destination_hash,
                TrustOptions::default(),
                t_epoch(5_000),
            )
            .unwrap();
        let retrusted = fx
            .store
            .records()
            .into_iter()
            .find(|record| record.hash == first.destination_hash)
            .unwrap();
        assert_eq!(retrusted.last_seen_at, t_epoch(4_000));
    }

    /// Revoking an identity with a record bound leaves the envoy memory alone: the
    /// identity stays known, and the sweep belongs to `forget_identity` and
    /// `block_identity`.
    #[test]
    fn untrust_identity_with_a_record_bound_leaves_the_identitys_envoy_memory() {
        let fx = Fixture::new("trust-untrust-memory");
        let memory = fx.remembering();
        let peer = announced("alpha");
        fx.announce(&peer, t_epoch(2_000));
        fx.trust_destination(&peer, t_epoch(3_000));
        fx.trust_identity(&peer.identity_hash, t_epoch(3_000));

        let revoked = fx
            .store
            .untrust_identity(&fx.mesh, &peer.identity_hash.to_uppercase(), false)
            .unwrap();

        assert_eq!(revoked.removed, vec![peer.destination_hash.clone()]);
        assert!(memory.forgotten().is_empty());
        assert!(fx.store.knows_identity(&peer.identity_hash));
    }

    /// With nothing bound, revoking the identity's grant still leaves it known, not a
    /// stranger: its record stays, granting nothing, and the envoy memory of it stays
    /// for `forget_identity`, on the dry run and after the write alike.
    #[test]
    fn untrust_identity_with_nothing_bound_keeps_the_identity_known_and_its_memory() {
        let fx = Fixture::new("trust-untrust-memory-swept");
        let memory = fx.remembering();
        let identity = fake_hash(0x11);
        fx.trust_identity(&identity, t_epoch(3_000));

        assert_eq!(
            fx.store
                .untrust_identity(&fx.mesh, &identity, true)
                .unwrap(),
            RevokedUser {
                was_granting: true,
                removed: Vec::new(),
            }
        );
        assert!(memory.forgotten().is_empty(), "a dry run sweeps nothing");

        let revoked = fx
            .store
            .untrust_identity(&fx.mesh, &identity, false)
            .unwrap();

        assert!(revoked.was_granting && revoked.removed.is_empty());
        assert!(memory.forgotten().is_empty(), "revoking sweeps nothing");
        assert!(fx.store.knows_identity(&identity));
        assert_eq!(
            fx.reopen().identity_standing(&identity),
            IdentityStanding::Trusted {
                all_destinations: false
            }
        );
    }

    /// An identity whose only bound instance is trusted for the session loses that
    /// session record too when it is revoked, while its record on disk stays, granting
    /// nothing, so the instance is refused by default.
    #[test]
    fn untrust_identity_bound_only_for_the_session_takes_the_session_record_too() {
        let fx = Fixture::new("trust-untrust-session-twin");
        let memory = fx.remembering();
        let peer = announced("alpha");
        fx.announce(&peer, t_epoch(2_000));
        fx.store
            .trust_destination_for_session(&fx.mesh, &peer.destination_hash, t_epoch(2_500))
            .unwrap();
        fx.trust_identity(&peer.identity_hash, t_epoch(3_000));
        assert_eq!(
            fx.store.identity_standing(&peer.identity_hash),
            IdentityStanding::Trusted {
                all_destinations: true
            }
        );

        let revoked = fx
            .store
            .untrust_identity(&fx.mesh, &peer.identity_hash, false)
            .unwrap();

        assert_eq!(revoked.removed, vec![peer.destination_hash.clone()]);
        assert_eq!(
            fx.store.identity_standing(&peer.identity_hash),
            IdentityStanding::Trusted {
                all_destinations: false
            }
        );
        let records = fx.store.records();
        assert!(
            !records
                .iter()
                .any(|record| record.hash == peer.destination_hash),
            "the session record is gone: {records:#?}"
        );
        assert_eq!(
            fx.store
                .authorize(&peer.identity_hash, &peer.destination_hash),
            verdict(Decision::Refuse, Rule::DefaultClosed)
        );
        assert!(memory.forgotten().is_empty());
        assert_eq!(
            fx.reopen()
                .records()
                .into_iter()
                .map(|record| record.hash)
                .collect::<Vec<_>>(),
            vec![peer.identity_hash.clone()],
            "the identity record stays on disk, granting nothing"
        );
    }

    /// Everything the list holds of an identity goes in one write: its grant, the
    /// records bound to it (on disk and for the session), the denies on its instances
    /// (bound by record or only by the peer table), its block, and the envoy memory once
    /// the lock is released. Hooks hear one revocation for the grant and one per disk
    /// record, as an untrust would say; the identity is a stranger afterwards.
    #[test]
    fn forget_identity_sweeps_grant_records_denies_block_and_memory_in_one_write() {
        let fx = Fixture::new("trust-forget-identity");
        let identity = PrivateIdentity::new_from_rand(OsRng);
        let bound = announced_as(identity.clone(), "alpha");
        let heard = announced_as(identity.clone(), "beta");
        let session = announced_as(identity, "gamma");
        let other = announced("delta");
        for peer in [&bound, &heard, &session, &other] {
            fx.announce(peer, t_epoch(2_000));
        }
        fx.trust_identity(&bound.identity_hash, t_epoch(2_000));
        fx.trust_destination(&bound, t_epoch(2_000));
        fx.trust_destination(&other, t_epoch(2_000));
        fx.store
            .trust_destination_for_session(&fx.mesh, &session.destination_hash, t_epoch(2_000))
            .unwrap();
        fx.store
            .deny_destination(
                &fx.mesh,
                &heard.destination_hash,
                None,
                t_epoch(3_000),
                false,
            )
            .unwrap();
        fx.store
            .seed_deny(&fx.mesh, &bound.destination_hash, t_epoch(3_000))
            .unwrap();
        fx.store
            .deny_destination(
                &fx.mesh,
                &other.destination_hash,
                None,
                t_epoch(3_000),
                false,
            )
            .unwrap();
        fx.store
            .block_identity(&fx.mesh, &fake_hash(0xbb), None, t_epoch(3_000))
            .unwrap();
        let sink = fx.observed();
        let memory = fx.remembering();
        let expected = Forgotten {
            identity_record: true,
            instances: sorted(vec![
                bound.destination_hash.clone(),
                session.destination_hash.clone(),
            ]),
            denies: sorted(vec![
                bound.destination_hash.clone(),
                heard.destination_hash.clone(),
            ]),
            blocked: false,
            names: false,
        };
        let before = fx.file_bytes();

        let dry = fx
            .store
            .forget_identity(&fx.mesh, &bound.identity_hash.to_uppercase(), true)
            .unwrap();

        assert_eq!(sorted(dry.instances), expected.instances);
        assert_eq!(sorted(dry.denies), expected.denies);
        assert!(dry.identity_record);
        assert!(!dry.blocked);
        assert_eq!(fx.file_bytes(), before, "a dry run writes nothing");
        assert!(fx.store.knows_identity(&bound.identity_hash));
        assert!(memory.forgotten().is_empty(), "a dry run sweeps no memory");
        assert!(sink.drain().is_empty());

        let forgotten = fx
            .store
            .forget_identity(&fx.mesh, &bound.identity_hash, false)
            .unwrap();

        assert_eq!(sorted(forgotten.instances), expected.instances);
        assert_eq!(sorted(forgotten.denies), expected.denies);
        assert!(forgotten.identity_record);
        assert!(!forgotten.blocked);
        assert!(!fx.store.knows_identity(&bound.identity_hash));
        assert_eq!(
            fx.store.identity_standing(&bound.identity_hash),
            IdentityStanding::Unknown
        );
        let hashes: Vec<String> = fx
            .store
            .records()
            .into_iter()
            .map(|record| record.hash)
            .collect();
        assert!(hashes.contains(&other.destination_hash), "{hashes:?}");
        assert!(hashes.contains(&other.identity_hash), "{hashes:?}");
        for hash in [
            &bound.destination_hash,
            &heard.destination_hash,
            &session.destination_hash,
            &bound.identity_hash,
        ] {
            assert!(!hashes.contains(hash), "{hash} survived: {hashes:?}");
        }
        assert_eq!(
            fx.store
                .denied()
                .iter()
                .map(|deny| deny.hash.clone())
                .collect::<Vec<_>>(),
            vec![other.destination_hash.clone()],
            "another identity's deny stays"
        );
        assert_eq!(
            fx.store.blocked().len(),
            1,
            "another identity's block stays"
        );
        for peer in [&bound, &heard, &session] {
            assert_eq!(
                fx.store
                    .authorize(&peer.identity_hash, &peer.destination_hash),
                verdict(Decision::Refuse, Rule::DefaultClosed)
            );
        }
        assert_eq!(memory.forgotten(), vec![bound.identity_hash.clone()]);
        let fired = sink.drain();
        assert_eq!(fired.len(), 2, "{fired:?}");
        assert!(fired.iter().all(|(event, envs)| {
            *event == HookEvent::MeshTrustRevoked
                && env_value(envs, "COYOTE_MESH_TRUST_REASON") == Some("untrust")
        }));
        assert_eq!(fx.reopen().records(), fx.store.records());
        assert_eq!(fx.reopen().denied(), fx.store.denied());
    }

    /// A blocked identity the list never trusted is forgotten too: the block goes, so does
    /// its envoy memory, and the presence memos naming it. A stranger forgets to nothing
    /// and writes nothing.
    #[test]
    fn forget_identity_lifts_a_block_and_is_a_no_op_for_a_stranger() {
        let fx = Fixture::new("trust-forget-blocked");
        let memory = fx.remembering();
        let identity = fake_hash(0xbb);
        fx.store
            .block_identity(&fx.mesh, &identity, None, t_epoch(3_000))
            .unwrap();
        let sink = fx.observed();

        let forgotten = fx
            .store
            .forget_identity(&fx.mesh, &identity, false)
            .unwrap();

        assert_eq!(
            forgotten,
            Forgotten {
                blocked: true,
                ..Forgotten::default()
            }
        );
        assert!(fx.store.blocked().is_empty());
        assert_eq!(memory.forgotten(), vec![identity.clone(), identity.clone()]);
        assert!(sink.drain().is_empty(), "lifting a block revokes nothing");
        let before = fx.file_bytes();

        let nothing = fx
            .store
            .forget_identity(&fx.mesh, &fake_hash(0xcc), false)
            .unwrap();

        assert!(nothing.is_empty());
        assert_eq!(fx.file_bytes(), before, "nothing to erase, nothing written");
        assert!(fx.store.forget_identity(&fx.mesh, "nothex", false).is_err());
    }

    /// Blocking forgets the identity's envoy memory even when the trust list never held
    /// it: a blocked peer's conversations do not outlive the block.
    #[test]
    fn block_identity_forgets_the_envoy_memory_of_an_identity_never_trusted() {
        let fx = Fixture::new("trust-block-memory");
        let memory = fx.remembering();
        let identity = fake_hash(0xbb);

        fx.store
            .block_identity(&fx.mesh, &identity, None, t_epoch(3_000))
            .unwrap();

        assert_eq!(memory.forgotten(), [identity]);
    }

    /// Revoking a destination says nothing about the person: neither `untrust_destination`
    /// nor `prune_destinations` touches the envoy memory.
    #[test]
    fn revoking_a_destination_leaves_the_envoy_memory_alone() {
        let fx = Fixture::new("trust-destination-memory");
        let memory = fx.remembering();
        let untrusted = announced("alpha");
        fx.announce(&untrusted, t_epoch(2_000));
        fx.trust_destination(&untrusted, t_epoch(3_000));
        let stale = announced("beta");
        fx.announce(&stale, t_epoch(2_000));
        fx.trust_destination(&stale, t_epoch(3_000));

        fx.store
            .untrust_destination(&fx.mesh, &untrusted.destination_hash, false)
            .unwrap();
        let pruned = fx
            .store
            .prune_destinations(&fx.mesh, Duration::from_secs(3_600), t_epoch(10_200), false)
            .unwrap();

        assert_eq!(pruned, std::slice::from_ref(&stale.destination_hash));
        assert!(memory.forgotten().is_empty());
    }

    /// An envoy memory that has gone away is no error: the revocation stands on its own.
    #[test]
    fn forget_identity_survives_a_dropped_envoy_memory() {
        let fx = Fixture::new("trust-dropped-memory");
        let identity = fake_hash(0xcc);
        fx.trust_identity(&identity, t_epoch(3_000));
        drop(fx.remembering());

        fx.store
            .forget_identity(&fx.mesh, &identity, false)
            .unwrap();

        assert!(fx.store.records().is_empty());
    }

    /// The identity the envoy writes a thread back for is known while a record names
    /// it, on disk or for the session, and unknown once blocked or untrusted as an
    /// identity; the untrust of one destination says nothing about the person.
    #[test]
    fn knows_identity_follows_every_record_and_never_a_block() {
        let fx = Fixture::new("trust-knows-identity");
        let by_destination = announced("alpha");
        fx.announce(&by_destination, t_epoch(2_000));
        let for_session = announced("beta");
        fx.announce(&for_session, t_epoch(2_000));
        let by_identity = fake_hash(0xcc);
        let stranger = fake_hash(0xdd);
        assert!(!fx.store.knows_identity(&by_destination.identity_hash));

        fx.trust_destination(&by_destination, t_epoch(3_000));
        fx.store
            .trust_destination_for_session(&fx.mesh, &for_session.destination_hash, t_epoch(3_000))
            .unwrap();
        fx.trust_identity(&by_identity, t_epoch(3_000));

        assert!(
            fx.store
                .knows_identity(&by_destination.identity_hash.to_uppercase()),
            "bound to a destination record on disk"
        );
        assert!(
            fx.store.knows_identity(&for_session.identity_hash),
            "bound to a destination record for the session"
        );
        assert!(fx.store.knows_identity(&by_identity));
        assert!(!fx.store.knows_identity(&stranger));

        fx.store
            .untrust_destination(&fx.mesh, &by_destination.destination_hash, false)
            .unwrap();
        assert!(
            fx.store.knows_identity(&by_destination.identity_hash),
            "the identity record the destination's trust made stays"
        );
        fx.store
            .untrust_identity(&fx.mesh, &by_destination.identity_hash, false)
            .unwrap_err();
        assert!(
            fx.store.knows_identity(&by_destination.identity_hash),
            "known but not trusted, there is nothing to revoke, and it stays known"
        );
        fx.store
            .forget_identity(&fx.mesh, &by_destination.identity_hash, false)
            .unwrap();
        assert!(
            !fx.store.knows_identity(&by_destination.identity_hash),
            "forgotten, it is a stranger again"
        );
        fx.store
            .block_identity(&fx.mesh, &by_identity, None, t_epoch(4_000))
            .unwrap();
        assert!(!fx.store.knows_identity(&by_identity));
        assert_eq!(
            fx.store.identity_standing(&by_identity),
            IdentityStanding::Blocked
        );
    }

    #[test]
    fn prune_removes_only_stale_destinations_and_honours_dry_run_and_mark_seen() {
        let fx = Fixture::new("trust-prune");
        let stale = announced("alpha");
        let fresh = announced("beta");
        let revived = announced("gamma");
        fx.store.mark_seen(
            &stale.destination_hash,
            &stale.identity_hash,
            &stale.name_hash,
            t_epoch(9_000),
        );
        for peer in [&stale, &fresh, &revived] {
            fx.announce(peer, t_epoch(1_000));
            fx.store
                .trust_destination(
                    &fx.mesh,
                    &peer.destination_hash,
                    TrustOptions::default(),
                    t_epoch(1_000),
                )
                .unwrap();
        }
        fx.announce(&fresh, t_epoch(5_000));
        fx.store
            .trust_destination(
                &fx.mesh,
                &fresh.destination_hash,
                TrustOptions::default(),
                t_epoch(5_000),
            )
            .unwrap();
        fx.store.mark_seen(
            &revived.destination_hash,
            &revived.identity_hash,
            &revived.name_hash,
            t_epoch(5_000),
        );
        let now = t_epoch(1_000 + 3_600);
        let horizon = Duration::from_secs(3_600);

        let dry = fx
            .store
            .prune_destinations(&fx.mesh, horizon, now, true)
            .unwrap();
        assert_eq!(
            dry,
            vec![stale.destination_hash.clone()],
            "a mark_seen before the destination had a record must have been ignored"
        );
        assert_eq!(fx.store.records().len(), 6, "a dry run must remove nothing");

        let removed = fx
            .store
            .prune_destinations(&fx.mesh, horizon, now, false)
            .unwrap();
        assert_eq!(removed, vec![stale.destination_hash.clone()]);
        let hashes: Vec<String> = fx
            .store
            .records()
            .into_iter()
            .filter(|r| r.tier == Tier::Destination)
            .map(|r| r.hash)
            .collect();
        let mut expected = vec![
            fresh.destination_hash.clone(),
            revived.destination_hash.clone(),
        ];
        expected.sort();
        assert_eq!(hashes, expected);
        assert_eq!(
            fx.store
                .records()
                .iter()
                .filter(|r| r.tier == Tier::Identity)
                .count(),
            3,
            "identities are never prune candidates"
        );
        assert!(
            fx.store
                .prune_destinations(&fx.mesh, horizon, t_epoch(0), false)
                .unwrap()
                .is_empty(),
            "a last_seen_at in the future reads as just seen"
        );
    }

    #[test]
    fn mark_seen_refreshes_only_a_provable_sighting_of_the_bound_identity() {
        let fx = Fixture::new("trust-mark-seen-proof");
        let peer = announced("alpha");
        let other = announced("beta");
        fx.announce(&peer, t_epoch(2_000));
        fx.store
            .trust_destination(
                &fx.mesh,
                &peer.destination_hash,
                TrustOptions::default(),
                t_epoch(3_000),
            )
            .unwrap();
        let before = fx.file_bytes().unwrap();
        let last_seen = || {
            fx.store
                .records()
                .into_iter()
                .find(|record| record.hash == peer.destination_hash)
                .unwrap()
                .last_seen_at
        };

        fx.store.mark_seen(
            &peer.destination_hash,
            &peer.identity_hash,
            &peer.name_hash,
            t_epoch(5_000),
        );
        assert_eq!(last_seen(), t_epoch(5_000));

        fx.store.mark_seen(
            &peer.destination_hash,
            &other.identity_hash,
            &other.name_hash,
            t_epoch(6_000),
        );
        assert_eq!(
            last_seen(),
            t_epoch(5_000),
            "a stranger announcing under the trusted hash is not a sighting"
        );

        fx.store.mark_seen(
            &peer.destination_hash,
            &peer.identity_hash,
            "",
            t_epoch(7_000),
        );
        assert_eq!(
            last_seen(),
            t_epoch(5_000),
            "an announce without a name hash cannot be proved"
        );

        fx.store.mark_seen(
            &peer.destination_hash,
            &peer.identity_hash,
            &other.name_hash,
            t_epoch(8_000),
        );
        assert_eq!(
            last_seen(),
            t_epoch(5_000),
            "a name hash that does not derive the destination proves nothing"
        );
        assert_eq!(fx.file_bytes().unwrap(), before);
    }

    #[test]
    fn prune_counts_a_peer_table_announce_only_when_it_verifies_as_the_record_identity() {
        let fx = Fixture::new("trust-prune-peer-table");
        let reannounced = announced("alpha");
        let usurped = announced("beta");
        let stranger = announced("delta");
        for peer in [&reannounced, &usurped] {
            fx.announce(peer, t_epoch(1_000));
            fx.store
                .trust_destination(
                    &fx.mesh,
                    &peer.destination_hash,
                    TrustOptions::default(),
                    t_epoch(1_000),
                )
                .unwrap();
        }
        fx.announce(&reannounced, t_epoch(4_000));
        fx.mesh.0.observe(
            PeerSighting {
                destination_hash: usurped.destination_hash.clone(),
                identity_hash: stranger.identity_hash.clone(),
                name_hash: stranger.name_hash.clone(),
                public_key: None,
                display_name: Some("Mallory".to_string()),
                protocol_version: 1,
                hops: 1,
            },
            t_epoch(4_000),
        );
        let now = t_epoch(1_000 + 3_600);
        let horizon = Duration::from_secs(3_600);

        let dry = fx
            .store
            .prune_destinations(&fx.mesh, horizon, now, true)
            .unwrap();
        assert_eq!(
            dry,
            vec![usurped.destination_hash.clone()],
            "a fresh announce rescues its destination only when the record's identity provably sent it"
        );
        assert_eq!(fx.store.records().len(), 4);

        let removed = fx
            .store
            .prune_destinations(&fx.mesh, horizon, now, false)
            .unwrap();
        assert_eq!(removed, vec![usurped.destination_hash.clone()]);
        let destinations: Vec<String> = fx
            .store
            .records()
            .into_iter()
            .filter(|r| r.tier == Tier::Destination)
            .map(|r| r.hash)
            .collect();
        assert_eq!(destinations, vec![reannounced.destination_hash.clone()]);
        assert!(
            fx.store
                .prune_destinations(&fx.mesh, horizon, now, false)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn queries_and_mark_seen_never_write_or_remove() {
        let fx = Fixture::new("trust-readonly");
        let peer = announced("alpha");
        fx.announce(&peer, t_epoch(2_000));
        fx.store
            .trust_destination(
                &fx.mesh,
                &peer.destination_hash,
                TrustOptions::default(),
                t_epoch(3_000),
            )
            .unwrap();
        fx.store
            .deny_destination(&fx.mesh, &fake_hash(0xdd), None, t_epoch(3_000), false)
            .unwrap();
        fx.store
            .block_identity(&fx.mesh, &fake_hash(0xbb), None, t_epoch(3_000))
            .unwrap();
        let before = fx.file_bytes().unwrap();
        let store = fx.reopen();
        let count = store.records().len();

        store.authorize(&peer.identity_hash, &peer.destination_hash);
        store.authorize(&fake_hash(0xbb), &fake_hash(0xdd));
        store.is_trusted_destination(&peer.identity_hash, &peer.destination_hash);
        store.is_trusted_identity(&peer.identity_hash);
        store.is_blocked_identity(&fake_hash(0xbb));
        store.blocked();
        store.denied();
        store.mark_seen(
            &peer.destination_hash,
            &peer.identity_hash,
            &peer.name_hash,
            t_epoch(9_000),
        );
        store.mark_seen(
            &peer.destination_hash,
            &peer.identity_hash,
            &peer.name_hash,
            t_epoch(8_000),
        );

        assert_eq!(fx.file_bytes().unwrap(), before);
        assert_eq!(store.records().len(), count);
        let seen = store
            .records()
            .into_iter()
            .find(|record| record.hash == peer.destination_hash)
            .unwrap();
        assert_eq!(
            seen.last_seen_at,
            t_epoch(9_000),
            "records must report the fresher sighting"
        );
        assert_eq!(
            fx.reopen()
                .records()
                .into_iter()
                .find(|record| record.hash == peer.destination_hash)
                .unwrap()
                .last_seen_at,
            t_epoch(2_000),
            "mark_seen must not reach the file"
        );
    }

    /// Hashes of every record `store` lists, in listing order.
    fn listed(store: &TrustStore) -> Vec<String> {
        store
            .records()
            .into_iter()
            .map(|record| record.hash)
            .collect()
    }

    /// A second process on the same config dir: its own store and envoy memory, with a
    /// hook sink of its own so the test can tell what the reload fired.
    fn second_process(fx: &Fixture) -> (TrustStore, Arc<RecordingMemory>, Arc<RecordingHookSink>) {
        let store = fx.reopen();
        let memory = Arc::new(RecordingMemory::default());
        store.attach_envoy_memory(Arc::downgrade(&memory) as Weak<dyn EnvoyMemorySink>);
        let hooks = MeshHooks::default();
        let sink = RecordingHookSink::attach(&hooks);
        store.set_observer(Arc::new(TrustHookObserver(hooks)));
        (store, memory, sink)
    }

    /// Pushes the file's mtime out of the window in which a stamp is re-read, as time
    /// passing would.
    fn age_file(path: &Path) {
        fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(10))
            .unwrap();
    }

    #[derive(Default)]
    struct RecordingSiblingTrust(Mutex<Vec<TrustChanges>>);

    impl SiblingTrustSink for RecordingSiblingTrust {
        fn trust_changed_elsewhere(&self, changes: &TrustChanges) {
            self.0.lock().push(changes.clone());
        }
    }

    impl RecordingSiblingTrust {
        fn take(&self) -> Vec<TrustChanges> {
            std::mem::take(&mut *self.0.lock())
        }
    }

    fn changes(identities: &[&str], destinations: &[&str]) -> TrustChanges {
        TrustChanges {
            identities: identities.iter().map(|hash| hash.to_string()).collect(),
            destinations: destinations.iter().map(|hash| hash.to_string()).collect(),
        }
    }

    /// Two handles on one config dir, as two sessions hold them: every grant, revoke,
    /// forget, block and unblock one makes is told to the other's sibling sink once,
    /// naming the users and sessions it changed, when the other's next read reloads the
    /// list. A change the other makes itself, and a read that finds nothing new, tell it
    /// nothing.
    #[test]
    fn a_trust_change_made_in_one_process_is_told_to_the_others_sibling_sink() {
        let fx = Fixture::new("trust-shared-sibling-changes");
        let (other, _, _) = second_process(&fx);
        let sink = Arc::new(RecordingSiblingTrust::default());
        other.attach_sibling_trust(sink.clone());
        let peer = announced("alpha");
        fx.announce(&peer, t_epoch(2_000));
        let user = fake_hash(0xaa);
        let id = peer.identity_hash.as_str();
        let dest = peer.destination_hash.as_str();
        let read = |other: &TrustStore| {
            other.authorize(&peer.identity_hash, &peer.destination_hash);
        };
        read(&other);
        sink.take();

        fx.trust_destination(&peer, t_epoch(3_000));
        read(&other);
        assert_eq!(sink.take(), [changes(&[id], &[dest])], "a session grant");
        read(&other);
        assert!(sink.take().is_empty(), "nothing new, nothing told");

        fx.trust_identity(&user, t_epoch(3_000));
        read(&other);
        assert_eq!(sink.take(), [changes(&[&user], &[])], "a user grant");

        fx.store.untrust_identity(&fx.mesh, &user, false).unwrap();
        read(&other);
        assert_eq!(sink.take(), [changes(&[&user], &[])], "a user revoke");

        fx.store
            .block_identity(&fx.mesh, &user, None, t_epoch(4_000))
            .unwrap();
        read(&other);
        assert_eq!(sink.take(), [changes(&[&user], &[])], "a block");

        fx.store.unblock_identity(&fx.mesh, &user, false).unwrap();
        read(&other);
        assert_eq!(sink.take(), [changes(&[&user], &[])], "an unblock");

        fx.store.forget_identity(&fx.mesh, id, false).unwrap();
        read(&other);
        assert_eq!(sink.take(), [changes(&[id], &[dest])], "a forget");

        other
            .trust_destination(&fx.mesh, dest, TrustOptions::default(), t_epoch(5_000))
            .unwrap();
        read(&other);
        assert!(
            sink.take().is_empty(),
            "a change this process made itself is no sibling's"
        );
    }

    #[test]
    fn a_grant_made_in_one_process_is_seen_by_the_other_before_its_next_decision() {
        let fx = Fixture::new("trust-shared-grant-seen");
        let (other, _, _) = second_process(&fx);
        let peer = announced("alpha");
        fx.announce(&peer, t_epoch(2_000));
        assert_eq!(
            other.authorize(&peer.identity_hash, &peer.destination_hash),
            verdict(Decision::Refuse, Rule::DefaultClosed)
        );

        fx.trust_destination(&peer, t_epoch(3_000));

        assert_eq!(
            other.authorize(&peer.identity_hash, &peer.destination_hash),
            verdict(Decision::Allow, Rule::DestinationTrusted)
        );
        assert_eq!(
            other.identity_standing(&peer.identity_hash),
            IdentityStanding::Trusted {
                all_destinations: false
            }
        );
        assert_eq!(
            listed(&other),
            [peer.identity_hash.clone(), peer.destination_hash.clone()]
        );
        assert_eq!(listed(&other), listed(&fx.store));
    }

    #[test]
    fn two_processes_trusting_different_destinations_keep_both_records() {
        let fx = Fixture::new("trust-shared-no-clobber");
        let (other, _, _) = second_process(&fx);
        let alpha = announced("alpha");
        let beta = announced("beta");
        fx.announce(&alpha, t_epoch(2_000));
        fx.announce(&beta, t_epoch(2_000));

        fx.trust_destination(&alpha, t_epoch(3_000));
        other
            .trust_destination(
                &fx.mesh,
                &beta.destination_hash,
                TrustOptions::default(),
                t_epoch(3_000),
            )
            .unwrap();

        let mut expected = vec![
            alpha.identity_hash.clone(),
            alpha.destination_hash.clone(),
            beta.identity_hash.clone(),
            beta.destination_hash.clone(),
        ];
        expected.sort();
        for store in [&fx.store, &other, &fx.reopen()] {
            let mut hashes = listed(store);
            hashes.sort();
            assert_eq!(hashes, expected);
        }
    }

    /// Two writers on one trust file lose nothing. Each writer pauses for two lock-poll
    /// intervals between its mutations: a kernel file lock is not fair, so a writer that
    /// retook the lock inside the other's poll sleep would hold it for its whole run and
    /// time the other out, which tests the wait budget, not the merge.
    #[test]
    fn concurrent_writers_in_two_processes_lose_no_identity() {
        let fx = Fixture::new("trust-shared-concurrent");
        let peers = fx.mesh.0.clone();
        let identities =
            |base: u8| -> Vec<String> { (0..25).map(|i| fake_hash(base + i)).collect() };
        let writer = |base: u8| {
            let peers = peers.clone();
            let dir = fx.tmp.path.clone();
            move || {
                let mesh = MeshOn(peers, Mutex::new(Vec::new()));
                let store = TrustStore::open(&dir).unwrap();
                let mine = identities(base);
                for (i, identity) in mine.iter().enumerate() {
                    store
                        .trust_identity(&mesh, identity, TrustOptions::default(), t_epoch(3_000))
                        .unwrap();
                    if i % 5 == 4 {
                        store.forget_identity(&mesh, identity, false).unwrap();
                    }
                    std::thread::sleep(2 * EXCLUSIVE_LOCK_RETRY);
                }
                store
            }
        };

        let (first, second) = std::thread::scope(|scope| {
            let first = scope.spawn(writer(0x10));
            let second = scope.spawn(writer(0x80));
            (first.join().unwrap(), second.join().unwrap())
        });

        let mut survivors: Vec<String> = identities(0x10)
            .into_iter()
            .chain(identities(0x80))
            .enumerate()
            .filter(|(i, _)| i % 5 != 4)
            .map(|(_, identity)| identity)
            .collect();
        survivors.sort();
        assert_eq!(survivors.len(), 40);
        for store in [&first, &second, &fx.reopen()] {
            assert_eq!(
                listed(store),
                survivors,
                "every survivor once, nothing else"
            );
        }
    }

    #[test]
    fn a_key_change_mark_written_by_one_process_is_read_by_the_other() {
        let fx = Fixture::new("trust-shared-mark");
        let (other, _, _) = second_process(&fx);
        let (old, new) = trusted_then_rotated(&fx);
        assert!(record(&other, &old.destination_hash).key_changed.is_none());
        let before = fx.file_bytes().unwrap();

        fx.store.note_key_change(
            &new.identity_hash,
            &new.name_hash,
            KeyChangeOutcome::Served,
            t_epoch(4_000),
        );
        let after = fx.file_bytes().unwrap();
        assert_ne!(after, before);

        let mark = record(&other, &old.destination_hash).key_changed.unwrap();
        assert_eq!(mark.seen_identity, new.identity_hash);
        let name_hash = decode_name_hash(&new.name_hash).unwrap();
        let conflicts = other.binding_conflicts(&new.identity_hash, &name_hash);
        assert_eq!(conflicts.len(), 1);
        assert!(conflicts[0].already_marked);
        assert_eq!(fx.file_bytes().unwrap(), after, "the reader wrote nothing");
    }

    /// Two sessions share one config dir. Every trust verb one of them runs rules the
    /// other's very next decision, both ways: a block of an instance or of an identity, the
    /// lift of either, a grant withdrawn, an identity forgotten. The reader never writes
    /// the file back; each verb's own write is the only change to the bytes on disk.
    #[test]
    fn every_trust_verb_run_in_one_process_rules_the_others_next_decision() {
        let fx = Fixture::new("trust-shared-verbs");
        let (other, memory, sink) = second_process(&fx);
        let peer = announced("alpha");
        fx.announce(&peer, t_epoch(2_000));
        fx.trust_identity(&peer.identity_hash, t_epoch(3_000));
        fx.trust_destination(&peer, t_epoch(3_000));
        let now = t_epoch(4_000);
        assert_eq!(
            other.authorize(&peer.identity_hash, &peer.destination_hash),
            verdict(Decision::Allow, Rule::DestinationTrusted)
        );

        // block <destination> in one session: the other refuses the instance at once,
        // its destination record is gone there too, the grant stands.
        fx.store
            .deny_destination(&fx.mesh, &peer.destination_hash, None, now, false)
            .unwrap();
        let written = fx.file_bytes().unwrap();
        assert_eq!(
            other.authorize(&peer.identity_hash, &peer.destination_hash),
            verdict(Decision::Refuse, Rule::DestinationDenied)
        );
        let row = record(&other, &peer.destination_hash);
        assert!(row.denied && row.identity.is_none(), "{row:#?}");
        assert_eq!(
            other.identity_standing(&peer.identity_hash),
            IdentityStanding::Trusted {
                all_destinations: true
            }
        );
        assert_eq!(
            fx.file_bytes().unwrap(),
            written,
            "the reader wrote nothing"
        );
        assert!(
            sink.snapshot().is_empty(),
            "a reload fires no trust event of its own: {:?}",
            sink.snapshot()
        );

        // unblock <destination> from the OTHER session: the first serves the instance under
        // the grant again, nothing newly trusted.
        assert_eq!(
            other
                .undeny_destination(&fx.mesh, &peer.destination_hash, false)
                .unwrap(),
            ServedBy::IdentityGrant(peer.identity_hash.clone())
        );
        assert!(fx.store.denied().is_empty());
        assert_eq!(
            fx.store
                .authorize(&peer.identity_hash, &peer.destination_hash),
            verdict(Decision::Allow, Rule::IdentityTrusted)
        );

        // block --identity in one session: the other refuses before any tier is read.
        fx.store
            .block_identity(&fx.mesh, &peer.identity_hash, None, now)
            .unwrap();
        assert_eq!(
            other.authorize(&peer.identity_hash, &peer.destination_hash),
            verdict(Decision::Refuse, Rule::IdentityBlocked)
        );
        assert_eq!(
            other.identity_standing(&peer.identity_hash),
            IdentityStanding::Blocked
        );
        assert_eq!(
            memory.forgotten(),
            std::slice::from_ref(&peer.identity_hash),
            "the other session's envoy memory of a blocked identity is swept once"
        );

        // unblock --identity from the other session: the first trusts nothing afterwards.
        other
            .unblock_identity(&fx.mesh, &peer.identity_hash, false)
            .unwrap();
        assert!(fx.store.blocked().is_empty());
        assert_eq!(
            fx.store
                .authorize(&peer.identity_hash, &peer.destination_hash),
            verdict(Decision::Refuse, Rule::DefaultClosed)
        );
        assert_eq!(
            fx.store.identity_standing(&peer.identity_hash),
            IdentityStanding::Unknown
        );

        // revoke of the user with a record bound: the other sees the grant and the record
        // gone, the identity entry granting nothing, and refuses the instance by default.
        fx.trust_identity(&peer.identity_hash, t_epoch(5_000));
        fx.trust_destination(&peer, t_epoch(5_000));
        assert_eq!(
            other.authorize(&peer.identity_hash, &peer.destination_hash),
            verdict(Decision::Allow, Rule::DestinationTrusted)
        );
        assert_eq!(
            fx.store
                .untrust_identity(&fx.mesh, &peer.identity_hash, false)
                .unwrap()
                .removed,
            vec![peer.destination_hash.clone()]
        );
        assert_eq!(
            other.identity_standing(&peer.identity_hash),
            IdentityStanding::Trusted {
                all_destinations: false
            }
        );
        assert_eq!(
            other.authorize(&peer.identity_hash, &peer.destination_hash),
            verdict(Decision::Refuse, Rule::DefaultClosed)
        );
        fx.trust_destination(&peer, t_epoch(6_000));

        // forget --identity from the other session: the first holds nothing of the peer.
        let forgotten = other
            .forget_identity(&fx.mesh, &peer.identity_hash, false)
            .unwrap();
        assert!(forgotten.identity_record, "{forgotten:#?}");
        assert_eq!(forgotten.instances, vec![peer.destination_hash.clone()]);
        assert!(fx.store.records().is_empty(), "{:#?}", fx.store.records());
        assert_eq!(
            fx.store
                .authorize(&peer.identity_hash, &peer.destination_hash),
            verdict(Decision::Refuse, Rule::DefaultClosed)
        );
    }

    #[test]
    fn corrupt_bytes_on_disk_keep_the_last_good_list_and_warn_once() {
        install_log_collector();
        let fx = Fixture::new("trust-shared-corrupt");
        let first = fake_hash(0x11);
        let second = fake_hash(0x22);
        let dest = fake_hash(0x0d);
        fx.trust_identity(&first, t_epoch(3_000));
        let (other, _, _) = second_process(&fx);
        assert_eq!(
            other.authorize(&first, &dest),
            verdict(Decision::Allow, Rule::IdentityTrusted)
        );
        fx.trust_identity(&second, t_epoch(3_000));
        let good = fx.file_bytes().unwrap();
        let path_text = fx.store.path().display().to_string();
        let warnings = || {
            warn_snapshot()
                .into_iter()
                .filter(|line| line.contains(&path_text) && line.contains("not loaded"))
                .count()
        };

        fs::write(fx.store.path(), "version: 2\nidentities: [\n").unwrap();
        for _ in 0..3 {
            assert_eq!(
                other.authorize(&first, &dest),
                verdict(Decision::Allow, Rule::IdentityTrusted),
                "the last good list stands"
            );
        }
        assert_eq!(other.identity_standing(&second), IdentityStanding::Unknown);
        assert_eq!(warnings(), 1, "{:#?}", warn_snapshot());
        let err = other
            .trust_identity(
                &fx.mesh,
                &fake_hash(0x33),
                TrustOptions::default(),
                t_epoch(4_000),
            )
            .unwrap_err()
            .to_string();
        assert!(err.ends_with("Nothing was written."), "{err}");
        assert!(err.contains("trusts nobody"), "{err}");
        assert_eq!(
            fs::read(fx.store.path()).unwrap(),
            b"version: 2\nidentities: [\n",
            "a list that cannot be read is not written over"
        );

        fs::write(fx.store.path(), &good).unwrap();

        assert_eq!(
            other.identity_standing(&second),
            IdentityStanding::Trusted {
                all_destinations: true
            }
        );
        assert_eq!(warnings(), 1);
    }

    /// Another process writes header and YAML as one text; this one takes the list over
    /// from it, header included, exactly as it would a file without one.
    #[test]
    fn a_headed_file_written_by_another_process_is_taken_over_on_the_next_look() {
        let fx = Fixture::new("trust-shared-header");
        let peer = announced("alpha");
        fx.announce(&peer, t_epoch(2_000));
        let identity = fake_hash(0x11);
        fx.trust_identity(&identity, t_epoch(3_000));
        let (other, _, _) = second_process(&fx);
        assert_eq!(
            other.authorize(&peer.identity_hash, &peer.destination_hash),
            verdict(Decision::Refuse, Rule::DefaultClosed)
        );

        let ts = rfc3339_utc(t_epoch(3_000));
        let external = format!(
            "{TRUST_FILE_HEADER}version: {TRUST_FILE_VERSION}\n\
             identities:\n  {id}:\n    added_at: {ts}\n    last_seen_at: {ts}\n    label: null\n    note: null\n    all_destinations: false\n\
             destinations:\n  {dest}:\n    identity: {id}\n    added_at: {ts}\n    last_seen_at: {ts}\n    label: null\n    note: null\n\
             denied_destinations: {{}}\n\
             blocked_identities: {{}}\n",
            id = peer.identity_hash,
            dest = peer.destination_hash,
        );
        fs::write(fx.store.path(), &external).unwrap();
        age_file(fx.store.path());

        assert_eq!(
            other.authorize(&peer.identity_hash, &peer.destination_hash),
            verdict(Decision::Allow, Rule::DestinationTrusted)
        );
        assert_eq!(
            other.identity_standing(&peer.identity_hash),
            IdentityStanding::Trusted {
                all_destinations: false
            }
        );
        assert_eq!(
            other.identity_standing(&identity),
            IdentityStanding::Unknown,
            "the identity the external write dropped is gone here too"
        );
        assert_eq!(
            fx.file_bytes().unwrap(),
            external.as_bytes(),
            "the reader wrote nothing"
        );
    }

    #[test]
    fn a_file_that_vanished_trusts_nobody_until_the_next_grant_writes_it_afresh() {
        install_log_collector();
        let fx = Fixture::new("trust-shared-vanished");
        let (other, memory, sink) = second_process(&fx);
        let identity = fake_hash(0x11);
        let dest = fake_hash(0x0d);
        fx.trust_identity(&identity, t_epoch(3_000));
        assert_eq!(
            other.authorize(&identity, &dest),
            verdict(Decision::Allow, Rule::IdentityTrusted)
        );
        let path_text = fx.store.path().display().to_string();
        let warnings = || {
            warn_snapshot()
                .into_iter()
                .filter(|line| line.contains(&path_text) && line.contains("disappeared"))
                .count()
        };

        fs::remove_file(fx.store.path()).unwrap();

        for _ in 0..3 {
            assert_eq!(
                other.authorize(&identity, &dest),
                verdict(Decision::Refuse, Rule::DefaultClosed),
                "a missing file trusts nobody, as a fresh start on the directory reads it"
            );
        }
        assert!(other.records().is_empty(), "{:?}", other.records());
        assert_eq!(
            memory.forgotten(),
            std::slice::from_ref(&identity),
            "swept once"
        );
        assert_eq!(warnings(), 1, "{:#?}", warn_snapshot());
        assert!(
            sink.snapshot().is_empty(),
            "a vanished file fires no trust event: {:?}",
            sink.snapshot()
        );
        assert!(fx.file_bytes().is_none(), "nothing is written back");

        let second = fake_hash(0x22);
        other
            .trust_identity(&fx.mesh, &second, TrustOptions::default(), t_epoch(4_000))
            .unwrap();

        assert_eq!(
            listed(&fx.reopen()),
            std::slice::from_ref(&second),
            "the new list is written from the empty base, never the old one"
        );
        assert_eq!(listed(&other), std::slice::from_ref(&second));
        assert_eq!(
            other.authorize(&identity, &dest),
            verdict(Decision::Refuse, Rule::DefaultClosed)
        );
        assert_eq!(warnings(), 1);
    }

    #[test]
    fn session_records_survive_a_reload_and_a_twin_of_a_disk_record_is_dropped() {
        let fx = Fixture::new("trust-shared-session");
        let (other, _, _) = second_process(&fx);
        let alpha = announced("alpha");
        let beta = announced("beta");
        fx.announce(&alpha, t_epoch(2_000));
        fx.announce(&beta, t_epoch(2_000));
        other
            .trust_destination_for_session(&fx.mesh, &alpha.destination_hash, t_epoch(2_500))
            .unwrap();
        other
            .trust_destination_for_session(&fx.mesh, &beta.destination_hash, t_epoch(2_500))
            .unwrap();

        fx.trust_destination(&alpha, t_epoch(3_000));

        let records = other.records();
        let of = |hash: &str| -> Vec<bool> {
            records
                .iter()
                .filter(|record| record.hash == hash)
                .map(|record| record.session)
                .collect()
        };
        assert_eq!(
            of(&alpha.destination_hash),
            [false],
            "listed once, from disk"
        );
        assert_eq!(of(&alpha.identity_hash), [false]);
        assert_eq!(
            of(&beta.destination_hash),
            [true],
            "the session record stands"
        );
        assert_eq!(of(&beta.identity_hash), [true]);
        assert_eq!(
            other.authorize(&beta.identity_hash, &beta.destination_hash),
            verdict(Decision::Allow, Rule::DestinationTrusted)
        );
    }

    /// The other process tells a forget from a revoke the way the file does: an identity
    /// record left in place, granting nothing, is a revoke, and sweeps nothing.
    #[test]
    fn a_revocation_made_in_one_process_sweeps_the_others_envoy_memory_once_and_fires_nothing() {
        let fx = Fixture::new("trust-shared-revoke");
        let (other, memory, sink) = second_process(&fx);
        let untrusted = announced("alpha");
        fx.announce(&untrusted, t_epoch(2_000));
        let forgotten = fake_hash(0xaa);
        let blocked = fake_hash(0xbb);
        let dest = fake_hash(0x0d);
        fx.trust_identity(&untrusted.identity_hash, t_epoch(3_000));
        fx.trust_destination(&untrusted, t_epoch(3_000));
        fx.trust_identity(&forgotten, t_epoch(3_000));
        fx.trust_identity(&blocked, t_epoch(3_000));
        assert_eq!(
            other.authorize(&untrusted.identity_hash, &dest),
            verdict(Decision::Allow, Rule::IdentityTrusted)
        );
        assert!(memory.forgotten().is_empty());

        fx.store
            .untrust_identity(&fx.mesh, &untrusted.identity_hash, false)
            .unwrap();

        assert_eq!(
            other.authorize(&untrusted.identity_hash, &dest),
            verdict(Decision::Refuse, Rule::DefaultClosed)
        );
        assert_eq!(
            other.authorize(&untrusted.identity_hash, &untrusted.destination_hash),
            verdict(Decision::Refuse, Rule::DefaultClosed),
            "the bound record is gone in the other process too"
        );
        assert!(memory.forgotten().is_empty(), "a revoke sweeps nothing");
        assert!(other.knows_identity(&untrusted.identity_hash));

        fx.store
            .forget_identity(&fx.mesh, &forgotten, false)
            .unwrap();

        assert_eq!(
            other.authorize(&forgotten, &dest),
            verdict(Decision::Refuse, Rule::DefaultClosed)
        );
        assert_eq!(memory.forgotten(), std::slice::from_ref(&forgotten));
        assert!(!other.knows_identity(&forgotten));
        assert_eq!(
            memory.forgotten(),
            std::slice::from_ref(&forgotten),
            "swept once"
        );

        fx.store
            .block_identity(&fx.mesh, &blocked, None, t_epoch(4_000))
            .unwrap();

        assert!(other.is_blocked_identity(&blocked));
        assert_eq!(memory.forgotten(), [forgotten, blocked]);
        assert!(
            sink.snapshot().is_empty(),
            "a reload fires no trust event: {:?}",
            sink.snapshot()
        );
    }

    /// Another writer revoking an identity takes its grant and its bound instance but
    /// leaves the entry on disk granting nothing: that reads as a revoke, so the identity
    /// stays known and its envoy memory stays. Only the forget that takes the entry off
    /// the file sweeps the memory.
    #[test]
    fn a_reload_forgets_an_identity_only_once_its_entry_leaves_the_file() {
        let fx = Fixture::new("trust-shared-entry-gone");
        let (other, memory, _) = second_process(&fx);
        let peer = announced("alpha");
        fx.announce(&peer, t_epoch(2_000));
        fx.trust_identity(&peer.identity_hash, t_epoch(3_000));
        fx.trust_destination(&peer, t_epoch(3_000));
        assert!(other.knows_identity(&peer.identity_hash));

        assert_eq!(
            fx.store
                .untrust_identity(&fx.mesh, &peer.identity_hash, false)
                .unwrap()
                .removed,
            vec![peer.destination_hash.clone()],
            "the grant goes and the bound instance with it"
        );

        assert_eq!(
            other.authorize(&peer.identity_hash, &peer.destination_hash),
            verdict(Decision::Refuse, Rule::DefaultClosed)
        );
        assert!(
            other.knows_identity(&peer.identity_hash),
            "the entry that grants nothing still lists it"
        );
        assert!(memory.forgotten().is_empty(), "a revoke sweeps nothing");

        fx.store
            .forget_identity(&fx.mesh, &peer.identity_hash, false)
            .unwrap();

        assert!(!other.knows_identity(&peer.identity_hash));
        assert_eq!(
            memory.forgotten(),
            std::slice::from_ref(&peer.identity_hash),
            "swept once, when the entry left the file"
        );
    }

    /// Pins the cost of a decision while nothing changed: one `fs::metadata` and no read.
    /// A stamp taken within `MTIME_SETTLE` of the mtime is re-read instead, so the file is
    /// aged first; the one decision after that retakes the stamp.
    #[test]
    fn an_unchanged_file_costs_a_decision_one_stat_and_no_read() {
        let fx = Fixture::new("trust-shared-hot-path");
        let identity = fake_hash(0x11);
        let dest = fake_hash(0x0d);
        fx.trust_identity(&identity, t_epoch(3_000));
        age_file(fx.store.path());
        fx.store.authorize(&identity, &dest);
        let stats = fx.store.stat_count();
        let reads = fx.store.read_count();

        let started = std::time::Instant::now();
        for _ in 0..1_000 {
            assert_eq!(
                fx.store.authorize(&identity, &dest),
                verdict(Decision::Allow, Rule::IdentityTrusted)
            );
        }
        let elapsed = started.elapsed();

        assert_eq!(fx.store.stat_count() - stats, 1_000);
        assert_eq!(fx.store.read_count() - reads, 0);
        eprintln!("1000 authorize calls on an unchanged trust list took {elapsed:?}");
    }

    #[test]
    fn a_stamp_taken_inside_the_mtime_window_is_re_read_until_it_settles() {
        let fx = Fixture::new("trust-shared-window");
        let identity = fake_hash(0x11);
        let dest = fake_hash(0x0d);
        fx.trust_identity(&identity, t_epoch(3_000));
        let reads = fx.store.read_count();

        fx.store.authorize(&identity, &dest);
        fx.store.authorize(&identity, &dest);

        assert_eq!(
            fx.store.read_count() - reads,
            2,
            "a fresh write is re-read on every look until the window passes"
        );
    }

    #[test]
    fn a_mutation_waits_a_bounded_time_for_the_file_lock_and_then_refuses() {
        let fx = Fixture::new("trust-shared-lock-bounded");
        let lock_path = fx.store.path().with_added_extension("lock");
        fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
        let holder = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        holder.try_lock().unwrap();
        let identity = fake_hash(0x11);

        let started = std::time::Instant::now();
        let err = fx
            .store
            .trust_identity(&fx.mesh, &identity, TrustOptions::default(), t_epoch(3_000))
            .unwrap_err()
            .to_string();
        let waited = started.elapsed();

        assert!(err.contains("The mesh trust file lock"), "{err}");
        assert!(err.contains("is held"), "{err}");
        assert!(err.contains("try again"), "{err}");
        assert!(err.contains(&lock_path.display().to_string()), "{err}");
        assert!(
            waited >= EXCLUSIVE_LOCK_WAIT && waited < Duration::from_millis(2_500),
            "waited {waited:?}"
        );
        assert_eq!(fx.file_bytes(), None, "a refused mutation writes nothing");
        holder.unlock().unwrap();
        assert_eq!(
            fx.trust_identity(&identity, t_epoch(3_000)),
            TrustChange::Added
        );
    }

    #[test]
    fn every_mutation_refuses_while_mesh_is_off() {
        let tmp = TempDir::new("trust-mesh-off");
        let store = TrustStore::open(&tmp.path).unwrap();
        let mesh = MeshOff;
        let dest = fake_hash(0x0d);
        let identity = fake_hash(0x1d);
        let now = t_epoch(3_000);
        let attempts: Vec<(&str, Result<()>)> = vec![
            (
                "trust_destination",
                store
                    .trust_destination(&mesh, &dest, TrustOptions::default(), now)
                    .map(drop),
            ),
            (
                "trust_destination_for_session",
                store
                    .trust_destination_for_session(&mesh, &dest, now)
                    .map(drop),
            ),
            (
                "trust_identity",
                store
                    .trust_identity(&mesh, &identity, TrustOptions::default(), now)
                    .map(drop),
            ),
            (
                "untrust_destination",
                store.untrust_destination(&mesh, &dest, false).map(drop),
            ),
            (
                "untrust_identity",
                store.untrust_identity(&mesh, &identity, false).map(drop),
            ),
            (
                "block_identity",
                store.block_identity(&mesh, &identity, None, now).map(drop),
            ),
            (
                "unblock_identity",
                store.unblock_identity(&mesh, &identity, false),
            ),
            (
                "deny_destination",
                store
                    .deny_destination(&mesh, &dest, None, now, false)
                    .map(drop),
            ),
            (
                "undeny_destination",
                store.undeny_destination(&mesh, &dest, false).map(drop),
            ),
            (
                "forget_identity",
                store.forget_identity(&mesh, &identity, false).map(drop),
            ),
            (
                "prune_destinations",
                store
                    .prune_destinations(&mesh, Duration::from_secs(1), now, false)
                    .map(drop),
            ),
        ];

        for (name, result) in attempts {
            let err = result
                .err()
                .unwrap_or_else(|| panic!("{name} must refuse while mesh is off"))
                .to_string();
            assert!(err.contains(".mesh on"), "{name}: {err}");
        }
        assert!(store.records().is_empty());
        assert!(!store.path().exists());
        assert!(!tmp.path.join("mesh").exists());
    }

    /// The observer tests drive the store's mutation API directly; no REPL command is
    /// involved.
    #[test]
    fn trust_identity_fires_granted_once_and_an_update_fires_nothing() {
        let fx = Fixture::new("trust-hook-identity");
        let sink = fx.observed();
        let identity = fake_hash(0xaa);

        assert_eq!(
            fx.trust_identity(&identity, t_epoch(3_000)),
            TrustChange::Added
        );

        let envs = one_fire(&sink, HookEvent::MeshTrustGranted);
        assert_eq!(env_value(&envs, "COYOTE_MESH_TRUST_TIER"), Some("identity"));
        assert_eq!(
            env_value(&envs, "COYOTE_MESH_PEER_IDENTITY"),
            Some(identity.as_str())
        );
        assert_eq!(env_value(&envs, "COYOTE_MESH_PEER_DESTINATION"), None);

        assert_eq!(
            fx.trust_identity(&identity, t_epoch(4_000)),
            TrustChange::Updated
        );
        assert!(sink.drain().is_empty(), "an update grants nothing new");
    }

    /// `trust_destination` leaves a binding-only identity record behind, so the later
    /// `trust_identity` reads as an update to the caller while being the actual grant.
    #[test]
    fn trust_identity_over_a_binding_only_record_fires_granted_and_untrust_revokes_both() {
        let fx = Fixture::new("trust-hook-identity-upgrade");
        let peer = announced("alpha");
        fx.announce(&peer, t_epoch(2_000));
        fx.trust_destination(&peer, t_epoch(3_000));
        let sink = fx.observed();

        assert_eq!(
            fx.trust_identity(&peer.identity_hash, t_epoch(4_000)),
            TrustChange::Updated
        );

        let envs = one_fire(&sink, HookEvent::MeshTrustGranted);
        assert_eq!(env_value(&envs, "COYOTE_MESH_TRUST_TIER"), Some("identity"));
        assert_eq!(
            env_value(&envs, "COYOTE_MESH_PEER_IDENTITY"),
            Some(peer.identity_hash.as_str())
        );
        assert_eq!(env_value(&envs, "COYOTE_MESH_PEER_DESTINATION"), None);

        fx.store
            .untrust_identity(&fx.mesh, &peer.identity_hash, false)
            .unwrap();

        let fired = sink.drain();
        let tiers: Vec<(HookEvent, Option<&str>, Option<&str>)> = fired
            .iter()
            .map(|(event, envs)| {
                (
                    *event,
                    env_value(envs, "COYOTE_MESH_TRUST_TIER"),
                    env_value(envs, "COYOTE_MESH_PEER_DESTINATION"),
                )
            })
            .collect();
        assert_eq!(
            tiers,
            [
                (HookEvent::MeshTrustRevoked, Some("identity"), None),
                (
                    HookEvent::MeshTrustRevoked,
                    Some("destination"),
                    Some(peer.destination_hash.as_str())
                ),
            ],
            "one revocation for the grant and one for the bound record"
        );
    }

    /// A binding-only identity record holds no grant, but the destination record bound
    /// to it is taken back all the same and fires its revocation; the identity record
    /// stays, granting nothing. A second revoke has nothing left to take: it is refused,
    /// writes nothing and fires nothing.
    #[test]
    fn untrusting_a_binding_only_identity_takes_its_instance_and_keeps_it_known() {
        let fx = Fixture::new("trust-hook-identity-binding-only");
        let peer = announced("alpha");
        fx.announce(&peer, t_epoch(2_000));
        fx.trust_destination(&peer, t_epoch(3_000));
        let sink = fx.observed();

        assert_eq!(
            fx.store
                .untrust_identity(&fx.mesh, &peer.identity_hash, false)
                .unwrap(),
            RevokedUser {
                was_granting: false,
                removed: vec![peer.destination_hash.clone()],
            }
        );
        let envs = one_fire(&sink, HookEvent::MeshTrustRevoked);
        assert_eq!(
            env_value(&envs, "COYOTE_MESH_TRUST_TIER"),
            Some("destination"),
            "the bound record's revocation fired; the binding-only record held no grant"
        );
        assert_eq!(
            fx.store
                .authorize(&peer.identity_hash, &peer.destination_hash),
            verdict(Decision::Refuse, Rule::DefaultClosed)
        );
        assert_eq!(
            fx.store.identity_standing(&peer.identity_hash),
            IdentityStanding::Trusted {
                all_destinations: false
            },
            "the identity record stays, granting nothing"
        );

        let before = fx.file_bytes();
        let err = fx
            .store
            .untrust_identity(&fx.mesh, &peer.identity_hash, false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("is known but not trusted already"), "{err}");
        assert_eq!(fx.file_bytes(), before, "a refusal writes nothing");
        assert!(sink.drain().is_empty());
    }

    #[test]
    fn trust_destination_fires_granted_with_both_hashes() {
        let fx = Fixture::new("trust-hook-destination");
        let sink = fx.observed();
        let peer = announced("alpha");
        fx.announce(&peer, t_epoch(2_000));

        assert_eq!(
            fx.trust_destination(&peer, t_epoch(3_000)),
            TrustChange::Added
        );

        let envs = one_fire(&sink, HookEvent::MeshTrustGranted);
        assert_eq!(
            env_value(&envs, "COYOTE_MESH_TRUST_TIER"),
            Some("destination")
        );
        assert_eq!(
            env_value(&envs, "COYOTE_MESH_PEER_IDENTITY"),
            Some(peer.identity_hash.as_str())
        );
        assert_eq!(
            env_value(&envs, "COYOTE_MESH_PEER_DESTINATION"),
            Some(peer.destination_hash.as_str())
        );
    }

    #[test]
    fn identity_revokes_and_self_rotation_tell_their_events_in_order() {
        let (identity, first, second) = (fake_hash(0x11), fake_hash(0x22), fake_hash(0x33));
        let removed = vec![first.clone(), second.clone()];
        let revoked = |tier, destination: Option<&String>, reason| {
            Told::Revoked(TrustRevoked {
                tier,
                identity_hash: Some(identity.clone()),
                destination_hash: destination.cloned(),
                reason,
            })
        };
        let untrust = |was_granting| TrustMutation::UntrustIdentity {
            identity: identity.clone(),
            was_granting,
            removed: removed.clone(),
        };
        let forget = |was_granting| TrustMutation::ForgetIdentity {
            identity: identity.clone(),
            was_granting,
            removed: removed.clone(),
        };
        let block = |was_granting| TrustMutation::BlockIdentity {
            identity: identity.clone(),
            was_granting,
            removed: removed.clone(),
        };
        let revoking: [(&dyn Fn(bool) -> TrustMutation, RevokeReason); 3] = [
            (&untrust, RevokeReason::Untrust),
            (&forget, RevokeReason::Untrust),
            (&block, RevokeReason::Block),
        ];
        for (mutation, reason) in revoking {
            let destinations = || {
                vec![
                    revoked(Tier::Destination, Some(&first), reason),
                    revoked(Tier::Destination, Some(&second), reason),
                ]
            };
            let mut granting = vec![revoked(Tier::Identity, None, reason)];
            granting.extend(destinations());
            assert_eq!(told(mutation(true)), granting, "{}", mutation(true));
            assert_eq!(told(mutation(false)), destinations(), "{}", mutation(false));
        }

        let (old, new) = (fake_hash(0x44), fake_hash(0x55));
        let rotate = |retired, granted| {
            told(TrustMutation::RotateSelf {
                old: old.clone(),
                new: new.clone(),
                retired,
                granted,
            })
        };
        let retire = Told::Revoked(TrustRevoked {
            tier: Tier::Identity,
            identity_hash: Some(old.clone()),
            destination_hash: None,
            reason: RevokeReason::Untrust,
        });
        let grant = Told::Granted(TrustGranted {
            tier: Tier::Identity,
            identity_hash: new.clone(),
            destination_hash: None,
        });
        assert_eq!(rotate(true, true), vec![retire.clone(), grant.clone()]);
        assert_eq!(rotate(true, false), vec![retire]);
        assert_eq!(rotate(false, true), vec![grant]);
        assert_eq!(rotate(false, false), Vec::new());
    }

    #[derive(Debug, Clone, PartialEq)]
    enum Told {
        Granted(TrustGranted),
        Revoked(TrustRevoked),
    }

    #[derive(Default)]
    struct RecordingTrustObserver(Mutex<Vec<Told>>);

    impl TrustObserver for RecordingTrustObserver {
        fn granted(&self, event: TrustGranted) {
            self.0.lock().push(Told::Granted(event));
        }

        fn revoked(&self, event: TrustRevoked) {
            self.0.lock().push(Told::Revoked(event));
        }
    }

    fn told(mutation: TrustMutation) -> Vec<Told> {
        let observer = RecordingTrustObserver::default();
        mutation.notify(&observer);
        observer.0.into_inner()
    }

    #[test]
    fn untrust_identity_fires_revoked_for_the_identity_and_each_bound_record() {
        let fx = Fixture::new("trust-hook-untrust-identity");
        let identity = PrivateIdentity::new_from_rand(OsRng);
        let first = announced_as(identity.clone(), "alpha");
        let second = announced_as(identity, "beta");
        assert_eq!(first.identity_hash, second.identity_hash);
        fx.announce(&first, t_epoch(2_000));
        fx.announce(&second, t_epoch(2_000));
        fx.trust_identity(&first.identity_hash, t_epoch(3_000));
        fx.trust_destination(&first, t_epoch(3_000));
        fx.trust_destination(&second, t_epoch(3_000));
        let sink = fx.observed();

        let revoked = fx
            .store
            .untrust_identity(&fx.mesh, &first.identity_hash, false)
            .unwrap();

        assert_eq!(revoked.removed.len(), 2);
        let fired = sink.drain();
        assert_eq!(fired.len(), 3, "{fired:?}");
        for (event, envs) in &fired {
            assert_eq!(*event, HookEvent::MeshTrustRevoked);
            assert_eq!(env_value(envs, "COYOTE_MESH_TRUST_REASON"), Some("untrust"));
            assert_eq!(
                env_value(envs, "COYOTE_MESH_PEER_IDENTITY"),
                Some(first.identity_hash.as_str())
            );
        }
        assert_eq!(
            env_value(&fired[0].1, "COYOTE_MESH_TRUST_TIER"),
            Some("identity")
        );
        assert_eq!(env_value(&fired[0].1, "COYOTE_MESH_PEER_DESTINATION"), None);
        let mut revoked_destinations: Vec<&str> = fired[1..]
            .iter()
            .filter_map(|(_, envs)| env_value(envs, "COYOTE_MESH_PEER_DESTINATION"))
            .collect();
        revoked_destinations.sort_unstable();
        let mut bound = vec![
            first.destination_hash.as_str(),
            second.destination_hash.as_str(),
        ];
        bound.sort_unstable();
        assert_eq!(revoked_destinations, bound);
        for peer in [&first, &second] {
            assert_eq!(
                fx.store
                    .authorize(&peer.identity_hash, &peer.destination_hash),
                verdict(Decision::Refuse, Rule::DefaultClosed),
                "the bound records go with the grant"
            );
        }
    }

    #[test]
    fn block_identity_fires_revoked_only_for_an_identity_on_the_list() {
        let fx = Fixture::new("trust-hook-block");
        let listed = fake_hash(0xaa);
        fx.trust_identity(&listed, t_epoch(3_000));
        let sink = fx.observed();

        fx.store
            .block_identity(&fx.mesh, &listed, Some("spam".to_string()), t_epoch(4_000))
            .unwrap();

        let envs = one_fire(&sink, HookEvent::MeshTrustRevoked);
        assert_eq!(env_value(&envs, "COYOTE_MESH_TRUST_TIER"), Some("identity"));
        assert_eq!(env_value(&envs, "COYOTE_MESH_TRUST_REASON"), Some("block"));
        assert_eq!(
            env_value(&envs, "COYOTE_MESH_PEER_IDENTITY"),
            Some(listed.as_str())
        );

        let stranger = fake_hash(0xbb);
        fx.store
            .block_identity(&fx.mesh, &stranger, None, t_epoch(4_000))
            .unwrap();

        assert!(fx.store.is_blocked_identity(&stranger));
        assert!(
            sink.drain().is_empty(),
            "blocking an identity the list never trusted revokes nothing"
        );
    }

    #[test]
    fn prune_fires_revoked_per_stale_destination_and_a_dry_run_fires_nothing() {
        let fx = Fixture::new("trust-hook-prune");
        let stale = [announced("alpha"), announced("beta")];
        for peer in &stale {
            fx.announce(peer, t_epoch(1_000));
            fx.trust_destination(peer, t_epoch(1_000));
        }
        let sink = fx.observed();
        let now = t_epoch(1_000 + 3_600);
        let horizon = Duration::from_secs(3_600);

        let dry = fx
            .store
            .prune_destinations(&fx.mesh, horizon, now, true)
            .unwrap();
        assert_eq!(dry.len(), 2);
        assert!(sink.drain().is_empty(), "a dry run revokes nothing");

        let removed = fx
            .store
            .prune_destinations(&fx.mesh, horizon, now, false)
            .unwrap();
        assert_eq!(removed.len(), 2);

        let fired = sink.drain();
        assert_eq!(fired.len(), 2, "{fired:?}");
        for (event, envs) in &fired {
            assert_eq!(*event, HookEvent::MeshTrustRevoked);
            assert_eq!(
                env_value(envs, "COYOTE_MESH_TRUST_TIER"),
                Some("destination")
            );
            assert_eq!(env_value(envs, "COYOTE_MESH_TRUST_REASON"), Some("prune"));
            let destination = env_value(envs, "COYOTE_MESH_PEER_DESTINATION").unwrap();
            let peer = stale
                .iter()
                .find(|peer| peer.destination_hash == destination)
                .unwrap();
            assert_eq!(
                env_value(envs, "COYOTE_MESH_PEER_IDENTITY"),
                Some(peer.identity_hash.as_str())
            );
        }
    }

    #[test]
    fn a_record_less_deny_undeny_and_unblock_fire_nothing() {
        let fx = Fixture::new("trust-hook-overlays");
        let sink = fx.observed();
        let destination = fake_hash(0xcc);
        let identity = fake_hash(0xdd);

        fx.store
            .deny_destination(
                &fx.mesh,
                &destination,
                Some("noisy".to_string()),
                t_epoch(3_000),
                false,
            )
            .unwrap();
        fx.store
            .undeny_destination(&fx.mesh, &destination, false)
            .unwrap();
        fx.store
            .block_identity(&fx.mesh, &identity, None, t_epoch(3_000))
            .unwrap();
        fx.store
            .unblock_identity(&fx.mesh, &identity, false)
            .unwrap();

        assert!(sink.drain().is_empty());
    }

    #[test]
    fn untrust_destination_fires_one_revoked_for_the_destination_tier() {
        let fx = Fixture::new("trust-hook-untrust-destination");
        let peer = announced("alpha");
        fx.announce(&peer, t_epoch(2_000));
        fx.trust_destination(&peer, t_epoch(3_000));
        let sink = fx.observed();

        fx.store
            .untrust_destination(&fx.mesh, &peer.destination_hash, false)
            .unwrap();

        let envs = one_fire(&sink, HookEvent::MeshTrustRevoked);
        assert_eq!(
            env_value(&envs, "COYOTE_MESH_TRUST_TIER"),
            Some("destination")
        );
        assert_eq!(
            env_value(&envs, "COYOTE_MESH_TRUST_REASON"),
            Some("untrust")
        );
        assert_eq!(
            env_value(&envs, "COYOTE_MESH_PEER_DESTINATION"),
            Some(peer.destination_hash.as_str())
        );
        assert_eq!(
            env_value(&envs, "COYOTE_MESH_PEER_IDENTITY"),
            Some(peer.identity_hash.as_str())
        );
    }

    #[test]
    fn untrust_destination_under_a_trusted_all_identity_refuses_dry_or_not_and_writes_nothing() {
        let fx = Fixture::new("trust-untrust-refuse-dry-run");
        let peer = announced("alpha");
        let sibling = fake_hash(0xcc);
        fx.announce(&peer, t_epoch(2_000));
        fx.trust_identity(&peer.identity_hash, t_epoch(2_000));
        let sink = fx.observed();
        let before = fx.file_bytes();
        let expected = format!(
            "{} / {} belongs to {}, whom you trust for every session, so revoking this session alone would change nothing. To refuse just this session, run .mesh access block session {}. To take back the trust in the user and every session of theirs, run .mesh access revoke user {}.",
            short(&peer.identity_hash),
            short(&peer.destination_hash),
            short(&peer.identity_hash),
            peer.destination_hash,
            peer.identity_hash
        );

        for dry_run in [true, false] {
            let err = fx
                .store
                .untrust_destination(&fx.mesh, &peer.destination_hash, dry_run)
                .unwrap_err()
                .to_string();
            assert_eq!(err, expected, "dry_run {dry_run}");
            assert_eq!(fx.file_bytes(), before);
            assert!(fx.store.denied().is_empty());
            assert_eq!(
                fx.store
                    .authorize(&peer.identity_hash, &peer.destination_hash),
                verdict(Decision::Allow, Rule::IdentityTrusted)
            );
            assert!(sink.drain().is_empty(), "a refusal fires nothing");
        }

        let outcome = fx
            .store
            .deny_destination(
                &fx.mesh,
                &peer.destination_hash,
                None,
                t_epoch(3_000),
                false,
            )
            .unwrap();

        assert_eq!(
            outcome,
            DenyOutcome {
                identity: Some(peer.identity_hash.clone()),
                record_removed: false,
                already_denied: false,
            }
        );
        assert_eq!(fx.store.denied().len(), 1);
        assert_eq!(fx.store.denied()[0].hash, peer.destination_hash);
        assert_eq!(
            fx.store
                .authorize(&peer.identity_hash, &peer.destination_hash),
            verdict(Decision::Refuse, Rule::DestinationDenied)
        );
        assert_eq!(
            fx.store.authorize(&peer.identity_hash, &sibling),
            verdict(Decision::Allow, Rule::IdentityTrusted)
        );
        assert!(
            sink.drain().is_empty(),
            "a deny with no record to remove revokes nothing"
        );
        let after = fx.file_bytes();

        let outcome = fx
            .store
            .deny_destination(
                &fx.mesh,
                &peer.destination_hash,
                None,
                t_epoch(4_000),
                false,
            )
            .unwrap();

        assert_eq!(
            outcome,
            DenyOutcome {
                identity: Some(peer.identity_hash.clone()),
                record_removed: false,
                already_denied: true,
            }
        );
        assert_eq!(fx.file_bytes(), after, "a second deny rewrites nothing");
    }

    #[test]
    fn deny_destination_of_a_bound_record_under_a_trusted_all_identity_takes_the_record_and_fires_block()
     {
        let fx = Fixture::new("trust-untrust-refuse-bound");
        let peer = announced("alpha");
        fx.announce(&peer, t_epoch(2_000));
        fx.trust_identity(&peer.identity_hash, t_epoch(3_000));
        fx.store
            .trust_destination(
                &fx.mesh,
                &peer.destination_hash,
                TrustOptions {
                    label: Some("Bob".to_string()),
                    note: None,
                },
                t_epoch(3_000),
            )
            .unwrap();
        let sink = fx.observed();
        let before = fx.file_bytes();

        let dry = fx
            .store
            .deny_destination(&fx.mesh, &peer.destination_hash, None, t_epoch(4_000), true)
            .unwrap();
        assert_eq!(
            dry,
            DenyOutcome {
                identity: Some(peer.identity_hash.clone()),
                record_removed: true,
                already_denied: false,
            }
        );
        assert_eq!(fx.file_bytes(), before, "a dry run writes nothing");
        assert_eq!(
            record(&fx.store, &peer.destination_hash).label.as_deref(),
            Some("Bob")
        );
        assert!(sink.drain().is_empty());

        let outcome = fx
            .store
            .deny_destination(
                &fx.mesh,
                &peer.destination_hash,
                None,
                t_epoch(4_000),
                false,
            )
            .unwrap();

        assert_eq!(outcome, dry);
        let listed = record(&fx.store, &peer.destination_hash);
        assert_eq!(listed.tier, Tier::Destination);
        assert!(listed.denied);
        assert_eq!(listed.identity, None, "the record went with the deny");
        assert_eq!(listed.label, None);
        assert!(
            !fx.store
                .is_trusted_destination(&peer.identity_hash, &peer.destination_hash)
        );
        assert_eq!(
            fx.store
                .authorize(&peer.identity_hash, &peer.destination_hash),
            verdict(Decision::Refuse, Rule::DestinationDenied)
        );
        assert_eq!(fx.store.denied().len(), 1);
        assert_eq!(fx.store.denied()[0].hash, peer.destination_hash);
        let envs = one_fire(&sink, HookEvent::MeshTrustRevoked);
        assert_eq!(
            env_value(&envs, "COYOTE_MESH_TRUST_TIER"),
            Some("destination")
        );
        assert_eq!(env_value(&envs, "COYOTE_MESH_TRUST_REASON"), Some("block"));
        assert_eq!(
            env_value(&envs, "COYOTE_MESH_PEER_IDENTITY"),
            Some(peer.identity_hash.as_str())
        );
        assert_eq!(fx.reopen().records(), fx.store.records());
    }

    #[test]
    fn untrust_destination_ignores_a_peer_row_whose_identity_column_does_not_derive_the_destination()
     {
        let fx = Fixture::new("trust-untrust-tampered-row");
        let peer = announced("alpha");
        let impostor = announced("beta");
        fx.announce(&impostor, t_epoch(2_000));
        fx.trust_identity(&impostor.identity_hash, t_epoch(2_000));
        fx.mesh.0.observe(
            PeerSighting {
                identity_hash: impostor.identity_hash.clone(),
                ..sighting(&peer)
            },
            t_epoch(2_000),
        );
        let before = fx.file_bytes();

        let err = fx
            .store
            .untrust_destination(&fx.mesh, &peer.destination_hash, false)
            .unwrap_err()
            .to_string();

        assert!(
            err.contains(
                "is not trusted, so there is nothing to revoke; .mesh access block session"
            ),
            "{err}"
        );
        assert_eq!(fx.file_bytes(), before);
        assert!(fx.store.denied().is_empty());
        let denied = fx
            .store
            .deny_destination(&fx.mesh, &peer.destination_hash, None, t_epoch(3_000), true)
            .unwrap();
        assert_eq!(
            denied.identity, None,
            "a row whose identity column does not derive the destination proves nothing"
        );
    }

    #[test]
    fn deny_destination_of_a_peer_table_only_instance_writes_the_deny_alone() {
        let fx = Fixture::new("trust-untrust-refuse-peer-table-only");
        let peer = announced("alpha");
        fx.announce(&peer, t_epoch(2_000));
        fx.trust_identity(&peer.identity_hash, t_epoch(3_000));
        let sink = fx.observed();
        let before = fx.file_bytes();

        let err = fx
            .store
            .untrust_destination(&fx.mesh, &peer.destination_hash, false)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("whom you trust for every session"),
            "the peer table binds the instance to the trusted identity: {err}"
        );
        assert_eq!(fx.file_bytes(), before);

        let outcome = fx
            .store
            .deny_destination(
                &fx.mesh,
                &peer.destination_hash,
                None,
                t_epoch(4_000),
                false,
            )
            .unwrap();

        assert_eq!(
            outcome,
            DenyOutcome {
                identity: Some(peer.identity_hash.clone()),
                record_removed: false,
                already_denied: false,
            }
        );
        let listed = record(&fx.store, &peer.destination_hash);
        assert_eq!(listed.tier, Tier::Destination);
        assert_eq!(listed.identity, None, "no record is written under the deny");
        assert_eq!(listed.label, None);
        assert!(listed.denied);
        assert!(!listed.session);
        assert_eq!(listed.added_at, t_epoch(4_000));
        assert_eq!(fx.store.denied().len(), 1);
        assert_eq!(fx.store.denied()[0].hash, peer.destination_hash);
        assert_eq!(
            fx.store
                .authorize(&peer.identity_hash, &peer.destination_hash),
            verdict(Decision::Refuse, Rule::DestinationDenied)
        );
        assert!(
            sink.drain().is_empty(),
            "a deny that removes no record fires nothing"
        );
        assert_eq!(fx.reopen().records(), fx.store.records());
    }

    /// A repeat deny with a note goes through and replaces the note, keeping the stamp
    /// of the deny that wrote the row and firing nothing; a repeat without one writes
    /// nothing.
    #[test]
    fn deny_destination_of_a_denied_hash_rewrites_only_a_note() {
        let fx = Fixture::new("trust-deny-twice-note");
        let dest = fake_hash(0x0d);
        let sink = fx.observed();
        fx.store
            .deny_destination(
                &fx.mesh,
                &dest,
                Some("first".to_string()),
                t_epoch(3_000),
                false,
            )
            .unwrap();
        assert_eq!(fx.store.denied()[0].note.as_deref(), Some("first"));

        let outcome = fx
            .store
            .deny_destination(
                &fx.mesh,
                &dest,
                Some("second".to_string()),
                t_epoch(4_000),
                false,
            )
            .unwrap();

        assert_eq!(
            outcome,
            DenyOutcome {
                identity: None,
                record_removed: false,
                already_denied: true,
            }
        );
        let rows = fx.store.denied();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].hash, dest);
        assert_eq!(rows[0].note.as_deref(), Some("second"));
        assert_eq!(rows[0].added_at, t_epoch(3_000), "the deny keeps its stamp");
        assert!(sink.drain().is_empty(), "a note upsert fires nothing");
        let after = fx.file_bytes();

        let outcome = fx
            .store
            .deny_destination(&fx.mesh, &dest, None, t_epoch(5_000), false)
            .unwrap();

        assert!(outcome.already_denied);
        assert_eq!(fx.store.denied(), rows);
        assert_eq!(
            fx.file_bytes(),
            after,
            "a repeat without a note writes nothing"
        );
        assert_eq!(fx.reopen().denied(), rows);
    }

    /// A denied record under an identity can only come from a file written before
    /// `deny_destination` took the record with the deny; `untrust_identity` takes every
    /// other bound record but leaves that one with its deny: it grants nothing, and it is
    /// what ties the block to the identity for `forget_identity`.
    #[test]
    fn untrust_identity_leaves_a_blocked_bound_record_and_its_deny_standing() {
        let fx = Fixture::new("trust-untrust-identity-sweeps-denies");
        let peer = announced("alpha");
        fx.announce(&peer, t_epoch(2_000));
        fx.trust_identity(&peer.identity_hash, t_epoch(2_000));
        fx.trust_destination(&peer, t_epoch(2_000));
        fx.store
            .seed_deny(&fx.mesh, &peer.destination_hash, t_epoch(3_000))
            .unwrap();
        assert!(record(&fx.store, &peer.destination_hash).denied);
        assert_eq!(fx.store.denied().len(), 1);

        let revoked = fx
            .store
            .untrust_identity(&fx.mesh, &peer.identity_hash, false)
            .unwrap();

        assert!(
            revoked.was_granting && revoked.removed.is_empty(),
            "{revoked:?}"
        );
        assert_eq!(fx.store.denied().len(), 1);
        let listed = record(&fx.store, &peer.destination_hash);
        assert!(listed.denied, "the deny stays");
        assert_eq!(
            listed.identity.as_deref(),
            Some(peer.identity_hash.as_str()),
            "the blocked record stays bound to its identity"
        );
        assert_eq!(
            fx.store
                .authorize(&peer.identity_hash, &peer.destination_hash),
            verdict(Decision::Refuse, Rule::DestinationDenied)
        );
        assert_eq!(
            fx.store.identity_standing(&peer.identity_hash),
            IdentityStanding::Trusted {
                all_destinations: false
            },
            "the identity stays known, granting nothing"
        );
        assert_eq!(fx.reopen().records(), fx.store.records());
        assert_eq!(fx.reopen().denied(), fx.store.denied());
    }

    /// `untrust_identity` takes the grant and the bound records and leaves every deny, the
    /// ones on instances it never held a record for included: a block is remembered.
    /// `forget_identity` sweeps them by the peer table's binding, so the identity is a
    /// stranger with nothing held against it.
    #[test]
    fn forget_identity_drops_the_deny_of_a_peer_table_only_instance_that_untrust_identity_leaves() {
        let fx = Fixture::new("trust-untrust-identity-sweeps-peer-table-deny");
        let identity = PrivateIdentity::new_from_rand(OsRng);
        let bound = announced_as(identity.clone(), "alpha");
        let heard = announced_as(identity, "beta");
        fx.announce(&bound, t_epoch(2_000));
        fx.announce(&heard, t_epoch(2_000));
        fx.trust_identity(&bound.identity_hash, t_epoch(2_000));
        fx.trust_destination(&bound, t_epoch(2_000));
        fx.store
            .deny_destination(
                &fx.mesh,
                &heard.destination_hash,
                None,
                t_epoch(3_000),
                false,
            )
            .unwrap();
        assert_eq!(fx.store.denied().len(), 1);

        let revoked = fx
            .store
            .untrust_identity(&fx.mesh, &bound.identity_hash, false)
            .unwrap();

        assert_eq!(revoked.removed, vec![bound.destination_hash.clone()]);
        assert_eq!(
            fx.store.denied().len(),
            1,
            "the deny on the instance the list held no record for stays"
        );
        let mut listed: Vec<String> = fx
            .store
            .records()
            .into_iter()
            .map(|record| record.hash)
            .collect();
        listed.sort();
        let mut expected = vec![bound.identity_hash.clone(), heard.destination_hash.clone()];
        expected.sort();
        assert_eq!(
            listed, expected,
            "the identity granting nothing and the deny row are listed"
        );
        assert_eq!(
            fx.store
                .authorize(&bound.identity_hash, &heard.destination_hash),
            verdict(Decision::Refuse, Rule::DestinationDenied)
        );

        let forgotten = fx
            .store
            .forget_identity(&fx.mesh, &bound.identity_hash, false)
            .unwrap();

        assert_eq!(
            forgotten,
            Forgotten {
                identity_record: true,
                instances: Vec::new(),
                denies: vec![heard.destination_hash.clone()],
                blocked: false,
                names: false,
            }
        );
        assert!(fx.store.denied().is_empty());
        assert_eq!(
            fx.store
                .authorize(&bound.identity_hash, &heard.destination_hash),
            verdict(Decision::Refuse, Rule::DefaultClosed)
        );
        assert_eq!(fx.reopen().denied(), fx.store.denied());
    }

    #[test]
    fn untrust_destination_dry_run_on_a_bound_record_writes_nothing() {
        let fx = Fixture::new("trust-untrust-forget-dry-run");
        let peer = announced("alpha");
        fx.announce(&peer, t_epoch(2_000));
        fx.trust_destination(&peer, t_epoch(2_000));
        let sink = fx.observed();
        let before = fx.file_bytes();

        let outcome = fx
            .store
            .untrust_destination(&fx.mesh, &peer.destination_hash, true)
            .unwrap();

        assert_eq!(
            outcome,
            UntrustOutcome {
                identity: peer.identity_hash.clone(),
                deny_stays: false,
            }
        );
        assert_eq!(fx.file_bytes(), before);
        assert_eq!(
            record(&fx.store, &peer.destination_hash).tier,
            Tier::Destination
        );
        assert!(
            fx.store
                .is_trusted_destination(&peer.identity_hash, &peer.destination_hash)
        );
        assert!(sink.drain().is_empty());
    }

    #[test]
    fn undeny_destination_lifts_the_deny_alone_and_refuses_a_second_time() {
        let fx = Fixture::new("trust-untrust-refuse-twice");
        let peer = announced("alpha");
        fx.announce(&peer, t_epoch(2_000));
        fx.trust_identity(&peer.identity_hash, t_epoch(2_000));
        fx.store
            .deny_destination(
                &fx.mesh,
                &peer.destination_hash,
                None,
                t_epoch(3_000),
                false,
            )
            .unwrap();
        let before = fx.file_bytes();
        assert!(before.is_some());
        let sink = fx.observed();

        let preview = fx
            .store
            .undeny_destination(&fx.mesh, &peer.destination_hash, true)
            .unwrap();
        assert_eq!(
            preview,
            ServedBy::IdentityGrant(peer.identity_hash.clone()),
            "the dry run reads the standing the lift leaves"
        );
        assert_eq!(fx.file_bytes(), before, "a dry run writes nothing");
        assert_eq!(fx.store.denied().len(), 1);

        let served_by = fx
            .store
            .undeny_destination(&fx.mesh, &peer.destination_hash, false)
            .unwrap();

        assert_eq!(served_by, preview);
        assert!(fx.store.denied().is_empty());
        assert_eq!(
            fx.store
                .authorize(&peer.identity_hash, &peer.destination_hash),
            verdict(Decision::Allow, Rule::IdentityTrusted),
            "the grant that covered the instance all along serves it again"
        );
        assert!(sink.drain().is_empty(), "lifting a deny grants nothing");
        let after = fx.file_bytes();
        for dry_run in [true, false] {
            let err = fx
                .store
                .undeny_destination(&fx.mesh, &peer.destination_hash, dry_run)
                .unwrap_err()
                .to_string();
            assert_eq!(
                err,
                format!(
                    "{} / {} is not blocked, so there is nothing to unblock; .mesh access block session {} blocks it, .mesh access trust session {} trusts it.",
                    short(&peer.identity_hash),
                    short(&peer.destination_hash),
                    peer.destination_hash,
                    peer.destination_hash
                )
            );
        }
        assert_eq!(fx.file_bytes(), after);
    }

    /// What `undeny_destination` says serves the instance agrees with `authorize` once the
    /// deny is gone: a record kept under a seeded deny serves on its own, a hash the list
    /// and the peer table never heard of resolves to no identity, an instance of a
    /// blocked identity is refused by that block whatever record it keeps, and an
    /// instance of a known identity granting nothing is served by nothing.
    #[test]
    fn undeny_destination_reads_the_standing_the_lift_leaves() {
        let fx = Fixture::new("trust-undeny-standing");
        let own = announced("alpha");
        fx.announce(&own, t_epoch(2_000));
        fx.trust_destination(&own, t_epoch(2_000));
        fx.store
            .seed_deny(&fx.mesh, &own.destination_hash, t_epoch(3_000))
            .unwrap();
        let stranger = fake_hash(0x5d);
        let stranger_identity = fake_hash(0x1d);
        fx.store
            .deny_destination(&fx.mesh, &stranger, None, t_epoch(3_000), false)
            .unwrap();
        let blocked = announced("beta");
        fx.announce(&blocked, t_epoch(2_000));
        fx.trust_destination(&blocked, t_epoch(2_000));
        fx.store
            .seed_deny(&fx.mesh, &blocked.destination_hash, t_epoch(3_000))
            .unwrap();
        fx.store
            .block_identity(&fx.mesh, &blocked.identity_hash, None, t_epoch(3_500))
            .unwrap();
        let bare = announced("gamma");
        fx.announce(&bare, t_epoch(2_000));
        fx.trust_destination(&bare, t_epoch(2_000));
        fx.store
            .untrust_destination(&fx.mesh, &bare.destination_hash, false)
            .unwrap();
        fx.store
            .deny_destination(
                &fx.mesh,
                &bare.destination_hash,
                None,
                t_epoch(3_000),
                false,
            )
            .unwrap();
        assert_eq!(
            fx.store.identity_standing(&bare.identity_hash),
            IdentityStanding::Trusted {
                all_destinations: false
            },
            "the binding-only entry stays while the record is untrusted"
        );

        for (destination, identity, served_by, rule) in [
            (
                &own.destination_hash,
                &own.identity_hash,
                ServedBy::OwnRecord,
                Rule::DestinationTrusted,
            ),
            (
                &stranger,
                &stranger_identity,
                ServedBy::Unresolved,
                Rule::DefaultClosed,
            ),
            (
                &blocked.destination_hash,
                &blocked.identity_hash,
                ServedBy::IdentityBlocked(blocked.identity_hash.clone()),
                Rule::IdentityBlocked,
            ),
            (
                &bare.destination_hash,
                &bare.identity_hash,
                ServedBy::Nothing,
                Rule::DefaultClosed,
            ),
        ] {
            assert_eq!(
                fx.store
                    .undeny_destination(&fx.mesh, destination, true)
                    .unwrap(),
                served_by,
                "{destination}"
            );
            assert_eq!(
                fx.store
                    .undeny_destination(&fx.mesh, destination, false)
                    .unwrap(),
                served_by,
                "{destination}"
            );
            assert_eq!(
                fx.store.authorize(identity, destination).rule,
                rule,
                "{destination}"
            );
        }

        // With the deny gone and no record left, both verbs on the blocked identity's
        // instance name the block as what stands in the way.
        let blocked_tail = format!(
            "its user {} is blocked: .mesh access unblock user {} first, then .mesh access trust session {} trusts it.",
            short(&blocked.identity_hash),
            blocked.identity_hash,
            blocked.destination_hash
        );
        let err = fx
            .store
            .undeny_destination(&fx.mesh, &blocked.destination_hash, true)
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            format!(
                "{} / {} is not blocked, so there is nothing to unblock; {blocked_tail}",
                short(&blocked.identity_hash),
                short(&blocked.destination_hash)
            )
        );
        let err = fx
            .store
            .untrust_destination(&fx.mesh, &blocked.destination_hash, true)
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            format!(
                "{} / {} is not trusted, so there is nothing to revoke; {blocked_tail}",
                short(&blocked.identity_hash),
                short(&blocked.destination_hash)
            )
        );
    }

    /// A denied record that still has its trust record comes from a file written before
    /// `deny_destination` took the record with the deny; denying it again finishes the job.
    #[test]
    fn deny_destination_of_a_legacy_denied_record_takes_the_record_and_rewrites() {
        let fx = Fixture::new("trust-untrust-refuse-backfill");
        let peer = announced("alpha");
        fx.announce(&peer, t_epoch(2_000));
        fx.trust_identity(&peer.identity_hash, t_epoch(3_000));
        fx.store
            .trust_destination(
                &fx.mesh,
                &peer.destination_hash,
                TrustOptions {
                    label: Some("Bob".to_string()),
                    note: None,
                },
                t_epoch(3_000),
            )
            .unwrap();
        fx.store
            .seed_deny(&fx.mesh, &peer.destination_hash, t_epoch(3_500))
            .unwrap();
        assert_eq!(
            record(&fx.store, &peer.destination_hash)
                .identity
                .as_deref(),
            Some(peer.identity_hash.as_str()),
            "the legacy row is listed bound"
        );
        let before = fx.file_bytes();

        let outcome = fx
            .store
            .deny_destination(
                &fx.mesh,
                &peer.destination_hash,
                None,
                t_epoch(4_000),
                false,
            )
            .unwrap();

        assert_eq!(
            outcome,
            DenyOutcome {
                identity: Some(peer.identity_hash.clone()),
                record_removed: true,
                already_denied: true,
            }
        );
        assert_ne!(fx.file_bytes(), before);
        let listed = record(&fx.store, &peer.destination_hash);
        assert!(listed.denied);
        assert_eq!(listed.identity, None, "the record went");
        assert_eq!(listed.label, None);
        assert_eq!(fx.store.denied().len(), 1);
        assert_eq!(
            fx.store.denied()[0].added_at,
            t_epoch(3_500),
            "the standing deny keeps its stamp"
        );
        assert_eq!(fx.reopen().records(), fx.store.records());
    }

    #[test]
    fn untrust_of_a_deny_only_row_names_the_block_not_a_missing_record() {
        let fx = Fixture::new("trust-untrust-deny-only");
        let unheard = fake_hash(0xcc);
        fx.store
            .deny_destination(&fx.mesh, &unheard, None, t_epoch(2_000), false)
            .unwrap();
        let heard = announced("alpha");
        fx.announce(&heard, t_epoch(2_000));
        fx.store
            .deny_destination(
                &fx.mesh,
                &heard.destination_hash,
                None,
                t_epoch(2_000),
                false,
            )
            .unwrap();
        let stranger = fake_hash(0xdd);
        let before = fx.file_bytes();

        for (destination, user) in [
            (&unheard, people::UNNAMED),
            (&heard.destination_hash, short(&heard.identity_hash)),
        ] {
            let err = fx
                .store
                .untrust_destination(&fx.mesh, destination, false)
                .unwrap_err()
                .to_string();
            assert_eq!(
                err,
                format!(
                    "{user} / {} is blocked and not trusted, so there is nothing to revoke; .mesh access unblock session {destination} lifts the block.",
                    short(destination)
                )
            );
        }
        let err = fx
            .store
            .untrust_destination(&fx.mesh, &stranger, false)
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            format!(
                "{} / {} is not trusted, so there is nothing to revoke; .mesh access block session {stranger} blocks it, .mesh access trust session {stranger} trusts it.",
                people::UNNAMED,
                short(&stranger)
            )
        );
        assert_eq!(fx.file_bytes(), before);
        assert_eq!(fx.store.denied().len(), 2);
    }

    /// The block took the identity's records, so the plain refusal's next verbs would
    /// both fail: the sentence names the unblock instead, and once that is followed the
    /// identity is a stranger the plain sentence covers.
    #[test]
    fn untrust_identity_of_a_blocked_identity_names_the_block_not_a_missing_record() {
        let fx = Fixture::new("trust-untrust-blocked-identity");
        let id = fake_hash(0xee);
        fx.store
            .block_identity(&fx.mesh, &id, None, t_epoch(2_000))
            .unwrap();
        let before = fx.file_bytes();

        for dry_run in [true, false] {
            let err = fx
                .store
                .untrust_identity(&fx.mesh, &id, dry_run)
                .unwrap_err()
                .to_string();
            assert_eq!(
                err,
                format!(
                    "{} is blocked and not trusted, so there is nothing to revoke; .mesh access unblock user {id} lifts the block.",
                    short(&id)
                ),
                "{dry_run}"
            );
        }
        assert_eq!(fx.file_bytes(), before);
        assert!(fx.store.is_blocked_identity(&id));

        fx.store.unblock_identity(&fx.mesh, &id, false).unwrap();
        assert!(!fx.store.is_blocked_identity(&id));
        let err = fx
            .store
            .untrust_identity(&fx.mesh, &id, false)
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            format!(
                "{} is not trusted, so there is nothing to revoke; .mesh access trust user {id} trusts every session of theirs, .mesh access block user {id} blocks them.",
                short(&id)
            )
        );
    }

    /// A denied record under a plain identity, as earlier releases could leave one.
    fn denied_record_under_a_plain_identity(fx: &Fixture) -> Announced {
        let peer = announced("alpha");
        fx.announce(&peer, t_epoch(2_000));
        fx.trust_destination(&peer, t_epoch(2_000));
        fx.store
            .seed_deny(&fx.mesh, &peer.destination_hash, t_epoch(2_500))
            .unwrap();
        assert!(record(&fx.store, &peer.destination_hash).denied);
        peer
    }

    /// The record goes, the deny stays (lifting it is `undeny_destination`'s business),
    /// and the outcome says so.
    #[test]
    fn untrust_of_a_denied_record_under_a_plain_identity_leaves_the_deny_standing() {
        let fx = Fixture::new("trust-untrust-denied-record-plain-identity");
        let peer = denied_record_under_a_plain_identity(&fx);
        let sink = fx.observed();

        let outcome = fx
            .store
            .untrust_destination(&fx.mesh, &peer.destination_hash, false)
            .unwrap();

        assert_eq!(
            outcome,
            UntrustOutcome {
                identity: peer.identity_hash.clone(),
                deny_stays: true,
            }
        );
        let listed = record(&fx.store, &peer.destination_hash);
        assert!(listed.denied);
        assert_eq!(
            listed.identity, None,
            "the record is gone, the deny row stays"
        );
        assert_eq!(fx.store.denied().len(), 1);
        assert_eq!(
            fx.store
                .authorize(&peer.identity_hash, &peer.destination_hash),
            verdict(Decision::Refuse, Rule::DestinationDenied)
        );
        let envs = one_fire(&sink, HookEvent::MeshTrustRevoked);
        assert_eq!(
            env_value(&envs, "COYOTE_MESH_TRUST_TIER"),
            Some("destination")
        );
        assert_eq!(
            env_value(&envs, "COYOTE_MESH_PEER_DESTINATION"),
            Some(peer.destination_hash.as_str())
        );
        assert_eq!(fx.reopen().records(), fx.store.records());
    }

    #[test]
    fn untrust_dry_run_of_a_denied_record_under_a_plain_identity_writes_nothing() {
        let fx = Fixture::new("trust-untrust-denied-record-plain-identity-dry-run");
        let peer = denied_record_under_a_plain_identity(&fx);
        let sink = fx.observed();
        let before = fx.file_bytes();

        let outcome = fx
            .store
            .untrust_destination(&fx.mesh, &peer.destination_hash, true)
            .unwrap();

        assert_eq!(
            outcome,
            UntrustOutcome {
                identity: peer.identity_hash.clone(),
                deny_stays: true,
            }
        );
        assert_eq!(fx.file_bytes(), before);
        assert_eq!(
            record(&fx.store, &peer.destination_hash)
                .identity
                .as_deref(),
            Some(peer.identity_hash.as_str())
        );
        assert_eq!(fx.store.denied().len(), 1);
        assert!(sink.drain().is_empty());
    }

    #[test]
    fn prune_never_prunes_a_refused_instance() {
        let fx = Fixture::new("trust-prune-refused");
        let refused = announced("alpha");
        let sibling = announced("beta");
        fx.announce(&refused, t_epoch(1_000));
        fx.announce(&sibling, t_epoch(1_000));
        fx.trust_identity(&refused.identity_hash, t_epoch(1_000));
        fx.trust_destination(&sibling, t_epoch(1_000));
        fx.store
            .deny_destination(
                &fx.mesh,
                &refused.destination_hash,
                None,
                t_epoch(1_500),
                false,
            )
            .unwrap();
        assert!(record(&fx.store, &refused.destination_hash).denied);
        let sink = fx.observed();
        let now = t_epoch(1_000 + 3_600);
        let horizon = Duration::from_secs(3_600);

        let dry = fx
            .store
            .prune_destinations(&fx.mesh, horizon, now, true)
            .unwrap();
        assert_eq!(dry, vec![sibling.destination_hash.clone()]);

        let pruned = fx
            .store
            .prune_destinations(&fx.mesh, horizon, now, false)
            .unwrap();
        assert_eq!(pruned, vec![sibling.destination_hash.clone()]);
        assert!(record(&fx.store, &refused.destination_hash).denied);
        assert_eq!(fx.store.denied().len(), 1);
        assert!(
            !fx.store
                .records()
                .iter()
                .any(|record| record.hash == sibling.destination_hash)
        );
        let fired = sink.drain();
        assert_eq!(fired.len(), 1, "{fired:?}");
        assert_eq!(
            env_value(&fired[0].1, "COYOTE_MESH_PEER_DESTINATION"),
            Some(sibling.destination_hash.as_str())
        );
    }

    /// The block-then-lift cycle on a trusted-all identity's instance speaks to hooks
    /// exactly where a record moves: the block takes the record (one `revoked`, reason
    /// `block`), a second block changes nothing, and the lift writes a fresh record (one
    /// `granted`). Untrusting the identity afterwards speaks for the grant alone.
    #[test]
    fn block_lift_and_block_again_fire_one_revoke_and_one_grant() {
        let fx = Fixture::new("trust-usage-probe-refuse-lift-silent");
        let peer = announced("alpha");
        fx.announce(&peer, t_epoch(2_000));
        fx.trust_identity(&peer.identity_hash, t_epoch(2_000));
        fx.store
            .trust_destination(
                &fx.mesh,
                &peer.destination_hash,
                TrustOptions {
                    label: Some("Bob".to_string()),
                    note: None,
                },
                t_epoch(2_000),
            )
            .unwrap();
        let sink = fx.observed();

        fx.store
            .deny_destination(
                &fx.mesh,
                &peer.destination_hash,
                None,
                t_epoch(3_000),
                false,
            )
            .unwrap();
        let envs = one_fire(&sink, HookEvent::MeshTrustRevoked);
        assert_eq!(env_value(&envs, "COYOTE_MESH_TRUST_REASON"), Some("block"));
        assert_eq!(
            env_value(&envs, "COYOTE_MESH_PEER_DESTINATION"),
            Some(peer.destination_hash.as_str())
        );

        fx.store
            .deny_destination(
                &fx.mesh,
                &peer.destination_hash,
                None,
                t_epoch(3_500),
                false,
            )
            .unwrap();
        assert!(sink.drain().is_empty(), "a second block is a no-op");

        let lifted = fx
            .store
            .trust_destination(
                &fx.mesh,
                &peer.destination_hash,
                TrustOptions::default(),
                t_epoch(4_000),
            )
            .unwrap();
        assert_eq!(lifted.change, TrustChange::Added);
        assert!(lifted.deny_lifted);
        assert_eq!(
            record(&fx.store, &peer.destination_hash).label.as_deref(),
            Some("Bob"),
            "the session's name outlives the record the block took"
        );
        let envs = one_fire(&sink, HookEvent::MeshTrustGranted);
        assert_eq!(
            env_value(&envs, "COYOTE_MESH_PEER_DESTINATION"),
            Some(peer.destination_hash.as_str())
        );

        let revoked = fx
            .store
            .untrust_identity(&fx.mesh, &peer.identity_hash, false)
            .unwrap();
        assert_eq!(revoked.removed, vec![peer.destination_hash.clone()]);
        let tiers: Vec<Option<String>> = sink
            .drain()
            .iter()
            .map(|(event, envs)| {
                assert_eq!(*event, HookEvent::MeshTrustRevoked);
                env_value(envs, "COYOTE_MESH_TRUST_TIER").map(str::to_string)
            })
            .collect();
        assert_eq!(
            tiers,
            [
                Some("identity".to_string()),
                Some("destination".to_string())
            ]
        );
    }

    /// Lifting a deny that has no record under it (a seeded overlay; a refusal always
    /// writes a record) is a fresh grant and fires `granted` with both hashes, so the two
    /// shapes of lift differ only in whether a hook speaks.
    #[test]
    fn lifting_a_record_less_deny_is_a_grant_that_fires_granted() {
        let fx = Fixture::new("trust-usage-probe-lift-orphan-grants");
        let peer = announced("alpha");
        fx.announce(&peer, t_epoch(2_000));
        fx.trust_identity(&peer.identity_hash, t_epoch(2_000));
        fx.store
            .deny_destination(
                &fx.mesh,
                &peer.destination_hash,
                None,
                t_epoch(3_000),
                false,
            )
            .unwrap();
        assert!(
            !fx.store
                .records()
                .iter()
                .any(|record| record.hash == peer.destination_hash && !record.denied),
            "no trusted record sits under the deny"
        );
        let sink = fx.observed();

        let lifted = fx
            .store
            .trust_destination(
                &fx.mesh,
                &peer.destination_hash,
                TrustOptions::default(),
                t_epoch(4_000),
            )
            .unwrap();

        assert_eq!(lifted.change, TrustChange::Added);
        assert!(lifted.deny_lifted);
        let envs = one_fire(&sink, HookEvent::MeshTrustGranted);
        assert_eq!(
            env_value(&envs, "COYOTE_MESH_PEER_DESTINATION"),
            Some(peer.destination_hash.as_str())
        );
        assert_eq!(
            env_value(&envs, "COYOTE_MESH_PEER_IDENTITY"),
            Some(peer.identity_hash.as_str())
        );
    }

    /// A block of a peer-table-only instance writes the deny and no record. A second
    /// block is a no-op that rewrites nothing; `trust <dest>` then lifts the deny with a
    /// fresh record (`Added`, `deny_lifted`) bound to the identity the peer table proves,
    /// carrying the label the lift gives it, and fires `granted` once; the record survives
    /// a reopen.
    #[test]
    fn block_of_a_record_less_instance_writes_the_deny_alone_and_trust_lifts_it_as_a_grant() {
        let fx = Fixture::new("trust-usage-probe-record-less-refusal-lift");
        let peer = announced("alpha");
        fx.announce(&peer, t_epoch(2_000));
        fx.trust_identity(&peer.identity_hash, t_epoch(3_000));
        let sink = fx.observed();

        let denied = fx
            .store
            .deny_destination(
                &fx.mesh,
                &peer.destination_hash,
                None,
                t_epoch(4_000),
                false,
            )
            .unwrap();
        assert_eq!(
            denied,
            DenyOutcome {
                identity: Some(peer.identity_hash.clone()),
                record_removed: false,
                already_denied: false,
            }
        );
        let after_refusal = fx.file_bytes();
        assert!(after_refusal.is_some());

        let again = fx
            .store
            .deny_destination(
                &fx.mesh,
                &peer.destination_hash,
                None,
                t_epoch(5_000),
                false,
            )
            .unwrap();
        assert!(again.already_denied);
        assert_eq!(
            fx.file_bytes(),
            after_refusal,
            "a second block rewrites nothing"
        );
        assert_eq!(
            record(&fx.store, &peer.destination_hash).added_at,
            t_epoch(4_000),
            "the deny keeps the stamp of the block that wrote it"
        );
        assert!(
            sink.drain().is_empty(),
            "a deny that takes no record fires nothing"
        );

        let lifted = fx
            .store
            .trust_destination(
                &fx.mesh,
                &peer.destination_hash,
                TrustOptions {
                    label: Some("Alpha desk".to_string()),
                    note: None,
                },
                t_epoch(6_000),
            )
            .unwrap();
        assert_eq!(lifted.change, TrustChange::Added);
        assert!(lifted.deny_lifted);
        assert_eq!(lifted.identity_hash, peer.identity_hash);
        assert!(fx.store.denied().is_empty());
        let listed = record(&fx.store, &peer.destination_hash);
        assert!(!listed.denied);
        assert_eq!(
            listed.identity.as_deref(),
            Some(peer.identity_hash.as_str())
        );
        assert_eq!(listed.label.as_deref(), Some("Alpha desk"));
        assert_eq!(
            fx.store
                .authorize(&peer.identity_hash, &peer.destination_hash),
            verdict(Decision::Allow, Rule::DestinationTrusted)
        );
        let envs = one_fire(&sink, HookEvent::MeshTrustGranted);
        assert_eq!(
            env_value(&envs, "COYOTE_MESH_PEER_DESTINATION"),
            Some(peer.destination_hash.as_str())
        );
        assert_eq!(fx.reopen().records(), fx.store.records());
    }

    /// An instance trusted for the session only, under an identity trusted for all on
    /// disk, is blocked through its session twin: the deny is written to disk, the twin
    /// goes (the hash is listed once, as the deny row), the verdict is the deny and it
    /// outlives the session. `untrust_identity` leaves the deny, which no record held;
    /// `forget_identity` sweeps it through the peer table's binding.
    #[test]
    fn block_through_a_session_twin_folds_the_twin_into_the_deny() {
        let fx = Fixture::new("trust-usage-probe-session-twin-refusal");
        let peer = announced("alpha");
        fx.announce(&peer, t_epoch(2_000));
        fx.store
            .trust_destination_for_session(&fx.mesh, &peer.destination_hash, t_epoch(2_500))
            .unwrap();
        fx.trust_identity(&peer.identity_hash, t_epoch(3_000));
        assert!(record(&fx.store, &peer.destination_hash).session);
        let before = fx.file_bytes();
        let sink = fx.observed();

        let dry = fx
            .store
            .deny_destination(&fx.mesh, &peer.destination_hash, None, t_epoch(4_000), true)
            .unwrap();
        assert_eq!(
            dry,
            DenyOutcome {
                identity: Some(peer.identity_hash.clone()),
                record_removed: true,
                already_denied: false,
            }
        );
        assert_eq!(fx.file_bytes(), before, "a dry run writes nothing");
        assert!(record(&fx.store, &peer.destination_hash).session);
        assert!(fx.store.denied().is_empty());

        let outcome = fx
            .store
            .deny_destination(
                &fx.mesh,
                &peer.destination_hash,
                None,
                t_epoch(4_000),
                false,
            )
            .unwrap();
        assert_eq!(outcome, dry);
        let rows: Vec<TrustRecord> = fx
            .store
            .records()
            .into_iter()
            .filter(|record| record.hash == peer.destination_hash)
            .collect();
        assert_eq!(
            rows.len(),
            1,
            "one row, not a disk record plus a session twin: {rows:?}"
        );
        let listed = &rows[0];
        assert!(!listed.session);
        assert!(listed.denied);
        assert_eq!(listed.identity, None, "the twin went with the deny");
        assert_eq!(listed.added_at, t_epoch(4_000));
        assert_eq!(
            fx.store
                .authorize(&peer.identity_hash, &peer.destination_hash),
            verdict(Decision::Refuse, Rule::DestinationDenied)
        );
        assert_eq!(
            fx.reopen()
                .authorize(&peer.identity_hash, &peer.destination_hash),
            verdict(Decision::Refuse, Rule::DestinationDenied),
            "the refusal outlives the session"
        );
        assert!(
            sink.drain().is_empty(),
            "a session twin was never on disk, so taking it fires nothing"
        );

        let revoked = fx
            .store
            .untrust_identity(&fx.mesh, &peer.identity_hash, false)
            .unwrap();
        assert_eq!(
            revoked,
            RevokedUser {
                was_granting: true,
                removed: Vec::new(),
            },
            "the deny took the twin, so no record is bound"
        );
        assert_eq!(fx.store.denied().len(), 1, "the block is remembered");

        let forgotten = fx
            .store
            .forget_identity(&fx.mesh, &peer.identity_hash, false)
            .unwrap();
        assert_eq!(forgotten.denies, vec![peer.destination_hash.clone()]);
        assert!(fx.store.denied().is_empty());
        assert!(
            !fx.store
                .records()
                .iter()
                .any(|record| record.hash == peer.destination_hash)
        );
        assert_eq!(
            fx.store
                .authorize(&peer.identity_hash, &peer.destination_hash),
            verdict(Decision::Refuse, Rule::DefaultClosed)
        );
    }

    #[test]
    fn a_rotated_peer_is_a_stranger_to_its_old_grant() {
        let fx = Fixture::new("trust-rotated-stranger");
        let (old, new) = trusted_then_rotated(&fx);

        assert_eq!(
            fx.store
                .authorize(&new.identity_hash, &new.destination_hash),
            verdict(Decision::Refuse, Rule::DefaultClosed)
        );
        assert_eq!(
            fx.store
                .authorize(&new.identity_hash, &old.destination_hash),
            verdict(Decision::Refuse, Rule::DefaultClosed),
            "the old destination record must not allow the new key"
        );
        assert_eq!(
            origin_verdict(&fx.store, &new),
            verdict(Decision::Refuse, Rule::IdentityChanged)
        );
        assert!(!fx.store.is_trusted_identity(&new.identity_hash));
        assert_eq!(
            fx.store.identity_standing(&new.identity_hash),
            IdentityStanding::Unknown
        );
        assert_eq!(
            fx.store
                .authorize(&old.identity_hash, &old.destination_hash),
            verdict(Decision::Allow, Rule::DestinationTrusted),
            "the grant stays with the identity that proved it"
        );
        assert_eq!(
            origin_verdict(&fx.store, &old),
            verdict(Decision::Allow, Rule::DestinationTrusted)
        );
    }

    /// The new identity has standing of its own here, so the dispatcher reaches the verdict
    /// stage; identity changed refuses it, and marking the record grants it nothing.
    #[test]
    fn identity_changed_is_never_an_allow() {
        let fx = Fixture::new("trust-identity-changed-refuses");
        let old = announced("alpha");
        fx.announce(&old, t_epoch(2_000));
        fx.trust_destination(&old, t_epoch(3_000));
        let rotated = PrivateIdentity::new_from_rand(OsRng);
        let new = announced_as(rotated.clone(), "alpha");
        let new_key_elsewhere = announced_as(rotated, "beta");
        fx.announce(&new_key_elsewhere, t_epoch(4_000));
        fx.trust_destination(&new_key_elsewhere, t_epoch(4_500));
        assert!(fx.store.is_trusted_identity(&new.identity_hash));

        let before = fx.store.authorize_origin(
            &parse_hash(&new.identity_hash).unwrap(),
            &decode_name_hash(&new.name_hash).unwrap(),
        );
        assert_eq!(
            before.verdict,
            verdict(Decision::Refuse, Rule::IdentityChanged)
        );
        assert_eq!(before.destination.to_hex_string(), new.destination_hash);

        let marked = fx.store.note_key_change(
            &new.identity_hash,
            &new.name_hash,
            KeyChangeOutcome::Refused,
            t_epoch(5_000),
        );
        assert_eq!(marked.len(), 1);

        assert_eq!(
            origin_verdict(&fx.store, &new),
            verdict(Decision::Refuse, Rule::IdentityChanged),
            "a marked record still refuses the identity that caused the mark"
        );
        assert_eq!(
            fx.store
                .authorize(&new.identity_hash, &old.destination_hash),
            verdict(Decision::Refuse, Rule::DefaultClosed)
        );
        assert_eq!(
            record(&fx.store, &old.destination_hash).identity.as_deref(),
            Some(old.identity_hash.as_str()),
            "the mark must not re-bind the record"
        );
        assert_eq!(
            fx.store
                .authorize(&old.identity_hash, &old.destination_hash),
            verdict(Decision::Allow, Rule::DestinationTrusted)
        );
        assert!(
            fx.store
                .records()
                .iter()
                .all(|record| record.key_changed.is_none() || record.hash == old.destination_hash),
            "only the conflicting record carries a mark"
        );
    }

    #[test]
    fn a_new_identity_on_a_known_instance_marks_the_record_once_and_notifies_once() {
        let fx = Fixture::new("trust-key-change-once");
        let surface = Arc::new(RecordingSurface::default());
        fx.store
            .attach_surface(Arc::downgrade(&surface) as Weak<dyn KnockSurface>);
        let (old, new) = trusted_then_rotated(&fx);
        let hooks = fx.observed();

        let marked = fx.store.note_key_change(
            &new.identity_hash,
            &new.name_hash,
            KeyChangeOutcome::Refused,
            t_epoch(5_000),
        );

        assert_eq!(
            marked,
            vec![MarkedKeyChange {
                destination_hash: old.destination_hash.clone(),
                bound_identity: old.identity_hash.clone(),
                seen_identity: new.identity_hash.clone(),
                label: None,
                denied: false,
            }]
        );
        assert_eq!(
            record(&fx.store, &old.destination_hash).key_changed,
            Some(KeyChange {
                seen_identity: new.identity_hash.clone(),
                at: t_epoch(5_000),
            })
        );
        let texts = surface.texts();
        assert_eq!(texts.len(), 1, "{texts:#?}");
        let text = &texts[0];
        assert!(text.contains(short(&old.destination_hash)), "{text}");
        assert!(text.contains(short(&old.identity_hash)), "{text}");
        assert!(text.contains(short(&new.identity_hash)), "{text}");
        assert!(
            text.contains(&format!(
                ".mesh access trust session {}",
                new.destination_hash
            )),
            "{text}"
        );
        assert!(
            text.contains(&format!(".mesh access block user {}", new.identity_hash)),
            "{text}"
        );
        assert!(text.contains("presented under"), "{text}");
        let after_first = fx.file_bytes().unwrap();
        assert!(
            String::from_utf8(after_first.clone())
                .unwrap()
                .contains("key_changed:")
        );

        let again = fx.store.note_key_change(
            &new.identity_hash,
            &new.name_hash,
            KeyChangeOutcome::Refused,
            t_epoch(6_000),
        );
        assert!(again.is_empty(), "{again:?}");
        assert_eq!(fx.file_bytes().unwrap(), after_first);

        let third = announced("alpha");
        let other = fx.store.note_key_change(
            &third.identity_hash,
            &third.name_hash,
            KeyChangeOutcome::Refused,
            t_epoch(7_000),
        );
        assert!(other.is_empty(), "{other:?}");
        assert_eq!(fx.file_bytes().unwrap(), after_first);
        assert_eq!(
            record(&fx.store, &old.destination_hash)
                .key_changed
                .map(|mark| mark.seen_identity),
            Some(new.identity_hash.clone()),
            "the mark keeps its first sighting"
        );
        assert_eq!(surface.texts().len(), 1);
        assert!(hooks.drain().is_empty(), "a key change fires no trust hook");
    }

    #[test]
    fn key_change_mark_survives_restart() {
        let fx = Fixture::new("trust-key-change-restart");
        let (old, new) = trusted_then_rotated(&fx);
        fx.store.note_key_change(
            &new.identity_hash,
            &new.name_hash,
            KeyChangeOutcome::Refused,
            t_epoch(5_000),
        );

        let reopened = fx.reopen();

        assert_eq!(
            record(&reopened, &old.destination_hash).key_changed,
            Some(KeyChange {
                seen_identity: new.identity_hash.clone(),
                at: t_epoch(5_000),
            })
        );
        assert_eq!(
            origin_verdict(&reopened, &new),
            verdict(Decision::Refuse, Rule::IdentityChanged)
        );
        assert!(
            reopened
                .note_key_change(
                    &new.identity_hash,
                    &new.name_hash,
                    KeyChangeOutcome::Refused,
                    t_epoch(6_000)
                )
                .is_empty(),
            "a mark loaded from disk is not written again"
        );
    }

    #[test]
    fn open_still_refuses_unknown_fields_but_loads_a_record_without_key_changed() {
        let tmp = TempDir::new("trust-key-changed-schema");
        let path = mesh_config_dir(&tmp.path).join("trust.yaml");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let (identity, destination, seen) = (fake_hash(0x1a), fake_hash(0x2b), fake_hash(0x3c));
        let ts = "2026-01-01T00:00:00Z";
        let without_mark = format!(
            "version: {TRUST_FILE_VERSION}\nidentities:\n  {identity}:\n    added_at: {ts}\n    last_seen_at: {ts}\n    label: null\n    note: null\n    all_destinations: false\ndestinations:\n  {destination}:\n    identity: {identity}\n    added_at: {ts}\n    last_seen_at: {ts}\n    label: null\n    note: null\n"
        );
        fs::write(&path, &without_mark).unwrap();
        let store = TrustStore::open(&tmp.path).unwrap();
        assert_eq!(record(&store, &destination).key_changed, None);

        let mark = |seen: &str| {
            format!("{without_mark}    key_changed:\n      seen_identity: {seen}\n      at: {ts}\n")
        };
        fs::write(&path, mark(&seen)).unwrap();
        let store = TrustStore::open(&tmp.path).unwrap();
        assert_eq!(
            record(&store, &destination).key_changed,
            Some(KeyChange {
                seen_identity: seen.clone(),
                at: parse_rfc3339(ts).unwrap(),
            })
        );

        fs::write(&path, mark(&seen.to_ascii_uppercase())).unwrap();
        let err = TrustStore::open(&tmp.path).unwrap_err().to_string();
        assert!(err.contains("key_changed.seen_identity field"), "{err}");
        assert!(err.contains(&seen.to_ascii_uppercase()), "{err}");

        fs::write(&path, format!("{}      rotated: true\n", mark(&seen))).unwrap();
        let err = format!("{:#}", TrustStore::open(&tmp.path).unwrap_err());
        assert!(err.contains("could not be parsed"), "{err}");
        assert!(err.contains("rotated"), "{err}");
    }

    #[test]
    fn re_trusting_the_marked_destination_keeps_its_mark() {
        let fx = Fixture::new("trust-key-change-retrust");
        let (old, new) = trusted_then_rotated(&fx);
        fx.store.note_key_change(
            &new.identity_hash,
            &new.name_hash,
            KeyChangeOutcome::Refused,
            t_epoch(5_000),
        );
        let mark = record(&fx.store, &old.destination_hash).key_changed;
        assert!(mark.is_some());

        assert_eq!(
            fx.trust_destination(&old, t_epoch(7_000)),
            TrustChange::Updated
        );

        assert_eq!(record(&fx.store, &old.destination_hash).key_changed, mark);
        assert_eq!(
            record(&fx.reopen(), &old.destination_hash).key_changed,
            mark
        );
        assert!(
            fx.store
                .note_key_change(
                    &new.identity_hash,
                    &new.name_hash,
                    KeyChangeOutcome::Refused,
                    t_epoch(8_000)
                )
                .is_empty(),
            "the mark stands, so the next conflicting sighting writes nothing"
        );
        assert_eq!(
            origin_verdict(&fx.store, &new),
            verdict(Decision::Refuse, Rule::IdentityChanged)
        );
    }

    #[test]
    fn blocking_the_seen_identity_keeps_the_mark() {
        let fx = Fixture::new("trust-key-change-block-seen");
        let (old, new) = trusted_then_rotated(&fx);
        fx.store.note_key_change(
            &new.identity_hash,
            &new.name_hash,
            KeyChangeOutcome::Refused,
            t_epoch(5_000),
        );
        let mark = record(&fx.store, &old.destination_hash).key_changed;
        assert!(mark.is_some());

        let removed = fx
            .store
            .block_identity(&fx.mesh, &new.identity_hash, None, t_epoch(6_000))
            .unwrap();

        assert!(removed.is_empty(), "the new identity held no records");
        assert_eq!(record(&fx.store, &old.destination_hash).key_changed, mark);
        assert_eq!(
            record(&fx.reopen(), &old.destination_hash).key_changed,
            mark
        );
        assert_eq!(
            fx.store
                .authorize(&old.identity_hash, &old.destination_hash),
            verdict(Decision::Allow, Rule::DestinationTrusted),
            "the bound identity's grant is untouched"
        );
        let third = announced("alpha");
        assert!(
            fx.store
                .note_key_change(
                    &third.identity_hash,
                    &third.name_hash,
                    KeyChangeOutcome::Refused,
                    t_epoch(7_000)
                )
                .is_empty(),
            "the mark keeps its first sighting"
        );
        assert_eq!(record(&fx.store, &old.destination_hash).key_changed, mark);
    }

    #[test]
    fn trusting_the_seen_identity_for_all_destinations_keeps_the_mark() {
        let fx = Fixture::new("trust-key-change-trust-seen");
        let (old, new) = trusted_then_rotated(&fx);
        fx.store.note_key_change(
            &new.identity_hash,
            &new.name_hash,
            KeyChangeOutcome::Refused,
            t_epoch(5_000),
        );
        let mark = record(&fx.store, &old.destination_hash).key_changed;
        assert!(mark.is_some());

        assert_eq!(
            fx.trust_identity(&new.identity_hash, t_epoch(6_000)),
            TrustChange::Added
        );

        assert_eq!(record(&fx.store, &old.destination_hash).key_changed, mark);
        assert_eq!(
            record(&fx.reopen(), &old.destination_hash).key_changed,
            mark
        );
        assert!(
            String::from_utf8(fx.file_bytes().unwrap())
                .unwrap()
                .contains("key_changed")
        );
        assert_eq!(
            fx.store
                .authorize(&old.identity_hash, &old.destination_hash),
            verdict(Decision::Allow, Rule::DestinationTrusted),
            "the bound identity's grant is untouched"
        );
        assert_eq!(
            origin_verdict(&fx.store, &new),
            verdict(Decision::Allow, Rule::IdentityTrusted),
            "the grant admits the identity; the mark stands as the human's reminder"
        );
        assert!(
            fx.store
                .note_key_change(
                    &new.identity_hash,
                    &new.name_hash,
                    KeyChangeOutcome::Served,
                    t_epoch(7_000)
                )
                .is_empty(),
            "a record already marked is not written again"
        );
    }

    #[test]
    fn a_blocked_identity_marks_nothing() {
        let fx = Fixture::new("trust-key-change-blocked-seen");
        let (old, new) = trusted_then_rotated(&fx);
        fx.store
            .block_identity(&fx.mesh, &new.identity_hash, None, t_epoch(4_000))
            .unwrap();
        let before = fx.file_bytes().unwrap();

        let marked = fx.store.note_key_change(
            &new.identity_hash,
            &new.name_hash,
            KeyChangeOutcome::Refused,
            t_epoch(5_000),
        );

        assert!(marked.is_empty(), "{marked:?}");
        assert_eq!(record(&fx.store, &old.destination_hash).key_changed, None);
        assert_eq!(fx.file_bytes().unwrap(), before);
    }

    #[test]
    fn a_denied_record_is_marked_too() {
        let fx = Fixture::new("trust-key-change-denied-record");
        let (old, new) = trusted_then_rotated(&fx);
        fx.store
            .seed_deny(&fx.mesh, &old.destination_hash, t_epoch(4_000))
            .unwrap();
        let before = fx.file_bytes().unwrap();

        let marked = fx.store.note_key_change(
            &new.identity_hash,
            &new.name_hash,
            KeyChangeOutcome::Refused,
            t_epoch(5_000),
        );

        assert_eq!(marked.len(), 1, "{marked:?}");
        let listed = record(&fx.store, &old.destination_hash);
        assert!(listed.denied, "the deny stands");
        assert_eq!(
            listed.key_changed,
            Some(KeyChange {
                seen_identity: new.identity_hash.clone(),
                at: t_epoch(5_000),
            })
        );
        assert_ne!(fx.file_bytes().unwrap(), before);
        assert_eq!(
            origin_verdict(&fx.store, &new),
            verdict(Decision::Refuse, Rule::IdentityChanged)
        );
    }

    #[test]
    fn an_all_destinations_identity_is_served_and_marks_with_a_warning() {
        let fx = Fixture::new("trust-key-change-all-destinations-seen");
        let surface = Arc::new(RecordingSurface::default());
        fx.store
            .attach_surface(Arc::downgrade(&surface) as Weak<dyn KnockSurface>);
        let (old, new) = trusted_then_rotated(&fx);
        assert_eq!(
            fx.trust_identity(&new.identity_hash, t_epoch(4_000)),
            TrustChange::Added
        );
        let before = fx.file_bytes().unwrap();
        let outcome = announce_outcome(&fx.store, &new);
        assert_eq!(outcome, KeyChangeOutcome::Served);

        let marked =
            fx.store
                .note_key_change(&new.identity_hash, &new.name_hash, outcome, t_epoch(5_000));

        assert_eq!(marked.len(), 1, "{marked:?}");
        assert_eq!(
            record(&fx.store, &old.destination_hash).key_changed,
            Some(KeyChange {
                seen_identity: new.identity_hash.clone(),
                at: t_epoch(5_000),
            })
        );
        assert_ne!(fx.file_bytes().unwrap(), before);
        let texts = surface.texts();
        assert_eq!(texts.len(), 1, "{texts:#?}");
        let text = &texts[0];
        assert!(text.starts_with("warning: "), "{text}");
        assert!(text.contains("is served"), "{text}");
        assert!(
            text.contains(&format!(
                ".mesh access trust session {}",
                new.destination_hash
            )),
            "{text}"
        );
        assert_eq!(
            origin_verdict(&fx.store, &new),
            verdict(Decision::Allow, Rule::IdentityTrusted)
        );
    }

    #[test]
    fn an_identity_tier_grants_rotation_is_surfaced_from_the_peer_table_but_unmarked() {
        let fx = Fixture::new("trust-key-change-identity-tier-grant");
        let surface = Arc::new(RecordingSurface::default());
        fx.store
            .attach_surface(Arc::downgrade(&surface) as Weak<dyn KnockSurface>);
        fx.store
            .attach_presence(Arc::downgrade(&fx.mesh.0) as Weak<dyn InstancePresence>);
        let old = announced("alpha");
        fx.announce(&old, t_epoch(2_000));
        assert_eq!(
            fx.trust_identity(&old.identity_hash, t_epoch(3_000)),
            TrustChange::Added
        );
        assert_eq!(
            origin_verdict(&fx.store, &old),
            verdict(Decision::Allow, Rule::IdentityTrusted)
        );
        let new = announced("alpha");
        assert_eq!(new.name_hash, old.name_hash);
        fx.announce(&new, t_epoch(4_000));
        let before = fx.file_bytes().unwrap();

        let marked = fx.store.note_key_change(
            &new.identity_hash,
            &new.name_hash,
            KeyChangeOutcome::Refused,
            t_epoch(4_500),
        );

        assert!(marked.is_empty(), "{marked:?}");
        assert_eq!(
            fx.store.identity_standing(&new.identity_hash),
            IdentityStanding::Unknown
        );
        assert_eq!(
            origin_verdict(&fx.store, &new),
            verdict(Decision::Refuse, Rule::DefaultClosed),
            "with no destination record there is no binding to conflict with; the stranger knocks"
        );
        assert!(
            fx.store
                .records()
                .iter()
                .all(|record| record.key_changed.is_none()),
            "{:#?}",
            fx.store.records()
        );
        assert_eq!(fx.file_bytes().unwrap(), before);
        let texts = surface.texts();
        assert_eq!(texts.len(), 1, "{texts:#?}");
        let text = &texts[0];
        assert!(text.starts_with("error: "), "{text}");
        assert!(text.contains(&old.identity_hash), "{text}");
        assert!(text.contains(&new.identity_hash), "{text}");
        assert!(text.contains("nothing is marked"), "{text}");
        assert!(
            text.contains(&format!(
                ".mesh access trust session {}",
                new.destination_hash
            )),
            "{text}"
        );
        assert!(
            text.contains(&format!(".mesh access block user {}", new.identity_hash)),
            "{text}"
        );
    }

    /// The presence-cache dedupe is keyed on the canonical lower-hex name hash. A knock or
    /// envelope may spell the instance id in upper case; the peer table row is still
    /// found, the one line is still earned, and a later lower-case (or upper-case again)
    /// presentation of the same instance under the same key earns none.
    #[test]
    fn an_identity_tier_rotation_spelled_in_upper_case_hex_is_surfaced_once_under_the_canonical_key()
     {
        let fx = Fixture::new("trust-key-change-identity-tier-upper-hex");
        let surface = Arc::new(RecordingSurface::default());
        fx.store
            .attach_surface(Arc::downgrade(&surface) as Weak<dyn KnockSurface>);
        fx.store
            .attach_presence(Arc::downgrade(&fx.mesh.0) as Weak<dyn InstancePresence>);
        let old = announced("alpha");
        fx.announce(&old, t_epoch(2_000));
        assert_eq!(
            fx.trust_identity(&old.identity_hash, t_epoch(3_000)),
            TrustChange::Added
        );
        let new = announced("alpha");
        assert_eq!(new.name_hash, old.name_hash);
        fx.announce(&new, t_epoch(4_000));
        let before = fx.file_bytes().unwrap();
        let upper = new.name_hash.to_ascii_uppercase();
        assert_ne!(upper, new.name_hash, "the fixture's name hash has letters");

        let marked = fx.store.note_key_change(
            &new.identity_hash,
            &upper,
            KeyChangeOutcome::Refused,
            t_epoch(4_500),
        );

        assert!(marked.is_empty(), "{marked:?}");
        let texts = surface.texts();
        assert_eq!(texts.len(), 1, "{texts:#?}");
        assert!(texts[0].starts_with("error: "), "{}", texts[0]);
        assert!(texts[0].contains(&old.identity_hash), "{}", texts[0]);
        assert!(texts[0].contains(&new.identity_hash), "{}", texts[0]);
        assert!(
            texts[0].contains(&format!(
                ".mesh access trust session {}",
                new.destination_hash
            )),
            "the new destination is derived from the canonical hash: {}",
            texts[0]
        );

        for spelling in [new.name_hash.clone(), upper] {
            assert!(
                fx.store
                    .note_key_change(
                        &new.identity_hash,
                        &spelling,
                        KeyChangeOutcome::Refused,
                        t_epoch(5_000),
                    )
                    .is_empty()
            );
            assert_eq!(
                surface.texts().len(),
                1,
                "{spelling} is the same instance: not told again"
            );
        }
        assert_eq!(fx.file_bytes().unwrap(), before, "nothing is written");
    }

    struct DroppingSurface;

    impl KnockSurface for DroppingSurface {
        fn surface(&self, _note: IdleNotify) -> bool {
            false
        }
    }

    #[test]
    fn a_dropped_key_change_line_is_warned_about_and_the_mark_stands() {
        install_log_collector();
        let fx = Fixture::new("trust-key-change-dropped-line");
        let surface = Arc::new(DroppingSurface);
        fx.store
            .attach_surface(Arc::downgrade(&surface) as Weak<dyn KnockSurface>);
        let (old, new) = trusted_then_rotated(&fx);

        let marked = fx.store.note_key_change(
            &new.identity_hash,
            &new.name_hash,
            KeyChangeOutcome::Refused,
            t_epoch(5_000),
        );

        assert_eq!(marked.len(), 1);
        assert!(
            record(&fx.store, &old.destination_hash)
                .key_changed
                .is_some()
        );
        let line = format!(
            "Mesh key-change notice for {} was dropped; the mark stands and .mesh people list shows it",
            short(&old.destination_hash)
        );
        assert!(warn_snapshot().contains(&line), "{line}");
        assert!(
            fx.store
                .note_key_change(
                    &new.identity_hash,
                    &new.name_hash,
                    KeyChangeOutcome::Refused,
                    t_epoch(6_000)
                )
                .is_empty(),
            "a dropped line is not offered again"
        );
    }

    #[test]
    fn trusting_the_new_destination_clears_the_old_records_mark_and_names_it() {
        let fx = Fixture::new("trust-key-change-superseded");
        let surface = Arc::new(RecordingSurface::default());
        fx.store
            .attach_surface(Arc::downgrade(&surface) as Weak<dyn KnockSurface>);
        let (old, new) = trusted_then_rotated(&fx);
        fx.store.note_key_change(
            &new.identity_hash,
            &new.name_hash,
            KeyChangeOutcome::Refused,
            t_epoch(5_000),
        );
        assert_eq!(surface.texts().len(), 1);
        fx.announce(&new, t_epoch(6_000));

        let outcome = fx
            .store
            .trust_destination(
                &fx.mesh,
                &new.destination_hash,
                TrustOptions::default(),
                t_epoch(7_000),
            )
            .unwrap();

        assert_eq!(outcome.change, TrustChange::Added);
        assert_eq!(outcome.identity_hash, new.identity_hash);
        assert_eq!(
            superseded_destinations(&outcome),
            vec![old.destination_hash.clone()]
        );
        assert!(!outcome.superseded[0].denied);
        assert_eq!(record(&fx.store, &old.destination_hash).key_changed, None);
        assert_eq!(
            record(&fx.reopen(), &old.destination_hash).key_changed,
            None
        );
        assert_eq!(
            record(&fx.store, &new.destination_hash).identity.as_deref(),
            Some(new.identity_hash.as_str())
        );
        assert_eq!(
            fx.store
                .authorize(&old.identity_hash, &old.destination_hash),
            verdict(Decision::Allow, Rule::DestinationTrusted),
            "the old record stays until untrusted"
        );
        assert_eq!(
            origin_verdict(&fx.store, &new),
            verdict(Decision::Allow, Rule::DestinationTrusted)
        );
        assert_eq!(
            origin_verdict(&fx.store, &old),
            verdict(Decision::Allow, Rule::DestinationTrusted),
            "both keys are trusted for their own destinations; neither conflicts"
        );

        let after_trust = fx.file_bytes().unwrap();
        fx.announce(&new, t_epoch(8_000));
        let again = fx.store.note_key_change(
            &new.identity_hash,
            &new.name_hash,
            KeyChangeOutcome::Refused,
            t_epoch(8_000),
        );

        assert!(again.is_empty(), "{again:?}");
        assert_eq!(fx.file_bytes().unwrap(), after_trust);
        assert_eq!(record(&fx.store, &old.destination_hash).key_changed, None);
        assert_eq!(
            surface.texts().len(),
            1,
            "the trusted identity's heartbeat marks the old record no more"
        );
        assert_eq!(
            origin_verdict(&fx.store, &new),
            verdict(Decision::Allow, Rule::DestinationTrusted)
        );
    }

    fn origin_of(store: &TrustStore, peer: &Announced) -> OriginVerdict {
        store.authorize_origin(
            &parse_hash(&peer.identity_hash).unwrap(),
            &decode_name_hash(&peer.name_hash).unwrap(),
        )
    }

    #[test]
    fn authorize_origin_returns_the_collisions_its_verdict_was_judged_on() {
        let fx = Fixture::new("trust-origin-verdict-collisions");
        let (old, new) = trusted_then_rotated(&fx);

        let stranger = origin_of(&fx.store, &new);
        assert_eq!(
            stranger.verdict,
            verdict(Decision::Refuse, Rule::IdentityChanged)
        );
        assert_eq!(stranger.destination.to_hex_string(), new.destination_hash);
        assert_eq!(
            stranger.collisions,
            vec![BindingConflict {
                destination_hash: old.destination_hash.clone(),
                bound_identity: old.identity_hash.clone(),
                label: None,
                denied: false,
                already_marked: false,
            }]
        );

        let bound = origin_of(&fx.store, &old);
        assert_eq!(
            bound.verdict,
            verdict(Decision::Allow, Rule::DestinationTrusted)
        );
        assert!(bound.collisions.is_empty(), "{:?}", bound.collisions);

        fx.trust_identity(&new.identity_hash, t_epoch(4_000));
        let served = origin_of(&fx.store, &new);
        assert_eq!(
            served.verdict,
            verdict(Decision::Allow, Rule::IdentityTrusted)
        );
        assert_eq!(served.collisions.len(), 1, "{:?}", served.collisions);

        fx.store
            .deny_destination(&fx.mesh, &new.destination_hash, None, t_epoch(5_000), false)
            .unwrap();
        let denied = origin_of(&fx.store, &new);
        assert_eq!(
            denied.verdict,
            verdict(Decision::Refuse, Rule::DestinationDenied)
        );
        assert_eq!(
            denied.collisions.len(),
            1,
            "a deny on the requester still reports what it collides with: {:?}",
            denied.collisions
        );
        fx.store
            .undeny_destination(&fx.mesh, &new.destination_hash, false)
            .unwrap();

        fx.store
            .block_identity(&fx.mesh, &new.identity_hash, None, t_epoch(6_000))
            .unwrap();
        let blocked = origin_of(&fx.store, &new);
        assert_eq!(
            blocked.verdict,
            verdict(Decision::Refuse, Rule::IdentityBlocked)
        );
        assert!(blocked.collisions.is_empty(), "{:?}", blocked.collisions);
    }

    /// A known identity whose own destination is denied names an instance bound to another
    /// identity: the deny is the verdict, and the colliding record rides along for marking,
    /// `denied` telling the bound record's standing apart from the requester's.
    #[test]
    fn a_denied_requester_over_a_colliding_record_gets_the_collisions_with_its_verdict() {
        let fx = Fixture::new("trust-origin-verdict-denied-requester");
        let (old, new) = trusted_then_rotated(&fx);
        fx.announce(&new, t_epoch(3_500));
        fx.trust_identity(&new.identity_hash, t_epoch(4_000));
        fx.store
            .deny_destination(&fx.mesh, &new.destination_hash, None, t_epoch(5_000), false)
            .unwrap();

        let denied = origin_of(&fx.store, &new);

        assert_eq!(
            denied.verdict,
            verdict(Decision::Refuse, Rule::DestinationDenied)
        );
        assert_eq!(
            denied.collisions,
            vec![BindingConflict {
                destination_hash: old.destination_hash.clone(),
                bound_identity: old.identity_hash.clone(),
                label: None,
                denied: false,
                already_marked: false,
            }]
        );

        fx.store
            .seed_deny(&fx.mesh, &old.destination_hash, t_epoch(6_000))
            .unwrap();
        let both_denied = origin_of(&fx.store, &new);
        assert_eq!(
            both_denied.verdict,
            verdict(Decision::Refuse, Rule::DestinationDenied)
        );
        assert_eq!(
            both_denied
                .collisions
                .iter()
                .map(|conflict| conflict.denied)
                .collect::<Vec<_>>(),
            vec![true]
        );
    }

    #[test]
    fn binding_conflicts_reports_a_denied_record_and_an_all_destinations_identity() {
        let fx = Fixture::new("trust-binding-conflicts-detection");
        let (old, new) = trusted_then_rotated(&fx);
        let name_hash = decode_name_hash(&new.name_hash).unwrap();
        let conflicting = |store: &TrustStore| -> Vec<String> {
            store
                .binding_conflicts(&new.identity_hash, &name_hash)
                .into_iter()
                .map(|conflict| conflict.destination_hash)
                .collect()
        };

        assert_eq!(conflicting(&fx.store), vec![old.destination_hash.clone()]);
        assert!(
            fx.store
                .binding_conflicts(&old.identity_hash, &name_hash)
                .is_empty(),
            "the bound identity conflicts with nothing"
        );

        fx.store
            .seed_deny(&fx.mesh, &old.destination_hash, t_epoch(4_000))
            .unwrap();
        assert_eq!(
            conflicting(&fx.store),
            vec![old.destination_hash.clone()],
            "a denied record still collides"
        );

        fx.trust_identity(&new.identity_hash, t_epoch(5_000));
        assert_eq!(
            conflicting(&fx.store),
            vec![old.destination_hash.clone()],
            "an identity trusted for all destinations still collides"
        );

        fx.announce(&new, t_epoch(6_000));
        fx.trust_destination(&new, t_epoch(7_000));
        assert!(
            conflicting(&fx.store).is_empty(),
            "an identity holding its own record for the instance conflicts with nothing"
        );
    }

    #[test]
    fn note_key_change_marks_every_record_binding_conflicts_reports() {
        let fx = Fixture::new("trust-key-change-marks-all");
        let (first, second) = trusted_then_rotated(&fx);
        fx.announce(&second, t_epoch(3_500));
        fx.store
            .trust_destination_for_session(&fx.mesh, &second.destination_hash, t_epoch(4_000))
            .unwrap();
        let third = announced("alpha");
        let name_hash = decode_name_hash(&third.name_hash).unwrap();
        let mut expected: Vec<String> = fx
            .store
            .binding_conflicts(&third.identity_hash, &name_hash)
            .into_iter()
            .map(|conflict| conflict.destination_hash)
            .collect();
        expected.sort();
        assert_eq!(expected.len(), 2, "{expected:?}");

        let mut marked: Vec<String> = fx
            .store
            .note_key_change(
                &third.identity_hash,
                &third.name_hash,
                KeyChangeOutcome::Refused,
                t_epoch(5_000),
            )
            .into_iter()
            .map(|change| change.destination_hash)
            .collect();
        marked.sort();

        assert_eq!(marked, expected);
        for destination in [&first.destination_hash, &second.destination_hash] {
            assert_eq!(
                record(&fx.store, destination).key_changed,
                Some(KeyChange {
                    seen_identity: third.identity_hash.clone(),
                    at: t_epoch(5_000),
                })
            );
        }
        let on_disk = String::from_utf8(fx.file_bytes().unwrap()).unwrap();
        assert_eq!(
            on_disk.matches("key_changed:").count(),
            1,
            "the session record is marked in memory only"
        );
        assert!(
            fx.store
                .binding_conflicts(&third.identity_hash, &name_hash)
                .iter()
                .all(|conflict| conflict.already_marked)
        );
    }

    #[test]
    fn binding_conflicts_list_the_record_on_disk_before_the_session_record() {
        let name_hash = [0x42; NAME_HASH_LEN];
        let instance = |identity: &str| {
            let address = destination_address(&name_hash, &parse_hash(identity).unwrap());
            (identity.to_string(), address.to_hex_string())
        };
        let (first, second) = (instance(&fake_hash(0x11)), instance(&fake_hash(0x22)));
        // The session record's address sorts first, so only the disk-first chain lists
        // the record on disk first; a sorted or merged walk would not.
        let (on_disk, for_session) = if first.1 > second.1 {
            (first, second)
        } else {
            (second, first)
        };
        assert!(for_session.1 < on_disk.1);
        let bound_to = |identity: &str| DestinationEntry {
            identity: identity.to_string(),
            added_at: Stamp::new(t_epoch(1_000)),
            last_seen_at: Stamp::new(t_epoch(1_000)),
            label: None,
            note: None,
            key_changed: None,
        };
        let mut state = State::default();
        state
            .file
            .destinations
            .insert(on_disk.1.clone(), bound_to(&on_disk.0));
        state
            .session_destinations
            .insert(for_session.1.clone(), bound_to(&for_session.0));

        let listed: Vec<String> = state
            .binding_conflicts(&fake_hash(0x33), &name_hash)
            .into_iter()
            .map(|conflict| conflict.destination_hash)
            .collect();

        assert_eq!(listed, vec![on_disk.1, for_session.1]);
    }

    #[test]
    fn trusting_the_new_destination_clears_the_old_record_even_when_its_identity_is_trusted_for_all()
     {
        let fx = Fixture::new("trust-key-change-superseded-all-destinations");
        let (old, new) = trusted_then_rotated(&fx);
        fx.trust_identity(&new.identity_hash, t_epoch(4_000));
        fx.store.note_key_change(
            &new.identity_hash,
            &new.name_hash,
            KeyChangeOutcome::Served,
            t_epoch(5_000),
        );
        assert!(
            record(&fx.store, &old.destination_hash)
                .key_changed
                .is_some()
        );
        fx.announce(&new, t_epoch(6_000));

        let outcome = fx
            .store
            .trust_destination(
                &fx.mesh,
                &new.destination_hash,
                TrustOptions::default(),
                t_epoch(7_000),
            )
            .unwrap();

        assert_eq!(outcome.change, TrustChange::Added);
        assert_eq!(
            superseded_destinations(&outcome),
            vec![old.destination_hash.clone()]
        );
        assert_eq!(record(&fx.store, &old.destination_hash).key_changed, None);
        assert_eq!(
            record(&fx.reopen(), &old.destination_hash).key_changed,
            None
        );
        assert!(fx.store.is_trusted_identity(&new.identity_hash));
        assert_eq!(
            origin_verdict(&fx.store, &new),
            verdict(Decision::Allow, Rule::DestinationTrusted),
            "the destination record outranks the identity grant"
        );
        assert!(
            fx.store
                .note_key_change(
                    &new.identity_hash,
                    &new.name_hash,
                    KeyChangeOutcome::Served,
                    t_epoch(8_000)
                )
                .is_empty()
        );
    }

    /// The superseded record is a denied one: trusting the new destination clears its
    /// mark and names it with its deny, which stands as before.
    #[test]
    fn trusting_the_new_destination_clears_a_denied_old_records_mark_and_keeps_its_deny() {
        let fx = Fixture::new("trust-key-change-superseded-denied");
        let (old, new) = trusted_then_rotated(&fx);
        fx.store
            .seed_deny(&fx.mesh, &old.destination_hash, t_epoch(3_500))
            .unwrap();
        fx.store.note_key_change(
            &new.identity_hash,
            &new.name_hash,
            KeyChangeOutcome::Refused,
            t_epoch(5_000),
        );
        let old_record = record(&fx.store, &old.destination_hash);
        assert!(old_record.denied);
        assert!(old_record.key_changed.is_some());
        fx.announce(&new, t_epoch(6_000));

        let outcome = fx
            .store
            .trust_destination(
                &fx.mesh,
                &new.destination_hash,
                TrustOptions::default(),
                t_epoch(7_000),
            )
            .unwrap();

        assert_eq!(
            outcome.superseded,
            vec![BindingConflict {
                destination_hash: old.destination_hash.clone(),
                bound_identity: old.identity_hash.clone(),
                label: None,
                denied: true,
                already_marked: true,
            }]
        );
        let reopened = record(&fx.reopen(), &old.destination_hash);
        assert_eq!(reopened.key_changed, None);
        assert!(reopened.denied, "the deny on the old key stands");
        assert_eq!(
            origin_verdict(&fx.store, &old),
            verdict(Decision::Refuse, Rule::DestinationDenied)
        );
        assert_eq!(
            origin_verdict(&fx.store, &new),
            verdict(Decision::Allow, Rule::DestinationTrusted)
        );
    }

    #[test]
    fn collision_protection_refuses_an_all_destinations_identity_over_a_colliding_record() {
        let fx = Fixture::new("trust-collision-protection-on");
        let (old, new) = trusted_then_rotated(&fx);
        fx.trust_identity(&new.identity_hash, t_epoch(4_000));
        assert_eq!(
            origin_verdict(&fx.store, &new),
            verdict(Decision::Allow, Rule::IdentityTrusted)
        );
        assert_eq!(announce_outcome(&fx.store, &new), KeyChangeOutcome::Served);

        fx.store.set_collision_protection(true);

        let refused = origin_of(&fx.store, &new);
        assert_eq!(
            refused.verdict,
            verdict(Decision::Refuse, Rule::IdentityChanged)
        );
        assert_eq!(refused.collisions.len(), 1, "{:?}", refused.collisions);
        assert_eq!(announce_outcome(&fx.store, &new), KeyChangeOutcome::Refused);
        assert_eq!(
            fx.store
                .authorize(&new.identity_hash, &new.destination_hash),
            verdict(Decision::Allow, Rule::IdentityTrusted),
            "only the origin-aware rung knows the name hash"
        );
        assert_eq!(
            origin_verdict(&fx.store, &old),
            verdict(Decision::Allow, Rule::DestinationTrusted),
            "the bound identity's grant is untouched"
        );

        fx.store.set_collision_protection(false);
        assert_eq!(
            origin_verdict(&fx.store, &new),
            verdict(Decision::Allow, Rule::IdentityTrusted)
        );
    }

    /// An identity trusted for all destinations whose own derived destination is denied is
    /// refused when it asks, so its announce over a colliding record marks with the error
    /// line, whatever the protection setting.
    #[test]
    fn an_all_destinations_identity_with_a_denied_destination_marks_with_an_error() {
        let fx = Fixture::new("trust-key-change-all-destinations-denied");
        let surface = Arc::new(RecordingSurface::default());
        fx.store
            .attach_surface(Arc::downgrade(&surface) as Weak<dyn KnockSurface>);
        let (old, new) = trusted_then_rotated(&fx);
        fx.trust_identity(&new.identity_hash, t_epoch(4_000));
        fx.store
            .deny_destination(&fx.mesh, &new.destination_hash, None, t_epoch(4_500), false)
            .unwrap();
        let refused = origin_of(&fx.store, &new);
        assert_eq!(
            refused.verdict,
            verdict(Decision::Refuse, Rule::DestinationDenied)
        );
        assert_eq!(refused.collisions.len(), 1, "{:?}", refused.collisions);
        let outcome = announce_outcome(&fx.store, &new);
        assert_eq!(outcome, KeyChangeOutcome::Refused);

        let marked =
            fx.store
                .note_key_change(&new.identity_hash, &new.name_hash, outcome, t_epoch(5_000));

        assert_eq!(marked.len(), 1, "{marked:?}");
        assert_eq!(
            record(&fx.store, &old.destination_hash)
                .key_changed
                .map(|mark| mark.seen_identity),
            Some(new.identity_hash.clone())
        );
        let texts = surface.texts();
        assert_eq!(texts.len(), 1, "{texts:#?}");
        assert!(texts[0].starts_with("error: "), "{}", texts[0]);
        assert!(texts[0].contains("is refused when it asks"), "{}", texts[0]);
    }

    #[test]
    fn a_destination_allow_admits_in_either_collision_protection_mode() {
        let fx = Fixture::new("trust-collision-protection-destination-allow");
        let (old, new) = trusted_then_rotated(&fx);
        fx.announce(&new, t_epoch(4_000));
        fx.trust_destination(&new, t_epoch(5_000));

        for protection in [false, true] {
            fx.store.set_collision_protection(protection);
            for peer in [&old, &new] {
                let origin = origin_of(&fx.store, peer);
                assert_eq!(
                    origin.verdict,
                    verdict(Decision::Allow, Rule::DestinationTrusted),
                    "protection {protection}"
                );
                assert!(origin.collisions.is_empty(), "{:?}", origin.collisions);
            }
        }
    }

    #[test]
    fn a_presence_collision_writes_nothing_and_is_surfaced_once_per_pair() {
        let fx = Fixture::new("trust-presence-collision-no-write");
        let surface = Arc::new(RecordingSurface::default());
        fx.store
            .attach_surface(Arc::downgrade(&surface) as Weak<dyn KnockSurface>);
        fx.store
            .attach_presence(Arc::downgrade(&fx.mesh.0) as Weak<dyn InstancePresence>);
        let old = announced("alpha");
        fx.announce(&old, t_epoch(2_000));
        fx.trust_identity(&old.identity_hash, t_epoch(3_000));
        let new = announced("alpha");
        fx.announce(&new, t_epoch(4_000));
        let before = fx.file_bytes().unwrap();

        for at in [4_100, 4_200] {
            let marked = fx.store.note_key_change(
                &new.identity_hash,
                &new.name_hash,
                KeyChangeOutcome::Refused,
                t_epoch(at),
            );
            assert!(marked.is_empty(), "{marked:?}");
        }

        assert_eq!(fx.file_bytes().unwrap(), before);
        assert_eq!(surface.texts().len(), 1, "{:#?}", surface.texts());

        let stranger_instance = announced("beta");
        fx.announce(&stranger_instance, t_epoch(9_000));
        let other_stranger = announced("beta");
        fx.announce(&other_stranger, t_epoch(10_000));
        fx.store.note_key_change(
            &other_stranger.identity_hash,
            &other_stranger.name_hash,
            KeyChangeOutcome::Refused,
            t_epoch(11_000),
        );
        assert_eq!(
            surface.texts().len(),
            1,
            "two strangers sharing an instance id are the human's business only once one is trusted"
        );
    }

    /// The dedupe is keyed on the identity the peer row holds the instance under, not on
    /// the one presenting it: only that identity's own signed announces make such rows, so
    /// however many keys announce the instance the human hears of it once. A row that has
    /// aged out of the peer table is no presence at all.
    #[test]
    fn two_fresh_identities_presenting_the_same_instance_earn_one_presence_line() {
        let fx = Fixture::new("trust-presence-collision-one-line");
        let surface = Arc::new(RecordingSurface::default());
        fx.store
            .attach_surface(Arc::downgrade(&surface) as Weak<dyn KnockSurface>);
        fx.store
            .attach_presence(Arc::downgrade(&fx.mesh.0) as Weak<dyn InstancePresence>);
        let rotating = PrivateIdentity::new_from_rand(OsRng);
        let old = announced_as(rotating.clone(), "alpha");
        fx.announce(&old, t_epoch(2_000));
        fx.trust_identity(&old.identity_hash, t_epoch(3_000));
        let before = fx.file_bytes().unwrap();

        for (n, at) in [3_100, 3_200, 3_300].into_iter().enumerate() {
            let fresh = announced("alpha");
            fx.announce(&fresh, t_epoch(at));
            let marked = fx.store.note_key_change(
                &fresh.identity_hash,
                &fresh.name_hash,
                KeyChangeOutcome::Refused,
                t_epoch(at + 50),
            );
            assert!(marked.is_empty(), "{marked:?}");
            assert_eq!(
                surface.texts().len(),
                1,
                "after {} keys: {:#?}",
                n + 1,
                surface.texts()
            );
        }
        assert!(surface.texts()[0].contains(&old.identity_hash));
        assert_eq!(fx.file_bytes().unwrap(), before);

        let old_gamma = announced_as(rotating, "gamma");
        fx.announce(&old_gamma, t_epoch(2_000));
        let late = announced("gamma");
        let expired = t_epoch(2_000) + PEER_TTL;
        fx.announce(&late, expired);
        fx.store.note_key_change(
            &late.identity_hash,
            &late.name_hash,
            KeyChangeOutcome::Refused,
            expired,
        );
        assert_eq!(
            surface.texts().len(),
            1,
            "a row that has aged out of the peer table is no presence"
        );
    }

    /// After the line that names the old key as the recorded identity and the new one as
    /// the presenter, the old key heard again is not a fresh collision with the roles
    /// swapped: the pair has been told once.
    #[test]
    fn the_old_key_heard_again_after_a_rotation_line_earns_no_second_line() {
        let fx = Fixture::new("trust-presence-collision-role-inverted");
        let surface = Arc::new(RecordingSurface::default());
        fx.store
            .attach_surface(Arc::downgrade(&surface) as Weak<dyn KnockSurface>);
        fx.store
            .attach_presence(Arc::downgrade(&fx.mesh.0) as Weak<dyn InstancePresence>);
        let old = announced("alpha");
        fx.announce(&old, t_epoch(2_000));
        fx.trust_identity(&old.identity_hash, t_epoch(3_000));
        let new = announced("alpha");
        fx.announce(&new, t_epoch(4_000));
        fx.trust_identity(&new.identity_hash, t_epoch(4_200));
        fx.store.note_key_change(
            &new.identity_hash,
            &new.name_hash,
            KeyChangeOutcome::Served,
            t_epoch(4_500),
        );
        assert_eq!(surface.texts().len(), 1, "{:#?}", surface.texts());

        fx.announce(&old, t_epoch(5_000));
        let marked = fx.store.note_key_change(
            &old.identity_hash,
            &old.name_hash,
            KeyChangeOutcome::Served,
            t_epoch(5_100),
        );

        assert!(marked.is_empty(), "{marked:?}");
        let texts = surface.texts();
        assert_eq!(texts.len(), 1, "{texts:#?}");
        assert!(texts[0].contains(&old.identity_hash), "{}", texts[0]);
        assert!(texts[0].contains(&new.identity_hash), "{}", texts[0]);
    }

    #[test]
    fn a_denied_records_line_says_the_old_key_stays_refused() {
        let fx = Fixture::new("trust-key-change-denied-record-text");
        let surface = Arc::new(RecordingSurface::default());
        fx.store
            .attach_surface(Arc::downgrade(&surface) as Weak<dyn KnockSurface>);
        let (old, new) = trusted_then_rotated(&fx);
        fx.store
            .seed_deny(&fx.mesh, &old.destination_hash, t_epoch(4_000))
            .unwrap();

        let marked = fx.store.note_key_change(
            &new.identity_hash,
            &new.name_hash,
            KeyChangeOutcome::Refused,
            t_epoch(5_000),
        );

        assert_eq!(marked.len(), 1, "{marked:?}");
        assert!(marked[0].denied);
        let texts = surface.texts();
        assert_eq!(texts.len(), 1, "{texts:#?}");
        let text = &texts[0];
        assert!(text.starts_with("error: "), "{text}");
        assert!(text.contains("the old key stays refused"), "{text}");
        assert!(!text.contains("grant stays"), "{text}");
        assert!(text.contains("presented under"), "{text}");
        assert!(
            text.contains(&format!(".mesh access block user {}", new.identity_hash)),
            "{text}"
        );
    }

    #[test]
    fn a_presence_collision_between_two_all_destinations_identities_is_a_warning() {
        let fx = Fixture::new("trust-presence-collision-warning");
        let surface = Arc::new(RecordingSurface::default());
        fx.store
            .attach_surface(Arc::downgrade(&surface) as Weak<dyn KnockSurface>);
        fx.store
            .attach_presence(Arc::downgrade(&fx.mesh.0) as Weak<dyn InstancePresence>);
        let rotating = PrivateIdentity::new_from_rand(OsRng);
        let old = announced_as(rotating.clone(), "alpha");
        fx.announce(&old, t_epoch(2_000));
        fx.trust_identity(&old.identity_hash, t_epoch(3_000));
        let new = announced("alpha");
        fx.announce(&new, t_epoch(4_000));
        fx.trust_identity(&new.identity_hash, t_epoch(5_000));
        let outcome = announce_outcome(&fx.store, &new);
        assert_eq!(outcome, KeyChangeOutcome::Served);

        let marked =
            fx.store
                .note_key_change(&new.identity_hash, &new.name_hash, outcome, t_epoch(4_500));

        assert!(marked.is_empty(), "{marked:?}");
        let texts = surface.texts();
        assert_eq!(texts.len(), 1, "{texts:#?}");
        let text = &texts[0];
        assert!(text.starts_with("warning: "), "{text}");
        assert!(text.contains(&old.identity_hash), "{text}");
        assert!(text.contains(&new.identity_hash), "{text}");
        assert!(text.contains("nothing is marked"), "{text}");
        assert!(
            text.contains(&format!(".mesh access block user {}", new.identity_hash)),
            "{text}"
        );
        assert_eq!(
            origin_verdict(&fx.store, &new),
            verdict(Decision::Allow, Rule::IdentityTrusted)
        );

        let old_beta = announced_as(rotating, "beta");
        fx.announce(&old_beta, t_epoch(7_000));
        let new_beta = announced("beta");
        fx.announce(&new_beta, t_epoch(8_000));
        fx.trust_destination(&new_beta, t_epoch(9_000));
        assert!(
            fx.store
                .note_key_change(
                    &new_beta.identity_hash,
                    &new_beta.name_hash,
                    KeyChangeOutcome::Refused,
                    t_epoch(10_000)
                )
                .is_empty()
        );
        assert_eq!(
            surface.texts().len(),
            1,
            "an identity holding its own record for the instance is not a presence collision"
        );
    }

    /// Whatever the list holds of the presenter, its instance and the peer table,
    /// `authorize_origin_at` pairs identity changed only with a refusal: the owner line
    /// and the dispatcher's refusal path both rely on it.
    #[test]
    fn an_identity_change_is_never_allowed() {
        #[derive(Debug, Clone, Copy)]
        enum Standing {
            Unknown,
            Blocked,
            TrustedForAll,
            TrustedForSome,
        }
        #[derive(Debug, Clone, Copy)]
        enum Presented {
            Trusted,
            Denied,
            Absent,
        }
        let mut cases = Vec::new();
        for standing in [
            Standing::Unknown,
            Standing::Blocked,
            Standing::TrustedForAll,
            Standing::TrustedForSome,
        ] {
            for presented in [Presented::Trusted, Presented::Denied, Presented::Absent] {
                for collision in [false, true] {
                    for protection in [false, true] {
                        for presence in [false, true] {
                            cases.push((standing, presented, collision, protection, presence));
                        }
                    }
                }
            }
        }
        let mut changed_by_record = 0;
        let mut changed_by_presence = 0;
        for (standing, presented, collision, protection, presence) in cases {
            let case = format!(
                "{standing:?} {presented:?} collision={collision} protection={protection} \
                 presence={presence}"
            );
            let fx = Fixture::new("trust-identity-change-refuses");
            fx.store
                .attach_presence(Arc::downgrade(&fx.mesh.0) as Weak<dyn InstancePresence>);
            fx.store.set_collision_protection(protection);
            if presence {
                let holder = announced("alpha");
                fx.announce(&holder, t_epoch(2_000));
                fx.trust_identity(&holder.identity_hash, t_epoch(3_000));
            }
            if collision {
                let bound = announced("alpha");
                fx.announce(&bound, t_epoch(2_000));
                fx.trust_destination(&bound, t_epoch(3_000));
            }
            let identity = PrivateIdentity::new_from_rand(OsRng);
            let presenter = announced_as(identity.clone(), "alpha");
            let sibling = announced_as(identity, "beta");
            fx.announce(&presenter, t_epoch(2_500));
            fx.announce(&sibling, t_epoch(2_500));
            match presented {
                Presented::Trusted => {
                    fx.trust_destination(&presenter, t_epoch(3_000));
                }
                Presented::Denied => {
                    fx.store
                        .deny_destination(
                            &fx.mesh,
                            &presenter.destination_hash,
                            None,
                            t_epoch(3_000),
                            false,
                        )
                        .unwrap();
                }
                Presented::Absent => {}
            }
            match standing {
                Standing::Unknown => {}
                Standing::Blocked => {
                    fx.store
                        .block_identity(&fx.mesh, &presenter.identity_hash, None, t_epoch(3_000))
                        .unwrap();
                }
                Standing::TrustedForAll => {
                    fx.trust_identity(&presenter.identity_hash, t_epoch(3_000));
                }
                Standing::TrustedForSome => {
                    fx.trust_destination(&sibling, t_epoch(3_000));
                }
            }

            let origin = fx.store.authorize_origin_at(
                &parse_hash(&presenter.identity_hash).unwrap(),
                &decode_name_hash(&presenter.name_hash).unwrap(),
                t_epoch(3_500),
            );

            if origin.verdict.rule == Rule::IdentityChanged {
                assert_eq!(origin.verdict.decision, Decision::Refuse, "{case}");
                if origin.collisions.is_empty() {
                    changed_by_presence += 1;
                } else {
                    changed_by_record += 1;
                }
            }
        }
        assert_eq!(
            changed_by_record, 10,
            "identity changed over a colliding record"
        );
        assert_eq!(changed_by_presence, 1, "identity changed over a presence");
    }

    /// The owner line and the refusal taxonomy both read the decision and rule together,
    /// so an allow paired with an identity change would mis-answer both.
    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "an identity change is always a refusal")]
    fn marking_an_allowed_identity_change_is_a_debug_assertion_failure() {
        let fx = Fixture::new("trust-allowed-identity-change-mark");
        let presenter = announced("alpha");
        let judgement = OriginJudgement {
            origin: OriginVerdict {
                verdict: verdict(Decision::Allow, Rule::IdentityChanged),
                destination: parse_hash(&presenter.destination_hash).unwrap(),
                collisions: Vec::new(),
            },
            trust: &fx.store,
            now: t_epoch(3_000),
            mark: Mark::OnKeyChange,
        };
        judgement.mark(&presenter.identity_hash, &presenter.name_hash);
    }

    /// The presence rung of `authorize_origin`: under collision protection an identity
    /// trusted for all destinations that presents an instance the peer table holds under
    /// another such identity is refused by identity changed, with no record collisions to
    /// report. The grant alone still allows, the refusal earns one `error:` line naming
    /// both identities and `.mesh trust <new destination>`, nothing is marked or written,
    /// the destination allow then admits, and protection off serves as before. The old
    /// key, first heard, is the instance's holder and is judged by its grant alone.
    #[test]
    fn collision_protection_refuses_a_presence_detected_rotation_of_an_identity_trusted_for_all() {
        let fx = Fixture::new("trust-presence-collision-protected");
        let surface = Arc::new(RecordingSurface::default());
        fx.store
            .attach_surface(Arc::downgrade(&surface) as Weak<dyn KnockSurface>);
        fx.store
            .attach_presence(Arc::downgrade(&fx.mesh.0) as Weak<dyn InstancePresence>);
        fx.store.set_collision_protection(true);
        let old = announced("alpha");
        fx.announce(&old, t_epoch(2_000));
        fx.trust_identity(&old.identity_hash, t_epoch(3_000));
        let new = announced("alpha");
        assert_eq!(new.name_hash, old.name_hash);
        fx.announce(&new, t_epoch(4_000));
        fx.trust_identity(&new.identity_hash, t_epoch(5_000));
        let before = fx.file_bytes().unwrap();
        let identity = parse_hash(&new.identity_hash).unwrap();
        let name_hash = decode_name_hash(&new.name_hash).unwrap();

        let origin = fx
            .store
            .authorize_origin_at(&identity, &name_hash, t_epoch(4_500));
        assert_eq!(
            origin.verdict,
            verdict(Decision::Refuse, Rule::IdentityChanged)
        );
        assert!(origin.collisions.is_empty(), "{:?}", origin.collisions);
        assert_eq!(
            fx.store
                .authorize(&new.identity_hash, &new.destination_hash),
            verdict(Decision::Allow, Rule::IdentityTrusted),
            "the grant alone still allows what the node sends"
        );
        assert_eq!(
            fx.store
                .authorize_origin_at(
                    &parse_hash(&old.identity_hash).unwrap(),
                    &name_hash,
                    t_epoch(4_500)
                )
                .verdict,
            verdict(Decision::Allow, Rule::IdentityTrusted),
            "the old key's row was heard first, so it is the holder and never refused by this rung"
        );

        let marked = fx.store.note_key_change(
            &new.identity_hash,
            &new.name_hash,
            KeyChangeOutcome::Refused,
            t_epoch(4_500),
        );
        assert!(marked.is_empty(), "{marked:?}");
        let texts = surface.texts();
        assert_eq!(texts.len(), 1, "{texts:#?}");
        let text = &texts[0];
        assert!(text.starts_with("error: "), "{text}");
        assert!(text.contains(&old.identity_hash), "{text}");
        assert!(text.contains(&new.identity_hash), "{text}");
        assert!(text.contains("is refused when it asks"), "{text}");
        assert!(text.contains("nothing is marked"), "{text}");
        assert!(text.contains("presented under"), "{text}");
        assert!(!text.contains("announced under"), "{text}");
        assert!(
            text.contains(&format!(
                ".mesh access trust session {}; otherwise .mesh access block user {}",
                new.destination_hash, new.identity_hash
            )),
            "{text}"
        );
        assert_eq!(fx.file_bytes().unwrap(), before, "nothing is written");
        assert!(
            fx.store
                .records()
                .iter()
                .all(|record| record.key_changed.is_none()),
            "{:#?}",
            fx.store.records()
        );

        fx.store.set_collision_protection(false);
        assert_eq!(
            fx.store
                .authorize_origin_at(&identity, &name_hash, t_epoch(4_500))
                .verdict,
            verdict(Decision::Allow, Rule::IdentityTrusted),
            "protection off serves the identity allow"
        );
        fx.store.set_collision_protection(true);

        assert_eq!(
            fx.trust_destination(&new, t_epoch(6_000)),
            TrustChange::Added
        );
        assert_eq!(
            fx.store
                .authorize_origin_at(&identity, &name_hash, t_epoch(6_500))
                .verdict,
            verdict(Decision::Allow, Rule::DestinationTrusted),
            "the human trusting the new destination admits it under protection"
        );
        assert_eq!(surface.texts().len(), 1, "{:#?}", surface.texts());
    }

    /// `InstancePresence` that counts how often the store consults it.
    struct CountingPresence(Arc<PeerTable>, AtomicUsize);

    impl InstancePresence for CountingPresence {
        fn heard_rows(&self, name_hash: &str, now: SystemTime) -> Vec<PresenceRow> {
            self.1.fetch_add(1, Ordering::SeqCst);
            self.0.heard_rows(name_hash, now)
        }
    }

    /// The presence rung costs a peer table scan, so `authorize_origin` pays it only for
    /// an identity-allow verdict under collision protection: a stranger (default closed),
    /// a destination allow and a blocked identity never reach the table, and with
    /// protection off neither does the identity allow.
    #[test]
    fn authorize_origin_consults_the_peer_table_only_for_an_identity_allow_under_protection() {
        let fx = Fixture::new("trust-presence-rung-is-identity-allow-only");
        let presence = Arc::new(CountingPresence(fx.mesh.0.clone(), AtomicUsize::new(0)));
        fx.store
            .attach_presence(Arc::downgrade(&presence) as Weak<dyn InstancePresence>);
        let old = announced("alpha");
        fx.announce(&old, t_epoch(4_000));
        fx.trust_identity(&old.identity_hash, t_epoch(4_000));
        let new = announced("alpha");
        fx.announce(&new, t_epoch(4_100));
        let identity = parse_hash(&new.identity_hash).unwrap();
        let name_hash = decode_name_hash(&new.name_hash).unwrap();
        let origin = |now| {
            fx.store
                .authorize_origin_at(&identity, &name_hash, now)
                .verdict
        };
        let scans = || presence.1.load(Ordering::SeqCst);

        fx.store.set_collision_protection(true);
        assert_eq!(
            origin(t_epoch(4_500)),
            verdict(Decision::Refuse, Rule::DefaultClosed)
        );
        assert_eq!(scans(), 0, "a stranger is not judged against the table");

        fx.trust_identity(&new.identity_hash, t_epoch(5_000));
        fx.store.set_collision_protection(false);
        assert_eq!(
            origin(t_epoch(5_500)),
            verdict(Decision::Allow, Rule::IdentityTrusted)
        );
        assert_eq!(scans(), 0, "protection off never reads the table");

        fx.store.set_collision_protection(true);
        assert_eq!(
            origin(t_epoch(5_500)),
            verdict(Decision::Refuse, Rule::IdentityChanged)
        );
        assert_eq!(
            scans(),
            1,
            "the identity allow under protection is the one rung that scans"
        );

        assert_eq!(
            fx.trust_destination(&new, t_epoch(6_000)),
            TrustChange::Added
        );
        assert_eq!(
            origin(t_epoch(6_500)),
            verdict(Decision::Allow, Rule::DestinationTrusted)
        );
        assert_eq!(
            scans(),
            1,
            "a destination allow is not judged against the table"
        );

        fx.store
            .block_identity(&fx.mesh, &new.identity_hash, None, t_epoch(7_000))
            .unwrap();
        assert_eq!(
            origin(t_epoch(7_500)),
            verdict(Decision::Refuse, Rule::IdentityBlocked)
        );
        assert_eq!(
            scans(),
            1,
            "a blocked identity is not judged against the table"
        );
    }

    /// The presence rung's memo is of a refusal, not a guess: before the rung has refused
    /// anyone, with the old row aged past `PEER_TTL`, the presenter is admitted. The
    /// verdict that refuses it over the live row arms the memo by itself, before any owner
    /// line, so the refusal outlives the old row: still identity changed at `+PEER_TTL`.
    /// The old key, first heard, is never refused. Untrusting the holder admits the
    /// presenter while it lasts, since the memo refuses only for a holder still trusted for
    /// all destinations, and re-trusting the holder refuses again from the same memo;
    /// blocking the holder or the presenter clears the memo, so once unblocked and
    /// re-trusted the presenter is admitted until the rung refuses it over a live row
    /// again. Trusting the presenter's destination admits it regardless. Judging writes
    /// nothing and marks nothing throughout.
    #[test]
    fn a_presence_refusal_outlives_the_old_row_from_the_refusal_itself() {
        let fx = Fixture::new("trust-presence-refusal-outlives-row");
        let surface = Arc::new(RecordingSurface::default());
        fx.store
            .attach_surface(Arc::downgrade(&surface) as Weak<dyn KnockSurface>);
        fx.store.set_collision_protection(true);
        let old = announced("alpha");
        fx.announce(&old, t_epoch(2_000));
        fx.trust_identity(&old.identity_hash, t_epoch(3_000));
        let new = announced("alpha");
        assert_eq!(new.name_hash, old.name_hash);
        fx.announce(&new, t_epoch(4_000));
        fx.trust_identity(&new.identity_hash, t_epoch(5_000));
        let before = fx.file_bytes().unwrap();
        let name_hash = decode_name_hash(&new.name_hash).unwrap();
        let origin = |peer: &Announced, now| {
            fx.store
                .authorize_origin_at(&parse_hash(&peer.identity_hash).unwrap(), &name_hash, now)
                .verdict
        };
        let aged_out = t_epoch(4_000) + PEER_TTL;

        assert_eq!(
            origin(&new, t_epoch(4_500)),
            verdict(Decision::Allow, Rule::IdentityTrusted),
            "no peer table attached: nothing to consult, the identity allow stands"
        );

        fx.store
            .attach_presence(Arc::downgrade(&fx.mesh.0) as Weak<dyn InstancePresence>);
        assert_eq!(
            origin(&new, aged_out),
            verdict(Decision::Allow, Rule::IdentityTrusted),
            "nobody refused yet and both rows aged out: nothing is remembered"
        );
        assert_eq!(
            origin(&new, t_epoch(4_500)),
            verdict(Decision::Refuse, Rule::IdentityChanged),
            "the old row is live at 4 500 s"
        );
        assert_eq!(
            origin(&old, t_epoch(4_500)),
            verdict(Decision::Allow, Rule::IdentityTrusted),
            "the old key was heard first: the holder is never refused by this rung"
        );
        assert_eq!(
            origin(&new, aged_out),
            verdict(Decision::Refuse, Rule::IdentityChanged),
            "the refusal armed the memo before any line was offered"
        );
        assert!(surface.texts().is_empty(), "{:#?}", surface.texts());

        assert!(
            fx.store
                .note_key_change(
                    &new.identity_hash,
                    &new.name_hash,
                    KeyChangeOutcome::Refused,
                    t_epoch(4_500),
                )
                .is_empty(),
            "nothing is marked"
        );
        assert_eq!(surface.texts().len(), 1, "{:#?}", surface.texts());
        assert_eq!(
            origin(&new, aged_out),
            verdict(Decision::Refuse, Rule::IdentityChanged),
            "the refusal outlives the old row"
        );
        assert_eq!(
            origin(&old, aged_out),
            verdict(Decision::Allow, Rule::IdentityTrusted),
            "the memo never refuses the holder it names"
        );
        assert_eq!(fx.file_bytes().unwrap(), before, "judging writes nothing");

        fx.store
            .untrust_identity(&fx.mesh, &old.identity_hash, false)
            .unwrap();
        assert_eq!(
            origin(&new, aged_out),
            verdict(Decision::Allow, Rule::IdentityTrusted),
            "the holder no longer trusted for all destinations: the memo refuses nobody"
        );
        fx.trust_identity(&old.identity_hash, t_epoch(5_200));
        assert_eq!(
            origin(&new, aged_out),
            verdict(Decision::Refuse, Rule::IdentityChanged),
            "untrusting cleared no memo; the holder trusted again, it refuses again"
        );

        fx.store
            .block_identity(&fx.mesh, &old.identity_hash, None, t_epoch(5_300))
            .unwrap();
        assert_eq!(
            origin(&new, aged_out),
            verdict(Decision::Allow, Rule::IdentityTrusted),
            "blocking the holder admits the presenter"
        );
        fx.store
            .unblock_identity(&fx.mesh, &old.identity_hash, false)
            .unwrap();
        fx.trust_identity(&old.identity_hash, t_epoch(5_400));
        assert_eq!(
            origin(&new, aged_out),
            verdict(Decision::Allow, Rule::IdentityTrusted),
            "blocking the holder cleared the memo: trusted again, it refuses nothing until the \
             rung refuses over a live row again"
        );
        assert_eq!(
            origin(&new, t_epoch(4_500)),
            verdict(Decision::Refuse, Rule::IdentityChanged),
            "the live row refuses and arms the memo again"
        );
        assert_eq!(
            origin(&new, aged_out),
            verdict(Decision::Refuse, Rule::IdentityChanged)
        );

        fx.store
            .block_identity(&fx.mesh, &new.identity_hash, None, t_epoch(5_500))
            .unwrap();
        assert_eq!(
            origin(&new, t_epoch(4_500)),
            verdict(Decision::Refuse, Rule::IdentityBlocked)
        );
        assert_eq!(
            origin(&old, t_epoch(4_500)),
            verdict(Decision::Allow, Rule::IdentityTrusted),
            "the holder is admitted whatever becomes of the presenter"
        );
        fx.store
            .unblock_identity(&fx.mesh, &new.identity_hash, false)
            .unwrap();
        fx.trust_identity(&new.identity_hash, t_epoch(5_600));
        assert_eq!(
            origin(&new, aged_out),
            verdict(Decision::Allow, Rule::IdentityTrusted),
            "blocking the presenter cleared the memo too: unblocked and trusted again, it is \
             admitted with the old row gone"
        );
        assert_eq!(
            origin(&new, t_epoch(4_500)),
            verdict(Decision::Refuse, Rule::IdentityChanged),
            "and refused over the live row again"
        );

        assert_eq!(
            fx.trust_destination(&new, t_epoch(6_000)),
            TrustChange::Added
        );
        assert_eq!(
            origin(&new, aged_out),
            verdict(Decision::Allow, Rule::DestinationTrusted),
            "the human trusting the new destination admits it under protection"
        );
        assert_eq!(surface.texts().len(), 1, "{:#?}", surface.texts());
        assert!(
            fx.store
                .records()
                .iter()
                .all(|record| record.key_changed.is_none()),
            "{:#?}",
            fx.store.records()
        );
    }

    /// The memos and their insertion order stay in step across the `PRESENCE_SURFACED_CAP`
    /// eviction: a memo evicted from the oldest end is gone with who it had told, a
    /// remembered one still names its holder, the order names no instance without a memo,
    /// and the shared-line pairs are bounded the same way on their own.
    #[test]
    fn remembered_presence_pairs_and_their_index_evict_together_at_the_cap() {
        let holder = fake_hash(0x11);
        let presenter = fake_hash(0x22);
        let mut state = State::default();
        state.file.identities.insert(
            holder.clone(),
            identity_entry(t_epoch(1_000), t_epoch(1_000), true),
        );
        let instance = |n: usize| format!("instance-{n}");

        state.remember_refusal(&instance(0), &holder, &presenter);
        state.remember_refusal(&instance(0), &presenter, &holder);
        assert_eq!(
            state.presence_memos.get(&instance(0)),
            Some(&PresenceMemo {
                holder: holder.clone(),
                refused: BTreeSet::from([presenter.clone(), holder.clone()]),
                told: BTreeSet::new(),
            }),
            "a standing memo keeps its holder, whoever is refused later"
        );
        assert_eq!(state.presence_memo_order.len(), 1);
        assert!(state.tell_presence_line(&instance(0), &presenter));
        assert!(
            !state.tell_presence_line(&instance(0), &presenter),
            "a presenter is told once per instance"
        );
        assert!(
            !state.tell_presence_line(&instance(1), &presenter),
            "no memo, nothing to be told of"
        );

        for n in 1..=PRESENCE_SURFACED_CAP {
            state.remember_refusal(&instance(n), &holder, &presenter);
        }
        assert_eq!(state.presence_memos.len(), PRESENCE_SURFACED_CAP);
        assert_eq!(state.presence_memo_order.len(), PRESENCE_SURFACED_CAP);
        assert!(
            !state.presence_memos.contains_key(&instance(0)),
            "the oldest memo was evicted"
        );
        assert!(
            !state.tell_presence_line(&instance(0), &presenter),
            "the evicted memo took who it told with it"
        );
        assert_eq!(
            state
                .presence_memos
                .get(&instance(1))
                .map(|memo| &memo.holder),
            Some(&holder),
            "the next-oldest memo still names its holder"
        );
        assert_eq!(
            state
                .presence_memos
                .get(&instance(PRESENCE_SURFACED_CAP))
                .map(|memo| &memo.holder),
            Some(&holder),
            "and so does the newest"
        );
        assert!(
            state
                .presence_memo_order
                .iter()
                .all(|instance| state.presence_memos.contains_key(instance))
        );
        state.remember_refusal(&instance(0), &holder, &presenter);
        assert!(
            state.tell_presence_line(&instance(0), &presenter),
            "an evicted instance armed again tells its line again"
        );
        assert!(!state.presence_memos.contains_key(&instance(1)));
        assert_eq!(state.presence_memo_order.len(), PRESENCE_SURFACED_CAP);

        assert!(state.remember_shared_line((instance(0), holder.clone())));
        assert!(
            !state.remember_shared_line((instance(0), holder.clone())),
            "a shared line is told once per pair"
        );
        for n in 1..=PRESENCE_SURFACED_CAP {
            assert!(state.remember_shared_line((instance(n), holder.clone())));
        }
        assert_eq!(state.presence_surfaced.len(), PRESENCE_SURFACED_CAP);
        assert_eq!(state.presence_surfaced_order.len(), PRESENCE_SURFACED_CAP);
        assert!(
            state.remember_shared_line((instance(0), holder)),
            "the oldest pair was evicted and can be told again"
        );
    }

    /// The instances holding a presence memo, oldest first.
    fn memo_order(state: &State) -> Vec<String> {
        state.presence_memo_order.iter().cloned().collect()
    }

    /// The `(name hash, holder)` pairs whose shared line was told, oldest first.
    fn shared_line_order(state: &State) -> Vec<(String, String)> {
        state.presence_surfaced_order.iter().cloned().collect()
    }

    /// A standing memo refused again keeps its holder and its place, so it is still the
    /// first to go; at exactly the cap nothing goes, and one more evicts the oldest alone.
    #[test]
    fn a_standing_presence_memo_keeps_its_place_and_one_past_the_cap_evicts_the_oldest() {
        let holder = fake_hash(0x11);
        let presenter = fake_hash(0x22);
        let other = fake_hash(0x33);
        let mut state = State::default();
        let instance = |n: usize| format!("instance-{n}");

        for n in 0..PRESENCE_SURFACED_CAP {
            state.remember_refusal(&instance(n), &holder, &presenter);
        }
        state.remember_refusal(&instance(0), &other, &other);
        assert_eq!(
            state.presence_memos.get(&instance(0)),
            Some(&PresenceMemo {
                holder: holder.clone(),
                refused: BTreeSet::from([presenter.clone(), other.clone()]),
                told: BTreeSet::new(),
            }),
            "the memo refused again keeps its holder and adds the refused"
        );
        let order = memo_order(&state);
        assert_eq!(
            order.len(),
            PRESENCE_SURFACED_CAP,
            "nothing goes at the cap"
        );
        assert_eq!(
            order[..2],
            [instance(0), instance(1)],
            "refusing again leaves the memo's place"
        );

        state.remember_refusal(&instance(PRESENCE_SURFACED_CAP), &holder, &presenter);
        let order = memo_order(&state);
        assert_eq!(order.len(), PRESENCE_SURFACED_CAP);
        assert_eq!(
            order[0],
            instance(1),
            "one past the cap evicts the oldest and only it"
        );
        assert!(!state.presence_memos.contains_key(&instance(0)));
        assert!(state.presence_memos.contains_key(&instance(1)));
    }

    /// A pair told again is refused without moving, so it is still the first to go; at
    /// exactly the cap nothing goes, and one more evicts the oldest alone.
    #[test]
    fn a_shared_line_told_again_keeps_its_place_and_one_past_the_cap_evicts_the_oldest() {
        let holder = fake_hash(0x11);
        let mut state = State::default();
        let pair = |n: usize| (format!("instance-{n}"), holder.clone());

        for n in 0..PRESENCE_SURFACED_CAP {
            assert!(state.remember_shared_line(pair(n)));
        }
        assert!(
            !state.remember_shared_line(pair(0)),
            "the oldest pair is still held at the cap"
        );
        let order = shared_line_order(&state);
        assert_eq!(order.len(), PRESENCE_SURFACED_CAP);
        assert_eq!(
            order[..2],
            [pair(0), pair(1)],
            "telling a pair again leaves its place"
        );

        assert!(state.remember_shared_line(pair(PRESENCE_SURFACED_CAP)));
        let order = shared_line_order(&state);
        assert_eq!(order.len(), PRESENCE_SURFACED_CAP);
        assert_eq!(
            order[0],
            pair(1),
            "one past the cap evicts the oldest and only it"
        );
        assert!(!state.remember_shared_line(pair(1)));
        assert!(state.remember_shared_line(pair(0)));
    }

    /// Blocking an identity leaves the other memos in their order, so the next to go past
    /// the cap is the oldest survivor.
    #[test]
    fn forgetting_the_memos_naming_an_identity_keeps_the_survivors_in_order() {
        let kept = fake_hash(0x11);
        let presenter = fake_hash(0x22);
        let blocked = fake_hash(0x44);
        let mut state = State::default();
        let instance = |n: usize| format!("instance-{n}");

        state.remember_refusal(&instance(0), &blocked, &presenter);
        state.remember_refusal(&instance(1), &kept, &presenter);
        state.remember_refusal(&instance(2), &kept, &blocked);
        state.remember_refusal(&instance(3), &kept, &presenter);
        state.remember_refusal(&instance(4), &blocked, &presenter);
        state.forget_presence_memos_naming(&blocked);
        assert_eq!(memo_order(&state), [instance(1), instance(3)]);

        let filled = PRESENCE_SURFACED_CAP + 3;
        for n in 5..filled {
            state.remember_refusal(&instance(n), &kept, &presenter);
        }
        assert_eq!(memo_order(&state).len(), PRESENCE_SURFACED_CAP);
        assert!(state.presence_memos.contains_key(&instance(1)));

        state.remember_refusal(&instance(filled), &kept, &presenter);
        let order = memo_order(&state);
        assert_eq!(order.len(), PRESENCE_SURFACED_CAP);
        assert_eq!(order[0], instance(3), "the oldest survivor went first");
        assert!(!state.presence_memos.contains_key(&instance(1)));
        assert!(state.presence_memos.contains_key(&instance(3)));
    }

    /// A forgotten memo leaves no place behind: refilled to the cap nothing goes, and one
    /// more evicts the oldest memo still held.
    #[test]
    fn a_forgotten_presence_memo_leaves_no_place_in_the_order() {
        let holder = fake_hash(0x11);
        let presenter = fake_hash(0x22);
        let mut state = State::default();
        let instance = |n: usize| format!("instance-{n}");

        for n in 0..PRESENCE_SURFACED_CAP {
            state.remember_refusal(&instance(n), &holder, &presenter);
        }
        state.forget_presence_memo(&instance(1));
        assert!(!state.presence_memos.contains_key(&instance(1)));
        assert_eq!(memo_order(&state).len(), PRESENCE_SURFACED_CAP - 1);

        state.remember_refusal(&instance(PRESENCE_SURFACED_CAP), &holder, &presenter);
        assert_eq!(memo_order(&state).len(), PRESENCE_SURFACED_CAP);
        assert!(state.presence_memos.contains_key(&instance(0)));

        state.remember_refusal(&instance(PRESENCE_SURFACED_CAP + 1), &holder, &presenter);
        let order = memo_order(&state);
        assert_eq!(order.len(), PRESENCE_SURFACED_CAP);
        assert_eq!(order[0], instance(2));
        assert!(!state.presence_memos.contains_key(&instance(0)));
    }

    /// A shared line rolled back leaves no place behind: refilled to the cap nothing goes,
    /// and one more evicts the oldest pair still held.
    #[test]
    fn a_rolled_back_shared_line_leaves_no_place_in_the_order() {
        let holder = fake_hash(0x11);
        let presenter = fake_hash(0x22);
        let mut state = State::default();
        let pair = |n: usize| (format!("instance-{n}"), holder.clone());

        for n in 0..PRESENCE_SURFACED_CAP {
            assert!(state.remember_shared_line(pair(n)));
        }
        let line = PresenceLine {
            old_destination: fake_hash(0x33),
            old_identity: holder.clone(),
            remembered: true,
            told: false,
        };
        state.forget_presence(&pair(1).0, &presenter, &line);
        assert_eq!(shared_line_order(&state).len(), PRESENCE_SURFACED_CAP - 1);

        assert!(state.remember_shared_line(pair(PRESENCE_SURFACED_CAP)));
        assert_eq!(shared_line_order(&state).len(), PRESENCE_SURFACED_CAP);
        assert_eq!(shared_line_order(&state)[0], pair(0));

        assert!(state.remember_shared_line(pair(PRESENCE_SURFACED_CAP + 1)));
        let order = shared_line_order(&state);
        assert_eq!(order.len(), PRESENCE_SURFACED_CAP);
        assert_eq!(order[0], pair(2));
        assert!(state.remember_shared_line(pair(1)));
    }

    #[test]
    fn a_record_on_disk_outranks_a_session_record_of_the_same_destination() {
        let tmp = TempDir::new("trust-disk-outranks-session");
        let peers = PeerTable::load(tmp.path.join("peers.json"), t_epoch(1_000)).unwrap();
        let (destination, on_disk, for_session) =
            (fake_hash(0x11), fake_hash(0x22), fake_hash(0x33));
        let bound_to = |identity: &str| DestinationEntry {
            identity: identity.to_string(),
            added_at: Stamp::new(t_epoch(1_000)),
            last_seen_at: Stamp::new(t_epoch(1_000)),
            label: None,
            note: None,
            key_changed: None,
        };
        let mut state = State::default();
        state
            .file
            .destinations
            .insert(destination.clone(), bound_to(&on_disk));
        state
            .session_destinations
            .insert(destination.clone(), bound_to(&for_session));

        assert_eq!(
            state.authorize(&on_disk, &destination),
            verdict(Decision::Allow, Rule::DestinationTrusted)
        );
        assert_eq!(
            state.authorize(&for_session, &destination),
            verdict(Decision::Refuse, Rule::DefaultClosed)
        );
        assert_eq!(
            resolve_identity(&state.file, &state, &peers, &destination),
            Some(on_disk)
        );
    }

    /// A presence-only rotation is refused by the verdict alone; the line it earns is
    /// deduped once per (instance, recorded identity) while the refusal itself holds for
    /// every request, and the dedupe is shared with the protection-off warning, so
    /// flipping the setting after the line was earned restates nothing.
    #[test]
    fn a_presence_refusal_holds_per_request_while_its_line_is_earned_once() {
        let fx = Fixture::new("trust-probe-presence-refusal-holds");
        let surface = Arc::new(RecordingSurface::default());
        fx.store
            .attach_surface(Arc::downgrade(&surface) as Weak<dyn KnockSurface>);
        fx.store
            .attach_presence(Arc::downgrade(&fx.mesh.0) as Weak<dyn InstancePresence>);
        fx.store.set_collision_protection(true);
        let old = announced("alpha");
        fx.announce(&old, t_epoch(2_000));
        fx.trust_identity(&old.identity_hash, t_epoch(3_000));
        let new = announced("alpha");
        fx.announce(&new, t_epoch(4_000));
        fx.trust_identity(&new.identity_hash, t_epoch(5_000));
        let identity = parse_hash(&new.identity_hash).unwrap();
        let name_hash = decode_name_hash(&new.name_hash).unwrap();

        for round in 0..3 {
            let origin =
                fx.store
                    .authorize_origin_at(&identity, &name_hash, t_epoch(4_500 + round));
            assert_eq!(
                origin.verdict,
                verdict(Decision::Refuse, Rule::IdentityChanged),
                "round {round}"
            );
            assert!(
                fx.store
                    .note_key_change(
                        &new.identity_hash,
                        &new.name_hash,
                        KeyChangeOutcome::Refused,
                        t_epoch(4_500 + round),
                    )
                    .is_empty(),
                "round {round}: nothing is marked"
            );
        }
        let texts = surface.texts();
        assert_eq!(texts.len(), 1, "one line for three refusals: {texts:#?}");
        assert!(texts[0].starts_with("error: "), "{}", texts[0]);

        fx.store.set_collision_protection(false);
        assert!(
            fx.store
                .note_key_change(
                    &new.identity_hash,
                    &new.name_hash,
                    KeyChangeOutcome::Served,
                    t_epoch(4_600),
                )
                .is_empty()
        );
        assert_eq!(
            surface.texts().len(),
            1,
            "the served variant shares the dedupe: {:#?}",
            surface.texts()
        );
    }

    /// The served presence line, the one `mesh.collision_protection: false` earns, names
    /// the setting that let the identity through and never says "nothing is needed"; both
    /// variants say "presented under", never "announced under", since the same line
    /// serves an announce, a link, a knock and a stored request.
    #[test]
    fn the_served_presence_line_names_the_setting_and_promises_nothing() {
        let fx = Fixture::new("trust-probe-presence-served-line");
        let surface = Arc::new(RecordingSurface::default());
        fx.store
            .attach_surface(Arc::downgrade(&surface) as Weak<dyn KnockSurface>);
        fx.store
            .attach_presence(Arc::downgrade(&fx.mesh.0) as Weak<dyn InstancePresence>);
        let old = announced("alpha");
        fx.announce(&old, t_epoch(2_000));
        fx.trust_identity(&old.identity_hash, t_epoch(3_000));
        let new = announced("alpha");
        fx.announce(&new, t_epoch(4_000));
        fx.trust_identity(&new.identity_hash, t_epoch(5_000));
        assert_eq!(
            origin_verdict(&fx.store, &new),
            verdict(Decision::Allow, Rule::IdentityTrusted),
            "protection off: served"
        );

        fx.store.note_key_change(
            &new.identity_hash,
            &new.name_hash,
            KeyChangeOutcome::Served,
            t_epoch(4_500),
        );

        let texts = surface.texts();
        assert_eq!(texts.len(), 1, "{texts:#?}");
        let text = &texts[0];
        assert!(text.starts_with("warning: "), "{text}");
        assert!(
            text.contains("is served while it asks because collision_protection is off"),
            "{text}"
        );
        assert!(!text.contains("nothing is needed"), "{text}");
        assert!(text.contains("presented under"), "{text}");
        assert!(!text.contains("announced under"), "{text}");
        assert!(text.contains("nothing is marked"), "{text}");
        assert!(
            text.contains("confirm with its holder out of band"),
            "{text}"
        );
        assert!(
            text.contains(&format!(".mesh access block user {}", new.identity_hash)),
            "{text}"
        );
    }

    /// Both rows live and the old key heard first: the new key presenting is refused, the
    /// refusal arms the memo naming the old key as holder and the new key as refused, and
    /// the one `error:` line is earned; the old key presenting at the same instant is
    /// admitted by its grant and earns no line. Nothing is written.
    #[test]
    fn the_first_heard_holder_stays_allowed_while_the_new_keys_row_is_live() {
        let fx = Fixture::new("trust-presence-first-heard-holder-allowed");
        let surface = Arc::new(RecordingSurface::default());
        fx.store
            .attach_surface(Arc::downgrade(&surface) as Weak<dyn KnockSurface>);
        fx.store
            .attach_presence(Arc::downgrade(&fx.mesh.0) as Weak<dyn InstancePresence>);
        fx.store.set_collision_protection(true);
        let old = announced("alpha");
        fx.announce(&old, t_epoch(2_000));
        fx.trust_identity(&old.identity_hash, t_epoch(3_000));
        let new = announced("alpha");
        fx.announce(&new, t_epoch(4_000));
        fx.trust_identity(&new.identity_hash, t_epoch(5_000));
        let before = fx.file_bytes().unwrap();
        let instance = new.name_hash.as_str();

        assert_eq!(
            present(&fx, &new, instance, t_epoch(4_500)),
            verdict(Decision::Refuse, Rule::IdentityChanged)
        );
        let texts = surface.texts();
        assert_eq!(texts.len(), 1, "{texts:#?}");
        assert!(
            texts[0].starts_with("error: ")
                && texts[0].contains(&old.identity_hash)
                && texts[0].contains(&new.identity_hash),
            "{}",
            texts[0]
        );
        {
            let state = fx.store.inner.lock();
            let memo = state
                .presence_memos
                .get(instance)
                .expect("the refusal armed the memo");
            assert_eq!(memo.holder, old.identity_hash);
            assert_eq!(memo.refused, BTreeSet::from([new.identity_hash.clone()]));
        }

        assert_eq!(
            present(&fx, &old, instance, t_epoch(4_500)),
            verdict(Decision::Allow, Rule::IdentityTrusted),
            "the first-heard holder is never refused by this rung"
        );
        assert_eq!(
            surface.texts().len(),
            1,
            "the holder earns no line: {:#?}",
            surface.texts()
        );
        assert_eq!(fx.file_bytes().unwrap(), before, "judging writes nothing");
    }

    /// Refused over the old key's live row, the new key stays refused from the memo once
    /// that row has aged out, and the old key, with no row left, is still admitted: the
    /// memo's holder is authoritative and the table is not asked again.
    #[test]
    fn a_new_key_stays_refused_after_the_holders_row_aged_out() {
        let fx = Fixture::new("trust-presence-new-key-refused-after-row-gone");
        let surface = Arc::new(RecordingSurface::default());
        fx.store
            .attach_surface(Arc::downgrade(&surface) as Weak<dyn KnockSurface>);
        fx.store
            .attach_presence(Arc::downgrade(&fx.mesh.0) as Weak<dyn InstancePresence>);
        fx.store.set_collision_protection(true);
        let old = announced("alpha");
        fx.announce(&old, t_epoch(2_000));
        fx.trust_identity(&old.identity_hash, t_epoch(3_000));
        let new = announced("alpha");
        fx.announce(&new, t_epoch(4_000));
        fx.trust_identity(&new.identity_hash, t_epoch(5_000));
        let instance = new.name_hash.as_str();
        let old_row_gone = t_epoch(2_000) + PEER_TTL + Duration::from_secs(1);

        assert_eq!(
            present(&fx, &new, instance, t_epoch(4_500)),
            verdict(Decision::Refuse, Rule::IdentityChanged)
        );
        assert!(
            fx.mesh
                .0
                .heard_rows(instance, old_row_gone)
                .iter()
                .all(|row| row.identity_hash != old.identity_hash),
            "the old key's row has aged out"
        );
        assert_eq!(
            present(&fx, &new, instance, old_row_gone),
            verdict(Decision::Refuse, Rule::IdentityChanged),
            "the memo refuses with the holder's row gone"
        );
        assert_eq!(
            present(&fx, &old, instance, old_row_gone),
            verdict(Decision::Allow, Rule::IdentityTrusted),
            "the holder is admitted with no row of its own"
        );
        assert_eq!(surface.texts().len(), 1, "{:#?}", surface.texts());
    }

    /// An insider trusted for all destinations that announces the victim's instance and
    /// presents it first cannot make itself the holder: the peer table's first-heard row
    /// decides, so the insider is refused and the memo names the victim, who is admitted
    /// when it presents next and stays admitted once its own row has aged out, the insider
    /// staying refused from the memo.
    #[test]
    fn an_insider_announcing_first_heard_instance_cannot_lock_out_its_first_heard_holder() {
        let fx = Fixture::new("trust-presence-insider-presents-first");
        let surface = Arc::new(RecordingSurface::default());
        fx.store
            .attach_surface(Arc::downgrade(&surface) as Weak<dyn KnockSurface>);
        fx.store
            .attach_presence(Arc::downgrade(&fx.mesh.0) as Weak<dyn InstancePresence>);
        fx.store.set_collision_protection(true);
        let victim = announced("alpha");
        fx.announce(&victim, t_epoch(2_000));
        fx.trust_identity(&victim.identity_hash, t_epoch(2_100));
        let insider = announced("alpha");
        fx.announce(&insider, t_epoch(3_000));
        fx.trust_identity(&insider.identity_hash, t_epoch(3_100));
        let instance = victim.name_hash.as_str();

        assert_eq!(
            present(&fx, &insider, instance, t_epoch(3_500)),
            verdict(Decision::Refuse, Rule::IdentityChanged),
            "presenting first makes nobody the holder"
        );
        {
            let state = fx.store.inner.lock();
            assert_eq!(
                state.presence_memos.get(instance).map(|memo| &memo.holder),
                Some(&victim.identity_hash),
                "the memo names the first-heard key"
            );
        }
        assert_eq!(
            present(&fx, &victim, instance, t_epoch(3_600)),
            verdict(Decision::Allow, Rule::IdentityTrusted)
        );
        assert_eq!(surface.texts().len(), 1, "{:#?}", surface.texts());

        let victim_row_gone = t_epoch(2_000) + PEER_TTL + Duration::from_secs(1);
        assert_eq!(
            present(&fx, &victim, instance, victim_row_gone),
            verdict(Decision::Allow, Rule::IdentityTrusted),
            "the holder stays admitted with its row gone and the insider's live"
        );
        assert_eq!(
            present(&fx, &insider, instance, victim_row_gone),
            verdict(Decision::Refuse, Rule::IdentityChanged),
            "the insider stays refused from the memo"
        );
        assert_eq!(surface.texts().len(), 1, "{:#?}", surface.texts());
    }

    /// The presentation-order twin: the victim presenting first is admitted and arms
    /// nothing, since a served presentation is no refusal; the insider presenting after it
    /// is refused and the memo armed then names the victim all the same.
    #[test]
    fn the_holder_presenting_first_arms_nothing_and_the_insider_is_refused_after_it() {
        let fx = Fixture::new("trust-presence-holder-presents-first");
        let surface = Arc::new(RecordingSurface::default());
        fx.store
            .attach_surface(Arc::downgrade(&surface) as Weak<dyn KnockSurface>);
        fx.store
            .attach_presence(Arc::downgrade(&fx.mesh.0) as Weak<dyn InstancePresence>);
        fx.store.set_collision_protection(true);
        let victim = announced("alpha");
        fx.announce(&victim, t_epoch(2_000));
        fx.trust_identity(&victim.identity_hash, t_epoch(2_100));
        let insider = announced("alpha");
        fx.announce(&insider, t_epoch(3_000));
        fx.trust_identity(&insider.identity_hash, t_epoch(3_100));
        let instance = victim.name_hash.as_str();

        assert_eq!(
            present(&fx, &victim, instance, t_epoch(3_500)),
            verdict(Decision::Allow, Rule::IdentityTrusted)
        );
        {
            let state = fx.store.inner.lock();
            assert!(
                state.presence_memos.is_empty(),
                "{:#?}",
                state.presence_memos
            );
            assert!(state.presence_memo_order.is_empty());
        }
        assert!(surface.texts().is_empty(), "{:#?}", surface.texts());

        assert_eq!(
            present(&fx, &insider, instance, t_epoch(3_600)),
            verdict(Decision::Refuse, Rule::IdentityChanged)
        );
        {
            let state = fx.store.inner.lock();
            assert_eq!(
                state.presence_memos.get(instance).map(|memo| &memo.holder),
                Some(&victim.identity_hash)
            );
        }
        assert_eq!(surface.texts().len(), 1, "{:#?}", surface.texts());
    }

    /// `.mesh trust <new destination>` clears the instance's memo along with admitting the
    /// new key by its destination grant: with the holder's row gone, the memo alone refused
    /// the new key, and once the destination grant is given and taken away again nothing
    /// refuses it, where a memo left standing would have.
    #[test]
    fn trusting_the_new_destination_clears_the_instances_presence_memo() {
        let fx = Fixture::new("trust-presence-trust-destination-clears-memo");
        let surface = Arc::new(RecordingSurface::default());
        fx.store
            .attach_surface(Arc::downgrade(&surface) as Weak<dyn KnockSurface>);
        fx.store
            .attach_presence(Arc::downgrade(&fx.mesh.0) as Weak<dyn InstancePresence>);
        fx.store.set_collision_protection(true);
        let old = announced("alpha");
        fx.announce(&old, t_epoch(2_000));
        fx.trust_identity(&old.identity_hash, t_epoch(3_000));
        let new = announced("alpha");
        fx.announce(&new, t_epoch(4_000));
        fx.trust_identity(&new.identity_hash, t_epoch(5_000));
        let instance = new.name_hash.as_str();
        let old_row_gone = t_epoch(2_000) + PEER_TTL + Duration::from_secs(1);

        assert_eq!(
            present(&fx, &new, instance, t_epoch(4_500)),
            verdict(Decision::Refuse, Rule::IdentityChanged)
        );
        assert_eq!(
            present(&fx, &new, instance, old_row_gone),
            verdict(Decision::Refuse, Rule::IdentityChanged),
            "the memo alone refuses"
        );

        assert_eq!(
            fx.trust_destination(&new, t_epoch(6_000)),
            TrustChange::Added
        );
        {
            let state = fx.store.inner.lock();
            assert!(
                state.presence_memos.is_empty(),
                "{:#?}",
                state.presence_memos
            );
            assert!(state.presence_memo_order.is_empty());
        }
        assert_eq!(
            present(&fx, &new, instance, old_row_gone),
            verdict(Decision::Allow, Rule::DestinationTrusted)
        );

        let revoked = fx
            .store
            .untrust_identity(&fx.mesh, &new.identity_hash, false)
            .unwrap();
        assert_eq!(
            revoked,
            RevokedUser {
                was_granting: true,
                removed: vec![new.destination_hash.clone()],
            }
        );
        fx.trust_identity(&new.identity_hash, t_epoch(6_100));
        assert_eq!(
            present(&fx, &new, instance, old_row_gone),
            verdict(Decision::Allow, Rule::IdentityTrusted),
            "the destination grant gone again, no memo and no live row of the old key refuses"
        );
        assert_eq!(surface.texts().len(), 1, "{:#?}", surface.texts());
    }

    /// `.mesh block --identity <presenting identity>` clears the memo that refused it: a
    /// third key trusted for all destinations presenting the instance with the holder's
    /// row gone is admitted, where the memo would have refused it, while the holder's live
    /// row still refuses and arms a memo afresh.
    #[test]
    fn blocking_the_presenting_identity_clears_the_instances_presence_memo() {
        let fx = Fixture::new("trust-presence-block-presenter-clears-memo");
        let surface = Arc::new(RecordingSurface::default());
        fx.store
            .attach_surface(Arc::downgrade(&surface) as Weak<dyn KnockSurface>);
        fx.store
            .attach_presence(Arc::downgrade(&fx.mesh.0) as Weak<dyn InstancePresence>);
        fx.store.set_collision_protection(true);
        let holder = announced("alpha");
        fx.announce(&holder, t_epoch(2_000));
        fx.trust_identity(&holder.identity_hash, t_epoch(3_000));
        let presenter = announced("alpha");
        fx.announce(&presenter, t_epoch(4_000));
        fx.trust_identity(&presenter.identity_hash, t_epoch(5_000));
        let third = announced("beta");
        fx.announce(&third, t_epoch(2_000));
        fx.trust_identity(&third.identity_hash, t_epoch(3_000));
        let instance = holder.name_hash.as_str();
        let holder_row_gone = t_epoch(2_000) + PEER_TTL + Duration::from_secs(1);

        assert_eq!(
            present(&fx, &presenter, instance, t_epoch(4_500)),
            verdict(Decision::Refuse, Rule::IdentityChanged)
        );
        assert_eq!(
            present(&fx, &third, instance, holder_row_gone),
            verdict(Decision::Refuse, Rule::IdentityChanged),
            "the memo refuses every other key trusted for all destinations"
        );
        {
            let state = fx.store.inner.lock();
            assert_eq!(
                state.presence_memos.get(instance).map(|memo| &memo.refused),
                Some(&BTreeSet::from([
                    presenter.identity_hash.clone(),
                    third.identity_hash.clone()
                ]))
            );
        }

        fx.store
            .block_identity(&fx.mesh, &presenter.identity_hash, None, t_epoch(6_000))
            .unwrap();
        {
            let state = fx.store.inner.lock();
            assert!(
                state.presence_memos.is_empty(),
                "{:#?}",
                state.presence_memos
            );
            assert!(state.presence_memo_order.is_empty());
        }
        assert_eq!(
            present(&fx, &third, instance, holder_row_gone),
            verdict(Decision::Allow, Rule::IdentityTrusted),
            "no memo and no live row under a key trusted for all destinations: admitted"
        );
        assert_eq!(
            present(&fx, &third, instance, t_epoch(4_500)),
            verdict(Decision::Refuse, Rule::IdentityChanged),
            "the holder's live row refuses as before"
        );
        {
            let state = fx.store.inner.lock();
            assert_eq!(
                state.presence_memos.get(instance),
                Some(&PresenceMemo {
                    holder: holder.identity_hash.clone(),
                    refused: BTreeSet::from([third.identity_hash.clone()]),
                    told: BTreeSet::from([third.identity_hash.clone()]),
                }),
                "and arms a memo afresh, the blocked key no part of it"
            );
        }
    }

    /// `.mesh block --identity <holder>` clears the holder's memo rather than silencing
    /// it: unblocked and trusted for all destinations again, the holder refuses nothing
    /// until the rung refuses over its live row again, where an untrusted-then-retrusted
    /// holder's memo refuses at once.
    #[test]
    fn blocking_the_holder_clears_its_memo_too() {
        let fx = Fixture::new("trust-presence-block-holder-clears-memo");
        let surface = Arc::new(RecordingSurface::default());
        fx.store
            .attach_surface(Arc::downgrade(&surface) as Weak<dyn KnockSurface>);
        fx.store
            .attach_presence(Arc::downgrade(&fx.mesh.0) as Weak<dyn InstancePresence>);
        fx.store.set_collision_protection(true);
        let holder = announced("alpha");
        fx.announce(&holder, t_epoch(2_000));
        fx.trust_identity(&holder.identity_hash, t_epoch(3_000));
        let presenter = announced("alpha");
        fx.announce(&presenter, t_epoch(4_000));
        fx.trust_identity(&presenter.identity_hash, t_epoch(5_000));
        let instance = holder.name_hash.as_str();
        let holder_row_gone = t_epoch(2_000) + PEER_TTL + Duration::from_secs(1);

        assert_eq!(
            present(&fx, &presenter, instance, t_epoch(4_500)),
            verdict(Decision::Refuse, Rule::IdentityChanged)
        );
        fx.store
            .untrust_identity(&fx.mesh, &holder.identity_hash, false)
            .unwrap();
        fx.trust_identity(&holder.identity_hash, t_epoch(5_100));
        assert_eq!(
            present(&fx, &presenter, instance, holder_row_gone),
            verdict(Decision::Refuse, Rule::IdentityChanged),
            "untrusting the holder left its memo standing"
        );

        fx.store
            .block_identity(&fx.mesh, &holder.identity_hash, None, t_epoch(6_000))
            .unwrap();
        {
            let state = fx.store.inner.lock();
            assert!(
                state.presence_memos.is_empty(),
                "{:#?}",
                state.presence_memos
            );
            assert!(state.presence_memo_order.is_empty());
        }
        fx.store
            .unblock_identity(&fx.mesh, &holder.identity_hash, false)
            .unwrap();
        fx.trust_identity(&holder.identity_hash, t_epoch(6_100));
        assert_eq!(
            present(&fx, &presenter, instance, holder_row_gone),
            verdict(Decision::Allow, Rule::IdentityTrusted),
            "blocking cleared the memo: trusted again, the holder refuses nothing by memory"
        );
        assert_eq!(
            present(&fx, &presenter, instance, t_epoch(4_500)),
            verdict(Decision::Refuse, Rule::IdentityChanged),
            "its live row refuses again"
        );
        assert_eq!(
            surface.texts().len(),
            2,
            "a fresh memo tells the refused key once more: {:#?}",
            surface.texts()
        );
    }

    /// `InstancePresence` that reports every instance as held by one identity, heard at
    /// t_epoch(1 000), while `live`, and nothing once switched off, so the memos can be told from
    /// the table.
    struct SwitchablePresence {
        holder: String,
        live: AtomicBool,
    }

    impl InstancePresence for SwitchablePresence {
        fn heard_rows(&self, name_hash: &str, _now: SystemTime) -> Vec<PresenceRow> {
            if !self.live.load(Ordering::SeqCst) {
                return Vec::new();
            }
            vec![PresenceRow {
                destination_hash: format!("{name_hash}{}", &fake_hash(0x7d)[name_hash.len()..]),
                identity_hash: self.holder.clone(),
                first_seen: t_epoch(1_000),
            }]
        }
    }

    /// The memory's bound seen through the verdict rather than the `State` internals. One
    /// presenter earns a line for `PRESENCE_SURFACED_CAP` + 1 instances all held by one
    /// identity trusted for all destinations; the oldest pair is evicted, so with the
    /// table silent that instance is admitted again while the next-oldest and the newest
    /// stay refused, and the evicted instance's line can be earned a second time once the
    /// table holds it again. The file never changes.
    #[test]
    fn an_evicted_presence_memory_lifts_its_refusal_and_its_line_can_be_earned_again() {
        let fx = Fixture::new("trust-probe-presence-cap-through-the-verdict");
        let surface = Arc::new(RecordingSurface::default());
        fx.store
            .attach_surface(Arc::downgrade(&surface) as Weak<dyn KnockSurface>);
        fx.store.set_collision_protection(true);
        let holder = announced("holder");
        fx.announce(&holder, t_epoch(2_000));
        fx.trust_identity(&holder.identity_hash, t_epoch(3_000));
        let presenter = announced("presenter");
        fx.announce(&presenter, t_epoch(2_000));
        fx.trust_identity(&presenter.identity_hash, t_epoch(3_000));
        let presence = Arc::new(SwitchablePresence {
            holder: holder.identity_hash.clone(),
            live: AtomicBool::new(true),
        });
        fx.store
            .attach_presence(Arc::downgrade(&presence) as Weak<dyn InstancePresence>);
        let before = fx.file_bytes().unwrap();
        let identity = parse_hash(&presenter.identity_hash).unwrap();
        let instance = |n: usize| {
            let name = session_destination_name(&format!("cap-{n}"));
            let bytes: [u8; NAME_HASH_LEN] = name.as_name_hash_slice().try_into().unwrap();
            (bytes, hex_lower(&bytes))
        };
        let judge = |n: usize, now| {
            let (bytes, hex) = instance(n);
            let origin = fx.store.authorize_origin_at(&identity, &bytes, now);
            let outcome = match origin.verdict.decision {
                Decision::Allow => KeyChangeOutcome::Served,
                Decision::Refuse => KeyChangeOutcome::Refused,
            };
            assert!(
                fx.store
                    .note_key_change(&presenter.identity_hash, &hex, outcome, now)
                    .is_empty()
            );
            origin.verdict
        };

        for n in 0..=PRESENCE_SURFACED_CAP {
            assert_eq!(
                judge(n, t_epoch(4_000)),
                verdict(Decision::Refuse, Rule::IdentityChanged),
                "instance {n}"
            );
        }
        assert_eq!(
            surface.texts().len(),
            PRESENCE_SURFACED_CAP + 1,
            "one line per (instance, holder) pair"
        );

        presence.live.store(false, Ordering::SeqCst);
        assert_eq!(
            judge(0, t_epoch(4_100)),
            verdict(Decision::Allow, Rule::IdentityTrusted),
            "the oldest pair was evicted at the cap: with the table silent it refuses nobody"
        );
        assert_eq!(
            judge(1, t_epoch(4_100)),
            verdict(Decision::Refuse, Rule::IdentityChanged),
            "the next-oldest pair is still remembered"
        );
        assert_eq!(
            judge(PRESENCE_SURFACED_CAP, t_epoch(4_100)),
            verdict(Decision::Refuse, Rule::IdentityChanged),
            "and so is the newest"
        );
        assert_eq!(
            surface.texts().len(),
            PRESENCE_SURFACED_CAP + 1,
            "remembered refusals restate nothing"
        );

        presence.live.store(true, Ordering::SeqCst);
        assert_eq!(
            judge(0, t_epoch(4_200)),
            verdict(Decision::Refuse, Rule::IdentityChanged),
            "heard again, the evicted instance is refused from the table"
        );
        assert_eq!(
            surface.texts().len(),
            PRESENCE_SURFACED_CAP + 2,
            "and its line is earned a second time, the dedupe having forgotten it"
        );
        presence.live.store(false, Ordering::SeqCst);
        assert_eq!(
            judge(0, t_epoch(4_300)),
            verdict(Decision::Refuse, Rule::IdentityChanged),
            "the re-earned line remembers the pair again"
        );
        assert_eq!(
            judge(1, t_epoch(4_300)),
            verdict(Decision::Allow, Rule::IdentityTrusted),
            "re-remembering instance 0 evicted the then-oldest pair, instance 1"
        );
        assert_eq!(fx.file_bytes().unwrap(), before, "judging writes nothing");
    }

    /// The owner line is deduped by who is refused, not only by the pair. A stranger
    /// announcing an instance heard under an identity trusted for all destinations spends
    /// the pair's one line and arms no memo; a successor trusted for all destinations that
    /// then presents the instance is refused over the holder's live row, arms the memo and
    /// still earns its own `error:` line, naming it and its destination's remedy, once:
    /// presenting again earns nothing, and the holder presenting is admitted and earns
    /// nothing. A stranger could otherwise spend the line the human needs to see.
    #[test]
    fn a_trusted_presenter_the_presence_rung_refuses_earns_its_own_line_after_a_strangers() {
        let fx = Fixture::new("trust-presence-trusted-presenter-own-line");
        let surface = Arc::new(RecordingSurface::default());
        fx.store
            .attach_surface(Arc::downgrade(&surface) as Weak<dyn KnockSurface>);
        fx.store
            .attach_presence(Arc::downgrade(&fx.mesh.0) as Weak<dyn InstancePresence>);
        fx.store.set_collision_protection(true);
        let holder = announced("alpha");
        fx.announce(&holder, t_epoch(2_000));
        fx.trust_identity(&holder.identity_hash, t_epoch(3_000));
        let stranger = announced("alpha");
        fx.announce(&stranger, t_epoch(4_000));
        let name_hash = decode_name_hash(&holder.name_hash).unwrap();
        let judge = |peer: &Announced, now| {
            let origin = fx.store.authorize_origin_at(
                &parse_hash(&peer.identity_hash).unwrap(),
                &name_hash,
                now,
            );
            let outcome = match origin.verdict.decision {
                Decision::Allow => KeyChangeOutcome::Served,
                Decision::Refuse => KeyChangeOutcome::Refused,
            };
            assert!(
                fx.store
                    .note_key_change(&peer.identity_hash, &peer.name_hash, outcome, now)
                    .is_empty(),
                "nothing is marked"
            );
            origin.verdict
        };

        assert_eq!(
            judge(&stranger, t_epoch(4_500)),
            verdict(Decision::Refuse, Rule::DefaultClosed)
        );
        let texts = surface.texts();
        assert_eq!(texts.len(), 1, "{texts:#?}");
        assert!(
            texts[0].starts_with("error: ") && texts[0].contains(&stranger.identity_hash),
            "{}",
            texts[0]
        );

        let successor = announced("alpha");
        fx.announce(&successor, t_epoch(4_550));
        fx.trust_identity(&successor.identity_hash, t_epoch(4_550));
        let before = fx.file_bytes().unwrap();
        assert_eq!(
            judge(&successor, t_epoch(4_600)),
            verdict(Decision::Refuse, Rule::IdentityChanged)
        );
        let texts = surface.texts();
        assert_eq!(texts.len(), 2, "{texts:#?}");
        assert!(texts[1].starts_with("error: "), "{}", texts[1]);
        assert!(
            texts[1].contains(&format!(
                "presented under the key of user {}",
                successor.identity_hash
            )),
            "{}",
            texts[1]
        );
        assert!(
            texts[1].contains(&format!(
                ".mesh access trust session {}",
                successor.destination_hash
            )),
            "{}",
            texts[1]
        );
        assert!(
            texts[1].contains(&format!(
                "heard under the key of user {}",
                holder.identity_hash
            )),
            "{}",
            texts[1]
        );

        assert_eq!(
            judge(&successor, t_epoch(4_650)),
            verdict(Decision::Refuse, Rule::IdentityChanged)
        );
        assert_eq!(
            surface.texts().len(),
            2,
            "told once: {:#?}",
            surface.texts()
        );
        assert_eq!(
            judge(&holder, t_epoch(4_650)),
            verdict(Decision::Allow, Rule::IdentityTrusted),
            "the first-heard holder is admitted while the successor's row is live"
        );
        assert_eq!(
            surface.texts().len(),
            2,
            "the holder earns no line: {:#?}",
            surface.texts()
        );
        assert_eq!(
            judge(&successor, t_epoch(4_550) + PEER_TTL),
            verdict(Decision::Refuse, Rule::IdentityChanged),
            "the successor's own refusal armed the memo; every row gone, it still refuses"
        );
        assert_eq!(fx.file_bytes().unwrap(), before, "judging writes nothing");
        assert!(
            fx.store
                .records()
                .iter()
                .all(|record| record.key_changed.is_none()),
            "{:#?}",
            fx.store.records()
        );
    }

    /// A presence line the surface drops leaves the refusal standing: the memo the verdict
    /// armed refuses once the holder's row has aged out just the same, only the dedupe the
    /// dropped line spent is rolled back, so the next presentation offers the line again.
    /// Once a surface takes it, the line is surfaced once.
    #[test]
    fn a_dropped_presence_line_keeps_the_refusal_and_is_offered_again() {
        install_log_collector();
        let fx = Fixture::new("trust-presence-dropped-line-no-memory");
        let dropping = Arc::new(DroppingSurface);
        fx.store
            .attach_surface(Arc::downgrade(&dropping) as Weak<dyn KnockSurface>);
        fx.store
            .attach_presence(Arc::downgrade(&fx.mesh.0) as Weak<dyn InstancePresence>);
        fx.store.set_collision_protection(true);
        let old = announced("alpha");
        fx.announce(&old, t_epoch(2_000));
        fx.trust_identity(&old.identity_hash, t_epoch(3_000));
        let new = announced("alpha");
        fx.announce(&new, t_epoch(4_000));
        fx.trust_identity(&new.identity_hash, t_epoch(5_000));
        let name_hash = decode_name_hash(&new.name_hash).unwrap();
        let origin = |now| {
            fx.store
                .authorize_origin_at(&parse_hash(&new.identity_hash).unwrap(), &name_hash, now)
                .verdict
        };
        let old_row_gone = t_epoch(2_000) + PEER_TTL;

        assert_eq!(
            origin(t_epoch(4_500)),
            verdict(Decision::Refuse, Rule::IdentityChanged)
        );
        assert!(
            fx.store
                .note_key_change(
                    &new.identity_hash,
                    &new.name_hash,
                    KeyChangeOutcome::Refused,
                    t_epoch(4_500),
                )
                .is_empty()
        );
        assert!(
            warn_snapshot().iter().any(|line| line.contains(
                "was dropped; nothing is marked, the refusal stands and the notice is offered again"
            )),
            "{:#?}",
            warn_snapshot()
        );
        assert_eq!(
            origin(t_epoch(4_500)),
            verdict(Decision::Refuse, Rule::IdentityChanged),
            "the live row still refuses"
        );
        assert_eq!(
            origin(old_row_gone),
            verdict(Decision::Refuse, Rule::IdentityChanged),
            "the dropped line took nothing from the refusal"
        );
        {
            let state = fx.store.inner.lock();
            assert_eq!(
                state.presence_memos.get(new.name_hash.as_str()),
                Some(&PresenceMemo {
                    holder: old.identity_hash.clone(),
                    refused: BTreeSet::from([new.identity_hash.clone()]),
                    told: BTreeSet::new(),
                }),
                "the memo stands, its line untold"
            );
            assert!(state.presence_surfaced.is_empty());
            assert!(state.presence_surfaced_order.is_empty());
        }

        let surface = Arc::new(RecordingSurface::default());
        fx.store
            .attach_surface(Arc::downgrade(&surface) as Weak<dyn KnockSurface>);
        assert!(
            fx.store
                .note_key_change(
                    &new.identity_hash,
                    &new.name_hash,
                    KeyChangeOutcome::Refused,
                    old_row_gone - Duration::from_secs(100),
                )
                .is_empty()
        );
        let texts = surface.texts();
        assert_eq!(texts.len(), 1, "{texts:#?}");
        assert!(
            texts[0].starts_with("error: ") && texts[0].contains(&new.identity_hash),
            "{}",
            texts[0]
        );
        assert_eq!(
            origin(old_row_gone),
            verdict(Decision::Refuse, Rule::IdentityChanged),
            "surfaced or not, the refusal stands"
        );
        assert!(
            fx.store
                .note_key_change(
                    &new.identity_hash,
                    &new.name_hash,
                    KeyChangeOutcome::Refused,
                    old_row_gone,
                )
                .is_empty()
        );
        assert_eq!(surface.texts().len(), 1, "{:#?}", surface.texts());
    }

    /// Judges `peer` presenting `name_hash` the way every ingress path does: the verdict,
    /// then `note_key_change` with the outcome that verdict earns. A presence-only
    /// collision marks nothing whichever way it goes.
    fn present(fx: &Fixture, peer: &Announced, name_hash: &str, now: SystemTime) -> Verdict {
        let bytes = decode_name_hash(name_hash).unwrap();
        let origin =
            fx.store
                .authorize_origin_at(&parse_hash(&peer.identity_hash).unwrap(), &bytes, now);
        let outcome = match origin.verdict.decision {
            Decision::Allow => KeyChangeOutcome::Served,
            Decision::Refuse => KeyChangeOutcome::Refused,
        };
        assert!(
            fx.store
                .note_key_change(&peer.identity_hash, name_hash, outcome, now)
                .is_empty(),
            "a presence-only collision marks nothing"
        );
        origin.verdict
    }

    /// The destination `peer`'s identity derives for `name_hash`: what the owner line's
    /// `.mesh trust` remedy names.
    fn destination_for(peer: &Announced, name_hash: &str) -> String {
        destination_address(
            &decode_name_hash(name_hash).unwrap(),
            &parse_hash(&peer.identity_hash).unwrap(),
        )
        .to_hex_string()
    }

    /// A key-change line about one of your own sessions names it as every other line
    /// does, `you / <the name it runs under>`, read from the instance registry a node
    /// attached, never by its short hashes.
    #[test]
    fn a_key_change_line_names_your_own_session_as_you_and_the_name_it_runs_under() {
        let fx = Fixture::new("trust-key-change-own-session");
        let surface = Arc::new(RecordingSurface::default());
        fx.store
            .attach_surface(Arc::downgrade(&surface) as Weak<dyn KnockSurface>);
        let own = announced("alpha");
        fx.announce(&own, t_epoch(2_000));
        fx.store.set_own_identity(&own.identity_hash).unwrap();
        fx.trust_destination(&own, t_epoch(3_000));
        let cache = TempDir::new("trust-key-change-own-session-cache");
        instances::register(
            &cache.path,
            "instance-review",
            instances::InstanceRow::started_now(
                own.destination_hash.clone(),
                "review".to_string(),
                None,
            ),
        );
        fx.store.attach_instance_registry(&cache.path);
        let presenter = announced("alpha");
        fx.announce(&presenter, t_epoch(4_000));

        fx.store.note_key_change(
            &presenter.identity_hash,
            &own.name_hash,
            KeyChangeOutcome::Refused,
            t_epoch(4_500),
        );

        let texts = surface.texts();
        assert_eq!(texts.len(), 1, "{texts:#?}");
        assert!(
            texts[0].starts_with(&format!(
                "error: session you / review ({}) is bound to the key of user {} but was presented under the key of user {}",
                short(&own.destination_hash),
                own.identity_hash,
                presenter.identity_hash
            )),
            "{}",
            texts[0]
        );
    }

    /// The own-line dedupe is per refused presenter: two identities trusted for all
    /// destinations that each present an instance held by a third are each told once,
    /// naming themselves and their own destination's remedy, and presenting again earns
    /// neither a second line. A stranger or a destination-tier identity presenting the
    /// instance after them shares the pair's line, which the first detection already
    /// spent, so they add nothing. The memory outlives the holder's row for both refused
    /// keys and never refuses the holder; `trust.yaml` is left byte for byte.
    #[test]
    fn each_trusted_for_all_presenter_the_rung_refuses_is_told_once_and_later_presenters_add_nothing()
     {
        let fx = Fixture::new("trust-probe-presence-own-line-per-presenter");
        let surface = Arc::new(RecordingSurface::default());
        fx.store
            .attach_surface(Arc::downgrade(&surface) as Weak<dyn KnockSurface>);
        fx.store
            .attach_presence(Arc::downgrade(&fx.mesh.0) as Weak<dyn InstancePresence>);
        fx.store.set_collision_protection(true);
        let holder = announced("alpha");
        fx.announce(&holder, t_epoch(2_000));
        fx.trust_identity(&holder.identity_hash, t_epoch(3_000));
        // Two more identities trusted for all destinations, heard under their own
        // instances, and one trusted for its own destination only.
        let first = announced("beta");
        fx.announce(&first, t_epoch(2_000));
        fx.trust_identity(&first.identity_hash, t_epoch(3_000));
        let second = announced("gamma");
        fx.announce(&second, t_epoch(2_000));
        fx.trust_identity(&second.identity_hash, t_epoch(3_000));
        let destination_tier = announced("delta");
        fx.announce(&destination_tier, t_epoch(2_000));
        assert_eq!(
            fx.trust_destination(&destination_tier, t_epoch(3_000)),
            TrustChange::Added
        );
        let stranger = announced("alpha");
        let before = fx.file_bytes().unwrap();
        let instance = holder.name_hash.as_str();

        assert_eq!(
            present(&fx, &first, instance, t_epoch(4_500)),
            verdict(Decision::Refuse, Rule::IdentityChanged)
        );
        let texts = surface.texts();
        assert_eq!(texts.len(), 1, "{texts:#?}");
        assert!(
            texts[0].starts_with("error: ")
                && texts[0].contains(&format!(
                    "presented under the key of user {}",
                    first.identity_hash
                ))
                && texts[0].contains(&format!(
                    ".mesh access trust session {}",
                    destination_for(&first, instance)
                )),
            "{}",
            texts[0]
        );

        assert_eq!(
            present(&fx, &second, instance, t_epoch(4_600)),
            verdict(Decision::Refuse, Rule::IdentityChanged)
        );
        let texts = surface.texts();
        assert_eq!(
            texts.len(),
            2,
            "the second refused key earns its own line: {texts:#?}"
        );
        assert!(
            texts[1].starts_with("error: ")
                && texts[1].contains(&format!(
                    "presented under the key of user {}",
                    second.identity_hash
                ))
                && texts[1].contains(&format!(
                    ".mesh access trust session {}",
                    destination_for(&second, instance)
                ))
                && !texts[1].contains(&first.identity_hash),
            "{}",
            texts[1]
        );

        assert_eq!(
            present(&fx, &first, instance, t_epoch(4_650)),
            verdict(Decision::Refuse, Rule::IdentityChanged)
        );
        assert_eq!(
            present(&fx, &second, instance, t_epoch(4_650)),
            verdict(Decision::Refuse, Rule::IdentityChanged)
        );
        assert_eq!(
            surface.texts().len(),
            2,
            "each refused key is told once: {:#?}",
            surface.texts()
        );

        assert_eq!(
            present(&fx, &stranger, instance, t_epoch(4_680)),
            verdict(Decision::Refuse, Rule::DefaultClosed)
        );
        assert_eq!(
            present(&fx, &destination_tier, instance, t_epoch(4_680)),
            verdict(Decision::Refuse, Rule::DefaultClosed),
            "a known identity with no allow of its own still knocks for a presence-only instance"
        );
        assert_eq!(
            surface.texts().len(),
            2,
            "a stranger and a destination-tier identity share the pair's spent line: {:#?}",
            surface.texts()
        );

        let holder_row_gone = t_epoch(2_000) + PEER_TTL;
        assert_eq!(
            present(&fx, &first, instance, holder_row_gone),
            verdict(Decision::Refuse, Rule::IdentityChanged),
            "the first refused key stays refused from the memory"
        );
        assert_eq!(
            present(&fx, &second, instance, holder_row_gone),
            verdict(Decision::Refuse, Rule::IdentityChanged),
            "and so does the second"
        );
        assert_eq!(
            present(&fx, &holder, instance, holder_row_gone),
            verdict(Decision::Allow, Rule::IdentityTrusted),
            "the memory never refuses the holder it names"
        );
        assert_eq!(surface.texts().len(), 2, "{:#?}", surface.texts());
        assert_eq!(fx.file_bytes().unwrap(), before, "judging writes nothing");
        assert!(
            fx.store
                .records()
                .iter()
                .all(|record| record.key_changed.is_none()),
            "{:#?}",
            fx.store.records()
        );
    }

    /// A refused key's own line that the surface drops is offered again, while the shared
    /// line a stranger already spent and the memo the refusal armed both stand: the
    /// roll-back undoes only the dedupe the dropped detection added. Once a surface takes
    /// the line it is told once.
    #[test]
    fn a_dropped_own_line_after_a_strangers_keeps_the_refusal_and_is_offered_again() {
        install_log_collector();
        let fx = Fixture::new("trust-probe-presence-dropped-own-line");
        let recording = Arc::new(RecordingSurface::default());
        fx.store
            .attach_surface(Arc::downgrade(&recording) as Weak<dyn KnockSurface>);
        fx.store
            .attach_presence(Arc::downgrade(&fx.mesh.0) as Weak<dyn InstancePresence>);
        fx.store.set_collision_protection(true);
        let holder = announced("alpha");
        fx.announce(&holder, t_epoch(2_000));
        fx.trust_identity(&holder.identity_hash, t_epoch(3_000));
        let refused = announced("beta");
        fx.announce(&refused, t_epoch(2_000));
        fx.trust_identity(&refused.identity_hash, t_epoch(3_000));
        let stranger = announced("alpha");
        let before = fx.file_bytes().unwrap();
        let instance = holder.name_hash.as_str();
        let holder_row_gone = t_epoch(2_000) + PEER_TTL;

        assert_eq!(
            present(&fx, &stranger, instance, t_epoch(4_500)),
            verdict(Decision::Refuse, Rule::DefaultClosed)
        );
        assert_eq!(recording.texts().len(), 1, "{:#?}", recording.texts());

        let dropping = Arc::new(DroppingSurface);
        fx.store
            .attach_surface(Arc::downgrade(&dropping) as Weak<dyn KnockSurface>);
        assert_eq!(
            present(&fx, &refused, instance, t_epoch(4_600)),
            verdict(Decision::Refuse, Rule::IdentityChanged)
        );
        assert!(
            warn_snapshot().iter().any(|line| line.contains(
                "was dropped; nothing is marked, the refusal stands and the notice is offered again"
            )),
            "{:#?}",
            warn_snapshot()
        );
        assert_eq!(
            present(&fx, &refused, instance, holder_row_gone),
            verdict(Decision::Refuse, Rule::IdentityChanged),
            "the refusal armed the memo; the dropped line did not disarm it"
        );

        fx.store
            .attach_surface(Arc::downgrade(&recording) as Weak<dyn KnockSurface>);
        assert_eq!(
            present(&fx, &refused, instance, t_epoch(4_650)),
            verdict(Decision::Refuse, Rule::IdentityChanged)
        );
        let texts = recording.texts();
        assert_eq!(
            texts.len(),
            2,
            "the dropped line is offered again: {texts:#?}"
        );
        assert!(
            texts[1].starts_with("error: ")
                && texts[1].contains(&format!(
                    "presented under the key of user {}",
                    refused.identity_hash
                )),
            "{}",
            texts[1]
        );
        assert_eq!(
            present(&fx, &refused, instance, t_epoch(4_680)),
            verdict(Decision::Refuse, Rule::IdentityChanged)
        );
        assert_eq!(
            recording.texts().len(),
            2,
            "told once: {:#?}",
            recording.texts()
        );
        assert_eq!(fx.file_bytes().unwrap(), before, "judging writes nothing");
    }

    /// A presence line with no surface attached to take it leaves the refusal standing
    /// too: the pair and the presenter's own line are rolled back as for a dropped line,
    /// the memo stands, so the verdict refuses once the holder's row has aged out, and the
    /// line is offered again, once, when a surface is attached.
    #[test]
    fn a_presence_line_with_nothing_attached_keeps_the_refusal_and_is_offered_again() {
        let fx = Fixture::new("trust-presence-no-surface-no-memory");
        fx.store
            .attach_presence(Arc::downgrade(&fx.mesh.0) as Weak<dyn InstancePresence>);
        fx.store.set_collision_protection(true);
        let old = announced("alpha");
        fx.announce(&old, t_epoch(2_000));
        fx.trust_identity(&old.identity_hash, t_epoch(3_000));
        let new = announced("alpha");
        fx.announce(&new, t_epoch(4_000));
        fx.trust_identity(&new.identity_hash, t_epoch(5_000));
        let before = fx.file_bytes().unwrap();
        let instance = new.name_hash.as_str();
        let old_row_gone = t_epoch(2_000) + PEER_TTL;

        assert_eq!(
            present(&fx, &new, instance, t_epoch(4_500)),
            verdict(Decision::Refuse, Rule::IdentityChanged),
            "the live row refuses"
        );
        {
            let state = fx.store.inner.lock();
            assert!(state.presence_surfaced.is_empty());
            assert!(state.presence_surfaced_order.is_empty());
            assert_eq!(
                state.presence_memos.get(instance),
                Some(&PresenceMemo {
                    holder: old.identity_hash.clone(),
                    refused: BTreeSet::from([new.identity_hash.clone()]),
                    told: BTreeSet::new(),
                })
            );
        }
        assert_eq!(
            present(&fx, &new, instance, old_row_gone),
            verdict(Decision::Refuse, Rule::IdentityChanged),
            "a line nothing took changes nothing about the refusal"
        );

        let surface = Arc::new(RecordingSurface::default());
        fx.store
            .attach_surface(Arc::downgrade(&surface) as Weak<dyn KnockSurface>);
        assert_eq!(
            present(&fx, &new, instance, t_epoch(4_600)),
            verdict(Decision::Refuse, Rule::IdentityChanged)
        );
        let texts = surface.texts();
        assert_eq!(texts.len(), 1, "{texts:#?}");
        assert!(
            texts[0].starts_with("error: ") && texts[0].contains(&new.identity_hash),
            "{}",
            texts[0]
        );
        assert_eq!(
            present(&fx, &new, instance, old_row_gone),
            verdict(Decision::Refuse, Rule::IdentityChanged),
            "the memo refuses as before"
        );
        assert_eq!(surface.texts().len(), 1, "{:#?}", surface.texts());
        assert_eq!(fx.file_bytes().unwrap(), before, "judging writes nothing");
    }

    /// A presenter the memo alone refuses still earns its own line: a first key trusted
    /// for all destinations is refused over the holder's live row and arms the memo, the
    /// human then trusts a newcomer for all destinations after the row ages out, and the
    /// newcomer's first refused presentation names it and `.mesh trust <its destination>`
    /// with the holder's destination derived again, since no row remains. Presenting again
    /// adds nothing.
    #[test]
    fn a_presenter_refused_by_memory_alone_still_earns_its_own_line() {
        let fx = Fixture::new("trust-presence-memory-only-own-line");
        let surface = Arc::new(RecordingSurface::default());
        fx.store
            .attach_surface(Arc::downgrade(&surface) as Weak<dyn KnockSurface>);
        fx.store
            .attach_presence(Arc::downgrade(&fx.mesh.0) as Weak<dyn InstancePresence>);
        fx.store.set_collision_protection(true);
        let holder = announced("alpha");
        fx.announce(&holder, t_epoch(2_000));
        fx.trust_identity(&holder.identity_hash, t_epoch(3_000));
        let first = announced("beta");
        fx.announce(&first, t_epoch(2_000));
        fx.trust_identity(&first.identity_hash, t_epoch(3_000));
        let newcomer = announced("alpha");
        let instance = holder.name_hash.as_str();
        let holder_row_gone = t_epoch(2_000) + PEER_TTL;

        assert_eq!(
            present(&fx, &first, instance, t_epoch(4_500)),
            verdict(Decision::Refuse, Rule::IdentityChanged)
        );
        assert_eq!(surface.texts().len(), 1, "{:#?}", surface.texts());

        fx.trust_identity(&newcomer.identity_hash, holder_row_gone);
        let before = fx.file_bytes().unwrap();
        assert_eq!(
            present(&fx, &newcomer, instance, holder_row_gone),
            verdict(Decision::Refuse, Rule::IdentityChanged),
            "the memo refuses with the holder's row gone"
        );
        let texts = surface.texts();
        assert_eq!(
            texts.len(),
            2,
            "the refused key earns its own line from the memory: {texts:#?}"
        );
        assert!(
            texts[1].starts_with("error: ")
                && texts[1].contains(&format!(
                    "presented under the key of user {}",
                    newcomer.identity_hash
                ))
                && texts[1].contains(&holder.identity_hash)
                && texts[1].contains(&format!("{} was heard", short(&holder.destination_hash)))
                && texts[1].contains(&format!(
                    ".mesh access trust session {}",
                    destination_for(&newcomer, instance)
                )),
            "{}",
            texts[1]
        );

        assert_eq!(
            present(&fx, &newcomer, instance, holder_row_gone + PEER_TTL),
            verdict(Decision::Refuse, Rule::IdentityChanged)
        );
        assert_eq!(
            surface.texts().len(),
            2,
            "told once: {:#?}",
            surface.texts()
        );
        assert_eq!(fx.file_bytes().unwrap(), before, "judging writes nothing");
        assert!(
            fx.store
                .records()
                .iter()
                .all(|record| record.key_changed.is_none()),
            "{:#?}",
            fx.store.records()
        );
    }

    /// A line the memo alone earns, once the holder's row is gone, rolls back only what
    /// its own detection recorded when the surface drops it: the memo a first refused key
    /// armed stands, so the refusal holds, and the newcomer's own line is offered again
    /// until a surface takes it, then told once, with the holder's destination derived
    /// from the instance and the remembered identity. Nothing is re-seeded by that line:
    /// the memo still names one holder in one order slot. The holder itself and a stranger
    /// presenting the instance after the row is gone are judged by their grants and add
    /// nothing.
    #[test]
    fn a_dropped_memory_only_own_line_keeps_the_memory_and_is_offered_again() {
        install_log_collector();
        let fx = Fixture::new("trust-probe-presence-memory-only-dropped-own-line");
        let recording = Arc::new(RecordingSurface::default());
        fx.store
            .attach_surface(Arc::downgrade(&recording) as Weak<dyn KnockSurface>);
        fx.store
            .attach_presence(Arc::downgrade(&fx.mesh.0) as Weak<dyn InstancePresence>);
        fx.store.set_collision_protection(true);
        let holder = announced("alpha");
        fx.announce(&holder, t_epoch(2_000));
        fx.trust_identity(&holder.identity_hash, t_epoch(3_000));
        let first = announced("beta");
        fx.announce(&first, t_epoch(2_000));
        fx.trust_identity(&first.identity_hash, t_epoch(3_000));
        let newcomer = announced("alpha");
        let instance = holder.name_hash.as_str();
        let holder_row_gone = t_epoch(2_000) + PEER_TTL;

        assert_eq!(
            present(&fx, &first, instance, t_epoch(4_500)),
            verdict(Decision::Refuse, Rule::IdentityChanged)
        );
        assert_eq!(recording.texts().len(), 1, "{:#?}", recording.texts());

        fx.trust_identity(&newcomer.identity_hash, holder_row_gone);
        let before = fx.file_bytes().unwrap();
        let dropping = Arc::new(DroppingSurface);
        fx.store
            .attach_surface(Arc::downgrade(&dropping) as Weak<dyn KnockSurface>);
        for at in [holder_row_gone, holder_row_gone + PEER_TTL] {
            assert_eq!(
                present(&fx, &newcomer, instance, at),
                verdict(Decision::Refuse, Rule::IdentityChanged),
                "the memo refuses with the holder's row gone"
            );
            let state = fx.store.inner.lock();
            assert_eq!(
                state.presence_memos.get(instance),
                Some(&PresenceMemo {
                    holder: holder.identity_hash.clone(),
                    refused: BTreeSet::from([
                        first.identity_hash.clone(),
                        newcomer.identity_hash.clone()
                    ]),
                    told: BTreeSet::from([first.identity_hash.clone()]),
                }),
                "the memo stands and the dropped own line is not told"
            );
            assert_eq!(state.presence_memo_order.len(), 1);
            assert_eq!(state.presence_surfaced_order.len(), 1);
        }
        assert!(
            warn_snapshot().iter().any(|line| line.contains(
                "was dropped; nothing is marked, the refusal stands and the notice is offered again"
            )),
            "{:#?}",
            warn_snapshot()
        );

        fx.store
            .attach_surface(Arc::downgrade(&recording) as Weak<dyn KnockSurface>);
        assert_eq!(
            present(&fx, &newcomer, instance, holder_row_gone + 2 * PEER_TTL),
            verdict(Decision::Refuse, Rule::IdentityChanged)
        );
        let texts = recording.texts();
        assert_eq!(texts.len(), 2, "offered again: {texts:#?}");
        assert!(
            texts[1].starts_with("error: ")
                && texts[1].contains(&format!(
                    "{} was heard under the key of user {}",
                    short(&holder.destination_hash),
                    holder.identity_hash
                ))
                && texts[1].contains(&format!(
                    "presented under the key of user {}",
                    newcomer.identity_hash
                ))
                && texts[1].contains(&format!(
                    ".mesh access trust session {}",
                    destination_for(&newcomer, instance)
                ))
                && texts[1].contains(&format!(
                    ".mesh access block user {}",
                    newcomer.identity_hash
                )),
            "{}",
            texts[1]
        );
        {
            let state = fx.store.inner.lock();
            assert_eq!(
                state.presence_memos.get(instance),
                Some(&PresenceMemo {
                    holder: holder.identity_hash.clone(),
                    refused: BTreeSet::from([
                        first.identity_hash.clone(),
                        newcomer.identity_hash.clone()
                    ]),
                    told: BTreeSet::from([
                        first.identity_hash.clone(),
                        newcomer.identity_hash.clone()
                    ]),
                }),
                "nothing is re-seeded"
            );
            assert_eq!(state.presence_memo_order.len(), 1);
            assert_eq!(state.presence_surfaced_order.len(), 1);
        }
        assert_eq!(
            present(&fx, &newcomer, instance, holder_row_gone + 3 * PEER_TTL),
            verdict(Decision::Refuse, Rule::IdentityChanged)
        );
        assert_eq!(recording.texts().len(), 2, "told once");

        assert_eq!(
            present(&fx, &holder, instance, holder_row_gone + 3 * PEER_TTL),
            verdict(Decision::Allow, Rule::IdentityTrusted),
            "the memo never refuses the holder it names"
        );
        let late_stranger = announced("alpha");
        assert_eq!(
            present(
                &fx,
                &late_stranger,
                instance,
                holder_row_gone + 3 * PEER_TTL
            ),
            verdict(Decision::Refuse, Rule::DefaultClosed)
        );
        assert_eq!(
            recording.texts().len(),
            2,
            "the holder and a late stranger add nothing: {:#?}",
            recording.texts()
        );
        assert_eq!(fx.file_bytes().unwrap(), before, "judging writes nothing");
    }

    /// A surface that was attached and has since gone away is no surface: the line
    /// reaches nobody, so the pair and the own line are rolled back as with nothing
    /// attached, the memo stands and the verdict refuses once the row has aged out, and a
    /// surface attached later is offered the line on the next presentation.
    #[test]
    fn a_surface_that_went_away_takes_no_line_and_keeps_the_refusal() {
        install_log_collector();
        let fx = Fixture::new("trust-probe-presence-surface-went-away");
        fx.store
            .attach_presence(Arc::downgrade(&fx.mesh.0) as Weak<dyn InstancePresence>);
        fx.store.set_collision_protection(true);
        let gone = Arc::new(RecordingSurface::default());
        fx.store
            .attach_surface(Arc::downgrade(&gone) as Weak<dyn KnockSurface>);
        drop(gone);
        let old = announced("alpha");
        fx.announce(&old, t_epoch(2_000));
        fx.trust_identity(&old.identity_hash, t_epoch(3_000));
        let new = announced("alpha");
        fx.announce(&new, t_epoch(4_000));
        fx.trust_identity(&new.identity_hash, t_epoch(5_000));
        let before = fx.file_bytes().unwrap();
        let instance = new.name_hash.as_str();
        let old_row_gone = t_epoch(2_000) + PEER_TTL;

        assert_eq!(
            present(&fx, &new, instance, t_epoch(4_500)),
            verdict(Decision::Refuse, Rule::IdentityChanged),
            "the live row refuses"
        );
        {
            let state = fx.store.inner.lock();
            assert!(state.presence_surfaced.is_empty());
            assert!(state.presence_surfaced_order.is_empty());
            assert_eq!(
                state.presence_memos.get(instance),
                Some(&PresenceMemo {
                    holder: old.identity_hash.clone(),
                    refused: BTreeSet::from([new.identity_hash.clone()]),
                    told: BTreeSet::new(),
                })
            );
        }
        let dropped = format!("notice for {} was dropped", short(&old.destination_hash));
        assert!(
            !warn_snapshot().iter().any(|line| line.contains(&dropped)),
            "nothing attached is not a drop: {:#?}",
            warn_snapshot()
        );
        assert_eq!(
            present(&fx, &new, instance, old_row_gone),
            verdict(Decision::Refuse, Rule::IdentityChanged),
            "a line nobody could see took nothing from the refusal"
        );

        let surface = Arc::new(RecordingSurface::default());
        fx.store
            .attach_surface(Arc::downgrade(&surface) as Weak<dyn KnockSurface>);
        assert_eq!(
            present(&fx, &new, instance, t_epoch(4_600)),
            verdict(Decision::Refuse, Rule::IdentityChanged)
        );
        assert_eq!(surface.texts().len(), 1, "{:#?}", surface.texts());
        assert_eq!(
            present(&fx, &new, instance, old_row_gone),
            verdict(Decision::Refuse, Rule::IdentityChanged),
            "the memo refuses as before"
        );
        assert_eq!(fx.file_bytes().unwrap(), before, "judging writes nothing");
    }

    /// With `collision_protection` off the own-line rule is not applied: the pair's one
    /// warning is all the human hears, so once a stranger has spent it an identity trusted
    /// for all destinations presenting the same instance is served and told nothing, and
    /// so is the next such identity; no memo is armed, a served presentation being no
    /// refusal, and nothing is written.
    #[test]
    fn with_protection_off_a_trusted_for_all_presenter_after_a_stranger_adds_no_line() {
        let fx = Fixture::new("trust-probe-presence-protection-off-no-own-line");
        let surface = Arc::new(RecordingSurface::default());
        fx.store
            .attach_surface(Arc::downgrade(&surface) as Weak<dyn KnockSurface>);
        fx.store
            .attach_presence(Arc::downgrade(&fx.mesh.0) as Weak<dyn InstancePresence>);
        let holder = announced("alpha");
        fx.announce(&holder, t_epoch(2_000));
        fx.trust_identity(&holder.identity_hash, t_epoch(3_000));
        let first = announced("beta");
        fx.announce(&first, t_epoch(2_000));
        fx.trust_identity(&first.identity_hash, t_epoch(3_000));
        let second = announced("gamma");
        fx.announce(&second, t_epoch(2_000));
        fx.trust_identity(&second.identity_hash, t_epoch(3_000));
        let stranger = announced("alpha");
        let before = fx.file_bytes().unwrap();
        let instance = holder.name_hash.as_str();

        assert_eq!(
            present(&fx, &stranger, instance, t_epoch(4_500)),
            verdict(Decision::Refuse, Rule::DefaultClosed)
        );
        assert_eq!(surface.texts().len(), 1, "{:#?}", surface.texts());

        for (peer, at) in [
            (&first, t_epoch(4_600)),
            (&second, t_epoch(4_650)),
            (&first, t_epoch(4_690)),
        ] {
            assert_eq!(
                present(&fx, peer, instance, at),
                verdict(Decision::Allow, Rule::IdentityTrusted),
                "protection off serves"
            );
            assert_eq!(
                surface.texts().len(),
                1,
                "one line per pair, no own line: {:#?}",
                surface.texts()
            );
        }
        {
            let state = fx.store.inner.lock();
            assert!(
                state.presence_memos.is_empty(),
                "{:#?}",
                state.presence_memos
            );
            assert!(state.presence_memo_order.is_empty());
            assert!(
                state
                    .presence_surfaced
                    .contains(&(instance.to_string(), holder.identity_hash.clone()))
            );
        }
        assert_eq!(fx.file_bytes().unwrap(), before, "judging writes nothing");
    }

    mod people_section_tests {
        use super::*;
        use crate::mesh::people::{AliasSource, AliasUse, NAME_TAKEN};
        use crate::testing::{debug_snapshot, info_snapshot, install_log_collector, warn_snapshot};

        fn trust_labelled(fx: &Fixture, peer: &Announced, label: &str, at: SystemTime) {
            fx.store
                .trust_destination(
                    &fx.mesh,
                    &peer.destination_hash,
                    TrustOptions {
                        label: Some(label.to_string()),
                        note: None,
                    },
                    at,
                )
                .unwrap();
        }

        fn person_name(store: &TrustStore, identity: &str) -> Option<String> {
            store
                .people(&[])
                .person(identity)
                .map(|alias| alias.text.clone())
        }

        fn session_name(store: &TrustStore, identity: &str, destination: &str) -> Option<String> {
            store
                .people(&[])
                .session(identity, destination)
                .map(|alias| alias.text.clone())
        }

        fn file_text(fx: &Fixture) -> String {
            String::from_utf8(fx.file_bytes().unwrap()).unwrap()
        }

        fn trust_path(tmp: &TempDir) -> PathBuf {
            let path = mesh_config_dir(&tmp.path).join("trust.yaml");
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            path
        }

        #[test]
        fn naming_a_stranger_leaves_it_a_stranger() {
            let fx = Fixture::new("trust-people-stranger");
            let stranger = announced("alpha");
            fx.announce(&stranger, t_epoch(1_000));
            let (id, dest) = (&stranger.identity_hash, &stranger.destination_hash);

            fx.store.set_person_alias(id, Some("Bea"), &[]).unwrap();
            fx.store
                .set_session_alias(id, dest, Some("review"), &[])
                .unwrap();
            assert!(
                fx.store
                    .record_advertised(id, dest, Some("Beatrice"), Some("temp"))
                    .unwrap()
            );

            assert_eq!(person_name(&fx.store, id).as_deref(), Some("Bea"));
            assert_eq!(session_name(&fx.store, id, dest).as_deref(), Some("review"));
            for store in [&fx.store, &fx.reopen()] {
                assert_eq!(store.identity_standing(id), IdentityStanding::Unknown);
                assert!(!store.knows_identity(id));
                assert!(!store.is_trusted_identity(id));
                assert!(!store.is_blocked_identity(id));
                let verdict = store.authorize(id, dest);
                assert_eq!(
                    (verdict.decision, verdict.rule),
                    (Decision::Refuse, Rule::DefaultClosed)
                );
                assert_eq!(
                    store.verdicts([(id.as_str(), dest.as_str())]),
                    [(verdict, IdentityStanding::Unknown)]
                );
                assert!(!store.may_be_asked_for(dest));
                assert!(store.records().is_empty(), "{:#?}", store.records());
            }
            let text = file_text(&fx);
            for section in [
                "identities",
                "destinations",
                "denied_destinations",
                "blocked_identities",
            ] {
                assert!(
                    text.contains(&format!("\n{section}: {{}}\n")),
                    "{section} holds nothing: {text}"
                );
            }
        }

        #[test]
        fn revoke_and_block_keep_a_persons_names_and_forget_erases_them() {
            let fx = Fixture::new("trust-people-lifecycle");
            let peer = announced("alpha");
            fx.announce(&peer, t_epoch(1_000));
            let (id, dest) = (&peer.identity_hash, &peer.destination_hash);
            trust_labelled(&fx, &peer, "laptop", t_epoch(1_000));
            fx.store.set_person_alias(id, Some("Alex"), &[]).unwrap();
            let named = (Some("Alex".to_string()), Some("laptop".to_string()));
            let names =
                |store: &TrustStore| (person_name(store, id), session_name(store, id, dest));
            assert_eq!(names(&fx.store), named);

            fx.store.untrust_destination(&fx.mesh, dest, false).unwrap();
            assert_eq!(
                names(&fx.store),
                named,
                "revoking the session keeps the names"
            );

            fx.store
                .trust_destination(&fx.mesh, dest, TrustOptions::default(), t_epoch(1_100))
                .unwrap();
            assert_eq!(
                record(&fx.store, dest).label.as_deref(),
                Some("laptop"),
                "a re-trusted session is listed under the name it kept"
            );
            fx.trust_identity(id, t_epoch(1_200));
            fx.store.untrust_identity(&fx.mesh, id, false).unwrap();
            assert_eq!(
                names(&fx.store),
                named,
                "revoking the person keeps the names"
            );

            fx.store
                .deny_destination(&fx.mesh, dest, None, t_epoch(1_300), false)
                .unwrap();
            assert_eq!(
                names(&fx.store),
                named,
                "blocking the session keeps the names"
            );

            fx.store
                .block_identity(&fx.mesh, id, None, t_epoch(1_400))
                .unwrap();
            assert_eq!(fx.store.identity_standing(id), IdentityStanding::Blocked);
            assert_eq!(
                names(&fx.store),
                named,
                "blocking the person keeps the names"
            );
            assert_eq!(names(&fx.reopen()), named, "and the file keeps them");

            assert!(fx.store.forget_identity(&fx.mesh, id, true).unwrap().names);
            assert_eq!(names(&fx.store), named, "a dry run erases nothing");

            fx.store.forget_identity(&fx.mesh, id, false).unwrap();
            assert_eq!(names(&fx.store), (None, None));
            assert_eq!(names(&fx.reopen()), (None, None));
            assert!(!file_text(&fx).contains("\npeople:"), "{}", file_text(&fx));
        }

        #[test]
        fn forget_erases_the_names_of_a_stranger_named_and_nothing_else() {
            let fx = Fixture::new("trust-people-forget-stranger");
            let (stranger, other) = (fake_hash(0x31), fake_hash(0x32));
            fx.store
                .set_person_alias(&stranger, Some("Bea"), &[])
                .unwrap();
            fx.store.set_person_alias(&other, Some("Cy"), &[]).unwrap();

            let forgotten = fx
                .store
                .forget_identity(&fx.mesh, &stranger, false)
                .unwrap();

            assert_eq!(
                forgotten,
                Forgotten {
                    names: true,
                    ..Forgotten::default()
                },
                "only the names were held"
            );
            assert!(!forgotten.is_empty(), "names are something to forget");
            let reopened = fx.reopen();
            assert_eq!(person_name(&reopened, &stranger), None);
            assert_eq!(person_name(&reopened, &other).as_deref(), Some("Cy"));
        }

        #[test]
        fn a_trust_label_is_the_owners_alias_and_is_never_written_on_the_record() {
            let fx = Fixture::new("trust-people-label");
            let peer = announced("alpha");
            fx.announce(&peer, t_epoch(1_000));
            let (id, dest) = (&peer.identity_hash, &peer.destination_hash);
            trust_labelled(&fx, &peer, "Bob desk", t_epoch(1_000));
            fx.store
                .trust_identity(
                    &fx.mesh,
                    id,
                    TrustOptions {
                        label: Some("Bob".to_string()),
                        note: Some("met at the meetup".to_string()),
                    },
                    t_epoch(1_000),
                )
                .unwrap();

            assert_eq!(record(&fx.store, id).label.as_deref(), Some("Bob"));
            assert_eq!(record(&fx.store, dest).label.as_deref(), Some("Bob desk"));
            assert_eq!(
                record(&fx.store, id).note.as_deref(),
                Some("met at the meetup")
            );
            let people = fx.store.people(&[]);
            assert_eq!(people.person(id).unwrap().source, AliasSource::Owner);
            assert_eq!(people.session(id, dest).unwrap().source, AliasSource::Owner);
            let text = file_text(&fx);
            assert!(!text.contains("    label:"), "{text}");
            assert!(text.contains("\npeople:\n"), "{text}");

            trust_labelled(&fx, &peer, " ", t_epoch(1_100));
            assert_eq!(record(&fx.store, dest).label, None, "a blank label clears");
            assert_eq!(record(&fx.store, id).label.as_deref(), Some("Bob"));
        }

        #[test]
        fn labels_in_an_older_file_move_into_the_people_section_on_load_and_persist_on_the_next_write()
         {
            let tmp = TempDir::new("trust-people-migrate");
            let path = trust_path(&tmp);
            let (own, peer, blank, dest) = (
                fake_hash(0x11),
                fake_hash(0x22),
                fake_hash(0x33),
                fake_hash(0x44),
            );
            let ts = "2026-01-01T00:00:00Z";
            let identity = |hash: &str, label: &str, all: bool| {
                format!(
                    "  {hash}:\n    added_at: {ts}\n    last_seen_at: {ts}\n    label: {label}\n    note: null\n    all_destinations: {all}\n"
                )
            };
            let old = format!(
                "version: {TRUST_FILE_VERSION}\nidentities:\n{}{}{}destinations:\n  {dest}:\n    identity: {peer}\n    added_at: {ts}\n    last_seen_at: {ts}\n    label: laptop\n    note: null\nself_trust_seeded: true\n",
                identity(&own, SELF_TRUST_LABEL, true),
                identity(&peer, "Alex", false),
                identity(&blank, "'  '", false),
            );
            fs::write(&path, &old).unwrap();

            let store = TrustStore::open(&tmp.path).unwrap();
            assert_eq!(
                fs::read_to_string(&path).unwrap(),
                old,
                "loading writes nothing"
            );
            assert_eq!(
                record(&store, &own).label.as_deref(),
                Some(SELF_TRUST_LABEL)
            );
            assert_eq!(record(&store, &peer).label.as_deref(), Some("Alex"));
            assert_eq!(record(&store, &dest).label.as_deref(), Some("laptop"));
            assert_eq!(
                record(&store, &blank).label,
                None,
                "a blank label is no name"
            );
            let people = store.people(&[]);
            assert_eq!(
                people.person(&own),
                None,
                "this node's own mark is not a name"
            );
            let alex = people.person(&peer).unwrap();
            assert_eq!(
                (alex.text.as_str(), alex.source, alex.status),
                ("Alex", AliasSource::Owner, AliasUse::Addressable)
            );
            assert_eq!(
                session_name(&store, &peer, &dest).as_deref(),
                Some("laptop")
            );
            let records = store.records();

            store.set_person_alias(&blank, Some("Kim"), &[]).unwrap();
            let written = fs::read_to_string(&path).unwrap();
            assert_eq!(
                written.matches("label:").count(),
                1,
                "only the own mark stays a label: {written}"
            );
            assert!(
                written.contains(&format!("label: {SELF_TRUST_LABEL}\n")),
                "{written}"
            );
            let file: TrustFile = serde_yaml::from_str(&written).unwrap();
            assert_eq!(file.people[&peer].alias.as_deref(), Some("Alex"));
            assert_eq!(
                file.people[&peer].sessions[&dest].alias.as_deref(),
                Some("laptop")
            );
            assert_eq!(file.people[&blank].alias.as_deref(), Some("Kim"));
            assert!(!file.people.contains_key(&own));

            let reopened = TrustStore::open(&tmp.path).unwrap();
            let mut expected = records;
            expected
                .iter_mut()
                .filter(|record| record.hash == blank)
                .for_each(|record| record.label = Some("Kim".to_string()));
            assert_eq!(
                reopened.records(),
                expected,
                "the migrated file reads the same"
            );
            let mut again = parse_trust_file(&path, &written).unwrap();
            let once = again.clone();
            migrate_labels(&mut again);
            assert_eq!(again, once, "migrating a migrated list changes nothing");
            let mut old_file = parse_trust_file(&path, &old).unwrap();
            let migrated = old_file.clone();
            migrate_labels(&mut old_file);
            assert_eq!(
                old_file, migrated,
                "a second pass over the old file changes nothing"
            );
        }

        #[test]
        fn a_people_alias_already_on_file_wins_over_a_leftover_label() {
            let tmp = TempDir::new("trust-people-migrate-both");
            let path = trust_path(&tmp);
            let peer = fake_hash(0x22);
            let ts = "2026-01-01T00:00:00Z";
            fs::write(
                &path,
                format!(
                    "version: {TRUST_FILE_VERSION}\nidentities:\n  {peer}:\n    added_at: {ts}\n    last_seen_at: {ts}\n    label: Old\n    note: null\n    all_destinations: true\npeople:\n  {peer}:\n    alias: New\n"
                ),
            )
            .unwrap();

            let store = TrustStore::open(&tmp.path).unwrap();

            assert_eq!(record(&store, &peer).label.as_deref(), Some("New"));
            assert_eq!(person_name(&store, &peer).as_deref(), Some("New"));
        }

        /// Two labels an older file kept that read the same become two owner aliases
        /// that collide: both are kept, and the people view marks both hidden. The trust
        /// listing reads the people view, so a hidden name labels no record.
        #[test]
        fn colliding_migrated_labels_are_kept_but_hidden() {
            let tmp = TempDir::new("trust-people-migrate-collide");
            let path = trust_path(&tmp);
            let (a, b, c) = (fake_hash(0x21), fake_hash(0x22), fake_hash(0x23));
            let ts = "2026-01-01T00:00:00Z";
            let identity = |hash: &str, label: &str| {
                format!(
                    "  {hash}:\n    added_at: {ts}\n    last_seen_at: {ts}\n    label: {label}\n    note: null\n    all_destinations: true\n"
                )
            };
            fs::write(
                &path,
                format!(
                    "version: {TRUST_FILE_VERSION}\nidentities:\n{}{}{}",
                    identity(&a, "Sam"),
                    identity(&b, "sam"),
                    identity(&c, "Kim"),
                ),
            )
            .unwrap();

            let store = TrustStore::open(&tmp.path).unwrap();
            let people = store.people(&[]);
            for hash in [&a, &b] {
                let alias = people.person(hash).unwrap();
                assert_eq!(alias.source, AliasSource::Owner);
                assert_eq!(alias.status, AliasUse::Hidden, "{}", alias.text);
                assert!(!alias.displayable() && !alias.addressable());
            }
            assert!(people.person(&c).unwrap().addressable());
            let people = store.people(&["kim"]);
            assert_eq!(
                people.person(&c).unwrap().status,
                AliasUse::Hidden,
                "a name reading as an own session is hidden too"
            );
            assert_eq!(
                record(&store, &a).label,
                None,
                "the trust listing reads the people view, so a hidden name labels nothing"
            );
            assert_eq!(
                record(&store, &c).label.as_deref(),
                Some("Kim"),
                "a shown name labels its record as stored"
            );

            store.set_person_alias(&c, Some("Kit"), &[]).unwrap();
            let file: TrustFile =
                serde_yaml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
            assert_eq!(
                file.people[&a].alias.as_deref(),
                Some("Sam"),
                "kept on file"
            );
            assert_eq!(
                file.people[&b].alias.as_deref(),
                Some("sam"),
                "kept on file"
            );
        }

        #[test]
        fn a_non_canonical_hash_in_the_people_section_is_refused_at_load() {
            let tmp = TempDir::new("trust-people-non-canonical");
            let path = trust_path(&tmp);
            let upper = fake_hash(0xab).to_ascii_uppercase();
            for (text, section) in [
                (
                    format!(
                        "version: {TRUST_FILE_VERSION}\npeople:\n  {upper}:\n    alias: Alex\n"
                    ),
                    "`people`",
                ),
                (
                    format!(
                        "version: {TRUST_FILE_VERSION}\npeople:\n  {}:\n    sessions:\n      {upper}:\n        advertised: temp\n",
                        fake_hash(0x01)
                    ),
                    "`people (sessions field)`",
                ),
            ] {
                fs::write(&path, &text).unwrap();
                let err = format!("{:#}", TrustStore::open(&tmp.path).err().unwrap());
                assert!(err.contains(section), "{err}");
            }
            fs::write(
                &path,
                format!(
                    "version: {TRUST_FILE_VERSION}\npeople:\n  {}:\n    nickname: Al\n",
                    fake_hash(0x01)
                ),
            )
            .unwrap();
            assert!(
                TrustStore::open(&tmp.path).is_err(),
                "an unknown people field is refused"
            );
        }

        #[test]
        fn an_owner_alias_breaking_a_rule_or_taken_is_refused_and_nothing_is_written() {
            let fx = Fixture::new("trust-people-refusals");
            let (a, b, d) = (fake_hash(0x01), fake_hash(0x02), fake_hash(0x03));
            fx.store.set_person_alias(&a, Some("Alex"), &[]).unwrap();
            let before = fx.file_bytes();

            for (identity, destination, name, own, needle) in [
                (&b, None, "you", &[][..], "reserved"),
                (&b, None, "a/b", &[][..], "`/`"),
                (&b, None, "deadbeef", &[][..], "hash"),
                (&b, None, "  ", &[][..], "empty"),
                (&b, None, "bad\u{7}", &[][..], "control"),
                (&b, None, "ALEX", &[][..], NAME_TAKEN),
                (&b, None, "Main", &["main"][..], NAME_TAKEN),
                (&b, Some(&d), "alex", &[][..], NAME_TAKEN),
            ] {
                let err = match destination {
                    None => fx.store.set_person_alias(identity, Some(name), own),
                    Some(destination) => {
                        fx.store
                            .set_session_alias(identity, destination, Some(name), own)
                    }
                }
                .unwrap_err()
                .to_string();
                assert!(err.contains(needle), "{name:?}: {err}");
                assert_eq!(fx.file_bytes(), before, "{name:?} wrote");
            }
            let err = fx
                .store
                .set_person_alias("not-a-hash", Some("Kim"), &[])
                .unwrap_err()
                .to_string();
            assert!(err.contains("not a valid identity hash"), "{err}");

            fx.store
                .set_person_alias(&a.to_ascii_uppercase(), Some(" Alex "), &[])
                .unwrap();
            assert_eq!(
                fx.file_bytes(),
                before,
                "the same name again writes nothing"
            );
            fx.store
                .set_session_alias(&b, &d, Some("alex-review"), &[])
                .unwrap();
            assert_eq!(
                session_name(&fx.store, &b, &d).as_deref(),
                Some("alex-review")
            );
            let own = fake_hash(0x04);
            fx.store
                .set_session_alias(&a, &own, Some("alex"), &[])
                .unwrap();
            assert_eq!(
                session_name(&fx.store, &a, &own).as_deref(),
                Some("alex"),
                "a session may read as its own user's name"
            );
            fx.store.set_session_alias(&a, &own, None, &[]).unwrap();

            fx.store.set_person_alias(&a, None, &[]).unwrap();
            assert_eq!(person_name(&fx.store, &a), None);
            fx.store.set_session_alias(&b, &d, None, &[]).unwrap();
            assert!(!file_text(&fx).contains("\npeople:"), "{}", file_text(&fx));
        }

        #[test]
        fn a_card_replaces_its_advertised_names_and_never_the_owners() {
            let fx = Fixture::new("trust-people-advertised");
            let (id, dest) = (fake_hash(0x01), fake_hash(0x02));
            let advertised = |store: &TrustStore| -> Option<String> {
                store.loaded().file.people.get(&id)?.advertised.clone()
            };

            assert!(
                fx.store
                    .record_advertised(&id, &dest, Some("Alexandra"), Some("temp"))
                    .unwrap()
            );
            let alexandra = fx.store.people(&[]).person(&id).cloned().unwrap();
            assert_eq!(
                (alexandra.text.as_str(), alexandra.source),
                ("Alexandra", AliasSource::Advertised)
            );
            assert_eq!(session_name(&fx.store, &id, &dest).as_deref(), Some("temp"));

            let before = fx.file_bytes();
            assert!(
                !fx.store
                    .record_advertised(&id, &dest, Some("Alexandra"), Some("temp"))
                    .unwrap()
            );
            assert!(
                !fx.store
                    .record_advertised(
                        &id,
                        &dest,
                        Some("\u{1b}[1mAlexandra\u{200b}"),
                        Some(" temp ")
                    )
                    .unwrap(),
                "the cleaned card reads the same"
            );
            assert_eq!(fx.file_bytes(), before, "an unchanged card writes nothing");

            assert!(
                fx.store
                    .record_advertised(&id, &dest, Some("Alexandra"), Some("named-session"))
                    .unwrap()
            );
            assert_eq!(
                session_name(&fx.store, &id, &dest).as_deref(),
                Some("named-session"),
                "a renamed session replaces the name the earlier card gave"
            );

            fx.store.set_person_alias(&id, Some("Alex"), &[]).unwrap();
            fx.store
                .record_advertised(&id, &dest, Some("Lexi"), Some("named-session"))
                .unwrap();
            let alex = fx.store.people(&[]).person(&id).cloned().unwrap();
            assert_eq!(
                (alex.text.as_str(), alex.source),
                ("Alex", AliasSource::Owner)
            );
            assert_eq!(advertised(&fx.store).as_deref(), Some("Lexi"));

            fx.store.record_advertised(&id, &dest, None, None).unwrap();
            assert_eq!(
                advertised(&fx.store),
                None,
                "a card without the field clears it"
            );
            assert_eq!(session_name(&fx.store, &id, &dest), None);
            assert_eq!(person_name(&fx.reopen(), &id).as_deref(), Some("Alex"));
        }

        #[test]
        fn a_colliding_advertised_name_is_kept_but_neither_shown_nor_addressable() {
            let fx = Fixture::new("trust-people-collision");
            let (a, b, d) = (fake_hash(0x01), fake_hash(0x02), fake_hash(0x03));
            fx.store.set_person_alias(&a, Some("Sam"), &[]).unwrap();
            fx.store
                .record_advertised(&b, &d, Some("sam"), Some("you"))
                .unwrap();

            let people = fx.reopen().people(&[]);
            assert!(people.person(&a).unwrap().addressable());
            let sam = people.person(&b).unwrap();
            assert_eq!(sam.text, "sam", "the colliding name is stored");
            assert!(!sam.displayable() && !sam.addressable());
            let you = people.session(&b, &d).unwrap();
            assert_eq!(
                you.status,
                AliasUse::DisplayOnly,
                "a reserved word is never an address"
            );
        }

        #[test]
        fn no_name_reaches_a_log_line() {
            install_log_collector();
            let fx = Fixture::new("trust-people-unlogged");
            let peer = announced("alpha");
            fx.announce(&peer, t_epoch(1_000));
            let (id, dest) = (&peer.identity_hash, &peer.destination_hash);
            let names = [
                "Quilliam-pp1",
                "Quilliam-pp2",
                "Quilliam-pp3",
                "Quilliam-pp4",
                "Quilliam-pp5",
            ];
            trust_labelled(&fx, &peer, names[0], t_epoch(1_000));
            fx.store.set_person_alias(id, Some(names[1]), &[]).unwrap();
            fx.store
                .record_advertised(id, dest, Some(names[2]), Some(names[3]))
                .unwrap();
            fx.store
                .set_session_alias(id, dest, Some(names[4]), &[])
                .unwrap();
            let _ = fx
                .store
                .set_person_alias(&fake_hash(0x09), Some(names[1]), &[]);
            fx.store.forget_identity(&fx.mesh, id, false).unwrap();

            let logged: Vec<String> = debug_snapshot()
                .into_iter()
                .chain(info_snapshot())
                .chain(warn_snapshot())
                .collect();
            assert!(
                logged
                    .iter()
                    .any(|line| line.contains(&format!("names of identity {}", short(id)))),
                "the collector reached the store's debug line"
            );
            for name in names {
                assert!(
                    !logged.iter().any(|line| line.contains(name)),
                    "{name} was logged"
                );
            }
        }
    }
}
