//! Runs mesh work between REPL turns, while the editor sits in `read_line` and nothing
//! holds the session context. Human lines go out through the mesh slot's notifier; model
//! notes go into whatever notification queue the context holds at the moment of delivery.
//!
//! Ownership rule: the driver holds the shared lock, never clones of what is behind it.
//! `use_agent` and `exit_agent` replace the notification queue and the supervisor, so a
//! clone taken at start-up would deliver into a queue nobody drains. Every touch is a
//! `try_read`/`try_write` inside a synchronous block that ends before the next `.await`:
//! the blocking forms would park a tokio worker for the length of a turn, and a guard held
//! across a model call would stall the user's next line.
//!
//! The driver also runs the automatic propagation fetch: once when the node joins the
//! slot and then every `mesh.propagation_sync_interval_secs`, on its own task since a
//! fetch may wait minutes on the node. `stop` gives an in-flight fetch a grace period and
//! then aborts it. An abort that lands inside the fetch's body loop skips the
//! persist of its dedup store, so the node keeps holding those bodies and the next fetch
//! hands some of them to the sink again: the sink is at-least-once, and nothing is lost.
//!
//! With a steer watch installed, the driver also raises the editor's break flag when a
//! steer turn is ready, so the REPL can start it at an empty prompt. Nothing is filed
//! through the driver when a steer arrives, so the check runs on a poll tick rather than
//! on an event. The tick asks the slot only once the steer epoch moves or a turn ends,
//! and on every tick while a ready steer waits for the prompt to empty.

mod context_target;

use super::placeholder_edit::DraftView;
use crate::config::{AppState, CommandPrefix, RequestContext, claimable_steers};
use crate::mesh::idle::{
    Coalescer, IDLE_COALESCE_TICK, IDLE_QUEUE_CAPACITY, IdleNotify, IdleSink, NoticeMark,
    NoticeOrigin, RateLimiter, SyncSchedule,
};
use crate::mesh::notify::{
    MESH_NOTIFICATION_QUEUE_CAPACITY, Notification, Source, mesh_events_dropped,
};
use crate::mesh::steering::{SteerHandle, SteerRef};
use crate::mesh::{FetchReport, LoggingInboundSink, NodePurpose, SyncError, redact_hashes, short};
use crate::supervisor::notification::{NotificationQueue, SystemNotification};
use crate::turn::steer::{self, SteerLook};

use log::{debug, warn};
use parking_lot::{Mutex, RwLock};
use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;
use tokio::task::{JoinError, JoinHandle, JoinSet};
use tokio::time::sleep_until;
use tokio_util::sync::CancellationToken;

/// Backoff between lock attempts while a turn holds the context write-locked.
pub(crate) const IDLE_LOCK_RETRY_TICK: Duration = Duration::from_millis(50);
/// How long `stop` waits for a propagation fetch in flight before aborting it.
pub(crate) const IDLE_STOP_TIMEOUT: Duration = Duration::from_secs(5);
pub(crate) const IDLE_STEER_POLL_TICK: Duration = Duration::from_millis(500);
/// Model notes held back while a turn owns the context. One short of the queue's own
/// mesh cap so the held notes fit in an empty queue without evicting each other; the
/// drop summary that follows them is pushed outside the cap.
pub(crate) const IDLE_PENDING_NOTES_MAX: usize = MESH_NOTIFICATION_QUEUE_CAPACITY - 1;

/// Where the driver leaves model notes: the notification queue the session holds at the
/// moment of delivery, reached without waiting on a turn.
pub(crate) trait ModelNoteTarget: Send + Sync + 'static {
    /// Runs `deliver` against the current queue and command prefix, or does nothing
    /// while a turn holds the target.
    fn try_deliver(&self, deliver: &mut dyn FnMut(&NotificationQueue, CommandPrefix));
}

pub(crate) enum IdleEvent {
    Notify(IdleNotify, NoticeMark),
    /// The node joined the slot: fetch what a propagation node holds for it.
    SyncNow,
}

/// Producer side of the driver's queue. Never waits: a full or closed queue hands the
/// event back, and only a full one counts as overflow. A sync request the full queue
/// refuses is left as a flag the loop reads whenever it wakes, so it is not lost; one
/// that gets into the queue is delivered once, by the queue alone.
#[derive(Clone)]
pub(crate) struct IdleHandle {
    tx: mpsc::Sender<IdleEvent>,
    overflow: Arc<AtomicUsize>,
    sync_requested: Arc<AtomicBool>,
}

impl IdleHandle {
    fn new(tx: mpsc::Sender<IdleEvent>) -> Self {
        Self {
            tx,
            overflow: Arc::new(AtomicUsize::new(0)),
            sync_requested: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(crate) fn overflow(&self) -> usize {
        self.overflow.load(Ordering::Acquire)
    }
}

impl IdleSink for IdleHandle {
    fn push(&self, note: IdleNotify) -> Result<(), IdleNotify> {
        self.push_marked(note, NoticeMark::Plain)
    }

    fn push_marked(&self, note: IdleNotify, mark: NoticeMark) -> Result<(), IdleNotify> {
        self.tx
            .try_send(IdleEvent::Notify(note, mark))
            .map_err(|err| {
                if matches!(err, TrySendError::Full(_)) {
                    self.overflow.fetch_add(1, Ordering::AcqRel);
                }
                match err.into_inner() {
                    IdleEvent::Notify(note, _) => note,
                    IdleEvent::SyncNow => {
                        unreachable!("try_send hands back the event it was given")
                    }
                }
            })
    }

    fn request_sync(&self) {
        match self.tx.try_send(IdleEvent::SyncNow) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                self.sync_requested.store(true, Ordering::Release);
                debug!(
                    "Idle driver queue full; the propagation sync runs when the driver next wakes"
                );
            }
            Err(TrySendError::Closed(_)) => {
                debug!("Idle driver stopped; the propagation sync waits for the next install");
            }
        }
    }
}

/// Steers a typed draft held back from an autonomous turn, shared by the REPL, which
/// records and clears them, and the idle driver, which breaks for none of them while
/// the prompt still holds a draft.
#[derive(Clone, Default)]
pub(crate) struct DeferredSteers(Arc<Mutex<HashSet<SteerHandle>>>);

impl DeferredSteers {
    /// Holds back every steer that could open a turn now, until the owner's next turn.
    pub(crate) fn defer_claimable(&self, ctx: &RequestContext, now: SystemTime) {
        let handles = claimable_steers(ctx, now);
        self.0.lock().extend(handles);
    }

    pub(crate) fn clear(&self) {
        self.0.lock().clear();
    }

    /// Whether some steer of `candidates` that could open a turn now was not held back.
    /// A steer filed after the draft held the others back is one, and once the prompt
    /// is empty again nothing is held back.
    fn any_ready_undeferred(
        &self,
        ctx: &RequestContext,
        candidates: Vec<SteerRef>,
        draft: &DraftView,
    ) -> bool {
        if draft.is_empty() || self.0.lock().is_empty() {
            return ctx.app.mesh.steer_turn_ready(candidates);
        }
        let claimable = ctx.app.mesh.claimable_steers(candidates);
        let deferred = self.0.lock();
        claimable.iter().any(|handle| !deferred.contains(handle))
    }
}

/// The editor's break flag, raised while a steer turn is ready and no draft holds it
/// back. The REPL lowers nothing: reedline clears the flag when it breaks.
pub(crate) struct SteerWatch {
    ctx: Arc<RwLock<RequestContext>>,
    flag: Arc<AtomicBool>,
    deferred: DeferredSteers,
    draft: DraftView,
    steers: Arc<Mutex<steer::SteerWatch>>,
}

impl SteerWatch {
    pub(crate) fn new(
        ctx: Arc<RwLock<RequestContext>>,
        flag: Arc<AtomicBool>,
        deferred: DeferredSteers,
        draft: DraftView,
    ) -> Self {
        Self {
            ctx,
            flag,
            deferred,
            draft,
            steers: Arc::default(),
        }
    }

    /// The epoch gate the polls look through, for the REPL to end each turn on.
    pub(super) fn steers(&self) -> Arc<Mutex<steer::SteerWatch>> {
        Arc::clone(&self.steers)
    }

    /// Does nothing while a turn holds the context: the turn's own start hands steers
    /// over, and the next tick after it asks again. A steer a draft held back breaks on
    /// the first tick after the draft is cleared, with no line submitted. Claims
    /// nothing: the REPL claims at the break.
    pub(super) fn poll(&self) {
        if self.flag.load(Ordering::Acquire) {
            return;
        }
        let Some(ctx) = self.ctx.try_read() else {
            return;
        };
        // The draft gate lives in `any_ready_undeferred`, so a waiting steer is
        // looked at on every tick.
        let Some(SteerLook { candidates, ready }) =
            self.steers.lock().look(&ctx, true, SystemTime::now())
        else {
            return;
        };
        if ready
            && self
                .deferred
                .any_ready_undeferred(&ctx, candidates, &self.draft)
        {
            self.flag.store(true, Ordering::Release);
        }
    }
}

pub(crate) struct IdleDriver {
    handle: IdleHandle,
    cancel: CancellationToken,
    tasks: JoinSet<Option<SyncTask>>,
    app: Arc<AppState>,
}

impl IdleDriver {
    /// `start_with_steering` with no steer watch, for a front end that watches for steers
    /// itself.
    pub(crate) fn start(target: impl ModelNoteTarget, app: Arc<AppState>) -> Self {
        Self::spawn(target, app, None)
    }

    /// Installs the driver as the mesh slot's idle sink and starts its loop, which also
    /// raises `watch`'s break flag. Must be called from inside the runtime.
    pub(crate) fn start_with_steering(
        target: impl ModelNoteTarget,
        app: Arc<AppState>,
        watch: SteerWatch,
    ) -> Self {
        Self::spawn(target, app, Some(watch))
    }

