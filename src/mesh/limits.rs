//! Per-peer ceilings on what this node accepts and spends: how many messages an identity
//! may send an hour, how many envoy runs it may have queued or running at once, and how
//! many tokens or dollars its runs may burn an hour. Windows are fixed hours per identity,
//! kept in memory only, so a restart opens a fresh window. A refusal carries a typed
//! reason back to the peer; the REPL sees the first refusal per identity, per reason, per
//! window, and a folded count of the rest the next time that peer is heard from after
//! the window rolls over. The peer's own reply budget on the store-and-forward path is
//! counted apart from the REPL fold, so a refused reply cannot spend an ask's reply, and
//! is kept per refusal window: the hour, and a fixed day beside it.

use crate::config::mesh_config::MeshConfig;

use parking_lot::Mutex;
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub(crate) const PEER_WINDOW: Duration = Duration::from_secs(60 * 60);
pub(crate) const PEER_DAY_WINDOW: Duration = Duration::from_secs(24 * 60 * 60);
/// The window the per-identity steer bound counts over, in seconds, for notice text.
pub(crate) const STEER_WINDOW_SECS: u64 = PEER_WINDOW.as_secs();
/// Identities the limiter keeps windows for. Only trusted identities get this far, so the
/// cap is a backstop against a trust list of thousands, not against an attacker minting
/// identities. An evicted identity returns with a fresh window.
pub(crate) const PEER_LIMITS_MAX_IDENTITIES: usize = 256;
/// How long a refused peer is told to wait when the reason is capacity, not the window:
/// the envoy's run ceiling.
pub(crate) const PEER_RETRY_AFTER_CAPACITY: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct PeerLimitConfig {
    /// 0 = unlimited.
    pub messages_per_hour: u32,
    /// 0 = unlimited.
    pub concurrency: u32,
    /// 0 = unlimited.
    pub tokens_per_hour: u64,
    /// 0.0 = no cost ceiling.
    pub cost_usd_per_hour: f64,
}

impl From<&MeshConfig> for PeerLimitConfig {
    fn from(mesh: &MeshConfig) -> Self {
        Self {
            messages_per_hour: mesh.peer_max_messages_per_hour,
            concurrency: mesh.peer_max_concurrent,
            tokens_per_hour: mesh.peer_max_tokens_per_hour,
            cost_usd_per_hour: mesh.peer_max_cost_usd_per_hour,
        }
    }
}

impl Default for PeerLimitConfig {
    fn default() -> Self {
        Self::from(&MeshConfig::default())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum RefusalReason {
    RateLimited,
    EnvoyBusy,
    /// The job was queued when the envoy stopped; the inbox keeps it.
    EnvoyStopping,
    PeerConcurrency,
    TokenCeiling,
    CostCeiling,
    /// The job carries `in_reply_to`, so answering it would answer a reply. Never sent
    /// to the peer: a reply to a reply is exactly what the guard exists to stop.
    LoopGuard,
    WorkQueueFull,
    NoProfile,
    InvalidParams,
}

impl RefusalReason {
    pub(crate) const ALL: [RefusalReason; 10] = [
        RefusalReason::RateLimited,
        RefusalReason::EnvoyBusy,
        RefusalReason::EnvoyStopping,
        RefusalReason::PeerConcurrency,
        RefusalReason::TokenCeiling,
        RefusalReason::CostCeiling,
        RefusalReason::LoopGuard,
        RefusalReason::WorkQueueFull,
        RefusalReason::NoProfile,
        RefusalReason::InvalidParams,
    ];

    /// Wire and log spelling.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            RefusalReason::RateLimited => "rate_limited",
            RefusalReason::EnvoyBusy => "envoy_busy",
            RefusalReason::EnvoyStopping => "envoy_stopping",
            RefusalReason::PeerConcurrency => "peer_concurrency",
            RefusalReason::TokenCeiling => "token_ceiling",
            RefusalReason::CostCeiling => "cost_ceiling",
            RefusalReason::LoopGuard => "loop_guard",
            RefusalReason::WorkQueueFull => "work_queue_full",
            RefusalReason::NoProfile => "no_profile",
            RefusalReason::InvalidParams => "invalid_params",
        }
    }

    /// One sentence for the peer, naming no identifiers. The window changes only the
    /// token and cost ceilings' text.
    pub(crate) fn peer_text(self, window: RefusalWindow) -> &'static str {
        match (self, window) {
            (RefusalReason::RateLimited, _) => {
                "This session has taken as many messages from you as it accepts in an hour; try again when the hour is up."
            }
            (RefusalReason::EnvoyBusy, _) => {
                "This session's envoy is busy; try again in a couple of minutes."
            }
            (RefusalReason::EnvoyStopping, _) => "No answer: this session is shutting down.",
            (RefusalReason::PeerConcurrency, _) => {
                "This session is not taking another message from you until the current one finishes."
            }
            (RefusalReason::TokenCeiling, RefusalWindow::Hour) => {
                "This session has spent as many model tokens on you as it allows in an hour; try again when the hour is up."
            }
            (RefusalReason::TokenCeiling, RefusalWindow::Day) => {
                "This session has spent as many model tokens on you as it allows in the last 24 hours; try again when the day is up."
            }
            (RefusalReason::CostCeiling, RefusalWindow::Hour) => {
                "This session has spent as much on you as it allows in an hour; try again when the hour is up."
            }
            (RefusalReason::CostCeiling, RefusalWindow::Day) => {
                "This session has spent as much on you as it allows in the last 24 hours; try again when the day is up."
            }
            (RefusalReason::LoopGuard, _) => "This session does not answer replies.",
            (RefusalReason::WorkQueueFull, _) => {
                "This session's work queue is full; try again later."
            }
            (RefusalReason::NoProfile, _) => "This session does not offer you that profile.",
            (RefusalReason::InvalidParams, _) => {
                "This session cannot run that task: its parameters or expiry are not valid for the profile."
            }
        }
    }

    fn slot(self) -> usize {
        self as usize
    }
}

/// The span a refusal counts against. Not on the wire; it picks the peer text and keeps
/// the store-and-forward reply claim apart per span.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub(crate) enum RefusalWindow {
    #[default]
    Hour,
    Day,
}

impl RefusalWindow {
    pub(crate) const ALL: [RefusalWindow; 2] = [RefusalWindow::Hour, RefusalWindow::Day];

