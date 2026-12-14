//! Routes that may be stale. A path is *suspect* when the interface it was learned over is
//! down, has come back since the path was learned, or cannot be told. Over a path not just
//! asked for, a link that fails while the path is suspect, or never comes up while it is
//! sound, drops that path in the local rnsd's table as well as this node's own, asks for
//! it once and tries the link once more before the failure is reported; a sound path can
//! still lead to an instance that has since moved. Reticulum keeps one path per
//! destination and replaces it only for an announce with no more hops, so a dead one-hop
//! route over an interface that went offline is never displaced by a live longer one on
//! its own: a host that moved between networks would otherwise wait out every link to a
//! peer it knew.
//!
//! The facts come from rnsd over its RPC listener when the node attaches to one, and from
//! this node's own transport otherwise. rnsd's stats carry no per-interface uptime, so
//! "came back since" is read off the transitions the upstream watch records; the
//! in-process interfaces report theirs as events.

use crate::mesh::announce::PATH_REQUEST_TIMEOUT;
use crate::mesh::lan_count::RnsdLanReader;
use crate::mesh::propagation::PropagationError;
use crate::mesh::propagation_fetch::SyncError;
use crate::mesh::request::{MESSAGE_PATH, RequestError, redact_hashes, short};
use crate::mesh::upstream::InterfaceTransitions;

use log::debug;
use parking_lot::Mutex;
use rns_transport::hash::AddressHash;
use rns_transport::transport::shared_instance_rpc::{self, PathRow};
use rns_transport::transport::{InterfaceEventKind, Transport};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

/// Bound on a drop of an rnsd path settling: rnsd culls a dropped row on its next jobs
/// tick, a quarter second, so this leaves room for a loaded host.
const SETTLE_BUDGET: Duration = Duration::from_secs(2);
/// Bound on one path-table or first-hop read from rnsd.
const PATH_READ_BUDGET: Duration = Duration::from_secs(2);
/// Reticulum's `DEFAULT_PER_HOP_TIMEOUT`, which a link's establishment timeout adds per
/// hop, and the first hop's figure when rnsd cannot be asked for it.
const PER_HOP: Duration = Duration::from_secs(6);
/// The link maintenance job runs once a second, so a link's own timeout can land up to
/// that much after its figure.
const MAINTENANCE_SLACK: Duration = Duration::from_secs(1);
/// The most hops a retry is sized for; a count past it is read as unknown.
const MAX_HOPS_COUNTED: u8 = 16;
/// The least time between two weighings of one destination's path against an announce.
const PREFERENCE_GAP: Duration = Duration::from_secs(60);
/// The least time between two drops and asks for one destination's path after its link
/// failed in the background: longer than a whole drop, ask and retry, so a loop retrying
/// a peer that is down drops the shared path at most once a cycle. A large configured
/// link timeout can make one cycle outlast it; drops stay bounded to one per window.
const DROP_ASK_COOLDOWN: Duration = PREFERENCE_GAP;
/// The least time between two read-time requests for one destination's path, the same
/// gap rns-transport keeps between path requests for a destination.
pub(crate) const PATH_REFRESH_GAP: Duration = Duration::from_secs(20);
/// How far before a call's start a path may read as learned and still count as learned
/// during it. rnsd runs on this host, so its timestamps share the clock; this only covers
/// the rounding of rnsd's float timestamp.
const LEARNED_SLACK: Duration = Duration::from_millis(10);

tokio::task_local! {
    /// Where a typed command's progress lines go while it runs; unset for background
    /// work, which prints nothing.
    static PROGRESS: Arc<dyn Fn(&str) + Send + Sync>;
}

/// Runs `work` with `say` as the place its progress lines go.
pub(crate) async fn with_progress<F: Future>(
    say: Arc<dyn Fn(&str) + Send + Sync>,
    work: F,
) -> F::Output {
    PROGRESS.scope(say, work).await
}

fn say_progress(text: &str) {
    let _ = PROGRESS.try_with(|say| say(text));
}

/// The progress sentence a typed command gains while a stale route is replaced.
pub(crate) fn stale_route_sentence(who: &str) -> String {
    format!("The route to {who} looked stale; asking the network for a new one...")
}

/// What is known of the path held for one destination.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum RouteFacts {
    /// No path is held.
    NoPath,
    /// A path is held, but not which interface it rests on or that interface's state.
    Unknown,
    /// A path over `interface`, `online` as last read (`None` when the interface was not
    /// found), learned at `learned_at` over `hops`; `changed_since` when the interface came
    /// back, or the host's network changed, after the path was learned.
    Known {
        interface: String,
        online: Option<bool>,
        changed_since: bool,
        learned_at: SystemTime,
        hops: u8,
    },
}

/// When a path rnsd holds was last heard: the later of rnsd's own learn time and this
/// node's copy's, so a path heard again after its interface came back is fresh even when
/// rnsd keeps the time it first learned the row.
pub(crate) fn last_heard(
    rnsd: SystemTime,
    own: Option<SystemTime>,
    own_via_rnsd: bool,
) -> SystemTime {
    own.filter(|_| own_via_rnsd)
        .map_or(rnsd, |own| own.max(rnsd))
}

/// Why a path is suspect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SuspectWhy {
    InterfaceDown,
    ChangedSince,
    CannotTell,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Suspicion {
    Suspect(SuspectWhy),
    Sound,
    NoPath,
}

impl RouteFacts {
    pub(crate) fn suspicion(&self) -> Suspicion {
        match self {
            Self::NoPath => Suspicion::NoPath,
            Self::Unknown
            | Self::Known {
                online: None,
                changed_since: false,
                ..
            } => Suspicion::Suspect(SuspectWhy::CannotTell),
            Self::Known {
                online: Some(false),
                ..
            } => Suspicion::Suspect(SuspectWhy::InterfaceDown),
            Self::Known {
                changed_since: true,
                ..
            } => Suspicion::Suspect(SuspectWhy::ChangedSince),
            Self::Known { .. } => Suspicion::Sound,
        }
    }
}

/// What a failed link does next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Recovery {
    /// Drop the path, ask the network once, try the link once more.
    DropAndAsk,
    /// Try the link once more over the same path: a first contact that may only be far.
    RetryOnce,
    /// Report the failure as it is.
    Report,
}

/// What a link that failed with `err` does next, given the path's `suspicion` and whether
/// this was a first contact, a try over a path asked for during this call. An answer of
/// any kind says the route works and is reported. A link that came up and could not carry
/// the request is retried only over a suspect path; over a sound one it is reported. A
/// link that never came up drops the path and asks, over a sound path too, as it may lead
/// to an instance that moved; but a first contact over a sound path is tried once more as
/// it is after an activation timeout, and reported otherwise.
pub(crate) fn decide(err: &RequestError, suspicion: Suspicion, first_contact: bool) -> Recovery {
    if !link_level(err) {
        return Recovery::Report;
    }
    match suspicion {
        Suspicion::Suspect(_) => Recovery::DropAndAsk,
        Suspicion::Sound
            if first_contact && matches!(err, RequestError::LinkActivationTimeout { .. }) =>
        {
            Recovery::RetryOnce
        }
        Suspicion::Sound
            if !first_contact
                && matches!(
                    err,
                    RequestError::LinkActivationTimeout { .. } | RequestError::LinkNotOpened(_)
                ) =>
        {
            Recovery::DropAndAsk
        }
        Suspicion::Sound | Suspicion::NoPath => Recovery::Report,
    }
}

/// Whether `err` says the link failed or never came up.
fn link_level(err: &RequestError) -> bool {
    matches!(
        err,
        RequestError::LinkActivationTimeout { .. }
            | RequestError::LinkFailed(_)
            | RequestError::LinkNotOpened(_)
    )
}

/// Whether `err` could only have come over a link that came up: the request went out on
/// it, the peer answered on it, or it was up and could not carry the request.
/// `LinkFailed` is left out: it is the link-level failure the cooldown bounds, so only an
/// answer or an error from an exchange that completed on the link ends the cooldown.
fn link_came_up(err: &RequestError) -> bool {
    matches!(
        err,
        RequestError::Timeout { .. }
            | RequestError::LateLinkUnanswered { .. }
            | RequestError::IdentifyTimeout { .. }
            | RequestError::ResponseIncomplete { .. }
            | RequestError::RequestIncomplete { .. }
            | RequestError::LinkDropped
            | RequestError::LinkClosed
            | RequestError::ResponseOversize { .. }
            | RequestError::Refused(_)
    )
}

/// The link timeout of the one retry: rnsd's first-hop figure plus `PER_HOP` a hop and the
/// maintenance slack, as a link's own establishment timeout runs, never less than
/// `link_timeout` and never more than twice it, so a retry adds at most one more link
/// timeout to what the failure took. A hop count past `MAX_HOPS_COUNTED`, as the
/// transport reads one it holds no path for, counts as one hop.
pub(crate) fn retry_link_timeout(
    first_hop: Option<Duration>,
    hops: u8,
    link_timeout: Duration,
) -> Duration {
    let hops = if hops > MAX_HOPS_COUNTED {
        1
    } else {
        hops.max(1)
    };
    let sized = first_hop.unwrap_or(PER_HOP) + PER_HOP * u32::from(hops) + MAINTENANCE_SLACK;
    sized.clamp(link_timeout, link_timeout * 2)
}

/// What a network transition made suspect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Affected {
    /// The paths over one interface: it went down or came back.
    Interface(String),
    /// Every path: the host's network changed.
    Everything,
}

/// The destinations of `rows` (destination hex, interface) whose path `affected` covers.
pub(crate) fn paths_over(rows: &[(String, String)], affected: &Affected) -> Vec<String> {
    rows.iter()
        .filter(|(_, interface)| match affected {
            Affected::Interface(name) => interface == name,
            Affected::Everything => true,
        })
        .map(|(destination, _)| destination.clone())
        .collect()
}

/// The local rnsd's AutoInterfaces, together, as `LanPresence` names them and return home
/// remembers what they offered. No path-table interface reads this; `interface_key` folds
/// theirs (`AutoInterfacePeer[...]`) into it.
pub(crate) const RNSD_LAN: &str = "rnsd AutoInterfaces";

/// One LAN `LanPresence` follows: the local rnsd's AutoInterfaces together, or an
/// in-process `lan` channel by its host hash.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum LanId {
    RnsdAuto,
    InProcess(AddressHash),
}

/// `RNSD_LAN`, or the bare hex of the hash; `AddressHash`'s own `Display` wraps it in
/// slashes.
impl fmt::Display for LanId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RnsdAuto => f.write_str(RNSD_LAN),
            Self::InProcess(host) => f.write_str(&host.to_hex_string()),
        }
    }
}

/// The interface `RouteBook` remembers offers under: an rnsd one by its `interface_key`,
/// or one of this node's own in-process interfaces by its hash.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum OfferKey {
    Rnsd(String),
    InProcess(AddressHash),
}

/// The name a path over rnsd's `interface` is remembered and compared under: every one of
/// rnsd's AutoInterfaces is the one LAN, `RNSD_LAN`.
fn interface_key(interface: &str) -> &str {
    if interface.starts_with("AutoInterface") {
        RNSD_LAN
    } else {
        interface
    }
}

/// The destinations among `wanted` (trusted sessions and filed propagation nodes) whose
/// path in `rows` (destination hex, interface, hops, whether that interface is up) is worse
/// than what `returned` offered before it went down: `offers` holds the hops each
/// destination had over it then. A path over an interface that is down loses to the
/// returned one, which is up; a path over an interface that is up loses only to fewer
/// hops. A destination `returned` offered nothing for is left alone, since nothing says it
/// reaches it shorter, as is one already over `returned`. Each destination at most once.
pub(crate) fn return_home_candidates(
    rows: &[(String, String, u8, bool)],
    returned: &str,
    offers: &HashMap<String, u8>,
    wanted: &HashSet<String>,
) -> Vec<String> {
    let mut seen = HashSet::new();
    rows.iter()
        .filter(|(destination, interface, hops, online)| {
            interface_key(interface) != returned
                && wanted.contains(destination)
                && offers
                    .get(destination)
                    .is_some_and(|offer| !online || offer < hops)
        })
        .filter(|(destination, ..)| seen.insert(destination.clone()))
        .map(|(destination, ..)| destination.clone())
        .collect()
}

/// The `candidates` that read as a destination hash and are not in `asked_before`, with
/// their hash, each added to it: return home asks a destination once per transition
/// however many interfaces come back in it.
fn claim_unasked(
    candidates: Vec<String>,
    asked_before: &Mutex<HashSet<String>>,
) -> Vec<(String, AddressHash)> {
    let mut asked = asked_before.lock();
    candidates
        .into_iter()
        .filter_map(|destination| {
            let hash = AddressHash::new_from_hex_string(&destination).ok()?;
            asked
                .insert(destination.clone())
                .then_some((destination, hash))
        })
        .collect()
}

/// One destination's last listing or warm-up ask of rnsd.
struct PathRefresh {
    at: std::time::Instant,
    /// The pass that asked is still waiting for the path to arrive.
    in_flight: bool,
}