    fn spawn(target: impl ModelNoteTarget, app: Arc<AppState>, watch: Option<SteerWatch>) -> Self {
        let (tx, rx) = mpsc::channel(IDLE_QUEUE_CAPACITY);
        let handle = IdleHandle::new(tx);
        app.mesh
            .set_idle(Arc::new(handle.clone()) as Arc<dyn IdleSink>);
        let cancel = CancellationToken::new();
        let mut tasks = JoinSet::new();
        tasks.spawn(
            DriverLoop::new(
                target,
                Arc::clone(&app),
                rx,
                Arc::clone(&handle.overflow),
                Arc::clone(&handle.sync_requested),
                cancel.clone(),
                watch,
            )
            .run(),
        );
        Self {
            handle,
            cancel,
            tasks,
            app,
        }
    }

    #[cfg(test)]
    pub(crate) fn handle(&self) -> IdleHandle {
        self.handle.clone()
    }

    pub(crate) async fn stop(self) {
        self.stop_with_timeout(IDLE_STOP_TIMEOUT).await
    }

    /// Detaches from the slot, stops the loop and waits for a propagation fetch in
    /// flight. A fetch still waiting on its node after `timeout` is aborted outright.
    /// Returns only once nothing the driver started is still running.
    pub(crate) async fn stop_with_timeout(mut self, timeout: Duration) {
        self.app.mesh.clear_idle();
        self.cancel.cancel();
        let mut sync = None;
        while let Some(joined) = self.tasks.join_next().await {
            match joined {
                Ok(in_flight_sync) => sync = in_flight_sync,
                Err(join_error) => warn!("Idle driver loop did not exit cleanly: {join_error}"),
            }
        }
        if let Some(mut sync) = sync
            && tokio::time::timeout(timeout, &mut sync).await.is_err()
        {
            sync.abort();
            let _ = sync.await;
        }
        let overflow = self.handle.overflow();
        if overflow > 0 {
            warn!("Idle driver dropped {overflow} mesh event(s) on a full queue");
        }
    }
}

/// The synchronous part of `stop`, so an early return from the REPL that never reaches
/// `stop` still detaches the slot and takes the loop down with the fetch it owns
/// (`DriverLoop::drop` aborts that). Every step is idempotent, so running again after
/// `stop_with_timeout` changes nothing.
impl Drop for IdleDriver {
    fn drop(&mut self) {
        self.app.mesh.clear_idle();
        self.cancel.cancel();
        self.tasks.abort_all();
    }
}

struct DriverLoop {
    target: Box<dyn ModelNoteTarget>,
    app: Arc<AppState>,
    rx: mpsc::Receiver<IdleEvent>,
    /// Shared with the producers' handle; read and reset at each coalesce tick so the
    /// prompt hears about a full queue while the driver runs.
    overflow: Arc<AtomicUsize>,
    /// Shared with the producers' handle; set by a sync request the full queue refused
    /// and read at each wake, so that request still starts a fetch.
    sync_requested: Arc<AtomicBool>,
    cancel: CancellationToken,
    rate_limiter: RateLimiter,
    coalescer: Coalescer,
    /// Model notes wait here while a turn holds the context, and are retried every
    /// `IDLE_LOCK_RETRY_TICK`. Notes past `IDLE_PENDING_NOTES_MAX` push out the oldest,
    /// which is counted and reported with the next flush. Whatever is still waiting when
    /// the driver stops is dropped with it.
    pending_model_notes: VecDeque<SystemNotification>,
    dropped_model_notes: usize,
    coalesce_at: Option<tokio::time::Instant>,
    retry_at: Option<tokio::time::Instant>,
    /// Built from the interval and `announce` in the config the REPL started with:
    /// `update_app_config` replaces `ctx.app`, but the driver keeps the `AppState` it was
    /// started on, so the schedule reflects config.yaml as loaded at start.
    sync: SyncSchedule,
    sync_task: Option<SyncTask>,
    /// Whether the wait for a propagation node has been logged since the last fetch
    /// started, so a mesh without one says so once per streak rather than every retry.
    no_node_logged: bool,
    steer_watch: Option<SteerWatch>,
    steer_poll_at: Option<tokio::time::Instant>,
}

type SyncTask = JoinHandle<Result<FetchReport, SyncError>>;

/// The slot must not outlive the loop that drains it: a loop that panics or is aborted
/// would otherwise leave every later event queued for nobody. Idempotent with `stop`
/// and `IdleDriver::drop`, which clear the slot first. A fetch still in flight is
/// aborted with the loop that would have reported it.
impl Drop for DriverLoop {
    fn drop(&mut self) {
        self.app.mesh.clear_idle();
        if let Some(task) = &self.sync_task {
            task.abort();
        }
    }
}

impl DriverLoop {
    fn new(
        target: impl ModelNoteTarget,
        app: Arc<AppState>,
        rx: mpsc::Receiver<IdleEvent>,
        overflow: Arc<AtomicUsize>,
        sync_requested: Arc<AtomicBool>,
        cancel: CancellationToken,
        steer_watch: Option<SteerWatch>,
    ) -> Self {
        let sync = SyncSchedule::new(
            app.config.mesh.propagation_sync_interval_secs,
            app.config.mesh.announce,
        );
        let steer_poll_at = steer_watch
            .as_ref()
            .map(|_| tokio::time::Instant::now() + IDLE_STEER_POLL_TICK);
        Self {
            target: Box::new(target),
            app,
            rx,
            overflow,
            sync_requested,
            cancel,
            rate_limiter: RateLimiter::new(),
            coalescer: Coalescer::default(),
            pending_model_notes: VecDeque::new(),
            dropped_model_notes: 0,
            coalesce_at: None,
            retry_at: None,
            sync,
            sync_task: None,
            no_node_logged: false,
            steer_watch,
            steer_poll_at,
        }
    }

    /// Runs until cancelled or the producers are gone; hands back the propagation fetch
    /// still in flight, if any, for `stop` to wait on.
    async fn run(mut self) -> Option<SyncTask> {
        loop {
            if self.sync_requested.swap(false, Ordering::AcqRel) {
                self.on_sync_request();
            }
            let coalesce_at = self.coalesce_at.unwrap_or_else(tokio::time::Instant::now);
            let retry_at = self.retry_at.unwrap_or_else(tokio::time::Instant::now);
            let sync_at = self
                .sync
                .due_at()
                .map_or_else(tokio::time::Instant::now, tokio::time::Instant::from_std);
            let steer_poll_at = self.steer_poll_at.unwrap_or_else(tokio::time::Instant::now);
            tokio::select! {
                _ = self.cancel.cancelled() => break,
                event = self.rx.recv() => match event {
                    Some(IdleEvent::Notify(note, mark)) => self.on_notify(note, mark),
                    Some(IdleEvent::SyncNow) => self.on_sync_request(),
                    None => break,
                },
                _ = sleep_until(coalesce_at), if self.coalesce_at.is_some() => {
                    self.coalesce_at = None;
                    self.flush_summaries();
                }
                _ = sleep_until(retry_at), if self.retry_at.is_some() => {
                    self.retry_at = None;
                }
                _ = sleep_until(sync_at), if self.sync.due_at().is_some() => {
                    self.on_sync_request();
                }
                _ = sleep_until(steer_poll_at), if self.steer_poll_at.is_some() => {
                    self.steer_poll_at = None;
                    if let Some(watch) = &self.steer_watch {
                        watch.poll();
                    }
                }
                joined = sync_outcome(&mut self.sync_task) => {
                    self.sync_task = None;
                    self.on_sync_finished(joined);
                }
            }
            self.flush_model_notes();
            self.arm_timers();
        }
        self.sync_task.take()
    }

    /// Local notes always go through, as do escalations, which wait on the human's
    /// answer, and peer notes from a source bounded upstream other than a work progress
    /// notice. Other peer notes first fold against a line the prompt showed this tick, so
    /// the same words from the same peer print once with a count rather than again; then
    /// they spend a token: admitted ones go to the prompt at once and queue their model
    /// copy; rejected ones are folded into the next summary line and their model copy is
    /// dropped, since a flood must not reach the transcript any more than the prompt.
    fn on_notify(&mut self, note: IdleNotify, mark: NoticeMark) {
        let IdleNotify {
            source,
            text,
            origin,
            model_note,
            progress,
        } = note;
        let model_note = model_note.map(|note| *note);
        let escalation = matches!(mark, NoticeMark::Escalation(_));
        let notification = mark.apply(Notification::new(source, text));
        match origin {
            NoticeOrigin::Local => {
                self.deliver(notification, model_note);
            }
            NoticeOrigin::Peer(peer) => {
                if escalation || (!progress && exempt_from_folding(source)) {
                    self.deliver(notification, model_note);
                    return;
                }
                let line = notification.text.plain();
                if self.coalescer.fold_repeat(&peer, source, &line) {
                    return;
                }
                let now = tokio::time::Instant::now().into_std();
                if self.rate_limiter.admit(source, now) {
                    self.coalescer.remember_delivered(&peer, source, &line);
                    self.deliver(notification, model_note);
                } else {
                    self.coalescer.fold(&peer);
                }
            }
        }
    }

    fn deliver(&mut self, note: Notification, model_note: Option<SystemNotification>) {
        self.app.mesh.notify(note);
        if let Some(model_note) = model_note {
            if self.pending_model_notes.len() >= IDLE_PENDING_NOTES_MAX
                && self.pending_model_notes.pop_front().is_some()
            {
                self.dropped_model_notes += 1;
            }
            self.pending_model_notes.push_back(model_note);
        }
    }

    fn flush_summaries(&mut self) {
        for line in self.coalescer.flush() {
            self.app.mesh.notify(line);
        }
        let overflow = self.overflow.swap(0, Ordering::AcqRel);
        if overflow > 0 {
            warn!("Idle driver dropped {overflow} mesh event(s) on a full queue");
            self.app.mesh.notify(Notification::new(
                Source::Mesh,
                format!("({overflow} events dropped on a full queue)"),
            ));
        }
    }

    /// Timers run only while there is something for them to do, and a running one is
    /// left alone so a steady trickle of events cannot keep pushing it back. The sync
    /// timer is the exception: an automatic schedule with nothing armed while a node is
    /// installed has lost its request, and is given the no-node retry.
    fn arm_timers(&mut self) {
        let now = tokio::time::Instant::now();
        let summaries_pending =
            !self.coalescer.is_empty() || self.overflow.load(Ordering::Acquire) > 0;
        if summaries_pending && self.coalesce_at.is_none() {
            self.coalesce_at = Some(now + IDLE_COALESCE_TICK);
        }
        if !self.pending_model_notes.is_empty() && self.retry_at.is_none() {
            self.retry_at = Some(now + IDLE_LOCK_RETRY_TICK);
        }
        if self.steer_watch.is_some() && self.steer_poll_at.is_none() {
            self.steer_poll_at = Some(now + IDLE_STEER_POLL_TICK);
        }
        if self.app.mesh.get().is_some() {
            self.sync.heal(now.into_std());
        }
    }

