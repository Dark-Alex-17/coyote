#[cfg(all(test, unix))]
use super::client::ListedFile;
use super::client::Listing;
use crate::mesh::card::StatusCard;
use crate::mesh::events::AccessDecision;
use crate::mesh::message::Part;
use crate::mesh::short;
use crate::mesh::wire_path::WirePath;

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// How many peers' last status card and last listing are kept, oldest out first.
const LAST_CARD_CACHE_PEERS: usize = 32;
const LAST_LIST_CACHE_PEERS: usize = 32;
/// How many paths listed by one peer are kept across its listing pages, oldest out
/// first, so a path read on a later page still counts as served.
pub(crate) const LISTED_PATHS_PER_PEER: usize = 512;
/// How many peers' claims (reference attachments and received grants) are kept, how
/// many of each kind per peer, and how many access requests may wait on a deferred
/// decision; each oldest out first.
const CLAIMS_CACHE_PEERS: usize = 32;
const CLAIMS_PER_PEER: usize = 64;
const PENDING_ACCESS_CLAIMS: usize = 64;

/// A file a peer attached to a message by reference rather than inline, for this node
/// to fetch. `staged` is where the fetch put it once it has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReferenceClaim {
    pub path: String,
    pub message_id: String,
    pub staged: Option<PathBuf>,
}

/// An access grant a peer answered this node with. `expires` is `None` for a standing
/// grant, which never expires.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GrantClaim {
    pub path: String,
    pub expires: Option<SystemTime>,
}

impl GrantClaim {
    pub(crate) fn expired_at(&self, now: SystemTime) -> bool {
        self.expires.is_some_and(|expires| expires <= now)
    }
}

/// What one peer has told this node it may read: a path appears at most once per kind,
/// the newest word on it winning. Every entry remembers the identity behind the
/// destination so a forgotten identity takes its claims with it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PeerClaims {
    identity: String,
    references: VecDeque<ReferenceClaim>,
    grants: VecDeque<GrantClaim>,
}

impl PeerClaims {
    pub(crate) fn references(&self) -> impl Iterator<Item = &ReferenceClaim> {
        self.references.iter()
    }

    pub(crate) fn grants(&self) -> impl Iterator<Item = &GrantClaim> {
        self.grants.iter()
    }

    /// Makes `identity_hex` the identity behind the destination. A rotated key announcing
    /// the same destination is a new peer to this node, so the claims the old identity
    /// held are dropped rather than re-attributed; the same identity, compared as hex
    /// the way `claim_count` reads it, keeps them.
    fn take_over(&mut self, identity_hex: &str) {
        if !self.identity.eq_ignore_ascii_case(identity_hex) {
            self.references.clear();
            self.grants.clear();
            self.identity = identity_hex.to_string();
        }
    }
}

/// An access request this node sent that the peer left pending: what was asked and of
/// whom, so the decision reply can be read when it settles the correlation.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingAccessClaim {
    destination: String,
    identity: String,
    paths: Vec<String>,
}

/// The last status card, the last listing page and the claims per peer destination, so
/// a REPL or tool can show them without another round trip. Bounded per kind, oldest
/// insert out. Memory only: a restart forgets it all. The claims answer a fetch of a
/// one-time attachment this node already fetched before the peer is asked (see
/// `spent_attachment`); for any other fetch the peer's answer is what counts.
#[derive(Default)]
pub(crate) struct PeerMemory {
    pub(super) cards: Recent<StatusCard>,
    pub(super) lists: Recent<Listing>,
    /// Every path heard across the peer's listing pages since its last unprefixed
    /// first page, which starts the set again so a path the peer stopped sharing drops
    /// out.
    listed_paths: Recent<VecDeque<String>>,
    claims: Recent<PeerClaims>,
    /// Keyed by the access request id.
    pending_access: Recent<PendingAccessClaim>,
}

impl PeerMemory {
    pub(crate) fn remember_card(&self, destination_hex: &str, card: StatusCard) {
        self.cards
            .remember(destination_hex, card, LAST_CARD_CACHE_PEERS);
    }

    /// `from_the_start` is a page read with no cursor and no prefix.
    pub(super) fn remember_list(
        &self,
        destination_hex: &str,
        listing: Listing,
        from_the_start: bool,
    ) {
        let mut paths = if from_the_start {
            VecDeque::new()
        } else {
            self.listed_paths.get(destination_hex).unwrap_or_default()
        };
        for entry in &listing.entries {
            paths.retain(|known| known != &entry.path);
            paths.push_back(entry.path.clone());
        }
        while paths.len() > LISTED_PATHS_PER_PEER {
            paths.pop_front();
        }
        self.listed_paths
            .remember(destination_hex, paths, LAST_LIST_CACHE_PEERS);
        self.lists
            .remember(destination_hex, listing, LAST_LIST_CACHE_PEERS);
    }

    fn was_listed(&self, destination_hex: &str, path: &str) -> bool {
        self.listed_paths
            .get(destination_hex)
            .is_some_and(|paths| paths.iter().any(|known| known == path))
    }

    /// `true` when a listing page or a claim from `destination_hex` is still remembered.
    pub(super) fn has_answered(&self, destination_hex: &str) -> bool {
        self.lists.contains(destination_hex) || self.claims.contains(destination_hex)
    }

    /// The claims `identity_hex` holds at `destination_hex`; none when the entry there is
    /// another identity's. `take_over` drops an old identity's claims only when the new
    /// one first lends or grants, so until then this is what keeps them from being read
    /// as the new identity's word.
    pub(crate) fn claims_of(
        &self,
        destination_hex: &str,
        identity_hex: &str,
    ) -> Option<PeerClaims> {
        self.claims
            .get(destination_hex)
            .filter(|claims| claims.identity.eq_ignore_ascii_case(identity_hex))
    }

    #[cfg(test)]
    pub(crate) fn claims_for_tests(&self, destination_hex: &str) -> Option<PeerClaims> {
        self.claims.get(destination_hex)
    }

    /// How many references, grants and pending access requests the instances of
    /// `identity_hex` hold between them: what `forget_identity` would sweep.
    pub(crate) fn claim_count(&self, identity_hex: &str) -> usize {
        let identity = identity_hex.trim().to_ascii_lowercase();
        let claims = self.claims.sum_of(|claims| {
            if claims.identity.eq_ignore_ascii_case(&identity) {
                claims.references.len() + claims.grants.len()
            } else {
                0
            }
        });
        let pending = self
            .pending_access
            .sum_of(|pending| usize::from(pending.identity.eq_ignore_ascii_case(&identity)));
        claims + pending
    }