/// This node's memory of its own interfaces' state and of the paths a transition made
/// suspect.
#[derive(Default)]
pub(crate) struct RouteBook {
    /// The in-process interfaces seen disconnected and not connected since.
    down: Mutex<HashSet<AddressHash>>,
    /// When each in-process interface last came back after a disconnect.
    back_at: Mutex<HashMap<AddressHash, SystemTime>>,
    /// What each interface offered when it last went down: the hops of every path over it
    /// then, by destination.
    offers: Mutex<HashMap<OfferKey, HashMap<String, u8>>>,
    /// Destinations whose path a transition made suspect; the next request to each asks
    /// the network first.
    marked: Mutex<HashSet<String>>,
    /// When each destination's held path was last weighed against an announce that
    /// arrived over another interface, so a stream of announces weighs it at most once
    /// per `PREFERENCE_GAP`.
    weighed: Mutex<HashMap<String, std::time::Instant>>,
    /// When each destination's path was last dropped and asked for after a failed link,
    /// so a background caller does so at most once per `DROP_ASK_COOLDOWN`; cleared once
    /// a link to it comes up.
    drop_asked: Mutex<HashMap<String, std::time::Instant>>,
    /// When each destination's path was last asked of rnsd for a listing or warm-up, so
    /// repeated listings ask at most once per `PATH_REFRESH_GAP`, and whether that pass
    /// still waits on it, so a listing meanwhile waits on the same path too.
    refreshed: Mutex<HashMap<String, PathRefresh>>,
    /// Set when interface events were missed: an in-process interface with no event since
    /// cannot be told down or up, so a path over it reads `Unknown`.
    lagged: Mutex<Option<HashSet<AddressHash>>>,
}

impl RouteBook {
    /// Folds one in-process interface event in. `true` when it says the interface came
    /// back after a disconnect.
    pub(crate) fn note_interface_event(
        &self,
        iface: AddressHash,
        kind: InterfaceEventKind,
        at: SystemTime,
    ) -> bool {
        if let Some(seen) = self.lagged.lock().as_mut() {
            seen.insert(iface);
        }
        match kind {
            InterfaceEventKind::Disconnected { .. } => {
                self.down.lock().insert(iface);
                false
            }
            InterfaceEventKind::Connected => {
                let came_back = self.down.lock().remove(&iface);
                if came_back {
                    self.back_at.lock().insert(iface, at);
                }
                came_back
            }
            _ => false,
        }
    }

    /// Interface events were missed: until each in-process interface reports again, its
    /// state cannot be told.
    pub(crate) fn note_lag(&self) {
        *self.lagged.lock() = Some(HashSet::new());
    }

    /// Whether events for `iface` were missed and none has come since.
    fn in_process_unknown(&self, iface: &AddressHash) -> bool {
        self.lagged
            .lock()
            .as_ref()
            .is_some_and(|seen| !seen.contains(iface))
    }

    /// Whether any in-process interface is down now: only then can an announce over an
    /// up one displace a path.
    pub(crate) fn any_down(&self) -> bool {
        !self.down.lock().is_empty()
    }

    fn in_process_online(&self, iface: &AddressHash) -> bool {
        !self.down.lock().contains(iface)
    }

    fn in_process_back_since(&self, iface: &AddressHash, since: SystemTime) -> bool {
        self.back_at.lock().get(iface).is_some_and(|at| *at > since)
    }

    /// Remembers `paths` (destination, hops) as what `interface` offered as it went down,
    /// in place of anything it offered before.
    pub(crate) fn remember_offers(
        &self,
        interface: OfferKey,
        paths: impl IntoIterator<Item = (String, u8)>,
    ) {
        self.offers
            .lock()
            .insert(interface, paths.into_iter().collect());
    }

    /// What `interface` offered when it last went down; empty when it has not gone down
    /// this run.
    pub(crate) fn offers_of(&self, interface: &OfferKey) -> HashMap<String, u8> {
        self.offers
            .lock()
            .get(interface)
            .cloned()
            .unwrap_or_default()
    }

    /// Marks `destinations` suspect until each is next requested.
    pub(crate) fn mark(&self, destinations: impl IntoIterator<Item = String>) {
        self.marked.lock().extend(destinations);
    }

    /// Takes the mark off `destination`: `true` when it had one.
    pub(crate) fn take_mark(&self, destination: &str) -> bool {
        self.marked.lock().remove(destination)
    }

    #[cfg(test)]
    pub(crate) fn is_marked(&self, destination: &str) -> bool {
        self.marked.lock().contains(destination)
    }

    /// Claims the next weighing of `destination`'s path at `now`: `false` while one ran
    /// within `PREFERENCE_GAP`.
    fn claim_weighing(&self, destination: &str, now: std::time::Instant) -> bool {
        let mut weighed = self.weighed.lock();
        if weighed
            .get(destination)
            .is_some_and(|at| now.saturating_duration_since(*at) < PREFERENCE_GAP)
        {
            return false;
        }
        weighed.retain(|_, at| now.saturating_duration_since(*at) < PREFERENCE_GAP);
        weighed.insert(destination.to_string(), now);
        true
    }

    /// Claims a drop and ask of `destination`'s path at `now`: `false` while one ran
    /// within `DROP_ASK_COOLDOWN`, unless `foreground`, which always claims it.
    fn claim_drop_ask(&self, destination: &str, now: std::time::Instant, foreground: bool) -> bool {
        let mut asked = self.drop_asked.lock();
        if !foreground
            && asked
                .get(destination)
                .is_some_and(|at| now.saturating_duration_since(*at) < DROP_ASK_COOLDOWN)
        {
            return false;
        }
        asked.retain(|_, at| now.saturating_duration_since(*at) < DROP_ASK_COOLDOWN);
        asked.insert(destination.to_string(), now);
        true
    }

    /// A link to `destination` came up: its next failure may drop and ask again.
    fn clear_drop_ask(&self, destination: &str) {
        self.drop_asked.lock().remove(destination);
    }

    #[cfg(all(test, unix))]
    fn age_drop_ask(&self, destination: &str, by: Duration) {
        let mut asked = self.drop_asked.lock();
        let Some(at) = asked.get(destination) else {
            return;
        };
        // A monotonic clock younger than `by` cannot hold the earlier instant; a missing
        // entry reads the same as one older than the cooldown.
        match at.checked_sub(by) {
            Some(aged) => {
                asked.insert(destination.to_string(), aged);
            }
            None => {
                asked.remove(destination);
            }
        }
    }

    /// Claims the next read-time path request for `destination` at `now`: `false` while
    /// one ran within `PATH_REFRESH_GAP`. The claim is in flight until settled or
    /// released.
    pub(crate) fn claim_refresh(&self, destination: &str, now: std::time::Instant) -> bool {
        let mut refreshed = self.refreshed.lock();
        if refreshed
            .get(destination)
            .is_some_and(|refresh| now.saturating_duration_since(refresh.at) < PATH_REFRESH_GAP)
        {
            return false;
        }
        refreshed.retain(|_, refresh| now.saturating_duration_since(refresh.at) < PATH_REFRESH_GAP);
        refreshed.insert(
            destination.to_string(),
            PathRefresh {
                at: now,
                in_flight: true,
            },
        );
        true
    }

    /// Whether a pass holding the claim for `destination` may still ask for its path or
    /// wait for it to arrive.
    pub(crate) fn refresh_in_flight(&self, destination: &str) -> bool {
        self.refreshed
            .lock()
            .get(destination)
            .is_some_and(|refresh| refresh.in_flight)
    }

    /// Ends the wait on `destination`'s path but keeps the claim for the rest of the gap.
    pub(crate) fn settle_refresh(&self, destination: &str) {
        if let Some(refresh) = self.refreshed.lock().get_mut(destination) {
            refresh.in_flight = false;
        }
    }

    /// Gives back a claim whose request was never sent or whose read went unanswered, so
    /// the next listing asks again inside the gap.
    pub(crate) fn release_refresh(&self, destination: &str) {
        self.refreshed.lock().remove(destination);
    }
}

/// What this node's routes are read from and dropped in: its transport, the local rnsd
/// when it attaches to one, the transitions the upstream watch saw and the book of its own
/// interfaces.
#[derive(Clone, Copy)]
pub(crate) struct Routes<'a> {
    pub transport: &'a Transport,
    pub rnsd: Option<&'a RnsdLanReader>,
    pub transitions: &'a InterfaceTransitions,
    pub book: &'a RouteBook,
    /// Every interface of this node reaches the destination through rnsd, so this node's
    /// own copy of a path is rnsd's path heard again; with an interface of its own beside
    /// rnsd, the copy may rest on that other route and says nothing of rnsd's row.
    pub own_via_rnsd: bool,
}

/// rnsd's row for one destination, if it could be read.
enum RnsdRow {
    Row(PathRow),
    None,
    Unreadable,
}

fn learned_at(timestamp: f64) -> SystemTime {
    if timestamp.is_finite() && timestamp > 0.0 {
        SystemTime::UNIX_EPOCH + Duration::from_secs_f64(timestamp)
    } else {
        SystemTime::UNIX_EPOCH
    }
}

