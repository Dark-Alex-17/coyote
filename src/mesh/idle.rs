//! The ctx-free half of the idle-time driver: what a producer hands the driver, the sink
//! it hands it through, and the flood control that sits above the prompt printer's
//! bounded queue. The driver loop itself lives under `src/repl/`, where it may touch the
//! session context; nothing here does.

use crate::config::mesh_config::propagation_sync_every;
use crate::mesh::notify::{NoticeText, Notification, Source};
use crate::mesh::propagation_fetch::{ASKED_FOR_SOURCE, FetchReport, SyncError};
use crate::mesh::request::{RequestError, redact_hashes, short};
use crate::mesh::token_bucket::TokenBucket;
use crate::supervisor::notification::SystemNotification;

use log::info;
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

/// Depth of the queue between producers and the driver loop. Overflow is counted and the
/// note handed back to the producer, never waited on.
pub(crate) const IDLE_QUEUE_CAPACITY: usize = 256;
/// Token bucket capacity per `Source`: how many lines a source may put on the prompt
/// back to back before the rest are folded.
pub(crate) const IDLE_NOTIFY_BURST: u32 = 5;
/// One token is returned to each bucket per interval.
pub(crate) const IDLE_NOTIFY_REFILL_INTERVAL: Duration = Duration::from_secs(1);
/// Folded overflow is summarised as one line per peer at the next tick.
pub(crate) const IDLE_COALESCE_TICK: Duration = Duration::from_secs(1);
/// Distinct peers a tick's summary names; the rest share one closing line, so a flood
/// that rotates peer ids still gets a bounded number of summary lines.
pub(crate) const IDLE_COALESCE_MAX_PEERS: usize = 8;
/// Delivered peer lines remembered per tick for the repeat fold; a line past this many
/// is shown again when repeated rather than counted.
pub(crate) const IDLE_COALESCE_MAX_DELIVERED_LINES: usize = 8;
/// Distinct peer ids remembered past the named cap within one tick. Past this many the
/// closing line says the cap followed by `+`, so a flood cannot grow a set keyed by
/// whatever it chooses to send.
pub(crate) const IDLE_COALESCE_MAX_OTHER_PEERS: usize = 64;
/// How soon an automatic propagation fetch is tried again, when that is sooner than the
/// configured interval: while no propagation node has announced itself, after a
/// join-time request that never reached the driver, and after a fetch that deferred a
/// body or filled a page. The last case keeps this wait while fetches deliver something
/// and doubles it from here while they do not.
pub(crate) const PROPAGATION_SYNC_SHORT_RETRY: Duration = Duration::from_secs(15);

/// How many nodes the sync remembers failures of, so the prompt line is said once a run.
const FAILURES_TOLD: usize = 64;
/// How often the automatic sync logs that one propagation node stays silent: no link up
/// to it, or no answer to the list request. The prompt line is shown only on the first
/// silence of a run.
const SILENCE_LOG_PERIOD: Duration = Duration::from_secs(60 * 60);

/// Who produced an event, which decides whether flood control applies. `Local` events
/// come from this process (node lifecycle) and are never rate-limited or folded. `Peer`
/// events carry the peer's 8-hex short hash and go through the bucket and the coalescer.
/// It names who triggers flood control, unlike `NoticeSource`, which says where a notice
/// came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum NoticeOrigin {
    Local,
    Peer(String),
}

/// One event for the driver. `text` is the human line; `model_note`, when present, is the
/// same event for the model's transcript. The model note is boxed so a note handed back
/// on overflow stays small. `progress` marks a worker's progress notice on a task of
/// ours: unlike the other work lines it can repeat without bound, so the driver folds
/// and rate-limits it like a message.
#[derive(Debug)]
pub(crate) struct IdleNotify {
    pub(crate) source: Source,
    pub(crate) text: NoticeText,
    pub(crate) origin: NoticeOrigin,
    pub(crate) model_note: Option<Box<SystemNotification>>,
    pub(crate) progress: bool,
}

impl IdleNotify {
    /// A line this process produced, with no model note.
    pub(crate) fn local(source: Source, text: NoticeText) -> Self {
        Self {
            source,
            text,
            origin: NoticeOrigin::Local,
            model_note: None,
            progress: false,
        }
    }

    /// A line about the peer whose 8-hex short hash is `peer`, with no model note.
    pub(crate) fn from_peer(source: Source, peer: String, text: NoticeText) -> Self {
        Self {
            source,
            text,
            origin: NoticeOrigin::Peer(peer),
            model_note: None,
            progress: false,
        }
    }
}

/// How a line is marked when it reaches the notifier. An escalation asks the human to
/// answer a peer's question, with the command that answers it if any; a log-only line
/// repeats what another line already said.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum NoticeMark {
    Plain,
    Escalation(Option<NoticeText>),
    LogOnly,
}

impl NoticeMark {
    pub(crate) fn apply(self, notification: Notification) -> Notification {
        match self {
            Self::Plain => notification,
            Self::Escalation(None) => notification.escalated(),
            Self::Escalation(Some(answer)) => notification.escalated().with_next_step(answer),
            Self::LogOnly => notification.log_only(),
        }
    }
}

/// Where producers push. `push` returns the note when it could not be queued; the driver
/// counts overflow itself, so the caller decides what, if anything, to do with it.
/// `request_sync` asks for a propagation fetch at the driver's next chance and is never
/// lost while a driver runs: a request the queue refuses is left as a flag the driver
/// reads on its next wake; with no driver it waits for the next install.
pub(crate) trait IdleSink: Send + Sync {
    fn push(&self, note: IdleNotify) -> Result<(), IdleNotify>;
    /// `push` for a line that keeps `mark` on its way to the notifier. A sink that does
    /// not deliver to a notifier ignores the mark.
    fn push_marked(&self, note: IdleNotify, mark: NoticeMark) -> Result<(), IdleNotify> {
        let _ = mark;
        self.push(note)
    }
    fn request_sync(&self);
}

/// Per-source token bucket. The clock is a parameter so admission is a pure function of
/// the calls made so far and the instants passed in. The driver consults it only for
/// sources that are not exempt from folding.
pub(crate) struct RateLimiter {
    buckets: [(Source, TokenBucket); Source::ALL.len()],
}

impl RateLimiter {
    pub(crate) fn new() -> Self {
        Self {
            buckets: Source::ALL.map(|source| {
                (
                    source,
                    TokenBucket::new(IDLE_NOTIFY_BURST, IDLE_NOTIFY_REFILL_INTERVAL),
                )
            }),
        }
    }

    /// Spends one token from `source`'s bucket if it has one. Tokens accrue one per
    /// `IDLE_NOTIFY_REFILL_INTERVAL` since the bucket was last credited, capped at
    /// `IDLE_NOTIFY_BURST`.
    pub(crate) fn admit(&mut self, source: Source, now: Instant) -> bool {
        let (_, bucket) = self
            .buckets
            .iter_mut()
            .find(|(bucket_source, _)| *bucket_source == source)
            .expect("every Source has a bucket");
        bucket.try_take(now)
    }
}

/// The ids a tick's summary does not name. Holds at most `IDLE_COALESCE_MAX_OTHER_PEERS`
/// of them; once full it only remembers that more arrived.
#[derive(Default)]
pub(crate) struct OtherNames {
    names: BTreeSet<String>,
    saturated: bool,
}

impl OtherNames {
    pub(crate) fn insert(&mut self, name: &str) {
        if self.names.contains(name) {
            return;
        }
        if self.names.len() >= IDLE_COALESCE_MAX_OTHER_PEERS {
            self.saturated = true;
            return;
        }
        self.names.insert(name.to_string());
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.names.len()
    }

    #[cfg(test)]
    pub(crate) fn is_saturated(&self) -> bool {
        self.saturated
    }

    pub(crate) fn count_label(&self) -> String {
        if self.saturated {
            format!("{IDLE_COALESCE_MAX_OTHER_PEERS}+")
        } else {
            self.names.len().to_string()
        }
    }
}

