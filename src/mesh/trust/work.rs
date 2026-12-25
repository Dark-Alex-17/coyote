use super::events::TrustMutation;
use super::file::{DelegationGrant, DelegationKind, TrustFile};
use super::names::namer_of;
use super::steering::known_on_disk;
use super::{TrustStore, check_text, normalize_hash, valid_hash};
use crate::mesh::announce::is_control_or_invisible;
use crate::mesh::work::constants::{WORK_PROFILE_MAX_CHARS, WORK_PROFILES_MAX};
use crate::mesh::work::grant::{ProfileScope, WorkGrant};

use anyhow::{Result, anyhow, bail};

/// One identity's work grant, with the name the owner knows the identity by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HeldWorkGrant {
    pub(crate) identity: String,
    pub(crate) holder: String,
    pub(crate) grant: WorkGrant,
}

/// The work grants: owner-only records kept beside the steering grant in `delegations`.
/// Like steering, writing them needs no running mesh and fires no trust event.
impl TrustStore {
    /// Grants `identity_hash` work, replacing a work grant it already holds and keeping
    /// its grants of any other kind. Refused for an identity the list on disk does not
    /// know, for a blocked one, and for a grant the list would refuse to load.
    pub(crate) fn set_work_grant(&self, identity_hash: &str, grant: WorkGrant) -> Result<()> {
        let identity = valid_hash("identity", identity_hash)?;
        check_grant(&grant)?;
        let mut state = self.writing()?;
        let user = || namer_of(&state.file, state.own_identity.as_deref()).user(Some(&identity));
        if state.file.blocked_identities.contains_key(&identity) {
            bail!(
                "{} ({identity}) is blocked, so they cannot be granted work; .mesh access unblock user {identity} lifts the block.",
                user()
            );
        }
        if !known_on_disk(&state.file, &identity) {
            bail!(
                "{} ({identity}) is not on your trust list, so they cannot be granted work; .mesh access trust user {identity} trusts them first.",
                user()
            );
        }
        let mut file = state.file.clone();
        let grants = file.delegations.entry(identity.clone()).or_default();
        grants.retain(|held| !is_work(held));
        grants.push(DelegationGrant {
            kind: DelegationKind::Work(grant),
        });
        self.commit(&mut state, file, TrustMutation::Work { identity })
    }

    /// Takes back the work grant alone. Refused when there is none to take back.
    pub(crate) fn remove_work_grant(&self, identity_hash: &str) -> Result<()> {
        let identity = valid_hash("identity", identity_hash)?;
        let mut state = self.writing()?;
        let mut file = state.file.clone();
        let own_identity = state.own_identity.clone();
        let Some(grants) = file.delegations.get_mut(&identity) else {
            return Err(no_work_grant(&file, own_identity.as_deref(), &identity));
        };
        let held = grants.len();
        grants.retain(|grant| !is_work(grant));
        if grants.len() == held {
            return Err(no_work_grant(&file, own_identity.as_deref(), &identity));
        }
        if grants.is_empty() {
            file.delegations.remove(&identity);
        }
        self.commit(&mut state, file, TrustMutation::Work { identity })
    }

    pub(crate) fn work_grant(&self, identity_hash: &str) -> Option<WorkGrant> {
        let identity = normalize_hash(identity_hash);
        self.loaded()
            .file
            .delegations
            .get(&identity)?
            .iter()
            .find_map(work_of)
            .cloned()
    }

    /// Every identity's work grant, in identity hash order.
    pub(crate) fn work_grants(&self) -> Vec<HeldWorkGrant> {
        let state = self.loaded();
        let namer = namer_of(&state.file, state.own_identity.as_deref());
        state
            .file
            .delegations
            .iter()
            .filter_map(|(identity, grants)| {
                let grant = grants.iter().find_map(work_of)?;
                Some(HeldWorkGrant {
                    identity: identity.clone(),
                    holder: namer.user(Some(identity)),
                    grant: grant.clone(),
                })
            })
            .collect()
    }
}

/// What a load of the list refuses, so the store never writes a file it cannot read back,
/// and an empty profile list, which would cover nothing.
fn check_grant(grant: &WorkGrant) -> Result<()> {
    check_text("label", grant.label.as_deref())?;
    check_text("note", grant.note.as_deref())?;
    let ProfileScope::Named(names) = &grant.profiles else {
        return Ok(());
    };
    if names.is_empty() {
        bail!(
            "A work grant naming no profiles covers nothing; name at least one profile, or grant all of them. Nothing was changed."
        );
    }
    if names.len() > WORK_PROFILES_MAX {
        bail!(
            "A work grant names at most {WORK_PROFILES_MAX} profiles, and this one names {}; grant all of them instead, or fewer. Nothing was changed.",
            names.len()
        );
    }
    if let Some(name) = names
        .iter()
        .find(|name| name.chars().count() > WORK_PROFILE_MAX_CHARS)
    {
        bail!(
            "The profile name '{name}' is longer than {WORK_PROFILE_MAX_CHARS} characters. Nothing was changed."
        );
    }
    if let Some(name) = names
        .iter()
        .find(|name| name.chars().any(is_control_or_invisible))
    {
        bail!(
            "The profile name '{}' holds a control or invisible character. Nothing was changed.",
            name.escape_debug()
        );
    }
    Ok(())
}

fn work_of(grant: &DelegationGrant) -> Option<&WorkGrant> {
    match &grant.kind {
        DelegationKind::Work(work) => Some(work),
        DelegationKind::Steering { .. } => None,
    }
}

fn is_work(grant: &DelegationGrant) -> bool {
    work_of(grant).is_some()
}

fn no_work_grant(file: &TrustFile, own_identity: Option<&str>, identity: &str) -> anyhow::Error {
    anyhow!(
        "{} ({identity}) holds no work grant, so there is nothing to remove.",
        namer_of(file, own_identity).user(Some(identity))
    )
}
