#![cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "no caller until the steering grant commands use this API"
    )
)]

use super::events::TrustMutation;
use super::file::{DelegationGrant, DelegationKind, Stamp, TrustFile};
use super::names::namer_of;
use super::{TrustStore, normalize_hash, same_hash, valid_hash};

use anyhow::{Result, anyhow, bail};
use std::time::SystemTime;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SteeringGrant {
    pub(crate) granted_at: SystemTime,
    pub(crate) max_per_hour: Option<u32>,
}

/// The steering grants and exclusions: owner-only records that no access decision reads.
/// Like the people section, writing them needs no running mesh and fires no trust event.
impl TrustStore {
    /// Grants `identity_hash` steering, replacing a steering grant it already holds and
    /// keeping its grants of any other kind. Refused for an identity the list on disk
    /// does not know, since a session-only record would not survive a restart, and for a
    /// blocked one.
    pub(crate) fn grant_steering(
        &self,
        identity_hash: &str,
        max_per_hour: Option<u32>,
        now: SystemTime,
    ) -> Result<()> {
        let identity = valid_hash("identity", identity_hash)?;
        let mut state = self.writing()?;
        let user = || namer_of(&state.file, state.own_identity.as_deref()).user(Some(&identity));
        if state.file.blocked_identities.contains_key(&identity) {
            bail!(
                "{} ({identity}) is blocked, so they cannot be granted steering; .mesh access unblock user {identity} lifts the block.",
                user()
            );
        }
        if !known_on_disk(&state.file, &identity) {
            bail!(
                "{} ({identity}) is not on your trust list, so they cannot be granted steering; .mesh access trust user {identity} trusts them first.",
                user()
            );
        }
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

    /// Keeps `identity_hash`'s steering away from `destination_hash`, with or without a
    /// grant. Returns whether anything was written.
    pub(crate) fn exclude_destination(
        &self,
        identity_hash: &str,
        destination_hash: &str,
    ) -> Result<bool> {
        let identity = valid_hash("identity", identity_hash)?;
        let destination = valid_hash("destination", destination_hash)?;
        let mut state = self.writing()?;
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
        self.loaded()
            .file
            .delegations
            .get(&identity)?
            .iter()
            .find_map(|grant| match grant.kind {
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

/// Drops the identity's delegations of every kind and its steering exclusions, for the
/// forget, block and revoke of an identity to take them in their own write. Returns
/// whether there were any.
pub(super) fn drop_steering_of(file: &mut TrustFile, identity: &str) -> bool {
    let granted = file.delegations.remove(identity).is_some();
    let excluded = file.steering_exclusions.remove(identity).is_some();
    granted || excluded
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