    fn flush_model_notes(&mut self) {
        if self.pending_model_notes.is_empty() {
            return;
        }
        let pending = &mut self.pending_model_notes;
        let dropped_model_notes = &mut self.dropped_model_notes;
        self.target.try_deliver(&mut |queue, prefix| {
            for note in pending.drain(..) {
                queue.push_mesh(note.with_hints_in(prefix));
            }
            if *dropped_model_notes > 0 {
                let dropped = std::mem::take(dropped_model_notes);
                // The summary is the model's only word about the notes it stands for, so
                // it goes in outside the mesh cap: pushed under it, it could evict one more
                // genuine event and need a summary of its own.
                queue.push(mesh_events_dropped(
                    dropped,
                    "idle-driver",
                    "while a turn held the context",
                ));
            }
        });
    }

    /// Starts a propagation fetch when the schedule allows one and there is a node to
    /// ask.
    fn on_sync_request(&mut self) {
        self.sync_requested.store(false, Ordering::Release);
        if !self.sync.accepts_request() {
            return;
        }
        let now = tokio::time::Instant::now().into_std();
        let Some(runtime) = self.app.mesh.get() else {
            self.sync.mesh_off();
            self.no_node_logged = false;
            return;
        };
        let Ok(node) = runtime.propagation_nodes().select() else {
            // The configured nodes the table lacks are asked for in the background; the
            // retry `no_node` arms finds one filed meanwhile.
            let asking = runtime.clone();
            tokio::spawn(async move {
                let _ = asking.propagation_node_for(NodePurpose::Fetching).await;
            });
            if !self.no_node_logged {
                debug!("Propagation sync waits for a propagation node to announce itself");
                self.no_node_logged = true;
            }
            self.sync.no_node(now);
            return;
        };
        let node = node.destination.address_hash.to_hex_string();
        self.sync
            .rotate_over(runtime.propagation_nodes().fetch_rotation());
        debug!("Propagation sync from {} starting", short(&node));
        self.no_node_logged = false;
        self.sync.started(node);
        self.sync_task = Some(tokio::spawn(async move {
            runtime.fetch_propagated(&LoggingInboundSink).await
        }));
    }

    /// A fetch that ended after `.mesh off` emptied the slot arms nothing: the schedule is
    /// stopped before the outcome reaches it.
    fn on_sync_finished(&mut self, joined: Result<Result<FetchReport, SyncError>, JoinError>) {
        let now = tokio::time::Instant::now().into_std();
        let outcome = match joined {
            Ok(outcome) => outcome,
            Err(join_error) => {
                warn!("Propagation sync task did not finish: {join_error}");
                Err(SyncError::Cancelled)
            }
        };
        match &outcome {
            Ok(report) => debug!(
                "Propagation sync from {} done: {} listed, {} wanted, {} received, {} delivered, {} presence, {} duplicates, {} discarded, {} deferred",
                short(&report.node),
                report.listed,
                report.wanted,
                report.received,
                report.delivered,
                report.presence,
                report.duplicates,
                report.discarded,
                report.deferred
            ),
            Err(err) => debug!(
                "Propagation sync failed: {}",
                redact_hashes(&err.to_string())
            ),
        }
        if self.app.mesh.get().is_none() {
            self.sync.mesh_off();
            self.no_node_logged = false;
        }
        if let Some(text) = self.sync.finished(&outcome, now) {
            self.app
                .mesh
                .notify(Notification::new(Source::Propagation, text));
        }
    }
}

/// Resolves when the fetch in flight ends; pending forever while there is none, so the
/// loop's `select!` needs no precondition that would leave an unpolled handle behind.
async fn sync_outcome(
    task: &mut Option<SyncTask>,
) -> Result<Result<FetchReport, SyncError>, JoinError> {
    match task {
        Some(handle) => handle.await,
        None => std::future::pending().await,
    }
}

/// Knock, reply, access and work lines are never folded into a summary: each is bounded
/// upstream and carries something a fold would lose, a line the peer cannot earn again.
/// A knock surfaces once per instance of an identity until the owner acts on that
/// identity, only for an identity already trusted at the identity tier
/// (`KnockGate::admit` drops unknown ones), and its line carries the full hash the
/// `.mesh access trust` hint needs. A reply answers a question this node asked, so replies are
/// bounded by our own asks. An access request is capped per identity
/// (`ACCESS_MAX_PENDING_PER_IDENTITY`) and its line carries the id the grant verb needs.
/// A work line comes only from the worker a task of ours went to, about that task, and
/// says where the task stands; a fold would hide its result. That bound holds for the
/// accepted, answered, failed and refused lines, one each per task, but not for progress
/// notices, which a worker may send as often as it likes while the task runs, so the
/// driver checks `IdleNotify::progress` before asking this.
fn exempt_from_folding(source: Source) -> bool {
    matches!(
        source,
        Source::Knock | Source::Reply | Source::Access | Source::Work
    )
}

/// Fixtures for tests outside this module that need a driver on a slot without naming
/// the session context themselves, such as the mesh conformance suite. That suite's
/// `interop` module is `#[cfg(unix)]`, so the fixture follows it.
#[cfg(all(test, unix))]
pub(crate) mod testing {
    use super::IdleDriver;
    use crate::config::{AppState, RequestContext, WorkingMode};

    use parking_lot::RwLock;
    use std::sync::Arc;