    fn slot(self) -> usize {
        self as usize
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PeerRefusal {
    pub reason: RefusalReason,
    pub retry_after: Duration,
    pub window: RefusalWindow,
}

impl PeerRefusal {
    /// A refusal whose remedy is waiting out a run, not a window.
    pub(crate) fn capacity(reason: RefusalReason) -> Self {
        Self {
            reason,
            retry_after: PEER_RETRY_AFTER_CAPACITY,
            window: RefusalWindow::Hour,
        }
    }

    pub(crate) fn retry_after_secs(&self) -> u64 {
        let whole = self.retry_after.as_secs();
        let secs = whole + u64::from(self.retry_after.subsec_nanos() > 0);
        secs.max(1)
    }

    /// The correlated reply's `fields`.
    pub(crate) fn fields(&self) -> serde_json::Value {
        json!({
            "refusal": self.reason.as_str(),
            "retry_after_secs": self.retry_after_secs(),
        })
    }
}

/// What the caller prints about a refusal. `surface` is true for the first refusal of a
/// reason from an identity in the current window; later ones fold, counted but not
/// printed. `reports` carries the folded counts of windows that have since rolled over,
/// each handed out exactly once.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct FoldNotice {
    pub surface: bool,
    pub reports: Vec<(RefusalReason, u32)>,
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct WindowView {
    pub messages: u32,
    pub tokens: u64,
    pub cost_usd: f64,
    pub in_flight: u32,
    pub steers: u32,
}

struct IdentityWindow {
    last_seen: Instant,
    started: Instant,
    day_started: Instant,
    messages: u32,
    tokens: u64,
    cost_usd: f64,
    in_flight: u32,
    steers: u32,
    surfaced: [bool; RefusalReason::ALL.len()],
    folded: [u32; RefusalReason::ALL.len()],
    told: [[bool; RefusalReason::ALL.len()]; RefusalWindow::ALL.len()],
    pending: Vec<(RefusalReason, u32)>,
}

impl IdentityWindow {
    fn new(now: Instant) -> Self {
        Self {
            last_seen: now,
            started: now,
            day_started: now,
            messages: 0,
            tokens: 0,
            cost_usd: 0.0,
            in_flight: 0,
            steers: 0,
            surfaced: [false; RefusalReason::ALL.len()],
            folded: [0; RefusalReason::ALL.len()],
            told: [[false; RefusalReason::ALL.len()]; RefusalWindow::ALL.len()],
            pending: Vec::new(),
        }
    }

    /// `in_flight` is not windowed and survives a roll.
    fn roll(&mut self, now: Instant) {
        let elapsed = now.saturating_duration_since(self.started);
        if elapsed < PEER_WINDOW {
            return;
        }
        let windows =
            u32::try_from(elapsed.as_nanos() / PEER_WINDOW.as_nanos()).unwrap_or(u32::MAX);
        self.started = self
            .started
            .checked_add(PEER_WINDOW.saturating_mul(windows))
            .unwrap_or(now);
        self.messages = 0;
        self.tokens = 0;
        self.cost_usd = 0.0;
        self.steers = 0;
        self.surfaced = [false; RefusalReason::ALL.len()];
        self.told[RefusalWindow::Hour.slot()] = [false; RefusalReason::ALL.len()];
        for reason in RefusalReason::ALL {
            let count = std::mem::take(&mut self.folded[reason.slot()]);
            if count > 0 {
                self.pending.push((reason, count));
            }
        }
    }

    fn roll_day(&mut self, now: Instant) {
        let elapsed = now.saturating_duration_since(self.day_started);
        if elapsed < PEER_DAY_WINDOW {
            return;
        }
        let days =
            u32::try_from(elapsed.as_nanos() / PEER_DAY_WINDOW.as_nanos()).unwrap_or(u32::MAX);
        self.day_started = self
            .day_started
            .checked_add(PEER_DAY_WINDOW.saturating_mul(days))
            .unwrap_or(now);
        self.told[RefusalWindow::Day.slot()] = [false; RefusalReason::ALL.len()];
    }

    fn remaining(&self, now: Instant) -> Duration {
        self.started
            .checked_add(PEER_WINDOW)
            .map_or(Duration::ZERO, |end| end.saturating_duration_since(now))
    }

    fn check_ceilings(&self, config: &PeerLimitConfig, now: Instant) -> Result<(), PeerRefusal> {
        if config.tokens_per_hour > 0 && self.tokens >= config.tokens_per_hour {
            return Err(PeerRefusal {
                reason: RefusalReason::TokenCeiling,
                retry_after: self.remaining(now),
                window: RefusalWindow::Hour,
            });
        }
        if config.cost_usd_per_hour > 0.0 && self.cost_usd >= config.cost_usd_per_hour {
            return Err(PeerRefusal {
                reason: RefusalReason::CostCeiling,
                retry_after: self.remaining(now),
                window: RefusalWindow::Hour,
            });
        }
        Ok(())
    }

    fn admissible(&self, config: &PeerLimitConfig, now: Instant) -> Result<(), PeerRefusal> {
        if config.concurrency > 0 && self.in_flight >= config.concurrency {
            return Err(PeerRefusal::capacity(RefusalReason::PeerConcurrency));
        }
        self.check_ceilings(config, now)
    }

    #[cfg(test)]
    fn view(&self) -> WindowView {
        WindowView {
            messages: self.messages,
            tokens: self.tokens,
            cost_usd: self.cost_usd,
            in_flight: self.in_flight,
            steers: self.steers,
        }
    }
}

#[derive(Default)]
struct LimitState {
    identities: HashMap<String, IdentityWindow>,
}

impl LimitState {
    /// At the cap the least recently seen identity with nothing in flight makes room;
    /// `None` when every identity is in flight, so the newcomer has no slot.
    fn entry(&mut self, identity: &str, now: Instant) -> Option<&mut IdentityWindow> {
        if !self.identities.contains_key(identity)
            && self.identities.len() >= PEER_LIMITS_MAX_IDENTITIES
        {
            let stalest = self
                .identities
                .iter()
                .filter(|(_, window)| window.in_flight == 0)
                .min_by_key(|(_, window)| window.last_seen)
                .map(|(key, _)| key.clone())?;
            self.identities.remove(&stalest);
        }
        let window = self
            .identities
            .entry(identity.to_string())
            .or_insert_with(|| IdentityWindow::new(now));
        window.roll(now);
        window.roll_day(now);
        window.last_seen = now;
        Some(window)
    }
}

pub(crate) struct PeerLimits {
    config: Mutex<PeerLimitConfig>,
    state: Mutex<LimitState>,
    on_release: Mutex<Option<ReleaseHook>>,
}

/// Told the sending identity each time one of its runs gives its place back, after
/// the window is updated and its lock released, so the hook may look at the limits.
/// It runs wherever the reservation is dropped, which can be a fetch task or a caller
/// holding its own locks, so it must not block or take locks and should hand any real
/// work off.
pub(crate) type ReleaseHook = Arc<dyn Fn(&str) + Send + Sync>;

/// One envoy run's place in its sender's concurrency count, given back when dropped, so
/// every way a job ends releases it exactly once.
pub(crate) struct Reservation {
    limits: Arc<PeerLimits>,
    identity: String,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.limits.release(&self.identity);
    }
}

impl Default for PeerLimits {
    fn default() -> Self {
        Self::new(PeerLimitConfig::default())
    }
}

impl PeerLimits {
    pub(crate) fn new(config: PeerLimitConfig) -> Self {
        Self {
            config: Mutex::new(config),
            state: Mutex::new(LimitState::default()),
            on_release: Mutex::new(None),
        }
    }

    /// Installs who hears that a run gave its place back, replacing any earlier hook.
    pub(crate) fn set_release_hook(&self, hook: ReleaseHook) {
        *self.on_release.lock() = Some(hook);
    }

    /// `None` while `identity` has no window; otherwise whether a run would fit under
    /// its concurrency cap right now. Files no window and counts nothing.
    pub(crate) fn concurrency_room(&self, identity: &str) -> Option<bool> {
        let config = self.config();
        let state = self.state.lock();
        let window = state.identities.get(identity)?;
        Some(config.concurrency == 0 || window.in_flight < config.concurrency)
    }

    pub(crate) fn configure(&self, config: PeerLimitConfig) {
        *self.config.lock() = config;
    }

    pub(crate) fn config(&self) -> PeerLimitConfig {
        *self.config.lock()
    }

    pub(crate) fn admit_message(&self, identity: &str, now: Instant) -> Result<(), PeerRefusal> {
        let config = self.config();
        let mut state = self.state.lock();
        let Some(window) = state.entry(identity, now) else {
            return Err(PeerRefusal::capacity(RefusalReason::PeerConcurrency));
        };
        if config.messages_per_hour > 0 && window.messages >= config.messages_per_hour {
            return Err(PeerRefusal {
                reason: RefusalReason::RateLimited,
                retry_after: window.remaining(now),
                window: RefusalWindow::Hour,
            });
        }
        window.messages = window.messages.saturating_add(1);
        Ok(())
    }

    /// The slot is taken under the same lock as the checks, so two jobs arriving together
    /// cannot both pass; a refusal reserves nothing.
    pub(crate) fn try_reserve(
        self: &Arc<Self>,
        identity: &str,
        now: Instant,
    ) -> Result<Reservation, PeerRefusal> {
        let config = self.config();
        let mut state = self.state.lock();
        let Some(window) = state.entry(identity, now) else {
            return Err(PeerRefusal::capacity(RefusalReason::PeerConcurrency));
        };
        window.admissible(&config, now)?;
        window.in_flight = window.in_flight.saturating_add(1);
        Ok(Reservation {
            limits: Arc::clone(self),
            identity: identity.to_string(),
        })
    }