/// Counts what the rate limiter turned away, per peer, until the next tick summarises
/// it. The summary lines bypass the bucket: they are the one line a flood is allowed.
/// Only the first `IDLE_COALESCE_MAX_PEERS` peers of a tick get a line of their own;
/// later peers are counted together and named by number.
///
/// It also remembers the peer lines delivered since its last flush, so a line identical
/// to one the prompt already shows is counted as a repeat rather than printed again.
/// Repeats are counted per remembered line: one summary per repeated line, each with its
/// own count; the line's words are not repeated. The memory holds at most
/// `IDLE_COALESCE_MAX_DELIVERED_LINES` lines and is cleared by the flush, which the
/// driver runs within one tick of anything being remembered; a repeat is therefore only
/// ever folded against a line shown in the last tick.
#[derive(Default)]
pub(crate) struct Coalescer {
    folded: BTreeMap<String, usize>,
    other_peers: OtherNames,
    other_events: usize,
    delivered: Vec<(String, Source, String)>,
    repeats: BTreeMap<(String, Source, String), usize>,
}

impl Coalescer {
    pub(crate) fn fold(&mut self, peer: &str) {
        if let Some(count) = self.folded.get_mut(peer) {
            *count += 1;
        } else if self.folded.len() < IDLE_COALESCE_MAX_PEERS {
            self.folded.insert(peer.to_string(), 1);
        } else {
            self.other_peers.insert(peer);
            self.other_events += 1;
        }
    }

    /// Counts `text` from `peer` as a repeat of that line when the same line from the
    /// same peer was delivered since the last flush, and says so.
    pub(crate) fn fold_repeat(&mut self, peer: &str, source: Source, text: &str) -> bool {
        let same = |(seen_peer, seen_source, seen_text): &(String, Source, String)| {
            seen_peer == peer && *seen_source == source && seen_text == text
        };
        if !self.delivered.iter().any(same) {
            return false;
        }
        *self
            .repeats
            .entry((peer.to_string(), source, text.to_string()))
            .or_default() += 1;
        true
    }

    /// Remembers a line the prompt now shows, while there is room, so its repeats fold.
    pub(crate) fn remember_delivered(&mut self, peer: &str, source: Source, text: &str) {
        if self.delivered.len() < IDLE_COALESCE_MAX_DELIVERED_LINES {
            self.delivered
                .push((peer.to_string(), source, text.to_string()));
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.folded.is_empty()
            && self.other_events == 0
            && self.delivered.is_empty()
            && self.repeats.is_empty()
    }

    pub(crate) fn flush(&mut self) -> Vec<Notification> {
        let mut lines: Vec<Notification> = std::mem::take(&mut self.folded)
            .into_iter()
            .map(|(peer, count)| {
                Notification::new(Source::Mesh, format!("({count} more from {peer})"))
            })
            .collect();
        let other_peers = std::mem::take(&mut self.other_peers).count_label();
        let other_events = std::mem::take(&mut self.other_events);
        if other_events > 0 {
            lines.push(Notification::new(
                Source::Mesh,
                format!("({other_events} more from {other_peers} other sessions)"),
            ));
        }
        self.delivered.clear();
        lines.extend(std::mem::take(&mut self.repeats).into_iter().map(
            |((peer, _source, _text), count)| {
                Notification::new(
                    Source::Mesh,
                    format!("({count} more of the same line from {peer})"),
                )
            },
        ));
        lines
    }
}

/// When the automatic propagation fetch runs next and what its outcome is worth telling
/// the user. The clock is a parameter, as for `RateLimiter`. One fetch at a time: a
/// request made while one runs is replayed when it ends, and the interval re-arms from
/// the moment a fetch ends, not from when it was asked for. An interval that does not
/// fit the clock (`Instant::checked_add` fails) is never armed and never healed, so an
/// absurd interval disables the timer instead of panicking the driver; only the short
/// retry, which always fits, still runs. A body waiting for its sender's announce is
/// retried soon and then less and less often, so an unresolvable sender cannot hold this
/// node at the short cadence.
pub(crate) struct SyncSchedule {
    interval: Option<Duration>,
    /// How many nodes one interval's fetches rotate over: the interval is split between
    /// them, so each is asked once per interval (`rotate_over`).
    rotation: u32,
    due_at: Option<Instant>,
    in_flight: Option<String>,
    pending: bool,
    stopped: bool,
    backoff: Option<Duration>,
    /// The last failure said for each node, so a node that keeps failing the same way is
    /// said once however the syncs alternate between nodes, and again when it fails
    /// another way; a fetch from a node that succeeds forgets its. At most
    /// `FAILURES_TOLD` nodes are kept, one making room for the next.
    told_failures: BTreeMap<String, String>,
    /// When each node's silence was last logged, keyed by lower-hex destination hash.
    /// Entries older than `SILENCE_LOG_PERIOD` are dropped before each insert, so the map
    /// holds at most the nodes that went silent within the last period.
    silence_logged: BTreeMap<String, Instant>,
}

impl SyncSchedule {
    /// `interval_secs` of 0, or a node that does not announce, means fetch only on
    /// `.mesh messaging sync`: no request is accepted and no timer is armed
    /// (`propagation_sync_every`).
    pub(crate) fn new(interval_secs: u64, announce: bool) -> Self {
        Self {
            interval: propagation_sync_every(interval_secs, announce),
            rotation: 1,
            due_at: None,
            in_flight: None,
            pending: false,
            stopped: false,
            backoff: None,
            told_failures: BTreeMap::new(),
            silence_logged: BTreeMap::new(),
        }
    }

    pub(crate) fn due_at(&self) -> Option<Instant> {
        self.due_at
    }

    /// The fetches rotate over `nodes` propagation nodes, the pinned ones on file; at
    /// least one.
    pub(crate) fn rotate_over(&mut self, nodes: usize) {
        self.rotation = u32::try_from(nodes.max(1)).unwrap_or(u32::MAX);
    }

    /// Whether a request, from the node joining or from the timer, may start a fetch now.
    /// The timer is disarmed either way: an accepted request ends in `started`, `no_node`
    /// or `mesh_off`, which each decide the next, and one refused because a fetch is
    /// running is owed a re-run when that fetch ends.
    pub(crate) fn accepts_request(&mut self) -> bool {
        self.due_at = None;
        self.stopped = false;
        if self.interval.is_none() {
            return false;
        }
        if self.in_flight.is_some() {
            self.pending = true;
            return false;
        }
        true
    }

    /// The slot is empty: nothing to fetch from and nothing to wait for, since the next
    /// install asks again. A fetch still running ends without re-arming anything.
    pub(crate) fn mesh_off(&mut self) {
        self.due_at = None;
        self.pending = false;
        self.stopped = true;
        self.backoff = None;
    }

    /// No propagation node has announced itself yet: ask again after the shorter of the
    /// interval and `PROPAGATION_SYNC_SHORT_RETRY`.
    pub(crate) fn no_node(&mut self, now: Instant) {
        self.retry_soon(now);
    }

    /// Automatic, with no timer armed and no fetch running, while a node is installed:
    /// the state a join-time request that never reached the driver leaves behind. Arms
    /// the short retry so the schedule recovers on its own, unless the interval is one
    /// that never arms.
    pub(crate) fn heal(&mut self, now: Instant) {
        self.stopped = false;
        let Some(interval) = self.interval else {
            return;
        };
        if self.due_at.is_none() && self.in_flight.is_none() && now.checked_add(interval).is_some()
        {
            self.retry_soon(now);
        }
    }

    /// A fetch from `node` (lower-hex destination hash) is running.
    pub(crate) fn started(&mut self, node: String) {
        self.in_flight = Some(node);
        self.due_at = None;
    }

