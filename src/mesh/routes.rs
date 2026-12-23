//! Routes that may be stale. A path is *suspect* when the interface it was learned over is
//! down, has come back since the path was learned, or cannot be told; a network change
//! replaces a suspect path before the next request over it. Over a path not just asked
//! for, any link that fails, whether it never came up or came up and could not carry the
//! request, drops that path in the local rnsd's table as well as this node's own, asks
//! for it once and tries the link once more before the failure is reported; a sound path
//! can still lead to an instance that has since moved. Reticulum keeps one path per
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
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

/// Bound on a drop of an rnsd path settling: rnsd culls a dropped row on its next jobs
/// tick, a quarter second, so this leaves room for a loaded host.
const SETTLE_BUDGET: Duration = Duration::from_secs(2);
/// Bound on one path-table or first-hop read from rnsd.
pub(crate) const PATH_READ_BUDGET: Duration = Duration::from_secs(2);
/// Reticulum's `DEFAULT_PER_HOP_TIMEOUT`, which a link's establishment timeout adds per
/// hop, and the first hop's figure when rnsd cannot be asked for it.
const PER_HOP: Duration = Duration::from_secs(6);
/// The link maintenance job runs once a second, so a link's own timeout can land up to
/// that much after its figure.
const MAINTENANCE_SLACK: Duration = Duration::from_secs(1);
/// The most hops a retry is sized for; a count past it is read as unknown.
const MAX_HOPS_COUNTED: u8 = 16;
/// The least time between two drops and asks for one destination's path after its link
/// failed in the background: longer than a whole drop, ask and retry, so a loop retrying
/// a peer that is down drops the shared path at most once a cycle. A large configured
/// link timeout can make one cycle outlast it; drops stay bounded to one per window.
const DROP_ASK_COOLDOWN: Duration = Duration::from_secs(60);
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

