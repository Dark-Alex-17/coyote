//! When this node asks a trusted session for its status card on its own, so the names a
//! card advertises stay current without anyone running `.mesh people status`.

use crate::mesh::card::{STATUS_MAX_CONCURRENCY, StatusError};
use crate::mesh::card_refusals::{CardRefusals, load_card_refusals, save_card_refusals};
use crate::mesh::decline::DeclineKind;
use crate::mesh::message::Route;
use crate::mesh::node::MeshRuntime;
use crate::mesh::ordered_snapshot::OrderedSnapshot;
use crate::mesh::request::{RequestOptions, short};
use crate::mesh::trust::{
    Decision, SiblingTrustSink, TrustChanges, TrustGranted, TrustObserver, TrustRevoked,
};

use anyhow::Result;
use log::debug;
#[cfg(test)]
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
#[cfg(all(test, unix))]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime};
use tokio::sync::{Notify, Semaphore, mpsc};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// The shortest gap between two background card fetches to one destination.
pub(crate) const CARD_FETCH_MIN_INTERVAL: Duration = Duration::from_secs(10 * 60);

/// What prompted a background card fetch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CardTrigger {
    /// The trust store recorded a grant that covers the session, the owner's included;
    /// asked only when the session served this node.
    Granted,
    /// The owner granted it trust with `.mesh access trust`: asked once whether or not
    /// it ever served this node, since the owner has just chosen to trust it and the card
    /// is what names it. It comes alongside the store's `Granted`; the interval keeps the
    /// two to one fetch.
    OwnerGranted,
    /// The session announced; only the first time a session is heard in a run counts,
    /// and a card or message it served counts as heard. Asked
    /// whether or not it served this node: a background fetch only ever asks a session
    /// the trust list covers, so a new session of a user trusted as a whole is named
    /// from its card without waiting for it to make contact.
    Heard,
    /// The session answered a path request for the first time in a run. Asked only when
    /// it served this node, and counted as the run's hearing only then, so an unserved
    /// session's next announce is still its first hearing: the path was asked for
    /// because this node is about to reach it, and a card fetch beside that request would
    /// share its link, so a send on its way waits on the fetch's link instead of its own.
    Answered,
    /// The session was heard again, by an announce or a path response, after this node
    /// had it as left or with no route, or for the first time in this run while the peer
    /// table held it from before: asked whether or not it served this node, since it may
    /// have restarted under new names, once per interval.
    Reheard,
    /// The session sent this node a status request or a message, so it trusts this
    /// node: asked whether or not it served this node, as after the owner's grant. When
    /// it lifts a stop it is asked at once, since the stopped ask brought no card and the
    /// trust on its side has changed; that skips the interval once per interval at most,
    /// so a session that keeps refusing while it keeps writing costs one fetch per
    /// interval as any other does. Without a stop to lift the interval applies, so a
    /// chatty session costs one fetch per interval at most.
    Contacted,
}

impl CardTrigger {
    /// Whether it asks a session that never served this node.
    fn asks_unserved(self) -> bool {
        match self {
            Self::OwnerGranted | Self::Contacted | Self::Heard | Self::Reheard => true,
            Self::Granted | Self::Answered => false,
        }
    }

    /// Whether only its first time in a run counts.
    fn is_first_hearing(self) -> bool {
        match self {
            Self::Heard | Self::Answered => true,
            Self::Granted | Self::OwnerGranted | Self::Reheard | Self::Contacted => false,
        }
    }

    /// Whether the interval defers it rather than dropping it.
    fn defers_when_held(self) -> bool {
        match self {
            Self::Reheard | Self::OwnerGranted => true,
            Self::Granted | Self::Heard | Self::Answered | Self::Contacted => false,
        }
    }

    /// Whether admitting it may change the refusals, so it takes the write path.
    fn writes_refusals(self) -> bool {
        match self {
            Self::Granted | Self::OwnerGranted | Self::Contacted => true,
            Self::Heard | Self::Answered | Self::Reheard => false,
        }
    }
}

/// The bookkeeping behind the background card fetch: in memory for one run, but for the
/// refusals, which are kept on disk when the cadence was loaded from a file.
pub(crate) struct CardCadence {
    /// Its path is the file the refusals are written to on every change of them; with
    /// none they are kept in memory only. The rest of the state is never written.
    state: OrderedSnapshot<CadenceState>,
    /// The node's one `STATUS_MAX_CONCURRENCY` cap, shared by the background fetches and
    /// a `mesh__peers` listing with its cards.
    permits: Arc<Semaphore>,
    /// Woken when a fetch is deferred, so `drive_card_cadence` sleeps until the new
    /// earliest one.
    deferred_changed: Arc<Notify>,
    /// Added to the clock, so a test can let hours pass at once.
    #[cfg(test)]
    skew: Mutex<Duration>,
    /// How many background fetches of each destination are spawned and not yet done, so
    /// a test can wait for the node to stop linking to a peer on its own.
    #[cfg(all(test, unix))]
    running: Arc<Mutex<HashMap<String, usize>>>,
    /// Grants queued for `drive_card_cadence` and not yet handled, any of which may
    /// start a background fetch.
    #[cfg(all(test, unix))]
    pending_grants: PendingGrants,
}

/// The refusals and the file they were written to that `CardCadence::rebind_refusals`
/// displaced, for `restore_refusals` to put back.
pub(crate) struct BoundRefusals {
    refused: CardRefusals,
    path: Option<PathBuf>,
}

#[derive(Default)]
struct CadenceState {
    /// Destinations heard in this run: by an announce or a path response, or by a card or
    /// a message they served this node.
    heard: HashSet<String>,
    /// When each destination was last asked in the background.
    last_asked: HashMap<String, Instant>,
    /// Destinations whose last answer was a refusal or no answer at all, which is how a
    /// session that does not trust this one yet often looks; not asked in the background
    /// again until the trust on either side changes or the owner asks by hand. Kept
    /// across runs in the instance's card-refusal list, so a restart does not ask again,
    /// and capped there, the oldest going first.
    refused: CardRefusals,
    /// When a contact last skipped the interval of each destination, so it skips it once
    /// per interval at most.
    contact_skipped: HashMap<String, Instant>,
    /// When each destination last contacted this node, so a refusal of an ask that went
    /// out before the contact is known to be out of date: the contact came while the ask
    /// was waiting for its answer and found no stop to lift.
    contacted: HashMap<String, Instant>,
    /// The one fetch per destination that the interval held back, with when it is due
    /// and the trigger it fires as.
    deferred: HashMap<String, (Instant, CardTrigger)>,
}

/// What `admit` made of a trigger: whether it lifted a stop, let the fetch go out, and
/// left a fetch deferred.
#[derive(Clone, Copy)]
struct Admission {
    lifted: bool,
    admitted: bool,
    deferred: bool,
}

/// One background fetch counted in `CardCadence::running` for as long as it is held.
#[cfg(all(test, unix))]
struct RunningFetch {
    running: Arc<Mutex<HashMap<String, usize>>>,
    destination: String,
}

#[cfg(all(test, unix))]
impl Drop for RunningFetch {
    fn drop(&mut self) {
        if let Some(count) = self.running.lock().get_mut(&self.destination) {
            *count -= 1;
        }
    }
}

/// How many grants are queued for `drive_card_cadence` and not yet handled. The trust
/// store's observer holds one end, the node's cadence the other.
#[cfg(all(test, unix))]
#[derive(Clone, Default)]
pub(crate) struct PendingGrants(Arc<AtomicUsize>);

#[cfg(all(test, unix))]
impl PendingGrants {
    fn queue(&self) -> PendingGrant {
        self.0.fetch_add(1, Ordering::SeqCst);
        PendingGrant(self.0.clone())
    }

    fn any(&self) -> bool {
        self.0.load(Ordering::SeqCst) > 0
    }
}

/// One grant counted in `PendingGrants` for as long as it is held. It travels with the
/// grant through the queue, so a grant the driver handled, or one dropped with the
/// queue when the node stops, is no longer counted.
#[cfg(all(test, unix))]
struct PendingGrant(Arc<AtomicUsize>);

#[cfg(all(test, unix))]
impl Drop for PendingGrant {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Default for CardCadence {
    fn default() -> Self {
        Self {
            state: OrderedSnapshot::new(CadenceState::default(), None),
            permits: Arc::new(Semaphore::new(STATUS_MAX_CONCURRENCY)),
            deferred_changed: Arc::new(Notify::new()),
            #[cfg(test)]
            skew: Mutex::default(),
            #[cfg(all(test, unix))]
            running: Arc::default(),
            #[cfg(all(test, unix))]
            pending_grants: PendingGrants::default(),
        }
    }
}

impl CardCadence {
    /// A cadence that starts from the refusals kept at `path` and writes them back there
    /// on every change. Fails as `load_card_refusals` does.
    pub(crate) fn persisted(path: PathBuf) -> Result<Self> {
        let refused = load_card_refusals(&path)?;
        Ok(Self {
            state: OrderedSnapshot::new(
                CadenceState {
                    refused,
                    ..CadenceState::default()
                },
                Some(path),
            ),
            ..Self::default()
        })
    }

    /// The permits every `/status` request this node makes on its own or for a listing
    /// takes one of, so together they never exceed `STATUS_MAX_CONCURRENCY`.
    pub(crate) fn status_permits(&self) -> Arc<Semaphore> {
        self.permits.clone()
    }

    fn now(&self) -> Instant {
        Instant::now() + self.skew()
    }

    #[cfg(test)]
    fn skew(&self) -> Duration {
        *self.skew.lock()
    }

    #[cfg(not(test))]
    fn skew(&self) -> Duration {
        Duration::ZERO
    }

    #[cfg(test)]
    pub(crate) fn advance(&self, by: Duration) {
        *self.skew.lock() += by;
    }

    /// Counts a background fetch of `destination` as running until the guard drops.
    #[cfg(all(test, unix))]
    fn start_running(&self, destination: &str) -> RunningFetch {
        *self
            .running
            .lock()
            .entry(destination.to_string())
            .or_default() += 1;
        RunningFetch {
            running: self.running.clone(),
            destination: destination.to_string(),
        }
    }

    /// This cadence, counting the grants `pending` counts as ones that may start a
    /// fetch.
    #[cfg(all(test, unix))]
    pub(crate) fn with_pending_grants(self, pending: PendingGrants) -> Self {
        Self {
            pending_grants: pending,
            ..self
        }
    }

    /// Whether a background fetch of `destination` is spawned and not yet done, or any
    /// grant is still queued for `drive_card_cadence`. Grants count node-wide, whatever
    /// they cover, since the queue does not say which destinations a grant reaches. It
    /// sees the fetches `consider_card_fetch` spawns and the queued grants, nothing else.
    #[cfg(all(test, unix))]
    pub(crate) fn fetch_running(&self, destination: &str) -> bool {
        self.pending_grants.any()
            || self
                .running
                .lock()
                .get(destination)
                .is_some_and(|count| *count > 0)
    }

    /// Whether a background fetch of `destination`, prompted by `trigger`, may go out
    /// now, and if so notes it as asked. `served` is whether the session served this
    /// node a card or a message in this run or the previous one; a session that did not
    /// is asked only when it is heard, after the owner granted it trust or after it
    /// contacted this node, and one that refused since the trust last changed is never
    /// asked. Only a session the trust list covers reaches this (`consider_card_fetch`
    /// asks the trust store first), so being heard asks unserved too. A grant is a
    /// trust change on this side and a contact one on the other side, so both lift a
    /// refusal first. Only the first time a session is heard in a run counts, and no
    /// destination is asked twice within `CARD_FETCH_MIN_INTERVAL`, but for a contact
    /// that lifted a refusal. A `Reheard` or `OwnerGranted` the interval holds back is
    /// deferred until the interval lapses, replacing any fetch deferred before it.
    pub(crate) fn admit(&self, destination: &str, trigger: CardTrigger, served: bool) -> bool {
        let now = self.now();
        let decide =
            |state: &mut CadenceState| Self::admit_in(state, destination, trigger, served, now);
        let outcome = if !trigger.writes_refusals() {
            let outcome = self.state.update(decide);
            if let Some(Admission { lifted, .. }) = outcome {
                debug_assert!(
                    !lifted,
                    "a hearing lifted a stop, and an update does not write it"
                );
            }
            outcome
        } else {
            self.state
                .change(
                    |state| {
                        let outcome = decide(state);
                        let refusals = outcome
                            .is_some_and(|outcome| outcome.lifted)
                            .then(|| state.refused.to_vec());
                        (outcome, refusals)
                    },
                    write_refusals,
                )
                .0
        };
        let Some(Admission {
            admitted, deferred, ..
        }) = outcome
        else {
            return false;
        };
        if deferred && !admitted {
            self.deferred_changed.notify_one();
        }
        admitted
    }

    /// `admit` on the state, `None` when a hearing is not the first of the run.
    fn admit_in(
        state: &mut CadenceState,
        destination: &str,
        trigger: CardTrigger,
        served: bool,
        now: Instant,
    ) -> Option<Admission> {
        let lifted = match trigger {
            CardTrigger::Heard | CardTrigger::Answered => {
                if !state.heard.insert(destination.to_string()) {
                    return None;
                }
                false
            }
            CardTrigger::Reheard => {
                state.heard.insert(destination.to_string());
                false
            }
            CardTrigger::Granted | CardTrigger::OwnerGranted => state.refused.remove(destination),
            CardTrigger::Contacted => {
                state.contacted.insert(destination.to_string(), now);
                let skipped_lately = Self::skipped_lately(state, destination, now);
                let lifted = state.refused.remove(destination);
                if lifted && !skipped_lately {
                    state.last_asked.remove(destination);
                    state.contact_skipped.insert(destination.to_string(), now);
                }
                lifted
            }
        };
        let admitted = Self::admits(state, destination, trigger, served, now);
        // A path response held back only by the served gate leaves the first hearing to
        // the session's next announce, which asks it unserved.
        if trigger == CardTrigger::Answered
            && !admitted
            && !served
            && !state.refused.contains(destination)
        {
            state.heard.remove(destination);
        }
        Some(Admission {
            lifted,
            admitted,
            deferred: state.deferred.contains_key(destination),
        })
    }