    /// The fetch ended. Re-arms the interval and returns the one line the user gets, if
    /// any: a summary when something arrived, or the failure text unless it repeats the
    /// one already shown, so a node that stays dead is reported once. A fetch refused
    /// because another runs elsewhere, cancelled, or ended by a stopped node says nothing;
    /// one that found no node yet retries as `no_node` does. A request refused while this
    /// fetch ran is due at once.
    ///
    /// A fetch that deferred a body or filled a page is followed by another soon, so a
    /// backlog drains without waiting an interval per page. Progress is measured in
    /// delivered messages and farewells taken as presence, the counts a node cannot
    /// inflate: while a fetch delivers something the short retry stays short; once it
    /// delivers nothing the wait doubles each time up to the interval, so a node that
    /// lists bodies it never serves, or a sender that never announces, cannot hold the
    /// short cadence. A fetch with nothing to come back for resets the backoff. Nothing
    /// is armed after `mesh_off`.
    ///
    /// A node that brought no link up, stayed silent to the list request, or whose link
    /// closed while it was asked, is also logged at INFO, at most once per node per
    /// `SILENCE_LOG_PERIOD`, so a node that stays silent for days leaves a trace in the log
    /// without filling it.
    pub(crate) fn finished(
        &mut self,
        outcome: &Result<FetchReport, SyncError>,
        now: Instant,
    ) -> Option<String> {
        let node = self.in_flight.take().unwrap_or_default();
        let line = match outcome {
            Ok(report) => {
                let more_to_come = report.more_to_come();
                let progressed = report.delivered + report.presence > 0;
                if progressed {
                    self.backoff = None;
                }
                if !more_to_come {
                    self.backoff = None;
                    self.re_arm(now);
                } else if progressed {
                    self.retry_soon(now);
                } else {
                    self.retry_backed_off(now);
                }
                self.told_failures.remove(&node);
                (report.received > 0).then(|| synced_line(report))
            }
            Err(SyncError::NoPropagationNode(_)) => {
                self.no_node(now);
                None
            }
            Err(
                SyncError::AlreadyRunning
                | SyncError::HeldByOtherProcess { .. }
                | SyncError::Cancelled
                | SyncError::Link(RequestError::NotRunning | RequestError::Shutdown),
            ) => {
                self.re_arm(now);
                None
            }
            Err(err) => {
                self.re_arm(now);
                let text = format!(
                    "sync from {} failed: {}",
                    short(&node),
                    redact_hashes(&err.to_string())
                );
                let silent = matches!(
                    err,
                    SyncError::ListLinkTimeout { .. }
                        | SyncError::ListUnanswered { .. }
                        | SyncError::ListLinkClosed { .. }
                );
                if silent {
                    self.log_silence(&node, err, now);
                }
                // A silent node ends a fetch any of these ways from one try to the next, so
                // they count as the same failure for the prompt line.
                let key = if silent {
                    format!("silent {node}")
                } else {
                    text.clone()
                };
                self.tell_failure(&node, key).then_some(text)
            }
        };
        if std::mem::take(&mut self.pending) {
            self.due_at = Some(now);
        }
        line
    }

    /// Whether the failure `key` from `node` differs from the last one said for that
    /// node, noting it if so. Past `FAILURES_TOLD` nodes one is let go to keep the next.
    fn tell_failure(&mut self, node: &str, key: String) -> bool {
        if let Some(told) = self.told_failures.get_mut(node) {
            if *told == key {
                return false;
            }
            *told = key;
            return true;
        }
        if self.told_failures.len() >= FAILURES_TOLD {
            self.told_failures.pop_first();
        }
        self.told_failures.insert(node.to_string(), key);
        true
    }

    fn log_silence(&mut self, node: &str, err: &SyncError, now: Instant) {
        self.silence_logged
            .retain(|_, at| now.saturating_duration_since(*at) < SILENCE_LOG_PERIOD);
        if !self.silence_logged.contains_key(node) {
            self.silence_logged.insert(node.to_string(), now);
            info!(
                "Propagation sync from {} failed: {}",
                short(node),
                redact_hashes(&err.to_string())
            );
        }
    }

    fn re_arm(&mut self, now: Instant) {
        self.arm(now, Duration::MAX);
    }

    fn retry_soon(&mut self, now: Instant) {
        self.arm(now, PROPAGATION_SYNC_SHORT_RETRY);
    }

    fn retry_backed_off(&mut self, now: Instant) {
        if self.stopped {
            return;
        }
        let wait = self
            .backoff
            .map_or(PROPAGATION_SYNC_SHORT_RETRY, |wait| wait.saturating_mul(2));
        self.backoff = Some(wait);
        self.arm(now, wait);
    }

