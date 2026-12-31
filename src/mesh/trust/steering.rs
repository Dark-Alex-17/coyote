use super::events::TrustMutation;
use super::file::{DelegationGrant, DelegationKind, Stamp, TrustFile};
use super::names::namer_of;
use super::{TrustStore, normalize_hash, same_hash, valid_hash};

use anyhow::{Result, anyhow, bail};
use std::collections::{BTreeMap, BTreeSet};
use std::time::SystemTime;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SteeringGrant {
    pub(crate) granted_at: SystemTime,
    pub(crate) max_per_hour: Option<u32>,
}

impl SteeringGrant {
    /// The hourly bound the grant holds its user to: its own, else `config`, the
    /// `mesh.steering.max_per_hour` setting. `0` is unlimited.
    pub(crate) fn max_per_hour_or(&self, config: u32) -> u32 {
        self.max_per_hour.unwrap_or(config)
    }
}

/// The steering records of an identity that a sweep of it takes, or would take.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct DroppedDelegations {
    pub(crate) steering_grant: bool,
    /// How many of its sessions were kept out of steering.
    pub(crate) exclusions: usize,
}

impl DroppedDelegations {
    pub(crate) fn is_empty(&self) -> bool {
        !self.steering_grant && self.exclusions == 0
    }
}

/// Every steering grant and every exclusion on the list, by identity hash.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SteeringRecords {
    pub(crate) grants: BTreeMap<String, SteeringGrant>,
    pub(crate) exclusions: BTreeMap<String, BTreeSet<String>>,
}

/// What a steering record would do for an identity, for the refusal to name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SteeringAct {
    Grant,
    Exclude,
}

impl SteeringAct {
    fn refused(self) -> &'static str {
        match self {
            Self::Grant => "they cannot be granted steering",
            Self::Exclude => "none of their sessions can be kept out of steering",
        }
    }
}

/// The steering grants and exclusions: owner-only records that no access decision reads.
/// Like the people section, writing them needs no running mesh and fires no trust event.
impl TrustStore {
    /// Refuses an identity a steering record may not name: one the list on disk does not
    /// know, since a session-only record would not survive a restart, and a blocked one.
    /// The writers check again under their lock; this lets a verb refuse before it asks.
    pub(crate) fn check_steerable(&self, identity_hash: &str, act: SteeringAct) -> Result<()> {
        let identity = valid_hash("identity", identity_hash)?;
        let state = self.loaded();
        refuse_unsteerable(&state.file, state.own_identity.as_deref(), &identity, act)
    }

    /// Grants `identity_hash` steering, replacing a steering grant it already holds and
    /// keeping its grants of any other kind. Refused as `check_steerable` refuses.
    pub(crate) fn grant_steering(
        &self,
        identity_hash: &str,
        max_per_hour: Option<u32>,
        now: SystemTime,
    ) -> Result<()> {
        let identity = valid_hash("identity", identity_hash)?;
        let mut state = self.writing()?;
        refuse_unsteerable(
            &state.file,
            state.own_identity.as_deref(),
            &identity,
            SteeringAct::Grant,
        )?;
        let mut file = state.file.clone();
        let grants = file.delegations.entry(identity.clone()).or_default();
        grants.retain(|grant| !is_steering(grant));
        grants.push(DelegationGrant {
            kind: DelegationKind::Steering {
                granted_at: Stamp::new(now),
                max_per_hour,
            },
        });
        self.commit(&mut state, file, TrustMutation::Steering { identity })
    }

    /// Takes back the steering grant alone: the identity's exclusions stay, so a later
    /// grant starts from them. Refused when there is no steering grant to take back.
    pub(crate) fn revoke_steering(&self, identity_hash: &str) -> Result<()> {
        let identity = valid_hash("identity", identity_hash)?;
        let mut state = self.writing()?;
        let mut file = state.file.clone();
        let own_identity = state.own_identity.clone();
        let Some(grants) = file.delegations.get_mut(&identity) else {
            return Err(no_steering_grant(&file, own_identity.as_deref(), &identity));
        };
        let held = grants.len();
        grants.retain(|grant| !is_steering(grant));
        if grants.len() == held {
            return Err(no_steering_grant(&file, own_identity.as_deref(), &identity));
        }
        if grants.is_empty() {
            file.delegations.remove(&identity);
        }
        self.commit(&mut state, file, TrustMutation::Steering { identity })
    }

    /// Refuses steering from `destination_hash`, one of the sending sessions of
    /// `identity_hash`, with or without a grant; it is never one of your own destinations.
    /// Refused as `check_steerable` refuses. Both hashes are stored lower-case. Returns
    /// whether anything was written.
    pub(crate) fn exclude_destination(
        &self,
        identity_hash: &str,
        destination_hash: &str,
    ) -> Result<bool> {
        let identity = valid_hash("identity", identity_hash)?;
        let destination = valid_hash("destination", destination_hash)?;
        let mut state = self.writing()?;
        refuse_unsteerable(
            &state.file,
            state.own_identity.as_deref(),
            &identity,
            SteeringAct::Exclude,
        )?;
        let mut file = state.file.clone();
        if !file
            .steering_exclusions
            .entry(identity.clone())
            .or_default()
            .insert(destination)
        {
            return Ok(false);
        }
        self.commit(&mut state, file, TrustMutation::Steering { identity })?;
        Ok(true)
    }