    /// The rest of `admit`, once any stop the trigger lifts is gone.
    fn admits(
        state: &mut CadenceState,
        destination: &str,
        trigger: CardTrigger,
        served: bool,
        now: Instant,
    ) -> bool {
        if (!served && !trigger.asks_unserved()) || state.refused.contains(destination) {
            return false;
        }
        if let Some(last) = state.last_asked.get(destination).copied()
            && now.saturating_duration_since(last) < CARD_FETCH_MIN_INTERVAL
        {
            if trigger.defers_when_held() {
                state.deferred.insert(
                    destination.to_string(),
                    (last + CARD_FETCH_MIN_INTERVAL, trigger),
                );
            }
            return false;
        }
        state.last_asked.insert(destination.to_string(), now);
        state.deferred.remove(destination);
        true
    }

    fn skipped_lately(state: &CadenceState, destination: &str, now: Instant) -> bool {
        state
            .contact_skipped
            .get(destination)
            .is_some_and(|at| now.saturating_duration_since(*at) < CARD_FETCH_MIN_INTERVAL)
    }

    /// The session refused a status request or let it go unanswered: no background fetch
    /// asks it again until `lift`, in this run or a later one. When the session contacted
    /// this node after the background ask went out, the answer predates that contact and
    /// no stop is set; the interval the ask took is given back instead, once per interval
    /// as a contact's skip is, and `true` says the caller may ask again at once.
    pub(crate) fn refused(&self, destination: &str) -> bool {
        let now = self.now();
        self.state
            .change(
                |state| {
                    let contacted_since_asked = match (
                        state.contacted.get(destination),
                        state.last_asked.get(destination),
                    ) {
                        (Some(contacted), Some(asked)) => contacted > asked,
                        _ => false,
                    };
                    if contacted_since_asked && !Self::skipped_lately(state, destination, now) {
                        state.last_asked.remove(destination);
                        state.contact_skipped.insert(destination.to_string(), now);
                        return (true, None);
                    }
                    if !state.refused.insert(destination.to_string()) {
                        return (false, None);
                    }
                    state.deferred.remove(destination);
                    (false, Some(state.refused.to_vec()))
                },
                write_refusals,
            )
            .0
    }

    /// The trust on the session's side may have changed (it sent this node a message,
    /// which it sends only to a session it trusts, though a held message may predate a
    /// later revoke) or the owner asked for its card by hand.
    pub(crate) fn lift(&self, destination: &str) {
        self.state.change(
            |state| {
                let lifted = state.refused.remove(destination);
                ((), lifted.then(|| state.refused.to_vec()))
            },
            write_refusals,
        );
    }

    /// The owner forgot the session's user: the session starts out as one never asked,
    /// heard or refused, so trusting it again asks for its card at once.
    pub(crate) fn forget(&self, destination: &str) {
        self.state.change(
            |state| {
                state.heard.remove(destination);
                state.last_asked.remove(destination);
                state.contact_skipped.remove(destination);
                state.contacted.remove(destination);
                state.deferred.remove(destination);
                let lifted = state.refused.remove(destination);
                ((), lifted.then(|| state.refused.to_vec()))
            },
            write_refusals,
        );
    }

    /// Drops the stops of the sessions `known` says are gone, as from the peer table,
    /// and writes the refusals when any went. Of every session `known` says is gone,
    /// stopped or not, it also forgets without a write the asks and contact skips no
    /// decision reads any more (see `ask_is_inert` and `skip_is_inert`). `known` is
    /// called with the state let go; the re-check under the lock reuses this prune's
    /// `now`, taken before `known` ran, so it can only find fewer entries inert.
    pub(crate) fn prune_refusals(&self, known: impl Fn(&str) -> bool) {
        let now = self.now();
        let (held, inert) = self.state.read(|state| {
            let inert: HashSet<String> = state
                .last_asked
                .keys()
                .filter(|destination| Self::ask_is_inert(state, destination, now))
                .chain(
                    state
                        .contact_skipped
                        .keys()
                        .filter(|destination| Self::skip_is_inert(state, destination, now)),
                )
                .cloned()
                .collect();
            (state.refused.to_vec(), inert)
        });
        let gone: HashSet<String> = held
            .into_iter()
            .filter(|destination| !known(destination))
            .collect();
        if !gone.is_empty() {
            self.state.change(
                |state| {
                    if !state
                        .refused
                        .retain(|destination| !gone.contains(destination))
                    {
                        return ((), None);
                    }
                    debug!(
                        "Dropped the mesh card-fetch stops of {} sessions gone from the peer table",
                        gone.len()
                    );
                    ((), Some(state.refused.to_vec()))
                },
                write_refusals,
            );
        }
        let inert_gone: Vec<String> = inert
            .into_iter()
            .filter(|destination| !known(destination))
            .collect();
        if !inert_gone.is_empty() {
            self.state.update(|state| {
                for destination in &inert_gone {
                    if Self::ask_is_inert(state, destination, now) {
                        state.last_asked.remove(destination);
                    }
                    if Self::skip_is_inert(state, destination, now) {
                        state.contact_skipped.remove(destination);
                    }
                }
            });
        }
    }

    /// Takes the refusals kept at `path`, but for the sessions `known` says are gone,
    /// in place of the current ones, and writes every later change of them there. The
    /// rest of the state is kept and nothing is written now. Fails as
    /// `load_card_refusals` does, with the current refusals left in place.
    pub(crate) fn rebind_refusals(
        &self,
        path: PathBuf,
        known: impl Fn(&str) -> bool,
    ) -> Result<BoundRefusals> {
        let mut loaded = load_card_refusals(&path)?;
        loaded.retain(known);
        let (refused, path) = self.state.rebind(Some(path), |state| {
            std::mem::replace(&mut state.refused, loaded)
        });
        Ok(BoundRefusals { refused, path })
    }

    /// Puts back the refusals and the file `rebind_refusals` displaced, writing nothing.
    pub(crate) fn restore_refusals(&self, bound: BoundRefusals) {
        self.state
            .rebind(bound.path, |state| state.refused = bound.refused);
    }

    /// Whether `destination`'s last ask is one no decision reads: `admits` looks at it
    /// only inside the interval, but `refused` compares any age of it with a later
    /// contact.
    fn ask_is_inert(state: &CadenceState, destination: &str, now: Instant) -> bool {
        state.last_asked.get(destination).is_some_and(|asked| {
            now.saturating_duration_since(*asked) >= CARD_FETCH_MIN_INTERVAL
                && state
                    .contacted
                    .get(destination)
                    .is_none_or(|contacted| contacted <= asked)
        })
    }

    /// Whether `destination`'s contact skip is past the interval `skipped_lately` looks
    /// inside.
    fn skip_is_inert(state: &CadenceState, destination: &str, now: Instant) -> bool {
        state
            .contact_skipped
            .get(destination)
            .is_some_and(|at| now.saturating_duration_since(*at) >= CARD_FETCH_MIN_INTERVAL)
    }

    /// The session served this node a card or a message: it has been heard in this run,
    /// so its announces prompt no fetch of their own.
    pub(crate) fn note_heard(&self, destination: &str) {
        self.state
            .update(|state| state.heard.insert(destination.to_string()));
    }

    /// Whether `destination` has been heard in this run.
    pub(crate) fn heard_in_run(&self, destination: &str) -> bool {
        self.state.read(|state| state.heard.contains(destination))
    }

    /// An admitted fetch sent nothing (no path or no route was known), so the interval
    /// it took is given back: the next trigger may ask.
    pub(crate) fn unasked(&self, destination: &str) {
        self.state
            .update(|state| state.last_asked.remove(destination));
    }

    /// `unasked` for a fetch that found no path or route; one prompted by a first hearing
    /// also forgets the hearing, so the session's next announce asks again instead of
    /// counting as a second hearing that asks nothing.
    pub(crate) fn sent_nothing(&self, destination: &str, trigger: CardTrigger) {
        self.unasked(destination);
        if trigger.is_first_hearing() {
            self.forget_heard(destination);
        }
    }

    /// Whether the background fetch of `destination` is stopped.
    pub(crate) fn is_refused(&self, destination: &str) -> bool {
        self.state.read(|state| state.refused.contains(destination))
    }

    /// The session said it is leaving: a fetch deferred for it no longer goes out.
    pub(crate) fn drop_deferred(&self, destination: &str) {
        self.state
            .update(|state| state.deferred.remove(destination));
    }

    /// How long until the earliest deferred fetch is due, `None` when none is held.
    fn next_due_in(&self) -> Option<Duration> {
        let now = self.now();
        self.state.read(|state| {
            state
                .deferred
                .values()
                .map(|(due_at, _)| due_at.saturating_duration_since(now))
                .min()
        })
    }

    /// Takes every deferred fetch that is due, with the trigger each fires as.
    pub(crate) fn take_due(&self) -> Vec<(String, CardTrigger)> {
        let now = self.now();
        self.state.update(|state| {
            let due: Vec<(String, CardTrigger)> = state
                .deferred
                .iter()
                .filter(|(_, (due_at, _))| *due_at <= now)
                .map(|(destination, (_, trigger))| (destination.clone(), *trigger))
                .collect();
            for (destination, _) in &due {
                state.deferred.remove(destination);
            }
            due
        })
    }

    /// Forgets that `destination` was heard, as a new run starts out, so its next
    /// announce counts as a first hearing again: for a first hearing whose fetch sent
    /// nothing.
    pub(crate) fn forget_heard(&self, destination: &str) {
        self.state.update(|state| state.heard.remove(destination));
    }
}

/// The write `change` makes for the refusals: `save_card_refusals` on the list taken
/// under the state.
fn write_refusals(path: &Path, refused: Vec<String>) {
    save_card_refusals(path, &refused);
}

/// The trust store's observer with the background card fetch in front: every grant is
/// queued for `drive_card_cadence`, then handed on. The queue is unbounded because the
/// store calls observers with its lock held, where nothing may wait.
pub(crate) struct CadenceTrustObserver {
    pub(crate) inner: Arc<dyn TrustObserver>,
    pub(crate) grants: mpsc::UnboundedSender<QueuedGrant>,
    #[cfg(all(test, unix))]
    pub(crate) pending: PendingGrants,
}

/// A grant on its way to `drive_card_cadence`.
pub(crate) struct QueuedGrant {
    grant: TrustGranted,
    #[cfg(all(test, unix))]
    _pending: PendingGrant,
}

impl TrustObserver for CadenceTrustObserver {
    fn granted(&self, event: TrustGranted) {
        let queued = QueuedGrant {
            grant: event.clone(),
            #[cfg(all(test, unix))]
            _pending: self.pending.queue(),
        };
        // A closed queue means the node has stopped; nothing is fetched any more.
        let _ = self.grants.send(queued);
        self.inner.granted(event);
    }

    fn revoked(&self, event: TrustRevoked) {
        self.inner.revoked(event);
    }
}

/// Lifts this session's card-fetch stops, in memory and on disk, for every user and
/// session another session on this config dir changed the trust of, as the shared trust
/// list's reload reports it: their grant, revoke, forget, block or unblock is a trust
/// change like one made here. Run on the async runtime when there is one, since the
/// store reports from inside whatever read reloaded it.
pub(crate) struct CardStopsOnSiblingTrust(pub(crate) Weak<MeshRuntime>);

impl SiblingTrustSink for CardStopsOnSiblingTrust {
    fn trust_changed_elsewhere(&self, changes: &TrustChanges) {
        let runtime = self.0.clone();
        let changes = changes.clone();
        let lift = move || {
            if let Some(runtime) = runtime.upgrade() {
                runtime.lift_card_stops(&changes);
            }
        };
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn(async move { lift() });
            }
            Err(_) => lift(),
        }
    }
}

/// What `drive_card_cadence` drives: the node's cadence, the fetch it starts and the
/// sessions a grant covers. The node is the one host; a test stands in for it to watch
/// what the driver asks for on a paused clock.
pub(crate) trait CadenceHost: Send + Sync + 'static {
    fn cadence(&self) -> &CardCadence;
    fn fetch(self: &Arc<Self>, destination: &str, trigger: CardTrigger);
    fn covered_by(&self, grant: &TrustGranted) -> Vec<String>;
}

impl CadenceHost for MeshRuntime {
    fn cadence(&self) -> &CardCadence {
        self.card_cadence()
    }

    fn fetch(self: &Arc<Self>, destination: &str, trigger: CardTrigger) {
        self.consider_card_fetch(destination, trigger);
    }

    fn covered_by(&self, grant: &TrustGranted) -> Vec<String> {
        self.sessions_a_grant_covers(&grant.identity_hash, grant.destination_hash.as_deref())
    }
}

/// Turns each grant into a background card fetch of every session it covers that the
/// peer table holds: the one destination of a destination grant, every session of the
/// identity for an identity grant. Fires each fetch the interval deferred once it is due.
pub(crate) async fn drive_card_cadence<H: CadenceHost>(
    mut grants: mpsc::UnboundedReceiver<QueuedGrant>,
    runtime: Weak<H>,
    cancel: CancellationToken,
) {
    let Some(deferred_changed) = runtime
        .upgrade()
        .map(|runtime| runtime.cadence().deferred_changed.clone())
    else {
        return;
    };
    loop {
        // A runtime that is gone has nothing due; its stop cancels this loop.
        let due_in = runtime
            .upgrade()
            .and_then(|runtime| runtime.cadence().next_due_in());
        let grant = tokio::select! {
            () = cancel.cancelled() => break,
            () = deferred_changed.notified() => continue,
            () = tokio::time::sleep(due_in.unwrap_or_default()), if due_in.is_some() => {
                let Some(runtime) = runtime.upgrade() else {
                    break;
                };
                for (destination, trigger) in runtime.cadence().take_due() {
                    debug!(
                        "Mesh background status card for {} ({trigger:?}): the interval has lapsed, asking now",
                        short(&destination)
                    );
                    runtime.fetch(&destination, trigger);
                }
                continue;
            }
            grant = grants.recv() => match grant {
                Some(grant) => grant,
                None => break,
            },
        };
        let Some(runtime) = runtime.upgrade() else {
            break;
        };
        for destination in runtime.covered_by(&grant.grant) {
            runtime.fetch(&destination, CardTrigger::Granted);
        }
    }
}