impl Routes<'_> {
    async fn rnsd_rows(&self) -> Option<Vec<PathRow>> {
        let (endpoint, key) = self.rnsd?.rpc_target().await?;
        match shared_instance_rpc::path_table(&endpoint, &key, None, PATH_READ_BUDGET).await {
            Ok(rows) => Some(rows),
            Err(err) => {
                debug!(
                    "Mesh could not read rnsd's path table: {}",
                    redact_hashes(&err.to_string())
                );
                None
            }
        }
    }

    /// Which of `wanted` rnsd holds a live path to, from one read of its path table;
    /// `None` when rnsd is unknown or could not be read. Unlike `facts()`, a row over an
    /// interface rnsd reads offline or that changed since is not held suspect: a listing
    /// reports a known route, and the link path recovers a suspect one.
    pub(crate) async fn rnsd_holds(&self, wanted: &[AddressHash]) -> Option<HashSet<AddressHash>> {
        let rows = self.rnsd_rows().await?;
        let wanted: HashSet<&AddressHash> = wanted.iter().collect();
        // A row whose timestamp is zero was dropped and not culled yet.
        Some(
            rows.into_iter()
                .filter(|row| row.timestamp > 0.0 && wanted.contains(&row.hash))
                .map(|row| row.hash)
                .collect(),
        )
    }

    async fn rnsd_row(&self, destination: &AddressHash) -> RnsdRow {
        match self.rnsd_rows().await {
            Some(rows) => rows
                .into_iter()
                .find(|row| row.hash == *destination)
                .map_or(RnsdRow::None, RnsdRow::Row),
            None => RnsdRow::Unreadable,
        }
    }

    /// What is known of the path to `destination`: rnsd's row and its interface's state
    /// when the node attaches to an rnsd that holds one, this node's own path otherwise.
    pub(crate) async fn facts(&self, destination: &AddressHash) -> RouteFacts {
        if let Some(reader) = self.rnsd {
            match self.rnsd_row(destination).await {
                RnsdRow::Row(row) => {
                    let online = reader.interface_states().await.and_then(|states| {
                        states
                            .into_iter()
                            .find(|state| state.name == row.interface)
                            .map(|state| state.online)
                    });
                    // This node's own copy arrives with the announce rnsd passes on, which
                    // rnsd may keep under the time it first learned the row; the later of
                    // the two is when the path was last heard, when rnsd is this node's
                    // only way in.
                    let own = self
                        .transport
                        .path_interface(destination)
                        .await
                        .map(|path| path.learned_at);
                    let learned_at = last_heard(learned_at(row.timestamp), own, self.own_via_rnsd);
                    // A row whose timestamp is zero was dropped and not culled yet.
                    let changed_since = row.timestamp <= 0.0
                        || self.transitions.changed_since(&row.interface, learned_at);
                    return RouteFacts::Known {
                        interface: row.interface,
                        online,
                        changed_since,
                        learned_at,
                        hops: row.hops,
                    };
                }
                RnsdRow::Unreadable if self.transport.has_path(destination).await => {
                    return RouteFacts::Unknown;
                }
                RnsdRow::Unreadable | RnsdRow::None => {}
            }
        }
        let Some(path) = self.transport.path_interface(destination).await else {
            return RouteFacts::NoPath;
        };
        if self.book.in_process_unknown(&path.iface) {
            return RouteFacts::Unknown;
        }
        let online = self.book.in_process_online(&path.iface);
        // Every in-process interface reports its disconnects as events, which the book
        // folds in, so one the manager keeps no name for is told by its hash.
        let interface = path.name.unwrap_or_else(|| path.iface.to_hex_string());
        RouteFacts::Known {
            interface,
            online: Some(online),
            changed_since: self
                .book
                .in_process_back_since(&path.iface, path.learned_at),
            learned_at: path.learned_at,
            hops: path.hops,
        }
    }

    /// Drops the path to `destination`, rnsd's settled first so the request after it is
    /// not answered from the dropped row, then this node's own, and asks the network once,
    /// waiting up to `wait` for an answer. Whether a path came back.
    pub(crate) async fn drop_and_ask(&self, destination: &AddressHash, wait: Duration) -> bool {
        let dest8 = short(&destination.to_hex_string()).to_string();
        self.drop_rnsd(destination).await;
        self.transport.expire_path(destination).await;
        let found = self.transport.await_path(destination, wait, None).await;
        debug!(
            "Mesh asked the network for a new path to {dest8} and {} within {:.1} s",
            if found { "heard one" } else { "heard none" },
            wait.as_secs_f64()
        );
        found
    }

    /// Drops rnsd's path to `destination`, settled, when the node attaches to an rnsd;
    /// this node's own copy is left alone.
    async fn drop_rnsd(&self, destination: &AddressHash) {
        let dest8 = short(&destination.to_hex_string()).to_string();
        if let Some(reader) = self.rnsd
            && let Some((endpoint, key)) = reader.rpc_target().await
        {
            match shared_instance_rpc::drop_path_settled(
                &endpoint,
                &key,
                destination,
                SETTLE_BUDGET,
            )
            .await
            {
                Ok(true) => debug!("Mesh dropped rnsd's path to {dest8}"),
                Ok(false) => debug!("rnsd held no path to {dest8} to drop"),
                Err(err) => debug!(
                    "Mesh could not settle the drop of rnsd's path to {dest8}: {}",
                    redact_hashes(&err.to_string())
                ),
            }
        }
    }

    /// Drops rnsd's row to `destination` and asks the network once, keeping this node's
    /// own copy, so links opened meanwhile still have a path: rnsd would answer a request
    /// from its row, so only its row goes.
    async fn replace_rnsd_row(&self, destination: &AddressHash) {
        self.drop_rnsd(destination).await;
        self.transport.request_path(destination, None, None).await;
    }

    /// An announce for `destination` arrived over `arrival`, an interface that is up. A
    /// path held over an interface that is down is replaced whatever its hops: dropped
    /// (rnsd's too, settled) and asked for again, the request in process going out over
    /// `arrival`. Reticulum itself keeps the path with fewer hops. Through rnsd only rnsd's
    /// row is dropped, this node's copy from the announce kept. Through rnsd every
    /// announce arrives over the shared instance, so rnsd's row is read, and only while
    /// the latest stats read saw one of its upstreams offline. Whether the path was
    /// replaced.
    pub(crate) async fn prefer_up(&self, destination: &AddressHash, arrival: AddressHash) -> bool {
        let destination_hex = destination.to_hex_string();
        let dest8 = short(&destination_hex).to_string();
        let claim = || {
            self.book
                .claim_weighing(&destination_hex, std::time::Instant::now())
        };
        if let Some(reader) = self.rnsd {
            let upstream_down = reader
                .tcp_interfaces_seen()
                .is_some_and(|interfaces| interfaces.iter().any(|interface| !interface.online));
            if !upstream_down || !claim() {
                return false;
            }
            let RnsdRow::Row(row) = self.rnsd_row(destination).await else {
                return false;
            };
            let down = reader.interface_states().await.is_some_and(|states| {
                states
                    .iter()
                    .any(|state| state.name == row.interface && !state.online)
            });
            if !down {
                return false;
            }
            debug!(
                "Mesh replaces rnsd's path to {dest8} over {}, which is down, with one over an interface that is up",
                row.interface
            );
            self.replace_rnsd_row(destination).await;
            return true;
        }
        let Some(path) = self.transport.path_interface(destination).await else {
            return false;
        };
        if path.iface == arrival || self.book.in_process_online(&path.iface) || !claim() {
            return false;
        }
        debug!(
            "Mesh replaces the path to {dest8} over {}, which is down, ({} hops) with one over an interface that is up",
            path.name
                .as_deref()
                .unwrap_or("an interface no longer registered"),
            path.hops
        );
        self.transport.expire_path(destination).await;
        self.transport
            .request_path(destination, Some(arrival), None)
            .await;
        true
    }

    /// The link timeout for the one retry to `destination`.
    pub(crate) async fn retry_timeout(
        &self,
        destination: &AddressHash,
        link_timeout: Duration,
    ) -> Duration {
        let hops = self.transport.hops_to(destination).await;
        let first_hop = match self.rnsd {
            Some(reader) => match reader.rpc_target().await {
                Some((endpoint, key)) => shared_instance_rpc::first_hop_timeout(
                    &endpoint,
                    &key,
                    destination,
                    PATH_READ_BUDGET,
                )
                .await
                .ok()
                .filter(|secs| secs.is_finite() && *secs > 0.0)
                .map(Duration::from_secs_f64),
                None => None,
            },
            None => None,
        };
        retry_link_timeout(first_hop, hops, link_timeout)
    }

    /// The destinations whose path rests on what `affected` names: rnsd's rows by
    /// interface name when the node attaches to an rnsd, this node's own table by
    /// interface hash otherwise.
    pub(crate) async fn destinations_over(&self, affected: &Affected) -> Vec<String> {
        let rows: Vec<(String, String)> = match self.rnsd_rows().await {
            Some(rows) => rows
                .into_iter()
                .map(|row| (row.hash.to_hex_string(), row.interface))
                .collect(),
            None => self
                .own_rows()
                .await
                .into_iter()
                .map(|(destination, interface, _)| (destination, interface))
                .collect(),
        };
        paths_over(&rows, affected)
    }

    /// The destinations whose path in this node's own table rests on `iface`.
    pub(crate) async fn own_destinations_over(&self, iface: AddressHash) -> Vec<String> {
        let rows: Vec<(String, String)> = self
            .own_rows()
            .await
            .into_iter()
            .map(|(destination, interface, _)| (destination, interface))
            .collect();
        paths_over(&rows, &Affected::Interface(iface.to_hex_string()))
    }

    /// This node's own paths: destination hex, interface hash hex, hops.
    async fn own_rows(&self) -> Vec<(String, String, u8)> {
        self.transport
            .path_table(None)
            .await
            .map(|rows| {
                rows.into_iter()
                    .map(|row| {
                        (
                            row.destination.to_hex_string(),
                            row.interface.to_hex_string(),
                            row.hops,
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// After rnsd's interfaces `down` went down: the paths over each are remembered as what
    /// it offers, so return home can tell, when it comes back, whether it is the shorter
    /// way. Unreadable rows remember nothing.
    pub(crate) async fn remember_rnsd_offers(&self, down: &[String]) {
        let Some(rows) = self.rnsd_rows().await else {
            return;
        };
        for interface in down {
            let paths: Vec<(String, u8)> = rows
                .iter()
                .filter(|row| interface_key(&row.interface) == interface)
                .map(|row| (row.hash.to_hex_string(), row.hops))
                .collect();
            debug!(
                "Mesh remembered {} path(s) over {interface}, which went down",
                paths.len()
            );
            self.book
                .remember_offers(OfferKey::Rnsd(interface.clone()), paths);
        }
    }

    /// `remember_rnsd_offers` for this node's own in-process interface `iface`.
    pub(crate) async fn remember_own_offers(&self, iface: AddressHash) {
        let hex = iface.to_hex_string();
        let paths: Vec<(String, u8)> = self
            .own_rows()
            .await
            .into_iter()
            .filter(|(_, interface, _)| *interface == hex)
            .map(|(destination, _, hops)| (destination, hops))
            .collect();
        self.book.remember_offers(OfferKey::InProcess(iface), paths);
    }

    /// After the rnsd interface `returned` came back: each of `wanted` whose path is worse
    /// than what `returned` offered before it went down (`return_home_candidates`) has
    /// rnsd's row dropped and asked for once, so the shorter route over `returned` can
    /// answer; rnsd would answer the request from the long row otherwise. This node's own
    /// copy stays, so a link opened meanwhile still has a path. How many were asked for.
    pub(crate) async fn return_home_rnsd(
        &self,
        returned: &str,
        wanted: &HashSet<String>,
        asked_before: &Mutex<HashSet<String>>,
    ) -> usize {
        let offers = self.book.offers_of(&OfferKey::Rnsd(returned.to_string()));
        if offers.is_empty() {
            return 0;
        }
        let Some(rows) = self.rnsd_rows().await else {
            return 0;
        };
        // An interface whose state cannot be read counts as up: a working path is never
        // dropped on a guess.
        let down: HashSet<String> = match self.rnsd {
            Some(reader) => reader
                .interface_states()
                .await
                .unwrap_or_default()
                .into_iter()
                .filter(|state| !state.online)
                .map(|state| state.name)
                .collect(),
            None => HashSet::new(),
        };
        let rows: Vec<(String, String, u8, bool)> = rows
            .into_iter()
            .map(|row| {
                let online = !down.contains(&row.interface);
                (row.hash.to_hex_string(), row.interface, row.hops, online)
            })
            .collect();
        let mut asked = 0;
        for (destination, hash) in claim_unasked(
            return_home_candidates(&rows, returned, &offers, wanted),
            asked_before,
        ) {
            debug!(
                "Mesh is asking again for the path to {}, which runs the long way round now that {returned} is back",
                short(&destination)
            );
            self.replace_rnsd_row(&hash).await;
            asked += 1;
        }
        asked
    }

    /// `return_home_rnsd` for an in-process interface that came back: a path request on
    /// that interface alone, which the transport takes over the long route only for fewer
    /// hops, so the working path is never dropped. How many were asked for.
    pub(crate) async fn return_home_in_process(
        &self,
        iface: AddressHash,
        wanted: &HashSet<String>,
        asked_before: &Mutex<HashSet<String>>,
    ) -> usize {
        let returned = iface.to_hex_string();
        let offers = self.book.offers_of(&OfferKey::InProcess(iface));
        if offers.is_empty() {
            return 0;
        }
        let rows: Vec<(String, String, u8, bool)> = self
            .own_rows()
            .await
            .into_iter()
            .map(|(destination, interface, hops)| {
                let online = AddressHash::new_from_hex_string(&interface)
                    .map_or(true, |hash| self.book.in_process_online(&hash));
                (destination, interface, hops, online)
            })
            .collect();
        let mut asked = 0;
        for (destination, hash) in claim_unasked(
            return_home_candidates(&rows, &returned, &offers, wanted),
            asked_before,
        ) {
            debug!(
                "Mesh is asking for a shorter path to {} over an interface that came back",
                short(&destination)
            );
            self.transport.request_path(&hash, Some(iface), None).await;
            asked += 1;
        }
        asked
    }
}

/// One try of a link: its timeout, whether the link should leave the path request to
/// its caller (`path_requested`), and whether a path request for the destination was
/// actually sent just before it, by this call or the resolve that led to it (`asked`):
/// only such a try is a first contact. A `foreground` try is one a user typed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LinkTry {
    pub link_timeout: Duration,
    pub path_requested: bool,
    pub asked: bool,
    pub foreground: bool,
}

/// How a caller's error is read for recovery: the link error it carries, if any.
pub(crate) type LinkErrorOf<E> = fn(&mut E) -> Option<&mut RequestError>;

/// `LinkErrorOf` for a request's own error.
pub(crate) fn the_error(err: &mut RequestError) -> Option<&mut RequestError> {
    Some(err)
}

/// `LinkErrorOf` for a post to a propagation node.
pub(crate) fn post_link_error(err: &mut PropagationError) -> Option<&mut RequestError> {
    match err {
        PropagationError::Link(err) => Some(err),
        _ => None,
    }
}

/// `LinkErrorOf` for a fetch from a propagation node.
pub(crate) fn fetch_link_error(err: &mut SyncError) -> Option<&mut RequestError> {
    match err {
        SyncError::Link(err) => Some(err),
        _ => None,
    }
}

impl Routes<'_> {
    /// Runs `attempt`, and once more when it fails in a way a stale or far route explains:
    /// the path is dropped and asked for first, and the progress line says so once; a
    /// first contact over a sound path is tried again as it is. A path a network change
    /// marked suspect is replaced before the first try, and a call asks for a path at
    /// most once: a failure after any ask, the caller's own, the mark's or the link's own
    /// wait for a path it lacked, is tried again as it is. The link's ask is read off a
    /// path learned after the first try started. The retry's link timeout is sized from
    /// the route; a retry that still sees no link come up says a far peer can take longer,
    /// naming `who`, and never that the peer left. Outside the foreground, a failed link
    /// drops and asks for a destination's path at most once per `DROP_ASK_COOLDOWN` until
    /// a link to it comes up, and is tried once more as it is otherwise; the mark's
    /// replacement, driven by a network change, is not held back.
    pub(crate) async fn recovering<T, E, Fut>(
        &self,
        destination: &AddressHash,
        who: impl Fn() -> String,
        first: LinkTry,
        mut attempt: impl FnMut(LinkTry) -> Fut,
        link_error: LinkErrorOf<E>,
    ) -> Result<T, E>
    where
        Fut: Future<Output = Result<T, E>>,
    {
        let destination_hex = destination.to_hex_string();
        let dest8 = short(&destination_hex).to_string();
        let mut first = first;
        let mut said = false;
        // Taken whether or not this node holds a path itself: rnsd may still hold the
        // stale row, and would answer a path request from it. A path learned again since
        // the mark, as from the session's own greeting, is sound and is left alone.
        if self.book.take_mark(&destination_hex)
            && matches!(
                self.facts(destination).await.suspicion(),
                Suspicion::Suspect(_)
            )
        {
            debug!(
                "Mesh path to {dest8} rests on an interface that changed; asking the network for a new one first"
            );
            say_progress(&stale_route_sentence(&who()));
            said = true;
            self.drop_and_ask(destination, PATH_REQUEST_TIMEOUT).await;
            first.path_requested = true;
            first.asked = true;
        }
        let started = SystemTime::now();
        let mut outcome = attempt(first).await;
        let Err(err) = &mut outcome else {
            self.book.clear_drop_ask(&destination_hex);
            return outcome;
        };
        let Some(failed) = link_error(err) else {
            return outcome;
        };
        if !link_level(failed) {
            if link_came_up(failed) {
                self.book.clear_drop_ask(&destination_hex);
            }
            return outcome;
        }
        let facts = self.facts(destination).await;
        // A first contact is a try made after a path request in this call. Opening a link
        // asks for a path it lacks without telling this call, so a path learned after the
        // try started counts as asked for; an older path's age is no evidence of one, as
        // every announce refreshes it.
        let learned_in_call = matches!(
            &facts,
            RouteFacts::Known { learned_at, .. } if *learned_at + LEARNED_SLACK >= started
        );
        let first_contact = first.asked || learned_in_call;
        let first_never_linked = matches!(
            failed,
            RequestError::LinkActivationTimeout { .. } | RequestError::LinkNotOpened(_)
        );
        let suspicion = facts.suspicion();
        let mut recovery = decide(failed, suspicion, first_contact);
        // One path request per call: a path already asked for in it is not asked for again.
        if recovery == Recovery::DropAndAsk && first_contact {
            recovery = Recovery::RetryOnce;
        }
        let mut cooled_down = false;
        match recovery {
            Recovery::Report => return outcome,
            Recovery::DropAndAsk
                if !self.book.claim_drop_ask(
                    &destination_hex,
                    std::time::Instant::now(),
                    first.foreground,
                ) =>
            {
                cooled_down = true;
                debug!(
                    "Mesh link to {dest8} failed over its path ({suspicion:?}): {}; its path was dropped and asked for within {} s, so it is tried once more as it is",
                    redact_hashes(&failed.to_string()),
                    DROP_ASK_COOLDOWN.as_secs()
                );
            }
            Recovery::DropAndAsk => {
                debug!(
                    "Mesh link to {dest8} failed over its path ({suspicion:?}): {}; dropping it and asking the network once",
                    redact_hashes(&failed.to_string())
                );
                if !said {
                    say_progress(&stale_route_sentence(&who()));
                }
                if !self.drop_and_ask(destination, PATH_REQUEST_TIMEOUT).await {
                    debug!("Mesh found no new path to {dest8}");
                }
            }
            Recovery::RetryOnce => debug!(
                "Mesh link to {dest8} failed over a path already asked for in this call; trying it once more as it is"
            ),
        }
        let link_timeout = self.retry_timeout(destination, first.link_timeout).await;
        // A cooled-down retry follows no path request, so it keeps the first try's flags:
        // `path_requested` would fail a missing path at once instead of asking for it.
        let (path_requested, asked) = if cooled_down {
            (first.path_requested, first.asked)
        } else {
            (true, true)
        };
        let mut retried = attempt(LinkTry {
            link_timeout,
            path_requested,
            asked,
            foreground: first.foreground,
        })
        .await;
        let retry_linked = match &mut retried {
            Ok(_) => true,
            Err(err) => link_error(err).is_some_and(|failed| link_came_up(failed)),
        };
        if retry_linked {
            self.book.clear_drop_ask(&destination_hex);
        }
        // A retry that found no path at all says less than the first failure did.
        if let Err(err) = &mut retried
            && matches!(link_error(err), Some(RequestError::LinkNotOpened(_)))
            && !self.transport.has_path(destination).await
        {
            return outcome;
        }
        if let Err(err) = &mut retried
            && let Some(RequestError::LinkActivationTimeout {
                retried_to,
                recently_seen,
                ..
            }) = link_error(err)
        {
            *retried_to = Some(who());
            *recently_seen = false;
        }
        // The first link never came up and the retry's did, so the request went out on
        // it: a silence now may be the answer still on its way, not a session that never
        // heard it. Only a message is relabelled: its sender would otherwise store a
        // second copy with a propagation node, while every other request keeps the
        // timeout its caller reads as the session's silence.
        if first_never_linked
            && let Err(err) = &mut retried
            && let Some(failed) = link_error(err)
            && let RequestError::Timeout { path, after } = failed
            && path == MESSAGE_PATH
        {
            debug!(
                "Mesh request {path} to {dest8} went out on a link that came up late and was not answered within {:.1} s",
                after.as_secs_f64()
            );
            *failed = RequestError::LateLinkUnanswered {
                path: std::mem::take(path),
                after: *after,
            };
        }
        retried
    }
}

/// The rnsd half of the route checks against a stand-in for rnsd's RPC listener: the
/// CPython stdlib handshake, then one request and one reply per connection.
#[cfg(all(test, unix))]
mod rnsd_tests {
    use super::*;
    use crate::mesh::lan_count::RnsdLocator;
    use crate::mesh::node::transport_config;
    use crate::mesh::test_support::{TempDir, map, routes_over};
    use crate::mesh::upstream::TransitionKind;
    use hmac::{Hmac, Mac};
    use rmpv::Value;
    use rns_transport::identity::PrivateIdentity;
    use rns_transport::rand_core::OsRng;
    use sha2::Sha256;
    use std::collections::VecDeque;
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    const KEY: [u8; 32] = [0x5a; 32];
    const CHALLENGE: &[u8] = b"#CHALLENGE#";
    const WELCOME: &[u8] = b"#WELCOME#";
    const DIGEST: &[u8] = b"{sha256}";
    const TEAM_RELAY: &str = "TCPInterface[Team Relay/192.168.0.84:4244]";
    const PUBLIC_HUB: &str = "TCPInterface[Public Hub/reticulum.nepamesh.com:4242]";

    fn frame(payload: &[u8]) -> Vec<u8> {
        let mut out = i32::try_from(payload.len()).unwrap().to_be_bytes().to_vec();
        out.extend_from_slice(payload);
        out
    }

    async fn recv_frame<S: AsyncRead + Unpin>(stream: &mut S) -> std::io::Result<Vec<u8>> {
        let mut header = [0u8; 4];
        stream.read_exact(&mut header).await?;
        let mut payload = vec![0u8; usize::try_from(i32::from_be_bytes(header)).unwrap()];
        stream.read_exact(&mut payload).await?;
        Ok(payload)
    }

    fn answer(message: &[u8]) -> Vec<u8> {
        let mut mac = Hmac::<Sha256>::new_from_slice(&KEY).unwrap();
        mac.update(message);
        let mut out = DIGEST.to_vec();
        out.extend_from_slice(&mac.finalize().into_bytes());
        out
    }

    /// The request's verb and target: `("get", "path_table")`, `("drop", "path")`.
    fn verb(request: &Value) -> (String, String) {
        let map = request.as_map().unwrap();
        for (key, value) in map {
            let key = key.as_str().unwrap();
            if key == "get" || key == "drop" {
                return (key.to_string(), value.as_str().unwrap().to_string());
            }
        }
        panic!("no verb in {request:?}");
    }

    /// A stand-in rnsd answering each request with `reply`, keeping the verbs in order.
    struct FakeRnsd {
        port: u16,
        asked: Arc<Mutex<Vec<(String, String)>>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl FakeRnsd {
        async fn start(reply: impl Fn(&(String, String)) -> Value + Send + Sync + 'static) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let asked = Arc::new(Mutex::new(Vec::new()));
            let log = asked.clone();
            let reply = Arc::new(reply);
            let task = tokio::spawn(async move {
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        return;
                    };
                    let (log, reply) = (log.clone(), reply.clone());
                    tokio::spawn(async move {
                        let mut message = DIGEST.to_vec();
                        message.extend_from_slice(&[0x42; 40]);
                        let mut challenge = CHALLENGE.to_vec();
                        challenge.extend_from_slice(&message);
                        stream.write_all(&frame(&challenge)).await.unwrap();
                        assert_eq!(recv_frame(&mut stream).await.unwrap(), answer(&message));
                        stream.write_all(&frame(WELCOME)).await.unwrap();
                        let theirs = recv_frame(&mut stream).await.unwrap();
                        let ours = answer(&theirs[CHALLENGE.len()..]);
                        stream.write_all(&frame(&ours)).await.unwrap();
                        assert_eq!(recv_frame(&mut stream).await.unwrap(), WELCOME);
                        let request = recv_frame(&mut stream).await.unwrap();
                        let request = rmpv::decode::read_value(&mut request.as_slice()).unwrap();
                        let verb = verb(&request);
                        log.lock().push(verb.clone());
                        let mut packed = Vec::new();
                        rmpv::encode::write_value(&mut packed, &reply(&verb)).unwrap();
                        stream.write_all(&frame(&packed)).await.unwrap();
                        let _ = stream.shutdown().await;
                    });
                }
            });
            Self { port, asked, task }
        }

        fn asked(&self) -> Vec<(String, String)> {
            self.asked.lock().clone()
        }

        fn reader(&self, tmp: &TempDir) -> RnsdLanReader {
            let dir = tmp.path.join("rnsd");
            std::fs::create_dir_all(&dir).unwrap();
            let key: String = KEY.iter().map(|byte| format!("{byte:02x}")).collect();
            std::fs::write(
                dir.join("config"),
                format!(
                    "[reticulum]\n  rpc_key = {key}\n  shared_instance_type = tcp\n  instance_control_port = {}\n",
                    self.port
                ),
            )
            .unwrap();
            RnsdLanReader::new(
                RnsdLocator {
                    dir_override: Some(dir),
                },
                "default",
            )
        }
    }

    impl Drop for FakeRnsd {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    fn stat(name: &str, online: bool) -> Value {
        map(vec![
            ("name", Value::from(name)),
            ("short_name", Value::from("relay")),
            ("type", Value::from("TCPClientInterface")),
            ("status", Value::from(online)),
            ("rxb", Value::from(0)),
            ("txb", Value::from(0)),
        ])
    }

    /// rnsd answering for one row to `destination` over `TEAM_RELAY`, learned `age` ago,
    /// with Team Relay `online` and the Public Hub up; a drop answers true and the next
    /// hop then reads "None", as after rnsd's cull.
    async fn rnsd_with_row(destination: AddressHash, age: Duration, online: bool) -> FakeRnsd {
        rnsd_with_row_learned(destination, SystemTime::now() - age, online).await
    }

    /// `rnsd_with_row` for a row learned at `learned`.
    async fn rnsd_with_row_learned(
        destination: AddressHash,
        learned: SystemTime,
        online: bool,
    ) -> FakeRnsd {
        let learned = learned
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        FakeRnsd::start(move |(verb, what)| match (verb.as_str(), what.as_str()) {
            ("get", "path_table") => Value::Array(vec![map(vec![
                ("hash", Value::Binary(destination.as_slice().to_vec())),
                ("timestamp", Value::F64(learned)),
                ("via", Value::Binary(vec![0x11; 16])),
                ("hops", Value::from(1)),
                ("expires", Value::F64(learned + 604_800.0)),
                ("interface", Value::from(TEAM_RELAY)),
            ])]),
            ("get", "interface_stats") => map(vec![(
                "interfaces",
                Value::Array(vec![stat(TEAM_RELAY, online), stat(PUBLIC_HUB, true)]),
            )]),
            ("drop", "path") => Value::from(true),
            ("get", "next_hop_if_name") => Value::from("None"),
            ("get", "first_hop_timeout") => Value::F64(6.05),
            other => panic!("unexpected request {other:?}"),
        })
        .await
    }

    fn transport() -> Transport {
        Transport::new(transport_config(
            "routes",
            &PrivateIdentity::new_from_rand(OsRng),
            false,
        ))
    }

    fn destination() -> AddressHash {
        AddressHash::new_from_hex_string(&"ab".repeat(16)).unwrap()
    }

    /// One path table read answers which of the wanted destinations rnsd holds a live row
    /// for: an unwanted row and a dropped one (timestamp zero) are left out, and a table
    /// that cannot be read, or no rnsd at all, answers nothing.
    #[tokio::test]
    async fn rnsd_holds_answers_the_wanted_live_rows_from_one_read() {
        let tmp = TempDir::new("routes-rnsd-holds");
        let hash = |byte: &str| AddressHash::new_from_hex_string(&byte.repeat(16)).unwrap();
        let (live, dropped, unwanted, absent) = (hash("a1"), hash("a2"), hash("a3"), hash("a4"));
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        let row = |destination: AddressHash, timestamp: f64| {
            map(vec![
                ("hash", Value::Binary(destination.as_slice().to_vec())),
                ("timestamp", Value::F64(timestamp)),
                ("via", Value::Binary(vec![0x11; 16])),
                ("hops", Value::from(1)),
                ("expires", Value::F64(now + 604_800.0)),
                ("interface", Value::from(TEAM_RELAY)),
            ])
        };
        let table = Value::Array(vec![row(live, now), row(dropped, 0.0), row(unwanted, now)]);
        let rnsd = FakeRnsd::start(move |(verb, what)| match (verb.as_str(), what.as_str()) {
            ("get", "path_table") => table.clone(),
            other => panic!("unexpected request {other:?}"),
        })
        .await;
        let reader = rnsd.reader(&tmp);
        let transport = transport();
        let transitions = InterfaceTransitions::default();
        let book = RouteBook::default();
        let mut routes = Routes {
            transport: &transport,
            rnsd: Some(&reader),
            transitions: &transitions,
            book: &book,
            own_via_rnsd: true,
        };

        assert_eq!(
            routes.rnsd_holds(&[live, dropped, absent]).await,
            Some(HashSet::from([live]))
        );
        assert_eq!(
            rnsd.asked(),
            [("get".to_string(), "path_table".to_string())]
        );

        let garbled_tmp = TempDir::new("routes-rnsd-holds-garbled");
        let garbled = FakeRnsd::start(|_| Value::from("not a table")).await;
        let garbled_reader = garbled.reader(&garbled_tmp);
        routes.rnsd = Some(&garbled_reader);
        assert_eq!(routes.rnsd_holds(&[live]).await, None);

        routes.rnsd = None;
        assert_eq!(routes.rnsd_holds(&[live]).await, None);
    }

    #[test]
    fn a_path_refresh_is_claimed_once_per_gap() {
        let book = RouteBook::default();
        let start = std::time::Instant::now();
        assert!(book.claim_refresh("ab", start));
        assert!(book.refresh_in_flight("ab"));
        book.settle_refresh("ab");
        assert!(!book.refresh_in_flight("ab"));
        assert!(!book.claim_refresh("ab", start + PATH_REFRESH_GAP / 2));
        assert!(book.claim_refresh("cd", start + PATH_REFRESH_GAP / 2));
        assert!(book.claim_refresh("ab", start + PATH_REFRESH_GAP));
        book.release_refresh("cd");
        assert!(!book.refresh_in_flight("cd"));
        assert!(book.claim_refresh("cd", start + PATH_REFRESH_GAP));
    }

    /// rnsd's row over an interface it reads offline is suspect, joined to the stats by
    /// the interface's full name; recovering drops it settled (the drop, then the next hop
    /// read until "None") before asking the network, and sizes the retry from rnsd's
    /// first-hop figure.
    #[tokio::test]
    async fn rnsds_row_over_an_offline_interface_is_dropped_settled_and_asked_for() {
        let tmp = TempDir::new("routes-rnsd-offline");
        let rnsd = rnsd_with_row(destination(), Duration::from_secs(60), false).await;
        let reader = rnsd.reader(&tmp);
        let transport = transport();
        let transitions = InterfaceTransitions::default();
        let book = RouteBook::default();
        let routes = routes_over(&transport, Some(&reader), &transitions, &book, true);

        let facts = routes.facts(&destination()).await;
        assert!(
            matches!(&facts, RouteFacts::Known { interface, online: Some(false), hops: 1, .. } if interface == TEAM_RELAY),
            "{facts:?}"
        );
        assert_eq!(
            facts.suspicion(),
            Suspicion::Suspect(SuspectWhy::InterfaceDown)
        );

        let before = rnsd.asked().len();
        assert!(
            !routes
                .drop_and_ask(&destination(), Duration::from_millis(50))
                .await
        );
        let drop: Vec<(String, String)> = rnsd.asked()[before..].to_vec();
        assert_eq!(
            drop,
            [
                ("drop".to_string(), "path".to_string()),
                ("get".to_string(), "next_hop_if_name".to_string()),
            ],
            "the drop is settled before the path request"
        );

        let hops = transport.hops_to(&destination()).await;
        assert_eq!(
            routes
                .retry_timeout(&destination(), Duration::from_secs(10))
                .await,
            retry_link_timeout(
                Some(Duration::from_secs_f64(6.05)),
                hops,
                Duration::from_secs(10)
            )
        );
    }

    /// A row over an interface that is up is sound until that interface comes back after
    /// the row was learned, or the host's network changes after it.
    #[tokio::test]
    async fn rnsds_row_is_suspect_once_its_interface_came_back_since() {
        let tmp = TempDir::new("routes-rnsd-returned");
        let rnsd = rnsd_with_row(destination(), Duration::from_secs(60), true).await;
        let reader = rnsd.reader(&tmp);
        let transport = transport();
        let transitions = InterfaceTransitions::default();
        let book = RouteBook::default();
        let routes = routes_over(&transport, Some(&reader), &transitions, &book, true);
        assert_eq!(
            routes.facts(&destination()).await.suspicion(),
            Suspicion::Sound
        );

        transitions.record(PUBLIC_HUB, TransitionKind::Up, SystemTime::now());
        assert_eq!(
            routes.facts(&destination()).await.suspicion(),
            Suspicion::Sound,
            "another interface came back"
        );
        transitions.record(TEAM_RELAY, TransitionKind::Up, SystemTime::now());
        assert_eq!(
            routes.facts(&destination()).await.suspicion(),
            Suspicion::Suspect(SuspectWhy::ChangedSince)
        );

        let moved = InterfaceTransitions::default();
        moved.record("en0", TransitionKind::AddressesChanged, SystemTime::now());
        let routes = Routes {
            transitions: &moved,
            ..routes
        };
        assert_eq!(
            routes.facts(&destination()).await.suspicion(),
            Suspicion::Suspect(SuspectWhy::ChangedSince)
        );
        assert_eq!(
            routes
                .destinations_over(&Affected::Interface(TEAM_RELAY.to_string()))
                .await,
            [destination().to_hex_string()]
        );
        assert!(
            routes
                .destinations_over(&Affected::Interface(PUBLIC_HUB.to_string()))
                .await
                .is_empty()
        );
    }

    /// A path rnsd holds over an interface that is down gives way to an announce that
    /// arrived over one that is up, whatever its hops: the row is dropped settled and
    /// asked for again, once per `PREFERENCE_GAP`. Over an interface that is up it stays.
    #[tokio::test]
    async fn a_path_over_a_down_interface_gives_way_to_an_announce_over_an_up_one() {
        for (online, replaced) in [(false, true), (true, false)] {
            let tmp = TempDir::new("routes-prefer-up");
            let rnsd = rnsd_with_row(destination(), Duration::from_secs(60), online).await;
            let reader = rnsd.reader(&tmp);
            // The stats read the LAN row makes, which tells the preference an upstream is
            // down at all.
            reader.read().await;
            let transport = transport();
            let transitions = InterfaceTransitions::default();
            let book = RouteBook::default();
            let routes = routes_over(&transport, Some(&reader), &transitions, &book, true);
            let arrival = AddressHash::new_from_hex_string(&"cd".repeat(16)).unwrap();
            assert_eq!(
                routes.prefer_up(&destination(), arrival).await,
                replaced,
                "Team Relay online: {online}"
            );
            let dropped = rnsd
                .asked()
                .contains(&("drop".to_string(), "path".to_string()));
            assert_eq!(dropped, replaced, "{:?}", rnsd.asked());
            if replaced {
                assert!(
                    !routes.prefer_up(&destination(), arrival).await,
                    "weighed at most once per gap"
                );
            }
        }
    }

    fn never_linked() -> RequestError {
        RequestError::LinkActivationTimeout {
            path: "/status".to_string(),
            after: Duration::from_secs(10),
            recently_seen: false,
            retried_to: None,
        }
    }

    /// Whether a transition marked the path before the request: `AfterChange` with Team
    /// Relay coming back since the row was learned, `Refreshed` with the row learned again
    /// since.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Mark {
        No,
        AfterChange,
        Refreshed,
    }

    /// What `recovering` did: the tries it made, the progress lines it said, and the
    /// paths it dropped in rnsd.
    struct Run {
        tries: Vec<LinkTry>,
        said: Vec<String>,
        drops: usize,
        outcome: Result<(), RequestError>,
    }

    /// `recovering` over rnsd's row learned `age` ago with Team Relay `online`, the first
    /// try failing with `first` and the second with `second`, inside a typed command.
    async fn recover(
        tag: &str,
        age: Duration,
        online: bool,
        marked: Mark,
        asked: bool,
        first: Option<RequestError>,
        second: Option<RequestError>,
    ) -> Run {
        let learned = SystemTime::now() - age;
        recover_learned(tag, learned, online, marked, asked, first, second).await
    }

    /// `recover` over rnsd's row learned at `learned`.
    async fn recover_learned(
        tag: &str,
        learned: SystemTime,
        online: bool,
        marked: Mark,
        asked: bool,
        first: Option<RequestError>,
        second: Option<RequestError>,
    ) -> Run {
        let first_try = LinkTry {
            link_timeout: Duration::from_secs(10),
            path_requested: asked,
            asked,
            foreground: false,
        };
        let book = RouteBook::default();
        recover_on(
            &book,
            tag,
            learned,
            online,
            marked,
            first_try,
            [first, second],
        )
        .await
    }

    /// `recover_learned` on `book`, which outlives the call, starting with `first_try`
    /// and answering the tries with `answers` in turn.
    async fn recover_on(
        book: &RouteBook,
        tag: &str,
        learned: SystemTime,
        online: bool,
        marked: Mark,
        first_try: LinkTry,
        answers: [Option<RequestError>; 2],
    ) -> Run {
        let tmp = TempDir::new(tag);
        let rnsd = rnsd_with_row_learned(destination(), learned, online).await;
        let reader = rnsd.reader(&tmp);
        let transport = transport();
        let transitions = InterfaceTransitions::default();
        if marked != Mark::No {
            book.mark([destination().to_hex_string()]);
        }
        if marked == Mark::AfterChange {
            transitions.record(TEAM_RELAY, TransitionKind::Up, SystemTime::now());
        }
        let routes = routes_over(&transport, Some(&reader), &transitions, book, true);
        let tries = Mutex::new(Vec::new());
        let answers = Mutex::new(VecDeque::from(answers));
        let said = Arc::new(Mutex::new(Vec::new()));
        let sink = said.clone();
        let outcome = with_progress(
            Arc::new(move |text: &str| sink.lock().push(text.to_string())),
            routes.recovering(
                &destination(),
                || "Ann / laptop".to_string(),
                first_try,
                |link| {
                    tries.lock().push(link);
                    let answer = answers.lock().pop_front().flatten();
                    async move { answer.map_or(Ok(()), Err) }
                },
                the_error,
            ),
        )
        .await;
        let said = said.lock().clone();
        let drops = rnsd
            .asked()
            .iter()
            .filter(|verb| *verb == &("drop".to_string(), "path".to_string()))
            .count();
        Run {
            tries: tries.into_inner(),
            said,
            drops,
            outcome,
        }
    }

    const STALE: &str =
        "The route to Ann / laptop looked stale; asking the network for a new one...";

    /// A link that never came up over a row whose interface is offline is retried once,
    /// on a route asked for and with the timeout sized from the first hop, and the
    /// progress line says the route looked stale once.
    #[tokio::test]
    async fn a_failed_link_over_an_offline_interface_is_retried_once_and_said_once() {
        let run = recover(
            "routes-recover-offline",
            Duration::from_secs(3600),
            false,
            Mark::No,
            false,
            Some(never_linked()),
            None,
        )
        .await;
        assert_eq!(run.outcome, Ok(()));
        assert_eq!(run.drops, 1, "rnsd's row is dropped once");
        assert_eq!(run.tries.len(), 2);
        assert!(run.tries[1].path_requested);
        assert!(run.tries[1].link_timeout > Duration::from_secs(10));
        assert_eq!(run.said, [STALE]);
    }

    /// A first contact, a link right after a path request was sent, that never came up
    /// is tried once more as it is, without dropping the path and with the timeout sized
    /// from rnsd's first hop, saying nothing of a stale route; when the second try fails
    /// too, the error names the session and says a far session can take longer, never that
    /// it left.
    #[tokio::test]
    async fn a_first_contact_is_retried_once_and_reports_the_far_peer_wording() {
        let run = recover(
            "routes-recover-first-contact",
            Duration::from_secs(3600),
            true,
            Mark::No,
            true,
            Some(never_linked()),
            Some(never_linked()),
        )
        .await;
        assert_eq!(run.tries.len(), 2);
        assert_eq!(run.drops, 0, "a sound path is never dropped");
        assert_eq!(
            run.tries[1].link_timeout,
            retry_link_timeout(
                Some(Duration::from_secs_f64(6.05)),
                1,
                Duration::from_secs(10)
            )
        );
        assert!(run.said.is_empty(), "{:?}", run.said);
        let err = run.outcome.unwrap_err();
        assert!(
            matches!(
                &err,
                RequestError::LinkActivationTimeout { retried_to: Some(who), recently_seen: false, .. } if who == "Ann / laptop"
            ),
            "{err:?}"
        );
        let text = format!("{err}. {}.", crate::mesh::request::request_remedy(&err));
        assert_eq!(
            text,
            "No mesh link to Ann / laptop came up within 10 s. Far sessions (several hops, a public gateway) can take longer; try once more. `.mesh people list` shows when it was last heard."
        );
        assert!(!text.contains("may have left"), "{text}");
    }

    /// The first link never came up, the retry's did and carried the request, and no
    /// answer followed: the silence is reported as a request that may have arrived, never
    /// as the plain timeout a caller would store with a propagation node. A retry that
    /// failed another way, or a first try that timed out on an active link, keeps its
    /// error.
    #[tokio::test]
    async fn a_request_sent_on_the_retrys_late_link_and_unanswered_may_have_arrived() {
        let unanswered = || RequestError::Timeout {
            path: "/message".to_string(),
            after: Duration::from_secs(30),
        };
        let run = recover(
            "routes-recover-late-link",
            Duration::from_secs(3600),
            true,
            Mark::No,
            true,
            Some(never_linked()),
            Some(unanswered()),
        )
        .await;
        assert_eq!(run.tries.len(), 2);
        let err = run.outcome.unwrap_err();
        assert_eq!(
            err,
            RequestError::LateLinkUnanswered {
                path: "/message".to_string(),
                after: Duration::from_secs(30),
            }
        );
        assert!(!err.falls_back_to_store(), "never stored as well");
        assert_eq!(
            err.to_string(),
            "The request went out on a mesh link that came up late, and no answer came within 30 s; it may have arrived"
        );

        let status_timeout = RequestError::Timeout {
            path: "/status".to_string(),
            after: Duration::from_secs(30),
        };
        let run = recover(
            "routes-recover-late-link-status",
            Duration::from_secs(3600),
            true,
            Mark::No,
            true,
            Some(never_linked()),
            Some(status_timeout.clone()),
        )
        .await;
        assert_eq!(
            run.outcome,
            Err(status_timeout),
            "only a message is relabelled; another request keeps the timeout its caller reads"
        );

        let run = recover(
            "routes-recover-late-link-dropped",
            Duration::from_secs(3600),
            true,
            Mark::No,
            true,
            Some(never_linked()),
            Some(RequestError::LinkDropped),
        )
        .await;
        assert_eq!(run.outcome, Err(RequestError::LinkDropped));

        let run = recover(
            "routes-recover-first-timeout",
            Duration::from_secs(3600),
            true,
            Mark::No,
            true,
            Some(unanswered()),
            None,
        )
        .await;
        assert_eq!(
            run.tries.len(),
            1,
            "a timeout on an active link is not retried"
        );
        assert_eq!(run.outcome, Err(unanswered()));
    }

    /// Return home after an interface came back: a trusted destination rnsd routes the
    /// long way round, 3 hops over the Public Hub, has its row dropped and is asked for,
    /// once per transition however many interfaces come back in it. A destination on the
    /// interface that came back is not asked, and a new transition asks again.
    #[tokio::test]
    async fn return_home_asks_once_per_transition_for_a_destination_on_a_longer_path_elsewhere() {
        let tmp = TempDir::new("routes-return-home");
        let learned = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        let rnsd = FakeRnsd::start(move |(verb, what)| match (verb.as_str(), what.as_str()) {
            ("get", "path_table") => Value::Array(vec![map(vec![
                ("hash", Value::Binary(destination().as_slice().to_vec())),
                ("timestamp", Value::F64(learned)),
                ("via", Value::Binary(vec![0x11; 16])),
                ("hops", Value::from(3)),
                ("expires", Value::F64(learned + 604_800.0)),
                ("interface", Value::from(PUBLIC_HUB)),
            ])]),
            ("get", "interface_stats") => map(vec![(
                "interfaces",
                Value::Array(vec![stat(TEAM_RELAY, true), stat(PUBLIC_HUB, true)]),
            )]),
            ("drop", "path") => Value::from(true),
            ("get", "next_hop_if_name") => Value::from("None"),
            other => panic!("unexpected request {other:?}"),
        })
        .await;
        let reader = rnsd.reader(&tmp);
        let transport = transport();
        let transitions = InterfaceTransitions::default();
        let book = RouteBook::default();
        // Before each went down, Team Relay and the propagation node reached the
        // destination in fewer hops than the hub's 3, and the hub in 3.
        let dest = destination().to_hex_string();
        book.remember_offers(OfferKey::Rnsd(TEAM_RELAY.into()), [(dest.clone(), 1)]);
        book.remember_offers(
            OfferKey::Rnsd("TCPInterface[Propagation Node]".into()),
            [(dest.clone(), 2)],
        );
        book.remember_offers(OfferKey::Rnsd(PUBLIC_HUB.into()), [(dest, 3)]);
        let routes = routes_over(&transport, Some(&reader), &transitions, &book, true);
        let drops = || {
            rnsd.asked()
                .iter()
                .filter(|verb| *verb == &("drop".to_string(), "path".to_string()))
                .count()
        };
        let wanted: HashSet<String> = [destination().to_hex_string()].into();
        let asked = Mutex::new(HashSet::new());

        assert_eq!(
            routes.return_home_rnsd(TEAM_RELAY, &wanted, &asked).await,
            1
        );
        assert_eq!(drops(), 1);
        assert_eq!(
            routes
                .return_home_rnsd("TCPInterface[Propagation Node]", &wanted, &asked)
                .await,
            0,
            "asked once in the transition"
        );
        assert_eq!(drops(), 1);

        asked.lock().clear();
        assert_eq!(
            routes.return_home_rnsd(PUBLIC_HUB, &wanted, &asked).await,
            0,
            "the path already runs over the interface that came back"
        );
        assert_eq!(
            routes
                .return_home_rnsd(TEAM_RELAY, &HashSet::new(), &asked)
                .await,
            0,
            "nothing wanted"
        );
        assert_eq!(
            routes.return_home_rnsd(TEAM_RELAY, &wanted, &asked).await,
            1,
            "a new transition asks again"
        );
        assert_eq!(drops(), 2);
    }

    /// rnsd holding one path to `destination()` over `interface`, `hops` away, with each of
    /// `states` (interface, online) as its interface stats; a drop answers true.
    async fn rnsd_routing(
        interface: &'static str,
        hops: u8,
        states: Vec<(&'static str, bool)>,
    ) -> FakeRnsd {
        let learned = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        FakeRnsd::start(move |(verb, what)| match (verb.as_str(), what.as_str()) {
            ("get", "path_table") => Value::Array(vec![map(vec![
                ("hash", Value::Binary(destination().as_slice().to_vec())),
                ("timestamp", Value::F64(learned)),
                ("via", Value::Binary(vec![0x11; 16])),
                ("hops", Value::from(hops)),
                ("expires", Value::F64(learned + 604_800.0)),
                ("interface", Value::from(interface)),
            ])]),
            ("get", "interface_stats") => map(vec![(
                "interfaces",
                Value::Array(
                    states
                        .iter()
                        .map(|(name, online)| stat(name, *online))
                        .collect(),
                ),
            )]),
            ("drop", "path") => Value::from(true),
            ("get", "next_hop_if_name") => Value::from("None"),
            other => panic!("unexpected request {other:?}"),
        })
        .await
    }

    fn drops_of(rnsd: &FakeRnsd) -> usize {
        rnsd.asked()
            .iter()
            .filter(|verb| *verb == &("drop".to_string(), "path".to_string()))
            .count()
    }

    /// The live hub flap: the path to a session is 2 hops over Team Relay, the short way,
    /// and the Public Hub comes back. Whatever the hub offered before it went down (the
    /// same 2 hops, its own 3, or nothing for this destination), the working path is not
    /// dropped and nothing says it runs the long way round.
    #[tokio::test]
    async fn a_hub_flap_leaves_a_shorter_lan_path_alone() {
        crate::testing::install_log_collector();
        let tmp = TempDir::new("routes-return-home-hub-flap");
        let rnsd = rnsd_routing(TEAM_RELAY, 2, vec![(TEAM_RELAY, true), (PUBLIC_HUB, true)]).await;
        let reader = rnsd.reader(&tmp);
        let transport = transport();
        let transitions = InterfaceTransitions::default();
        let book = RouteBook::default();
        let routes = routes_over(&transport, Some(&reader), &transitions, &book, true);
        let dest = destination().to_hex_string();
        let wanted: HashSet<String> = [dest.clone()].into();
        let before = crate::testing::debug_snapshot().len();
        for offered in [Some(3), Some(2), None] {
            book.remember_offers(
                OfferKey::Rnsd(PUBLIC_HUB.into()),
                offered.map(|hops| (dest.clone(), hops)),
            );
            let asked = Mutex::new(HashSet::new());
            assert_eq!(
                routes.return_home_rnsd(PUBLIC_HUB, &wanted, &asked).await,
                0,
                "the hub offered {offered:?}"
            );
        }
        assert_eq!(drops_of(&rnsd), 0, "the LAN path stays");
        let long_way = crate::testing::debug_snapshot()[before..]
            .iter()
            .filter(|line| {
                line.contains("runs the long way round")
                    && line.contains(&format!("now that {PUBLIC_HUB} is back"))
            })
            .count();
        assert_eq!(long_way, 0);
    }

    /// The #110 case: away, the path is 3 hops over the Public Hub; Team Relay reached the
    /// destination in 2 when it went down, read from rnsd's rows then. When it comes back
    /// the hub row is dropped and asked for again.
    #[tokio::test]
    async fn a_lan_relay_that_returns_shorter_than_the_hub_path_asks_again() {
        let tmp = TempDir::new("routes-return-home-relay-back");
        let before_down =
            rnsd_routing(TEAM_RELAY, 2, vec![(TEAM_RELAY, true), (PUBLIC_HUB, true)]).await;
        let reader = before_down.reader(&tmp);
        let transport = transport();
        let transitions = InterfaceTransitions::default();
        let book = RouteBook::default();
        let routes = routes_over(&transport, Some(&reader), &transitions, &book, true);
        routes.remember_rnsd_offers(&[TEAM_RELAY.to_string()]).await;
        let dest = destination().to_hex_string();
        assert_eq!(
            book.offers_of(&OfferKey::Rnsd(TEAM_RELAY.into())),
            [(dest.clone(), 2)].into()
        );

        let away = TempDir::new("routes-return-home-relay-back-away");
        let rnsd = rnsd_routing(PUBLIC_HUB, 3, vec![(TEAM_RELAY, true), (PUBLIC_HUB, true)]).await;
        let reader = rnsd.reader(&away);
        let routes = Routes {
            rnsd: Some(&reader),
            ..routes
        };
        let wanted: HashSet<String> = [dest].into();
        let asked = Mutex::new(HashSet::new());
        assert_eq!(
            routes.return_home_rnsd(TEAM_RELAY, &wanted, &asked).await,
            1
        );
        assert_eq!(drops_of(&rnsd), 1, "the hub row is dropped and asked for");
    }

    /// A path over an interface that is down loses to the one that came back, which is
    /// up, even at the same hops (ANN-021); over an up interface the same hops stay.
    #[tokio::test]
    async fn a_path_over_a_down_interface_loses_to_the_returned_one_at_equal_hops() {
        let dest = destination().to_hex_string();
        let wanted: HashSet<String> = [dest.clone()].into();
        for (hub_up, expected) in [(false, 1), (true, 0)] {
            let tmp = TempDir::new("routes-return-home-up-beats-down");
            let rnsd = rnsd_routing(
                PUBLIC_HUB,
                2,
                vec![(TEAM_RELAY, true), (PUBLIC_HUB, hub_up)],
            )
            .await;
            let reader = rnsd.reader(&tmp);
            let transport = transport();
            let transitions = InterfaceTransitions::default();
            let book = RouteBook::default();
            book.remember_offers(OfferKey::Rnsd(TEAM_RELAY.into()), [(dest.clone(), 2)]);
            let routes = routes_over(&transport, Some(&reader), &transitions, &book, true);
            let asked = Mutex::new(HashSet::new());
            assert_eq!(
                routes.return_home_rnsd(TEAM_RELAY, &wanted, &asked).await,
                expected,
                "hub up: {hub_up}"
            );
            assert_eq!(drops_of(&rnsd), expected);
        }
    }

    /// At session start nothing has gone down this run, so nothing is known of what any
    /// interface offers: an interface read back at the first readings asks for nothing,
    /// even for a path 3 hops the other way, and rnsd is not even read.
    #[tokio::test]
    async fn session_start_runs_no_return_home_pass() {
        let tmp = TempDir::new("routes-return-home-start");
        let rnsd = rnsd_routing(PUBLIC_HUB, 3, vec![(TEAM_RELAY, true), (PUBLIC_HUB, true)]).await;
        let reader = rnsd.reader(&tmp);
        let transport = transport();
        let transitions = InterfaceTransitions::default();
        let book = RouteBook::default();
        let routes = routes_over(&transport, Some(&reader), &transitions, &book, true);
        let wanted: HashSet<String> = [destination().to_hex_string()].into();
        let asked = Mutex::new(HashSet::new());
        for returned in [TEAM_RELAY, PUBLIC_HUB, RNSD_LAN] {
            assert_eq!(routes.return_home_rnsd(returned, &wanted, &asked).await, 0);
        }
        assert!(rnsd.asked().is_empty(), "{:?}", rnsd.asked());
        let own = AddressHash::new_from_hex_string(&"cd".repeat(16)).unwrap();
        assert_eq!(routes.return_home_in_process(own, &wanted, &asked).await, 0);
    }

    /// rnsd's AutoInterface rows, whatever follows the prefix, are remembered as the one
    /// LAN, `RNSD_LAN`.
    #[tokio::test]
    async fn the_rnsd_lan_remembers_its_autointerface_paths() {
        let tmp = TempDir::new("routes-return-home-lan-offers");
        let rnsd = rnsd_routing("AutoInterface[Default Interface]", 1, Vec::new()).await;
        let reader = rnsd.reader(&tmp);
        let transport = transport();
        let transitions = InterfaceTransitions::default();
        let book = RouteBook::default();
        let routes = routes_over(&transport, Some(&reader), &transitions, &book, true);
        routes.remember_rnsd_offers(&[RNSD_LAN.to_string()]).await;
        assert_eq!(
            book.offers_of(&OfferKey::Rnsd(RNSD_LAN.into())),
            [(destination().to_hex_string(), 1)].into()
        );
    }

    /// A link that never came up over a sound path learned long ago may lead to an
    /// instance that moved: the path is dropped and asked for once and the link tried
    /// again, which comes up.
    #[tokio::test]
    async fn a_failed_link_over_a_sound_old_path_is_dropped_and_asked_for() {
        let run = recover(
            "routes-recover-sound",
            Duration::from_secs(3600),
            true,
            Mark::No,
            false,
            Some(never_linked()),
            None,
        )
        .await;
        assert_eq!(run.outcome, Ok(()));
        assert_eq!(run.tries.len(), 2);
        assert_eq!(run.drops, 1, "rnsd's row is dropped once");
        assert!(run.tries[1].path_requested);
        assert_eq!(run.said, [STALE]);
    }

    /// A link that came up over a sound path and failed is reported as it is, with no drop
    /// and no second ask.
    #[tokio::test]
    async fn a_link_that_came_up_and_failed_over_a_sound_path_is_reported_as_it_is() {
        let run = recover(
            "routes-recover-sound-first-contact",
            Duration::from_secs(3600),
            true,
            Mark::No,
            true,
            Some(RequestError::LinkFailed("request not sent".to_string())),
            None,
        )
        .await;
        assert_eq!(
            run.outcome,
            Err(RequestError::LinkFailed("request not sent".to_string()))
        );
        assert_eq!(run.tries.len(), 1);
        assert_eq!(run.drops, 0);
        assert!(run.said.is_empty());
    }

    /// A caller that already asked for the path before its try is not asked for again
    /// when the link then fails over a suspect path: it is tried once more as it is.
    #[tokio::test]
    async fn a_failed_link_over_a_suspect_path_already_asked_for_is_not_asked_for_again() {
        let run = recover(
            "routes-recover-suspect-asked",
            Duration::from_secs(3600),
            false,
            Mark::No,
            true,
            Some(never_linked()),
            None,
        )
        .await;
        assert_eq!(run.outcome, Ok(()));
        assert_eq!(run.tries.len(), 2);
        assert_eq!(run.drops, 0, "no drop and no second path request");
        assert!(run.said.is_empty());
    }

    /// A path learned after the first try started was asked for by opening the link: a
    /// link that then never came up is tried once more as it is after an activation
    /// timeout, and reported when no link was opened, never dropped or asked for again.
    #[tokio::test]
    async fn a_path_learned_during_the_call_is_not_asked_for_again() {
        let learned = || SystemTime::now() + Duration::from_millis(500);
        let run = recover_learned(
            "routes-recover-learned-in-call",
            learned(),
            true,
            Mark::No,
            false,
            Some(never_linked()),
            None,
        )
        .await;
        assert_eq!(run.outcome, Ok(()));
        assert_eq!(run.tries.len(), 2);
        assert_eq!(run.drops, 0, "no drop and no second path request");
        assert!(run.said.is_empty(), "{:?}", run.said);

        let not_opened = RequestError::LinkNotOpened("no link".to_string());
        let run = recover_learned(
            "routes-recover-learned-in-call-not-opened",
            learned(),
            true,
            Mark::No,
            false,
            Some(not_opened.clone()),
            None,
        )
        .await;
        assert_eq!(run.outcome, Err(not_opened));
        assert_eq!(run.tries.len(), 1);
        assert_eq!(run.drops, 0);
        assert!(run.said.is_empty(), "{:?}", run.said);
    }

    /// A first link that was never opened over a sound old path is dropped, asked for and
    /// retried; a message the retry's link carried and that went unanswered may have
    /// arrived, so it is never stored a second time.
    #[tokio::test]
    async fn a_message_sent_after_no_link_was_opened_and_unanswered_may_have_arrived() {
        let run = recover(
            "routes-recover-not-opened-late-link",
            Duration::from_secs(3600),
            true,
            Mark::No,
            false,
            Some(RequestError::LinkNotOpened("no link".to_string())),
            Some(RequestError::Timeout {
                path: MESSAGE_PATH.to_string(),
                after: Duration::from_secs(30),
            }),
        )
        .await;
        assert_eq!(run.tries.len(), 2);
        assert_eq!(run.drops, 1);
        assert_eq!(
            run.outcome,
            Err(RequestError::LateLinkUnanswered {
                path: MESSAGE_PATH.to_string(),
                after: Duration::from_secs(30),
            })
        );
    }

    /// A path a network change marked suspect is asked for before the first try, which
    /// then needs no second; the stale line is said once.
    #[tokio::test]
    async fn a_marked_path_is_asked_for_before_the_first_try() {
        let run = recover(
            "routes-recover-marked",
            Duration::from_secs(3600),
            true,
            Mark::AfterChange,
            false,
            None,
            None,
        )
        .await;
        assert_eq!(run.outcome, Ok(()));
        assert_eq!(run.tries.len(), 1);
        assert!(run.tries[0].path_requested);
        assert_eq!(run.said, [STALE]);
    }

    /// A marked path learned again since its interface changed, as from the session's
    /// own greeting, is sound: it is neither dropped nor asked for before the try.
    #[tokio::test]
    async fn a_marked_path_learned_again_since_is_left_alone() {
        let run = recover(
            "routes-recover-marked-refreshed",
            Duration::from_secs(3600),
            true,
            Mark::Refreshed,
            false,
            None,
            None,
        )
        .await;
        assert_eq!(run.outcome, Ok(()));
        assert_eq!(run.tries.len(), 1);
        assert_eq!(run.drops, 0);
        assert!(!run.tries[0].path_requested);
        assert!(run.said.is_empty());
    }

    /// An up path refreshed seconds ago is no first contact: a link over it that never
    /// came up drops it and asks once, like any sound path.
    #[tokio::test]
    async fn a_failed_link_over_a_sound_fresh_path_is_dropped_and_asked_for() {
        let run = recover(
            "routes-recover-fresh",
            Duration::from_secs(2),
            true,
            Mark::No,
            false,
            Some(never_linked()),
            None,
        )
        .await;
        assert_eq!(run.outcome, Ok(()));
        assert_eq!(run.tries.len(), 2);
        assert_eq!(run.drops, 1);
        assert_eq!(run.said, [STALE]);
    }

    /// A marked path whose first try, after its drop and ask, still fails over an
    /// interface that is down is tried once more without a second drop or path request.
    #[tokio::test]
    async fn a_marked_path_still_suspect_is_asked_for_once_per_call() {
        let run = recover(
            "routes-recover-marked-down",
            Duration::from_secs(3600),
            false,
            Mark::AfterChange,
            false,
            Some(never_linked()),
            None,
        )
        .await;
        assert_eq!(run.outcome, Ok(()));
        assert_eq!(run.tries.len(), 2);
        assert_eq!(run.drops, 1, "one drop and one path request per call");
        assert_eq!(run.said, [STALE]);
    }

    /// A link over a suspect path that fails both tries reports the far-session wording,
    /// never that the session may have left.
    #[tokio::test]
    async fn a_suspect_path_that_fails_twice_never_says_may_have_left() {
        let run = recover(
            "routes-recover-suspect-twice",
            Duration::from_secs(3600),
            false,
            Mark::No,
            false,
            Some(never_linked()),
            Some(never_linked()),
        )
        .await;
        assert_eq!(run.tries.len(), 2);
        let err = run.outcome.unwrap_err();
        let text = format!("{err}. {}.", crate::mesh::request::request_remedy(&err));
        assert!(!text.contains("may have left"), "{text}");
        assert!(text.contains("Far sessions"), "{text}");
    }

    /// One call over a sound old path on `book` whose tries are answered with `answers`,
    /// in the foreground or not.
    async fn recover_with_book(
        book: &RouteBook,
        tag: &str,
        foreground: bool,
        answers: [Option<RequestError>; 2],
    ) -> Run {
        let first_try = LinkTry {
            link_timeout: Duration::from_secs(10),
            path_requested: false,
            asked: false,
            foreground,
        };
        let learned = SystemTime::now() - Duration::from_secs(3600);
        recover_on(book, tag, learned, true, Mark::No, first_try, answers).await
    }

    /// A background loop whose links to a peer keep failing drops and asks for its path
    /// once per cooldown: the second failure inside it is tried once more as it is, with
    /// the retry's timeout and the first try's path flags, and no drop, no path request
    /// and no stale-route line.
    #[tokio::test]
    async fn a_background_failure_inside_the_cooldown_is_retried_without_a_drop() {
        let book = RouteBook::default();
        let failing = || [Some(never_linked()), Some(never_linked())];
        let run = recover_with_book(&book, "routes-cooldown-first", false, failing()).await;
        assert_eq!(run.drops, 1);
        assert_eq!(run.tries.len(), 2);

        let run = recover_with_book(&book, "routes-cooldown-second", false, failing()).await;
        assert_eq!(run.drops, 0, "no second drop and no second path request");
        assert_eq!(run.tries.len(), 2);
        assert_eq!(
            (run.tries[1].path_requested, run.tries[1].asked),
            (run.tries[0].path_requested, run.tries[0].asked)
        );
        assert!(!run.tries[1].path_requested);
        assert!(run.tries[1].link_timeout > Duration::from_secs(10));
        assert!(run.said.is_empty(), "{:?}", run.said);
    }

    /// A suspect path inside the cooldown that fails both tries still reports the
    /// far-session wording, never that the session may have left.
    #[tokio::test]
    async fn a_cooled_down_suspect_path_that_fails_twice_never_says_may_have_left() {
        let book = RouteBook::default();
        let first_try = LinkTry {
            link_timeout: Duration::from_secs(10),
            path_requested: false,
            asked: false,
            foreground: false,
        };
        let learned = SystemTime::now() - Duration::from_secs(3600);
        let failing = || [Some(never_linked()), Some(never_linked())];
        let tag = "routes-cooldown-suspect-first";
        let run = recover_on(&book, tag, learned, false, Mark::No, first_try, failing()).await;
        assert_eq!(run.drops, 1);
        let run = recover_on(
            &book,
            "routes-cooldown-suspect-second",
            learned,
            false,
            Mark::No,
            first_try,
            failing(),
        )
        .await;
        assert_eq!((run.drops, run.tries.len()), (0, 2));
        let err = run.outcome.unwrap_err();
        let text = format!("{err}. {}.", crate::mesh::request::request_remedy(&err));
        assert!(!text.contains("may have left"), "{text}");
        assert!(text.contains("Far sessions"), "{text}");
    }

    /// Once the cooldown has passed, a failed link drops and asks again.
    #[tokio::test]
    async fn a_failure_after_the_cooldown_drops_and_asks_again() {
        let book = RouteBook::default();
        let failing = || [Some(never_linked()), Some(never_linked())];
        recover_with_book(&book, "routes-cooldown-aged-first", false, failing()).await;
        book.age_drop_ask(&destination().to_hex_string(), DROP_ASK_COOLDOWN);

        let run = recover_with_book(&book, "routes-cooldown-aged-second", false, failing()).await;
        assert_eq!(run.drops, 1);
        assert_eq!(run.tries.len(), 2);
    }

    /// A link that comes up, on a first try or on the retry, ends the cooldown.
    #[tokio::test]
    async fn a_link_that_comes_up_ends_the_cooldown() {
        let failing = || [Some(never_linked()), Some(never_linked())];
        let book = RouteBook::default();
        recover_with_book(&book, "routes-cooldown-failed", false, failing()).await;
        let run = recover_with_book(&book, "routes-cooldown-first-up", false, [None, None]).await;
        assert_eq!(run.outcome, Ok(()));
        let run = recover_with_book(&book, "routes-cooldown-after-first", false, failing()).await;
        assert_eq!(run.drops, 1, "a first try that linked ended it");

        let book = RouteBook::default();
        let run = recover_with_book(
            &book,
            "routes-cooldown-retry-up",
            false,
            [Some(never_linked()), None],
        )
        .await;
        assert_eq!((run.drops, run.outcome), (1, Ok(())));
        let run = recover_with_book(&book, "routes-cooldown-after-retry", false, failing()).await;
        assert_eq!(run.drops, 1, "a retry that linked ended it");
    }

    /// Only an error that came over a link ends the cooldown: a refusal does, a node
    /// that stopped before any link does not, and neither does a link that came up and
    /// then failed, so a loop whose links keep failing that way drops once a window.
    #[tokio::test]
    async fn only_an_error_over_a_link_ends_the_cooldown() {
        let failing = || [Some(never_linked()), Some(never_linked())];
        let link_failed = || RequestError::LinkFailed("request not sent".to_string());
        for (answers, ends) in [
            (
                [
                    Some(RequestError::Refused(
                        crate::mesh::request::RefusalCode::Throttled,
                    )),
                    None,
                ],
                true,
            ),
            ([Some(RequestError::NotRunning), None], false),
            ([Some(link_failed()), Some(link_failed())], false),
        ] {
            let book = RouteBook::default();
            recover_with_book(&book, "routes-cooldown-err-failed", false, failing()).await;
            let label = format!("{answers:?}");
            let run = recover_with_book(&book, "routes-cooldown-err", false, answers).await;
            assert_eq!(run.drops, 0, "{label}");
            let run = recover_with_book(&book, "routes-cooldown-err-after", false, failing()).await;
            assert_eq!(run.drops, usize::from(ends), "{label}");
        }
    }

    /// A typed command inside the cooldown still drops and asks, and starts the cooldown
    /// again for the background.
    #[tokio::test]
    async fn a_foreground_failure_inside_the_cooldown_still_drops_and_asks() {
        let book = RouteBook::default();
        let failing = || [Some(never_linked()), Some(never_linked())];
        recover_with_book(&book, "routes-cooldown-background", false, failing()).await;

        let run = recover_with_book(&book, "routes-cooldown-foreground", true, failing()).await;
        assert_eq!(run.drops, 1);
        assert_eq!(run.tries.len(), 2);
        assert!(run.tries[1].foreground);
        assert_eq!(run.said, [STALE]);

        let run = recover_with_book(&book, "routes-cooldown-after", false, failing()).await;
        assert_eq!(run.drops, 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A LAN prints as the strings it was named by before it had a type: the rnsd
    /// AutoInterfaces as `RNSD_LAN`, an in-process channel as its bare hash hex.
    #[test]
    fn a_lan_id_prints_as_its_name() {
        assert_eq!(LanId::RnsdAuto.to_string(), RNSD_LAN);
        let host = AddressHash::new_from_hex_string(&"ab".repeat(16)).unwrap();
        assert_eq!(LanId::InProcess(host).to_string(), "ab".repeat(16));
        assert_eq!(LanId::InProcess(host).to_string(), host.to_hex_string());
    }

    /// The live hub flap: the hub's interface came back, and a minute later the announce
    /// for a session arrived. rnsd kept the row under the time it first learned it, before
    /// the flap, but this node heard the announce after it, so the path is fresh: no
    /// transition after it was last heard. A path last heard before the return is suspect.
    #[test]
    fn a_path_heard_after_its_interface_came_back_is_not_suspect() {
        use crate::mesh::upstream::TransitionKind;
        let hub = "TCPInterface[Public Hub/reticulum.nepamesh.com:4242]";
        let now = SystemTime::now();
        let transitions = InterfaceTransitions::default();
        transitions.record(hub, TransitionKind::Down, now - Duration::from_secs(200));
        transitions.record(hub, TransitionKind::Up, now - Duration::from_secs(60));
        let rnsd_learned = now - Duration::from_secs(3600);

        let heard = last_heard(rnsd_learned, Some(now), true);
        assert_eq!(heard, now);
        assert!(
            !transitions.changed_since(hub, heard),
            "heard after the return"
        );

        assert_eq!(last_heard(rnsd_learned, None, true), rnsd_learned);
        assert!(
            transitions.changed_since(hub, last_heard(rnsd_learned, None, true)),
            "only heard before the return"
        );
        assert!(
            transitions.changed_since(
                hub,
                last_heard(rnsd_learned, Some(now - Duration::from_secs(120)), true)
            ),
            "this node's copy too is from before the return"
        );
        assert_eq!(
            last_heard(now, Some(rnsd_learned), true),
            now,
            "rnsd's later time wins over an older copy"
        );
        assert!(
            transitions.changed_since(hub, last_heard(rnsd_learned, Some(now), false)),
            "a copy over an interface of this node's own beside rnsd vouches for nothing"
        );
        let at_the_return = now - Duration::from_secs(60);
        assert!(
            transitions.changed_since(hub, at_the_return),
            "a path last heard at the very moment of the return is from before it"
        );
    }

    fn known(online: Option<bool>, changed_since: bool) -> RouteFacts {
        RouteFacts::Known {
            interface: "TCPInterface[Team Relay/192.168.0.84:4244]".to_string(),
            online,
            changed_since,
            learned_at: SystemTime::now(),
            hops: 1,
        }
    }

    fn activation_timeout() -> RequestError {
        RequestError::LinkActivationTimeout {
            path: "/status".to_string(),
            after: Duration::from_secs(10),
            recently_seen: false,
            retried_to: None,
        }
    }

    /// A path over an interface that is down, came back since, or cannot be told is
    /// suspect; one over an interface up all along is sound.
    #[test]
    fn a_path_is_suspect_over_a_down_returned_or_unknown_interface() {
        assert_eq!(
            known(Some(false), false).suspicion(),
            Suspicion::Suspect(SuspectWhy::InterfaceDown)
        );
        assert_eq!(
            known(Some(true), true).suspicion(),
            Suspicion::Suspect(SuspectWhy::ChangedSince)
        );
        assert_eq!(
            known(None, false).suspicion(),
            Suspicion::Suspect(SuspectWhy::CannotTell)
        );
        assert_eq!(
            RouteFacts::Unknown.suspicion(),
            Suspicion::Suspect(SuspectWhy::CannotTell)
        );
        assert_eq!(known(Some(true), false).suspicion(), Suspicion::Sound);
        assert_eq!(RouteFacts::NoPath.suspicion(), Suspicion::NoPath);
    }

    /// A link failure over a suspect path drops, asks and retries, as does a link that
    /// never came up over a sound one; a link that came up over a sound path is reported.
    /// A first contact over a sound path is reported, but for an activation timeout, which
    /// is tried once more; an answer of any kind, or no path at all, is reported.
    #[test]
    fn the_failed_link_decision() {
        let suspect = Suspicion::Suspect(SuspectWhy::InterfaceDown);
        let link_failures = [
            activation_timeout(),
            RequestError::LinkFailed("request not sent".to_string()),
            RequestError::LinkNotOpened("no link".to_string()),
        ];
        for err in &link_failures {
            assert_eq!(decide(err, suspect, false), Recovery::DropAndAsk, "{err:?}");
            assert_eq!(
                decide(err, Suspicion::Suspect(SuspectWhy::CannotTell), true),
                Recovery::DropAndAsk
            );
            assert_eq!(
                decide(err, Suspicion::NoPath, true),
                Recovery::Report,
                "{err:?}"
            );
        }
        for never_up in [
            activation_timeout(),
            RequestError::LinkNotOpened("no link".to_string()),
        ] {
            assert_eq!(
                decide(&never_up, Suspicion::Sound, false),
                Recovery::DropAndAsk,
                "{never_up:?}"
            );
        }
        assert_eq!(
            decide(
                &RequestError::LinkFailed("request not sent".to_string()),
                Suspicion::Sound,
                false
            ),
            Recovery::Report
        );
        assert_eq!(
            decide(&activation_timeout(), Suspicion::Sound, true),
            Recovery::RetryOnce
        );
        assert_eq!(
            decide(
                &RequestError::LinkNotOpened("no link".to_string()),
                Suspicion::Sound,
                true
            ),
            Recovery::Report
        );
        assert_eq!(
            decide(
                &RequestError::LinkFailed("x".to_string()),
                Suspicion::Sound,
                true
            ),
            Recovery::Report
        );
        let answered = RequestError::Timeout {
            path: "/status".to_string(),
            after: Duration::from_secs(30),
        };
        assert_eq!(decide(&answered, suspect, true), Recovery::Report);
        assert_eq!(
            decide(&RequestError::LinkClosed, suspect, true),
            Recovery::Report
        );
    }

    /// The retry waits for rnsd's first hop plus 6 s a hop and a second of slack, between
    /// the configured link timeout and twice it, with 6 s for the first hop when rnsd
    /// cannot be asked.
    #[test]
    fn the_retry_is_sized_from_the_first_hop_and_the_hops() {
        let ten = Duration::from_secs(10);
        assert_eq!(
            retry_link_timeout(Some(Duration::from_millis(6_050)), 1, ten),
            Duration::from_millis(13_050)
        );
        assert_eq!(
            retry_link_timeout(Some(Duration::from_secs(6)), 3, ten),
            Duration::from_secs(20),
            "capped at twice the link timeout"
        );
        assert_eq!(
            retry_link_timeout(Some(Duration::from_secs(6)), 2, ten),
            Duration::from_secs(19)
        );
        assert_eq!(retry_link_timeout(None, 1, ten), Duration::from_secs(13));
        assert_eq!(
            retry_link_timeout(Some(Duration::from_secs(1)), 0, Duration::from_secs(30)),
            Duration::from_secs(30)
        );
        assert_eq!(
            retry_link_timeout(None, 128, ten),
            Duration::from_secs(13),
            "the hop count of a destination with no path is read as one hop"
        );
    }

    /// A transition of one interface marks the paths over it; a change of the host's
    /// network marks them all.
    #[test]
    fn a_transition_marks_the_paths_over_its_interface() {
        let rows = vec![
            ("aa".to_string(), "TCPInterface[Team Relay]".to_string()),
            ("bb".to_string(), "TCPInterface[Public Hub]".to_string()),
            ("cc".to_string(), "TCPInterface[Team Relay]".to_string()),
        ];
        assert_eq!(
            paths_over(
                &rows,
                &Affected::Interface("TCPInterface[Team Relay]".to_string())
            ),
            ["aa", "cc"]
        );
        assert_eq!(paths_over(&rows, &Affected::Everything), ["aa", "bb", "cc"]);
    }

    /// Back home, only the trusted sessions and filed nodes whose path is worse than what
    /// the returned interface offered are asked for again, each once: more hops over an up
    /// interface, or any path over a down one. Equal hops, fewer hops, a destination it
    /// offered nothing for, one already over it and a stranger are left alone.
    #[test]
    fn return_home_asks_only_for_wanted_destinations_routed_the_long_way() {
        let hub = "TCPInterface[Public Hub]";
        let relay = "TCPInterface[Team Relay]";
        let row = |destination: &str, interface: &str, hops: u8, online: bool| {
            (destination.to_string(), interface.to_string(), hops, online)
        };
        let rows = vec![
            row("alice", hub, 3, true),
            row("alice", hub, 3, true),
            row("pn", hub, 3, true),
            row("equal", hub, 2, true),
            row("near", hub, 1, true),
            row("down", hub, 2, false),
            row("unoffered", hub, 5, true),
            row("home", relay, 2, true),
            row("stranger", hub, 3, true),
        ];
        let offers: HashMap<String, u8> = [
            ("alice", 2),
            ("pn", 1),
            ("equal", 2),
            ("near", 2),
            ("down", 2),
            ("home", 1),
            ("stranger", 1),
        ]
        .into_iter()
        .map(|(destination, hops)| (destination.to_string(), hops))
        .collect();
        let wanted: HashSet<String> = ["alice", "pn", "equal", "near", "down", "unoffered", "home"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(
            return_home_candidates(&rows, relay, &offers, &wanted),
            ["alice", "pn", "down"]
        );
        assert!(
            return_home_candidates(&rows, relay, &HashMap::new(), &wanted).is_empty(),
            "nothing offered, nothing asked"
        );
    }

    /// An in-process interface that disconnects is down until it connects again, which
    /// is a return; a connect with no disconnect before it is none.
    #[test]
    fn the_book_reads_an_in_process_interface_down_and_back() {
        let book = RouteBook::default();
        let iface = AddressHash::new_from_hex_string(&"ab".repeat(16)).unwrap();
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1000);
        assert!(!book.note_interface_event(iface, InterfaceEventKind::Connected, t0));
        assert!(book.in_process_online(&iface));
        assert!(!book.note_interface_event(
            iface,
            InterfaceEventKind::Disconnected {
                reason: rns_transport::transport::DisconnectReason::PeerClosed,
            },
            t0
        ));
        assert!(!book.in_process_online(&iface));
        let back = t0 + Duration::from_secs(5);
        assert!(book.note_interface_event(iface, InterfaceEventKind::Connected, back));
        assert!(book.in_process_online(&iface));
        assert!(book.in_process_back_since(&iface, t0));
        assert!(!book.in_process_back_since(&iface, back));
    }

    /// After missed events, an in-process interface cannot be told until it reports
    /// again, and only one is down while any is.
    #[test]
    fn missed_events_leave_an_interface_unknown_until_it_reports() {
        let book = RouteBook::default();
        let iface = AddressHash::new_from_hex_string(&"ab".repeat(16)).unwrap();
        let other = AddressHash::new_from_hex_string(&"cd".repeat(16)).unwrap();
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1000);
        assert!(!book.in_process_unknown(&iface));
        assert!(!book.any_down());
        book.note_lag();
        assert!(book.in_process_unknown(&iface) && book.in_process_unknown(&other));
        book.note_interface_event(
            iface,
            InterfaceEventKind::Disconnected {
                reason: rns_transport::transport::DisconnectReason::PeerClosed,
            },
            t0,
        );
        assert!(!book.in_process_unknown(&iface));
        assert!(book.in_process_unknown(&other));
        assert!(book.any_down());
    }

    /// A mark lasts until the destination is next requested.
    #[test]
    fn a_mark_is_taken_once() {
        let book = RouteBook::default();
        book.mark(["aa".to_string()]);
        assert!(book.is_marked("aa"));
        assert!(book.take_mark("aa"));
        assert!(!book.take_mark("aa"));
    }

    /// The progress sentence reaches a typed command's output once set, and nothing
    /// outside one.
    #[tokio::test]
    async fn the_progress_sentence_reaches_only_a_typed_command() {
        let said = Arc::new(Mutex::new(Vec::new()));
        let sink = said.clone();
        with_progress(
            Arc::new(move |text: &str| sink.lock().push(text.to_string())),
            async { say_progress(&stale_route_sentence("Ann / laptop")) },
        )
        .await;
        say_progress("unheard");
        assert_eq!(
            *said.lock(),
            ["The route to Ann / laptop looked stale; asking the network for a new one..."]
        );
    }
}