    /// Files a reference attachment on a message from `identity_hex` at `destination_hex`;
    /// a path the wire grammar refuses is dropped, since no fetch could name it. The same
    /// message heard again keeps a fetch already made; a new message is a fresh lend. A
    /// different identity at the destination starts with no claims: what the identity
    /// before it lent or granted is not its word.
    pub(crate) fn remember_reference(
        &self,
        destination_hex: &str,
        identity_hex: &str,
        message_id: &str,
        path: &str,
    ) {
        if WirePath::parse(path).is_err() {
            debug!(
                "Mesh message {message_id} from {} referenced a path outside the wire grammar; not remembered",
                short(identity_hex)
            );
            return;
        }
        self.claims
            .update(destination_hex, CLAIMS_CACHE_PEERS, |claims| {
                claims.take_over(identity_hex);
                let staged = claims
                    .references
                    .iter()
                    .find(|claim| claim.path == path && claim.message_id == message_id)
                    .and_then(|claim| claim.staged.clone());
                claims.references.retain(|claim| claim.path != path);
                claims.references.push_back(ReferenceClaim {
                    path: path.to_string(),
                    message_id: message_id.to_string(),
                    staged,
                });
                while claims.references.len() > CLAIMS_PER_PEER {
                    claims.references.pop_front();
                }
            });
    }

    /// Files a grant `identity_hex` at `destination_hex` answered for `path`; a path the
    /// wire grammar refuses is dropped, since no fetch could name it. A different identity
    /// at the destination starts with no claims, as for `remember_reference`.
    pub(crate) fn remember_grant(
        &self,
        destination_hex: &str,
        identity_hex: &str,
        path: &str,
        expires: Option<SystemTime>,
    ) {
        if WirePath::parse(path).is_err() {
            debug!(
                "Mesh grant from {} named a path outside the wire grammar; not remembered",
                short(identity_hex)
            );
            return;
        }
        self.claims
            .update(destination_hex, CLAIMS_CACHE_PEERS, |claims| {
                claims.take_over(identity_hex);
                claims.grants.retain(|claim| claim.path != path);
                claims.grants.push_back(GrantClaim {
                    path: path.to_string(),
                    expires,
                });
                while claims.grants.len() > CLAIMS_PER_PEER {
                    claims.grants.pop_front();
                }
            });
    }

    /// Keeps an access request the peer left pending until its decision reply settles
    /// the correlation `id`.
    pub(crate) fn remember_pending_access(
        &self,
        id: &str,
        destination_hex: &str,
        identity_hex: &str,
        paths: &[String],
    ) {
        self.pending_access.remember(
            id,
            PendingAccessClaim {
                destination: destination_hex.to_string(),
                identity: identity_hex.to_string(),
                paths: paths.to_vec(),
            },
            PENDING_ACCESS_CLAIMS,
        );
    }

    /// Drops the pending access request `id` unsettled, as when the wire answered it at
    /// once or not at all.
    pub(crate) fn forget_pending_access(&self, id: &str) {
        self.pending_access.take(id);
    }

    /// Reads the reply that settled the access request `id`, if one is waiting: a
    /// `granted` decision files a grant per path asked; a denial, an expiry this node
    /// cannot read or a reply carrying no decision at all drops the request.
    pub(crate) fn settle_pending_access(&self, id: &str, parts: &[Part]) {
        let Some(pending) = self.pending_access.take(id) else {
            return;
        };
        let Some(expires) = parts.iter().find_map(|part| granted_until(id, part)) else {
            return;
        };
        for path in &pending.paths {
            self.remember_grant(&pending.destination, &pending.identity, path, expires);
        }
    }

    /// A fetch of `path` from `destination_hex` landed at `staged`: the reference that
    /// named it is marked fetched and a one-off grant on it is spent.
    pub(crate) fn mark_fetched(&self, destination_hex: &str, path: &str, staged: &Path) {
        self.claims.edit_existing(destination_hex, |claims| {
            for claim in claims
                .references
                .iter_mut()
                .filter(|claim| claim.path == path)
            {
                claim.staged = Some(staged.to_path_buf());
            }
        });
        self.spend_grant(destination_hex, path);
    }

    /// The peer counted a fetch of `path` against the grant this node holds on it, so a
    /// one-off grant is spent. A standing grant stays.
    pub(crate) fn spend_grant(&self, destination_hex: &str, path: &str) {
        self.claims.edit_existing(destination_hex, |claims| {
            claims
                .grants
                .retain(|claim| claim.path != path || claim.expires.is_none());
        });
    }

    /// Drops every claim and pending access request of `identity_hex`, compared as
    /// canonical lower hex, and returns how many went: the `claim_count` of the identity
    /// before the sweep.
    pub(crate) fn forget_identity(&self, identity_hex: &str) -> usize {
        let identity = identity_hex.trim().to_ascii_lowercase();
        let claims = self
            .claims
            .forget_where(|claims| claims.identity.eq_ignore_ascii_case(&identity))
            .iter()
            .map(|claims| claims.references.len() + claims.grants.len())
            .sum::<usize>();
        let pending = self
            .pending_access
            .forget_where(|pending| pending.identity.eq_ignore_ascii_case(&identity))
            .len();
        claims + pending
    }

    /// Plants a listing as if `/list` had been heard, for the completion tests, which
    /// start a node and so run only on unix.
    #[cfg(all(test, unix))]
    pub(crate) fn remember_listing_for_tests(
        &self,
        destination_hex: &str,
        entries: Vec<ListedFile>,
        heard_at: SystemTime,
    ) {
        self.remember_list(destination_hex, Listing { entries, heard_at }, true);
    }
}

/// The debug line for a `granted` decision whose `expires` this node cannot read, after
/// the request id; shared with the reply path in `access`.
pub(crate) const UNREADABLE_GRANT_EXPIRY_DEBUG: &str =
    "was granted until an expiry this Coyote cannot read; the grant is not remembered";