impl MeshRuntime {
    /// The sessions a grant covers: its one destination, or every session of `identity`
    /// the peer table holds when it names none. A session the peer table does not hold
    /// is not asked for its card.
    fn sessions_a_grant_covers(&self, identity: &str, destination: Option<&str>) -> Vec<String> {
        match destination {
            Some(destination) => vec![destination.to_string()],
            None => self
                .peers()
                .snapshot()
                .into_iter()
                .filter(|row| row.identity_hash == identity)
                .map(|row| row.destination_hash)
                .collect(),
        }
    }

    /// The owner granted trust with `.mesh access trust`: one background card fetch to
    /// `destination`, or to every session of `identity` the peer table holds when no
    /// destination is named, whether or not they ever served this node. A session the
    /// peer table does not hold, or one with no known path, is not asked.
    pub(crate) fn fetch_cards_after_owner_grant(
        self: &Arc<Self>,
        identity: &str,
        destination: Option<&str>,
    ) {
        for destination in self.sessions_a_grant_covers(identity, destination) {
            self.consider_card_fetch(&destination, CardTrigger::OwnerGranted);
        }
    }

    /// The owner forgot `identity`: every session of it the peer table holds starts the
    /// background card fetch afresh, its refusal stop cleared from the disk too. Done in
    /// the forget itself rather than by a trust event, so a re-trust run right after it
    /// finds the reset made.
    pub(crate) fn forget_card_cadence(&self, identity: &str) {
        for row in self.peers().snapshot() {
            if row.identity_hash.eq_ignore_ascii_case(identity) {
                self.card_cadence().forget(&row.destination_hash);
            }
        }
    }

    /// Lifts the card-fetch stop of every session `changes` names and of every session
    /// of a user it names that the peer table holds.
    pub(crate) fn lift_card_stops(&self, changes: &TrustChanges) {
        let cadence = self.card_cadence();
        for destination in &changes.destinations {
            cadence.lift(destination);
        }
        for row in self.peers().snapshot() {
            if changes
                .identities
                .iter()
                .any(|identity| identity.eq_ignore_ascii_case(&row.identity_hash))
            {
                cadence.lift(&row.destination_hash);
            }
        }
        debug!(
            "Mesh background status card: another session changed the trust of {} user(s) and {} session(s); their stops are lifted",
            changes.identities.len(),
            changes.destinations.len()
        );
    }

    /// Asks the session at `destination` for its card in the background when the cadence
    /// allows: the peer table holds it, it has not said it left (unless it was just heard
    /// again, which a path response does without lifting the mark), this node trusts it,
    /// and `CardCadence::admit` agrees. The fetch waits for one of `STATUS_MAX_CONCURRENCY`
    /// permits and asks the network for no path before linking, though a link that fails
    /// may drop its path and ask once, holding the permit meanwhile. It never sends a
    /// `/knock` of its own (a peer that no longer trusts this session files the refused
    /// request as a knock, which is why a refusal stops the cadence); it says nothing above
    /// the debug log.
    /// Returns the fetch's task, which a caller may drop.
    pub(crate) fn consider_card_fetch(
        self: &Arc<Self>,
        destination: &str,
        trigger: CardTrigger,
    ) -> Option<JoinHandle<()>> {
        let peer = self.peers().get(destination)?;
        if (peer.left_at.is_some() && trigger != CardTrigger::Reheard)
            || self
                .trust()
                .authorize(&peer.identity_hash, destination)
                .decision
                != Decision::Allow
        {
            return None;
        }
        let cadence = self.card_cadence();
        let served = self.peers().served_recently(destination);
        // A session of yours on this computer is named from the session registry, not a
        // card, so being heard asks it only when it served this node; an unserved
        // hearing is still noted, so it counts once per run as any other. One of yours on
        // another computer is not in the registry and is asked as any trusted session.
        if trigger == CardTrigger::Heard
            && !served
            && peer.identity_hash.eq_ignore_ascii_case(self.fingerprint())
            && {
                let registry = self.registered_sessions();
                registry.running.contains_key(destination)
                    || registry.gone.contains_key(destination)
            }
        {
            self.card_cadence().note_heard(destination);
            return None;
        }
        if !cadence.admit(destination, trigger, served) {
            return None;
        }
        let runtime = Arc::downgrade(self);
        let destination = destination.to_string();
        let permits = cadence.permits.clone();
        let cancel = self.cancellation_token();
        #[cfg(all(test, unix))]
        let running = cadence.start_running(&destination);
        Some(tokio::spawn(async move {
            // Moved into the task, so the fetch counts as running until the task ends.
            #[cfg(all(test, unix))]
            let _running = running;
            tokio::select! {
                () = cancel.cancelled() => {}
                () = async {
                    let Ok(_permit) = permits.acquire_owned().await else {
                        return;
                    };
                    if let Some(runtime) = runtime.upgrade() {
                        runtime.fetch_card_in_background(&destination, trigger).await;
                    }
                } => {}
            }
        }))
    }