    fn arm(&mut self, now: Instant, wait: Duration) {
        if self.stopped {
            return;
        }
        let rotation = self.rotation;
        self.due_at = self.interval.and_then(|interval| {
            // Split between the pinned nodes, but never below the short retry, so
            // many pinned nodes cannot turn the schedule into a busy loop.
            let share = (interval / rotation).max(PROPAGATION_SYNC_SHORT_RETRY.min(interval));
            now.checked_add(share.min(wait))
        });
    }
}

/// How a sync names the held messages it left for another session of this identity,
/// after their count.
pub(crate) const LEFT_FOR_ANOTHER_SESSION: &str =
    "left on the mailbox server for another of your sessions";

/// `synced 3 messages from deadbeef: 2 delivered, 1 duplicate`, naming only the non-zero
/// outcomes of what the sync received, so a message an earlier sync left for another
/// session and this one did not ask for again is not among them. A deferral that
/// followed an ask for the sender's announce says so, with what to do next.
fn synced_line(report: &FetchReport) -> String {
    let outcomes: Vec<String> = [
        (report.delivered, "delivered", "delivered"),
        (report.presence, "presence", "presence"),
        (report.duplicates, "duplicate", "duplicates"),
        (report.discarded, "discarded", "discarded"),
        (report.deferred, "deferred", "deferred"),
        (
            report.left_received(),
            LEFT_FOR_ANOTHER_SESSION,
            LEFT_FOR_ANOTHER_SESSION,
        ),
    ]
    .into_iter()
    .filter(|(count, _, _)| *count > 0)
    .map(|(count, one, many)| plural(count, one, many))
    .collect();
    let mut line = format!(
        "synced {} from {}",
        plural(report.received, "message", "messages"),
        short(&report.node)
    );
    if !outcomes.is_empty() {
        line.push_str(": ");
        line.push_str(&outcomes.join(", "));
    }
    if let Some(suffix) = sync_ask_suffix(report.deferred, report.deferred_after_ask) {
        line.push_str(&format!(" ({suffix})"));
    }
    line
}

/// Why some of a sync's deferred messages wait on an announce and what to do next, shared
/// by the idle sync line and `.mesh messaging sync`.
pub(crate) fn sync_ask_suffix(deferred: usize, deferred_after_ask: usize) -> Option<String> {
    if deferred_after_ask == 0 {
        return None;
    }
    let (them, arrival) = if deferred_after_ask == 1 {
        ("it", "the sender is seen")
    } else {
        ("them", "the senders are seen")
    };
    let share = if deferred_after_ask < deferred {
        format!("for {deferred_after_ask} of {deferred}, ")
    } else {
        String::new()
    };
    Some(format!(
        "{share}{ASKED_FOR_SOURCE}; the next sync delivers {them} once {arrival}, or run .mesh messaging sync in a minute"
    ))
}

pub(crate) fn plural(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

#[cfg(test)]
mod synced_ask_line_tests {
    use super::*;

    #[test]
    fn a_deferral_after_an_ask_names_it_and_the_next_step() {
        let mut report = FetchReport {
            node: "deadbeefdeadbeefdeadbeefdeadbeef".to_string(),
            listed: 2,
            wanted: 2,
            received: 2,
            delivered: 1,
            presence: 0,
            duplicates: 0,
            discarded: 0,
            deferred: 1,
            deferred_after_ask: 0,
            acknowledged: 1,
            left_for_session: 0,
        };
        assert_eq!(
            synced_line(&report),
            "synced 2 messages from deadbeef: 1 delivered, 1 deferred",
            "a later sighting keeps the plain wording"
        );
        report.deferred_after_ask = 1;
        assert_eq!(
            synced_line(&report),
            "synced 2 messages from deadbeef: 1 delivered, 1 deferred (the sender is not known yet; asked the mesh to look for it; the next sync delivers it once the sender is seen, or run .mesh messaging sync in a minute)"
        );
    }

    #[test]
    fn a_partial_ask_gives_the_count_and_picks_the_pronoun_by_it() {
        let mut report = FetchReport {
            node: "deadbeefdeadbeefdeadbeefdeadbeef".to_string(),
            listed: 3,
            wanted: 3,
            received: 3,
            delivered: 0,
            presence: 0,
            duplicates: 0,
            discarded: 0,
            deferred: 3,
            deferred_after_ask: 1,
            acknowledged: 0,
            left_for_session: 0,
        };
        assert_eq!(
            synced_line(&report),
            "synced 3 messages from deadbeef: 3 deferred (for 1 of 3, the sender is not known yet; asked the mesh to look for it; the next sync delivers it once the sender is seen, or run .mesh messaging sync in a minute)"
        );
        report.deferred_after_ask = 2;
        assert_eq!(
            synced_line(&report),
            "synced 3 messages from deadbeef: 3 deferred (for 2 of 3, the sender is not known yet; asked the mesh to look for it; the next sync delivers them once the senders are seen, or run .mesh messaging sync in a minute)"
        );
        report.deferred_after_ask = 3;
        assert_eq!(
            synced_line(&report),
            "synced 3 messages from deadbeef: 3 deferred (the sender is not known yet; asked the mesh to look for it; the next sync delivers them once the senders are seen, or run .mesh messaging sync in a minute)"
        );
    }

    #[test]
    fn a_reply_left_for_another_session_is_named_after_the_other_outcomes() {
        let report = FetchReport {
            node: "deadbeefdeadbeefdeadbeefdeadbeef".to_string(),
            listed: 2,
            wanted: 2,
            received: 2,
            delivered: 1,
            presence: 0,
            duplicates: 0,
            discarded: 0,
            deferred: 0,
            deferred_after_ask: 0,
            acknowledged: 1,
            left_for_session: 1,
        };
        assert_eq!(
            synced_line(&report),
            "synced 2 messages from deadbeef: 1 delivered, 1 left on the mailbox server for another of your sessions"
        );
        let with_earlier = FetchReport {
            listed: 4,
            left_for_session: 3,
            ..report
        };
        assert_eq!(
            synced_line(&with_earlier),
            "synced 2 messages from deadbeef: 1 delivered, 1 left on the mailbox server for another of your sessions",
            "only what this sync received is counted, not what an earlier one left"
        );
    }

    #[test]
    fn a_fetched_farewell_is_named_presence() {
        let report = FetchReport {
            node: "deadbeefdeadbeefdeadbeefdeadbeef".to_string(),
            listed: 1,
            wanted: 1,
            received: 1,
            delivered: 0,
            presence: 1,
            duplicates: 0,
            discarded: 0,
            deferred: 0,
            deferred_after_ask: 0,
            acknowledged: 1,
            left_for_session: 0,
        };
        assert_eq!(
            synced_line(&report),
            "synced 1 message from deadbeef: 1 presence"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::propagation_fetch::MAX_WANTS_PER_FETCH;
    use crate::mesh::propagation_nodes::NodeSelectionError;

    #[test]
    fn a_burst_admits_exactly_the_bucket_capacity() {
        let mut limiter = RateLimiter::new();
        let now = Instant::now();
        let admitted = (0..100)
            .filter(|_| limiter.admit(Source::Message, now))
            .count();
        assert_eq!(admitted, IDLE_NOTIFY_BURST as usize);
    }

    #[test]
    fn one_refill_interval_returns_exactly_one_token() {
        let mut limiter = RateLimiter::new();
        let now = Instant::now();
        for _ in 0..IDLE_NOTIFY_BURST {
            assert!(limiter.admit(Source::Message, now));
        }
        assert!(!limiter.admit(Source::Message, now));
        let later = now + IDLE_NOTIFY_REFILL_INTERVAL;
        assert!(limiter.admit(Source::Message, later));
        assert!(!limiter.admit(Source::Message, later));
    }

    /// The half interval left over after the first credit still counts towards the
    /// next token instead of being forgotten when the bucket is credited.
    #[test]
    fn a_partial_interval_carries_its_remainder_into_the_next_refill() {
        let mut limiter = RateLimiter::new();
        let now = Instant::now();
        for _ in 0..IDLE_NOTIFY_BURST {
            assert!(limiter.admit(Source::Message, now));
        }
        assert!(!limiter.admit(Source::Message, now));

        let one_and_a_half = now + IDLE_NOTIFY_REFILL_INTERVAL * 3 / 2;
        assert!(limiter.admit(Source::Message, one_and_a_half));
        assert!(!limiter.admit(Source::Message, one_and_a_half));

        let two = now + IDLE_NOTIFY_REFILL_INTERVAL * 2;
        assert!(limiter.admit(Source::Message, two));
        assert!(!limiter.admit(Source::Message, two));
    }

    #[test]
    fn a_long_gap_never_fills_the_bucket_past_its_capacity() {
        let mut limiter = RateLimiter::new();
        let now = Instant::now();
        assert!(limiter.admit(Source::Mesh, now));
        let much_later = now + IDLE_NOTIFY_REFILL_INTERVAL * 1_000;
        let admitted = (0..100)
            .filter(|_| limiter.admit(Source::Mesh, much_later))
            .count();
        assert_eq!(admitted, IDLE_NOTIFY_BURST as usize);
    }

    #[test]
    fn buckets_are_independent_per_source() {
        let mut limiter = RateLimiter::new();
        let now = Instant::now();
        for _ in 0..IDLE_NOTIFY_BURST {
            assert!(limiter.admit(Source::Message, now));
        }
        assert!(!limiter.admit(Source::Message, now));
        assert!(limiter.admit(Source::Propagation, now));
    }

    #[test]
    fn the_work_source_has_its_own_bucket_that_bursts_then_refuses() {
        let mut limiter = RateLimiter::new();
        let now = Instant::now();
        for _ in 0..IDLE_NOTIFY_BURST {
            assert!(limiter.admit(Source::Work, now));
        }
        assert!(!limiter.admit(Source::Work, now));
        assert!(limiter.admit(Source::Message, now));
    }

    #[test]
    fn coalescer_flushes_one_summary_line_per_peer_and_is_then_empty() {
        let mut coalescer = Coalescer::default();
        assert!(coalescer.is_empty());
        for _ in 0..95 {
            coalescer.fold("deadbeef");
        }
        assert!(!coalescer.is_empty());
        let lines: Vec<Vec<String>> = coalescer
            .flush()
            .into_iter()
            .map(|note| note.render_lines())
            .collect();
        assert_eq!(lines, vec![vec!["[mesh] (95 more from deadbeef)"]]);
        assert!(coalescer.is_empty());
        assert!(coalescer.flush().is_empty());
    }

    #[test]
    fn coalescer_keeps_peers_apart() {
        let mut coalescer = Coalescer::default();
        coalescer.fold("deadbeef");
        coalescer.fold("cafef00d");
        coalescer.fold("cafef00d");
        let lines: Vec<String> = coalescer
            .flush()
            .into_iter()
            .flat_map(|note| note.render_lines())
            .collect();
        assert_eq!(lines.len(), 2);
        assert!(lines.contains(&"[mesh] (1 more from deadbeef)".to_string()));
        assert!(lines.contains(&"[mesh] (2 more from cafef00d)".to_string()));
    }

    /// A remembered line folds its repeats from the same peer only: other words, another
    /// source or another peer are new lines. The flush names the repeats per repeated
    /// line, where the same words under another source are another line, so a peer that
    /// kept sending two lines gets two summaries, and forgets the lines, so the same
    /// words after it are shown again.
    #[test]
    fn coalescer_folds_repeats_of_a_delivered_line_until_the_flush_forgets_it() {
        let mut coalescer = Coalescer::default();
        assert!(!coalescer.fold_repeat("deadbeef", Source::Message, "says: hi"));
        coalescer.remember_delivered("deadbeef", Source::Message, "says: hi");
        assert!(!coalescer.is_empty(), "a remembered line needs the flush");
        for _ in 0..3 {
            assert!(coalescer.fold_repeat("deadbeef", Source::Message, "says: hi"));
        }
        assert!(!coalescer.fold_repeat("deadbeef", Source::Message, "says: bye"));
        assert!(!coalescer.fold_repeat("deadbeef", Source::Mesh, "says: hi"));
        assert!(!coalescer.fold_repeat("cafef00d", Source::Message, "says: hi"));
        coalescer.remember_delivered("deadbeef", Source::Message, "says: bye");
        assert!(coalescer.fold_repeat("deadbeef", Source::Message, "says: bye"));
        coalescer.remember_delivered("deadbeef", Source::Mesh, "says: hi");
        for _ in 0..2 {
            assert!(coalescer.fold_repeat("deadbeef", Source::Mesh, "says: hi"));
        }
        assert!(!coalescer.fold_repeat("deadbeef", Source::Reply, "says: hi"));

        let lines: Vec<String> = coalescer
            .flush()
            .into_iter()
            .flat_map(|note| note.render_lines())
            .collect();

        assert_eq!(
            lines,
            [
                "[mesh] (2 more of the same line from deadbeef)",
                "[mesh] (1 more of the same line from deadbeef)",
                "[mesh] (3 more of the same line from deadbeef)",
            ],
            "one summary per repeated line"
        );
        assert!(coalescer.is_empty());
        assert!(!coalescer.fold_repeat("deadbeef", Source::Message, "says: hi"));
        assert!(!coalescer.fold_repeat("deadbeef", Source::Message, "says: bye"));
    }

    #[test]
    fn coalescer_remembers_a_bounded_number_of_delivered_lines() {
        let mut coalescer = Coalescer::default();
        for i in 0..IDLE_COALESCE_MAX_DELIVERED_LINES + 1 {
            coalescer.remember_delivered("deadbeef", Source::Message, &format!("line {i}"));
        }
        assert!(coalescer.fold_repeat("deadbeef", Source::Message, "line 0"));
        assert!(
            !coalescer.fold_repeat(
                "deadbeef",
                Source::Message,
                &format!("line {IDLE_COALESCE_MAX_DELIVERED_LINES}")
            ),
            "a line past the memory's cap is not remembered, so it is shown again"
        );
    }

    #[test]
    fn coalescer_names_a_bounded_number_of_peers_and_counts_the_rest_together() {
        const PEERS: usize = 50;
        const EVENTS: usize = 100;
        let mut coalescer = Coalescer::default();
        for i in 0..EVENTS {
            coalescer.fold(&format!("{:08x}", i % PEERS));
        }

        let lines: Vec<String> = coalescer
            .flush()
            .into_iter()
            .flat_map(|note| note.render_lines())
            .collect();

        assert_eq!(lines.len(), IDLE_COALESCE_MAX_PEERS + 1);
        let events_per_peer = EVENTS / PEERS;
        for (i, line) in lines[..IDLE_COALESCE_MAX_PEERS].iter().enumerate() {
            assert_eq!(
                line,
                &format!("[mesh] ({events_per_peer} more from {i:08x})")
            );
        }
        let other_peers = PEERS - IDLE_COALESCE_MAX_PEERS;
        let other_events = other_peers * events_per_peer;
        assert!(other_peers <= IDLE_COALESCE_MAX_OTHER_PEERS);
        assert_eq!(
            lines[IDLE_COALESCE_MAX_PEERS],
            format!("[mesh] ({other_events} more from {other_peers} other sessions)")
        );
        assert!(coalescer.is_empty());
    }

    /// A flood that mints a fresh peer id per event must not grow a set with it: the
    /// unnamed peers are remembered up to the cap and counted past it.
    #[test]
    fn coalescer_stops_remembering_other_peers_at_the_cap_and_says_so() {
        const PEERS: usize = 10_000;
        let mut coalescer = Coalescer::default();
        for i in 0..PEERS {
            coalescer.fold(&format!("{i:08x}"));
            assert!(coalescer.other_peers.len() <= IDLE_COALESCE_MAX_OTHER_PEERS);
        }
        assert!(coalescer.other_peers.is_saturated());

        let lines: Vec<String> = coalescer
            .flush()
            .into_iter()
            .flat_map(|note| note.render_lines())
            .collect();

        assert_eq!(lines.len(), IDLE_COALESCE_MAX_PEERS + 1);
        let other_events = PEERS - IDLE_COALESCE_MAX_PEERS;
        assert_eq!(
            lines[IDLE_COALESCE_MAX_PEERS],
            format!(
                "[mesh] ({other_events} more from {IDLE_COALESCE_MAX_OTHER_PEERS}+ other sessions)"
            )
        );
        assert!(coalescer.is_empty());
        assert!(
            !coalescer.other_peers.is_saturated(),
            "the flush resets the saturation with the set"
        );
    }

    const NODE: &str = "deadbeefdeadbeefdeadbeefdeadbeef";

    fn report(received: usize, delivered: usize, duplicates: usize) -> FetchReport {
        FetchReport {
            node: NODE.to_string(),
            listed: received,
            wanted: received,
            received,
            delivered,
            presence: 0,
            duplicates,
            discarded: 0,
            deferred: 0,
            deferred_after_ask: 0,
            acknowledged: received,
            left_for_session: 0,
        }
    }

    fn link_failure(text: &str) -> Result<FetchReport, SyncError> {
        Err(SyncError::Link(RequestError::LinkFailed(text.to_string())))
    }

    /// Many pinned nodes split the interval no finer than the short retry, and an
    /// interval shorter than that retry is never stretched by the floor.
    #[test]
    fn the_split_interval_is_floored_at_the_short_retry() {
        let now = Instant::now();
        for (interval, nodes, due) in [
            (300, 100, PROPAGATION_SYNC_SHORT_RETRY),
            (300, 2, Duration::from_secs(150)),
            (5, 3, Duration::from_secs(5)),
        ] {
            let mut schedule = SyncSchedule::new(interval, true);
            assert!(schedule.accepts_request());
            schedule.rotate_over(nodes);
            schedule.started(NODE.to_string());
            assert_eq!(schedule.finished(&Ok(report(0, 0, 0)), now), None);
            assert_eq!(
                schedule.due_at(),
                Some(now + due),
                "{interval} s over {nodes}"
            );
        }
    }

    #[test]
    fn with_two_pinned_nodes_the_interval_is_split_so_each_is_asked_once_per_interval() {
        let mut schedule = SyncSchedule::new(300, true);
        let now = Instant::now();
        assert!(schedule.accepts_request());
        schedule.rotate_over(2);
        schedule.started(NODE.to_string());
        assert_eq!(schedule.finished(&Ok(report(0, 0, 0)), now), None);
        assert_eq!(schedule.due_at(), Some(now + Duration::from_secs(150)));

        assert!(schedule.accepts_request());
        schedule.rotate_over(1);
        schedule.started(NODE.to_string());
        assert_eq!(schedule.finished(&Ok(report(0, 0, 0)), now), None);
        assert_eq!(schedule.due_at(), Some(now + Duration::from_secs(300)));
    }

    #[test]
    fn sync_schedule_re_arms_the_interval_from_the_end_of_a_fetch() {
        let mut schedule = SyncSchedule::new(300, true);
        let now = Instant::now();
        assert_eq!(schedule.due_at(), None);
        assert!(schedule.accepts_request());
        schedule.started(NODE.to_string());
        let later = now + Duration::from_secs(40);
        assert_eq!(schedule.finished(&Ok(report(0, 0, 0)), later), None);
        assert_eq!(schedule.due_at(), Some(later + Duration::from_secs(300)));
        assert!(schedule.accepts_request());
        assert_eq!(
            schedule.due_at(),
            None,
            "accepting a request takes the timer"
        );
    }

    #[test]
    fn a_request_refused_while_a_fetch_runs_is_replayed_when_it_ends() {
        let now = Instant::now();
        for outcome in [
            Ok(report(0, 0, 0)),
            Err(SyncError::Cancelled),
            Err(SyncError::NoPropagationNode(
                NodeSelectionError::NoPropagationNode,
            )),
            link_failure("the relay hung up"),
        ] {
            let mut schedule = SyncSchedule::new(300, true);
            assert!(schedule.accepts_request());
            schedule.started(NODE.to_string());
            assert!(
                !schedule.accepts_request(),
                "one fetch at a time: {outcome:?}"
            );
            schedule.finished(&outcome, now);
            assert_eq!(
                schedule.due_at(),
                Some(now),
                "the refused request is due as soon as the fetch ends: {outcome:?}"
            );
            assert!(schedule.accepts_request());
            schedule.started(NODE.to_string());
            schedule.finished(&Ok(report(0, 0, 0)), now);
            assert_eq!(
                schedule.due_at(),
                Some(now + Duration::from_secs(300)),
                "a replay is owed once: {outcome:?}"
            );
        }
    }

    #[test]
    fn sync_schedule_with_a_zero_interval_never_accepts_and_never_arms() {
        let mut schedule = SyncSchedule::new(0, true);
        let now = Instant::now();
        assert!(!schedule.accepts_request());
        schedule.no_node(now);
        assert_eq!(schedule.due_at(), None);
        schedule.heal(now);
        assert_eq!(schedule.due_at(), None);
        assert!(!schedule.accepts_request());
    }

    #[test]
    fn sync_schedule_is_manual_only_when_the_node_does_not_announce() {
        let mut schedule = SyncSchedule::new(300, false);
        let now = Instant::now();
        assert!(!schedule.accepts_request());
        schedule.no_node(now);
        assert_eq!(schedule.due_at(), None);
        schedule.heal(now);
        assert_eq!(schedule.due_at(), None);
        assert!(!schedule.accepts_request());
    }

    #[test]
    fn an_interval_too_large_to_schedule_never_arms_and_never_panics() {
        let mut schedule = SyncSchedule::new(u64::MAX, true);
        let now = Instant::now();
        assert!(schedule.accepts_request());
        schedule.started(NODE.to_string());
        assert_eq!(schedule.finished(&Ok(report(0, 0, 0)), now), None);
        assert_eq!(schedule.due_at(), None);
        schedule.started(NODE.to_string());
        assert!(
            schedule
                .finished(&link_failure("the relay hung up"), now)
                .is_some()
        );
        assert_eq!(schedule.due_at(), None);
        schedule.no_node(now);
        assert_eq!(
            schedule.due_at(),
            Some(now + PROPAGATION_SYNC_SHORT_RETRY),
            "the no-node retry still fits the clock"
        );
        schedule.mesh_off();
        schedule.heal(now);
        assert_eq!(
            schedule.due_at(),
            None,
            "healing does not arm an interval that never fits"
        );
    }

    #[test]
    fn a_fetch_that_deferred_a_body_is_retried_soon() {
        let now = Instant::now();
        let deferred = || FetchReport {
            deferred: 1,
            ..report(1, 0, 0)
        };
        let mut schedule = SyncSchedule::new(300, true);
        schedule.started(NODE.to_string());
        assert_eq!(
            schedule.finished(&Ok(deferred()), now),
            Some("synced 1 message from deadbeef: 1 deferred".to_string())
        );
        assert_eq!(
            schedule.due_at(),
            Some(now + PROPAGATION_SYNC_SHORT_RETRY),
            "the sender's announce is waited for as a node's is"
        );
        let mut short_interval = SyncSchedule::new(5, true);
        short_interval.started(NODE.to_string());
        short_interval.finished(&Ok(deferred()), now);
        assert_eq!(
            short_interval.due_at(),
            Some(now + Duration::from_secs(5)),
            "the interval wins when it is the shorter wait"
        );
    }

    #[test]
    fn retries_after_a_deferred_body_back_off_to_the_interval() {
        let now = Instant::now();
        let deferred = || FetchReport {
            deferred: 1,
            ..report(1, 0, 0)
        };
        let mut schedule = SyncSchedule::new(300, true);
        for secs in [15, 30, 60, 120, 240] {
            schedule.started(NODE.to_string());
            schedule.finished(&Ok(deferred()), now);
            assert_eq!(
                schedule.due_at(),
                Some(now + Duration::from_secs(secs)),
                "each deferred fetch doubles the wait"
            );
        }
        for _ in 0..3 {
            schedule.started(NODE.to_string());
            schedule.finished(&Ok(deferred()), now);
            assert_eq!(
                schedule.due_at(),
                Some(now + Duration::from_secs(300)),
                "the backoff is capped at the interval"
            );
        }
        schedule.started(NODE.to_string());
        schedule.finished(&Ok(report(1, 1, 0)), now);
        assert_eq!(schedule.due_at(), Some(now + Duration::from_secs(300)));
        schedule.started(NODE.to_string());
        schedule.finished(&Ok(deferred()), now);
        assert_eq!(
            schedule.due_at(),
            Some(now + PROPAGATION_SYNC_SHORT_RETRY),
            "a fetch that deferred nothing resets the backoff"
        );
    }

    #[test]
    fn a_full_page_is_followed_by_another_fetch_soon() {
        let now = Instant::now();
        let draining = || report(MAX_WANTS_PER_FETCH, MAX_WANTS_PER_FETCH, 0);
        let mut schedule = SyncSchedule::new(300, true);
        schedule.started(NODE.to_string());
        schedule.finished(&Ok(draining()), now);
        assert_eq!(schedule.due_at(), Some(now + PROPAGATION_SYNC_SHORT_RETRY));
        schedule.started(NODE.to_string());
        schedule.finished(&Ok(draining()), now);
        assert_eq!(
            schedule.due_at(),
            Some(now + PROPAGATION_SYNC_SHORT_RETRY),
            "a backlog is drained page by page without backing off"
        );
        schedule.started(NODE.to_string());
        let one_stuck = FetchReport {
            deferred: 1,
            ..report(MAX_WANTS_PER_FETCH, MAX_WANTS_PER_FETCH - 1, 0)
        };
        schedule.finished(&Ok(one_stuck.clone()), now);
        schedule.started(NODE.to_string());
        schedule.finished(&Ok(one_stuck), now);
        assert_eq!(
            schedule.due_at(),
            Some(now + PROPAGATION_SYNC_SHORT_RETRY),
            "one body waiting for its sender does not slow a backlog that is being delivered"
        );
        schedule.started(NODE.to_string());
        schedule.finished(
            &Ok(report(MAX_WANTS_PER_FETCH - 1, MAX_WANTS_PER_FETCH - 1, 0)),
            now,
        );
        assert_eq!(
            schedule.due_at(),
            Some(now + Duration::from_secs(300)),
            "a page with room left is the last of the backlog"
        );
    }

    #[test]
    fn a_full_page_of_farewells_is_progress_and_is_followed_by_another_fetch_soon() {
        let now = Instant::now();
        let farewells = || FetchReport {
            presence: MAX_WANTS_PER_FETCH,
            ..report(MAX_WANTS_PER_FETCH, 0, 0)
        };
        let mut schedule = SyncSchedule::new(300, true);
        for _ in 0..3 {
            schedule.started(NODE.to_string());
            schedule.finished(&Ok(farewells()), now);
        }
        assert_eq!(
            schedule.due_at(),
            Some(now + PROPAGATION_SYNC_SHORT_RETRY),
            "farewells taken as presence keep the short retry as delivered mail does"
        );
    }

    #[test]
    fn a_full_page_that_serves_nothing_backs_off() {
        let now = Instant::now();
        let unserved = || FetchReport {
            listed: 100,
            wanted: MAX_WANTS_PER_FETCH,
            ..report(0, 0, 0)
        };
        let mut schedule = SyncSchedule::new(300, true);
        for secs in [15, 30, 60, 120, 240, 300, 300] {
            schedule.started(NODE.to_string());
            schedule.finished(&Ok(unserved()), now);
            assert_eq!(
                schedule.due_at(),
                Some(now + Duration::from_secs(secs)),
                "a full page that serves nothing doubles the wait up to the interval"
            );
        }
        schedule.started(NODE.to_string());
        schedule.finished(&Ok(report(MAX_WANTS_PER_FETCH, 1, 0)), now);
        assert_eq!(
            schedule.due_at(),
            Some(now + PROPAGATION_SYNC_SHORT_RETRY),
            "a full page that serves something is a draining backlog again"
        );
        schedule.started(NODE.to_string());
        schedule.finished(&Ok(unserved()), now);
        assert_eq!(
            schedule.due_at(),
            Some(now + PROPAGATION_SYNC_SHORT_RETRY),
            "progress reset the backoff"
        );
        schedule.started(NODE.to_string());
        schedule.finished(&Ok(report(1, 1, 0)), now);
        assert_eq!(schedule.due_at(), Some(now + Duration::from_secs(300)));
        schedule.started(NODE.to_string());
        schedule.finished(&Ok(unserved()), now);
        assert_eq!(
            schedule.due_at(),
            Some(now + PROPAGATION_SYNC_SHORT_RETRY),
            "a short page reset the backoff too"
        );
    }

    #[test]
    fn sync_schedule_heals_an_automatic_schedule_left_unarmed() {
        let now = Instant::now();
        let mut schedule = SyncSchedule::new(300, true);
        schedule.heal(now);
        assert_eq!(schedule.due_at(), Some(now + PROPAGATION_SYNC_SHORT_RETRY));
        let later = now + Duration::from_secs(5);
        schedule.heal(later);
        assert_eq!(
            schedule.due_at(),
            Some(now + PROPAGATION_SYNC_SHORT_RETRY),
            "an armed timer is left alone"
        );
        assert!(schedule.accepts_request());
        schedule.started(NODE.to_string());
        schedule.heal(later);
        assert_eq!(schedule.due_at(), None, "a running fetch is left alone");
    }

    #[test]
    fn sync_schedule_retries_sooner_while_no_node_has_announced() {
        let now = Instant::now();
        let mut schedule = SyncSchedule::new(300, true);
        schedule.no_node(now);
        assert_eq!(schedule.due_at(), Some(now + PROPAGATION_SYNC_SHORT_RETRY));
        let mut short_interval = SyncSchedule::new(5, true);
        short_interval.no_node(now);
        assert_eq!(
            short_interval.due_at(),
            Some(now + Duration::from_secs(5)),
            "the interval wins when it is the shorter wait"
        );
        let mut raced = SyncSchedule::new(300, true);
        raced.started(NODE.to_string());
        assert_eq!(
            raced.finished(
                &Err(SyncError::NoPropagationNode(
                    NodeSelectionError::NoPropagationNode
                )),
                now
            ),
            None
        );
        assert_eq!(
            raced.due_at(),
            Some(now + PROPAGATION_SYNC_SHORT_RETRY),
            "a node that vanished between the check and the fetch is waited for the same way"
        );
    }

    #[test]
    fn sync_schedule_stops_when_the_mesh_is_off() {
        let now = Instant::now();
        let mut schedule = SyncSchedule::new(300, true);
        schedule.no_node(now);
        assert!(schedule.due_at().is_some());
        schedule.mesh_off();
        assert_eq!(schedule.due_at(), None);
        let mut replay_owed = SyncSchedule::new(300, true);
        assert!(replay_owed.accepts_request());
        replay_owed.started(NODE.to_string());
        assert!(!replay_owed.accepts_request());
        replay_owed.mesh_off();
        replay_owed.finished(&Err(SyncError::Cancelled), now);
        assert_eq!(
            replay_owed.due_at(),
            None,
            "a replay owed before the mesh went off is forgotten with it"
        );
        for outcome in [
            Err(SyncError::NoPropagationNode(
                NodeSelectionError::NoPropagationNode,
            )),
            Ok(FetchReport {
                deferred: 1,
                ..report(1, 0, 0)
            }),
        ] {
            replay_owed.started(NODE.to_string());
            replay_owed.finished(&outcome, now);
            assert_eq!(
                replay_owed.due_at(),
                None,
                "a fetch ending after the mesh went off arms no retry either: {outcome:?}"
            );
        }
        assert!(
            replay_owed.accepts_request(),
            "the next request is what starts the schedule again"
        );
        replay_owed.started(NODE.to_string());
        replay_owed.finished(
            &Ok(FetchReport {
                deferred: 1,
                ..report(1, 0, 0)
            }),
            now,
        );
        assert_eq!(
            replay_owed.due_at(),
            Some(now + PROPAGATION_SYNC_SHORT_RETRY),
            "the deferred fetches that ended while the mesh was off left no backoff behind"
        );
        replay_owed.started(NODE.to_string());
        replay_owed.finished(&Ok(report(0, 0, 0)), now);
        assert_eq!(replay_owed.due_at(), Some(now + Duration::from_secs(300)));
    }

    #[test]
    fn sync_schedule_reports_what_arrived_and_stays_quiet_otherwise() {
        let now = Instant::now();
        let mut schedule = SyncSchedule::new(300, true);
        schedule.started(NODE.to_string());
        assert_eq!(
            schedule.finished(&Ok(report(3, 2, 1)), now),
            Some("synced 3 messages from deadbeef: 2 delivered, 1 duplicate".to_string())
        );
        schedule.started(NODE.to_string());
        assert_eq!(
            schedule.finished(&Ok(report(1, 1, 0)), now),
            Some("synced 1 message from deadbeef: 1 delivered".to_string())
        );
        schedule.started(NODE.to_string());
        assert_eq!(schedule.finished(&Ok(report(0, 0, 0)), now), None);
    }

    #[test]
    fn sync_schedule_says_a_failure_once_until_it_changes_or_a_fetch_succeeds() {
        let now = Instant::now();
        let mut schedule = SyncSchedule::new(300, true);
        let hash = "ab".repeat(16);
        let failure = format!("session {hash} is not reachable");
        schedule.started(NODE.to_string());
        let line = schedule.finished(&link_failure(&failure), now).unwrap();
        assert_eq!(
            line,
            "sync from deadbeef failed: The mesh connection failed: session abababab is not reachable"
        );
        assert_eq!(schedule.due_at(), Some(now + Duration::from_secs(300)));

        schedule.started(NODE.to_string());
        assert_eq!(
            schedule.finished(&link_failure(&failure), now),
            None,
            "the same failure again is not repeated"
        );
        schedule.started(NODE.to_string());
        assert!(
            schedule
                .finished(&link_failure("the relay hung up"), now)
                .is_some(),
            "a different failure is said"
        );
        schedule.started(NODE.to_string());
        assert_eq!(schedule.finished(&Ok(report(0, 0, 0)), now), None);
        schedule.started(NODE.to_string());
        assert!(
            schedule
                .finished(&link_failure("the relay hung up"), now)
                .is_some(),
            "a success in between makes the failure news again"
        );
    }

    /// Two strangers' nodes that each fail the same way, picked by turns, are each said
    /// once, not on every turn; a success from one makes its next failure news.
    #[test]
    fn a_failure_is_said_once_per_node_however_the_picks_alternate() {
        let now = Instant::now();
        let mut schedule = SyncSchedule::new(300, true);
        let first = "e4cfe9b4".repeat(4);
        let second = "38557f0a".repeat(4);
        let fail = |schedule: &mut SyncSchedule, node: &str| {
            schedule.started(node.to_string());
            schedule.finished(&link_failure("the link did not come up"), now)
        };
        assert!(fail(&mut schedule, &first).is_some());
        assert!(fail(&mut schedule, &second).is_some());
        for _ in 0..3 {
            assert_eq!(fail(&mut schedule, &first), None, "said once per node");
            assert_eq!(fail(&mut schedule, &second), None, "said once per node");
        }
        schedule.started(first.clone());
        assert_eq!(schedule.finished(&Ok(report(0, 0, 0)), now), None);
        assert!(
            fail(&mut schedule, &first).is_some(),
            "a success makes that node's failure news again"
        );
        assert_eq!(fail(&mut schedule, &second), None);
    }

    #[test]
    fn a_silent_node_is_said_once_and_logged_once_per_node_per_hour() {
        crate::testing::install_log_collector();
        let node = "5e1e07ce".repeat(4);
        let other = "0dd5e1e0".repeat(4);
        let silent = |node: &str| -> Result<FetchReport, SyncError> {
            Err(SyncError::ListUnanswered {
                node: short(node).to_string(),
                after: Duration::from_secs(60),
            })
        };
        let logged = |node: &str| {
            let marker = format!(
                "Propagation sync from {0} failed: Mailbox server {0} did not answer",
                short(node)
            );
            crate::testing::info_snapshot()
                .iter()
                .filter(|line| line.starts_with(&marker))
                .count()
        };
        let start = Instant::now();
        let mut schedule = SyncSchedule::new(60, true);

        schedule.started(node.clone());
        let line = schedule
            .finished(&silent(&node), start)
            .expect("the first silence is said");
        assert_eq!(
            line,
            "sync from 5e1e07ce failed: Mailbox server 5e1e07ce did not answer the request for its message list within 60 s, so it may be down, busy or out of reach on this path (a mailbox server that does not allow your user ID refuses it rather than staying silent); .mesh messaging sync tries again, and .mesh config show shows when it was last seen"
        );
        assert_eq!(logged(&node), 1);

        for minute in 1..60 {
            schedule.started(node.clone());
            assert_eq!(
                schedule.finished(&silent(&node), start + Duration::from_secs(60 * minute)),
                None,
                "only the first silence of a run is said"
            );
        }
        assert_eq!(logged(&node), 1, "nor logged again within the hour");

        schedule.started(node.clone());
        assert_eq!(
            schedule.finished(&silent(&node), start + SILENCE_LOG_PERIOD),
            None
        );
        assert_eq!(logged(&node), 2, "an hour on, the silence is logged again");

        schedule.started(other.clone());
        assert!(
            schedule
                .finished(&silent(&other), start + SILENCE_LOG_PERIOD)
                .is_some(),
            "another node's silence is its own news"
        );
        assert_eq!(logged(&other), 1, "and its own log line");
        assert_eq!(schedule.silence_logged.len(), 2);

        let closed_node = "c105edc1".repeat(4);
        let closed = Err(SyncError::ListLinkClosed {
            node: short(&closed_node).to_string(),
        });
        let closed_logged = || {
            crate::testing::info_snapshot()
                .iter()
                .filter(|line| {
                    line.starts_with(
                        "Propagation sync from c105edc1 failed: The connection to mailbox server c105edc1 closed",
                    )
                })
                .count()
        };
        for minute in 0..2 {
            schedule.started(closed_node.clone());
            schedule.finished(&closed, start + Duration::from_secs(60 * minute));
        }
        assert_eq!(
            closed_logged(),
            1,
            "a link that closed under the list request is a silence too, logged once"
        );

        schedule.started(node.clone());
        schedule.finished(
            &link_failure("the relay hung up"),
            start + SILENCE_LOG_PERIOD,
        );
        assert_eq!(
            logged(&node),
            2,
            "a failure that is not silence is not logged as one"
        );
    }

    #[test]
    fn a_silent_node_that_ends_its_fetches_both_ways_is_said_once() {
        let now = Instant::now();
        let mut schedule = SyncSchedule::new(60, true);
        let node = short(NODE).to_string();
        let unanswered = Err(SyncError::ListUnanswered {
            node: node.clone(),
            after: Duration::from_secs(60),
        });
        let closed = Err(SyncError::ListLinkClosed { node: node.clone() });
        let no_link = Err(SyncError::ListLinkTimeout {
            node: node.clone(),
            after: Duration::from_secs(10),
            retry_every: Some(Duration::from_secs(60)),
        });
        let mut said = 0;
        for outcome in [
            &no_link,
            &unanswered,
            &closed,
            &no_link,
            &unanswered,
            &closed,
        ] {
            schedule.started(NODE.to_string());
            said += usize::from(schedule.finished(outcome, now).is_some());
        }
        assert_eq!(
            said, 1,
            "one run of silence is one line, however each try ended"
        );

        schedule.started(NODE.to_string());
        assert!(
            schedule
                .finished(&link_failure("the relay hung up"), now)
                .is_some(),
            "a failure that is not silence is news"
        );
        schedule.started(NODE.to_string());
        assert!(
            schedule.finished(&closed, now).is_some(),
            "and silence after it is news again"
        );
    }

    #[test]
    fn a_node_that_brings_no_link_up_is_said_once_and_logged_once_per_node_per_hour() {
        crate::testing::install_log_collector();
        let node = "11a7e0ff".repeat(4);
        let no_link = Err(SyncError::ListLinkTimeout {
            node: short(&node).to_string(),
            after: Duration::from_secs(10),
            retry_every: Some(Duration::from_secs(60)),
        });
        let logged = || {
            crate::testing::info_snapshot()
                .iter()
                .filter(|line| {
                    line.starts_with(
                        "Propagation sync from 11a7e0ff failed: Mailbox server 11a7e0ff did not open a connection",
                    )
                })
                .count()
        };
        let start = Instant::now();
        let mut schedule = SyncSchedule::new(60, true);

        schedule.started(node.clone());
        assert_eq!(
            schedule.finished(&no_link, start).as_deref(),
            Some(
                "sync from 11a7e0ff failed: Mailbox server 11a7e0ff did not open a connection within 10 s; it may be restarting or out of reach. The automatic sync retries every 60 s, or run .mesh messaging sync again; .mesh config show shows when it is seen again"
            )
        );
        for minute in 1..60 {
            schedule.started(node.clone());
            assert_eq!(
                schedule.finished(&no_link, start + Duration::from_secs(60 * minute)),
                None,
                "only the first try that brought no link up is said"
            );
        }
        assert_eq!(logged(), 1, "logged once within the hour");
        schedule.started(node.clone());
        schedule.finished(&no_link, start + SILENCE_LOG_PERIOD);
        assert_eq!(logged(), 2, "an hour on, it is logged again");
    }

    #[test]
    fn sync_schedule_is_silent_about_a_fetch_running_elsewhere_or_a_stopped_node() {
        let now = Instant::now();
        for err in [
            SyncError::AlreadyRunning,
            SyncError::HeldByOtherProcess {
                path: std::path::PathBuf::from("/x/propagation.json"),
                pid: Some(7),
            },
            SyncError::Cancelled,
            SyncError::Link(RequestError::NotRunning),
            SyncError::Link(RequestError::Shutdown),
        ] {
            let mut schedule = SyncSchedule::new(300, true);
            schedule.started(NODE.to_string());
            assert_eq!(schedule.finished(&Err(err.clone()), now), None, "{err:?}");
            assert_eq!(
                schedule.due_at(),
                Some(now + Duration::from_secs(300)),
                "{err:?}"
            );
            assert!(schedule.accepts_request(), "{err:?}");
        }
    }
}