    /// Lifts an exclusion. Returns whether there was one to lift.
    pub(crate) fn include_destination(
        &self,
        identity_hash: &str,
        destination_hash: &str,
    ) -> Result<bool> {
        let identity = valid_hash("identity", identity_hash)?;
        let destination = valid_hash("destination", destination_hash)?;
        let mut state = self.writing()?;
        let mut file = state.file.clone();
        let Some(excluded) = file.steering_exclusions.get_mut(&identity) else {
            return Ok(false);
        };
        if !excluded.remove(&destination) {
            return Ok(false);
        }
        if excluded.is_empty() {
            file.steering_exclusions.remove(&identity);
        }
        self.commit(&mut state, file, TrustMutation::Steering { identity })?;
        Ok(true)
    }

    pub(crate) fn steering_grant(&self, identity_hash: &str) -> Option<SteeringGrant> {
        let identity = normalize_hash(identity_hash);
        steering_grant_in(self.loaded().file.delegations.get(&identity)?)
    }

    pub(crate) fn steering_records(&self) -> SteeringRecords {
        let state = self.loaded();
        SteeringRecords {
            grants: state
                .file
                .delegations
                .iter()
                .filter_map(|(identity, grants)| {
                    Some((identity.clone(), steering_grant_in(grants)?))
                })
                .collect(),
            exclusions: state.file.steering_exclusions.clone(),
        }
    }

    /// What a forget, block or revoke of the identity would take of its steering records.
    pub(crate) fn delegations_of(&self, identity_hash: &str) -> DroppedDelegations {
        delegations_in(&self.loaded().file, &normalize_hash(identity_hash))
    }

    pub(crate) fn is_excluded(&self, identity_hash: &str, destination_hash: &str) -> bool {
        let identity = normalize_hash(identity_hash);
        let destination = normalize_hash(destination_hash);
        self.loaded()
            .file
            .steering_exclusions
            .get(&identity)
            .is_some_and(|excluded| excluded.contains(&destination))
    }
}

/// Drops every delegation the identity holds, of every kind, and its exclusions, for the
/// forget, block and revoke of an identity to take them in their own write: a sweep of an
/// identity leaves nothing it was let do.
pub(super) fn drop_delegations_of(file: &mut TrustFile, identity: &str) -> DroppedDelegations {
    let dropped = delegations_in(file, identity);
    file.delegations.remove(identity);
    file.steering_exclusions.remove(identity);
    dropped
}

/// Whether the identity holds a delegation of any kind or a steering exclusion. Wider
/// than `DroppedDelegations::is_empty`, which reports steering only and so misses a
/// lone work grant.
pub(super) fn holds_delegations(file: &TrustFile, identity: &str) -> bool {
    file.delegations.contains_key(identity) || file.steering_exclusions.contains_key(identity)
}

fn delegations_in(file: &TrustFile, identity: &str) -> DroppedDelegations {
    DroppedDelegations {
        steering_grant: file
            .delegations
            .get(identity)
            .is_some_and(|grants| grants.iter().any(is_steering)),
        exclusions: file
            .steering_exclusions
            .get(identity)
            .map_or(0, BTreeSet::len),
    }
}

fn steering_grant_in(grants: &[DelegationGrant]) -> Option<SteeringGrant> {
    grants.iter().find_map(|grant| match grant.kind {
        DelegationKind::Steering {
            granted_at,
            max_per_hour,
        } => Some(SteeringGrant {
            granted_at: granted_at.0,
            max_per_hour,
        }),
        DelegationKind::Work(_) => None,
    })
}

fn is_steering(grant: &DelegationGrant) -> bool {
    matches!(grant.kind, DelegationKind::Steering { .. })
}

/// An identity record on disk, or a destination record on disk bound to the identity.
pub(super) fn known_on_disk(file: &TrustFile, identity: &str) -> bool {
    file.identities.contains_key(identity)
        || file
            .destinations
            .values()
            .any(|entry| same_hash(&entry.identity, identity))
}

fn refuse_unsteerable(
    file: &TrustFile,
    own_identity: Option<&str>,
    identity: &str,
    act: SteeringAct,
) -> Result<()> {
    let user = || namer_of(file, own_identity).user(Some(identity));
    if file.blocked_identities.contains_key(identity) {
        bail!(
            "{} ({identity}) is blocked, so {}; .mesh access unblock user {identity} lifts the block.",
            user(),
            act.refused()
        );
    }
    if !known_on_disk(file, identity) {
        bail!(
            "{} ({identity}) is not on your trust list, so {}; .mesh people list shows the users you know, and .mesh access trust user {identity} trusts them first.",
            user(),
            act.refused()
        );
    }
    Ok(())
}

fn no_steering_grant(
    file: &TrustFile,
    own_identity: Option<&str>,
    identity: &str,
) -> anyhow::Error {
    anyhow!(
        "{} ({identity}) holds no steering grant, so there is nothing to revoke.",
        namer_of(file, own_identity).user(Some(identity))
    )
}