/// The end of the grant a decision reply's `{"access": {"status", "expires"?}}` data
/// part carries: `Some(None)` for a standing grant, which names no `expires`. One
/// present but unreadable is no grant, since an end this node cannot tell cannot be
/// relied on.
fn granted_until(id: &str, part: &Part) -> Option<Option<SystemTime>> {
    let Part::Data { data } = part else {
        return None;
    };
    let access = data.get("access")?;
    if access.get("status")?.as_str()? != AccessDecision::Granted.wire_name() {
        return None;
    }
    match access.get("expires") {
        None => Some(None),
        Some(expires) => {
            let expires = expires.as_f64().and_then(grant_expires_at);
            if expires.is_none() {
                debug!(
                    "Mesh access request {} {UNREADABLE_GRANT_EXPIRY_DEBUG}",
                    short(id)
                );
            }
            expires.map(Some)
        }
    }
}

/// The wire's unix-seconds expiry as a time, or `None` when it is not one: not finite,
/// negative, or past what a calendar timestamp can hold, so no time that cannot be
/// rendered is ever stored.
pub(crate) fn grant_expires_at(expires: f64) -> Option<SystemTime> {
    let since_epoch = Duration::try_from_secs_f64(expires).ok()?;
    let secs = i64::try_from(since_epoch.as_secs()).ok()?;
    chrono::DateTime::<chrono::Utc>::from_timestamp(secs, since_epoch.subsec_nanos())?;
    UNIX_EPOCH.checked_add(since_epoch)
}

/// Why a peer may have answered `not_shared`, read from what this node remembers about
/// it; the peer itself never says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NotSharedReason {
    /// The path was a one-time attachment this node has already fetched.
    AlreadyFetched {
        message_id: String,
        staged: PathBuf,
    },
    /// The grant this node held on the path ran out.
    GrantExpired {
        expires: SystemTime,
    },
    /// The peer serves no `/fetch` at all; never read from a `not_shared` answer, only
    /// from the refusal that says so.
    PeerWithoutFetch,
    Unknown,
}

/// The first thing `memory` knows that explains a `not_shared` answer for `path` from
/// `identity_hex` at `destination_hex`: a fetched reference, then an expired grant. The
/// identity is the one the peer table holds for the destination, so another identity's
/// claims there explain nothing.
pub(crate) fn not_shared_reason(
    memory: &PeerMemory,
    destination_hex: &str,
    identity_hex: &str,
    path: &str,
    now: SystemTime,
) -> NotSharedReason {
    let claims = memory
        .claims_of(destination_hex, identity_hex)
        .unwrap_or_default();
    if let Some((message_id, staged)) = claims
        .references()
        .filter(|claim| claim.path == path)
        .find_map(|claim| Some((claim.message_id.clone(), claim.staged.clone()?)))
    {
        return NotSharedReason::AlreadyFetched { message_id, staged };
    }
    if let Some(expires) = claims
        .grants()
        .filter(|claim| claim.path == path && claim.expired_at(now))
        .find_map(|claim| claim.expires)
    {
        return NotSharedReason::GrantExpired { expires };
    }
    NotSharedReason::Unknown
}

/// The `AlreadyFetched` answer `memory` gives for `path` before the peer is asked: a
/// one-time attachment from `identity_hex` at `destination_hex` that this node already
/// fetched. Anything that says the peer may still serve the path keeps the answer
/// `None` so the fetch goes out: an attachment of the path still waiting to be fetched,
/// a grant on it that has not run out, or the path on any listing page heard since the
/// peer's last unprefixed first page.
pub(crate) fn spent_attachment(
    memory: &PeerMemory,
    destination_hex: &str,
    identity_hex: &str,
    path: &str,
    now: SystemTime,
) -> Option<NotSharedReason> {
    let claims = memory.claims_of(destination_hex, identity_hex)?;
    let references: Vec<&ReferenceClaim> = claims
        .references()
        .filter(|claim| claim.path == path)
        .collect();
    if references.iter().any(|claim| claim.staged.is_none()) {
        return None;
    }
    let (message_id, staged) = references
        .iter()
        .find_map(|claim| Some((claim.message_id.clone(), claim.staged.clone()?)))?;
    let granted = claims
        .grants()
        .any(|claim| claim.path == path && !claim.expired_at(now));
    if granted || memory.was_listed(destination_hex, path) {
        return None;
    }
    Some(NotSharedReason::AlreadyFetched { message_id, staged })
}

pub(super) struct Recent<T> {
    entries: parking_lot::Mutex<VecDeque<(String, T)>>,
}

impl<T> Default for Recent<T> {
    fn default() -> Self {
        Self {
            entries: parking_lot::Mutex::new(VecDeque::new()),
        }
    }
}

impl<T: Clone> Recent<T> {
    fn remember(&self, key: &str, value: T, capacity: usize) {
        let mut entries = self.entries.lock();
        entries.retain(|(known, _)| known != key);
        entries.push_back((key.to_string(), value));
        while entries.len() > capacity {
            entries.pop_front();
        }
    }

    pub(super) fn get(&self, key: &str) -> Option<T> {
        self.entries
            .lock()
            .iter()
            .find(|(known, _)| known == key)
            .map(|(_, value)| value.clone())
    }

    fn contains(&self, key: &str) -> bool {
        self.entries.lock().iter().any(|(known, _)| known == key)
    }

    fn take(&self, key: &str) -> Option<T> {
        let mut entries = self.entries.lock();
        let at = entries.iter().position(|(known, _)| known == key)?;
        entries.remove(at).map(|(_, value)| value)
    }

    fn forget_where(&self, mut gone: impl FnMut(&T) -> bool) -> Vec<T> {
        let mut entries = self.entries.lock();
        let (removed, kept): (Vec<_>, Vec<_>) =
            entries.drain(..).partition(|(_, value)| gone(value));
        entries.extend(kept);
        removed.into_iter().map(|(_, value)| value).collect()
    }

    fn sum_of(&self, count: impl Fn(&T) -> usize) -> usize {
        self.entries
            .lock()
            .iter()
            .map(|(_, value)| count(value))
            .sum()
    }

    /// Edits the entry under `key` where there is one, leaving its place in the order.
    fn edit_existing(&self, key: &str, edit: impl FnOnce(&mut T)) {
        let mut entries = self.entries.lock();
        if let Some((_, value)) = entries.iter_mut().find(|(known, _)| known == key) {
            edit(value);
        }
    }
}

