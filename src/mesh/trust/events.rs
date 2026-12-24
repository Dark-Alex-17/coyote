use super::{TrustChange, TrustStore};
use crate::mesh::short;

use std::fmt;
use std::sync::Arc;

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
pub(super) enum TrustMutation {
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
    /// The identity's steering grant or exclusions changed. They are not trust grants,
    /// so nobody is notified.
    Steering {
        identity: String,
    },
    /// The identity's work grant changed. Like steering, it is not a trust grant, so
    /// nobody is notified. The grant stays out of the log line: its label and note are
    /// the owner's own.
    Work {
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
            Self::Steering { identity } => {
                write!(f, "steering of identity {}", short(identity))
            }
            Self::Work { identity } => {
                write!(f, "work grant of identity {}", short(identity))
            }
        }
    }
}

impl TrustMutation {
    pub(super) fn notify(self, observer: &dyn TrustObserver) {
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
            | Self::Names { .. }
            | Self::Steering { .. }
            | Self::Work { .. } => {}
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

impl TrustStore {
    /// Installs who hears about grants and revocations; the one before it is dropped.
    pub(crate) fn set_observer(&self, observer: Arc<dyn TrustObserver>) {
        self.observer.store(Some(Arc::new(observer)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::test_support::fake_hash;

    use parking_lot::Mutex;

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
            TrustMutation::Steering {
                identity: identity.clone(),
            },
            TrustMutation::Work {
                identity: identity.clone(),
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
}
