use super::events::TrustMutation;
use super::file::TrustFile;
use super::{Decision, TrustStore, valid_hash};
use crate::mesh::instances;
use crate::mesh::people::{self, Namer, People, Slot};

use anyhow::{Result, bail};
use std::collections::HashMap;
use std::path::Path;

impl TrustStore {
    /// Installs the cache dir whose instance registry names your own sessions in the
    /// key-change lines, as every other line names them.
    pub(crate) fn attach_instance_registry(&self, cache_dir: &Path) {
        *self.attachments.instance_registry.lock() = Some(cache_dir.to_path_buf());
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
        let identity = valid_hash("user ID", identity_hash)?;
        let destination = destination_hash
            .map(|hash| valid_hash("session address", hash))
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
        let identity = valid_hash("user ID", identity_hash)?;
        let destination = valid_hash("session address", destination_hash)?;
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

/// The namer the store's refusals name peers with: the people section alone, with `you`
/// for this node's own identity when it is known.
pub(super) fn namer_of(file: &TrustFile, own_identity: Option<&str>) -> Namer {
    Namer::new(People::new(&file.people, &[]), own_identity, HashMap::new())
}

impl TrustStore {
    /// The namer the key-change lines name users and sessions with: your own aliases
    /// and hashes only, since nothing in those lines may come from the peer, with `you`
    /// for this node's own identity when it is known and the names your own sessions on
    /// this config dir run under, once a node attached the instance registry.
    pub(super) fn owner_namer(&self) -> Namer {
        let own_identity = self.inner.lock().own_identity.clone();
        let registry = self.attachments.instance_registry.lock().clone();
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

/// A trust verb's label is the owner's alias of the person, or of the session when a
/// destination is given, kept in the people section; a blank one clears it. It passed
/// `check_text` only, as a label always has: like a migrated label, an alias that breaks
/// a naming rule or collides is kept and simply not used for addressing.
pub(super) fn apply_label(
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

impl TrustFile {
    /// The name the person goes by in the people section, as the trust listings label an
    /// identity record, as it was stored; a name hidden because it collides labels nothing.
    pub(super) fn person_label(&self, identity: &str) -> Option<String> {
        let entry = self.people.get(identity)?;
        let alias = People::new(&self.people, &[]).person(identity)?.clone();
        stored_label(&alias, entry.alias.as_deref(), entry.advertised.as_deref())
    }

    /// The same for a session, as the trust listings label a destination record.
    pub(super) fn session_label(&self, identity: &str, destination: &str) -> Option<String> {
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
