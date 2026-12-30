use super::file::{TrustFile, parse_trust_file};
use super::{State, TrustStore, same_hash};
use crate::mesh::redact_hashes;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
#[cfg(test)]
use std::sync::atomic::Ordering;
use std::time::{Duration, SystemTime};

/// A stamp taken within this long of the file's mtime is not trusted to detect the next
/// write: filesystems round mtime to a second (ext3, FAT, HFS+) or two (FAT), so a write
/// landing in the same tick with the same length leaves the stamp unchanged. Until the
/// stamp is retaken past the window, every look re-reads the bytes.
const MTIME_SETTLE: Duration = Duration::from_secs(2);

/// A file's size and mtime as of `taken_at`, which decides whether the stamp can be
/// trusted (`settled`) or the bytes must be compared.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DiskStamp {
    modified: SystemTime,
    len: u64,
    taken_at: SystemTime,
}

impl DiskStamp {
    pub(crate) fn of(metadata: &fs::Metadata, taken_at: SystemTime) -> Option<Self> {
        Some(Self {
            modified: metadata.modified().ok()?,
            len: metadata.len(),
            taken_at,
        })
    }

    pub(crate) fn same_file(&self, other: &Self) -> bool {
        self.modified == other.modified && self.len == other.len
    }

    /// Measured against the local clock, so on a network filesystem whose server clock
    /// runs behind, a fresh stamp can look settled at once and a second write of the same
    /// length within one mtime tick would go unnoticed until the next write that moves the
    /// mtime or the length.
    pub(crate) fn settled(&self) -> bool {
        self.taken_at
            .duration_since(self.modified)
            .is_ok_and(|age| age >= MTIME_SETTLE)
    }
}

/// What one reload found for the caller to settle once the state lock is released.
#[derive(Debug, Default)]
pub(super) struct Reloaded {
    /// Identities the other process forgot or blocked, whose envoy memory this process
    /// sweeps too.
    pub(super) revoked: Vec<String>,
    /// Every grant, revoke, forget, block or unblock the other process made.
    pub(super) changed: TrustChanges,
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
    pub(super) fn is_empty(&self) -> bool {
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

impl TrustStore {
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
    pub(super) fn reload_if_changed(&self, state: &mut State) -> Reloaded {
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

    /// Counts every `TrustStore::authorize` on this store, so a count is exact only over a
    /// window with no other traffic.
    #[cfg(all(test, unix))]
    pub(crate) fn authorize_count(&self) -> usize {
        self.authorizes.load(Ordering::Relaxed)
    }

    /// Called with the state lock released, as `forget_envoy_memory` is.
    pub(super) fn tell_sibling_trust(&self, changes: &TrustChanges) {
        let Some(sink) = self.attachments.sibling_trust.lock().clone() else {
            return;
        };
        sink.trust_changed_elsewhere(changes);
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
}