    /// One background fetch. A refusal that came back after the session contacted this
    /// node is out of date, so the session is asked once more as the contact would have
    /// asked it.
    async fn fetch_card_in_background(self: &Arc<Self>, destination: &str, trigger: CardTrigger) {
        let dest8 = short(destination);
        if !self.path_known(destination).await {
            debug!("Mesh background status card for {dest8} ({trigger:?}) skipped: no path");
            self.card_cadence().sent_nothing(destination, trigger);
            return;
        }
        let Some(desc) = self.resolve_destination_cached(destination).await else {
            debug!("Mesh background status card for {dest8} ({trigger:?}) skipped: no route");
            self.card_cadence().sent_nothing(destination, trigger);
            return;
        };
        let route = Route::unasked(desc);
        let options = route.options(self.request_timeouts().raise(RequestOptions::default()));
        let asked_at = SystemTime::now();
        let result = self.fetch_status(&route.desc, options).await;
        let stopped = matches!(result, Err(StatusError::Declined(_)));
        let outcome = match &result {
            Ok(_) => "read",
            Err(StatusError::Declined(d)) => match d.kind() {
                DeclineKind::Refused => "refused",
                DeclineKind::Silent => "not answered",
            },
            Err(StatusError::NotServed(_)) => "not served",
            Err(StatusError::Malformed(_)) => "malformed",
            Err(StatusError::UnsupportedVersion { .. }) => "of an unsupported version",
            Err(StatusError::Transport(_)) => "not delivered",
        };
        debug!("Mesh background status card for {dest8} ({trigger:?}): {outcome}");
        if matches!(result, Err(StatusError::Transport(_))) {
            // The request never reached the session, as when its link never came up while
            // it was away, so the next hearing of it may ask at once; one that announced
            // while the request was out, as a session that restarted does, is asked now.
            self.card_cadence().unasked(destination);
            let heard_since = self
                .peers()
                .get(destination)
                .is_some_and(|peer| peer.last_seen >= asked_at);
            if heard_since {
                debug!(
                    "Mesh background status card for {dest8}: heard again while it was asked, asking again"
                );
                self.consider_card_fetch(destination, CardTrigger::Reheard);
            }
        }
        if stopped && !self.card_cadence().is_refused(destination) {
            debug!(
                "Mesh background status card for {dest8}: contacted while it was asked, asking again"
            );
            self.consider_card_fetch(destination, CardTrigger::Contacted);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::ordered_snapshot::observations::{
        arrivals_on, state_free_at_writes, wait_for_a_change_on,
    };

    const D: &str = "dddddddddddddddddddddddddddddddd";

    /// A store grant asks only a session that served this node; being heard, as the
    /// owner's own grant, asks one that never did, since only a session the trust list
    /// covers is ever considered.
    #[test]
    fn a_grant_asks_only_a_served_session_and_being_heard_or_the_owners_grant_asks_any() {
        let cadence = CardCadence::default();
        assert_eq!(
            cadence.permits.available_permits(),
            STATUS_MAX_CONCURRENCY,
            "background fetches share the status concurrency cap"
        );
        assert!(!cadence.admit(D, CardTrigger::Granted, false));
        assert!(
            cadence.admit(D, CardTrigger::Heard, false),
            "a covered session heard for the first time is asked though it never served"
        );
        assert!(
            !cadence.admit(D, CardTrigger::Granted, true),
            "within the interval of that ask"
        );
        cadence.advance(CARD_FETCH_MIN_INTERVAL);
        assert!(cadence.admit(D, CardTrigger::Granted, true));
        let other = "e".repeat(32);
        assert!(
            cadence.admit(&other, CardTrigger::OwnerGranted, false),
            "the owner's grant asks a session that never served this node"
        );
        assert!(
            !cadence.admit(&other, CardTrigger::OwnerGranted, false),
            "and only once per interval"
        );
        cadence.refused(&other);
        cadence.advance(CARD_FETCH_MIN_INTERVAL);
        assert!(
            !cadence.admit(&other, CardTrigger::Heard, true),
            "a refusal still stops the announces"
        );
        assert!(
            cadence.admit(&other, CardTrigger::OwnerGranted, false),
            "the owner's grant lifts the refusal and asks again after the interval"
        );
        assert!(!cadence.is_refused(&other));
        cadence.unasked(&other);
        assert!(
            cadence.admit(&other, CardTrigger::OwnerGranted, false),
            "a fetch that sent nothing gives its interval back"
        );
    }

    /// A first path response keeps the served gate: an unserved session is not asked on
    /// it and its next announce is still the first hearing, which asks it; a served one
    /// is asked on the path response.
    #[test]
    fn a_first_path_response_asks_only_a_session_that_served_this_node() {
        let cadence = CardCadence::default();
        assert!(!cadence.admit(D, CardTrigger::Answered, false));
        assert!(
            cadence.admit(D, CardTrigger::Heard, false),
            "the announce after the path response is the first hearing"
        );
        assert!(!cadence.admit(D, CardTrigger::Heard, false), "and only it");
        let served = "e".repeat(32);
        assert!(cadence.admit(&served, CardTrigger::Answered, true));
    }

    /// A first hearing whose fetch found no path gives the hearing back, so the next
    /// announce asks; one that went out does not.
    #[test]
    fn a_first_hearing_that_sent_nothing_asks_again_on_the_next_announce() {
        let cadence = CardCadence::default();
        assert!(cadence.admit(D, CardTrigger::Heard, false));
        cadence.sent_nothing(D, CardTrigger::Heard);
        assert!(cadence.admit(D, CardTrigger::Heard, false));
        assert!(
            !cadence.admit(D, CardTrigger::Heard, false),
            "it went out this time"
        );
    }

    /// Stands in for the node under `drive_card_cadence`, recording each fetch it asks
    /// for and when.
    #[derive(Default)]
    struct RecordingHost {
        cadence: CardCadence,
        fetched: parking_lot::Mutex<Vec<(String, CardTrigger, Instant)>>,
    }

    impl CadenceHost for RecordingHost {
        fn cadence(&self) -> &CardCadence {
            &self.cadence
        }

        fn fetch(self: &Arc<Self>, destination: &str, trigger: CardTrigger) {
            self.fetched
                .lock()
                .push((destination.to_string(), trigger, Instant::now()));
        }

        fn covered_by(&self, _grant: &TrustGranted) -> Vec<String> {
            Vec::new()
        }
    }

    /// The driver on a paused clock: a session heard again 95 s after its card was
    /// fetched is deferred; the driver wakes, sleeps until the interval lapses and asks
    /// once then, not a second before, and never again while nothing new is deferred.
    #[tokio::test(start_paused = true)]
    async fn the_driver_asks_a_deferred_fetch_once_when_the_interval_lapses() {
        let host = Arc::new(RecordingHost::default());
        let fetched_at = Instant::now();
        assert!(host.cadence.admit(D, CardTrigger::Reheard, true));
        tokio::time::advance(Duration::from_secs(95)).await;
        assert!(
            !host.cadence.admit(D, CardTrigger::Reheard, true),
            "deferred"
        );
        let (_grants, grants_rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let driver = tokio::spawn(drive_card_cadence(
            grants_rx,
            Arc::downgrade(&host),
            cancel.clone(),
        ));

        let due = fetched_at + CARD_FETCH_MIN_INTERVAL;
        tokio::time::sleep_until(due - Duration::from_secs(1)).await;
        assert!(
            host.fetched.lock().is_empty(),
            "nothing before the interval"
        );
        tokio::time::sleep(Duration::from_secs(2)).await;
        {
            let fetched = host.fetched.lock();
            assert_eq!(fetched.len(), 1, "{:?}", fetched.len());
            assert_eq!(
                (fetched[0].0.as_str(), fetched[0].1),
                (D, CardTrigger::Reheard)
            );
            assert!(fetched[0].2 >= due);
        }
        tokio::time::sleep(CARD_FETCH_MIN_INTERVAL * 3).await;
        assert_eq!(host.fetched.lock().len(), 1, "one fetch per deferral");
        cancel.cancel();
        driver.await.unwrap();
    }

    /// A grant counts as a fetch that may be running from the moment the trust store
    /// queues it until the driver has handled it, even one that covers no session, and
    /// a grant queued after the driver stopped is not counted at all.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_queued_grant_counts_as_a_running_fetch_until_the_driver_handles_it() {
        struct Unobserved;
        impl TrustObserver for Unobserved {
            fn granted(&self, _: TrustGranted) {}
            fn revoked(&self, _: TrustRevoked) {}
        }
        let pending = PendingGrants::default();
        let host = Arc::new(RecordingHost {
            cadence: CardCadence::default().with_pending_grants(pending.clone()),
            fetched: parking_lot::Mutex::default(),
        });
        let (grants, grants_rx) = mpsc::unbounded_channel();
        let observer = CadenceTrustObserver {
            inner: Arc::new(Unobserved),
            grants,
            pending,
        };
        let grant = TrustGranted {
            tier: crate::mesh::trust::Tier::Destination,
            identity_hash: "ab".repeat(16),
            destination_hash: Some(D.to_string()),
        };

        observer.granted(grant.clone());
        assert!(host.cadence.fetch_running(D), "queued, not yet handled");
        let cancel = CancellationToken::new();
        let driver = tokio::spawn(drive_card_cadence(
            grants_rx,
            Arc::downgrade(&host),
            cancel.clone(),
        ));
        tokio::time::timeout(Duration::from_secs(5), async {
            while host.cadence.fetch_running(D) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the driver handled the grant, which covers no session here");

        cancel.cancel();
        driver.await.unwrap();
        observer.granted(grant);
        assert!(!host.cadence.fetch_running(D), "the queue is closed");
    }

    #[test]
    fn only_the_first_announce_heard_in_a_run_counts() {
        let cadence = CardCadence::default();
        assert!(cadence.admit(D, CardTrigger::Heard, true));
        for _ in 0..12 {
            cadence.advance(CARD_FETCH_MIN_INTERVAL);
            assert!(!cadence.admit(D, CardTrigger::Heard, true));
        }
    }

    #[test]
    fn a_destination_is_asked_at_most_once_per_interval() {
        let cadence = CardCadence::default();
        assert!(cadence.admit(D, CardTrigger::Granted, true));
        assert!(!cadence.admit(D, CardTrigger::Granted, true));
        cadence.advance(CARD_FETCH_MIN_INTERVAL - Duration::from_secs(1));
        assert!(!cadence.admit(D, CardTrigger::Granted, true));
        cadence.advance(Duration::from_secs(1));
        assert!(cadence.admit(D, CardTrigger::Granted, true));
        assert!(
            cadence.admit(&"e".repeat(32), CardTrigger::Granted, true),
            "the interval is per destination"
        );
    }

    /// A session heard again is asked whether or not it served this node, once per
    /// interval however often it is heard again, and never past a refusal.
    #[test]
    fn a_session_heard_again_is_asked_once_per_interval() {
        let cadence = CardCadence::default();
        assert!(cadence.admit(D, CardTrigger::Reheard, false));
        assert!(cadence.heard_in_run(D));
        assert!(
            !cadence.admit(D, CardTrigger::Reheard, false),
            "a second re-hear inside the interval asks nothing"
        );
        assert!(!cadence.admit(D, CardTrigger::Heard, true));
        cadence.advance(CARD_FETCH_MIN_INTERVAL);
        assert!(cadence.admit(D, CardTrigger::Reheard, false));
        cadence.refused(D);
        cadence.advance(CARD_FETCH_MIN_INTERVAL);
        assert!(!cadence.admit(D, CardTrigger::Reheard, false));
    }

    /// The case a restart under new names makes: the session is fetched, then heard
    /// again 95 s later. The fetch the interval holds back goes out when it lapses, at
    /// t0 + 600 s, not sooner, and once.
    #[test]
    fn a_reheard_inside_the_interval_is_fetched_once_when_it_lapses() {
        let cadence = CardCadence::default();
        assert!(cadence.admit(D, CardTrigger::Granted, true));
        cadence.advance(Duration::from_secs(95));
        assert!(!cadence.admit(D, CardTrigger::Reheard, false));
        let due_in = cadence.next_due_in().expect("the fetch is deferred");
        assert!(
            due_in <= Duration::from_secs(505) && due_in > Duration::from_secs(504),
            "due at t0 + 600 s: {due_in:?}"
        );
        cadence.advance(CARD_FETCH_MIN_INTERVAL - Duration::from_secs(96));
        assert!(cadence.take_due().is_empty(), "not due a second early");
        cadence.advance(Duration::from_secs(1));
        let due = cadence.take_due();
        assert_eq!(due, [(D.to_string(), CardTrigger::Reheard)]);
        assert!(cadence.admit(&due[0].0, due[0].1, false));
        assert!(cadence.take_due().is_empty(), "it fires once");
        assert_eq!(cadence.next_due_in(), None);
    }

    /// One deferred fetch per destination: a later trigger replaces it, a fetch that
    /// goes out in the meantime or a refusal drops it, and so does the session leaving.
    #[test]
    fn a_deferred_fetch_is_replaced_by_a_later_trigger_and_dropped_by_a_refusal_or_a_leave() {
        let cadence = CardCadence::default();
        assert!(cadence.admit(D, CardTrigger::Reheard, false));
        assert!(!cadence.admit(D, CardTrigger::Reheard, false));
        assert!(!cadence.admit(D, CardTrigger::OwnerGranted, false));
        assert!(
            !cadence.admit(D, CardTrigger::Heard, true),
            "a first hearing is not deferred and leaves the deferred fetch as it is"
        );
        cadence.advance(CARD_FETCH_MIN_INTERVAL);
        assert_eq!(
            cadence.take_due(),
            [(D.to_string(), CardTrigger::OwnerGranted)]
        );

        assert!(cadence.admit(D, CardTrigger::OwnerGranted, false));
        assert!(!cadence.admit(D, CardTrigger::Reheard, false));
        cadence.refused(D);
        cadence.advance(CARD_FETCH_MIN_INTERVAL);
        assert!(cadence.take_due().is_empty(), "a refusal drops it");

        let other = "e".repeat(32);
        assert!(cadence.admit(&other, CardTrigger::Reheard, false));
        assert!(!cadence.admit(&other, CardTrigger::Reheard, false));
        cadence.drop_deferred(&other);
        cadence.advance(CARD_FETCH_MIN_INTERVAL);
        assert!(cadence.take_due().is_empty(), "a leave drops it");

        assert!(cadence.admit(&other, CardTrigger::Reheard, false));
        assert!(!cadence.admit(&other, CardTrigger::Reheard, false));
        cadence.advance(CARD_FETCH_MIN_INTERVAL);
        assert!(
            cadence.admit(&other, CardTrigger::Reheard, false),
            "a fetch that goes out once the interval lapses"
        );
        assert!(
            cadence.take_due().is_empty(),
            "takes the deferred one's place"
        );
    }

    #[test]
    fn a_refusal_stops_the_cadence_until_the_trust_changes_or_the_owner_asks() {
        let cadence = CardCadence::default();
        cadence.refused(D);
        assert!(!cadence.admit(D, CardTrigger::Heard, true));
        for _ in 0..6 {
            cadence.advance(CARD_FETCH_MIN_INTERVAL);
            assert!(!cadence.admit(D, CardTrigger::Heard, true));
        }
        cadence.lift(D);
        assert!(!cadence.is_refused(D));
        cadence.refused(D);
        assert!(
            cadence.admit(D, CardTrigger::Granted, true),
            "a grant on this side is a trust change and lifts the refusal"
        );
        assert!(!cadence.is_refused(D));
    }

    /// A contact asks a session that never served this node, at once when it lifts a
    /// refusal and within the interval otherwise.
    #[test]
    fn a_contact_that_lifts_a_refusal_asks_at_once_and_otherwise_keeps_the_interval() {
        let cadence = CardCadence::default();
        assert!(cadence.admit(D, CardTrigger::OwnerGranted, false));
        cadence.refused(D);
        assert!(
            cadence.admit(D, CardTrigger::Contacted, false),
            "the refused ask brought no card, so the contact asks at once"
        );
        assert!(!cadence.is_refused(D));
        assert!(
            !cadence.admit(D, CardTrigger::Contacted, false),
            "with no refusal to lift the interval holds"
        );
        cadence.advance(CARD_FETCH_MIN_INTERVAL);
        assert!(cadence.admit(D, CardTrigger::Contacted, false));
    }

    /// A session that refuses every ask but keeps contacting this node skips the interval
    /// once, then costs one fetch per interval like any other.
    #[test]
    fn a_contact_skips_the_interval_once_per_interval() {
        let cadence = CardCadence::default();
        assert!(cadence.admit(D, CardTrigger::OwnerGranted, false));
        cadence.refused(D);
        assert!(cadence.admit(D, CardTrigger::Contacted, false));
        cadence.refused(D);
        assert!(
            !cadence.admit(D, CardTrigger::Contacted, false),
            "a second refusal within the interval is not skipped past"
        );
        assert!(!cadence.is_refused(D), "the contact still lifts the stop");
        cadence.refused(D);
        cadence.advance(CARD_FETCH_MIN_INTERVAL);
        assert!(cadence.admit(D, CardTrigger::Contacted, false));
        cadence.refused(D);
        assert!(!cadence.admit(D, CardTrigger::Contacted, false));
    }

    /// A contact that comes while an ask is still waiting for its answer finds no stop to
    /// lift and the interval taken; when that ask comes back refused, the refusal predates
    /// the contact, so no stop is set and the session is asked again at once, once per
    /// interval.
    #[test]
    fn a_contact_during_an_ask_outdates_its_refusal() {
        let cadence = CardCadence::default();
        assert!(cadence.admit(D, CardTrigger::OwnerGranted, false));
        cadence.advance(Duration::from_secs(1));
        assert!(!cadence.admit(D, CardTrigger::Contacted, false));
        cadence.advance(Duration::from_secs(1));
        assert!(cadence.refused(D), "the caller may ask again");
        assert!(!cadence.is_refused(D));
        assert!(cadence.admit(D, CardTrigger::Contacted, false));
        cadence.advance(Duration::from_secs(1));
        assert!(!cadence.admit(D, CardTrigger::Contacted, false));
        cadence.advance(Duration::from_secs(1));
        assert!(!cadence.refused(D), "the skip is spent for this interval");
        assert!(cadence.is_refused(D));
        assert!(
            !cadence.refused(&"e".repeat(32)),
            "an ask with no contact since stops"
        );
    }

    #[test]
    fn forget_leaves_a_destination_never_asked_heard_or_refused() {
        let cadence = CardCadence::default();
        assert!(cadence.admit(D, CardTrigger::Heard, true));
        cadence.refused(D);
        cadence.forget(D);
        assert!(!cadence.is_refused(D));
        assert!(cadence.admit(D, CardTrigger::Heard, true));
    }

    /// A cadence loaded from a file writes every change of its refusals back, and one
    /// loaded later starts with them.
    #[test]
    fn a_persisted_cadence_keeps_its_refusals_on_disk() {
        let tmp = crate::mesh::test_support::TempDir::new("card-cadence-persisted");
        let path = crate::mesh::card_refusals::card_refusals_path(&tmp.path, "instance");
        let cadence = CardCadence::persisted(path.clone()).unwrap();
        assert!(!path.exists(), "nothing is written before a refusal");
        cadence.refused(D);
        assert!(CardCadence::persisted(path.clone()).unwrap().is_refused(D));
        for clear in [
            CardCadence::lift as fn(&CardCadence, &str),
            CardCadence::forget,
            |cadence, destination| {
                cadence.admit(destination, CardTrigger::Granted, true);
            },
            |cadence, destination| {
                cadence.admit(destination, CardTrigger::Contacted, false);
            },
        ] {
            cadence.refused(D);
            clear(&cadence, D);
            assert!(!CardCadence::persisted(path.clone()).unwrap().is_refused(D));
        }
    }

    /// The refusals are written once the cadence's state is let go, so a slow disk
    /// holds up no admission; each change still reaches the file.
    #[test]
    fn the_refusals_are_written_with_the_cadence_unlocked() {
        let tmp = crate::mesh::test_support::TempDir::new("card-cadence-save-unlocked");
        let path = crate::mesh::card_refusals::card_refusals_path(&tmp.path, "instance");
        let cadence = CardCadence::persisted(path.clone()).unwrap();
        cadence.refused(D);
        assert!(CardCadence::persisted(path.clone()).unwrap().is_refused(D));
        cadence.admit(D, CardTrigger::Granted, true);
        assert!(!CardCadence::persisted(path.clone()).unwrap().is_refused(D));

        assert_eq!(state_free_at_writes(&path), [true, true]);
    }

    /// A change waiting for another's refusals write to finish holds nothing a reader
    /// needs: the reader gets the state at once, and the waiting change still reaches
    /// the file once the first write is done.
    #[test]
    fn a_writer_waiting_on_another_write_leaves_the_cadence_to_readers() {
        let tmp = crate::mesh::test_support::TempDir::new("card-cadence-two-writers");
        let path = crate::mesh::card_refusals::card_refusals_path(&tmp.path, "instance");
        let cadence = CardCadence::persisted(path.clone()).unwrap();
        let wait = Duration::from_secs(2);
        let since = arrivals_on(&path);
        let first_write = cadence.state.order_for_test().lock();
        std::thread::scope(|scope| {
            let second = scope.spawn(|| cadence.refused(D));
            wait_for_a_change_on(&path, since, wait);
            let reader_free = cadence.state.state_for_test().try_lock_for(wait).is_some();
            drop(first_write);
            assert!(
                reader_free,
                "a reader waited behind a writer queued for the disk"
            );
            assert!(!second.join().unwrap());
        });
        assert_eq!(state_free_at_writes(&path), [true]);
        assert!(CardCadence::persisted(path).unwrap().is_refused(D));
    }

    /// A hearing changes nothing that is written, so it never queues behind a refusals
    /// write.
    #[test]
    fn a_hearing_never_waits_on_a_refusals_write() {
        let tmp = crate::mesh::test_support::TempDir::new("card-cadence-hearing-unordered");
        let path = crate::mesh::card_refusals::card_refusals_path(&tmp.path, "instance");
        let cadence = CardCadence::persisted(path.clone()).unwrap();
        let wait = Duration::from_secs(2);
        let destinations = [D.to_string(), "e".repeat(32), "f".repeat(32)];
        let triggers = [
            CardTrigger::Heard,
            CardTrigger::Answered,
            CardTrigger::Reheard,
        ];
        let (admitted_tx, admitted_rx) = std::sync::mpsc::channel();
        let writing = cadence.state.order_for_test().lock();
        let admitted: Vec<_> = std::thread::scope(|scope| {
            for (destination, trigger) in destinations.iter().zip(triggers) {
                let (cadence, admitted_tx) = (&cadence, admitted_tx.clone());
                scope.spawn(move || {
                    let admitted = cadence.admit(destination, trigger, true);
                    admitted_tx.send((trigger, admitted)).unwrap();
                });
            }
            let admitted = triggers
                .iter()
                .map(|_| admitted_rx.recv_timeout(wait))
                .collect();
            drop(writing);
            admitted
        });
        assert!(
            admitted
                .iter()
                .all(|admitted| matches!(admitted, Ok((_, true)))),
            "a hearing waited on a refusals write: {admitted:?}"
        );
        assert!(
            state_free_at_writes(&path).is_empty(),
            "a hearing wrote the refusals"
        );
        cadence.refused(D);
        assert_eq!(
            state_free_at_writes(&path),
            [true],
            "a write is recorded under this path"
        );
    }

    /// The stops of sessions no longer known are dropped, on disk too, and the others
    /// kept; a prune that drops nothing writes nothing.
    #[test]
    fn the_stops_of_sessions_no_longer_known_are_pruned() {
        let tmp = crate::mesh::test_support::TempDir::new("card-cadence-prune");
        let path = crate::mesh::card_refusals::card_refusals_path(&tmp.path, "instance");
        let cadence = CardCadence::persisted(path.clone()).unwrap();
        let kept = "e".repeat(32);
        cadence.refused(D);
        cadence.refused(&kept);

        cadence.prune_refusals(|destination| destination == kept);

        assert!(!cadence.is_refused(D));
        assert!(cadence.is_refused(&kept));
        assert_eq!(load_card_refusals(&path).unwrap().to_vec(), [kept.as_str()]);
        let writes = state_free_at_writes(&path).len();
        assert_eq!(
            writes, 3,
            "the two refusals and the prune are recorded under this path"
        );
        cadence.prune_refusals(|_| true);
        assert_eq!(state_free_at_writes(&path).len(), writes);
    }

    #[test]
    fn the_refusals_are_written_as_pretty_json() {
        let tmp = crate::mesh::test_support::TempDir::new("card-cadence-bytes");
        let path = crate::mesh::card_refusals::card_refusals_path(&tmp.path, "instance");
        let cadence = CardCadence::persisted(path.clone()).unwrap();

        cadence.refused(D);
        cadence.refused("e-1");

        assert_eq!(
            std::fs::read(&path).unwrap(),
            b"{\n  \"version\": 1,\n  \"refused\": [\n    \"dddddddddddddddddddddddddddddddd\",\n    \"e-1\"\n  ]\n}"
        );
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial(umask)]
    fn the_refusals_written_by_the_cadence_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let _umask = crate::testing::UmaskGuard::zero();
        let tmp = crate::mesh::test_support::TempDir::new("card-cadence-owner-only");
        let path = crate::mesh::card_refusals::card_refusals_path(&tmp.path, "instance");
        let cadence = CardCadence::persisted(path.clone()).unwrap();

        cadence.refused(D);

        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    /// Only a change to the refusals writes them: a stop already held, a lift, forget,
    /// grant or contact with no stop to drop, and a refusal outdated by a contact leave
    /// the file alone.
    #[test]
    fn a_change_that_leaves_the_refusals_as_they_were_writes_nothing() {
        let tmp = crate::mesh::test_support::TempDir::new("card-cadence-unchanged");
        let path = crate::mesh::card_refusals::card_refusals_path(&tmp.path, "instance");
        let cadence = CardCadence::persisted(path.clone()).unwrap();
        let other = "e".repeat(32);
        cadence.refused(D);
        std::fs::remove_file(&path).unwrap();

        cadence.refused(D);
        cadence.lift(&other);
        cadence.forget(&other);
        cadence.admit(&other, CardTrigger::Granted, true);
        cadence.admit(&other, CardTrigger::Contacted, false);
        cadence.admit(&other, CardTrigger::Heard, true);
        cadence.admit(&other, CardTrigger::Reheard, true);
        cadence.admit(&other, CardTrigger::Answered, true);
        cadence.advance(Duration::from_secs(1));
        cadence.admit(&other, CardTrigger::Contacted, false);
        cadence.advance(Duration::from_secs(1));
        assert!(cadence.refused(&other), "the contact outdates the refusal");
        cadence.prune_refusals(|_| true);

        assert!(!path.exists(), "nothing changed, so nothing is written");
        assert!(cadence.is_refused(D));
        assert!(!cadence.is_refused(&other));
    }

    /// A failed refusals write is only warned about; the stop holds for this run.
    #[test]
    fn a_failed_refusals_write_is_warned_about_and_the_stop_kept() {
        crate::testing::install_log_collector();
        let tmp = crate::mesh::test_support::TempDir::new("card-cadence-write-fails");
        let path = crate::mesh::card_refusals::card_refusals_path(&tmp.path, "instance");
        let cadence = CardCadence::persisted(path.clone()).unwrap();
        std::fs::create_dir_all(&path).unwrap();

        cadence.refused(D);

        assert!(cadence.is_refused(D));
        let path_text = path.display().to_string();
        let warns = crate::testing::warn_snapshot();
        assert!(
            warns.iter().any(|message| message.starts_with(&format!(
                "Failed to persist mesh card-refusal list: Failed to write '{path_text}': "
            ))),
            "no warning names {path_text}; captured: {warns:#?}"
        );
    }

    /// The stops are capped as the sent threads are: past the cap the oldest goes
    /// first, and a session stopped again moves to the newest end.
    #[test]
    fn the_stops_are_capped_dropping_the_oldest_first() {
        use crate::mesh::card_refusals::CARD_REFUSALS_MAX_ENTRIES;

        let cadence = CardCadence::default();
        let destination = |index: usize| format!("{index:032x}");
        for index in 0..CARD_REFUSALS_MAX_ENTRIES {
            cadence.refused(&destination(index));
        }
        cadence.lift(&destination(0));
        cadence.refused(&destination(0));
        cadence.refused(&destination(CARD_REFUSALS_MAX_ENTRIES));

        assert!(
            cadence.is_refused(&destination(0)),
            "stopped again, so newest"
        );
        assert!(!cadence.is_refused(&destination(1)), "the oldest went");
        for index in 2..=CARD_REFUSALS_MAX_ENTRIES {
            assert!(cadence.is_refused(&destination(index)), "{index}");
        }
    }

    /// One call on a cadence for `D`, so two cadences can be driven alike.
    #[derive(Clone, Copy)]
    enum Step {
        Admit(CardTrigger, bool),
        Refused,
        TakeDue,
        Advance(Duration),
    }

    #[derive(Debug, PartialEq)]
    enum Seen {
        Admitted(bool),
        Refused(bool),
        Due(Vec<(String, CardTrigger)>),
        Waited,
    }

    /// What `step` returned, and whether `D` is stopped after it.
    fn apply(cadence: &CardCadence, step: Step) -> (Seen, bool) {
        let seen = match step {
            Step::Admit(trigger, served) => Seen::Admitted(cadence.admit(D, trigger, served)),
            Step::Refused => Seen::Refused(cadence.refused(D)),
            Step::TakeDue => {
                let mut due = cadence.take_due();
                due.sort_by(|a, b| a.0.cmp(&b.0));
                Seen::Due(due)
            }
            Step::Advance(by) => {
                cadence.advance(by);
                Seen::Waited
            }
        };
        (seen, cadence.is_refused(D))
    }

    /// Ends with an ask newer than the last contact, an older contact skip and a
    /// deferred fetch, and no stop.
    const ASKED_AFTER_CONTACT: &[Step] = &[
        Step::Admit(CardTrigger::Heard, false),
        Step::Advance(Duration::from_secs(30)),
        Step::Admit(CardTrigger::Contacted, false),
        Step::Admit(CardTrigger::Reheard, false),
        Step::Admit(CardTrigger::OwnerGranted, false),
        Step::Refused,
        Step::Admit(CardTrigger::Granted, true),
        Step::Advance(Duration::from_secs(10)),
        Step::Admit(CardTrigger::Reheard, false),
        Step::Advance(CARD_FETCH_MIN_INTERVAL),
        Step::TakeDue,
        Step::Admit(CardTrigger::Reheard, false),
        Step::Advance(Duration::from_secs(5)),
        Step::Admit(CardTrigger::OwnerGranted, false),
    ];

    /// Ends with a contact that came while the last ask was waiting for its answer.
    const CONTACTED_DURING_ASK: &[Step] = &[
        Step::Admit(CardTrigger::OwnerGranted, false),
        Step::Advance(Duration::from_secs(1)),
        Step::Admit(CardTrigger::Contacted, false),
    ];

    /// Comes back contacting, refusing and heard, across the interval of the last ask.
    const RETURNS_CONTACTING: &[Step] = &[
        Step::TakeDue,
        Step::Admit(CardTrigger::Contacted, false),
        Step::Refused,
        Step::Admit(CardTrigger::Contacted, false),
        Step::Admit(CardTrigger::Granted, true),
        Step::Admit(CardTrigger::Reheard, false),
        Step::Advance(Duration::from_secs(1)),
        Step::TakeDue,
        Step::Admit(CardTrigger::Heard, false),
        Step::Admit(CardTrigger::Answered, true),
        Step::Advance(CARD_FETCH_MIN_INTERVAL),
        Step::TakeDue,
        Step::Admit(CardTrigger::OwnerGranted, false),
        Step::Refused,
        Step::Admit(CardTrigger::Contacted, false),
    ];

    /// Comes back asked on a grant and refusing it.
    const RETURNS_ASKED: &[Step] = &[
        Step::Admit(CardTrigger::Granted, true),
        Step::Admit(CardTrigger::Reheard, false),
        Step::TakeDue,
        Step::Refused,
        Step::Admit(CardTrigger::Contacted, false),
        Step::Admit(CardTrigger::Heard, false),
    ];

    /// Comes back refusing before anything asks it again.
    const RETURNS_REFUSING: &[Step] = &[
        Step::Refused,
        Step::Admit(CardTrigger::Contacted, false),
        Step::Refused,
        Step::Admit(CardTrigger::Granted, true),
        Step::Admit(CardTrigger::Reheard, false),
    ];

    /// Drives two cadences through `history`, lets `wait` pass, prunes one as if `D` had
    /// left the peer table, then replays `replay` on both; returns what the unpruned one
    /// saw, once it is known the pruned one saw the same, and what the pruned and the
    /// unpruned one held for `D` right after the prune.
    fn replay_after_a_prune(
        history: &[Step],
        wait: Duration,
        replay: &[Step],
    ) -> (Vec<(Seen, bool)>, Held, Held) {
        let (pruned, kept) = (CardCadence::default(), CardCadence::default());
        let drive = |steps: &[Step]| -> (Vec<_>, Vec<_>) {
            steps
                .iter()
                .map(|&step| (apply(&pruned, step), apply(&kept, step)))
                .unzip()
        };
        let (pruned_history, kept_history) = drive(history);
        assert_eq!(pruned_history, kept_history);
        assert!(!kept.is_refused(D), "the history leaves no stop to drop");
        pruned.advance(wait);
        kept.advance(wait);
        pruned.prune_refusals(|_| false);
        let (pruned_held, kept_held) = (held(&pruned, D), held(&kept, D));
        let (pruned_seen, kept_seen) = drive(replay);
        assert_eq!(pruned_seen, kept_seen);
        (kept_seen, pruned_held, kept_held)
    }

    /// A session that left the peer table and comes back, within the interval of its
    /// last ask, exactly at it or long after, meets the cadence as if no prune had run.
    /// Once that ask is as old as the interval the prune has forgotten it, so the
    /// replay runs on a cadence that lost it.
    #[test]
    fn a_returning_gone_session_is_asked_as_if_never_pruned() {
        let last_ask_at_interval = CARD_FETCH_MIN_INTERVAL - Duration::from_secs(5);
        for wait in [
            Duration::from_secs(500),
            last_ask_at_interval,
            CARD_FETCH_MIN_INTERVAL,
            CARD_FETCH_MIN_INTERVAL * 2,
        ] {
            for replay in [RETURNS_CONTACTING, RETURNS_ASKED, RETURNS_REFUSING] {
                let (_, pruned, kept) = replay_after_a_prune(ASKED_AFTER_CONTACT, wait, replay);
                assert_eq!(
                    pruned.last_asked.is_none(),
                    wait >= last_ask_at_interval,
                    "{wait:?}"
                );
                assert!(kept.last_asked.is_some(), "{wait:?}");
                let (_, pruned, _) = replay_after_a_prune(CONTACTED_DURING_ASK, wait, replay);
                assert!(pruned.last_asked.is_some(), "{wait:?}");
            }
        }
    }

    /// A refusal of an ask a contact came during is out of date however long ago that
    /// was, so a prune in between leaves it out of date.
    #[test]
    fn a_refusal_outdated_by_a_contact_stays_outdated_across_a_prune() {
        let (seen, _, _) = replay_after_a_prune(
            CONTACTED_DURING_ASK,
            CARD_FETCH_MIN_INTERVAL * 2,
            RETURNS_REFUSING,
        );
        assert_eq!(seen[0], (Seen::Refused(true), false));
    }

    #[derive(Debug, PartialEq)]
    struct Held {
        heard: bool,
        last_asked: Option<Instant>,
        contact_skipped: Option<Instant>,
        contacted: Option<Instant>,
        deferred: Option<(Instant, CardTrigger)>,
    }

    /// Everything the cadence holds for `destination` but its stop.
    fn held(cadence: &CardCadence, destination: &str) -> Held {
        cadence.state.read(|state| Held {
            heard: state.heard.contains(destination),
            last_asked: state.last_asked.get(destination).copied(),
            contact_skipped: state.contact_skipped.get(destination).copied(),
            contacted: state.contacted.get(destination).copied(),
            deferred: state.deferred.get(destination).copied(),
        })
    }

    /// A prune keeps what a gone session's return would still read: its ask and contact
    /// skip inside the interval, its hearing, contact and deferred fetch. With no stop
    /// to drop it writes nothing.
    #[test]
    fn a_prune_keeps_a_gone_sessions_recent_asks_and_writes_nothing() {
        let tmp = crate::mesh::test_support::TempDir::new("card-cadence-prune-keeps-recent");
        let path = crate::mesh::card_refusals::card_refusals_path(&tmp.path, "instance");
        let cadence = CardCadence::persisted(path.clone()).unwrap();
        assert!(cadence.admit(D, CardTrigger::Heard, false));
        cadence.advance(Duration::from_secs(1));
        assert!(!cadence.admit(D, CardTrigger::Contacted, false));
        cadence.advance(Duration::from_secs(1));
        assert!(cadence.refused(D));
        assert!(cadence.admit(D, CardTrigger::Granted, true));
        assert!(!cadence.admit(D, CardTrigger::Reheard, false));
        cadence.advance(CARD_FETCH_MIN_INTERVAL - Duration::from_secs(3));
        let before = held(&cadence, D);
        assert!(before.heard);
        assert!(before.last_asked.is_some() && before.contact_skipped.is_some());
        assert!(before.contacted.is_some() && before.deferred.is_some());
        let arrivals = arrivals_on(&path);

        cadence.prune_refusals(|_| false);

        assert_eq!(held(&cadence, D), before);
        assert!(!path.exists());
        assert!(state_free_at_writes(&path).is_empty());
        assert_eq!(arrivals_on(&path), arrivals);
    }

    /// `known` asks the peer table, which has a lock of its own, so the prune calls it
    /// with the cadence let go.
    #[test]
    fn a_prune_asks_known_with_the_cadence_unlocked() {
        let cadence = CardCadence::default();
        cadence.refused(D);
        let other = "e".repeat(32);
        assert!(cadence.admit(&other, CardTrigger::Heard, false));
        cadence.advance(CARD_FETCH_MIN_INTERVAL);
        let state_free = std::cell::RefCell::new(Vec::new());

        cadence.prune_refusals(|_| {
            state_free
                .borrow_mut()
                .push(cadence.state.state_for_test().try_lock().is_some());
            false
        });

        let state_free = state_free.into_inner();
        assert!(!state_free.is_empty());
        assert!(state_free.iter().all(|free| *free), "{state_free:?}");
    }

    /// A prune forgets a gone session's ask and contact skip once the interval has
    /// passed, as no decision reads them then, but keeps an ask a later contact came
    /// during, which `refused` still reads, and everything of a session still known.
    /// Nothing of this is written.
    #[test]
    fn a_prune_forgets_the_asks_of_a_gone_session_that_no_decision_reads() {
        let tmp = crate::mesh::test_support::TempDir::new("card-cadence-prune-inert");
        let path = crate::mesh::card_refusals::card_refusals_path(&tmp.path, "instance");
        let cadence = CardCadence::persisted(path.clone()).unwrap();
        let (known, contacted_during_ask) = ("e".repeat(32), "f".repeat(32));
        for destination in [D, known.as_str()] {
            assert!(cadence.admit(destination, CardTrigger::Heard, false));
            cadence.advance(Duration::from_secs(1));
            assert!(!cadence.admit(destination, CardTrigger::Contacted, false));
            cadence.advance(Duration::from_secs(1));
            assert!(cadence.refused(destination));
            assert!(cadence.admit(destination, CardTrigger::Granted, true));
            assert!(!cadence.admit(destination, CardTrigger::Reheard, false));
        }
        assert!(cadence.admit(&contacted_during_ask, CardTrigger::OwnerGranted, false));
        cadence.advance(Duration::from_secs(1));
        assert!(!cadence.admit(&contacted_during_ask, CardTrigger::Contacted, false));
        cadence.advance(CARD_FETCH_MIN_INTERVAL);
        let (gone_before, known_before, contacted_before) = (
            held(&cadence, D),
            held(&cadence, &known),
            held(&cadence, &contacted_during_ask),
        );
        assert!(gone_before.last_asked.is_some() && gone_before.contact_skipped.is_some());
        let arrivals = arrivals_on(&path);

        cadence.prune_refusals(|destination| destination == known);

        assert_eq!(
            held(&cadence, D),
            Held {
                last_asked: None,
                contact_skipped: None,
                ..gone_before
            }
        );
        assert_eq!(held(&cadence, &known), known_before);
        assert_eq!(held(&cadence, &contacted_during_ask), contacted_before);
        assert!(contacted_before.last_asked.is_some());
        assert!(!path.exists());
        assert!(state_free_at_writes(&path).is_empty());
        assert_eq!(arrivals_on(&path), arrivals);
    }

    /// One prune both drops a gone session's stop, with one write, and forgets the
    /// asks no decision reads of it and of another gone session holding no stop.
    #[test]
    fn a_prune_drops_the_stops_and_forgets_the_inert_asks_of_gone_sessions_alike() {
        let tmp = crate::mesh::test_support::TempDir::new("card-cadence-prune-both");
        let path = crate::mesh::card_refusals::card_refusals_path(&tmp.path, "instance");
        let cadence = CardCadence::persisted(path.clone()).unwrap();
        let (only_asked, known) = ("e".repeat(32), "f".repeat(32));
        assert!(cadence.admit(D, CardTrigger::Heard, false));
        cadence.advance(Duration::from_secs(1));
        assert!(!cadence.admit(D, CardTrigger::Contacted, false));
        cadence.advance(Duration::from_secs(1));
        assert!(cadence.refused(D));
        assert!(cadence.admit(D, CardTrigger::Granted, true));
        assert!(!cadence.refused(D));
        assert!(cadence.admit(&only_asked, CardTrigger::Heard, false));
        cadence.refused(&known);
        cadence.advance(CARD_FETCH_MIN_INTERVAL);
        let gone_before = held(&cadence, D);
        assert!(cadence.is_refused(D));
        assert!(gone_before.last_asked.is_some() && gone_before.contact_skipped.is_some());
        assert!(held(&cadence, &only_asked).last_asked.is_some());
        let writes = state_free_at_writes(&path).len();

        cadence.prune_refusals(|destination| destination == known);

        assert!(!cadence.is_refused(D));
        assert!(cadence.is_refused(&known));
        assert_eq!(
            held(&cadence, D),
            Held {
                last_asked: None,
                contact_skipped: None,
                ..gone_before
            }
        );
        assert_eq!(held(&cadence, &only_asked).last_asked, None);
        assert_eq!(state_free_at_writes(&path).len(), writes + 1);
        assert_eq!(
            load_card_refusals(&path).unwrap().to_vec(),
            [known.as_str()]
        );
    }

    /// An ask the prune read as inert but that was renewed while `known` ran, with the
    /// cadence let go, is checked again under the lock and kept.
    #[test]
    fn a_prune_keeps_an_ask_renewed_while_it_asks_known() {
        let cadence = CardCadence::default();
        assert!(cadence.admit(D, CardTrigger::Heard, false));
        cadence.advance(CARD_FETCH_MIN_INTERVAL);
        let before = held(&cadence, D);
        assert!(!cadence.is_refused(D) && before.contacted.is_none());
        let renewed = std::cell::Cell::new(None);
        let asked = std::cell::Cell::new(false);

        cadence.prune_refusals(|_| {
            if !asked.replace(true) {
                assert!(cadence.admit(D, CardTrigger::Reheard, false));
                renewed.set(held(&cadence, D).last_asked);
            }
            false
        });

        let renewed = renewed.get();
        assert!(renewed.is_some() && renewed != before.last_asked);
        assert_eq!(held(&cadence, D).last_asked, renewed);
    }

    /// A contact skip the prune read as inert but that a contact lifting a stop set
    /// afresh while `known` ran is checked again under the lock and kept.
    #[test]
    fn a_prune_keeps_a_contact_skip_renewed_while_it_asks_known() {
        let cadence = CardCadence::default();
        assert!(cadence.admit(D, CardTrigger::OwnerGranted, false));
        cadence.advance(Duration::from_secs(1));
        assert!(!cadence.admit(D, CardTrigger::Contacted, false));
        cadence.advance(Duration::from_secs(1));
        assert!(cadence.refused(D));
        cadence.advance(CARD_FETCH_MIN_INTERVAL);
        assert!(cadence.admit(D, CardTrigger::Granted, true));
        assert!(!cadence.refused(D));
        assert!(cadence.is_refused(D));
        let before = held(&cadence, D);
        let renewed = std::cell::Cell::new(None);
        let asked = std::cell::Cell::new(false);

        cadence.prune_refusals(|_| {
            if !asked.replace(true) {
                cadence.admit(D, CardTrigger::Contacted, false);
                renewed.set(held(&cadence, D).contact_skipped);
            }
            false
        });

        let renewed = renewed.get();
        assert!(renewed.is_some() && renewed != before.contact_skipped);
        assert_eq!(held(&cadence, D).contact_skipped, renewed);
    }

    const ALL_TRIGGERS: [CardTrigger; 6] = [
        CardTrigger::Granted,
        CardTrigger::OwnerGranted,
        CardTrigger::Heard,
        CardTrigger::Answered,
        CardTrigger::Reheard,
        CardTrigger::Contacted,
    ];

    /// Each trigger's index in `ALL_TRIGGERS`; a new variant fails to compile here until
    /// it is given one. The test below fails unless the array holds every index from
    /// zero exactly once, which catches a trigger listed twice or one swapped out, but
    /// not a new variant given the next index and left out of the array.
    fn position(trigger: CardTrigger) -> usize {
        match trigger {
            CardTrigger::Granted => 0,
            CardTrigger::OwnerGranted => 1,
            CardTrigger::Heard => 2,
            CardTrigger::Answered => 3,
            CardTrigger::Reheard => 4,
            CardTrigger::Contacted => 5,
        }
    }

    #[test]
    fn all_triggers_names_every_trigger() {
        let mut positions: Vec<usize> = ALL_TRIGGERS.into_iter().map(position).collect();
        positions.sort_unstable();
        assert_eq!(positions, (0..ALL_TRIGGERS.len()).collect::<Vec<_>>());
    }

    #[test]
    fn each_trigger_predicate_holds_for_its_triggers_only() {
        use CardTrigger::{Answered, Contacted, Granted, Heard, OwnerGranted, Reheard};

        let holds_for = |predicate: fn(CardTrigger) -> bool| -> Vec<CardTrigger> {
            ALL_TRIGGERS
                .into_iter()
                .filter(|trigger| predicate(*trigger))
                .collect()
        };
        assert_eq!(
            holds_for(CardTrigger::asks_unserved),
            [OwnerGranted, Heard, Reheard, Contacted]
        );
        assert_eq!(holds_for(CardTrigger::is_first_hearing), [Heard, Answered]);
        assert_eq!(
            holds_for(CardTrigger::defers_when_held),
            [OwnerGranted, Reheard]
        );
        assert_eq!(
            holds_for(CardTrigger::writes_refusals),
            [Granted, OwnerGranted, Contacted]
        );
    }
}

#[cfg(test)]
#[cfg(unix)]
mod network {
    use super::*;
    use crate::mesh::decline::DeclineKind;
    use crate::mesh::message::{PeerMessage, PeerSurface, PeerVia};
    use crate::mesh::node::MeshSlot;
    use crate::mesh::request::STATUS_PATH;
    use crate::mesh::test_support::{
        TransportRelay, closed_port, mesh_paths, started_runtime_on, started_runtime_on_with,
        status_round_trip, wait_for_peer, wait_past_the_second_of,
    };
    use crate::mesh::trust::TrustOptions;
    use std::time::SystemTime;

    fn status_requests(runtime: &MeshRuntime) -> usize {
        runtime
            .requests_made()
            .iter()
            .filter(|(path, _)| path == STATUS_PATH)
            .count()
    }

    /// The debug lines the background fetch logged for `destination`, filtered by its
    /// short hash so other tests running alongside do not show up.
    fn background_card_lines(destination: &str) -> Vec<String> {
        let lead = format!("Mesh background status card for {} (", short(destination));
        crate::testing::debug_snapshot()
            .into_iter()
            .filter(|line| line.starts_with(&lead))
            .collect()
    }

    fn knocks(at: &MeshRuntime, from_identity: &str) -> usize {
        at.knock_gate()
            .cache()
            .list(SystemTime::now())
            .unwrap()
            .iter()
            .filter(|knock| knock.identity_hash == from_identity)
            .count()
    }

    /// Waits for `at` to have filed `count` knocks from `from_identity`; knocks are filed
    /// off the request path.
    async fn wait_for_knocks(at: &MeshRuntime, from_identity: &str, count: usize) {
        for _ in 0..100 {
            if knocks(at, from_identity) >= count {
                assert_eq!(knocks(at, from_identity), count);
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("{count} knock(s) were never filed");
    }

    /// A card from a session A trusts is kept as that session's and its person's
    /// advertised names; after B revokes A, an hour of the triggers A's background
    /// fetch answers to (B's announces every ten minutes) files nothing at B: no status
    /// request leaves A and B holds no knock from A. A refusal then stops the cadence
    /// for good until the trust changes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn after_b_revokes_a_an_hour_of_the_background_cadence_files_nothing_at_b() {
        crate::testing::install_log_collector();
        let relay = TransportRelay::start_on_with_retries(closed_port().await, 0).await;
        let a = started_runtime_on("cadence-revoke-a", relay.port).await;
        let b = started_runtime_on_with("cadence-revoke-b", relay.port, |config| {
            config.person_name = Some("Beatrice".into());
        })
        .await;
        let slot_a = Arc::new(MeshSlot::default());
        slot_a.install(a.runtime.clone()).unwrap();
        let slot_b = Arc::new(MeshSlot::default());
        slot_b.install(b.runtime.clone()).unwrap();
        slot_b.rename_session("temp");
        let (a_rt, b_rt) = (&a.runtime, &b.runtime);
        let b_dest = b_rt.current_destination_hash();
        let b_identity = b_rt.fingerprint().to_string();

        let card = status_round_trip(&slot_a, &slot_b).await;
        assert_eq!(card.person_name.as_deref(), Some("Beatrice"));
        assert_eq!(card.session.as_deref(), Some("temp"));
        // B's grant in the round trip asks A for its card in the background, and that ask
        // reaches A as a contact. It lands now: one still in flight once B revokes A would
        // reach A later, lift A's stop as a contact does, and cost B a second request.
        for _ in 0..60 {
            if status_requests(b_rt) > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        let people = a_rt.trust().people(&[]);
        assert_eq!(
            people.person(&b_identity).map(|alias| alias.text.as_str()),
            Some("Beatrice")
        );
        assert_eq!(
            people
                .session(&b_identity, &b_dest)
                .map(|alias| alias.text.as_str()),
            Some("temp")
        );
        assert!(a_rt.peers().served_recently(&b_dest));

        slot_b.rename_session("named-session");
        // The grant `status_round_trip` made may already have fetched in the background.
        a_rt.card_cadence().advance(CARD_FETCH_MIN_INTERVAL);
        let fetch = a_rt
            .consider_card_fetch(&b_dest, CardTrigger::Granted)
            .expect("a session that served A and is trusted is fetched after a grant");
        fetch.await.unwrap();
        assert!(!a_rt.card_cadence().fetch_running(&b_dest));
        assert_eq!(
            a_rt.trust()
                .people(&[])
                .session(&b_identity, &b_dest)
                .map(|alias| alias.text.clone())
                .as_deref(),
            Some("named-session"),
            "a later card replaces the session name an earlier one gave"
        );
        assert!(
            a_rt.consider_card_fetch(&b_dest, CardTrigger::Granted)
                .is_none(),
            "at most one background fetch per destination per ten minutes"
        );

        b_rt.trust()
            .untrust_destination(slot_b.as_ref(), &a_rt.current_destination_hash(), false)
            .unwrap();
        let asked = status_requests(a_rt);
        // B's announces over the next hour: A has heard B in this run, so none of them
        // prompts a fetch, and nothing reaches B.
        for _ in 0..6 {
            a_rt.card_cadence().advance(CARD_FETCH_MIN_INTERVAL);
            if let Some(fetch) = a_rt.consider_card_fetch(&b_dest, CardTrigger::Heard) {
                fetch.await.unwrap();
            }
        }
        assert_eq!(
            status_requests(a_rt),
            asked,
            "an hour of B's announces sends B no status request"
        );
        let knocks_from_a = |at: &MeshRuntime| knocks(at, a_rt.fingerprint());
        assert_eq!(knocks_from_a(b_rt), 0, "B holds no knock from A");

        // A grant on A's side (a trust change on A's side) asks once more. B refuses it,
        // and since B knows A's identity but no longer trusts its session, B files that
        // one request as a knock: the one a refusal costs before the stop holds.
        a_rt.card_cadence().advance(CARD_FETCH_MIN_INTERVAL);
        a_rt.consider_card_fetch(&b_dest, CardTrigger::Granted)
            .expect("a grant on A's side asks once more")
            .await
            .unwrap();
        assert_eq!(status_requests(a_rt), asked + 1);
        assert!(a_rt.card_cadence().is_refused(&b_dest));
        let refused_line = format!(
            "Mesh background status card for {} (Granted): refused",
            short(&b_dest)
        );
        let lines = background_card_lines(&b_dest);
        assert!(lines.contains(&refused_line), "{lines:#?}");
        wait_for_knocks(b_rt, a_rt.fingerprint(), 1).await;

        // From here the stop alone holds the cadence: each hour step forgets that B was
        // heard, as a new run would, so every one of these announces would ask B but for
        // the refusal.
        let asked = status_requests(a_rt);
        for _ in 0..6 {
            a_rt.card_cadence().advance(CARD_FETCH_MIN_INTERVAL);
            a_rt.card_cadence().forget_heard(&b_dest);
            assert!(
                a_rt.consider_card_fetch(&b_dest, CardTrigger::Heard)
                    .is_none()
            );
        }
        assert_eq!(status_requests(a_rt), asked);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(
            knocks_from_a(b_rt),
            1,
            "an hour of announces after the refusal files nothing more at B"
        );
        assert_eq!(
            a_rt.trust()
                .people(&[])
                .session(&b_identity, &b_dest)
                .map(|alias| alias.text.clone())
                .as_deref(),
            Some("named-session"),
            "a refusal keeps the names the last card gave"
        );
        // A refusal reaches tools' results unfenced, so it names B by A's own aliases or
        // B's hashes, never by the names B's card advertised.
        let refusal = a_rt.decline(DeclineKind::Refused, &b_dest);
        for text in [refusal.to_string(), refusal.next_action()] {
            assert!(
                !text.contains("Beatrice") && !text.contains("named-session"),
                "{text}"
            );
        }
        a_rt.trust()
            .set_person_alias(&b_identity, Some("Bea"), &[])
            .unwrap();
        assert!(
            a_rt.decline(DeclineKind::Refused, &b_dest)
                .to_string()
                .contains("Bea"),
            "the owner's own alias still names the peer"
        );
        // A message B sent before it revoked A, held on a propagation node and fetched
        // now, is no contact: it says nothing of B's trust today, so the stop stays and
        // nothing more is asked of B.
        let asked = status_requests(a_rt);
        PeerSurface::deliver_peer(
            slot_a.as_ref(),
            PeerMessage::fixture()
                .with_source_identity(b_identity.clone())
                .with_source_destination(b_dest.clone())
                .with_destination(a_rt.current_destination_hash())
                .with_content("sent before the revoke")
                .with_timestamp(1_790_000_000.0)
                .with_message_id("4d".repeat(16))
                .with_via(PeerVia::StoreAndForward),
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            a_rt.card_cadence().is_refused(&b_dest),
            "a held message from B lifts no stop"
        );
        assert_eq!(status_requests(a_rt), asked, "nothing is asked of B");
        assert_eq!(knocks_from_a(b_rt), 1, "nothing more is filed at B");

        assert!(slot_a.stop().await.unwrap());
        assert!(slot_b.stop().await.unwrap());
        relay.stop().await;
    }

    /// A session this node does not trust is never fetched in the background, even one
    /// that served it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_untrusted_session_is_never_fetched_in_the_background() {
        let relay = TransportRelay::start_on_with_retries(closed_port().await, 0).await;
        let a = started_runtime_on("cadence-untrusted-a", relay.port).await;
        let b = started_runtime_on("cadence-untrusted-b", relay.port).await;
        let slot_a = Arc::new(MeshSlot::default());
        slot_a.install(a.runtime.clone()).unwrap();
        let slot_b = Arc::new(MeshSlot::default());
        slot_b.install(b.runtime.clone()).unwrap();
        let b_dest = b.runtime.current_destination_hash();
        crate::mesh::test_support::wait_for_peer(&a.runtime, &b_dest).await;
        a.runtime.peers().mark_served(&b_dest);

        for trigger in [CardTrigger::Granted, CardTrigger::Heard] {
            assert!(a.runtime.consider_card_fetch(&b_dest, trigger).is_none());
        }
        assert_eq!(status_requests(&a.runtime), 0);

        assert!(slot_a.stop().await.unwrap());
        assert!(slot_b.stop().await.unwrap());
        relay.stop().await;
    }

    /// A session of your own identity on another computer is not in this computer's
    /// session registry, so its first hearing asks for its card, unserved, as any trusted
    /// session's does, and it is named from it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn your_own_session_on_another_computer_is_asked_for_its_card() {
        use crate::mesh::test_support::started_session_of;

        let relay = TransportRelay::start_on_with_retries(closed_port().await, 0).await;
        let here = started_runtime_on("cadence-own-elsewhere-a", relay.port).await;
        let slot_here = Arc::new(MeshSlot::default());
        slot_here.install(here.runtime.clone()).unwrap();
        let before = status_requests(&here.runtime);
        let there = started_session_of("cadence-own-elsewhere-b", relay.port, &here, |_| {}).await;
        let slot_there = Arc::new(MeshSlot::default());
        slot_there.install(there.runtime.clone()).unwrap();
        let there_dest = there.runtime.current_destination_hash();
        wait_for_peer(&here.runtime, &there_dest).await;
        assert!(
            !here
                .runtime
                .registered_sessions()
                .running
                .contains_key(&there_dest)
        );
        // A card request is one link and one request; a loaded suite can stretch that
        // past the link timeout, which is the wait here.
        let started = Instant::now();
        while status_requests(&here.runtime) == before {
            assert!(
                started.elapsed() < Duration::from_secs(30),
                "its first hearing never asked for its card"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(status_requests(&here.runtime), before + 1);

        assert!(slot_here.stop().await.unwrap());
        assert!(slot_there.stop().await.unwrap());
        relay.stop().await;
    }

    /// Three sessions of one user announce while A trusts nobody, which asks nothing and
    /// counts as no hearing. A then trusts the user as a whole, and the next announce of
    /// each session is the first hearing that counts; none of them ever served A, and A
    /// types nothing. Each is asked for its card once and A names it from the card within
    /// 30 s. A session of a user A does not trust is heard too, and is never asked, heard
    /// or heard again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn new_sessions_of_a_trusted_user_are_named_unasked_and_an_untrusted_one_is_not_asked() {
        use crate::mesh::test_support::started_session_of;

        let relay = TransportRelay::start_on_with_retries(closed_port().await, 0).await;
        let a = started_runtime_on("cadence-trusted-user-a", relay.port).await;
        let slot_a = Arc::new(MeshSlot::default());
        slot_a.install(a.runtime.clone()).unwrap();
        let a_rt = &a.runtime;
        let a_dest = a_rt.current_destination_hash();
        let named = |config: &mut crate::config::MeshConfig| {
            config.person_name = Some("Maki".into());
        };
        let first = started_runtime_on_with("cadence-trusted-user-m1", relay.port, named).await;
        let mut sessions = vec![first];
        for tag in ["cadence-trusted-user-m2", "cadence-trusted-user-m3"] {
            let next = started_session_of(tag, relay.port, &sessions[0], named).await;
            sessions.push(next);
        }
        let stranger = started_runtime_on("cadence-untrusted-user-x", relay.port).await;
        let user = sessions[0].runtime.fingerprint().to_string();
        let mut slots = Vec::new();
        for (index, node) in sessions.iter().chain([&stranger]).enumerate() {
            let slot = Arc::new(MeshSlot::default());
            slot.install(node.runtime.clone()).unwrap();
            slot.rename_session(&format!("s{index}"));
            wait_for_peer(&node.runtime, &a_dest).await;
            node.runtime
                .trust()
                .trust_destination(
                    slot.as_ref(),
                    &a_dest,
                    TrustOptions::default(),
                    SystemTime::now(),
                )
                .unwrap();
            slots.push(slot);
        }
        let dests: Vec<String> = sessions
            .iter()
            .map(|node| node.runtime.current_destination_hash())
            .collect();
        let stranger_dest = stranger.runtime.current_destination_hash();
        for dest in dests.iter().chain([&stranger_dest]) {
            wait_for_peer(a_rt, dest).await;
            assert!(
                !a_rt.card_cadence().heard_in_run(dest),
                "no hearing counted yet"
            );
        }
        for dest in &dests {
            assert_eq!(
                a_rt.peers().get(dest).unwrap().identity_hash,
                user,
                "one user"
            );
            assert!(!a_rt.peers().served_recently(dest), "never served A");
        }
        a_rt.trust()
            .trust_identity(
                slot_a.as_ref(),
                &user,
                TrustOptions::default(),
                SystemTime::now(),
            )
            .unwrap();
        let before = status_requests(a_rt);

        for node in sessions.iter().chain([&stranger]) {
            node.runtime.announce_on_connect().await.unwrap();
        }
        let started = Instant::now();
        for (index, dest) in dests.iter().enumerate() {
            let want = format!("Maki / s{index}");
            while a_rt.who_at(dest).to_string() != want {
                assert!(
                    started.elapsed() < Duration::from_secs(30),
                    "A never named {want}: {}",
                    a_rt.who_at(dest),
                );
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
        assert_eq!(status_requests(a_rt), before + 3, "one card request each");
        assert!(
            !a_rt.card_cadence().heard_in_run(&stranger_dest),
            "the trust gate turned the stranger's announce away before the cadence"
        );
        a_rt.peers().mark_served(&stranger_dest);
        assert!(
            a_rt.consider_card_fetch(&stranger_dest, CardTrigger::Heard)
                .is_none()
                && a_rt
                    .consider_card_fetch(&stranger_dest, CardTrigger::Reheard)
                    .is_none(),
            "a session of a user A does not trust is not asked, heard or heard again, even \
             one that served A"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(status_requests(a_rt), before + 3);

        for slot in slots.iter().chain([&slot_a]) {
            assert!(slot.stop().await.unwrap());
        }
        relay.stop().await;
    }

    /// B never served A, so its announces ask nothing; once A has it as left, B's next
    /// announce asks for its card and A names B's session from it within seconds, with
    /// nothing typed. Heard again inside the interval, B is asked nothing more; past it, a
    /// re-hear that leaves the row marked left, as a path response does, still asks.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_session_heard_again_after_it_left_is_named_from_its_card() {
        let relay = TransportRelay::start_on_with_retries(closed_port().await, 0).await;
        let a = started_runtime_on("cadence-reheard-a", relay.port).await;
        let b = started_runtime_on_with("cadence-reheard-b", relay.port, |config| {
            config.person_name = Some("Beatrice".into());
        })
        .await;
        let slot_a = Arc::new(MeshSlot::default());
        slot_a.install(a.runtime.clone()).unwrap();
        let slot_b = Arc::new(MeshSlot::default());
        slot_b.install(b.runtime.clone()).unwrap();
        slot_b.rename_session("named-session");
        let (a_rt, b_rt) = (&a.runtime, &b.runtime);
        let a_dest = a_rt.current_destination_hash();
        let b_dest = b_rt.current_destination_hash();
        wait_for_peer(a_rt, &b_dest).await;
        wait_for_peer(b_rt, &a_dest).await;
        a_rt.card_cadence().note_heard(&b_dest);
        for (slot, runtime, peer) in [(&slot_a, a_rt, &b_dest), (&slot_b, b_rt, &a_dest)] {
            runtime
                .trust()
                .trust_destination(
                    slot.as_ref(),
                    peer,
                    TrustOptions::default(),
                    SystemTime::now(),
                )
                .unwrap();
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(status_requests(a_rt), 0, "B never served A");

        let farewell = SystemTime::now();
        assert_eq!(
            a_rt.peers()
                .mark_left(&b_dest, crate::mesh::peers::FarewellTime::Stamped(farewell)),
            crate::mesh::peers::LeftMark::Marked
        );
        wait_past_the_second_of(farewell).await;
        b_rt.announce_on_connect().await.unwrap();
        let started = Instant::now();
        while a_rt.who_at(&b_dest).to_string() != "Beatrice / named-session" {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "A never named B's session: {}",
                a_rt.who_at(&b_dest)
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(status_requests(a_rt), 1);
        // An announce B made before the mark, forwarded late by the relay, may name B
        // without lifting it; the fresh one does.
        while a_rt
            .peers()
            .get(&b_dest)
            .is_some_and(|row| row.left_at.is_some())
        {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "B's fresh announce never lifted the mark"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        assert_eq!(
            a_rt.peers().mark_left(
                &b_dest,
                crate::mesh::peers::FarewellTime::Stamped(SystemTime::now())
            ),
            crate::mesh::peers::LeftMark::Marked
        );
        assert!(
            a_rt.consider_card_fetch(&b_dest, CardTrigger::Reheard)
                .is_none(),
            "heard again inside the interval, B is asked nothing more"
        );
        assert_eq!(status_requests(a_rt), 1);
        a_rt.card_cadence().advance(CARD_FETCH_MIN_INTERVAL);
        a_rt.consider_card_fetch(&b_dest, CardTrigger::Reheard)
            .expect("a row still marked left is asked once heard again")
            .await
            .unwrap();
        assert_eq!(status_requests(a_rt), 2);

        assert!(slot_a.stop().await.unwrap());
        assert!(slot_b.stop().await.unwrap());
        relay.stop().await;
    }

    /// A node that restarts keeps its peer rows but has heard nobody in the new run: the
    /// first announce from a trusted session it already knows asks for that session's card
    /// once, though that session never served it, and A names it from the card within
    /// seconds with nothing typed. A second announce inside the interval asks nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_known_session_heard_first_in_a_new_run_is_named_from_its_card() {
        let relay = TransportRelay::start_on_with_retries(closed_port().await, 0).await;
        let a = started_runtime_on("cadence-new-run-a", relay.port).await;
        let b = started_runtime_on_with("cadence-new-run-b", relay.port, |config| {
            config.person_name = Some("Beatrice".into());
        })
        .await;
        let slot_a = Arc::new(MeshSlot::default());
        slot_a.install(a.runtime.clone()).unwrap();
        let slot_b = Arc::new(MeshSlot::default());
        slot_b.install(b.runtime.clone()).unwrap();
        slot_b.rename_session("after-restart");
        let (a_rt, b_rt) = (&a.runtime, &b.runtime);
        let a_dest = a_rt.current_destination_hash();
        let b_dest = b_rt.current_destination_hash();
        wait_for_peer(a_rt, &b_dest).await;
        wait_for_peer(b_rt, &a_dest).await;
        a_rt.card_cadence().note_heard(&b_dest);
        for (slot, runtime, peer) in [(&slot_a, a_rt, &b_dest), (&slot_b, b_rt, &a_dest)] {
            runtime
                .trust()
                .trust_destination(
                    slot.as_ref(),
                    peer,
                    TrustOptions::default(),
                    SystemTime::now(),
                )
                .unwrap();
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        let before = status_requests(a_rt);

        // A new run: the row is kept, the hearing is not.
        a_rt.card_cadence().forget_heard(&b_dest);
        b_rt.announce_on_connect().await.unwrap();
        let started = Instant::now();
        while a_rt.who_at(&b_dest).to_string() != "Beatrice / after-restart" {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "A never named B's session after its restart: {}",
                a_rt.who_at(&b_dest)
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(status_requests(a_rt), before + 1, "one card request");

        b_rt.announce_on_connect().await.unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(
            status_requests(a_rt),
            before + 1,
            "a second hearing asks nothing"
        );

        assert!(slot_a.stop().await.unwrap());
        assert!(slot_b.stop().await.unwrap());
        relay.stop().await;
    }

    /// A trusts B before B trusts A, so A's fetch after the grant is refused and the
    /// stop holds. Once B trusts A and asks A for its card, A fetches B's card at once,
    /// with no ten minutes to wait, and shows the names B advertises. Another card
    /// request from B within the interval asks nothing more of B.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_session_trusted_first_is_named_within_seconds_of_trusting_back() {
        crate::testing::install_log_collector();
        let relay = TransportRelay::start_on_with_retries(closed_port().await, 0).await;
        let a = started_runtime_on("cadence-trust-first-a", relay.port).await;
        let b = started_runtime_on_with("cadence-trust-first-b", relay.port, |config| {
            config.person_name = Some("Beatrice".into());
        })
        .await;
        let slot_a = Arc::new(MeshSlot::default());
        slot_a.install(a.runtime.clone()).unwrap();
        let slot_b = Arc::new(MeshSlot::default());
        slot_b.install(b.runtime.clone()).unwrap();
        slot_b.rename_session("named-session");
        let (a_rt, b_rt) = (&a.runtime, &b.runtime);
        let a_dest = a_rt.current_destination_hash();
        let b_dest = b_rt.current_destination_hash();
        let b_identity = b_rt.fingerprint().to_string();
        wait_for_peer(a_rt, &b_dest).await;
        wait_for_peer(b_rt, &a_dest).await;
        let names_of_b = || {
            let people = a_rt.trust().people(&[]);
            (
                people.person(&b_identity).map(|alias| alias.text.clone()),
                people
                    .session(&b_identity, &b_dest)
                    .map(|alias| alias.text.clone()),
            )
        };

        a_rt.trust()
            .trust_destination(
                slot_a.as_ref(),
                &b_dest,
                TrustOptions::default(),
                SystemTime::now(),
            )
            .unwrap();
        a_rt.consider_card_fetch(&b_dest, CardTrigger::OwnerGranted)
            .expect("the owner's grant asks B")
            .await
            .unwrap();
        assert_eq!(status_requests(a_rt), 1);
        assert!(
            a_rt.card_cadence().is_refused(&b_dest),
            "B does not trust A yet, so it stays silent and the cadence stops asking"
        );
        assert_eq!(
            background_card_lines(&b_dest),
            vec![format!(
                "Mesh background status card for {} (OwnerGranted): not answered",
                short(&b_dest)
            )]
        );
        assert_eq!(names_of_b(), (None, None));

        b_rt.trust()
            .trust_destination(
                slot_b.as_ref(),
                &a_dest,
                TrustOptions::default(),
                SystemTime::now(),
            )
            .unwrap();
        let to_a = b_rt.resolve_destination(&a_dest).await.unwrap();
        b_rt.request_status(Route::unasked(to_a))
            .await
            .expect("A trusts B, so it answers");
        let mut names = names_of_b();
        for _ in 0..100 {
            if names.0.is_some() && names.1.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            names = names_of_b();
        }
        assert_eq!(
            names,
            (
                Some("Beatrice".to_string()),
                Some("named-session".to_string())
            ),
            "B's card request lifts A's stop and A fetches B's card at once"
        );
        assert!(!a_rt.card_cadence().is_refused(&b_dest));
        assert_eq!(status_requests(a_rt), 2);

        b_rt.request_status(Route::unasked(to_a))
            .await
            .expect("A answers again");
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(
            status_requests(a_rt),
            2,
            "a second card request within ten minutes asks nothing more of B"
        );

        assert!(slot_a.stop().await.unwrap());
        assert!(slot_b.stop().await.unwrap());
        relay.stop().await;
    }

    /// A message from B that A takes in, as a stored one is filed, does what B's card
    /// request does: A trusted B first and was refused, B has trusted A since, and A
    /// fetches B's card at once and shows its names.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_message_from_a_session_trusted_first_fetches_its_card_at_once() {
        let relay = TransportRelay::start_on_with_retries(closed_port().await, 0).await;
        let a = started_runtime_on("cadence-message-first-a", relay.port).await;
        let b = started_runtime_on_with("cadence-message-first-b", relay.port, |config| {
            config.person_name = Some("Beatrice".into());
        })
        .await;
        let slot_a = Arc::new(MeshSlot::default());
        slot_a.install(a.runtime.clone()).unwrap();
        let slot_b = Arc::new(MeshSlot::default());
        slot_b.install(b.runtime.clone()).unwrap();
        let (a_rt, b_rt) = (&a.runtime, &b.runtime);
        let a_dest = a_rt.current_destination_hash();
        let b_dest = b_rt.current_destination_hash();
        let b_identity = b_rt.fingerprint().to_string();
        wait_for_peer(a_rt, &b_dest).await;
        wait_for_peer(b_rt, &a_dest).await;

        a_rt.trust()
            .trust_destination(
                slot_a.as_ref(),
                &b_dest,
                TrustOptions::default(),
                SystemTime::now(),
            )
            .unwrap();
        a_rt.consider_card_fetch(&b_dest, CardTrigger::OwnerGranted)
            .expect("the owner's grant asks B")
            .await
            .unwrap();
        assert!(a_rt.card_cadence().is_refused(&b_dest));
        b_rt.trust()
            .trust_destination(
                slot_b.as_ref(),
                &a_dest,
                TrustOptions::default(),
                SystemTime::now(),
            )
            .unwrap();

        slot_a.note_served_by(&b_dest, PeerVia::Direct);
        let person_of_b = || {
            a_rt.trust()
                .people(&[])
                .person(&b_identity)
                .map(|alias| alias.text.clone())
        };
        for _ in 0..100 {
            if person_of_b().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(person_of_b().as_deref(), Some("Beatrice"));
        assert_eq!(status_requests(a_rt), 2);
        assert!(!a_rt.card_cadence().is_refused(&b_dest));

        assert!(slot_a.stop().await.unwrap());
        assert!(slot_b.stop().await.unwrap());
        relay.stop().await;
    }

    /// The stop a refusal sets outlasts `.mesh off` and `.mesh on`: the restarted node
    /// asks nothing of the session that refused it, even one that served it, until the
    /// owner asks by hand, which clears the stop from the disk too.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refusal_stop_holds_across_a_restart_until_lifted() {
        let relay = TransportRelay::start_on_with_retries(closed_port().await, 0).await;
        let mut a = started_runtime_on("cadence-restart-a", relay.port).await;
        let b = started_runtime_on("cadence-restart-b", relay.port).await;
        let slot_a = Arc::new(MeshSlot::default());
        slot_a.install(a.runtime.clone()).unwrap();
        let slot_b = Arc::new(MeshSlot::default());
        slot_b.install(b.runtime.clone()).unwrap();
        let b_dest = b.runtime.current_destination_hash();
        wait_for_peer(&a.runtime, &b_dest).await;
        a.runtime
            .trust()
            .trust_destination(
                slot_a.as_ref(),
                &b_dest,
                TrustOptions::default(),
                SystemTime::now(),
            )
            .unwrap();
        a.runtime
            .consider_card_fetch(&b_dest, CardTrigger::OwnerGranted)
            .expect("the owner's grant asks B")
            .await
            .unwrap();
        assert!(a.runtime.card_cadence().is_refused(&b_dest));

        assert!(slot_a.stop().await.unwrap());
        a.restart_on(relay.port).await;
        let slot_a = Arc::new(MeshSlot::default());
        slot_a.install(a.runtime.clone()).unwrap();
        let refusals = crate::mesh::mesh_cache_dir(&mesh_paths(&a.tmp).cache_dir).join(format!(
            "card-refusals-{}.json",
            a.runtime.current_instance_id()
        ));
        assert!(
            a.runtime.card_cadence().is_refused(&b_dest),
            "the restarted node still holds the stop"
        );
        a.runtime.peers().mark_served(&b_dest);
        assert!(
            a.runtime
                .consider_card_fetch(&b_dest, CardTrigger::Heard)
                .is_none(),
            "a session that served the node but refused it is not asked"
        );
        assert_eq!(status_requests(&a.runtime), 0);
        assert!(
            std::fs::read_to_string(&refusals)
                .unwrap()
                .contains(&b_dest)
        );

        a.runtime.card_cadence().lift(&b_dest);
        assert!(!a.runtime.card_cadence().is_refused(&b_dest));
        assert!(
            !std::fs::read_to_string(&refusals)
                .unwrap()
                .contains(&b_dest),
            "asking by hand clears the stop on disk"
        );

        assert!(slot_a.stop().await.unwrap());
        assert!(slot_b.stop().await.unwrap());
        relay.stop().await;
    }

    /// A restarted node reads the card of a trusted peer whose path only this host's rnsd
    /// holds, from the key its peer table kept: the link asks for the path, which the
    /// relay answers.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_card_fetch_reaches_a_peer_whose_path_only_rnsd_holds_after_a_restart() {
        use crate::mesh::test_support::RestartedBesideRnsd;

        crate::testing::install_log_collector();
        let restarted = RestartedBesideRnsd::start("cadence-rnsd-only").await;
        let (a, to_b) = (&restarted.a.runtime, &restarted.to_b);
        a.consider_card_fetch(to_b, CardTrigger::OwnerGranted)
            .expect("the owner's grant asks B")
            .await
            .unwrap();
        let asked: Vec<String> = background_card_lines(to_b)
            .into_iter()
            .filter(|line| line.contains("(OwnerGranted)"))
            .collect();
        assert_eq!(
            asked,
            [format!(
                "Mesh background status card for {} (OwnerGranted): read",
                short(to_b)
            )]
        );
        restarted.stop().await;
    }
}