impl<T: Default> Recent<T> {
    /// Edits the entry under `key` in place, starting one when there is none, and makes
    /// it the newest.
    fn update(&self, key: &str, capacity: usize, edit: impl FnOnce(&mut T)) {
        let mut entries = self.entries.lock();
        let mut value = entries
            .iter()
            .position(|(known, _)| known == key)
            .and_then(|at| entries.remove(at))
            .map_or_else(T::default, |(_, value)| value);
        edit(&mut value);
        entries.push_back((key.to_string(), value));
        while entries.len() > capacity {
            entries.pop_front();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::ListedFile;
    use super::*;
    use crate::mesh::card::build_card;
    use crate::mesh::message::PEER_WIRE_VERSION;
    use crate::mesh::test_support::map;
    use rmpv::Value;

    #[test]
    fn last_card_and_last_list_are_bounded_and_keyed_by_destination() {
        let memory = PeerMemory::default();
        let card = build_card(None, None, None, None, None, &[], SystemTime::now());
        let key = |n: usize| format!("{n:032x}");
        let heard_at = SystemTime::now();
        let listing = |paths: &[&str]| Listing {
            entries: paths
                .iter()
                .map(|path| ListedFile {
                    path: (*path).to_string(),
                    size: 0,
                })
                .collect(),
            heard_at,
        };
        let remember = |n: usize, paths: &[&str]| {
            memory.remember_card(&key(n), card.clone());
            memory.remember_list(&key(n), listing(paths), true);
        };
        for n in 0..=LAST_CARD_CACHE_PEERS {
            remember(n, &["first"]);
        }

        assert_eq!(memory.cards.get(&key(0)), None);
        assert_eq!(memory.lists.get(&key(0)), None);
        assert!(memory.cards.get(&key(LAST_CARD_CACHE_PEERS)).is_some());
        assert_eq!(
            memory.lists.get(&key(LAST_LIST_CACHE_PEERS)),
            Some(listing(&["first"]))
        );
        assert_eq!(memory.cards.get("unknown"), None);
        assert_eq!(memory.lists.get("unknown"), None);

        remember(2, &["refreshed"]);
        assert_eq!(memory.cards.entries.lock().len(), LAST_CARD_CACHE_PEERS);
        assert_eq!(memory.lists.entries.lock().len(), LAST_LIST_CACHE_PEERS);
        remember(LAST_CARD_CACHE_PEERS + 1, &["later"]);
        remember(LAST_CARD_CACHE_PEERS + 2, &["later"]);

        assert_eq!(
            memory.cards.get(&key(3)),
            None,
            "the oldest untouched key goes"
        );
        assert!(memory.cards.get(&key(2)).is_some());
        assert_eq!(memory.lists.get(&key(3)), None);
        assert_eq!(memory.lists.get(&key(2)), Some(listing(&["refreshed"])));
    }

    const PEER_DEST: &str = "0123456789abcdef0123456789abcdef";
    const PEER_IDENTITY: &str = "fedcba9876543210fedcba9876543210";

    fn granted_part(expires: Option<f64>) -> Part {
        let mut access = serde_json::json!({ "status": "granted" });
        if let Some(expires) = expires {
            access["expires"] = serde_json::json!(expires);
        }
        Part::Data {
            data: serde_json::json!({ "access": access }),
        }
    }

    fn grants_of(memory: &PeerMemory, destination: &str) -> Vec<GrantClaim> {
        memory
            .claims_for_tests(destination)
            .map(|claims| claims.grants().cloned().collect())
            .unwrap_or_default()
    }

    fn references_of(memory: &PeerMemory, destination: &str) -> Vec<ReferenceClaim> {
        memory
            .claims_for_tests(destination)
            .map(|claims| claims.references().cloned().collect())
            .unwrap_or_default()
    }

    /// A fetch does not forget the reference: it stays in the claims marked with where
    /// the copy landed, so a later `not_shared` refusal can say the file was already
    /// fetched, while completion stops offering it. A one-off grant on the path is
    /// spent by the fetch; a standing grant stays.
    #[test]
    fn claims_drop_a_reference_once_it_is_fetched() {
        let memory = PeerMemory::default();
        let now = SystemTime::now();
        let staged = PathBuf::from("/inbox/peer/docs/a.md");
        memory.remember_reference(PEER_DEST, PEER_IDENTITY, "m-1", "docs/a.md");
        memory.remember_reference(PEER_DEST, PEER_IDENTITY, "m-2", "docs/b.md");
        memory.remember_grant(
            PEER_DEST,
            PEER_IDENTITY,
            "docs/a.md",
            Some(now + Duration::from_secs(60)),
        );
        memory.remember_grant(PEER_DEST, PEER_IDENTITY, "docs/b.md", None);
        assert!(
            references_of(&memory, PEER_DEST)
                .iter()
                .all(|claim| claim.staged.is_none())
        );

        memory.mark_fetched(PEER_DEST, "docs/a.md", &staged);
        memory.mark_fetched(PEER_DEST, "docs/b.md", &staged);

        assert_eq!(
            references_of(&memory, PEER_DEST),
            vec![
                ReferenceClaim {
                    path: "docs/a.md".to_string(),
                    message_id: "m-1".to_string(),
                    staged: Some(staged.clone()),
                },
                ReferenceClaim {
                    path: "docs/b.md".to_string(),
                    message_id: "m-2".to_string(),
                    staged: Some(staged.clone()),
                },
            ],
            "a fetched reference keeps where it landed"
        );
        assert_eq!(
            grants_of(&memory, PEER_DEST),
            vec![GrantClaim {
                path: "docs/b.md".to_string(),
                expires: None,
            }],
            "a one-off grant is spent by the fetch; a standing one stays"
        );

        memory.mark_fetched("unknown", "docs/a.md", Path::new("/elsewhere"));
        assert!(
            memory.claims_for_tests("unknown").is_none(),
            "a fetch alone opens no claims"
        );
        memory.remember_reference(PEER_DEST, PEER_IDENTITY, "m-3", "docs/a.md");
        assert_eq!(
            references_of(&memory, PEER_DEST)
                .iter()
                .map(|claim| (claim.path.as_str(), claim.staged.is_some()))
                .collect::<Vec<_>>(),
            [("docs/b.md", true), ("docs/a.md", false)],
            "a fresh attachment of the same path is a new, unfetched reference"
        );
        memory.remember_reference(PEER_DEST, PEER_IDENTITY, "m-4", "../escape");
        assert_eq!(references_of(&memory, PEER_DEST).len(), 2);
        memory.remember_grant(PEER_DEST, PEER_IDENTITY, "../escape", None);
        assert_eq!(
            grants_of(&memory, PEER_DEST).len(),
            1,
            "a grant on a path outside the wire grammar is not remembered"
        );
    }

    #[test]
    fn the_same_message_heard_again_keeps_its_reference_fetched() {
        let memory = PeerMemory::default();
        let staged = PathBuf::from("/inbox/peer/docs/a.md");
        memory.remember_reference(PEER_DEST, PEER_IDENTITY, "m-1", "docs/a.md");
        memory.remember_reference(PEER_DEST, PEER_IDENTITY, "m-2", "docs/b.md");
        memory.mark_fetched(PEER_DEST, "docs/a.md", &staged);

        memory.remember_reference(PEER_DEST, PEER_IDENTITY, "m-1", "docs/a.md");
        assert_eq!(
            references_of(&memory, PEER_DEST),
            vec![
                ReferenceClaim {
                    path: "docs/b.md".to_string(),
                    message_id: "m-2".to_string(),
                    staged: None,
                },
                ReferenceClaim {
                    path: "docs/a.md".to_string(),
                    message_id: "m-1".to_string(),
                    staged: Some(staged),
                },
            ],
            "a replay of the message that lent the file is not a fresh lend"
        );

        memory.remember_reference(PEER_DEST, PEER_IDENTITY, "m-3", "docs/a.md");
        assert_eq!(
            references_of(&memory, PEER_DEST)
                .last()
                .map(|claim| (claim.message_id.as_str(), claim.staged.is_none())),
            Some(("m-3", true)),
            "a new message lending the same path is unfetched again"
        );
    }

    #[test]
    fn a_not_modified_fetch_spends_the_one_off_grant_and_leaves_the_reference() {
        let memory = PeerMemory::default();
        let now = SystemTime::now();
        memory.remember_reference(PEER_DEST, PEER_IDENTITY, "m-1", "docs/a.md");
        memory.remember_grant(
            PEER_DEST,
            PEER_IDENTITY,
            "docs/a.md",
            Some(now + Duration::from_secs(60)),
        );
        memory.remember_grant(PEER_DEST, PEER_IDENTITY, "docs/b.md", None);

        memory.spend_grant(PEER_DEST, "docs/a.md");
        memory.spend_grant(PEER_DEST, "docs/b.md");
        memory.spend_grant("unknown", "docs/a.md");

        assert_eq!(
            grants_of(&memory, PEER_DEST),
            vec![GrantClaim {
                path: "docs/b.md".to_string(),
                expires: None,
            }],
            "the one-off grant is spent; the standing one stays"
        );
        assert_eq!(
            references_of(&memory, PEER_DEST)
                .iter()
                .map(|claim| claim.staged.clone())
                .collect::<Vec<_>>(),
            [None],
            "nothing was staged, so the reference is still unfetched"
        );
        assert!(memory.claims_for_tests("unknown").is_none());
    }

    #[test]
    fn a_one_off_grant_is_spent_after_a_single_serve_because_the_peer_lends_one_use() {
        assert_eq!(
            crate::mesh::grants::DEFAULT_GRANT_USES,
            1,
            "spend_grant drops an expiring grant after one serve because the peer's one-off grant lends exactly one use"
        );
    }

    #[test]
    fn a_pending_access_request_is_settled_by_its_decision_part_alone() {
        let memory = PeerMemory::default();
        let paths = vec!["docs/a.md".to_string(), "docs/b.md".to_string()];
        let expires_secs = 1_790_000_900.0;
        memory.remember_pending_access("a-0", PEER_DEST, PEER_IDENTITY, &paths);
        memory.remember_pending_access("a-1", PEER_DEST, PEER_IDENTITY, &paths);
        memory.remember_pending_access("a-2", PEER_DEST, PEER_IDENTITY, &paths);
        memory.remember_pending_access("a-3", PEER_DEST, PEER_IDENTITY, &paths);
        memory.remember_pending_access("a-4", PEER_DEST, PEER_IDENTITY, &paths);

        memory.settle_pending_access("unknown", &[granted_part(Some(expires_secs))]);
        assert!(grants_of(&memory, PEER_DEST).is_empty());
        assert_eq!(memory.pending_access.entries.lock().len(), 5);
        memory.settle_pending_access(
            "a-0",
            &[Part::Text {
                text: "later".to_string(),
            }],
        );
        assert!(
            memory.pending_access.get("a-0").is_none(),
            "a settling reply without a decision drops the request"
        );
        assert!(grants_of(&memory, PEER_DEST).is_empty());

        memory.settle_pending_access("a-1", &[granted_part(Some(expires_secs))]);
        assert_eq!(
            grants_of(&memory, PEER_DEST),
            vec![
                GrantClaim {
                    path: "docs/a.md".to_string(),
                    expires: Some(UNIX_EPOCH + Duration::from_secs(1_790_000_900)),
                },
                GrantClaim {
                    path: "docs/b.md".to_string(),
                    expires: Some(UNIX_EPOCH + Duration::from_secs(1_790_000_900)),
                },
            ]
        );
        assert!(memory.pending_access.get("a-1").is_none());

        memory.settle_pending_access(
            "a-2",
            &[Part::Data {
                data: serde_json::json!({ "access": { "status": "denied" } }),
            }],
        );
        assert!(memory.pending_access.get("a-2").is_none());
        memory.settle_pending_access("a-3", &[granted_part(Some(f64::NAN))]);
        assert!(
            memory.pending_access.get("a-3").is_none(),
            "an expiry this node cannot read drops the request"
        );
        memory.settle_pending_access("a-4", &[granted_part(Some(-5.0))]);
        assert!(memory.pending_access.get("a-4").is_none());
        assert_eq!(grants_of(&memory, PEER_DEST).len(), 2);
    }

    #[test]
    fn an_expiry_past_the_calendar_is_no_grant() {
        assert_eq!(
            grant_expires_at(1_790_000_900.5),
            Some(UNIX_EPOCH + Duration::from_millis(1_790_000_900_500))
        );
        for unreadable in [
            f64::NAN,
            f64::INFINITY,
            -1.0,
            9e12,
            1e15,
            1e18,
            f64::MAX,
            u64::MAX as f64,
        ] {
            assert_eq!(grant_expires_at(unreadable), None, "{unreadable}");
        }
        let memory = PeerMemory::default();
        memory.remember_pending_access("a-1", PEER_DEST, PEER_IDENTITY, &["docs/a.md".to_string()]);
        memory.settle_pending_access("a-1", &[granted_part(Some(9e15))]);
        assert!(memory.pending_access.get("a-1").is_none());
        assert!(
            grants_of(&memory, PEER_DEST).is_empty(),
            "a grant whose end cannot be rendered is not stored"
        );
    }

    #[test]
    fn a_pending_access_request_can_be_forgotten_unsettled() {
        let memory = PeerMemory::default();
        memory.remember_pending_access("a-1", PEER_DEST, PEER_IDENTITY, &["docs/a.md".to_string()]);
        memory.forget_pending_access("a-1");
        memory.forget_pending_access("a-2");
        memory.settle_pending_access("a-1", &[granted_part(None)]);
        assert!(memory.claims_for_tests(PEER_DEST).is_none());
    }

    #[test]
    fn an_expires_less_grant_never_expires() {
        let memory = PeerMemory::default();
        let now = SystemTime::now();
        memory.remember_pending_access("a-1", PEER_DEST, PEER_IDENTITY, &["docs/a.md".to_string()]);
        memory.remember_grant(PEER_DEST, PEER_IDENTITY, "docs/b.md", Some(now));

        memory.settle_pending_access("a-1", &[granted_part(None)]);

        let grants = grants_of(&memory, PEER_DEST);
        assert_eq!(grants[1].path, "docs/a.md");
        assert_eq!(grants[1].expires, None);
        let far = now + Duration::from_secs(400 * 86_400);
        assert!(!grants[1].expired_at(far));
        assert!(
            grants[0].expired_at(now),
            "a grant expires at its own second"
        );

        memory.mark_fetched(PEER_DEST, "docs/a.md", Path::new("/staged/a.md"));
        memory.mark_fetched(PEER_DEST, "docs/b.md", Path::new("/staged/b.md"));
        assert_eq!(
            grants_of(&memory, PEER_DEST),
            vec![GrantClaim {
                path: "docs/a.md".to_string(),
                expires: None,
            }],
            "a standing grant survives the fetch; a one-off one is spent"
        );
    }

    #[test]
    fn a_not_shared_answer_is_read_against_the_claims_alone() {
        let memory = PeerMemory::default();
        let now = SystemTime::now();
        let reason = |path: &str| not_shared_reason(&memory, PEER_DEST, PEER_IDENTITY, path, now);
        assert_eq!(reason("docs/a.md"), NotSharedReason::Unknown);

        memory.remember_card(
            PEER_DEST,
            build_card(None, None, None, None, None, &[], now),
        );
        assert_eq!(
            reason("docs/a.md"),
            NotSharedReason::Unknown,
            "a card without `fetch` explains nothing: the peer answered, so it serves"
        );

        memory.remember_reference(PEER_DEST, PEER_IDENTITY, "m-1", "docs/a.md");
        assert_eq!(
            reason("docs/a.md"),
            NotSharedReason::Unknown,
            "an unfetched reference explains nothing"
        );
        let staged = PathBuf::from("/inbox/peer/docs/a.md");
        memory.mark_fetched(PEER_DEST, "docs/a.md", &staged);
        assert_eq!(
            reason("docs/a.md"),
            NotSharedReason::AlreadyFetched {
                message_id: "m-1".to_string(),
                staged,
            }
        );

        let past = now - Duration::from_secs(60);
        memory.remember_grant(PEER_DEST, PEER_IDENTITY, "docs/b.md", Some(past));
        memory.remember_grant(
            PEER_DEST,
            PEER_IDENTITY,
            "docs/c.md",
            Some(now + Duration::from_secs(60)),
        );
        memory.remember_grant(PEER_DEST, PEER_IDENTITY, "docs/d.md", None);
        assert_eq!(
            reason("docs/b.md"),
            NotSharedReason::GrantExpired { expires: past }
        );
        assert_eq!(reason("docs/c.md"), NotSharedReason::Unknown);
        assert_eq!(reason("docs/d.md"), NotSharedReason::Unknown);
        assert_eq!(
            not_shared_reason(
                &memory,
                "ffffffffffffffffffffffffffffffff",
                PEER_IDENTITY,
                "docs/b.md",
                now
            ),
            NotSharedReason::Unknown,
            "claims are per destination"
        );
    }

    mod spent_attachment_tests {
        use super::*;

        fn fetched_attachment(memory: &PeerMemory, path: &str) -> PathBuf {
            let staged = PathBuf::from(format!("/inbox/peer/{path}"));
            memory.remember_reference(PEER_DEST, PEER_IDENTITY, "m-1", path);
            memory.mark_fetched(PEER_DEST, path, &staged);
            staged
        }

        #[test]
        fn a_fetched_attachment_with_nothing_newer_is_spent() {
            let memory = PeerMemory::default();
            let now = SystemTime::now();
            let staged = fetched_attachment(&memory, "docs/a.md");
            assert_eq!(
                spent_attachment(&memory, PEER_DEST, PEER_IDENTITY, "docs/a.md", now),
                Some(NotSharedReason::AlreadyFetched {
                    message_id: "m-1".to_string(),
                    staged,
                })
            );
            assert_eq!(
                spent_attachment(&memory, PEER_DEST, PEER_IDENTITY, "docs/b.md", now),
                None,
                "a path never attached is the peer's to answer"
            );
            assert_eq!(
                spent_attachment(&memory, PEER_DEST, &"ab".repeat(16), "docs/a.md", now),
                None,
                "another identity's claims say nothing"
            );
        }

        #[test]
        fn an_attachment_sent_again_is_not_spent() {
            let memory = PeerMemory::default();
            let now = SystemTime::now();
            fetched_attachment(&memory, "docs/a.md");
            memory.remember_reference(PEER_DEST, PEER_IDENTITY, "m-2", "docs/a.md");
            assert_eq!(
                spent_attachment(&memory, PEER_DEST, PEER_IDENTITY, "docs/a.md", now),
                None
            );
        }

        #[test]
        fn a_grant_that_still_runs_keeps_the_path_fetchable() {
            let memory = PeerMemory::default();
            let now = SystemTime::now();
            fetched_attachment(&memory, "docs/a.md");
            fetched_attachment(&memory, "docs/b.md");
            fetched_attachment(&memory, "docs/c.md");
            memory.remember_grant(
                PEER_DEST,
                PEER_IDENTITY,
                "docs/a.md",
                Some(now + Duration::from_secs(60)),
            );
            memory.remember_grant(PEER_DEST, PEER_IDENTITY, "docs/b.md", None);
            memory.remember_grant(
                PEER_DEST,
                PEER_IDENTITY,
                "docs/c.md",
                Some(now - Duration::from_secs(60)),
            );
            let spent = |path: &str| spent_attachment(&memory, PEER_DEST, PEER_IDENTITY, path, now);
            assert_eq!(spent("docs/a.md"), None, "an unexpired grant");
            assert_eq!(spent("docs/b.md"), None, "a standing grant");
            assert!(
                matches!(
                    spent("docs/c.md"),
                    Some(NotSharedReason::AlreadyFetched { .. })
                ),
                "an expired grant serves nothing"
            );
        }

        #[test]
        fn a_path_in_the_last_listing_is_not_spent() {
            let memory = PeerMemory::default();
            let now = SystemTime::now();
            fetched_attachment(&memory, "docs/a.md");
            memory.remember_list(PEER_DEST, page(&["docs/a.md"], now), true);
            assert_eq!(
                spent_attachment(&memory, PEER_DEST, PEER_IDENTITY, "docs/a.md", now),
                None
            );
        }

        fn page(paths: &[&str], heard_at: SystemTime) -> Listing {
            Listing {
                entries: paths
                    .iter()
                    .map(|path| ListedFile {
                        path: (*path).to_string(),
                        size: 1,
                    })
                    .collect(),
                heard_at,
            }
        }

        #[test]
        fn a_path_listed_on_a_later_page_is_not_spent_until_a_fresh_first_page_leaves_it_out() {
            let memory = PeerMemory::default();
            let now = SystemTime::now();
            let staged = fetched_attachment(&memory, "docs/a.md");
            memory.remember_list(PEER_DEST, page(&["docs/b.md"], now), true);
            memory.remember_list(PEER_DEST, page(&["docs/a.md"], now), false);
            memory.remember_list(PEER_DEST, page(&["docs/c.md"], now), false);
            assert_eq!(
                spent_attachment(&memory, PEER_DEST, PEER_IDENTITY, "docs/a.md", now),
                None,
                "a path heard on page 2 still counts after paging past it"
            );
            memory.remember_list(PEER_DEST, page(&["docs/b.md"], now), true);
            assert_eq!(
                spent_attachment(&memory, PEER_DEST, PEER_IDENTITY, "docs/a.md", now),
                Some(NotSharedReason::AlreadyFetched {
                    message_id: "m-1".to_string(),
                    staged,
                }),
                "a fresh unprefixed first page starts the listed paths again"
            );
        }

        #[test]
        fn the_listed_paths_keep_only_the_newest() {
            let memory = PeerMemory::default();
            let now = SystemTime::now();
            fetched_attachment(&memory, "docs/a.md");
            memory.remember_list(PEER_DEST, page(&["docs/a.md"], now), true);
            let filler: Vec<String> = (0..LISTED_PATHS_PER_PEER)
                .map(|n| format!("filler/{n}"))
                .collect();
            let filler: Vec<&str> = filler.iter().map(String::as_str).collect();
            memory.remember_list(PEER_DEST, page(&filler, now), false);
            assert!(
                matches!(
                    spent_attachment(&memory, PEER_DEST, PEER_IDENTITY, "docs/a.md", now),
                    Some(NotSharedReason::AlreadyFetched { .. })
                ),
                "the oldest listed path is the first out"
            );
        }
    }

    #[test]
    fn forget_identity_sweeps_its_claims() {
        let memory = PeerMemory::default();
        let other_dest = "ffffffffffffffffffffffffffffffff";
        let other_identity = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
        let paths = vec!["docs/a.md".to_string()];
        memory.remember_reference(PEER_DEST, PEER_IDENTITY, "m-1", "docs/a.md");
        memory.remember_grant(PEER_DEST, PEER_IDENTITY, "docs/b.md", None);
        memory.remember_pending_access("a-1", PEER_DEST, PEER_IDENTITY, &paths);
        memory.remember_reference(other_dest, other_identity, "m-2", "docs/c.md");
        memory.remember_pending_access("a-2", other_dest, other_identity, &paths);
        assert_eq!(memory.claim_count(&PEER_IDENTITY.to_ascii_uppercase()), 3);
        assert_eq!(memory.claim_count(other_identity), 2);
        assert_eq!(memory.claim_count("dddddddddddddddddddddddddddddddd"), 0);

        assert_eq!(
            memory.forget_identity(&PEER_IDENTITY.to_ascii_uppercase()),
            3,
            "the sweep returns the claim_count it found"
        );

        assert_eq!(memory.claim_count(PEER_IDENTITY), 0);
        assert!(memory.claims_for_tests(PEER_DEST).is_none());
        assert!(memory.pending_access.get("a-1").is_none());
        assert_eq!(references_of(&memory, other_dest).len(), 1);
        assert!(memory.pending_access.get("a-2").is_some());
        memory.settle_pending_access("a-1", &[granted_part(None)]);
        assert!(
            memory.claims_for_tests(PEER_DEST).is_none(),
            "a decision that arrives after the sweep files nothing"
        );
    }

    #[test]
    fn a_rotated_identity_at_the_same_destination_starts_with_no_claims() {
        let memory = PeerMemory::default();
        let rotated = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
        memory.remember_reference(PEER_DEST, PEER_IDENTITY, "m-1", "docs/a.md");
        memory.remember_grant(PEER_DEST, PEER_IDENTITY, "docs/b.md", None);
        memory.remember_grant(
            PEER_DEST,
            &PEER_IDENTITY.to_ascii_uppercase(),
            "docs/c.md",
            None,
        );
        assert_eq!(
            memory.claim_count(PEER_IDENTITY),
            3,
            "the same identity in other case keeps its claims"
        );

        memory.remember_reference(PEER_DEST, rotated, "m-2", "docs/d.md");

        assert_eq!(memory.claim_count(PEER_IDENTITY), 0);
        assert_eq!(memory.claim_count(rotated), 1);
        let claims = memory.claims_for_tests(PEER_DEST).unwrap();
        assert_eq!(claims.identity, rotated);
        assert_eq!(
            references_of(&memory, PEER_DEST)
                .iter()
                .map(|claim| claim.path.as_str())
                .collect::<Vec<_>>(),
            ["docs/d.md"]
        );
        assert_eq!(
            claims.grants().count(),
            0,
            "the old identity's grants went too"
        );

        memory.remember_grant(PEER_DEST, PEER_IDENTITY, "docs/b.md", None);
        assert_eq!(
            memory.claim_count(rotated),
            0,
            "rotating back is a fresh identity again"
        );
        assert_eq!(memory.claim_count(PEER_IDENTITY), 1);
    }

    #[test]
    fn claims_are_read_under_the_identity_that_made_them() {
        let memory = PeerMemory::default();
        let now = SystemTime::now();
        let rotated = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
        let staged = PathBuf::from("/inbox/peer/docs/a.md");
        memory.remember_reference(PEER_DEST, PEER_IDENTITY, "m-1", "docs/a.md");
        memory.mark_fetched(PEER_DEST, "docs/a.md", &staged);
        memory.remember_grant(
            PEER_DEST,
            PEER_IDENTITY,
            "docs/b.md",
            Some(now - Duration::from_secs(60)),
        );

        let own = memory
            .claims_of(PEER_DEST, &PEER_IDENTITY.to_ascii_uppercase())
            .expect("the identity reads its own claims in either case");
        assert_eq!(own.references().count(), 1);
        assert_eq!(own.grants().count(), 1);
        assert_eq!(
            not_shared_reason(&memory, PEER_DEST, PEER_IDENTITY, "docs/a.md", now),
            NotSharedReason::AlreadyFetched {
                message_id: "m-1".to_string(),
                staged,
            }
        );

        assert!(
            memory.claims_of(PEER_DEST, rotated).is_none(),
            "another identity at the destination reads none of them"
        );
        assert_eq!(
            not_shared_reason(&memory, PEER_DEST, rotated, "docs/a.md", now),
            NotSharedReason::Unknown
        );
        assert_eq!(
            not_shared_reason(&memory, PEER_DEST, rotated, "docs/b.md", now),
            NotSharedReason::Unknown
        );
        assert_eq!(
            memory.claim_count(PEER_IDENTITY),
            2,
            "reading under the new identity writes nothing: the old claims stand until it does"
        );
        assert_eq!(memory.claim_count(rotated), 0);
    }

    #[test]
    fn claims_are_bounded_per_peer_and_across_peers_oldest_out() {
        let memory = PeerMemory::default();
        let key = |n: usize| format!("{n:032x}");
        let identity = |n: usize| format!("id-{n}");
        for n in 0..=CLAIMS_PER_PEER {
            memory.remember_reference(PEER_DEST, PEER_IDENTITY, "m", &format!("ref/{n}"));
            memory.remember_grant(PEER_DEST, PEER_IDENTITY, &format!("grant/{n}"), None);
        }
        let claims = memory.claims_for_tests(PEER_DEST).unwrap();
        assert_eq!(claims.references().count(), CLAIMS_PER_PEER);
        assert_eq!(claims.grants().count(), CLAIMS_PER_PEER);
        assert!(
            !claims.references().any(|claim| claim.path == "ref/0"),
            "the oldest reference goes"
        );
        assert!(!claims.grants().any(|claim| claim.path == "grant/0"));
        let newest = format!("ref/{CLAIMS_PER_PEER}");
        assert!(claims.references().any(|claim| claim.path == newest));

        for n in 1..=CLAIMS_CACHE_PEERS {
            memory.remember_grant(&key(n), &identity(n), "docs/a.md", None);
        }
        assert!(
            memory.claims_for_tests(PEER_DEST).is_none(),
            "the peer untouched longest goes when the cache is full"
        );
        assert_eq!(memory.claims.entries.lock().len(), CLAIMS_CACHE_PEERS);
        memory.remember_grant(&key(1), &identity(1), "docs/b.md", None);
        memory.remember_grant(
            &key(CLAIMS_CACHE_PEERS + 1),
            &identity(99),
            "docs/a.md",
            None,
        );
        assert!(
            memory.claims_for_tests(&key(1)).is_some(),
            "a refreshed peer is the newest"
        );
        assert!(memory.claims_for_tests(&key(2)).is_none());

        for n in 0..=PENDING_ACCESS_CLAIMS {
            memory.remember_pending_access(&format!("a-{n}"), PEER_DEST, PEER_IDENTITY, &[]);
        }
        assert_eq!(
            memory.pending_access.entries.lock().len(),
            PENDING_ACCESS_CLAIMS
        );
        assert!(memory.pending_access.get("a-0").is_none());
    }

    /// The access decoders read through `versioned_reader`: first occurrences win, and
    /// `expires` is any number, an infinity included.
    #[test]
    fn access_responses_read_first_occurrences_and_any_number_as_expiry() {
        use crate::mesh::access::{AccessOutcome, decode_access_response};

        let granted = |extra: Vec<(&str, Value)>| {
            let mut entries = vec![
                ("v", Value::from(PEER_WIRE_VERSION)),
                ("id", Value::from("a-1")),
                ("status", Value::from("granted")),
            ];
            entries.extend(extra);
            decode_access_response(&map(entries), "a-1")
        };
        assert_eq!(
            granted(vec![("expires", Value::F64(f64::INFINITY))]),
            Ok(AccessOutcome::Granted {
                expires: f64::INFINITY
            })
        );
        assert_eq!(
            granted(vec![
                ("expires", Value::from(5u64)),
                ("expires", Value::F64(9.0)),
                ("id", Value::from("a-2")),
                ("status", Value::from("pending")),
            ]),
            Ok(AccessOutcome::Granted { expires: 5.0 })
        );
    }
}