pub(crate) fn say_progress(text: &str) {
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
pub(crate) fn last_heard(rnsd: SystemTime, own: Option<SystemTime>) -> SystemTime {
    own.map_or(rnsd, |own| own.max(rnsd))
}

impl RouteFacts {
    /// Whether the held path is suspect: its interface is down, came back since the path
    /// was learned, or cannot be told. No path is not suspect.
    pub(crate) fn suspect(&self) -> bool {
        match self {
            Self::NoPath => false,
            Self::Unknown
            | Self::Known {
                online: None,
                changed_since: false,
                ..
            }
            | Self::Known {
                online: Some(false),
                ..
            }
            | Self::Known {
                changed_since: true,
                ..
            } => true,
            Self::Known { .. } => false,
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

/// What a link that failed with `err` does next, given whether a path was held for it. An
/// answer of any kind says the route works and is reported. Any link-level failure over a
/// held path drops the path and asks, over a sound path too, as it may lead to an
/// instance that moved; with no path held, one was already asked for and the failure is
/// reported.
pub(crate) fn decide(err: &RequestError, path_held: bool) -> Recovery {
    if link_level(err) && path_held {
        Recovery::DropAndAsk
    } else {
        Recovery::Report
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

/// Whether a try's `outcome` came over a link that came up, which ends the cooldown.
fn linked<T, E>(outcome: &mut Result<T, E>, link_error: LinkErrorOf<E>) -> bool {
    match outcome {
        Ok(_) => true,
        Err(err) => link_error(err).is_some_and(|failed| link_came_up(failed)),
    }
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

/// This node's memory of the paths a transition made suspect, of its own interfaces'
/// missed events, and of the drops and asks it made.
#[derive(Default)]
pub(crate) struct RouteBook {
    /// Destinations whose path a transition made suspect; the next request to each asks
    /// the network first.
    marked: Mutex<HashSet<String>>,
    /// When each destination's path was last dropped and asked for after a failed link,
    /// so a background caller does so at most once per `DROP_ASK_COOLDOWN`; cleared once
    /// a link to it comes up.
    drop_asked: Mutex<HashMap<String, std::time::Instant>>,
    /// Set when interface events were missed: an in-process interface with no event since
    /// cannot be told, so a path over it reads `Unknown`.
    lagged: Mutex<Option<HashSet<AddressHash>>>,
}

impl RouteBook {
    /// Folds one in-process interface event in. `true` when it says the interface
    /// connected, so the paths over it are marked.
    pub(crate) fn note_interface_event(
        &self,
        iface: AddressHash,
        kind: InterfaceEventKind,
    ) -> bool {
        if let Some(seen) = self.lagged.lock().as_mut() {
            seen.insert(iface);
        }
        matches!(kind, InterfaceEventKind::Connected)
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

    /// Starts `destination`'s cooldown as a drop and ask run now would.
    #[cfg(all(test, unix))]
    pub(crate) fn start_drop_ask_cooldown(&self, destination: &str) {
        self.claim_drop_ask(destination, std::time::Instant::now(), true);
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

    /// Which of `wanted` rnsd holds a live path to, each with its hop count, from one read
    /// of its path table; `None` when rnsd is unknown or could not be read. Unlike
    /// `facts()`, a row over an interface rnsd reads offline or that changed since is not
    /// held suspect: a listing reports a known route, and the link path recovers a
    /// suspect one.
    pub(crate) async fn rnsd_holds(
        &self,
        wanted: &[AddressHash],
    ) -> Option<HashMap<AddressHash, u8>> {
        let rows = self.rnsd_rows().await?;
        let wanted: HashSet<&AddressHash> = wanted.iter().collect();
        // A row whose timestamp is zero was dropped and not culled yet.
        Some(
            rows.into_iter()
                .filter(|row| row.timestamp > 0.0 && wanted.contains(&row.hash))
                .map(|row| (row.hash, row.hops))
                .collect(),
        )
    }

    /// Which of `wanted` hold a path, each with its hop count: rnsd's answer from one
    /// read of its path table, or this node's own paths when rnsd is unknown or could not
    /// be read.
    pub(crate) async fn routed(&self, wanted: &[AddressHash]) -> HashMap<AddressHash, u8> {
        if wanted.is_empty() {
            return HashMap::new();
        }
        match self.rnsd_holds(wanted).await {
            Some(held) => held,
            None => self.own_paths(wanted).await,
        }
    }

    /// `routed` with rnsd's read cut off at `deadline`: a read still unanswered then
    /// falls back to this node's own paths, as an unreadable one does.
    pub(crate) async fn routed_by(
        &self,
        wanted: &[AddressHash],
        deadline: tokio::time::Instant,
    ) -> HashSet<AddressHash> {
        let held = match tokio::time::timeout_at(deadline, self.rnsd_holds(wanted)).await {
            Ok(Some(held)) => held,
            Ok(None) | Err(_) => self.own_paths(wanted).await,
        };
        held.into_keys().collect()
    }

    async fn own_paths(&self, wanted: &[AddressHash]) -> HashMap<AddressHash, u8> {
        let mut own = HashMap::new();
        for hash in wanted {
            if let Some(path) = self.transport.path_interface(hash).await {
                own.insert(*hash, path.hops);
            }
        }
        own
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

    /// Whether a path to `destination` was heard after `since`, from one read of rnsd's
    /// path table: its live row, last heard as `facts()` reads it, or this node's own
    /// path when rnsd is unknown or could not be read. A path held from before `since`
    /// is not.
    pub(crate) async fn heard_since(&self, destination: &AddressHash, since: SystemTime) -> bool {
        let own = self
            .transport
            .path_interface(destination)
            .await
            .map(|path| path.learned_at);
        match self.rnsd_row(destination).await {
            // A row whose timestamp is zero was dropped and not culled yet.
            RnsdRow::Row(row) => {
                row.timestamp > 0.0 && last_heard(learned_at(row.timestamp), own) > since
            }
            RnsdRow::None => false,
            RnsdRow::Unreadable => own.is_some_and(|learned| learned > since),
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
                    let learned_at = last_heard(learned_at(row.timestamp), own);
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
        // Whether an in-process interface is up is not followed, so an own path reads as
        // up and unchanged. The mark a reconnect sets (`after_interface_back`) acts only
        // where rnsd's facts are read. An interface the manager keeps no name for is told
        // by its hash.
        let interface = path.name.unwrap_or_else(|| path.iface.to_hex_string());
        RouteFacts::Known {
            interface,
            online: Some(true),
            changed_since: false,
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
            None => self.own_rows().await,
        };
        paths_over(&rows, affected)
    }

    /// The destinations whose path in this node's own table rests on `iface`.
    pub(crate) async fn own_destinations_over(&self, iface: AddressHash) -> Vec<String> {
        paths_over(
            &self.own_rows().await,
            &Affected::Interface(iface.to_hex_string()),
        )
    }

    /// This node's own paths: destination hex, interface hash hex.
    async fn own_rows(&self) -> Vec<(String, String)> {
        self.transport
            .path_table(None)
            .await
            .map(|rows| {
                rows.into_iter()
                    .map(|row| {
                        (
                            row.destination.to_hex_string(),
                            row.interface.to_hex_string(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// One try of a link: its timeout, whether the link should leave the path request to
/// its caller (`path_requested`), and whether a path request for the destination was
/// actually sent just before it, by this call or the resolve that led to it (`asked`):
/// only such a try is a first contact. A `foreground` try is one a user typed.
/// A try with `recovers` unset is made once and never drops, asks for or retries a path,
/// as a farewell that falls back to a propagation node at once needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LinkTry {
    pub link_timeout: Duration,
    pub path_requested: bool,
    pub asked: bool,
    pub foreground: bool,
    pub recovers: bool,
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
    /// first contact is tried again as it is. A path a network change marked suspect is
    /// replaced before the first try, and a call asks for a path at most once: a failure
    /// after any ask, the caller's own, the mark's or the link's own wait for a path it
    /// lacked, is tried again as it is. The link's ask is read off a path learned after the
    /// first try started. The retry's link timeout is sized from the route; a retry that
    /// still sees no link come up says a far peer can take longer, naming `who`, and never
    /// that the peer left. Outside the foreground, a failed link drops and asks for a
    /// destination's path at most once per `DROP_ASK_COOLDOWN` until a link to it comes up,
    /// and is tried once more as it is otherwise; the mark's replacement, driven by a
    /// network change, is not held back. A first try that does not recover is only run:
    /// its mark stays for the next call that does.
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
        if !first.recovers {
            let mut outcome = attempt(first).await;
            if linked(&mut outcome, link_error) {
                self.book.clear_drop_ask(&destination_hex);
            }
            return outcome;
        }
        let dest8 = short(&destination_hex).to_string();
        let mut first = first;
        let mut said = false;
        // Taken whether or not this node holds a path itself: rnsd may still hold the
        // stale row, and would answer a path request from it. A path learned again since
        // the mark, as from the session's own greeting, is sound and is left alone.
        if self.book.take_mark(&destination_hex) && self.facts(destination).await.suspect() {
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
        let mut recovery = decide(failed, !matches!(facts, RouteFacts::NoPath));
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
                    "Mesh link to {dest8} failed over its path: {}; its path was dropped and asked for within {} s, so it is tried once more as it is",
                    redact_hashes(&failed.to_string()),
                    DROP_ASK_COOLDOWN.as_secs()
                );
            }
            Recovery::DropAndAsk => {
                debug!(
                    "Mesh link to {dest8} failed over its path: {}; dropping it and asking the network once",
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
            recovers: true,
        })
        .await;
        if linked(&mut retried, link_error) {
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
    use crate::mesh::node::transport_config;
    use crate::mesh::test_support::{FakeRnsd, TempDir, map, rnsd_stat as stat, routes_over};
    use crate::mesh::upstream::TransitionKind;
    use rmpv::Value;
    use rns_transport::identity::PrivateIdentity;
    use rns_transport::rand_core::OsRng;
    use std::collections::VecDeque;

    const TEAM_RELAY: &str = "TCPInterface[Team Relay/192.168.0.84:4244]";
    const PUBLIC_HUB: &str = "TCPInterface[Public Hub/reticulum.nepamesh.com:4242]";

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
    /// for, with the row's hop count: an unwanted row and a dropped one (timestamp zero)
    /// are left out, and a table that cannot be read, or no rnsd at all, answers nothing.
    #[tokio::test]
    async fn rnsd_holds_answers_the_wanted_live_rows_from_one_read() {
        let tmp = TempDir::new("routes-rnsd-holds");
        let hash = |byte: &str| AddressHash::new_from_hex_string(&byte.repeat(16)).unwrap();
        let (live, dropped, unwanted, absent) = (hash("a1"), hash("a2"), hash("a3"), hash("a4"));
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        let row = |destination: AddressHash, timestamp: f64, hops: u8| {
            map(vec![
                ("hash", Value::Binary(destination.as_slice().to_vec())),
                ("timestamp", Value::F64(timestamp)),
                ("via", Value::Binary(vec![0x11; 16])),
                ("hops", Value::from(hops)),
                ("expires", Value::F64(now + 604_800.0)),
                ("interface", Value::from(TEAM_RELAY)),
            ])
        };
        let table = Value::Array(vec![
            row(live, now, 3),
            row(dropped, 0.0, 1),
            row(unwanted, now, 1),
        ]);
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
        };

        assert_eq!(
            routes.rnsd_holds(&[live, dropped, absent]).await,
            Some(HashMap::from([(live, 3)]))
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

    /// `routed` answers from this node's own paths, with their hop counts, only when rnsd
    /// is unknown or cannot be read; rnsd's answer, once read, wins both ways, hop counts
    /// included. Nothing wanted reads nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn routed_takes_rnsds_answer_when_read_and_this_nodes_own_paths_otherwise() {
        use crate::mesh::test_support::{Connector, FakeNode};
        use rns_transport::iface::tcp_server::TcpServer;

        let shared = FakeNode::listen_with_mtu(TcpServer::DEFAULT_CLIENT_MTU).await;
        let mut connector =
            Connector::connect(shared.listener.port, TcpServer::DEFAULT_CLIENT_MTU).await;
        let own = shared.listener.desc.address_hash;
        shared.announce().await;
        connector.learn(&own).await;
        assert!(connector.transport.has_path(&own).await);
        let own_hops = connector.transport.path_interface(&own).await.unwrap().hops;
        let rnsd_only = AddressHash::new_from_hex_string(&"b1".repeat(16)).unwrap();

        let transitions = InterfaceTransitions::default();
        let book = RouteBook::default();
        let mut routes = Routes {
            transport: &connector.transport,
            rnsd: None,
            transitions: &transitions,
            book: &book,
        };
        assert_eq!(
            routes.routed(&[own, rnsd_only]).await,
            HashMap::from([(own, own_hops)])
        );

        let garbled_tmp = TempDir::new("routes-routed-garbled");
        let garbled = FakeRnsd::start(|_| Value::from("not a table")).await;
        let garbled_reader = garbled.reader(&garbled_tmp);
        routes.rnsd = Some(&garbled_reader);
        assert_eq!(
            routes.routed(&[own, rnsd_only]).await,
            HashMap::from([(own, own_hops)])
        );

        let tmp = TempDir::new("routes-routed-held");
        let rnsd = FakeRnsd::holding(vec![rnsd_only]).await;
        let reader = rnsd.reader(&tmp);
        routes.rnsd = Some(&reader);
        assert_eq!(
            routes.routed(&[own, rnsd_only]).await,
            HashMap::from([(rnsd_only, 1)])
        );

        let reads = rnsd.path_table_reads();
        assert!(routes.routed(&[]).await.is_empty());
        assert_eq!(rnsd.path_table_reads(), reads, "{:?}", rnsd.asked());

        connector.stop().await;
        shared.stop().await;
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
        let routes = routes_over(&transport, Some(&reader), &transitions, &book);

        let facts = routes.facts(&destination()).await;
        assert!(
            matches!(&facts, RouteFacts::Known { interface, online: Some(false), hops: 1, .. } if interface == TEAM_RELAY),
            "{facts:?}"
        );
        assert!(facts.suspect());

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
        let routes = routes_over(&transport, Some(&reader), &transitions, &book);
        assert!(!routes.facts(&destination()).await.suspect());

        transitions.record(PUBLIC_HUB, TransitionKind::Up, SystemTime::now());
        assert!(
            !routes.facts(&destination()).await.suspect(),
            "another interface came back"
        );
        transitions.record(TEAM_RELAY, TransitionKind::Up, SystemTime::now());
        assert!(routes.facts(&destination()).await.suspect());

        let moved = InterfaceTransitions::default();
        moved.record("en0", TransitionKind::AddressesChanged, SystemTime::now());
        let routes = Routes {
            transitions: &moved,
            ..routes
        };
        assert!(routes.facts(&destination()).await.suspect());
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
            recovers: true,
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
        let routes = routes_over(&transport, Some(&reader), &transitions, book);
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

    /// A link that came up over a sound old path and failed may lead to an instance that
    /// moved to a new socket: rnsd's row is dropped, the path asked for once, and the
    /// retry comes up.
    #[tokio::test]
    async fn a_link_that_came_up_and_failed_over_a_sound_path_is_dropped_and_asked_for() {
        let run = recover(
            "routes-recover-sound-link-failed",
            Duration::from_secs(3600),
            true,
            Mark::No,
            false,
            Some(RequestError::LinkFailed("request not sent".to_string())),
            None,
        )
        .await;
        assert_eq!(run.outcome, Ok(()));
        assert_eq!(run.tries.len(), 2);
        assert_eq!(run.drops, 1, "rnsd's row is dropped once");
        assert!(run.tries[1].path_requested && run.tries[1].asked);
        assert_eq!(run.said, [STALE]);
    }

    /// A link that came up over a sound path asked for in this call and failed is tried
    /// once more as it is, with no drop and no second ask.
    #[tokio::test]
    async fn a_link_that_came_up_and_failed_over_a_sound_path_on_a_first_contact_is_tried_once_more_as_it_is()
     {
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
        assert_eq!(run.outcome, Ok(()));
        assert_eq!(run.tries.len(), 2);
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
    /// link that then never came up is tried once more as it is, never dropped or asked
    /// for again.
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

        let run = recover_learned(
            "routes-recover-learned-in-call-not-opened",
            learned(),
            true,
            Mark::No,
            false,
            Some(RequestError::LinkNotOpened("no link".to_string())),
            None,
        )
        .await;
        assert_eq!(run.outcome, Ok(()));
        assert_eq!(run.tries.len(), 2);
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
            recovers: true,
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
            recovers: true,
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

    /// A try that does not recover is made once whatever its link did, over a sound old
    /// path or a marked one: nothing is dropped, asked for or said, the first error comes
    /// back as it is, and a mark stays for the next call. Its link coming up still ends
    /// the cooldown.
    #[tokio::test]
    async fn a_try_that_does_not_recover_is_made_once_and_keeps_the_mark() {
        let first_try = LinkTry {
            link_timeout: Duration::from_secs(10),
            path_requested: false,
            asked: false,
            foreground: false,
            recovers: false,
        };
        let learned = SystemTime::now() - Duration::from_secs(3600);
        for (tag, marked, first) in [
            (
                "routes-no-recovery-failed",
                Mark::No,
                RequestError::LinkFailed("request not sent".to_string()),
            ),
            (
                "routes-no-recovery-not-opened",
                Mark::No,
                RequestError::LinkNotOpened("no link".to_string()),
            ),
            ("routes-no-recovery-never-linked", Mark::No, never_linked()),
            (
                "routes-no-recovery-marked",
                Mark::AfterChange,
                never_linked(),
            ),
        ] {
            let book = RouteBook::default();
            let label = format!("{first:?}");
            let answers = [Some(first.clone()), None];
            let run = recover_on(&book, tag, learned, true, marked, first_try, answers).await;
            assert_eq!(run.tries, [first_try], "{label}");
            assert_eq!(run.drops, 0, "{label}");
            assert!(run.said.is_empty(), "{label}: {:?}", run.said);
            assert_eq!(run.outcome, Err(first), "{label}");
            assert_eq!(
                book.is_marked(&destination().to_hex_string()),
                marked != Mark::No,
                "{label}"
            );
        }

        let book = RouteBook::default();
        let failing = || [Some(never_linked()), Some(never_linked())];
        recover_with_book(&book, "routes-no-recovery-cooled", false, failing()).await;
        let tag = "routes-no-recovery-up";
        let run = recover_on(&book, tag, learned, true, Mark::No, first_try, [None, None]).await;
        assert_eq!(run.outcome, Ok(()));
        let run = recover_with_book(&book, "routes-no-recovery-after", false, failing()).await;
        assert_eq!(run.drops, 1, "a link that came up ended the cooldown");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A loop retrying a peer that is down drops the shared path at most once a minute.
    #[test]
    fn a_drop_and_ask_cools_down_for_a_minute() {
        assert_eq!(DROP_ASK_COOLDOWN, Duration::from_secs(60));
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

        let heard = last_heard(rnsd_learned, Some(now));
        assert_eq!(heard, now);
        assert!(
            !transitions.changed_since(hub, heard),
            "heard after the return"
        );

        assert_eq!(last_heard(rnsd_learned, None), rnsd_learned);
        assert!(
            transitions.changed_since(hub, last_heard(rnsd_learned, None)),
            "only heard before the return"
        );
        assert!(
            transitions.changed_since(
                hub,
                last_heard(rnsd_learned, Some(now - Duration::from_secs(120)))
            ),
            "this node's copy too is from before the return"
        );
        assert_eq!(
            last_heard(now, Some(rnsd_learned)),
            now,
            "rnsd's later time wins over an older copy"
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
        assert!(known(Some(false), false).suspect());
        assert!(known(Some(true), true).suspect());
        assert!(known(None, false).suspect());
        assert!(RouteFacts::Unknown.suspect());
        assert!(!known(Some(true), false).suspect());
        assert!(!RouteFacts::NoPath.suspect());
    }

    /// Any link failure over a held path drops, asks and retries; with no path held, or
    /// for an answer of any kind, the failure is reported.
    #[test]
    fn the_failed_link_decision() {
        let link_failures = [
            activation_timeout(),
            RequestError::LinkFailed("request not sent".to_string()),
            RequestError::LinkNotOpened("no link".to_string()),
        ];
        for err in &link_failures {
            assert_eq!(decide(err, true), Recovery::DropAndAsk, "{err:?}");
            assert_eq!(decide(err, false), Recovery::Report, "{err:?}");
        }
        let answered = RequestError::Timeout {
            path: "/status".to_string(),
            after: Duration::from_secs(30),
        };
        assert_eq!(decide(&answered, true), Recovery::Report);
        assert_eq!(decide(&RequestError::LinkClosed, true), Recovery::Report);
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

    /// Every connect of an in-process interface, the first as much as one after a
    /// disconnect, marks the paths over it; a disconnect marks nothing.
    #[test]
    fn every_in_process_connect_marks_the_paths_over_it() {
        let book = RouteBook::default();
        let iface = AddressHash::new_from_hex_string(&"ab".repeat(16)).unwrap();
        assert!(book.note_interface_event(iface, InterfaceEventKind::Connected));
        assert!(!book.note_interface_event(
            iface,
            InterfaceEventKind::Disconnected {
                reason: rns_transport::transport::DisconnectReason::PeerClosed,
            },
        ));
        assert!(book.note_interface_event(iface, InterfaceEventKind::Connected));
    }

    /// After missed events, an in-process interface cannot be told until it reports
    /// again, a disconnect as much as a connect.
    #[test]
    fn missed_events_leave_an_interface_unknown_until_it_reports() {
        let book = RouteBook::default();
        let iface = AddressHash::new_from_hex_string(&"ab".repeat(16)).unwrap();
        let other = AddressHash::new_from_hex_string(&"cd".repeat(16)).unwrap();
        assert!(!book.in_process_unknown(&iface));
        book.note_lag();
        assert!(book.in_process_unknown(&iface) && book.in_process_unknown(&other));
        book.note_interface_event(
            iface,
            InterfaceEventKind::Disconnected {
                reason: rns_transport::transport::DisconnectReason::PeerClosed,
            },
        );
        assert!(!book.in_process_unknown(&iface));
        assert!(book.in_process_unknown(&other));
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