    /// `try_reserve` for a run that already holds a reservation: the ceilings alone,
    /// since its own slot would otherwise count against it.
    pub(crate) fn admit_reserved(&self, identity: &str, now: Instant) -> Result<(), PeerRefusal> {
        let config = self.config();
        let mut state = self.state.lock();
        let Some(window) = state.entry(identity, now) else {
            return Err(PeerRefusal::capacity(RefusalReason::PeerConcurrency));
        };
        window.check_ceilings(&config, now)
    }

    /// Whether `try_reserve` would admit a run right now. Reserves no run and counts no
    /// message, but files the identity's window like any other look. A link can ask before
    /// it acknowledges, and the answer holds only until something else moves.
    pub(crate) fn check_run_admissible(
        &self,
        identity: &str,
        now: Instant,
    ) -> Result<(), PeerRefusal> {
        let config = self.config();
        let mut state = self.state.lock();
        let Some(window) = state.entry(identity, now) else {
            return Err(PeerRefusal::capacity(RefusalReason::PeerConcurrency));
        };
        window.admissible(&config, now)
    }

    fn release(&self, identity: &str) {
        {
            let mut state = self.state.lock();
            if let Some(window) = state.identities.get_mut(identity) {
                window.in_flight = window.in_flight.saturating_sub(1);
            }
        }
        let hook = self.on_release.lock().clone();
        if let Some(hook) = hook {
            hook(identity);
        }
    }

    /// A debit may push the window past a ceiling; nothing is refused here, the next
    /// `try_reserve` is.
    pub(crate) fn debit(&self, identity: &str, tokens: u64, cost_usd: Option<f64>, now: Instant) {
        if let Some(window) = self.state.lock().entry(identity, now) {
            window.tokens = window.tokens.saturating_add(tokens.max(1));
            if let Some(cost) = cost_usd.filter(|cost| cost.is_finite() && *cost > 0.0) {
                window.cost_usd += cost;
            }
        }
    }

    /// Records a refusal for folding; see [`FoldNotice`]. An identity with no slot is
    /// always surfaced, since nothing can fold it.
    pub(crate) fn note_refusal(
        &self,
        identity: &str,
        reason: RefusalReason,
        now: Instant,
    ) -> FoldNotice {
        let mut state = self.state.lock();
        let Some(window) = state.entry(identity, now) else {
            return FoldNotice {
                surface: true,
                reports: Vec::new(),
            };
        };
        let reports = std::mem::take(&mut window.pending);
        let slot = reason.slot();
        let surface = !window.surfaced[slot];
        if surface {
            window.surfaced[slot] = true;
        } else {
            window.folded[slot] = window.folded[slot].saturating_add(1);
        }
        FoldNotice { surface, reports }
    }

    /// Takes the one typed reply the store-and-forward path owes `identity` for
    /// `reason` in the current `window`: true exactly once per identity, per reason, per
    /// window, where the hour and the day are claimed independently, whatever
    /// `note_refusal` has surfaced or folded. An identity with no slot is always told,
    /// since nothing can remember that it was.
    pub(crate) fn claim_peer_reply(
        &self,
        identity: &str,
        reason: RefusalReason,
        window: RefusalWindow,
        now: Instant,
    ) -> bool {
        let mut state = self.state.lock();
        let Some(entry) = state.entry(identity, now) else {
            return true;
        };
        let told = &mut entry.told[window.slot()][reason.slot()];
        let claimed = !*told;
        *told = true;
        claimed
    }

    /// Takes one of the `max` steers `identity` may make this window: true when the
    /// steer fits. A `max` of 0 is unlimited and never refused. An identity with no
    /// slot is refused, since nothing could count its steers, and an evicted identity
    /// comes back with a fresh count, as the other counters do.
    pub(crate) fn claim_steer(&self, identity: &str, max: u32, now: Instant) -> bool {
        if max == 0 {
            return true;
        }
        let mut state = self.state.lock();
        let Some(window) = state.entry(identity, now) else {
            return false;
        };
        if window.steers >= max {
            return false;
        }
        window.steers = window.steers.saturating_add(1);
        true
    }