    /// A driver on a fresh top-level REPL context; the returned state's `mesh` slot is
    /// the one it watches.
    pub(crate) fn driver_on_a_fresh_state() -> (Arc<AppState>, IdleDriver) {
        let app = Arc::new(AppState::test_default());
        let ctx = RequestContext::new(Arc::clone(&app), WorkingMode::Repl);
        let driver = IdleDriver::start(Arc::new(RwLock::new(ctx)), Arc::clone(&app));
        (app, driver)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::config::{RequestContext, WorkingMode};
    use crate::mesh::idle::{
        IDLE_COALESCE_MAX_PEERS, IDLE_NOTIFY_BURST, IDLE_NOTIFY_REFILL_INTERVAL,
    };
    use crate::mesh::notify::{
        MESH_EVENTS_DROPPED_EVENT, NotificationSink, RenderedNotification, mesh_notification,
    };
    use crate::supervisor::Supervisor;
    use crate::supervisor::notification::{Channel, NotificationQueue};
    use parking_lot::RwLock;
    use std::sync::mpsc as std_mpsc;
    use std::thread;
    use tokio::time::sleep;

    /// Ceiling on any one wait; the driver reacts within a lock-retry tick when healthy.
    const TEST_TIMEOUT: Duration = Duration::from_secs(5);
    const POLL: Duration = Duration::from_millis(10);

    #[derive(Default)]
    struct RecordingSink(parking_lot::Mutex<Vec<RenderedNotification>>);

    impl NotificationSink for RecordingSink {
        fn notify(&self, rendered: RenderedNotification) {
            self.0.lock().push(rendered);
        }
    }

    impl RecordingSink {
        fn lines(&self) -> Vec<String> {
            self.0
                .lock()
                .iter()
                .flat_map(|rendered| rendered.lines().to_vec())
                .collect()
        }
    }

    fn test_ctx(supervisor: Option<Supervisor>) -> Arc<RwLock<RequestContext>> {
        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        ctx.supervisor = supervisor.map(|sup| Arc::new(RwLock::new(sup)));
        Arc::new(RwLock::new(ctx))
    }

    fn start_driver(ctx: &Arc<RwLock<RequestContext>>) -> IdleDriver {
        let app = Arc::clone(&ctx.try_read().unwrap().app);
        IdleDriver::start(Arc::clone(ctx), app)
    }

    fn install_sink(ctx: &Arc<RwLock<RequestContext>>) -> Arc<RecordingSink> {
        let sink = Arc::new(RecordingSink::default());
        ctx.try_read()
            .unwrap()
            .app
            .mesh
            .set_notifier(Arc::clone(&sink) as Arc<dyn NotificationSink>);
        sink
    }

    async fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
        let deadline = tokio::time::Instant::now() + TEST_TIMEOUT;
        while !condition() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for {what}"
            );
            sleep(POLL).await;
        }
    }

    /// Polls the context's queue through `try_read`, never the blocking `read`, and
    /// returns the first drained note matching `pick`.
    async fn wait_for_note(
        ctx: &Arc<RwLock<RequestContext>>,
        mut pick: impl FnMut(&SystemNotification) -> bool,
    ) -> SystemNotification {
        let mut found = None;
        wait_until("a model note in the context's queue", || {
            if let Some(guard) = ctx.try_read() {
                found = guard
                    .notification_queue
                    .drain()
                    .into_iter()
                    .find(|note| pick(note));
            }
            found.is_some()
        })
        .await;
        found.unwrap()
    }

    fn note(text: &str, model_note: Option<SystemNotification>) -> IdleNotify {
        IdleNotify {
            source: Source::Mesh,
            text: text.into(),
            origin: NoticeOrigin::Local,
            model_note: model_note.map(Box::new),
            progress: false,
        }
    }

    fn peer_note(peer: &str, text: &str, model_note: Option<SystemNotification>) -> IdleNotify {
        IdleNotify {
            source: Source::Message,
            text: text.into(),
            origin: NoticeOrigin::Peer(peer.to_string()),
            model_note: model_note.map(Box::new),
            progress: false,
        }
    }

    fn model_note(id: &str) -> SystemNotification {
        mesh_notification("mesh_message", id, "peer", true, "read it".into())
    }

    mod command_prefix_sinks {
        use super::*;
        use crate::config::CommandPrefix;

        /// The driver hands the model's copy of an event to the context's queue with
        /// its next step spelled in the slot's prefix.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn flushed_model_notes_spell_their_hint_in_the_prefix() {
            let ctx = test_ctx(None);
            ctx.try_read()
                .unwrap()
                .app
                .mesh
                .command_prefix()
                .store(CommandPrefix::Slash);
            let driver = start_driver(&ctx);
            let typed = mesh_notification(
                "peer_ask",
                "q1",
                "peer",
                true,
                "wait for `.mesh envoy answer q1` instead of replying".into(),
            );

            driver
                .handle()
                .push(note("asked", Some(typed)))
                .expect("queued");
            let flushed = wait_for_note(&ctx, |note| note.id().unwrap() == "q1").await;

            assert_eq!(
                flushed.next_action(),
                "wait for `/mesh envoy answer q1` instead of replying"
            );
            driver.stop().await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn model_note_lands_in_the_queue_installed_after_an_agent_switch() {
        let ctx = test_ctx(None);
        let driver = start_driver(&ctx);

        driver
            .handle()
            .push(note("first", Some(model_note("first"))))
            .expect("queued");
        let first = wait_for_note(&ctx, |note| note.id().unwrap() == "first").await;
        assert_eq!(first.channel().unwrap(), Channel::Mesh);

        // What `use_agent` and `exit_agent` do to the context mid-session.
        let old_queue = {
            let mut guard = ctx.try_write().unwrap();
            let old = Arc::clone(&guard.notification_queue);
            guard.notification_queue = Arc::new(NotificationQueue::new());
            old
        };

        driver
            .handle()
            .push(note("second", Some(model_note("second"))))
            .expect("queued");
        let second = wait_for_note(&ctx, |note| note.id().unwrap() == "second").await;
        assert_eq!(second.id().unwrap(), "second");
        assert!(
            old_queue.drain().is_empty(),
            "the note must not land in the queue that was replaced"
        );
        driver.stop().await;
    }

    /// Spawns a thread that takes and holds the context write lock, the way the REPL does
    /// for a whole turn. Returns once the lock is held; dropping the sender releases it.
    fn hold_write_lock(
        ctx: &Arc<RwLock<RequestContext>>,
    ) -> (std_mpsc::Sender<()>, thread::JoinHandle<()>) {
        let (locked_tx, locked_rx) = std_mpsc::channel();
        let (release_tx, release_rx) = std_mpsc::channel::<()>();
        let holder = {
            let ctx = Arc::clone(ctx);
            thread::spawn(move || {
                let _guard = ctx.write();
                locked_tx.send(()).unwrap();
                let _ = release_rx.recv();
            })
        };
        locked_rx.recv().unwrap();
        (release_tx, holder)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn model_notes_wait_while_a_turn_holds_the_write_lock_and_land_on_release() {
        let ctx = test_ctx(None);
        // The test may keep a clone of the queue; the driver may not.
        let queue = Arc::clone(&ctx.try_read().unwrap().notification_queue);
        let driver = start_driver(&ctx);
        let (release, holder) = hold_write_lock(&ctx);

        driver
            .handle()
            .push(note("during the turn", Some(model_note("turn"))))
            .expect("queued");
        sleep(IDLE_LOCK_RETRY_TICK * 3).await;
        assert!(
            queue.drain().is_empty(),
            "nothing may land while the turn holds the context"
        );
        assert!(
            ctx.try_read().is_none(),
            "the turn must still hold the lock"
        );

        drop(release);
        holder.join().unwrap();
        let mut landed = Vec::new();
        wait_until("the note to land after the turn", || {
            landed.extend(queue.drain());
            !landed.is_empty()
        })
        .await;
        assert_eq!(landed[0].id().unwrap(), "turn");
        driver.stop().await;
    }

    /// Notes held back during a turn are bounded: the oldest give way, and the model is
    /// told how many with the flush that follows.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pending_model_notes_are_capped_while_a_turn_holds_the_context() {
        const EXCESS: usize = 5;
        let ctx = test_ctx(None);
        let queue = Arc::clone(&ctx.try_read().unwrap().notification_queue);
        let sink = install_sink(&ctx);
        let driver = start_driver(&ctx);
        let (release, holder) = hold_write_lock(&ctx);

        let pushed = IDLE_PENDING_NOTES_MAX + EXCESS;
        for i in 0..pushed {
            driver
                .handle()
                .push(note(
                    &format!("note {i}"),
                    Some(model_note(&format!("n{i}"))),
                ))
                .expect("queued");
        }
        wait_until("every human line to reach the sink", || {
            sink.lines().len() == pushed
        })
        .await;

        drop(release);
        holder.join().unwrap();
        let mut landed = Vec::new();
        wait_until("the held notes to land", || {
            landed.extend(queue.drain());
            landed.len() > IDLE_PENDING_NOTES_MAX
        })
        .await;
        assert_eq!(landed.len(), IDLE_PENDING_NOTES_MAX + 1);
        let survivors: Vec<&str> = landed[..IDLE_PENDING_NOTES_MAX]
            .iter()
            .map(|note| note.id().unwrap())
            .collect();
        let expected: Vec<String> = (EXCESS..pushed).map(|i| format!("n{i}")).collect();
        assert_eq!(survivors, expected, "the oldest notes give way");
        let summary = landed.last().unwrap();
        assert_eq!(summary.event(), "mesh_events_dropped");
        assert_eq!(summary.tool_or_agent(), "idle-driver");
        assert_eq!(
            summary.status(),
            "success",
            "a drop summary is not a failure"
        );
        assert_eq!(
            summary.next_action(),
            format!("{EXCESS} older mesh events were dropped while a turn held the context")
        );
        driver.stop().await;
    }

    /// With one event already queued, the held notes fill the queue to exactly its mesh
    /// cap. A summary pushed under the cap would then evict the seed and earn the queue's
    /// own drop summary; pushed outside it, both the seed and the notes survive. The
    /// driver flushes under a read guard on the context, so draining only once the write
    /// side is free keeps the drain from splitting the flush, and a poll that finds only
    /// the seed puts it back so the flush still meets a queue one short of the cap.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_drivers_held_notes_summary_is_pushed_outside_the_mesh_cap() {
        const EXCESS: usize = 2;
        let ctx = test_ctx(None);
        let sink = install_sink(&ctx);
        let driver = start_driver(&ctx);
        let seed = || mesh_notification("seed", "seed", "test", true, "x".into());
        assert!(
            ctx.try_read()
                .unwrap()
                .notification_queue
                .push_mesh(seed())
                .is_none()
        );
        let (release, holder) = hold_write_lock(&ctx);

        let pushed = IDLE_PENDING_NOTES_MAX + EXCESS;
        for i in 0..pushed {
            driver
                .handle()
                .push(note(
                    &format!("note {i}"),
                    Some(model_note(&format!("n{i}"))),
                ))
                .expect("queued");
        }
        wait_until("every human line to reach the sink", || {
            sink.lines().len() == pushed
        })
        .await;

        drop(release);
        holder.join().unwrap();
        let mut landed = Vec::new();
        wait_until("the held notes to land", || {
            let Some(guard) = ctx.try_write() else {
                return false;
            };
            let drained = guard.notification_queue.drain();
            if drained.len() == 1 && drained[0].id().unwrap() == "seed" {
                guard.notification_queue.push_mesh(seed());
                return false;
            }
            landed.extend(drained);
            landed.len() > IDLE_PENDING_NOTES_MAX
        })
        .await;
        assert_eq!(landed.len(), 1 + IDLE_PENDING_NOTES_MAX + 1);
        assert_eq!(landed[0].id().unwrap(), "seed", "the seed was not evicted");
        let held = landed
            .iter()
            .filter(|note| note.event() == "mesh_message")
            .count();
        assert_eq!(held, IDLE_PENDING_NOTES_MAX);
        let summaries: Vec<&str> = landed
            .iter()
            .filter(|note| note.event() == MESH_EVENTS_DROPPED_EVENT)
            .map(|note| note.tool_or_agent())
            .collect();
        assert_eq!(
            summaries,
            ["idle-driver"],
            "a notification-queue summary would mean the driver's summary took the cap"
        );
        driver.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn top_level_mesh_note_survives_drain_live_notifications() {
        let ctx = test_ctx(None);
        let driver = start_driver(&ctx);

        driver
            .handle()
            .push(note("peer said hi", Some(model_note("deadbeef"))))
            .expect("queued");

        let mut live = Vec::new();
        wait_until("drain_live_notifications to return the note", || {
            if let Some(guard) = ctx.try_read() {
                assert!(guard.supervisor.is_none());
                live = crate::function::drain_live_notification_values(&guard);
            }
            !live.is_empty()
        })
        .await;
        assert_eq!(live.len(), 1);
        assert_eq!(live[0]["channel"], "mesh");
        assert_eq!(live[0]["id"], "deadbeef");
        driver.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_burst_from_one_peer_is_rate_limited_and_summarised_on_the_slot() {
        let ctx = test_ctx(None);
        let sink = install_sink(&ctx);
        let driver = start_driver(&ctx);

        for i in 0..100 {
            driver
                .handle()
                .push(peer_note("deadbeef", &format!("message {i}"), None))
                .expect("queued");
        }

        wait_until("the summary line", || {
            sink.lines()
                .last()
                .is_some_and(|line| line.contains("more from deadbeef)"))
        })
        .await;
        {
            let received = sink.0.lock();
            assert!(
                received.len() <= IDLE_NOTIFY_BURST as usize + 1,
                "{} notifications reached the sink",
                received.len()
            );
            assert_eq!(received[0].lines(), &["[mesh:message] message 0"]);
            let summary = &received.last().unwrap().lines()[0];
            let folded: usize = summary
                .strip_prefix("[mesh] (")
                .and_then(|rest| rest.split(' ').next())
                .and_then(|count| count.parse().ok())
                .unwrap_or_else(|| panic!("{summary}"));
            let admitted = received.len() - 1;
            assert_eq!(
                admitted + folded,
                100,
                "every event is either shown or counted"
            );
        }
        driver.stop().await;
    }

    /// Crate-produced events are bounded by what the driver runs, so a burst of them
    /// past the peer bucket's capacity loses neither its lines nor its model notes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn local_notes_bypass_the_bucket_and_keep_their_model_notes() {
        let ctx = test_ctx(None);
        let queue = Arc::clone(&ctx.try_read().unwrap().notification_queue);
        let sink = install_sink(&ctx);
        let driver = start_driver(&ctx);

        let pushed = IDLE_NOTIFY_BURST as usize + 3;
        for i in 0..pushed {
            driver
                .handle()
                .push(note(
                    &format!("local {i}"),
                    Some(model_note(&format!("l{i}"))),
                ))
                .expect("queued");
        }

        let mut landed = Vec::new();
        wait_until("every model note to land", || {
            landed.extend(queue.drain());
            landed.len() == pushed
        })
        .await;
        let expected_lines: Vec<String> =
            (0..pushed).map(|i| format!("[mesh] local {i}")).collect();
        assert_eq!(sink.lines(), expected_lines);
        let expected_ids: Vec<String> = (0..pushed).map(|i| format!("l{i}")).collect();
        let landed_ids: Vec<String> = landed
            .into_iter()
            .map(|note| note.id().unwrap().to_string())
            .collect();
        assert_eq!(landed_ids, expected_ids);
        driver.stop().await;
    }

    fn sourced_peer_note(source: Source, peer: &str, text: &str) -> IdleNotify {
        IdleNotify {
            source,
            ..peer_note(peer, text, None)
        }
    }

    fn fold_summaries(lines: &[String]) -> Vec<&String> {
        lines
            .iter()
            .filter(|line| line.starts_with("[mesh] (") && line.contains(" more from "))
            .collect()
    }

    /// Knocks are gated per identity upstream, replies by this node's own asks and access
    /// requests by the pending cap, so a burst of any past the bucket's capacity shows
    /// every line and folds none.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn knock_reply_access_and_work_lines_are_never_folded() {
        let ctx = test_ctx(None);
        let sink = install_sink(&ctx);
        let driver = start_driver(&ctx);

        let per_source = IDLE_NOTIFY_BURST as usize + 3;
        let mut expected = Vec::new();
        for source in [Source::Knock, Source::Reply, Source::Access, Source::Work] {
            for i in 0..per_source {
                let peer = format!("{:08x}", i + 1);
                let text = format!("{source:?} {i}");
                driver
                    .handle()
                    .push(sourced_peer_note(source, &peer, &text))
                    .expect("queued");
                expected.push(format!("{} {text}", source.prefix()));
            }
        }

        wait_until("every line to reach the sink", || {
            sink.lines().len() >= expected.len()
        })
        .await;
        assert_eq!(sink.lines(), expected);
        sleep(IDLE_COALESCE_TICK * 2).await;
        let lines = sink.lines();
        assert!(
            fold_summaries(&lines).is_empty(),
            "a knock, reply, access or work line was folded: {lines:?}"
        );
        assert_eq!(lines, expected);
        driver.stop().await;
    }

    /// Word-for-word identical lines from one peer are folded only for the sources the
    /// bucket governs: three replies that all read `replies: yes` are three answers to
    /// three questions, so each prints and each model note lands; three identical
    /// messages from the same peer right after still print once plus a count.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn identical_reply_lines_are_never_folded_while_identical_messages_still_are() {
        let ctx = test_ctx(None);
        let queue = Arc::clone(&ctx.try_read().unwrap().notification_queue);
        let sink = install_sink(&ctx);
        let driver = start_driver(&ctx);

        for i in 0..3 {
            driver
                .handle()
                .push(IdleNotify {
                    source: Source::Reply,
                    model_note: Some(Box::new(mesh_notification(
                        "peer_reply",
                        &format!("q{i}"),
                        "mesh",
                        true,
                        format!("mesh__collect --id q{i}"),
                    ))),
                    ..peer_note("deadbeef", "replies: yes", None)
                })
                .expect("queued");
        }
        for _ in 0..3 {
            driver
                .handle()
                .push(peer_note("deadbeef", "says: yes", None))
                .expect("queued");
        }

        wait_until("the message repeat summary", || {
            sink.lines()
                .iter()
                .any(|line| line.contains("of the same line from deadbeef)"))
        })
        .await;
        sleep(IDLE_COALESCE_TICK * 2).await;
        let lines = sink.lines();
        let replies = lines
            .iter()
            .filter(|line| *line == "[mesh:reply] replies: yes")
            .count();
        assert_eq!(replies, 3, "every reply line shows: {lines:?}");
        assert_eq!(
            lines.last().unwrap(),
            "[mesh] (2 more of the same line from deadbeef)"
        );
        assert_eq!(lines.len(), 5, "{lines:?}");
        let landed: Vec<String> = queue
            .drain()
            .into_iter()
            .map(|note| note.id().unwrap().to_string())
            .collect();
        assert_eq!(landed, ["q0", "q1", "q2"], "one model note per question");
        driver.stop().await;
    }

    /// Repeats are counted per line, not per peer: two different lines from one peer,
    /// each repeated inside a tick, print once each and then get one summary each with
    /// that line's own count. The same words from another peer are not a repeat and
    /// print. A repeat's model copy is dropped with it, so the model hears each distinct
    /// line once. The flush forgets what the prompt showed, so the same line right after
    /// the summaries prints again and lands again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn each_repeated_line_from_a_peer_gets_its_own_summary_and_its_own_count() {
        let ctx = test_ctx(None);
        let queue = Arc::clone(&ctx.try_read().unwrap().notification_queue);
        let sink = install_sink(&ctx);
        let driver = start_driver(&ctx);

        let pushes = [
            ("deadbeef", "says: alpha", "a0"),
            ("deadbeef", "says: alpha", "a1"),
            ("deadbeef", "says: beta", "b0"),
            ("deadbeef", "says: alpha", "a2"),
            ("deadbeef", "says: beta", "b1"),
            ("cafef00d", "says: alpha", "c0"),
        ];
        for (peer, text, id) in pushes {
            driver
                .handle()
                .push(peer_note(peer, text, Some(model_note(id))))
                .expect("queued");
        }

        wait_until("both repeat summaries", || {
            sink.lines()
                .iter()
                .filter(|line| line.contains(" more of the same line from deadbeef)"))
                .count()
                == 2
        })
        .await;
        let lines = sink.lines();
        assert_eq!(
            lines,
            [
                "[mesh:message] says: alpha",
                "[mesh:message] says: beta",
                "[mesh:message] says: alpha",
                "[mesh] (2 more of the same line from deadbeef)",
                "[mesh] (1 more of the same line from deadbeef)",
            ],
            "each distinct line once, then one summary per repeated line"
        );
        let mut landed: Vec<String> = Vec::new();
        wait_until("the three model notes", || {
            landed.extend(
                queue
                    .drain()
                    .into_iter()
                    .map(|note| note.id().unwrap().to_string()),
            );
            landed.len() >= 3
        })
        .await;
        landed.sort();
        assert_eq!(
            landed,
            ["a0", "b0", "c0"],
            "a repeat's model copy is dropped with it"
        );

        driver
            .handle()
            .push(peer_note("deadbeef", "says: alpha", Some(model_note("a3"))))
            .expect("queued");
        wait_until("the line to show again after the flush", || {
            sink.lines().len() == 6
        })
        .await;
        assert_eq!(sink.lines()[5], "[mesh:message] says: alpha");
        let mut again: Vec<String> = Vec::new();
        wait_until("its model note", || {
            again.extend(
                queue
                    .drain()
                    .into_iter()
                    .map(|note| note.id().unwrap().to_string()),
            );
            !again.is_empty()
        })
        .await;
        assert_eq!(
            again,
            ["a3"],
            "the line lands again once the memory is flushed"
        );
        sleep(IDLE_COALESCE_TICK * 2).await;
        assert_eq!(
            sink.lines().len(),
            6,
            "a line shown once after the flush needs no summary: {:?}",
            sink.lines()
        );
        driver.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn message_lines_still_fold_past_the_burst() {
        let ctx = test_ctx(None);
        let sink = install_sink(&ctx);
        let driver = start_driver(&ctx);

        let pushed = IDLE_NOTIFY_BURST as usize + 3;
        for i in 0..pushed {
            driver
                .handle()
                .push(sourced_peer_note(
                    Source::Message,
                    "deadbeef",
                    &format!("message {i}"),
                ))
                .expect("queued");
        }

        wait_until("the fold summary", || {
            !fold_summaries(&sink.lines()).is_empty()
        })
        .await;
        let lines = sink.lines();
        let summaries = fold_summaries(&lines);
        assert_eq!(summaries.len(), 1, "{lines:?}");
        assert_eq!(summaries[0], "[mesh] (3 more from deadbeef)");
        let shown: Vec<&String> = lines
            .iter()
            .filter(|line| line.starts_with("[mesh:message] "))
            .collect();
        assert_eq!(shown.len(), IDLE_NOTIFY_BURST as usize, "{lines:?}");
        assert_eq!(lines.len(), IDLE_NOTIFY_BURST as usize + 1);
        driver.stop().await;
    }

    /// A worker may send progress on a task of ours as often as it likes, so unlike the
    /// other work lines a burst of progress notices spends tokens and folds past the
    /// bucket.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn work_progress_lines_fold_past_the_burst() {
        let ctx = test_ctx(None);
        let sink = install_sink(&ctx);
        let driver = start_driver(&ctx);

        let pushed = IDLE_NOTIFY_BURST as usize + 3;
        for i in 0..pushed {
            driver
                .handle()
                .push(IdleNotify {
                    progress: true,
                    ..sourced_peer_note(Source::Work, "deadbeef", &format!("progress {i}%"))
                })
                .expect("queued");
        }

        wait_until("the fold summary", || {
            !fold_summaries(&sink.lines()).is_empty()
        })
        .await;
        let lines = sink.lines();
        let summaries = fold_summaries(&lines);
        assert_eq!(summaries.len(), 1, "{lines:?}");
        assert_eq!(summaries[0], "[mesh] (3 more from deadbeef)");
        let prefix = format!("{} ", Source::Work.prefix());
        let shown = lines
            .iter()
            .filter(|line| line.starts_with(&prefix))
            .count();
        assert_eq!(shown, IDLE_NOTIFY_BURST as usize, "{lines:?}");
        assert_eq!(lines.len(), IDLE_NOTIFY_BURST as usize + 1);
        driver.stop().await;
    }

    /// The same words from the same peer within one tick print once, then one summary
    /// line says how many more there were; the repeats spend no tokens, so a different
    /// line from that peer right after is still shown. A repeat's model note goes with
    /// its line, as a rate-limited one does.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn identical_peer_lines_within_a_tick_print_once_plus_a_count() {
        let ctx = test_ctx(None);
        let queue = Arc::clone(&ctx.try_read().unwrap().notification_queue);
        let sink = install_sink(&ctx);
        let driver = start_driver(&ctx);

        let repeats = IDLE_NOTIFY_BURST as usize + 2;
        for i in 0..repeats {
            driver
                .handle()
                .push(peer_note(
                    "deadbeef",
                    "says: still here",
                    Some(model_note(&format!("same{i}"))),
                ))
                .expect("queued");
        }
        driver
            .handle()
            .push(peer_note("deadbeef", "says: something new", None))
            .expect("queued");

        wait_until("the repeat summary", || {
            sink.lines()
                .iter()
                .any(|line| line.contains("of the same line from deadbeef)"))
        })
        .await;
        sleep(IDLE_LOCK_RETRY_TICK * 3).await;
        let lines = sink.lines();
        assert_eq!(
            lines,
            [
                "[mesh:message] says: still here",
                "[mesh:message] says: something new",
                &format!(
                    "[mesh] ({} more of the same line from deadbeef)",
                    repeats - 1
                ),
            ],
            "{lines:?}"
        );
        let landed: Vec<String> = queue
            .drain()
            .into_iter()
            .map(|note| note.id().unwrap().to_string())
            .collect();
        assert_eq!(landed, ["same0"], "only the shown line's model note lands");
        driver.stop().await;
    }

    /// A delivered line on its own arms the tick: with no repeat and no rate-limited
    /// traffic to summarise, the flush still runs and forgets the line, so the same
    /// words a tick later are a fresh line that prints again, and no repeat summary
    /// is ever written.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_line_repeated_after_the_tick_prints_again_instead_of_folding() {
        let ctx = test_ctx(None);
        let queue = Arc::clone(&ctx.try_read().unwrap().notification_queue);
        let sink = install_sink(&ctx);
        let driver = start_driver(&ctx);

        driver
            .handle()
            .push(peer_note(
                "deadbeef",
                "says: still here",
                Some(model_note("first")),
            ))
            .expect("queued");
        wait_until("the first line", || sink.lines().len() == 1).await;
        sleep(IDLE_COALESCE_TICK * 2).await;

        driver
            .handle()
            .push(peer_note(
                "deadbeef",
                "says: still here",
                Some(model_note("second")),
            ))
            .expect("queued");
        wait_until("the same line again", || sink.lines().len() == 2).await;
        sleep(IDLE_COALESCE_TICK * 2).await;
        let lines = sink.lines();
        assert_eq!(
            lines,
            [
                "[mesh:message] says: still here",
                "[mesh:message] says: still here",
            ],
            "a line shown a tick ago is not a repeat: {lines:?}"
        );
        assert!(
            !lines
                .iter()
                .any(|line| line.contains("more of the same line")),
            "{lines:?}"
        );
        let landed: Vec<String> = queue
            .drain()
            .into_iter()
            .map(|note| note.id().unwrap().to_string())
            .collect();
        assert_eq!(landed, ["first", "second"], "both lines' model notes land");
        driver.stop().await;
    }

    /// An early return from the REPL drops the driver without `stop`: the slot must not
    /// keep pointing at the dead queue.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropping_an_unstopped_driver_detaches_the_slot() {
        let ctx = test_ctx(None);
        let app = Arc::clone(&ctx.try_read().unwrap().app);
        let sink = install_sink(&ctx);
        let driver = start_driver(&ctx);

        drop(driver);

        app.mesh.push_idle(note("after the drop", None));
        assert!(
            sink.lines().contains(&"[mesh] after the drop".to_string()),
            "with the slot cleared the line must reach the notifier directly: {:?}",
            sink.lines()
        );
    }

    /// The loop, not only the driver handle, owns the slot: a loop that panics or is
    /// aborted without `stop` must not leave the slot pointing at a queue nobody drains.
    #[test]
    fn a_dropped_driver_loop_clears_the_idle_slot() {
        let ctx = test_ctx(None);
        let app = Arc::clone(&ctx.try_read().unwrap().app);
        let sink = install_sink(&ctx);
        let (tx, rx) = mpsc::channel(IDLE_QUEUE_CAPACITY);
        let handle = IdleHandle::new(tx);
        app.mesh
            .set_idle(Arc::new(handle.clone()) as Arc<dyn IdleSink>);
        let driver_loop = DriverLoop::new(
            Arc::clone(&ctx),
            Arc::clone(&app),
            rx,
            Arc::clone(&handle.overflow),
            Arc::clone(&handle.sync_requested),
            CancellationToken::new(),
            None,
        );

        app.mesh.push_idle(note("before the drop", None));
        assert!(
            sink.lines().is_empty(),
            "with the slot set the line goes to the loop's queue: {:?}",
            sink.lines()
        );

        drop(driver_loop);
        app.mesh.push_idle(note("after the drop", None));
        assert_eq!(sink.lines(), vec!["[mesh] after the drop".to_string()]);
    }

    #[test]
    fn queue_overflow_is_counted_and_returns_the_note() {
        let (tx, _rx) = mpsc::channel(1);
        let handle = IdleHandle::new(tx);
        assert!(handle.push(note("fits", None)).is_ok());
        let returned = handle
            .push(note("overflows", None))
            .expect_err("a full queue hands the note back");
        assert_eq!(returned.text.plain(), "overflows");
        assert_eq!(handle.overflow(), 1);
    }

    /// A flood's model notes are folded with their human lines: a note reaches the queue
    /// exactly when its line reached the sink, and the summary line carries no note.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rate_limited_events_drop_their_model_notes_with_their_lines() {
        let ctx = test_ctx(None);
        let queue = Arc::clone(&ctx.try_read().unwrap().notification_queue);
        let sink = install_sink(&ctx);
        let driver = start_driver(&ctx);

        for i in 0..100 {
            driver
                .handle()
                .push(peer_note(
                    "deadbeef",
                    &format!("message {i}"),
                    Some(model_note(&format!("m{i}"))),
                ))
                .expect("queued");
        }

        wait_until("the summary line", || {
            sink.lines()
                .iter()
                .any(|line| line.contains("more from deadbeef)"))
        })
        .await;
        // The notes travel through the lock separately from the lines; give them a tick.
        sleep(IDLE_LOCK_RETRY_TICK * 3).await;

        let admitted_lines: Vec<String> = sink
            .lines()
            .iter()
            .filter_map(|line| line.strip_prefix("[mesh:message] message "))
            .map(str::to_string)
            .collect();
        let landed_notes: Vec<String> = queue
            .drain()
            .into_iter()
            .map(|note| note.id().unwrap().trim_start_matches('m').to_string())
            .collect();
        assert!(
            !admitted_lines.is_empty() && admitted_lines.len() <= IDLE_NOTIFY_BURST as usize + 1,
            "{} lines admitted",
            admitted_lines.len()
        );
        assert_eq!(
            landed_notes, admitted_lines,
            "a model note must land exactly when its human line was admitted"
        );
        driver.stop().await;
    }

    /// After `stop`, the driver's queue is closed: a late producer gets its event back,
    /// and since nothing was lost to a full queue the overflow counter stays put.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pushes_after_stop_are_handed_back_without_counting_as_overflow() {
        let ctx = test_ctx(None);
        let driver = start_driver(&ctx);
        let handle = driver.handle();
        driver.stop().await;

        let returned = handle
            .push(note("late", None))
            .expect_err("a stopped driver hands the note back");
        assert_eq!(returned.text.plain(), "late");
        assert_eq!(handle.overflow(), 0);
        assert!(
            ctx.try_read()
                .unwrap()
                .notification_queue
                .drain()
                .is_empty(),
            "nothing may land after stop"
        );
    }

    /// The one-line-per-flood summary is the bucket's "+1": it goes out even though the
    /// source that caused it has no tokens left, and each peer gets its own line.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_flood_from_two_peers_is_summarised_per_peer_past_an_empty_bucket() {
        let ctx = test_ctx(None);
        let sink = install_sink(&ctx);
        let driver = start_driver(&ctx);

        for peer in ["deadbeef", "cafef00d"] {
            for i in 0..50 {
                driver
                    .handle()
                    .push(peer_note(peer, &format!("{peer} {i}"), None))
                    .expect("queued");
            }
        }

        wait_until("both summary lines", || {
            let lines = sink.lines();
            lines
                .iter()
                .any(|line| line.contains("more from deadbeef)"))
                && lines
                    .iter()
                    .any(|line| line.contains("more from cafef00d)"))
        })
        .await;
        let lines = sink.lines();
        let summaries = lines
            .iter()
            .filter(|line| line.starts_with("[mesh] (") && line.contains(" more from "))
            .count();
        assert_eq!(summaries, 2, "one summary line per peer: {lines:?}");
        let folded: usize = lines
            .iter()
            .filter_map(|line| line.strip_prefix("[mesh] ("))
            .filter_map(|rest| rest.split(' ').next()?.parse::<usize>().ok())
            .sum();
        let admitted = lines.len() - summaries;
        assert_eq!(
            folded + admitted,
            100,
            "every event is either shown or counted"
        );
        driver.stop().await;
    }

    /// An escalation waits on the human, so a flood from its peer neither folds nor
    /// mutes it, while that peer's plain lines are still folded.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn escalations_skip_flood_control_while_plain_lines_from_the_peer_fold() {
        let ctx = test_ctx(None);
        let sink = install_sink(&ctx);
        let driver = start_driver(&ctx);
        let floods = 40;

        for i in 0..floods {
            driver
                .handle()
                .push(peer_note("deadbeef", &format!("plain {i}"), None))
                .expect("queued");
            driver
                .handle()
                .push_marked(
                    peer_note("deadbeef", "asked", None),
                    NoticeMark::Escalation(Some("mesh envoy answer q1".into())),
                )
                .expect("queued");
        }

        let escalations = || {
            sink.0
                .lock()
                .iter()
                .filter(|rendered| rendered.is_escalation())
                .count()
        };
        let summarised = || {
            sink.0
                .lock()
                .iter()
                .any(|rendered| rendered.source() == Source::Mesh)
        };
        wait_until("every escalation and the fold summary", || {
            escalations() == floods && summarised()
        })
        .await;
        {
            let received = sink.0.lock();
            assert!(
                received
                    .iter()
                    .filter(|rendered| rendered.is_escalation())
                    .all(|rendered| rendered.next_step(CommandPrefix::Dot).is_some())
            );
            let plain = received
                .iter()
                .filter(|rendered| {
                    rendered.source() == Source::Message && !rendered.is_escalation()
                })
                .count();
            assert!(
                plain < floods,
                "plain lines fold: {plain} of {floods} shown"
            );
        }
        driver.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_log_only_line_keeps_its_mark_through_the_driver() {
        let ctx = test_ctx(None);
        let sink = install_sink(&ctx);
        let driver = start_driver(&ctx);

        driver
            .handle()
            .push_marked(peer_note("deadbeef", "repeated", None), NoticeMark::LogOnly)
            .expect("queued");

        wait_until("the log-only line", || !sink.0.lock().is_empty()).await;
        {
            let received = sink.0.lock();
            assert_eq!(received.len(), 1);
            assert!(received[0].is_log_only());
        }
        driver.stop().await;
    }

    /// Flood control mutes, it does not ban. By the time the coalesce tick has reported
    /// the fold at least one refill interval has passed, so the peer's next line and its
    /// model note both go through again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_muted_peer_is_heard_again_once_its_bucket_refills() {
        assert!(
            IDLE_COALESCE_TICK >= IDLE_NOTIFY_REFILL_INTERVAL,
            "this test relies on the summary tick being no shorter than a refill"
        );
        let ctx = test_ctx(None);
        let sink = install_sink(&ctx);
        let driver = start_driver(&ctx);

        for i in 0..20 {
            driver
                .handle()
                .push(peer_note("deadbeef", &format!("message {i}"), None))
                .expect("queued");
        }
        wait_until("the summary line", || {
            sink.lines()
                .iter()
                .any(|line| line.contains("more from deadbeef)"))
        })
        .await;
        let lines = sink.lines();
        let summary = lines
            .iter()
            .find(|line| line.contains("more from deadbeef)"))
            .unwrap();
        let folded: usize = summary
            .strip_prefix("[mesh] (")
            .and_then(|rest| rest.split(' ').next())
            .and_then(|count| count.parse().ok())
            .unwrap_or_else(|| panic!("{summary}"));
        let admitted = lines.len() - 1;
        assert_eq!(
            admitted + folded,
            20,
            "every event is either shown or counted: {lines:?}"
        );
        let before = lines.len();

        driver
            .handle()
            .push(peer_note(
                "deadbeef",
                "after the flood",
                Some(model_note("after")),
            ))
            .expect("queued");
        wait_until("the peer's next line", || {
            sink.lines()
                .iter()
                .any(|line| line == "[mesh:message] after the flood")
        })
        .await;
        assert_eq!(sink.lines().len(), before + 1, "{:?}", sink.lines());
        let note = wait_for_note(&ctx, |note| note.id().unwrap() == "after").await;
        assert_eq!(note.channel().unwrap(), Channel::Mesh);
        driver.stop().await;
    }

    /// Events lost to a full driver queue are reported at the prompt with the next
    /// summary tick, and the count starts over so each tick reports its own.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn overflow_counted_while_running_is_reported_at_the_next_tick() {
        const DROPPED: usize = 3;
        let ctx = test_ctx(None);
        let sink = install_sink(&ctx);
        let driver = start_driver(&ctx);

        driver.handle.overflow.fetch_add(DROPPED, Ordering::AcqRel);
        driver
            .handle()
            .push(note("after the flood", None))
            .expect("queued");

        let expected = format!("[mesh] ({DROPPED} events dropped on a full queue)");
        wait_until("the overflow line", || {
            sink.lines().iter().any(|line| line == &expected)
        })
        .await;
        assert_eq!(driver.handle().overflow(), 0, "the tick resets the count");
        sleep(IDLE_COALESCE_TICK + IDLE_LOCK_RETRY_TICK).await;
        assert_eq!(
            sink.lines()
                .iter()
                .filter(|line| line.contains("dropped on a full queue"))
                .count(),
            1,
            "{:?}",
            sink.lines()
        );
        driver.stop().await;
    }

    /// A flood from more peers than the coalescer names produces at most
    /// `IDLE_COALESCE_MAX_PEERS + 1` summary lines per tick, admits exactly one burst past
    /// the shared bucket, and accounts for every event either shown or counted. Only the
    /// admitted burst reaches the model.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_flood_from_many_peers_is_capped_to_named_plus_one_summary_lines() {
        const PEERS: usize = IDLE_COALESCE_MAX_PEERS + 2;
        const PER_PEER: usize = 7;
        let ctx = test_ctx(None);
        let queue = Arc::clone(&ctx.try_read().unwrap().notification_queue);
        let sink = install_sink(&ctx);
        let driver = start_driver(&ctx);

        for p in 0..PEERS {
            let peer = format!("{p:08x}");
            for i in 0..PER_PEER {
                driver
                    .handle()
                    .push(peer_note(
                        &peer,
                        &format!("{peer} {i}"),
                        Some(model_note(&peer)),
                    ))
                    .expect("queued");
            }
        }

        wait_until("the others summary line", || {
            sink.lines()
                .iter()
                .any(|line| line.contains(" other sessions)"))
        })
        .await;
        // Give the tick a chance to emit anything beyond the cap before counting.
        sleep(IDLE_COALESCE_TICK / 4).await;

        let lines = sink.lines();
        let summaries: Vec<&String> = lines
            .iter()
            .filter(|line| line.starts_with("[mesh] (") && line.contains(" more from "))
            .collect();
        assert!(
            summaries.len() <= IDLE_COALESCE_MAX_PEERS + 1,
            "summary lines per tick are capped at named + 1: {summaries:?}"
        );
        assert_eq!(
            summaries
                .iter()
                .filter(|line| line.contains(" other sessions)"))
                .count(),
            1,
            "exactly one closing line for the peers past the named cap: {summaries:?}"
        );
        let admitted = lines.len() - summaries.len();
        assert_eq!(
            admitted, IDLE_NOTIFY_BURST as usize,
            "one burst is admitted past the shared bucket: {lines:?}"
        );
        let folded: usize = summaries
            .iter()
            .filter_map(|line| line.strip_prefix("[mesh] ("))
            .filter_map(|rest| rest.split(' ').next()?.parse::<usize>().ok())
            .sum();
        assert_eq!(
            folded + admitted,
            PEERS * PER_PEER,
            "every event is shown or counted"
        );

        let model_notes = queue.drain();
        let note_ids: Vec<&str> = model_notes.iter().map(|n| n.id().unwrap()).collect();
        assert_eq!(
            note_ids,
            ["00000000"],
            "the admitted burst is one peer's, folded into one entry: {note_ids:?}"
        );
        assert_eq!(
            model_notes[0].count(),
            IDLE_NOTIFY_BURST as usize,
            "only admitted peer notes keep their model note"
        );
        driver.stop().await;
    }

    /// The automatic propagation fetch against a fake node, driven from the slot the way
    /// `.mesh on` and `.mesh off` drive it. Unix-only with the loopback fixtures.
    #[cfg(unix)]
    mod sync {
        use super::*;
        use crate::config::{AppConfig, MeshConfig};
        use crate::mesh::MeshSlot;
        use crate::mesh::idle::PROPAGATION_SYNC_SHORT_RETRY;
        use crate::mesh::test_support::{FakeNode, StartedRuntime, started_runtime_on};
        use rmpv::Value;
        use rns_transport::iface::tcp_server::TcpServer;
        use tokio::time::timeout;

        /// Ceiling on one fetch over loopback: a link, an identify and a round.
        const FETCH_TIMEOUT: Duration = Duration::from_secs(15);

        fn sync_ctx(interval_secs: u64) -> Arc<RwLock<RequestContext>> {
            ctx_for(MeshConfig {
                propagation_sync_interval_secs: interval_secs,
                ..MeshConfig::default()
            })
        }

        fn ctx_for(mesh: MeshConfig) -> Arc<RwLock<RequestContext>> {
            let mut app = AppState::test_default();
            app.config = Arc::new(AppConfig {
                mesh,
                ..AppConfig::default()
            });
            Arc::new(RwLock::new(RequestContext::new(
                Arc::new(app),
                WorkingMode::Cmd,
            )))
        }

        fn slot(ctx: &Arc<RwLock<RequestContext>>) -> Arc<MeshSlot> {
            Arc::clone(&ctx.try_read().unwrap().app.mesh)
        }

        /// A runtime joined to a fake node that has announced itself, with the node filed.
        async fn runtime_with_node(tag: &str) -> (FakeNode, StartedRuntime) {
            // A `MeshRuntime` joins with `TcpClient`'s default MTU, so the fake matches it.
            let fake = FakeNode::listen_with_mtu(TcpServer::DEFAULT_CLIENT_MTU).await;
            let started = started_runtime_on(tag, fake.listener.port).await;
            fake.announce().await;
            let runtime = started.runtime.clone();
            wait_until("the runtime to file the propagation node", || {
                runtime.propagation_nodes().select().is_ok()
            })
            .await;
            (fake, started)
        }

        async fn wait_for_rounds(fake: &FakeNode, count: usize, within: Duration) {
            let deadline = tokio::time::Instant::now() + within;
            while fake.script.seen().len() < count {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "timed out waiting for {count} /get rounds; saw {}",
                    fake.script.seen().len()
                );
                sleep(POLL).await;
            }
        }

        fn propagation_lines(sink: &RecordingSink) -> Vec<String> {
            sink.lines()
                .into_iter()
                .filter(|line| line.starts_with("[mesh:propagation]"))
                .collect()
        }

        async fn tear_down(
            driver: IdleDriver,
            slot: &MeshSlot,
            started: StartedRuntime,
            fake: FakeNode,
        ) {
            driver.stop().await;
            slot.stop().await.unwrap();
            started.relay_handle.abort();
            fake.stop().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn installing_the_node_starts_a_sync_and_the_interval_runs_the_next_one() {
            let ctx = sync_ctx(1);
            let sink = install_sink(&ctx);
            let driver = start_driver(&ctx);
            let (fake, started) = runtime_with_node("idle-sync-interval").await;
            fake.script
                .reply_with([Value::Array(vec![]), Value::Array(vec![])]);

            slot(&ctx).install(started.runtime.clone()).unwrap();

            wait_for_rounds(&fake, 1, FETCH_TIMEOUT).await;
            wait_for_rounds(&fake, 2, FETCH_TIMEOUT).await;
            assert!(
                propagation_lines(&sink).is_empty(),
                "a fetch that received nothing says nothing: {:?}",
                sink.lines()
            );
            tear_down(driver, &slot(&ctx), started, fake).await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_zero_interval_never_fetches_automatically() {
            let ctx = sync_ctx(0);
            let driver = start_driver(&ctx);
            let (fake, started) = runtime_with_node("idle-sync-zero").await;

            slot(&ctx).install(started.runtime.clone()).unwrap();

            sleep(Duration::from_millis(1500)).await;
            assert!(
                fake.script.seen().is_empty(),
                "nothing is fetched on its own with a zero interval"
            );
            fake.script.reply_with([Value::Array(vec![])]);
            let report = timeout(
                FETCH_TIMEOUT,
                started.runtime.fetch_propagated(&LoggingInboundSink),
            )
            .await
            .expect("a manual fetch finishes within FETCH_TIMEOUT")
            .unwrap();
            assert_eq!(report.node, fake.hex());
            assert_eq!(fake.script.seen().len(), 1);
            tear_down(driver, &slot(&ctx), started, fake).await;
        }

        /// A fetch identifies the node to the propagation node, so a node whose operator
        /// chose not to announce is never identified on its own; `.mesh messaging sync` still
        /// is.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_node_that_does_not_announce_never_fetches_automatically() {
            let ctx = ctx_for(MeshConfig {
                announce: false,
                propagation_sync_interval_secs: 1,
                ..MeshConfig::default()
            });
            let driver = start_driver(&ctx);
            let (fake, started) = runtime_with_node("idle-sync-quiet").await;

            slot(&ctx).install(started.runtime.clone()).unwrap();

            sleep(Duration::from_millis(1500)).await;
            assert!(
                fake.script.seen().is_empty(),
                "nothing is fetched on its own while announce is false"
            );
            fake.script.reply_with([Value::Array(vec![])]);
            let report = timeout(
                FETCH_TIMEOUT,
                started.runtime.fetch_propagated(&LoggingInboundSink),
            )
            .await
            .expect("a manual fetch finishes within FETCH_TIMEOUT")
            .unwrap();
            assert_eq!(report.node, fake.hex());
            assert_eq!(fake.script.seen().len(), 1);
            tear_down(driver, &slot(&ctx), started, fake).await;
        }

        /// The loop is built on a one-slot queue already holding a note, so the install's
        /// `SyncNow` is refused by the queue; the flag it leaves behind starts the fetch
        /// when the loop wakes, and the refusal is not counted as a dropped peer event.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_sync_request_that_misses_the_queue_still_starts_a_fetch() {
            let ctx = sync_ctx(3600);
            let app = Arc::clone(&ctx.try_read().unwrap().app);
            let (fake, started) = runtime_with_node("idle-sync-lost-request").await;
            fake.script.reply_with([Value::Array(vec![])]);
            let (tx, rx) = mpsc::channel(1);
            let handle = IdleHandle::new(tx);
            app.mesh
                .set_idle(Arc::new(handle.clone()) as Arc<dyn IdleSink>);
            assert!(app.mesh.push_idle(note("fills the queue", None)));

            app.mesh.install(started.runtime.clone()).unwrap();

            assert!(handle.sync_requested.load(Ordering::Acquire));
            assert_eq!(
                handle.overflow(),
                0,
                "a lost sync request is not a peer event"
            );
            let cancel = CancellationToken::new();
            let driver_loop = tokio::spawn(
                DriverLoop::new(
                    Arc::clone(&ctx),
                    Arc::clone(&app),
                    rx,
                    Arc::clone(&handle.overflow),
                    Arc::clone(&handle.sync_requested),
                    cancel.clone(),
                    None,
                )
                .run(),
            );

            wait_for_rounds(&fake, 1, FETCH_TIMEOUT).await;
            assert!(
                !handle.sync_requested.load(Ordering::Acquire),
                "the loop consumes the flag it acted on"
            );
            cancel.cancel();
            if let Some(task) = driver_loop.await.unwrap() {
                let _ = task.await;
            }
            app.mesh.stop().await.unwrap();
            started.relay_handle.abort();
            fake.stop().await;
        }

        /// The install's `SyncNow` queues behind notes the loop is still working through,
        /// so it is acted on from the queue once the loop gets to it; nothing else asks
        /// for the same fetch, and no second one follows the first.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_sync_request_is_started_once_even_when_the_loop_is_busy() {
            let ctx = sync_ctx(3600);
            let app = Arc::clone(&ctx.try_read().unwrap().app);
            let driver = start_driver(&ctx);
            let (fake, started) = runtime_with_node("idle-sync-once").await;
            fake.script.reply_with([Value::Array(vec![])]);
            for index in 0..8 {
                assert!(app.mesh.push_idle(note(&format!("note {index}"), None)));
            }

            app.mesh.install(started.runtime.clone()).unwrap();

            wait_for_rounds(&fake, 1, FETCH_TIMEOUT).await;
            sleep(Duration::from_millis(1500)).await;
            assert_eq!(
                fake.script.seen().len(),
                1,
                "one request, one fetch: the queue delivers it and the flag is not also set"
            );
            tear_down(driver, &slot(&ctx), started, fake).await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_sync_that_arrives_before_any_node_is_heard_is_retried_when_one_announces() {
            let ctx = sync_ctx(1);
            let driver = start_driver(&ctx);
            let fake = FakeNode::listen_with_mtu(TcpServer::DEFAULT_CLIENT_MTU).await;
            let started = started_runtime_on("idle-sync-no-node", fake.listener.port).await;
            fake.script.reply_with([Value::Array(vec![])]);

            slot(&ctx).install(started.runtime.clone()).unwrap();
            sleep(Duration::from_millis(500)).await;
            assert!(
                fake.script.seen().is_empty(),
                "nothing to fetch from before a node announces"
            );

            fake.announce().await;
            let runtime = started.runtime.clone();
            wait_until("the runtime to file the propagation node", || {
                runtime.propagation_nodes().select().is_ok()
            })
            .await;
            // The retry waits the shorter of the 1 s interval and the 15 s no-node retry,
            // so a ceiling under 15 s proves the interval won.
            assert!(PROPAGATION_SYNC_SHORT_RETRY > TEST_TIMEOUT);
            wait_for_rounds(&fake, 1, TEST_TIMEOUT).await;
            tear_down(driver, &slot(&ctx), started, fake).await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn stopping_the_mesh_ends_the_schedule() {
            let ctx = sync_ctx(1);
            let driver = start_driver(&ctx);
            let (fake, started) = runtime_with_node("idle-sync-stop").await;
            fake.script.reply_with([Value::Array(vec![])]);

            slot(&ctx).install(started.runtime.clone()).unwrap();
            wait_for_rounds(&fake, 1, FETCH_TIMEOUT).await;

            assert!(slot(&ctx).stop().await.unwrap());
            let rounds = fake.script.seen().len();
            sleep(Duration::from_millis(2500)).await;
            assert_eq!(
                fake.script.seen().len(),
                rounds,
                "no fetch runs once the node is off"
            );
            driver.stop().await;
            started.relay_handle.abort();
            fake.stop().await;
        }

        /// `.mesh off` while a fetch is parked on a silent node: the fetch ends after the
        /// slot is already empty, and its outcome must not re-arm the 1 s interval.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn stopping_the_mesh_during_a_fetch_arms_nothing_afterwards() {
            let ctx = sync_ctx(1);
            let driver = start_driver(&ctx);
            let (fake, started) = runtime_with_node("idle-sync-stop-in-flight").await;

            slot(&ctx).install(started.runtime.clone()).unwrap();
            wait_for_rounds(&fake, 1, FETCH_TIMEOUT).await;

            assert!(
                timeout(FETCH_TIMEOUT, slot(&ctx).stop())
                    .await
                    .expect("stopping the slot does not wait on the parked fetch")
                    .unwrap()
            );
            sleep(Duration::from_millis(2500)).await;
            assert_eq!(
                fake.script.seen().len(),
                1,
                "the fetch cut short by .mesh off arms no follow-up"
            );
            driver.stop().await;
            started.relay_handle.abort();
            fake.stop().await;
        }

        /// The `.mesh off` / `.mesh on` cycle: leaving the mesh disarms the schedule with
        /// nothing owed; the next install asks again on its own, so a rejoined node gets
        /// its join-time fetch without `.mesh messaging sync`, and a fetch that receives nothing
        /// stays silent across both joins.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn rejoining_after_mesh_off_starts_the_join_time_sync_again() {
            let ctx = sync_ctx(3600);
            let sink = install_sink(&ctx);
            let driver = start_driver(&ctx);
            let (fake, started) = runtime_with_node("idle-sync-rejoin-1").await;
            fake.script
                .reply_with([Value::Array(vec![]), Value::Array(vec![])]);

            slot(&ctx).install(started.runtime.clone()).unwrap();
            wait_for_rounds(&fake, 1, FETCH_TIMEOUT).await;

            assert!(slot(&ctx).stop().await.unwrap());
            started.relay_handle.abort();
            sleep(Duration::from_millis(500)).await;
            assert_eq!(
                fake.script.seen().len(),
                1,
                "an hour-long interval fires nothing while the node is off"
            );

            let rejoined = started_runtime_on("idle-sync-rejoin-2", fake.listener.port).await;
            fake.announce().await;
            let runtime = rejoined.runtime.clone();
            wait_until("the rejoined runtime to file the propagation node", || {
                runtime.propagation_nodes().select().is_ok()
            })
            .await;
            slot(&ctx).install(rejoined.runtime.clone()).unwrap();

            wait_for_rounds(&fake, 2, FETCH_TIMEOUT).await;
            assert!(
                propagation_lines(&sink).is_empty(),
                "two empty fetches say nothing: {:?}",
                sink.lines()
            );
            tear_down(driver, &slot(&ctx), rejoined, fake).await;
        }
    }
}