    /// Drains the pending rollover reports without recording anything, for the caller to
    /// print when an identity's message is admitted after a refused window.
    pub(crate) fn take_fold_reports(
        &self,
        identity: &str,
        now: Instant,
    ) -> Vec<(RefusalReason, u32)> {
        self.state
            .lock()
            .entry(identity, now)
            .map(|window| std::mem::take(&mut window.pending))
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub(crate) fn window_of(&self, identity: &str, now: Instant) -> Option<WindowView> {
        let mut state = self.state.lock();
        let window = state.identities.get_mut(identity)?;
        window.roll(now);
        window.roll_day(now);
        Some(window.view())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> Instant {
        Instant::now()
    }

    fn limits(config: PeerLimitConfig) -> Arc<PeerLimits> {
        Arc::new(PeerLimits::new(config))
    }

    fn default_limits() -> Arc<PeerLimits> {
        limits(PeerLimitConfig::default())
    }

    fn refusal_of<T>(result: Result<T, PeerRefusal>) -> PeerRefusal {
        result.err().expect("expected a refusal")
    }

    fn reason_of<T>(result: Result<T, PeerRefusal>) -> RefusalReason {
        refusal_of(result).reason
    }

    #[test]
    fn config_maps_the_four_mesh_knobs_and_defaults_match() {
        let mesh = MeshConfig {
            peer_max_messages_per_hour: 7,
            peer_max_concurrent: 3,
            peer_max_tokens_per_hour: 4_000,
            peer_max_cost_usd_per_hour: 2.5,
            ..Default::default()
        };
        assert_eq!(
            PeerLimitConfig::from(&mesh),
            PeerLimitConfig {
                messages_per_hour: 7,
                concurrency: 3,
                tokens_per_hour: 4_000,
                cost_usd_per_hour: 2.5,
            }
        );
        assert_eq!(
            PeerLimitConfig::default(),
            PeerLimitConfig {
                messages_per_hour: 60,
                concurrency: 1,
                tokens_per_hour: 100_000,
                cost_usd_per_hour: 0.0,
            }
        );
        assert_eq!(PeerLimits::default().config(), PeerLimitConfig::default());
    }

    #[test]
    fn configure_replaces_the_config() {
        let limits = default_limits();
        let tight = PeerLimitConfig {
            messages_per_hour: 1,
            ..PeerLimitConfig::default()
        };
        limits.configure(tight);
        assert_eq!(limits.config(), tight);
        let start = now();
        assert!(limits.admit_message("a", start).is_ok());
        assert_eq!(
            reason_of(limits.admit_message("a", start)),
            RefusalReason::RateLimited
        );
    }

    #[test]
    fn capacity_retry_after_is_the_envoy_run_ceiling() {
        assert_eq!(
            PEER_RETRY_AFTER_CAPACITY.as_secs(),
            crate::config::mesh_envoy::ENVOY_RUN_TIMEOUT_SECS
        );
    }

    #[test]
    fn refusal_reasons_spell_and_speak_distinctly() {
        let spellings: Vec<&str> = RefusalReason::ALL.iter().map(|r| r.as_str()).collect();
        assert_eq!(
            spellings,
            [
                "rate_limited",
                "envoy_busy",
                "envoy_stopping",
                "peer_concurrency",
                "token_ceiling",
                "cost_ceiling",
                "loop_guard",
                "work_queue_full",
                "no_profile",
                "invalid_params",
            ]
        );
        let unique: std::collections::HashSet<&str> = spellings.iter().copied().collect();
        assert_eq!(unique.len(), spellings.len(), "{spellings:?}");
        assert!(
            RefusalReason::ALL
                .iter()
                .enumerate()
                .all(|(i, r)| r.slot() == i)
        );
        for reason in RefusalReason::ALL {
            for window in RefusalWindow::ALL {
                let text = reason.peer_text(window);
                assert!(text.ends_with('.'), "{text}");
                assert!(text.is_ascii(), "{text}");
            }
        }
        assert_eq!(
            RefusalReason::PeerConcurrency.peer_text(RefusalWindow::Hour),
            "This session is not taking another message from you until the current one finishes."
        );
    }

    #[test]
    fn the_hourly_texts_of_the_original_reasons_are_pinned() {
        let pinned = [
            (
                RefusalReason::RateLimited,
                "This session has taken as many messages from you as it accepts in an hour; try again when the hour is up.",
            ),
            (
                RefusalReason::EnvoyBusy,
                "This session's envoy is busy; try again in a couple of minutes.",
            ),
            (
                RefusalReason::EnvoyStopping,
                "No answer: this session is shutting down.",
            ),
            (
                RefusalReason::PeerConcurrency,
                "This session is not taking another message from you until the current one finishes.",
            ),
            (
                RefusalReason::TokenCeiling,
                "This session has spent as many model tokens on you as it allows in an hour; try again when the hour is up.",
            ),
            (
                RefusalReason::CostCeiling,
                "This session has spent as much on you as it allows in an hour; try again when the hour is up.",
            ),
            (
                RefusalReason::LoopGuard,
                "This session does not answer replies.",
            ),
        ];
        for (reason, text) in pinned {
            assert_eq!(reason.peer_text(RefusalWindow::Hour), text, "{reason:?}");
        }
    }

    #[test]
    fn the_spending_ceilings_speak_of_the_last_24_hours_under_the_day_window() {
        for reason in [RefusalReason::TokenCeiling, RefusalReason::CostCeiling] {
            let day = reason.peer_text(RefusalWindow::Day);
            assert!(day.contains("in the last 24 hours"), "{day}");
            assert!(!day.contains("an hour"), "{day}");
            assert!(!day.contains("the hour"), "{day}");
            assert_ne!(day, reason.peer_text(RefusalWindow::Hour), "{reason:?}");
        }
    }

    #[test]
    fn every_refusal_built_here_counts_against_the_hour() {
        assert_eq!(RefusalWindow::default(), RefusalWindow::Hour);
        for reason in RefusalReason::ALL {
            assert_eq!(PeerRefusal::capacity(reason).window, RefusalWindow::Hour);
        }

        let limits = limits(PeerLimitConfig {
            messages_per_hour: 1,
            concurrency: 0,
            tokens_per_hour: 10,
            cost_usd_per_hour: 1.0,
        });
        let start = now();
        limits.admit_message("a", start).unwrap();
        let rate = refusal_of(limits.admit_message("a", start));
        assert_eq!(rate.reason, RefusalReason::RateLimited);
        assert_eq!(rate.window, RefusalWindow::Hour);

        limits.debit("a", 10, None, start);
        let tokens = refusal_of(limits.try_reserve("a", start));
        assert_eq!(tokens.reason, RefusalReason::TokenCeiling);
        assert_eq!(tokens.window, RefusalWindow::Hour);

        limits.debit("b", 1, Some(1.0), start);
        let cost = refusal_of(limits.try_reserve("b", start));
        assert_eq!(cost.reason, RefusalReason::CostCeiling);
        assert_eq!(cost.window, RefusalWindow::Hour);
    }

    #[test]
    fn refusal_fields_carry_the_reason_and_a_ceiled_retry_after() {
        let refusal = PeerRefusal {
            reason: RefusalReason::TokenCeiling,
            retry_after: Duration::from_millis(1_500),
            window: RefusalWindow::Hour,
        };
        assert_eq!(
            refusal.fields().to_string(),
            r#"{"refusal":"token_ceiling","retry_after_secs":2}"#
        );
        let instant = PeerRefusal {
            reason: RefusalReason::RateLimited,
            retry_after: Duration::ZERO,
            window: RefusalWindow::Hour,
        };
        assert_eq!(
            instant.fields().to_string(),
            r#"{"refusal":"rate_limited","retry_after_secs":1}"#
        );
        let exact = PeerRefusal {
            reason: RefusalReason::PeerConcurrency,
            retry_after: PEER_RETRY_AFTER_CAPACITY,
            window: RefusalWindow::Hour,
        };
        assert_eq!(exact.fields()["retry_after_secs"], 120);
    }

    #[test]
    fn admit_message_refuses_the_sixty_first_in_an_hour_and_resets_after_rollover() {
        let limits = default_limits();
        let start = now();
        for n in 0..60 {
            let at = start + Duration::from_secs(n);
            assert!(limits.admit_message("a", at).is_ok(), "message {n}");
        }
        let at = start + Duration::from_secs(90);
        let refusal = limits.admit_message("a", at).unwrap_err();
        assert_eq!(refusal.reason, RefusalReason::RateLimited);
        assert_eq!(refusal.retry_after, PEER_WINDOW - Duration::from_secs(90));
        assert_eq!(limits.window_of("a", at).unwrap().messages, 60);

        let rolled = start + PEER_WINDOW;
        assert!(limits.admit_message("a", rolled).is_ok());
        assert_eq!(limits.window_of("a", rolled).unwrap().messages, 1);
    }

    #[test]
    fn admit_message_keeps_identities_apart() {
        let limits = limits(PeerLimitConfig {
            messages_per_hour: 1,
            ..PeerLimitConfig::default()
        });
        let start = now();
        assert!(limits.admit_message("a", start).is_ok());
        assert!(limits.admit_message("b", start).is_ok());
        assert_eq!(
            reason_of(limits.admit_message("a", start)),
            RefusalReason::RateLimited
        );
    }

    #[test]
    fn rollover_skips_whole_windows_and_keeps_the_grid() {
        let limits = default_limits();
        let start = now();
        assert!(limits.admit_message("a", start).is_ok());
        let late = start + PEER_WINDOW * 3 + Duration::from_secs(10);
        assert!(limits.admit_message("a", late).is_ok());
        limits.configure(PeerLimitConfig {
            messages_per_hour: 1,
            ..PeerLimitConfig::default()
        });
        let refusal = limits.admit_message("a", late).unwrap_err();
        assert_eq!(refusal.retry_after, PEER_WINDOW - Duration::from_secs(10));
    }

    /// The hook hears the identity once per release, after the window counts the place
    /// as free, and may read the limits itself: the state lock is no longer held.
    #[test]
    fn the_release_hook_runs_after_the_place_is_given_back_and_the_lock_released() {
        let limits = default_limits();
        let heard: Arc<Mutex<Vec<String>>> = Arc::default();
        limits.set_release_hook({
            let limits = Arc::downgrade(&limits);
            let heard = Arc::clone(&heard);
            Arc::new(move |identity: &str| {
                let room = limits
                    .upgrade()
                    .and_then(|limits| limits.concurrency_room(identity));
                heard.lock().push(format!("{identity} {room:?}"));
            })
        });
        assert_eq!(limits.concurrency_room("a"), None, "no window yet");
        let first = limits.try_reserve("a", now()).unwrap();
        assert_eq!(limits.concurrency_room("a"), Some(false));
        assert!(heard.lock().is_empty());
        drop(first);
        assert_eq!(*heard.lock(), ["a Some(true)"]);
        assert_eq!(
            limits.concurrency_room("unknown"),
            None,
            "a look files no window"
        );
        assert!(limits.window_of("unknown", now()).is_none());
    }

    #[test]
    fn try_reserve_refuses_while_a_run_is_in_flight_and_admits_once_the_guard_drops() {
        let limits = default_limits();
        let start = now();
        let first = limits.try_reserve("a", start).unwrap();
        assert_eq!(limits.window_of("a", start).unwrap().in_flight, 1);
        let refusal = refusal_of(limits.try_reserve("a", start));
        assert_eq!(refusal.reason, RefusalReason::PeerConcurrency);
        assert_eq!(refusal.retry_after, PEER_RETRY_AFTER_CAPACITY);
        assert_eq!(
            limits.window_of("a", start).unwrap().in_flight,
            1,
            "a refusal reserves nothing"
        );
        let other = limits.try_reserve("b", start).unwrap();
        assert_eq!(limits.window_of("b", start).unwrap().in_flight, 1);

        drop(first);
        assert_eq!(limits.window_of("a", start).unwrap().in_flight, 0);
        let second = limits.try_reserve("a", start).unwrap();
        assert_eq!(limits.window_of("a", start).unwrap().in_flight, 1);
        drop(second);
        drop(other);
        assert_eq!(limits.window_of("a", start).unwrap().in_flight, 0);
        assert_eq!(limits.window_of("b", start).unwrap().in_flight, 0);
    }

    #[test]
    fn a_ceiling_refusal_reserves_nothing() {
        let limits = limits(PeerLimitConfig {
            tokens_per_hour: 10,
            ..PeerLimitConfig::default()
        });
        let start = now();
        limits.debit("a", 10, None, start);
        assert_eq!(
            reason_of(limits.try_reserve("a", start)),
            RefusalReason::TokenCeiling
        );
        assert_eq!(limits.window_of("a", start).unwrap().in_flight, 0);
    }

    /// The admissibility check answers what `try_reserve` would, in its order, and
    /// leaves the window exactly as it found it: asked twice it says yes twice.
    #[test]
    fn check_run_admissible_mirrors_try_reserve_without_reserving_or_counting() {
        let limits = limits(PeerLimitConfig {
            tokens_per_hour: 100,
            cost_usd_per_hour: 0.5,
            ..PeerLimitConfig::default()
        });
        let start = now();
        assert!(limits.check_run_admissible("a", start).is_ok());
        assert!(limits.check_run_admissible("a", start).is_ok());
        assert!(limits.check_run_admissible("b", start).is_ok());
        assert_eq!(
            limits.window_of("a", start).unwrap(),
            WindowView {
                messages: 0,
                tokens: 0,
                cost_usd: 0.0,
                in_flight: 0,
                steers: 0,
            }
        );

        let held = limits.try_reserve("a", start).unwrap();
        let busy = refusal_of(limits.check_run_admissible("a", start));
        assert_eq!(busy.reason, RefusalReason::PeerConcurrency);
        assert_eq!(busy.retry_after, PEER_RETRY_AFTER_CAPACITY);
        assert_eq!(limits.window_of("a", start).unwrap().in_flight, 1);
        drop(held);
        assert!(limits.check_run_admissible("a", start).is_ok());

        let at = start + Duration::from_secs(600);
        limits.debit("a", 100, None, at);
        let spent = refusal_of(limits.check_run_admissible("a", at));
        assert_eq!(spent.reason, RefusalReason::TokenCeiling);
        assert_eq!(spent.retry_after, PEER_WINDOW - Duration::from_secs(600));

        limits.debit("b", 1, Some(0.5), at);
        let costly = refusal_of(limits.check_run_admissible("b", at));
        assert_eq!(costly.reason, RefusalReason::CostCeiling);
        assert_eq!(costly.retry_after, PEER_WINDOW - Duration::from_secs(600));

        let rolled = start + PEER_WINDOW;
        assert!(limits.check_run_admissible("a", rolled).is_ok());
        assert!(limits.check_run_admissible("b", rolled).is_ok());
        assert_eq!(limits.window_of("a", rolled).unwrap().in_flight, 0);
    }

    /// The pre-ack look counts the sender's own runs against the configured concurrency:
    /// under a concurrency of two, one run in flight still admits, two refuse; another
    /// identity's runs never count. When the slot and a ceiling are both spent the slot
    /// is named first, as `try_reserve` would, and the ceiling shows once a run ends.
    #[test]
    fn check_run_admissible_counts_the_senders_runs_against_the_concurrency() {
        let limits = limits(PeerLimitConfig {
            concurrency: 2,
            tokens_per_hour: 100,
            ..PeerLimitConfig::default()
        });
        let start = now();

        let first = limits.try_reserve("a", start).unwrap();
        assert!(
            limits.check_run_admissible("a", start).is_ok(),
            "one run in flight under a concurrency of two admits"
        );
        let second = limits.try_reserve("a", start).unwrap();
        let at_cap = refusal_of(limits.check_run_admissible("a", start));
        assert_eq!(at_cap.reason, RefusalReason::PeerConcurrency);
        assert_eq!(at_cap.retry_after, PEER_RETRY_AFTER_CAPACITY);
        assert!(
            limits.check_run_admissible("b", start).is_ok(),
            "another identity's runs do not count against b"
        );
        assert_eq!(limits.window_of("a", start).unwrap().in_flight, 2);
        assert_eq!(
            limits.window_of("b", start).unwrap().in_flight,
            0,
            "asking reserves nothing for b"
        );

        // Both the slot and the token ceiling spent: the slot is named, and the answer
        // is the one `try_reserve` gives.
        let at = start + Duration::from_secs(60);
        limits.debit("a", 100, None, at);
        let both = refusal_of(limits.check_run_admissible("a", at));
        assert_eq!(both.reason, RefusalReason::PeerConcurrency);
        assert_eq!(
            reason_of(limits.try_reserve("a", at)),
            RefusalReason::PeerConcurrency
        );

        drop(second);
        let ceiling = refusal_of(limits.check_run_admissible("a", at));
        assert_eq!(ceiling.reason, RefusalReason::TokenCeiling);
        assert_eq!(ceiling.retry_after, PEER_WINDOW - Duration::from_secs(60));
        assert_eq!(
            reason_of(limits.try_reserve("a", at)),
            RefusalReason::TokenCeiling
        );
        drop(first);
        assert_eq!(limits.window_of("a", at).unwrap().in_flight, 0);
        assert!(
            limits.check_run_admissible("b", at).is_ok(),
            "b's window is untouched by a's spend"
        );
    }

    #[test]
    fn in_flight_survives_rollover() {
        let limits = default_limits();
        let start = now();
        let _held = limits.try_reserve("a", start).unwrap();
        let rolled = start + PEER_WINDOW;
        assert_eq!(
            reason_of(limits.try_reserve("a", rolled)),
            RefusalReason::PeerConcurrency
        );
        assert_eq!(limits.window_of("a", rolled).unwrap().in_flight, 1);
    }

    #[test]
    fn admit_reserved_skips_the_concurrency_check_but_not_the_ceilings() {
        let limits = limits(PeerLimitConfig {
            concurrency: 1,
            tokens_per_hour: 100,
            ..PeerLimitConfig::default()
        });
        let start = now();
        let _held = limits.try_reserve("a", start).unwrap();
        assert_eq!(
            reason_of(limits.try_reserve("a", start)),
            RefusalReason::PeerConcurrency
        );
        assert!(limits.admit_reserved("a", start).is_ok());
        limits.debit("a", 100, None, start);
        let refusal = limits.admit_reserved("a", start).unwrap_err();
        assert_eq!(refusal.reason, RefusalReason::TokenCeiling);
        assert_eq!(refusal.retry_after, PEER_WINDOW);
        assert_eq!(limits.window_of("a", start).unwrap().in_flight, 1);
    }

    #[test]
    fn try_reserve_refuses_past_the_token_ceiling_until_rollover() {
        let limits = limits(PeerLimitConfig {
            tokens_per_hour: 100,
            ..PeerLimitConfig::default()
        });
        let start = now();
        drop(limits.try_reserve("a", start).unwrap());
        limits.debit("a", 400, None, start);
        let at = start + Duration::from_secs(600);
        let refusal = refusal_of(limits.try_reserve("a", at));
        assert_eq!(refusal.reason, RefusalReason::TokenCeiling);
        assert_eq!(refusal.retry_after, PEER_WINDOW - Duration::from_secs(600));
        assert_eq!(limits.window_of("a", at).unwrap().tokens, 400);

        let rolled = start + PEER_WINDOW;
        assert!(limits.try_reserve("a", rolled).is_ok());
        assert_eq!(limits.window_of("a", rolled).unwrap().tokens, 0);
    }

    #[test]
    fn cost_ceiling_is_off_at_zero_and_ignores_unpriced_debits() {
        let start = now();
        let off = default_limits();
        off.debit("a", 1, Some(999.0), start);
        assert!(off.try_reserve("a", start).is_ok());

        let priced = limits(PeerLimitConfig {
            cost_usd_per_hour: 0.5,
            ..PeerLimitConfig::default()
        });
        priced.debit("a", 1, None, start);
        priced.debit("a", 1, None, start);
        assert!(priced.try_reserve("a", start).is_ok());
        priced.debit("a", 1, Some(0.25), start);
        assert!(priced.try_reserve("a", start).is_ok());
        priced.debit("a", 1, Some(0.25), start);
        let refusal = refusal_of(priced.try_reserve("a", start));
        assert_eq!(refusal.reason, RefusalReason::CostCeiling);
        assert_eq!(refusal.retry_after, PEER_WINDOW);
        assert_eq!(priced.window_of("a", start).unwrap().cost_usd, 0.5);

        let rolled = start + PEER_WINDOW;
        assert!(priced.try_reserve("a", rolled).is_ok());
        assert_eq!(priced.window_of("a", rolled).unwrap().cost_usd, 0.0);
    }

    #[test]
    fn concurrency_is_unlimited_at_zero_through_check_and_reserve() {
        let limits = limits(PeerLimitConfig {
            concurrency: 0,
            ..PeerLimitConfig::default()
        });
        let start = now();
        let mut held = Vec::new();
        for n in 0..8 {
            limits
                .check_run_admissible("a", start)
                .unwrap_or_else(|refusal| panic!("run {n}: {refusal:?}"));
            held.push(limits.try_reserve("a", start).unwrap());
            assert_eq!(limits.window_of("a", start).unwrap().in_flight, n + 1);
        }
        drop(held);
        assert_eq!(limits.window_of("a", start).unwrap().in_flight, 0);
    }

    #[test]
    fn messages_are_unlimited_at_zero_through_admit_message() {
        let limits = limits(PeerLimitConfig {
            messages_per_hour: 0,
            ..PeerLimitConfig::default()
        });
        let start = now();
        for n in 0..200 {
            let at = start + Duration::from_secs(n);
            limits
                .admit_message("a", at)
                .unwrap_or_else(|refusal| panic!("message {n}: {refusal:?}"));
        }
        assert_eq!(limits.window_of("a", start).unwrap().messages, 200);
    }

    #[test]
    fn tokens_are_unlimited_at_zero_through_check_and_reserve() {
        let limits = limits(PeerLimitConfig {
            tokens_per_hour: 0,
            ..PeerLimitConfig::default()
        });
        let start = now();
        limits.debit("a", 250_000, None, start);
        assert_eq!(limits.window_of("a", start).unwrap().tokens, 250_000);
        limits.check_run_admissible("a", start).unwrap();
        limits.admit_reserved("a", start).unwrap();
        let held = limits.try_reserve("a", start).unwrap();
        limits.debit("a", 250_000, None, start);
        limits.admit_reserved("a", start).unwrap();
        drop(held);
        assert!(limits.try_reserve("a", start).is_ok());
    }

    /// `0` lifts one budget alone. With the token budget lifted, the second message in an
    /// hour under `messages_per_hour: 1` is still rate limited; with the concurrency
    /// budget lifted, a spent token window still refuses the next run before the ack and
    /// at reservation; with the message budget lifted, a run in flight under
    /// `concurrency: 1` still refuses the next run. Each refusal keeps its reason.
    #[test]
    fn a_zero_budget_lifts_only_its_own_ceiling() {
        let start = now();

        let tokens_lifted = limits(PeerLimitConfig {
            tokens_per_hour: 0,
            messages_per_hour: 1,
            ..PeerLimitConfig::default()
        });
        tokens_lifted.admit_message("a", start).unwrap();
        let refusal = tokens_lifted.admit_message("a", start).unwrap_err();
        assert_eq!(refusal.reason, RefusalReason::RateLimited);
        assert_eq!(tokens_lifted.window_of("a", start).unwrap().messages, 1);

        let concurrency_lifted = limits(PeerLimitConfig {
            concurrency: 0,
            tokens_per_hour: 10,
            ..PeerLimitConfig::default()
        });
        concurrency_lifted.debit("a", 10, None, start);
        assert_eq!(
            concurrency_lifted
                .check_run_admissible("a", start)
                .unwrap_err()
                .reason,
            RefusalReason::TokenCeiling
        );
        assert_eq!(
            concurrency_lifted
                .try_reserve("a", start)
                .err()
                .expect("a spent token window refuses the reservation")
                .reason,
            RefusalReason::TokenCeiling
        );

        let messages_lifted = limits(PeerLimitConfig {
            messages_per_hour: 0,
            concurrency: 1,
            ..PeerLimitConfig::default()
        });
        let _held = messages_lifted.try_reserve("a", start).unwrap();
        assert_eq!(
            messages_lifted
                .check_run_admissible("a", start)
                .unwrap_err()
                .reason,
            RefusalReason::PeerConcurrency
        );
        messages_lifted.admit_message("a", start).unwrap();
    }

    /// With all three budgets lifted a flood of messages, reservations and tokens from
    /// one identity is admitted throughout, and the cost ceiling is the one budget that
    /// can still refuse it.
    #[test]
    fn all_three_budgets_lifted_admit_a_flood_and_only_a_cost_ceiling_refuses() {
        let start = now();
        let lifted = limits(PeerLimitConfig {
            messages_per_hour: 0,
            concurrency: 0,
            tokens_per_hour: 0,
            cost_usd_per_hour: 1.0,
        });
        let mut held = Vec::new();
        for n in 0..500u64 {
            let at = start + Duration::from_secs(n);
            lifted.admit_message("a", at).unwrap();
            lifted.check_run_admissible("a", at).unwrap();
            held.push(lifted.try_reserve("a", at).unwrap());
            lifted.debit("a", u64::MAX / 1000, None, at);
        }
        assert_eq!(lifted.window_of("a", start).unwrap().in_flight, 500);
        lifted.debit("a", 1, Some(1.0), start);
        let refusal = lifted.check_run_admissible("a", start).unwrap_err();
        assert_eq!(refusal.reason, RefusalReason::CostCeiling);
        drop(held);
        assert_eq!(lifted.window_of("a", start).unwrap().in_flight, 0);
    }

    #[test]
    fn debit_charges_at_least_one_token_and_only_a_positive_finite_cost() {
        let limits = default_limits();
        let start = now();
        limits.debit("a", 0, Some(0.0), start);
        limits.debit("a", 0, Some(-1.0), start);
        limits.debit("a", 0, Some(f64::NAN), start);
        limits.debit("a", 0, Some(f64::INFINITY), start);
        assert_eq!(
            limits.window_of("a", start),
            Some(WindowView {
                messages: 0,
                tokens: 4,
                cost_usd: 0.0,
                in_flight: 0,
                steers: 0,
            })
        );
        limits.debit("a", 5, Some(0.25), start);
        let window = limits.window_of("a", start).unwrap();
        assert_eq!((window.tokens, window.cost_usd), (9, 0.25));
    }

    #[test]
    fn concurrency_is_checked_before_either_ceiling() {
        let limits = limits(PeerLimitConfig {
            tokens_per_hour: 1,
            cost_usd_per_hour: 0.01,
            ..PeerLimitConfig::default()
        });
        let start = now();
        let held = limits.try_reserve("a", start).unwrap();
        limits.debit("a", 5, Some(1.0), start);
        assert_eq!(
            reason_of(limits.try_reserve("a", start)),
            RefusalReason::PeerConcurrency
        );
        drop(held);
        assert_eq!(
            reason_of(limits.try_reserve("a", start)),
            RefusalReason::TokenCeiling
        );
    }

    #[test]
    fn release_of_an_unknown_identity_creates_nothing() {
        let limits = default_limits();
        limits.release("ghost");
        assert_eq!(limits.window_of("ghost", now()), None);
    }

    #[test]
    fn note_refusal_surfaces_once_per_reason_per_identity_per_window() {
        let limits = default_limits();
        let start = now();
        let first = limits.note_refusal("a", RefusalReason::RateLimited, start);
        assert_eq!(
            first,
            FoldNotice {
                surface: true,
                reports: Vec::new()
            }
        );
        for n in 1..5 {
            let folded = limits.note_refusal(
                "a",
                RefusalReason::RateLimited,
                start + Duration::from_secs(n),
            );
            assert_eq!(folded, FoldNotice::default(), "refusal {n}");
        }
        assert!(
            limits
                .note_refusal("a", RefusalReason::TokenCeiling, start)
                .surface
        );
        assert!(
            !limits
                .note_refusal("a", RefusalReason::TokenCeiling, start)
                .surface
        );
        assert!(
            limits
                .note_refusal("b", RefusalReason::RateLimited, start)
                .surface
        );

        let rolled = start + PEER_WINDOW;
        let notice = limits.note_refusal("a", RefusalReason::RateLimited, rolled);
        assert!(notice.surface);
        assert_eq!(
            notice.reports,
            vec![
                (RefusalReason::RateLimited, 4),
                (RefusalReason::TokenCeiling, 1),
            ]
        );
        assert_eq!(
            limits.note_refusal("a", RefusalReason::RateLimited, rolled),
            FoldNotice::default()
        );
        assert!(limits.take_fold_reports("a", rolled).is_empty());
        assert!(limits.take_fold_reports("b", rolled).is_empty());
    }

    #[test]
    fn claim_peer_reply_is_true_once_per_identity_per_reason_per_window_apart_from_the_fold() {
        let limits = default_limits();
        let start = now();
        assert!(limits.claim_peer_reply(
            "a",
            RefusalReason::RateLimited,
            RefusalWindow::Hour,
            start
        ));
        for n in 1..4 {
            assert!(
                !limits.claim_peer_reply(
                    "a",
                    RefusalReason::RateLimited,
                    RefusalWindow::Hour,
                    start + Duration::from_secs(n)
                ),
                "claim {n}"
            );
        }
        assert!(limits.claim_peer_reply(
            "a",
            RefusalReason::TokenCeiling,
            RefusalWindow::Hour,
            start
        ));
        assert!(limits.claim_peer_reply(
            "b",
            RefusalReason::RateLimited,
            RefusalWindow::Hour,
            start
        ));

        assert!(
            limits
                .note_refusal("a", RefusalReason::EnvoyBusy, start)
                .surface
        );
        assert!(limits.claim_peer_reply("a", RefusalReason::EnvoyBusy, RefusalWindow::Hour, start));
        assert!(limits.claim_peer_reply("c", RefusalReason::EnvoyBusy, RefusalWindow::Hour, start));
        assert!(
            limits
                .note_refusal("c", RefusalReason::EnvoyBusy, start)
                .surface
        );

        let rolled = start + PEER_WINDOW;
        assert!(limits.claim_peer_reply(
            "a",
            RefusalReason::RateLimited,
            RefusalWindow::Hour,
            rolled
        ));
        assert!(!limits.claim_peer_reply(
            "a",
            RefusalReason::RateLimited,
            RefusalWindow::Hour,
            rolled
        ));
        assert_eq!(
            limits.note_refusal("a", RefusalReason::RateLimited, rolled),
            FoldNotice {
                surface: true,
                reports: Vec::new()
            },
            "claims neither surface nor fold"
        );
    }

    #[test]
    fn the_hour_and_day_reply_claims_are_independent_and_roll_on_their_own_windows() {
        let limits = default_limits();
        let start = now();
        let claim =
            |window, at| limits.claim_peer_reply("a", RefusalReason::TokenCeiling, window, at);
        assert!(claim(RefusalWindow::Hour, start));
        assert!(claim(RefusalWindow::Day, start));
        assert!(!claim(RefusalWindow::Hour, start));
        assert!(!claim(RefusalWindow::Day, start));

        let rolled = start + PEER_WINDOW;
        assert!(claim(RefusalWindow::Hour, rolled));
        assert!(!claim(RefusalWindow::Hour, rolled));
        assert!(!claim(RefusalWindow::Day, rolled));

        let next_day = start + PEER_DAY_WINDOW;
        assert!(claim(RefusalWindow::Day, next_day));
        assert!(!claim(RefusalWindow::Day, next_day));
    }

    #[test]
    fn take_fold_reports_drains_rollover_counts_exactly_once() {
        let limits = default_limits();
        let start = now();
        for _ in 0..3 {
            limits.note_refusal("a", RefusalReason::EnvoyBusy, start);
        }
        assert!(limits.take_fold_reports("a", start).is_empty());

        let rolled = start + PEER_WINDOW;
        assert_eq!(
            limits.take_fold_reports("a", rolled),
            vec![(RefusalReason::EnvoyBusy, 2)]
        );
        assert!(limits.take_fold_reports("a", rolled).is_empty());
        assert!(
            limits
                .note_refusal("a", RefusalReason::EnvoyBusy, rolled)
                .surface
        );
    }

    #[test]
    fn the_cap_evicts_the_least_recently_seen_idle_identity() {
        let limits = default_limits();
        let start = now();
        for n in 0..PEER_LIMITS_MAX_IDENTITIES {
            let at = start + Duration::from_secs(n as u64);
            assert!(limits.admit_message(&format!("id-{n}"), at).is_ok());
        }
        let at = start + Duration::from_secs(PEER_LIMITS_MAX_IDENTITIES as u64);
        assert!(limits.admit_message("newcomer", at).is_ok());
        assert_eq!(limits.window_of("id-0", at), None);
        assert!(limits.window_of("id-1", at).is_some());
        assert_eq!(limits.window_of("newcomer", at).unwrap().messages, 1);
    }

    #[test]
    fn the_cap_skips_identities_in_flight_and_refuses_when_all_are() {
        let limits = limits(PeerLimitConfig {
            concurrency: 2,
            ..PeerLimitConfig::default()
        });
        let start = now();
        let mut held: Vec<Reservation> = (0..PEER_LIMITS_MAX_IDENTITIES)
            .map(|n| {
                let at = start + Duration::from_secs(n as u64);
                limits.try_reserve(&format!("id-{n}"), at).unwrap()
            })
            .collect();
        let at = start + Duration::from_secs(PEER_LIMITS_MAX_IDENTITIES as u64);
        let refusal = limits.admit_message("newcomer", at).unwrap_err();
        assert_eq!(refusal.reason, RefusalReason::PeerConcurrency);
        assert_eq!(refusal.retry_after, PEER_RETRY_AFTER_CAPACITY);
        assert_eq!(
            reason_of(limits.try_reserve("newcomer", at)),
            RefusalReason::PeerConcurrency
        );
        assert_eq!(limits.window_of("newcomer", at), None);
        assert_eq!(
            limits.note_refusal("newcomer", RefusalReason::PeerConcurrency, at),
            FoldNotice {
                surface: true,
                reports: Vec::new()
            }
        );
        assert!(limits.take_fold_reports("newcomer", at).is_empty());

        drop(held.remove(7));
        assert!(limits.admit_message("newcomer", at).is_ok());
        assert_eq!(limits.window_of("id-7", at), None);
        assert!(limits.window_of("id-0", at).is_some());
    }

    #[test]
    fn a_slotless_newcomer_is_refused_on_every_message_and_never_grows_the_table() {
        let limits = default_limits();
        let start = now();
        let mut held: Vec<Reservation> = (0..PEER_LIMITS_MAX_IDENTITIES)
            .map(|n| limits.try_reserve(&format!("id-{n}"), start).unwrap())
            .collect();
        for n in 1..=3 {
            let at = start + Duration::from_secs(n);
            assert_eq!(
                reason_of(limits.admit_message("newcomer", at)),
                RefusalReason::PeerConcurrency,
                "message {n}"
            );
            assert_eq!(limits.window_of("newcomer", at), None, "message {n}");
            assert_eq!(
                limits.state.lock().identities.len(),
                PEER_LIMITS_MAX_IDENTITIES
            );
        }

        drop(held.pop());
        let at = start + Duration::from_secs(4);
        assert!(limits.admit_message("newcomer", at).is_ok());
        assert_eq!(limits.window_of("newcomer", at).unwrap().messages, 1);
        assert_eq!(
            limits.state.lock().identities.len(),
            PEER_LIMITS_MAX_IDENTITIES
        );
    }

    #[test]
    fn window_of_reports_the_current_window_only_for_known_identities() {
        let limits = default_limits();
        let start = now();
        assert_eq!(limits.window_of("a", start), None);
        assert!(limits.admit_message("a", start).is_ok());
        limits.debit("a", 10, Some(0.1), start);
        let _held = limits.try_reserve("a", start).unwrap();
        assert_eq!(
            limits.window_of("a", start),
            Some(WindowView {
                messages: 1,
                tokens: 10,
                cost_usd: 0.1,
                in_flight: 1,
                steers: 0,
            })
        );
        assert_eq!(
            limits.window_of("a", start + PEER_WINDOW),
            Some(WindowView {
                messages: 0,
                tokens: 0,
                cost_usd: 0.0,
                in_flight: 1,
                steers: 0,
            })
        );
    }

    #[test]
    fn steer_window_secs_is_the_peer_window_in_seconds() {
        assert_eq!(STEER_WINDOW_SECS, PEER_WINDOW.as_secs());
        assert_eq!(STEER_WINDOW_SECS, 3600);
    }

    #[test]
    fn claim_steer_takes_up_to_max_per_window_and_resets_on_rollover() {
        let limits = default_limits();
        let start = now();
        assert!(limits.claim_steer("a", 2, start));
        assert!(limits.claim_steer("a", 2, start + Duration::from_secs(1)));
        for n in 2..5 {
            assert!(
                !limits.claim_steer("a", 2, start + Duration::from_secs(n)),
                "claim {n}"
            );
        }
        assert_eq!(limits.window_of("a", start).unwrap().steers, 2);
        assert!(limits.claim_steer("b", 2, start));

        let rolled = start + PEER_WINDOW;
        assert_eq!(limits.window_of("a", rolled).unwrap().steers, 0);
        assert!(limits.claim_steer("a", 2, rolled));
        assert!(limits.claim_steer("a", 2, rolled));
        assert!(!limits.claim_steer("a", 2, rolled));
    }

    #[test]
    fn claim_steer_never_refuses_at_zero_and_files_no_window() {
        let limits = default_limits();
        let start = now();
        for n in 0..100 {
            assert!(limits.claim_steer("a", 0, start), "claim {n}");
        }
        assert_eq!(limits.window_of("a", start), None);

        let _held: Vec<Reservation> = (0..PEER_LIMITS_MAX_IDENTITIES)
            .map(|n| limits.try_reserve(&format!("id-{n}"), start).unwrap())
            .collect();
        assert!(limits.claim_steer("newcomer", 0, start));
    }

    #[test]
    fn claim_steer_refuses_a_slotless_newcomer_and_never_grows_the_table() {
        let limits = default_limits();
        let start = now();
        let mut held: Vec<Reservation> = (0..PEER_LIMITS_MAX_IDENTITIES)
            .map(|n| limits.try_reserve(&format!("id-{n}"), start).unwrap())
            .collect();
        for n in 1..=3 {
            let at = start + Duration::from_secs(n);
            assert!(!limits.claim_steer("newcomer", 5, at), "claim {n}");
            assert_eq!(limits.window_of("newcomer", at), None, "claim {n}");
            assert_eq!(
                limits.state.lock().identities.len(),
                PEER_LIMITS_MAX_IDENTITIES
            );
        }

        drop(held.pop());
        let at = start + Duration::from_secs(4);
        assert!(limits.claim_steer("newcomer", 5, at));
        assert_eq!(limits.window_of("newcomer", at).unwrap().steers, 1);
    }

    /// Steers count apart from the message, token and cost budgets and from the
    /// typed-reply claims: an identity that steered past its bound is admitted,
    /// refused and told exactly as one that never steered.
    #[test]
    fn claim_steer_leaves_the_message_and_token_budgets_and_reply_claims_alone() {
        let config = PeerLimitConfig {
            messages_per_hour: 3,
            ..PeerLimitConfig::default()
        };
        let steered = limits(config);
        let plain = limits(config);
        let start = now();
        for limits in [&steered, &plain] {
            assert!(limits.admit_message("a", start).is_ok());
            assert!(limits.admit_message("a", start).is_ok());
            limits.debit("a", 40, Some(0.2), start);
        }

        for n in 0..5 {
            assert_eq!(steered.claim_steer("a", 2, start), n < 2, "claim {n}");
        }
        assert_eq!(
            steered.window_of("a", start),
            Some(WindowView {
                messages: 2,
                tokens: 40,
                cost_usd: 0.2,
                in_flight: 0,
                steers: 2,
            })
        );

        for limits in [&steered, &plain] {
            assert!(limits.admit_message("a", start).is_ok());
            assert_eq!(
                reason_of(limits.admit_message("a", start)),
                RefusalReason::RateLimited
            );
            assert!(limits.claim_peer_reply(
                "a",
                RefusalReason::RateLimited,
                RefusalWindow::Hour,
                start
            ));
            assert!(!limits.claim_peer_reply(
                "a",
                RefusalReason::RateLimited,
                RefusalWindow::Hour,
                start
            ));
        }
        let view = steered.window_of("a", start).unwrap();
        assert_eq!(
            (view.messages, view.tokens, view.cost_usd, view.steers),
            (3, 40, 0.2, 2)
        );
        assert!(!steered.claim_steer("a", 2, start));
    }

    #[test]
    fn claim_steer_admits_while_every_budget_is_spent_and_leaves_the_refusals_alone() {
        let limits = limits(PeerLimitConfig {
            messages_per_hour: 2,
            tokens_per_hour: 50,
            cost_usd_per_hour: 0.5,
            ..PeerLimitConfig::default()
        });
        let start = now();
        assert!(limits.admit_message("a", start).is_ok());
        assert!(limits.admit_message("a", start).is_ok());
        limits.debit("a", 50, Some(0.5), start);
        assert_eq!(
            reason_of(limits.admit_message("a", start)),
            RefusalReason::RateLimited
        );
        assert_eq!(
            reason_of(limits.try_reserve("a", start)),
            RefusalReason::TokenCeiling
        );

        for n in 0..3 {
            assert!(limits.claim_steer("a", 3, start), "claim {n}");
        }
        assert!(!limits.claim_steer("a", 3, start));
        assert_eq!(
            limits.window_of("a", start),
            Some(WindowView {
                messages: 2,
                tokens: 50,
                cost_usd: 0.5,
                in_flight: 0,
                steers: 3,
            })
        );
        assert_eq!(
            reason_of(limits.admit_message("a", start)),
            RefusalReason::RateLimited
        );
        assert_eq!(
            reason_of(limits.try_reserve("a", start)),
            RefusalReason::TokenCeiling
        );
    }

    #[test]
    fn a_steer_exhausted_identity_keeps_its_message_budget_and_its_run() {
        let limits = limits(PeerLimitConfig {
            messages_per_hour: 3,
            ..PeerLimitConfig::default()
        });
        let start = now();
        assert!(limits.claim_steer("a", 2, start));
        assert!(limits.claim_steer("a", 2, start));
        assert!(!limits.claim_steer("a", 2, start));

        for n in 0..3 {
            assert!(limits.admit_message("a", start).is_ok(), "message {n}");
        }
        assert_eq!(
            reason_of(limits.admit_message("a", start)),
            RefusalReason::RateLimited
        );
        let _run = limits.try_reserve("a", start).unwrap();
        assert_eq!(
            limits.window_of("a", start),
            Some(WindowView {
                messages: 3,
                tokens: 0,
                cost_usd: 0.0,
                in_flight: 1,
                steers: 2,
            })
        );
    }
}
