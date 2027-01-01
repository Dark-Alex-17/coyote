use super::*;
use crate::config::mesh_envoy::EscalatedTo;
use crate::mesh::file_share::{FetchReply, InputFetcher};
use crate::mesh::message::{Filing, Followup, ReplySender, WorkInbox, WorkRequester};
use crate::mesh::notify::{
    work_requester_accepted, work_requester_answered, work_requester_failed,
    work_requester_progress, work_requester_refused,
};
use crate::mesh::people::WHO_MAX_CHARS;
use crate::mesh::steering::review::{self, note_steer_dismissed, note_steer_settled};
use crate::mesh::steering::{Eligibility, Policy, SteerRef};
use crate::mesh::wire_path::WirePath;
use crate::mesh::work::constants::WORK_PROFILE_MAX_CHARS;
use crate::mesh::work::fields::{AcceptedFields, FailureReason, ProgressFields};
use crate::mesh::work::profile::ProfileSet;
use crate::repl::mesh::JoinedNode;
use async_trait::async_trait;
use futures_util::FutureExt;
use std::task::{Poll, ready};
use tokio::task::JoinError;

/// Where a slot's human-facing lines go: `current`, which starts as `default`, the
/// `stderr` sink. `default` is kept so a cleared notifier goes back to the very same
/// sink and a test can tell it apart from an installed one by pointer.
pub(super) struct Notifier {
    pub(super) stderr: Arc<StderrNotifier>,
    default: Arc<Arc<dyn NotificationSink>>,
    current: ArcSwap<Arc<dyn NotificationSink>>,
}

impl Default for Notifier {
    fn default() -> Self {
        let stderr = Arc::new(StderrNotifier::new(LivePrefix::default()));
        let default = Arc::new(Arc::clone(&stderr) as Arc<dyn NotificationSink>);
        Self {
            stderr,
            current: ArcSwap::new(Arc::clone(&default)),
            default,
        }
    }
}

/// A steer held out of `open_steers` by `MeshSlot::steer_announcing`, announced when
/// dropped, so every way the filing ends (an error, a cancelled or panicking task
/// included) lets the steer open.
#[must_use = "dropping the guard opens the steer at once"]
pub(crate) struct SteerAnnouncing<'a> {
    slot: &'a MeshSlot,
    id: String,
}

impl Drop for SteerAnnouncing<'_> {
    fn drop(&mut self) {
        self.slot.steer_announced(&self.id);
    }
}

/// A join started on a task by `MeshSlot::begin_join`, until a request boundary takes
/// its result.
enum ParkedJoin {
    Running(JoinHandle<Result<JoinedNode>>),
    Finished(Result<JoinedNode>),
}

fn join_result(joined: Result<Result<JoinedNode>, JoinError>) -> Result<JoinedNode> {
    joined.context("The mesh join stopped before it finished")?
}

/// The process-wide home of the running node. Empty until the mesh is turned on; shared by
/// every `AppState` clone so replacing the config never detaches the runtime.
///
/// The snapshot, the live values overlaid on it, the brief and the progress-point
/// deferral live in `brief_board`; see `BriefBoard`.
///
/// The notifier slot is where lines meant for the person at the keyboard go, filled by
/// whichever front end owns the terminal so mesh code never needs to know which one is
/// running, and holding a stderr sink until one does. The idle slot is where events that
/// also concern the model go, filled by the interactive REPL's idle-time driver. Without
/// one, `push_idle` keeps the human line and drops the model's copy, since a headless run
/// has no transcript for it to reach.
///
/// Peer messages land in `peer_inbox` for the model to read on its next `mesh__check_inbox`,
/// with a note in `model_notes` so it knows to look; replies to questions this node asked
/// are matched in `correlations` first. With an envoy attached, messages and questions
/// go to it instead of the inbox; the questions it escalates to the person at the
/// keyboard wait in `inbound`, a per-instance file like `correlations`' store.
///
/// `limits` holds each peer's hourly windows and in-flight envoy runs. It belongs to the
/// slot rather than the node so a `.mesh off`/`.mesh on` does not hand a flooding peer
/// a fresh window; `install` configures it from the node's config.
///
/// The envoy, the window of bodies handed to it, the store-and-forward messages parked
/// for it and the marks of this node's own inbox entries live in `envoy_delivery`; see
/// `EnvoyDelivery`. `this` is the slot's own handle, set the first time it is asked to
/// watch releases: a sender's run giving its place back schedules the next of its
/// parked messages through it.
///
/// `command_prefix()` is the session's configured prefix, kept in step with the config by
/// whoever writes it, so every line printed for the human shows command hints the way
/// the human types them. The stderr sink holds it, so its lines follow it too.
///
/// `digest_hook` is who may regenerate the digest after a progress point captures a
/// snapshot; only the interactive REPL installs a hook.
///
/// `work_offer` is the profiles this node offers to the holders of a work grant; work is
/// enabled while it is set, and only the worker sets it.
///
/// `work` is the worker's work inbox, which tasks and cancel notices go to; every other
/// mode leaves it empty and refuses a task.
///
/// `progress_without_node` lets a test slot take progress points with no node running.
#[derive(Default)]
pub(crate) struct MeshSlot {
    inner: RwLock<Option<Arc<MeshRuntime>>>,
    brief_board: BriefBoard,
    pub(super) envoy_delivery: EnvoyDelivery,
    pub(super) notifier: Notifier,
    idle: ArcSwapOption<Arc<dyn IdleSink>>,
    this: OnceLock<Weak<MeshSlot>>,
    hooks: MeshHooks,
    limits: Arc<PeerLimits>,
    peer_inbox: PeerInbox,
    correlations: Correlations,
    model_notes: ModelNotes,
    pub(super) inbound: parking_lot::Mutex<Option<Arc<InboundStore>>>,
    /// Who in this process closed which filed question, so a close that loses can say
    /// who won.
    closes: SharedCloseLog,
    /// Ids of filed steers whose sender has not yet been sent the `escalated` reply;
    /// `open_steers` leaves them out, so the sender hears its steer was filed before
    /// the model can answer it.
    unannounced_steers: parking_lot::Mutex<HashSet<String>>,
    /// A farewell for this session's own destination was ignored and logged, once per slot.
    own_farewell_told: AtomicBool,
    digest_hook: ArcSwapOption<Arc<dyn MeshDigestHook>>,
    work_offer: ArcSwapOption<ProfileSet>,
    work: ArcSwapOption<Arc<dyn WorkInbox>>,
    join: parking_lot::Mutex<Option<ParkedJoin>>,
    #[cfg(test)]
    progress_without_node: bool,
    #[cfg(test)]
    envoy_memory_override: ArcSwapOption<EnvoySessions>,
}

impl MeshSlot {
    #[cfg(test)]
    pub(crate) fn without_node_gate() -> Self {
        Self {
            progress_without_node: true,
            ..Self::default()
        }
    }

    pub(crate) fn get(&self) -> Option<Arc<MeshRuntime>> {
        self.inner.read().clone()
    }

    /// Whether a progress point has anyone to publish for. Without a running node no
    /// peer can read the snapshot, so the capture and its timer are skipped.
    pub(crate) fn takes_progress_points(&self) -> bool {
        #[cfg(test)]
        if self.progress_without_node {
            return true;
        }
        self.get().is_some()
    }

    pub(crate) fn command_prefix(&self) -> &LivePrefix {
        self.notifier.stderr.prefix()
    }

    pub(crate) fn limits(&self) -> &Arc<PeerLimits> {
        &self.limits
    }

    /// The envoy's conversation memory of the instance the node serves; `None` while
    /// the mesh is off or `mesh.envoy_memory` is disabled. Looked up per run, never
    /// kept: a re-key swaps the node's store.
    pub(crate) fn envoy_memory(&self) -> Option<Arc<EnvoySessions>> {
        #[cfg(test)]
        if let Some(store) = self.envoy_memory_override.load_full() {
            return Some(store);
        }
        self.get().and_then(|runtime| runtime.envoy_memory())
    }

    /// Gives a slot with no node an envoy memory, so a run that resumes a peer's
    /// thread can be tested without a runtime to `install`.
    #[cfg(test)]
    pub(crate) fn set_envoy_memory_for_tests(&self, store: Arc<EnvoySessions>) {
        self.envoy_memory_override.store(Some(store));
    }

    /// Refuses while a node is already running, and for nothing else: two nodes in one
    /// process would fight over the same instance lock and identity. Installing puts this
    /// slot behind the node's `/status`, `/message`, `/list`, `/fetch` and `/access`
    /// providers, knock gate and peer and access surfaces, held weakly since the slot owns
    /// the node. The questions the node's instance left pending on disk are adopted
    /// before the `/message` provider is registered, so a reply admitted in between still
    /// finds its question; a pending file this Coyote cannot read is logged with its
    /// remedy and the node serves with none pending, a late reply landing as an ordinary
    /// message. A knock the gate admits between `MeshRuntime::start` and this call is
    /// cached but not surfaced, and not marked as surfaced either, so a repeat from that
    /// identity still earns its one line. The caller refreshes the session's tool catalog
    /// once this returns, since the `mesh__*` tools are declared only while a node is on.
    /// The interface watcher is spawned here, so this must run inside a tokio runtime; an
    /// interface event sent between `MeshRuntime::start` and this call waits in the
    /// stream `start` subscribed, and the watcher reads it first.
    pub(crate) fn install(self: &Arc<Self>, runtime: Arc<MeshRuntime>) -> Result<()> {
        if self.get().is_some() {
            bail!(MESH_ALREADY_ON);
        }
        let InstanceQuestions {
            store,
            inbound,
            pending,
        } = InstanceScope::new(runtime.cache_dir(), &runtime.current_instance_id())
            .open_questions();
        // Nothing may `.await` while this guard is held: the status handler reads the same
        // lock for the display name.
        let mut slot = self.inner.write();
        if slot.is_some() {
            bail!(MESH_ALREADY_ON);
        }
        self.correlations.adopt(store, pending);
        *self.inbound.lock() = Some(Arc::new(inbound));
        self.limits.configure(runtime.peer_limits());
        let source = Arc::downgrade(self) as Weak<dyn CardSource>;
        runtime
            .dispatcher()
            .register(STATUS_PATH, Arc::new(StatusHandler::new(source)))?;
        let surface = Arc::downgrade(self) as Weak<dyn PeerSurface>;
        runtime.dispatcher().register(
            MESSAGE_PATH,
            Arc::new(PeerMessageHandler::new(surface.clone())),
        )?;
        let shares = Arc::downgrade(self) as Weak<dyn ShareSource>;
        runtime
            .dispatcher()
            .register(LIST_PATH, Arc::new(ListHandler::new(shares.clone())))?;
        runtime
            .dispatcher()
            .register(FETCH_PATH, Arc::new(FetchHandler::new(shares)))?;
        let access = Arc::downgrade(self) as Weak<dyn AccessSurface>;
        runtime
            .dispatcher()
            .register(ACCESS_PATH, Arc::new(AccessHandler::new(access.clone())))?;
        runtime.attach_peer_surface(surface);
        runtime.attach_access_surface(access);
        runtime
            .knock_gate()
            .attach(Arc::downgrade(self) as Weak<dyn KnockSurface>);
        runtime
            .trust()
            .attach_surface(Arc::downgrade(self) as Weak<dyn KnockSurface>);
        runtime
            .trust()
            .attach_presence(Arc::downgrade(&runtime.peers()) as Weak<dyn InstancePresence>);
        // A node started on its own handle takes the slot's sink, so what it fires
        // reaches the same place as what the slot fires.
        if !self.hooks.same_handle(runtime.hooks())
            && let Some(sink) = self.hooks.current()
        {
            runtime.hooks().set(sink);
        }
        let facts = node_facts(&runtime);
        *slot = Some(runtime.clone());
        // Fired outside the lock: the sink is not the slot's to trust with it.
        drop(slot);
        self.hooks.fire(MeshEvent::Started(facts));
        if !runtime.watched_interfaces().is_empty() {
            runtime.register_task(tokio::spawn(watch_interfaces(
                Arc::downgrade(self),
                Arc::downgrade(&runtime),
                runtime.cancellation_token(),
            )));
        }
        {
            let (joined, cancel) = (Arc::downgrade(&runtime), runtime.cancellation_token());
            runtime.register_task(tokio::spawn(async move {
                let Some(runtime) = joined.upgrade() else {
                    return;
                };
                tokio::select! {
                    () = cancel.cancelled() => {}
                    () = runtime.read_rnsd_once() => {}
                }
            }));
        }
        runtime.register_task(tokio::spawn(sweep_pending(
            Arc::downgrade(self),
            runtime.cancellation_token(),
        )));
        self.request_sync();
        // `install` cannot wait on the transport lock the round needs, so a task starts it.
        runtime.register_task(tokio::spawn(ask_for_configured_nodes(
            Arc::downgrade(self),
            Arc::downgrade(&runtime),
            runtime.cancellation_token(),
            CONFIGURED_NODE_ASK_GAP,
        )));
        Ok(())
    }

    /// Takes the node out of the slot and shuts it down; its pending questions stay on
    /// disk for the next install of that instance. First, while the node is still in the
    /// slot, every trusted peer that has not left is told it is leaving
    /// (`MeshRuntime::send_farewell`, bounded by `FAREWELL_BUDGET`); every way of stopping
    /// comes through here, so each says goodbye once. Detaching before the shutdown grace
    /// means a reply served during the grace lands as an ordinary message and its question
    /// stays open on disk, which is the price of never writing a stopped node's file. An
    /// envoy run in flight is cut short, since its reply would go out through the node
    /// being stopped. `Ok(false)` when nothing was running. The caller refreshes the
    /// session's tool catalog afterwards so the `mesh__*` tools go with the node. The
    /// session note goes too, since it was written for the node being stopped.
    pub(crate) async fn stop(&self) -> Result<bool> {
        if let Some(runtime) = self.get() {
            runtime.send_farewell().await;
        }
        let taken = self.inner.write().take();
        self.set_session_note(None);
        match taken {
            Some(runtime) => {
                if let Some(envoy) = self.envoy_delivery.envoy() {
                    envoy.interrupt();
                }
                self.file_held(HeldEnd::NodeOff);
                self.correlations.detach_store();
                self.inbound.lock().take();
                let facts = node_facts(&runtime);
                let shutdown = runtime.shutdown().await;
                self.hooks.fire(MeshEvent::Stopped(facts));
                shutdown?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Parks a join running on a task, for `take_joined` to hand to the next request
    /// boundary; the task installs the node in this slot itself. A join still running
    /// from before is aborted, since nothing could take its result any more; a finished
    /// one nobody took is dropped.
    pub(crate) fn begin_join(&self, task: JoinHandle<Result<JoinedNode>>) {
        let replaced = self.join.lock().replace(ParkedJoin::Running(task));
        if let Some(ParkedJoin::Running(stale)) = replaced {
            stale.abort();
        }
    }

    /// The parked join's result once its task has finished, handed out once; `None`
    /// while it runs or when nothing is parked. A task that panicked or was aborted
    /// comes back as an error. Never waits.
    pub(crate) fn take_joined(&self) -> Option<Result<JoinedNode>> {
        let mut parked = self.join.lock();
        match parked.take()? {
            ParkedJoin::Finished(result) => Some(result),
            ParkedJoin::Running(mut task) if task.is_finished() => {
                // A finished handle still reads as pending once the coop budget is spent.
                let result = (&mut task).now_or_never().map(join_result);
                if result.is_none() {
                    *parked = Some(ParkedJoin::Running(task));
                }
                result
            }
            running => {
                *parked = Some(running);
                None
            }
        }
    }

    /// Whether a join is parked that is still running or came up, so a request boundary
    /// will settle a node from it. A join parked as failed does not count.
    pub(crate) fn join_parked(&self) -> bool {
        matches!(
            self.join.lock().as_ref(),
            Some(ParkedJoin::Running(_) | ParkedJoin::Finished(Ok(_)))
        )
    }

    /// Waits up to `budget` for the parked join to finish. Past it the task is aborted
    /// and waited for, so the instance and identity locks it took are released before
    /// this returns, and the join is parked as failed. Either way the next
    /// `take_joined` has the result. The task is polled where it is parked, so dropping
    /// this future mid-wait leaves the join parked as it was, still running or already
    /// aborted, for a later `take_joined` or `await_join` to settle.
    pub(crate) async fn await_join(&self, budget: Duration) {
        if timeout(budget, self.settle_running_join(join_result))
            .await
            .is_ok()
        {
            return;
        }
        if let Some(ParkedJoin::Running(task)) = self.join.lock().as_ref() {
            task.abort();
        }
        self.settle_running_join(|joined| match joined {
            // It finished between the deadline and the abort.
            Ok(result) => result,
            Err(_) => Err(anyhow!(
                "The mesh join did not finish within {}s; this run goes on without the mesh.",
                budget.as_secs()
            )),
        })
        .await;
    }

    /// Resolves once no join is running, parking a running one's outcome, read through
    /// `settle`, as finished. The handle never leaves the slot, and it is swapped for its
    /// outcome under the same lock that saw it finish, so it is never polled again.
    async fn settle_running_join(
        &self,
        settle: impl Fn(Result<Result<JoinedNode>, JoinError>) -> Result<JoinedNode>,
    ) {
        std::future::poll_fn(|cx| {
            let mut parked = self.join.lock();
            let Some(ParkedJoin::Running(task)) = parked.as_mut() else {
                return Poll::Ready(());
            };
            let joined = ready!(task.poll_unpin(cx));
            *parked = Some(ParkedJoin::Finished(settle(joined)));
            Poll::Ready(())
        })
        .await;
    }

    /// Re-keys the running node for a forked session and binds the pending questions,
    /// grants, sent-threads list, card refusals and envoy memory to the fork's own files,
    /// since a fork must not collect, hand out, continue or read the original's; a no-op
    /// while the mesh is off. The fork's files are adopted before the node re-keys so a
    /// reply or fetch the fork's destination serves at once finds them, and a re-key that
    /// fails puts the original's back, since the original is what stays served. Questions
    /// peers escalated before the fork are copied into the fork's inbound file so
    /// `.mesh envoy answer` still finds them after the switch. A fork pending file this
    /// Coyote cannot read is logged and the fork starts with no questions pending, as
    /// `install` does; a fork grants, sent-threads or card-refusals file that cannot be
    /// opened refuses the re-key, as it would refuse `start`.
    pub(crate) async fn rekey(&self, rekey: ForkRekey) -> Result<()> {
        let Some(runtime) = self.get() else {
            return Ok(());
        };
        let now = SystemTime::now();
        // The carry copies only live rows, so an expired one left in the original's
        // file would never be announced once the slot serves the fork's. The sweep and
        // the carries share one reading of the clock so no row can cross `PENDING_TTL`
        // between them and be neither pruned nor carried.
        self.sweep_expired_pending(now);
        let fork = InstanceScope::new(runtime.cache_dir(), &rekey.fork_instance_id);
        let InstanceQuestions {
            store,
            inbound,
            pending,
        } = fork.open_questions();
        self.correlations.adopt(store, pending);
        let fork_inbound = Arc::new(inbound);
        let current_inbound = self.inbound.lock().clone();
        let carry = || {
            let Some(current) = &current_inbound else {
                return;
            };
            match fork_inbound.adopt_from(current, now) {
                Ok(adopted) => self.announce_expired(adopted.displaced),
                Err(err) => warn!(
                    "Mesh questions escalated before the fork could not be carried into it, so `.mesh envoy answer` will not find them: {}",
                    redact_hashes(&format!("{err:#}"))
                ),
            }
        };
        carry();
        *self.inbound.lock() = Some(Arc::clone(&fork_inbound));
        // A record filed into the old store between the first carry and the swap would
        // otherwise be lost; adoption is by id, so repeating it is harmless.
        carry();
        let mut rebinding = fork.rebinding(&runtime);
        let rekeyed = match rebinding
            .rebind_grants(SystemTime::now())
            .and_then(|()| rebinding.rebind_sent_threads())
            .and_then(|()| rebinding.rebind_card_cadence())
        {
            Ok(()) => {
                rebinding.rebind_envoy_memory();
                runtime.rekey(rekey).await
            }
            Err(err) => Err(err),
        };
        if rekeyed.is_err() {
            self.roll_back_rekey(&runtime, rebinding);
        } else {
            // Only a re-key that took hands the node to the fork; after a failed one the
            // original still serves and its parked messages run as before.
            self.file_held(HeldEnd::Rekeyed);
        }
        rekeyed
    }

    /// Puts the slot back on the instance the runtime still serves after a refused
    /// re-key: its questions re-read from disk first, then the stores the fork rebind
    /// took.
    fn roll_back_rekey(&self, runtime: &MeshRuntime, mut rebinding: Rebinding<'_>) {
        let InstanceQuestions {
            store,
            inbound,
            pending,
        } = InstanceScope::new(runtime.cache_dir(), &runtime.current_instance_id())
            .open_questions();
        self.correlations.adopt(store, pending);
        *self.inbound.lock() = Some(Arc::new(inbound));
        // The original's stores were never closed, so putting them back cannot fail.
        rebinding.restore();
    }

    pub(crate) fn publish(&self, snapshot: MeshSnapshot) {
        self.brief_board.publish(snapshot, self);
    }

    pub(crate) fn snapshot(&self) -> Option<Arc<MeshSnapshot>> {
        self.brief_board.snapshot()
    }

    pub(crate) fn progress_capture_due_at(&self, now: tokio::time::Instant) -> bool {
        self.brief_board.progress_capture_due_at(now)
    }

    /// Keeps `snapshot`, captured at a progress point that came too soon, for the timer
    /// task to publish when the interval since the last capture has passed. One task is
    /// armed at a time; a later deferral only replaces what it will publish. Without an
    /// async runtime there is no timer, and the next publish supersedes the snapshot.
    pub(crate) fn defer_progress(self: &Arc<Self>, snapshot: MeshSnapshot) {
        if !self.brief_board.defer_progress(snapshot) {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            self.brief_board.disarm_progress_timer();
            return;
        };
        let slot = Arc::clone(self);
        handle.spawn(async move {
            slot.brief_board
                .publish_deferred_progress(slot.as_ref())
                .await
        });
    }

    #[cfg(test)]
    pub(crate) fn rewind_progress_clock_for_tests(&self, by: Duration) {
        self.brief_board.rewind_progress_clock_for_tests(by);
    }

    #[cfg(test)]
    pub(crate) fn pending_progress_for_tests(&self) -> Option<MeshSnapshot> {
        self.brief_board.pending_progress_for_tests()
    }

    #[cfg(test)]
    pub(super) fn held_queue_free_for_tests(&self) -> bool {
        self.envoy_delivery.held.try_lock().is_some()
    }

    pub(crate) fn set_objective_override(&self, objective: Option<String>) {
        self.brief_board.set_objective_override(objective, self);
    }

    pub(crate) fn objective_override(&self) -> Option<Arc<String>> {
        self.brief_board.objective_override()
    }

    #[cfg(test)]
    pub(crate) fn publish_digest(&self, digest: Option<Digest>) {
        self.brief_board.publish_digest(digest, self);
    }

    pub(crate) fn digest(&self) -> Option<Arc<Digest>> {
        self.brief_board.digest()
    }

    pub(crate) fn digest_epoch(&self) -> u64 {
        self.brief_board.digest_epoch()
    }

    pub(crate) fn clear_digest_for_new_epoch(&self) -> u64 {
        self.brief_board.clear_digest_for_new_epoch(self)
    }

    pub(crate) fn publish_digest_at(&self, epoch: u64, digest: Digest) -> bool {
        self.brief_board
            .publish_digest_at(epoch, digest, self, &self.hooks)
    }

    pub(crate) fn set_user_brief(&self, text: Option<String>) {
        self.brief_board.set_user_brief(text, self, &self.hooks);
    }

    pub(crate) fn user_brief(&self) -> Option<Arc<String>> {
        self.brief_board.user_brief()
    }

    /// True when the stored note changed.
    pub(crate) fn set_session_note(&self, text: Option<String>) -> bool {
        self.brief_board.set_session_note(text, self, &self.hooks)
    }

    #[cfg(test)]
    pub(crate) fn session_note(&self) -> Option<Arc<String>> {
        self.brief_board.session_note()
    }

    pub(crate) fn brief(&self) -> Option<Arc<Brief>> {
        self.brief_board.brief()
    }

    pub(crate) fn reassemble_brief(&self) {
        self.brief_board.reassemble(self);
    }

    /// Installs where human-facing lines go. The interactive host installs its sink at
    /// start-up: the REPL its prompt printer, the full-screen UI a sink that writes to
    /// the log. Headless runs (`-e`, macros, the ACP server) install nothing and keep the
    /// slot's stderr sink.
    pub(crate) fn set_notifier(&self, sink: Arc<dyn NotificationSink>) {
        self.notifier.current.store(Arc::new(sink));
    }

    /// The interactive host (the REPL or the full-screen UI) calls this once its loop
    /// has exited. It puts the slot's stderr sink back, so a line notified during
    /// teardown goes to stderr. For the REPL that is because nobody drains its prompt
    /// printer any more; for the full-screen UI it is so the wind-down lines reach the
    /// exit work's captured stderr, printed on the restored terminal, instead of only
    /// the log.
    pub(crate) fn clear_notifier(&self) {
        self.notifier
            .current
            .store(Arc::clone(&self.notifier.default));
    }

    /// Installs who regenerates the digest at progress points. The interactive host
    /// (the REPL or the full-screen UI) installs its digest driver at start-up;
    /// headless runs and the ACP server never digest and install nothing.
    pub(crate) fn set_digest_hook(&self, hook: Arc<dyn MeshDigestHook>) {
        self.digest_hook.store(Some(Arc::new(hook)));
    }

    pub(crate) fn digest_hook(&self) -> Option<Arc<dyn MeshDigestHook>> {
        self.digest_hook.load_full().map(|hook| Arc::clone(&*hook))
    }

    /// The interactive host (the REPL or the full-screen UI) calls this as it exits,
    /// so the slot does not keep its driver alive.
    pub(crate) fn clear_digest_hook(&self) {
        self.digest_hook.store(None);
    }

    pub(crate) fn offer_work(&self, profiles: Arc<ProfileSet>) {
        self.work_offer.store(Some(profiles));
    }

    pub(crate) fn work_offer(&self) -> Option<Arc<ProfileSet>> {
        self.work_offer.load_full()
    }

    pub(crate) fn set_work_inbox(&self, inbox: Arc<dyn WorkInbox>) {
        self.work.store(Some(Arc::new(inbox)));
    }

    /// Renders once, then hands the lines to the current sink: the one the interactive
    /// host installed, or the slot's stderr sink, so headless modes still see them.
    pub(crate) fn notify(&self, note: Notification) {
        let rendered = note.render();
        self.notifier.current.load_full().notify(rendered);
    }

    pub(crate) fn set_idle(&self, sink: Arc<dyn IdleSink>) {
        self.idle.store(Some(Arc::new(sink)));
    }

    pub(crate) fn clear_idle(&self) {
        self.idle.store(None);
    }

    /// Asks the idle-time driver for a propagation fetch; without a driver nothing is
    /// fetched until `.mesh messaging sync`.
    pub(crate) fn request_sync(&self) {
        if let Some(sink) = self.idle.load_full() {
            sink.request_sync();
        }
    }

    /// Installs the envoy that answers inbound messages and questions. Its owner is the
    /// session that runs it, so the slot holds it behind a hook it can drop at any time.
    pub(crate) fn set_envoy(&self, sink: Arc<dyn EnvoySink>) {
        self.envoy_delivery.set_envoy(sink);
    }

    pub(crate) fn clear_envoy(&self) {
        self.envoy_delivery.clear_envoy(self, &self.hooks);
    }

    /// Installs who runs the `mesh.*` hooks, on this slot's handle and on the installed
    /// node's when that is a separate one, so this may come before or after `install`.
    pub(crate) fn set_hook_sink(&self, sink: Arc<dyn MeshHookSink>) {
        self.hooks.set(Arc::clone(&sink));
        if let Some(hooks) = self.separate_runtime_hooks() {
            hooks.set(sink);
        }
    }

    pub(crate) fn clear_hook_sink(&self) {
        self.hooks.clear();
        if let Some(hooks) = self.separate_runtime_hooks() {
            hooks.clear();
        }
    }

    fn separate_runtime_hooks(&self) -> Option<MeshHooks> {
        self.get()
            .map(|runtime| runtime.hooks().clone())
            .filter(|hooks| !hooks.same_handle(&self.hooks))
    }

    /// The handle to start a node with, so its events reach the sink installed here.
    pub(crate) fn hooks(&self) -> MeshHooks {
        self.hooks.clone()
    }

    #[cfg(all(test, unix))]
    pub(crate) fn envoy_attached(&self) -> bool {
        self.envoy_delivery.envoy.load().is_some()
    }

    #[cfg(test)]
    pub(crate) fn notifier_installed(&self) -> bool {
        !Arc::ptr_eq(&*self.notifier.current.load(), &self.notifier.default)
    }

    /// Hands an event to the idle-time driver. With no driver installed the human line
    /// goes out through `notify` and the model's copy is dropped, since there is no
    /// transcript to deliver it to. With a driver whose queue is full the whole event is
    /// dropped: the driver counts the overflow (reported at its next summary tick while it
    /// is running, logged once when it stops), and printing the line anyway would let a
    /// flood heavy enough to fill the queue skip the driver's rate limiter. `false` only
    /// for that drop.
    pub(crate) fn push_idle(&self, note: IdleNotify) -> bool {
        self.push_idle_marked(note, crate::mesh::idle::NoticeMark::Plain)
    }

    /// `push_idle` for the line saying the envoy put a peer's question to the human,
    /// with `answer` the command that answers it, if any. The line keeps that mark and
    /// the command on its way to the sink, which shows it as needing an answer; a driver
    /// neither folds nor rate-limits it.
    pub(crate) fn push_idle_escalation(
        &self,
        note: IdleNotify,
        answer: Option<NoticeText>,
    ) -> bool {
        self.push_idle_marked(note, crate::mesh::idle::NoticeMark::Escalation(answer))
    }

    /// `push_idle` for a line repeating what another line already put to the human.
    /// It reaches the sink marked log-only; a driver coalesces it as any other line.
    fn push_idle_log_only(&self, note: IdleNotify) -> bool {
        self.push_idle_marked(note, crate::mesh::idle::NoticeMark::LogOnly)
    }

    fn push_idle_marked(&self, note: IdleNotify, mark: crate::mesh::idle::NoticeMark) -> bool {
        match self.idle.load_full() {
            Some(sink) => sink.push_marked(note, mark).is_ok(),
            None => {
                self.notify(mark.apply(Notification::new(note.source, note.text)));
                true
            }
        }
    }

    pub(crate) fn peer_inbox(&self) -> &PeerInbox {
        &self.peer_inbox
    }

    pub(crate) fn correlations(&self) -> &Correlations {
        &self.correlations
    }

    /// The notes queued since the last take, for the model's next tool batch.
    pub(crate) fn take_model_notes(&self) -> Vec<SystemNotification> {
        self.model_notes.take()
    }

    /// The store of questions peers asked that the envoy escalated; `None` while the
    /// mesh is off.
    pub(crate) fn inbound_store(&self) -> Option<Arc<InboundStore>> {
        self.inbound.lock().clone()
    }

    /// Moves whenever the inbound store files, re-files, removes or prunes a record,
    /// and when a held-back steer is announced; 0 while the mesh is off. The epoch
    /// belongs to the store, so it starts again at 0 when the node restarts or re-keys
    /// onto a new store: a reader compares it only for change.
    pub(crate) fn steer_epoch(&self) -> u64 {
        self.inbound_store().map_or(0, |store| store.epoch())
    }

    /// Holds the steer about to be filed under `id` out of `open_steers` until the
    /// returned guard drops, whether or not the filing and the reply went through.
    pub(crate) fn steer_announcing(&self, id: &str) -> SteerAnnouncing<'_> {
        self.unannounced_steers.lock().insert(id.to_string());
        SteerAnnouncing {
            slot: self,
            id: id.to_string(),
        }
    }

    /// The `escalated` reply for the steer under `id` has been tried: the steer is open
    /// from here on. Moves the epoch only when `id` was held back.
    pub(crate) fn steer_announced(&self, id: &str) {
        let was_held = self.unannounced_steers.lock().remove(id);
        if was_held && let Some(store) = self.inbound_store() {
            store.bump_epoch();
        }
    }

    /// The filed steers the model may be shown, newest first: unexpired at `now`,
    /// announced, and from a sender the steering policy still finds eligible and whose
    /// origin still holds. Every route reads steers here, so none needs its own origin
    /// check. Whether the session can take a steer is the caller's to judge. A store
    /// that cannot be read shows none.
    pub(crate) fn open_steers(&self, now: SystemTime) -> Vec<SteerRef> {
        let Some(store) = self.inbound_store() else {
            return Vec::new();
        };
        let records = match store.list(now) {
            Ok(records) => records,
            Err(err) => {
                warn!(
                    "Mesh inbound store could not be read for open steers: {}",
                    redact_hashes(&format!("{err:#}"))
                );
                return Vec::new();
            }
        };
        // Read after the list: an id is held back before its steer is filed, so a row
        // the list returned is still held back here until it is announced.
        let unannounced = self.unannounced_steers.lock().clone();
        let policy = Policy::load(self);
        records
            .into_iter()
            .filter(|record| !unannounced.contains(&record.id))
            .filter(|record| {
                policy.eligibility(&record.peer_identity, &record.peer_destination)
                    == Eligibility::Eligible
            })
            .filter_map(|record| {
                let handle = record.steer.as_ref()?.handle.clone();
                Some(SteerRef { handle, record })
            })
            .filter(|steer| self.steer_origin_holds(&steer.record, now))
            .collect()
    }

    /// The threads the running instance has sent or received; `None` while the mesh is
    /// off.
    pub(crate) fn sent_threads(&self) -> Option<Arc<SentThreads>> {
        self.get().map(|runtime| runtime.sent_threads())
    }

    /// Records `thread` as one this instance sent or opened, so the tools accept it as a
    /// thread to continue.
    pub(crate) fn remember_sent_thread(&self, thread: &str) {
        self.remember_thread(|store| store.record_sent(thread));
    }

    /// A reply that names no thread inherits the answered message's when this node knows
    /// it: the filed inbound's thread when `.mesh envoy answer` still has it on record, the open
    /// question's when the reply answers one of ours. Otherwise the wire carries no thread
    /// and the receiver inherits from its own correlation, which knows the thread the ask
    /// was sent in where this node does not. A root message keeps `None` for the receiver
    /// to read as its id.
    pub(crate) fn inherit_reply_thread(
        &self,
        out: OutboundPeer,
    ) -> Result<OutboundPeer, SendError> {
        let Some(id) = out.in_reply_to.as_deref() else {
            return Ok(out);
        };
        if out.thread.is_some() {
            return Ok(out);
        }
        let filed = self.inbound_store().and_then(|store| match store.get(id) {
            Ok(record) => record.map(|record| record.thread),
            Err(err) => {
                debug!(
                    "Mesh reply to {id} could not read the inbound store for its thread: {}",
                    redact_hashes(&err.to_string())
                );
                None
            }
        });
        match filed.or_else(|| self.correlations().thread_of(id)) {
            Some(thread) => out.with_thread(Some(thread)),
            None => Ok(out),
        }
    }

    /// A thread the caller names is continued, never authored: it must be one this session
    /// has sent or received (its own sent-threads list), or one this node has a question in
    /// flight or a filed inbound in. Another session's threads, even of the same identity,
    /// are refused: a conversation belongs to the session that had it. A thread
    /// `inherit_reply_thread` fills in comes from those same records and is not checked.
    /// Runs before anything reaches the wire, so a refusal sends nothing.
    pub(crate) fn refuse_unseen_thread(&self, out: &OutboundPeer) -> Result<(), SendError> {
        let Some(thread) = out.thread.as_deref() else {
            return Ok(());
        };
        let filed = || {
            self.inbound_store()
                .is_some_and(|store| match store.list(SystemTime::now()) {
                    Ok(records) => records.iter().any(|record| record.thread == thread),
                    Err(err) => {
                        debug!(
                            "Mesh thread {thread} could not be looked up in the inbound store ({}), so an escalated question in it does not count as seen; the send goes ahead only if this node sent, received or asked in the thread. `.mesh envoy questions` reads the same store and shows whether it can be read.",
                            redact_hashes(&err.to_string())
                        );
                        false
                    }
                })
        };
        let seen = self
            .sent_threads()
            .is_some_and(|store| store.contains(thread))
            || self.correlations().knows_thread(thread)
            || filed();
        if seen {
            Ok(())
        } else {
            Err(SendError::UnknownThread(thread.to_string()))
        }
    }

    /// Files an open correlation so the peer's reply lands as the answer to `open.id`.
    /// Returns the store's error; each caller decides whether a failed open stops its send.
    pub(crate) fn open_correlation(&self, open: CorrelationOpen<'_>) -> Result<()> {
        self.correlations().open(PendingRecord {
            version: PENDING_RECORD_VERSION,
            id: open.id.to_string(),
            peer_destination: open.destination.to_string(),
            peer_identity: open.identity.to_string(),
            thread: open.thread.to_string(),
            question: display_text(open.question, PENDING_QUESTION_MAX_CHARS).unwrap_or_default(),
            sent_at: Rfc3339::at(open.now),
            timeout_at: Rfc3339::at(open.now + open.timeout),
            state: PendingState::Open,
            reply: None,
            kind: open.kind,
            profile: open
                .profile
                .and_then(|profile| display_text(profile, WORK_PROFILE_MAX_CHARS)),
            sent_by: open.sent_by,
        })
    }

    /// Opens the correlation the reply to a root message answers, under the message's id
    /// and in its thread, so the reply lands as a reply in that thread rather than as a
    /// stray message. A message sent into an existing thread without `in_reply_to` is a
    /// root message too: it opens a correlation under its own id, so its reply lands in that
    /// thread. Anything else sent opens none: a reply or an interim note answers a
    /// correlation of the peer's, and a bulletin goes to everyone. A store that cannot be
    /// written is only logged, since the message is still worth sending; its reply then
    /// arrives as a message. Opened before the send where the identity is known, so a
    /// reply that beats the acknowledgement still matches; `send_tracked` abandons it when
    /// the send fails.
    pub(crate) fn open_message_correlation(
        &self,
        destination: &str,
        identity: &str,
        out: &OutboundPeer,
        sent_by: SentBy,
        now: SystemTime,
    ) {
        if out.kind != PeerKind::Message || out.in_reply_to.is_some() {
            return;
        }
        let opened = self.open_correlation(CorrelationOpen {
            kind: CorrelationKind::Message,
            sent_by,
            destination,
            identity,
            id: &out.id,
            thread: out.thread.as_deref().unwrap_or(&out.id),
            question: &out.content,
            now,
            timeout: DEFAULT_COLLECT_TIMEOUT,
            profile: None,
        });
        if let Err(err) = opened {
            warn!(
                "Mesh message {} was not filed as awaiting a reply, so its reply will arrive as a message: {}",
                out.id,
                redact_hashes(&format!("{err:#}"))
            );
        }
    }

    /// Records where the message that opened `thread` went, so a follow-up after its
    /// reply goes back to that session.
    pub(crate) fn remember_sent_recipient(&self, thread: &str, destination: &str, identity: &str) {
        if let Some(store) = self.sent_threads() {
            store.record_recipient(thread, destination, identity);
        }
    }

    /// Opens the correlation, sends, and then keeps the records in step with the send's
    /// result. `after_send` sees the result before anything is abandoned or remembered,
    /// and its value comes back with the result. A failed send abandons the correlation
    /// under `out.id`; one that succeeds remembers the thread and then records the
    /// recipient `recipient` names as `(thread, destination, identity)`. The outer error
    /// is only a `TrackedOpen::Required` open that failed, before anything was sent.
    pub(crate) async fn send_tracked<'a, M: SendMode, H>(
        &self,
        runtime: &MeshRuntime,
        mode: M,
        send: TrackedSend<'a>,
        after_send: impl FnOnce(&Result<SendOutcome, M::Error>) -> H,
        recipient: impl FnOnce(&H) -> Option<(&'a str, &'a str, String)>,
    ) -> Result<(Result<SendOutcome, M::Error>, H)> {
        match send.open {
            Some(TrackedOpen::Message {
                destination,
                identity,
            }) => self.open_message_correlation(
                destination,
                identity,
                send.out,
                send.sent_by,
                SystemTime::now(),
            ),
            Some(TrackedOpen::Required(open)) => self.open_correlation(open)?,
            None => {}
        }
        let sent = mode.send(runtime, send.to, send.out).await;
        let after = after_send(&sent);
        if sent.is_ok() {
            if let Some(thread) = send.thread {
                self.remember_sent_thread(thread);
            }
            if let Some((thread, destination, identity)) = recipient(&after) {
                self.remember_sent_recipient(thread, destination, &identity);
            }
        } else {
            self.correlations().abandon(&send.out.id);
        }
        Ok((sent, after))
    }

    /// Records `thread` as one a peer sent, so the tools accept it as a thread to
    /// continue.
    pub(crate) fn remember_received_thread(&self, thread: &str) {
        self.remember_thread(|store| store.record_received(thread));
    }

    /// A failed write is only logged: the send or delivery it follows has already
    /// happened, and the list in memory still holds the thread.
    fn remember_thread(&self, record: impl FnOnce(&SentThreads) -> Result<()>) {
        let Some(store) = self.sent_threads() else {
            return;
        };
        if let Err(err) = record(&store) {
            warn!(
                "Mesh sent-threads list could not be written, so the thread just sent or received can be continued only until the node stops. Check the permissions and free space of the mesh cache directory; the error says which file: {}",
                redact_hashes(&format!("{err:#}"))
            );
        }
    }

    /// Lets go of the escalated questions and access requests that have outlived
    /// `PENDING_TTL`, one idle line each, so the person at the keyboard learns what went
    /// without an answer. Run on the heartbeat and first thing under every `.mesh` verb
    /// that lists or settles a pending question or request, so an expired row never
    /// renders and an expired id reads as no question or request once its expiry line has
    /// been pushed. A store that cannot be read or rewritten is logged and left for the
    /// next sweep: nothing here may stop the node.
    pub(crate) fn sweep_expired_pending(&self, now: SystemTime) {
        let Some(store) = self.inbound_store() else {
            return;
        };
        let expired = match store.prune_expired(now) {
            Ok(expired) => expired,
            Err(err) => {
                warn!(
                    "Mesh inbound store could not be swept for expired questions and access requests: {}",
                    redact_hashes(&format!("{err:#}"))
                );
                return;
            }
        };
        self.announce_expired(expired);
    }

    /// One idle line per expired question or access request, keyed on the asker's
    /// identity like every other. The sweep pushes these for the rows it prunes; a
    /// writer that took an expired row's id for a fresh filing pushes one for the row
    /// it displaced, so no expiry goes unannounced.
    pub(crate) fn announce_expired(&self, expired: impl IntoIterator<Item = InboundRecord>) {
        for record in expired {
            let id8 = short(&record.id);
            let name = self.who(&record.peer_identity, &record.peer_destination);
            let (lead, tail) = match record.kind {
                InboundKind::Question => (EXPIRED_QUESTION_LEAD, EXPIRED_QUESTION_TAIL),
                InboundKind::Access => (EXPIRED_ACCESS_LEAD, EXPIRED_ACCESS_TAIL),
            };
            self.push_idle(IdleNotify::from_peer(
                Source::Message,
                short(&record.peer_identity).to_string(),
                NoticeText::default()
                    .frame(lead)
                    .peer(id8)
                    .frame(EXPIRED_FROM)
                    .peer(name)
                    .frame(tail),
            ));
        }
    }

    /// Gives a slot with no node a store, so an envoy escalation can be tested without
    /// a runtime to `install`.
    #[cfg(test)]
    pub(crate) fn set_inbound_store_for_tests(&self, store: Arc<InboundStore>) {
        *self.inbound.lock() = Some(store);
    }

    /// Where every admitted inbound peer message ends up, from a link or a propagation
    /// node (one refused admission is filed by `file_peer` instead). A reply to a
    /// question this node asked answers its correlation and goes to the inbox. A message
    /// or a question goes to the envoy when one is attached, which owns it from then on:
    /// what it answered comes back through `record_envoy_exchange`, what it could not
    /// through `record_envoy_fallback`. A bulletin, no envoy, or an envoy that refuses
    /// (its queue is full, or the sender is over one of its ceilings) means the inbox
    /// path; a refusal also goes back to the peer with its typed reason, every time over
    /// a link and once per identity, per reason, per hour by store-and-forward, and earns
    /// the person at the keyboard one refusal line per reason per hour, so a flood cannot
    /// flood the terminal or the peer's inbox (the inbox summary line still prints per
    /// message, bounded by the inbox and idle-sink caps). A store-and-forward message
    /// refused only because its sender already has `peer_max_concurrent` runs in flight
    /// is parked instead, and runs when the sender's run ends (see `hand_to_envoy`): a
    /// sync that brings several held messages from one sender runs them one after
    /// another, and a parked message's received hook fires when it is run or filed.
    /// Anything naming a message in `in_reply_to` takes the inbox path too, whatever its
    /// kind: a peer's envoy replying to our envoy's reply would otherwise keep the two
    /// talking forever. A body whose sending identity and id the envoy already has within
    /// `BODY_DEDUP_HORIZON` is filed in the inbox instead of being run again: the
    /// acknowledgement precedes the run, so one lost on a link brings the same body back
    /// by store-and-forward. Runs on a blocking thread off the server's request path or
    /// on the fetch task, so nothing here awaits. Whatever the route, the message's
    /// thread is recorded as received (as `file_peer` records it too), so the tools
    /// accept it as one to continue.
    pub(crate) fn deliver_peer(&self, message: PeerMessage) {
        self.deliver_peer_at(message, SystemTime::now());
    }

    pub(crate) fn deliver_peer_at(&self, mut message: PeerMessage, now: SystemTime) {
        let answered = self.answer_correlation(&mut message);
        self.remember_references(&message);
        self.remember_received_thread(message.thread());
        self.envoy_delivery
            .deliver(message, answered, now, self, &self.hooks);
    }

    pub(crate) fn envoy_bound_full(&self, waiting: usize) -> bool {
        self.envoy_delivery.bound_full(waiting)
    }

    pub(crate) fn admit_to_envoy(
        &self,
        waiting: impl FnOnce() -> usize,
        send: impl FnOnce() -> Result<(), PeerRefusal>,
    ) -> Result<(), PeerRefusal> {
        self.envoy_delivery.admit(waiting, send)
    }

    /// Lets this slot run parked messages: a sender's run that gives its place back
    /// schedules the next of that sender's parked messages. Once per slot; until then
    /// nothing is parked. The hook may run while `envoy_admission` is held, when a
    /// refused job drops its reservation, so it must never take that gate.
    pub(crate) fn watch_releases(self: &Arc<Self>) {
        if self.this.set(Arc::downgrade(self)).is_err() {
            return;
        }
        let slot = Arc::downgrade(self);
        self.limits
            .set_release_hook(Arc::new(move |identity: &str| {
                if let Some(slot) = slot.upgrade()
                    && slot.envoy_delivery.has_held()
                {
                    slot.schedule_held(identity.to_string());
                }
            }));
    }

    /// Runs `dispatch_held` for `identity` on a blocking thread, never on the caller: a
    /// release can come from a fetch task, or from an offer a dispatch is making.
    pub(super) fn schedule_held(&self, identity: String) {
        let Some(slot) = self.this.get().and_then(Weak::upgrade) else {
            return;
        };
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn_blocking(move || slot.dispatch_held(&identity));
            }
            Err(_) => debug!(
                "Mesh messages parked for {} wait for the next release: no async runtime to run them on",
                short(&identity)
            ),
        }
    }

    fn dispatch_held(&self, identity: &str) {
        self.envoy_delivery
            .dispatch_held(identity, self, &self.hooks);
    }

    pub(super) fn file_held(&self, end: HeldEnd) {
        self.envoy_delivery.file_held(end, self, &self.hooks);
    }

    /// The envoy refused `original` with a typed reason: it takes the inbox path and the
    /// person at the keyboard gets the folded notice rather than a line per message,
    /// which is what a flood would flood the terminal with. `filing` says whether the
    /// model reads it and gets a note.
    pub(crate) fn record_envoy_refusal(
        &self,
        original: PeerMessage,
        refusal: &PeerRefusal,
        filing: Filing,
    ) {
        let identity = original.source_identity.clone();
        let destination = original.source_destination.clone();
        let via = original.via;
        self.deliver_to_inbox(original, None, filing);
        let who = || self.who(&identity, &destination);
        self.surface_refusal(
            &identity,
            refusal,
            who,
            RefusalPath::Filed(via),
            Instant::now(),
        );
    }

    /// `record_envoy_refusal` plus the correlated reply that tells the peer why, sent
    /// off the request path since this runs where nothing may await. A loop-guard
    /// refusal is never sent: a reply to a reply is the loop it guards against. Over a
    /// link the reply goes every time, since the peer is waiting on it; by
    /// store-and-forward it goes once per identity, per reason, per hour, on the same
    /// claim the admission refusal spends, so a flood of stored messages does not come
    /// back as a flood of replies.
    pub(crate) fn refuse_for_envoy(&self, message: PeerMessage, refusal: PeerRefusal) {
        let destination = message.source_destination.clone();
        let id = message.message_id.clone();
        let thread = message.thread().to_string();
        let identity = message.source_identity.clone();
        let via = message.via;
        self.record_envoy_refusal(message, &refusal, Filing::Model);
        if refusal.reason == RefusalReason::LoopGuard {
            return;
        }
        let owed = via == PeerVia::Direct
            || self.limits.claim_peer_reply(
                &identity,
                refusal.reason,
                refusal.window,
                Instant::now(),
            );
        if owed {
            self.send_refusal_reply(&destination, &identity, &id, Some(&thread), &refusal);
        }
    }

    /// Sends the peer at `destination`, admitted as `proven`, the typed refusal of its
    /// message `id`, off the request path since this runs where nothing may await. A
    /// reply that cannot go is logged; the REPL has its line and the inbox the original.
    /// `thread` is the original's when the caller still has it; `None` means the
    /// original was its own.
    fn send_refusal_reply(
        &self,
        destination: &str,
        proven: &str,
        id: &str,
        thread: Option<&str>,
        refusal: &PeerRefusal,
    ) {
        let dest8 = short(destination).to_string();
        let out = match refusal_reply(id, thread, refusal) {
            Ok(out) => out,
            Err(err) => {
                warn!(
                    "Mesh refusal of {id} to instance {dest8} could not be built: {}",
                    redact_hashes(&err.to_string())
                );
                return;
            }
        };
        match (self.get(), tokio::runtime::Handle::try_current()) {
            (Some(runtime), Ok(handle)) => {
                let destination = destination.to_string();
                let proven = proven.to_string();
                let id = id.to_string();
                handle.spawn(async move {
                    if let Err(err) = runtime.send_peer_reply(&destination, &proven, &out).await {
                        warn!(
                            "Mesh refusal of {id} to instance {dest8} could not be sent: {}",
                            redact_hashes(&err.log_text())
                        );
                    }
                });
            }
            (Some(_), Err(_)) => warn!(
                "Mesh refusal of {id} to instance {dest8} could not be sent: no async runtime to send it with"
            ),
            (None, _) => {
                warn!("Mesh refusal of {id} to instance {dest8} could not be sent: mesh is off")
            }
        }
    }

    /// `PeerSurface::send_work_followup` at `now`. A refusal tells the owner through the
    /// fold, and by store-and-forward it goes to the requester once per identity, reason
    /// and window, on the claim an admission refusal spends: a worker runs no envoy, so
    /// nothing else spends it. A reply withheld that way is settled at once; one that is
    /// sent is settled once the send succeeds, so one that fails stays owed. A
    /// store-and-forward refusal whose send fails has already spent its claim, so it is
    /// not sent again within the window. Just before the send the inbox is asked whether
    /// the reply is still owed, so a followup carried out twice sends once.
    pub(crate) fn send_work_followup_at(
        self: Arc<Self>,
        requester: WorkRequester,
        followup: Followup,
        now: Instant,
    ) {
        let sender = Arc::clone(&self) as Arc<dyn ReplySender>;
        self.send_work_followup_via(requester, followup, now, sender);
    }

    /// `send_work_followup_at` with the reply sent through `sender`.
    pub(crate) fn send_work_followup_via(
        &self,
        requester: WorkRequester,
        followup: Followup,
        now: Instant,
        sender: Arc<dyn ReplySender>,
    ) {
        let WorkRequester {
            identity,
            destination,
            via,
        } = requester;
        let Followup { reply, refusal } = followup;
        let owed = match &refusal {
            None => true,
            Some(refusal) => {
                let who = || self.who(&identity, &destination);
                self.surface_refusal(&identity, refusal, who, RefusalPath::Task(via), now);
                via == PeerVia::Direct
                    || self
                        .limits
                        .claim_peer_reply(&identity, refusal.reason, refusal.window, now)
            }
        };
        let id = reply.id.clone();
        let dest8 = short(&destination).to_string();
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            warn!(
                "Mesh work reply {id} to instance {dest8} could not be sent: no async runtime to send it with"
            );
            return;
        };
        let task = reply.in_reply_to.clone().unwrap_or_default();
        let inbox = self.work_inbox();
        handle.spawn_blocking(move || {
            if owed {
                if inbox
                    .as_ref()
                    .is_some_and(|inbox| !inbox.reply_owed(&task, &id))
                {
                    return;
                }
                if let Err(err) = sender.send(&destination, reply) {
                    warn!(
                        "Mesh work reply {id} to instance {dest8} could not be sent: {}",
                        redact_hashes(&err.to_string())
                    );
                    return;
                }
            }
            if let Some(inbox) = inbox {
                inbox.reply_settled(&task, &id);
            }
        });
    }

    /// Whether a message arriving over a link could start an envoy run right now, asked
    /// before the link acknowledges it. Only a message or question with no `in_reply_to`
    /// is the envoy's, and only when one is attached; anything else, and anything that
    /// arrived store-and-forward, passes here and is judged by the hourly count alone.
    /// Reserves nothing: `EnvoySink::accept` takes the slot and remains the backstop.
    /// A repeat of a pair the envoy already has is still gated here when it arrives over a
    /// link; a conforming sender re-sends only by store-and-forward, which skips this gate,
    /// so the window is consulted after admission by design.
    fn link_run_admissible(
        &self,
        request: &PeerAdmission,
        now: Instant,
    ) -> Result<(), PeerRefusal> {
        let for_envoy =
            request.via == PeerVia::Direct && envoy_bound(request.kind, request.in_reply_to);
        let Some(sink) = for_envoy.then(|| self.envoy_delivery.envoy()).flatten() else {
            return Ok(());
        };
        self.limits
            .check_run_admissible(request.source_identity, now)?;
        if sink.has_room() {
            Ok(())
        } else {
            Err(PeerRefusal::capacity(RefusalReason::EnvoyBusy))
        }
    }

    /// Notes one refusal of `identity` for folding and prints what the fold says: the
    /// first refusal of each reason in the hour, and the counts of any window that has
    /// since rolled over.
    /// `who` names the peer and is asked for only when a line prints, so a flood the
    /// fold keeps quiet never pays for naming its sender.
    fn surface_refusal(
        &self,
        identity: &str,
        refusal: &PeerRefusal,
        who: impl FnOnce() -> String,
        path: RefusalPath,
        now: Instant,
    ) {
        let notice = self.limits.note_refusal(identity, refusal.reason, now);
        if notice.surface || !notice.reports.is_empty() {
            self.push_peer_lines(identity, fold_lines(&who(), refusal.reason, path, &notice));
        }
    }

    /// Prints the folded counts of a rolled-over window when a message from `identity`
    /// is admitted, so they surface even once the refusals have stopped.
    fn surface_fold_reports(&self, identity: &str, who: impl FnOnce() -> String) {
        let reports = self.limits.take_fold_reports(identity, Instant::now());
        if !reports.is_empty() {
            self.push_peer_lines(identity, fold_report_lines(&who(), &reports));
        }
    }

    fn push_peer_lines(&self, identity: &str, lines: Vec<NoticeText>) {
        let id8 = short(identity).to_string();
        for text in lines {
            self.push_idle(IdleNotify::from_peer(Source::Message, id8.clone(), text));
        }
    }

    /// The envoy answered `original` with `reply_text`. Both land in the inbox, the
    /// original first, so the model reads the exchange in order on its next
    /// `mesh__check_inbox`; the model gets one note for the pair and the person at the
    /// keyboard one line naming both sides. The reply is minted through the one
    /// sanitiser as a message from this node's destination, so it reads back like any
    /// other peer message, and marked as this node's own before it is filed, so
    /// `is_from_self` knows it whatever destination the node has later, or none.
    /// Filed `Filing::OwnerOnly`, both are for the person at the keyboard alone and the
    /// model gets no note.
    pub(crate) fn record_envoy_exchange(
        &self,
        original: &PeerMessage,
        reply_text: &str,
        filing: Filing,
    ) {
        let reply = self.own_reply(
            &original.source_destination,
            reply_text,
            &original.message_id,
            original.thread(),
            None,
        );
        let who = self.sender(original);
        let asked = match original.kind {
            PeerKind::Ask => "asked",
            _ => "said",
        };
        let half = PEER_LINE_MAX_CHARS / 2;
        let asked_words = original.capped_words(half);
        let replied_words = reply.capped_words(half);
        let line = |asked_words: String, replied_words: String| {
            NoticeText::default()
                .peer(who.as_str())
                .frame(format!(" {asked}: "))
                .peer(asked_words)
                .frame("; envoy replied: ")
                .peer(replied_words)
        };
        let cut = asked_words.cut || replied_words.cut;
        let mut text = line(asked_words.text, replied_words.text);
        if cut {
            text = text
                .frame(format!(" {INBOX_FULL_TEXT_POINTER}"))
                .with_full(line(
                    original.capped_words(usize::MAX).text,
                    reply.capped_words(usize::MAX).text,
                ));
        }
        let local_id = format!("peer:{}", short(&original.source_destination));
        let id8 = short(&original.source_identity).to_string();
        self.file_own_reply(reply, Some(original.clone()), filing);
        if filing == Filing::Model {
            self.model_notes.push(mesh_notification(
                MeshNoteEvent::Message.as_str(),
                &local_id,
                "mesh",
                true,
                CHECK_INBOX_NEXT_ACTION.to_string(),
            ));
        }
        self.push_idle(IdleNotify::from_peer(Source::Message, id8, text));
    }

    /// The envoy took `original` but did not answer it (timed out, unavailable or
    /// failed): it goes down the inbox path as if no envoy were attached, and the person
    /// at the keyboard gets one line carrying `reason` in place of the plain summary,
    /// since the summary alone would not tell them the envoy was tried. `filing` says
    /// whether the model reads it and gets a note.
    pub(crate) fn record_envoy_fallback(
        &self,
        original: PeerMessage,
        reason: &str,
        filing: Filing,
    ) {
        self.record_envoy_fallback_with_next(original, reason, "", filing);
    }

    /// `record_envoy_fallback` with `next` after the summary, for a fallback whose line
    /// should also say what the person at the keyboard can do about it.
    pub(crate) fn record_envoy_fallback_with_next(
        &self,
        original: PeerMessage,
        reason: &str,
        next: &str,
        filing: Filing,
    ) {
        let text = NoticeText::default().frame(format!("{reason}; ")).then(
            original.summary_line_with_tail(
                self.who_of(&original).as_deref(),
                &format!(" is in the inbox{next}"),
            ),
        );
        let id8 = short(&original.source_identity).to_string();
        self.file_in_inbox(original, None, filing);
        self.push_idle(IdleNotify::from_peer(Source::Message, id8, text));
    }

    /// The envoy filed a question about `original` and the answer will go out through
    /// `answer_inbound`. The original is filed for the person at the keyboard alone:
    /// an escalated message may be written to steer whoever reads it, so the model
    /// neither reads it nor gets a note. The log gets one line saying the envoy
    /// escalated to the human, filed it as a steer for this session's model, or filed
    /// it for this session, as `to` says.
    pub(crate) fn record_envoy_escalated(&self, original: PeerMessage, to: EscalatedTo) {
        let summary = original.summary_line(self.who_of(&original).as_deref());
        let id8 = short(&original.source_identity).to_string();
        self.peer_inbox.deliver_owner_only(original);
        let frame = match to {
            EscalatedTo::Human => "envoy escalated to the human; ",
            EscalatedTo::SessionModel => "envoy filed it for this session's model as a steer; ",
            EscalatedTo::AbsentOwner => "envoy filed it for this session; ",
        };
        // With a human present, the envoy's own escalation line already asked them.
        self.push_idle_log_only(IdleNotify::from_peer(
            Source::Message,
            id8,
            NoticeText::default().frame(frame).then(summary),
        ));
    }

    /// A human answer to the escalated inbound question `id`. The question is closed
    /// first, so the peer hears one reply whoever else answers it. A live envoy run still
    /// holding the question takes the closed question and sends the answer itself;
    /// otherwise the answer goes to the peer as a reply from here and is recorded for
    /// the leader.
    /// Never touches `correlations`: this answers a peer's question, not one of ours.
    pub(crate) async fn answer_inbound(&self, id: &str, text: &str) -> Result<()> {
        self.answer_inbound_as(id, text, Closer::Owner)
            .await
            .map_err(|err| err.into_error(id, Closer::Owner))
    }

    /// `answer_inbound` for whoever `by` is. A question someone closed first comes back
    /// as `CloseError::AlreadyClosed` naming the closer in this process that won; an
    /// answer that could not be sent leaves the question filed again.
    pub(crate) async fn answer_inbound_as(
        &self,
        id: &str,
        text: &str,
        by: Closer,
    ) -> Result<(), CloseError> {
        let closed = self.close_inbound(id, by)?;
        let closed = match self.envoy_delivery.envoy() {
            Some(sink) => match sink.answer_closed(closed, text) {
                Ok(()) => return Ok(()),
                Err(closed) => closed,
            },
            None => closed,
        };
        let prepared = self
            .runtime_to_answer(id, closed.record())
            .and_then(|runtime| {
                let reply = OutboundPeer::new(PeerKind::Reply, text, None, Some(id), None)?;
                Ok((runtime, reply))
            });
        let (runtime, reply) = match prepared {
            Ok(prepared) => prepared,
            Err(err) => return Err(CloseError::Failed(closed.put_back(self, err))),
        };
        self.send_human_reply(&runtime, closed, reply, text, HumanReply::Answered)
            .await
            .map_err(CloseError::Failed)?;
        Ok(())
    }

    /// Closes the open question `id` for `by`. For a caller outside this module that
    /// sends its own reply under the token, as an envoy run settling the question it
    /// escalated does.
    pub(crate) fn close_inbound(&self, id: &str, by: Closer) -> Result<ClosedQuestion, CloseError> {
        let (store, record) = self.open_to_close(id)?;
        close_question(&store, record, by, &self.closes)
    }

    /// Who in this process closed the question `id`, once it is no longer filed. `None`
    /// while it is still filed, and when another process closed it or the close is no
    /// longer remembered.
    pub(crate) fn closed_by(&self, id: &str) -> Option<Closer> {
        match self.open_to_close(id) {
            Err(CloseError::AlreadyClosed { by }) => by,
            _ => None,
        }
    }

    /// `open_question`, with a question already gone read as a close lost to whoever in
    /// this process closed it.
    fn open_to_close(&self, id: &str) -> Result<(Arc<InboundStore>, InboundRecord), CloseError> {
        self.open_question(id, SystemTime::now()).map_err(|err| {
            if err.is::<AlreadyClosed>() {
                CloseError::AlreadyClosed {
                    by: self.closes.lock().closer_of(id),
                }
            } else {
                CloseError::Failed(err)
            }
        })
    }

    /// `answer_inbound` carrying one file part, which goes to the peer from this node
    /// alone: no live run is offered the answer, so the file's bytes never reach a model.
    /// A run still holding the question is not bypassed either, since its own reply
    /// would follow this one once the hold lapsed; `refuse_held_by_envoy` says so.
    pub(crate) async fn answer_inbound_with_file(
        &self,
        id: &str,
        text: &str,
        part: RawPart,
    ) -> Result<SendOutcome> {
        let lost = |err: CloseError| err.into_error(id, Closer::Owner);
        let (store, record) = self.open_to_close(id).map_err(lost)?;
        self.refuse_held_by_envoy(id)?;
        let runtime = self.runtime_to_answer(id, &record)?;
        let reply = OutboundPeer::with_parts(
            PeerKind::Reply,
            text,
            None,
            Some(id),
            None,
            vec![part],
            &runtime.part_limits(),
        )?;
        let closed = close_question(&store, record, Closer::Owner, &self.closes).map_err(lost)?;
        self.send_human_reply(&runtime, closed, reply, text, HumanReply::Answered)
            .await
    }

    /// The human's refusal of the escalated inbound question `id`: the record goes, and
    /// unless `silent` the asker hears a `refused` reply in the question's thread; a steer
    /// dismissed silently is still kept for review. A run still holding the question is
    /// not bypassed, since its own reply would follow this one once the hold lapsed. A
    /// send that fails leaves the question filed and says so with the retry and the
    /// silent form. Never touches `correlations`: this closes a peer's question, not one
    /// of ours.
    pub(crate) async fn dismiss_inbound(&self, id: &str, silent: bool) -> Result<()> {
        let lost = |err: CloseError| err.into_error(id, Closer::Owner);
        let (store, record) = self.open_to_close(id).map_err(lost)?;
        self.refuse_dismiss_held_by_envoy(id)?;
        if silent {
            let closed =
                close_question(&store, record, Closer::Owner, &self.closes).map_err(lost)?;
            note_steer_dismissed(self, closed.record());
            closed.settle();
            return Ok(());
        }
        let runtime = self.runtime_to_answer(id, &record)?;
        let reply = OutboundPeer::new(PeerKind::Reply, HUMAN_DECLINED, None, Some(id), None)?;
        let sent = match close_question(&store, record.clone(), Closer::Owner, &self.closes) {
            Ok(closed) => {
                self.send_human_reply(
                    &runtime,
                    closed,
                    reply,
                    HUMAN_DECLINED,
                    HumanReply::Declined,
                )
                .await
            }
            Err(err) => Err(lost(err)),
        };
        // A failure that left the question filed (the send, or a store that would not
        // give it up) is worded as a retry; one that found it already gone is not.
        match sent {
            Ok(_) => Ok(()),
            Err(err) if matches!(store.get(id), Ok(Some(_))) => Err(decline_not_told(
                &self.who(&record.peer_identity, &record.peer_destination),
                id,
                &err,
            )),
            Err(err) => Err(err),
        }
    }

    /// Refuses a dismissal while a live run holds `id`: the run's own reply would follow
    /// the refusal once the hold lapsed, so the peer would hear two answers.
    pub(crate) fn refuse_dismiss_held_by_envoy(&self, id: &str) -> Result<()> {
        if self
            .envoy_delivery
            .envoy()
            .is_some_and(|sink| sink.holds(id))
        {
            return Err(dismiss_held_by_envoy(id));
        }
        Ok(())
    }

    /// Refuses an answer that cannot go through a live run while that run holds `id`,
    /// so a verb can say so before it prints what it would have sent.
    pub(crate) fn refuse_held_by_envoy(&self, id: &str) -> Result<()> {
        if self
            .envoy_delivery
            .envoy()
            .is_some_and(|sink| sink.holds(id))
        {
            return Err(answer_held_by_envoy(id));
        }
        Ok(())
    }

    /// The escalated question `id` as the store holds it. The verbs that reach here
    /// have already found the row open, so one that is gone or past `PENDING_TTL` was
    /// closed by another process (or swept) under the verb and reads as
    /// `AlreadyClosed`: nothing closes or answers it in the window before its expiry
    /// is announced.
    fn open_question(
        &self,
        id: &str,
        now: SystemTime,
    ) -> Result<(Arc<InboundStore>, InboundRecord)> {
        let Some(store) = self.inbound_store() else {
            return Err(QuotingError::wrap(NoticeText::from_template(
                "Mesh is off; turn it on with `.mesh on` before answering {id}",
                &[],
                &[("id", id)],
            )));
        };
        let record = match store.get(id)? {
            Some(record) if !record.is_expired(now) => record,
            _ => bail!(already_closed(id)),
        };
        if record.kind == InboundKind::Access {
            return Err(access_not_a_question(id));
        }
        Ok((store, record))
    }

    fn runtime_to_answer(&self, id: &str, record: &InboundRecord) -> Result<Arc<MeshRuntime>> {
        let Some(runtime) = self.get() else {
            return Err(QuotingError::wrap(NoticeText::from_template(
                "Mesh is off, so the answer to {id} cannot be sent to {peer}",
                &[("peer", short(&record.peer_destination))],
                &[("id", id)],
            )));
        };
        Ok(runtime)
    }

    /// The tail the human's answers and dismissals share: in the question's thread,
    /// worded with `reply_kind`, sent under the close `closed` won with any reference
    /// lent, and recorded by `record_human_reply`. A send that fails puts the question
    /// back as pending.
    pub(super) async fn send_human_reply(
        &self,
        runtime: &MeshRuntime,
        closed: ClosedQuestion,
        reply: OutboundPeer,
        text: &str,
        reply_kind: HumanReply,
    ) -> Result<SendOutcome> {
        let record = closed.record();
        let reply = match reply.with_thread(Some(record.thread.clone())) {
            Ok(reply) => reply.with_disposition(reply_kind.disposition(), None),
            Err(err) => return Err(closed.put_back(self, err.into())),
        };
        // The question came from this peer, so the reply is never a first contact.
        let first_contact = false;
        let outcome = match runtime
            .send_peer_lending_reference(
                &record.peer_destination,
                &reply,
                first_contact,
                Some(&record.peer_identity),
            )
            .await
        {
            Ok(outcome) => outcome,
            Err(err) => return Err(closed.put_back(self, err)),
        };
        let settled = match reply_kind {
            HumanReply::Answered => review::Disposition::Answered,
            HumanReply::Declined => review::Disposition::Declined,
        };
        note_steer_settled(self, record, closed.by(), text, settled);
        self.record_human_reply(record, text, reply_kind, closed.by());
        self.remember_human_answer(record, &reply.content, closed.by());
        closed.settle();
        Ok(outcome)
    }

    /// The owner's late answer, or the refusal `.mesh envoy dismiss` sent, joins the thread
    /// the envoy remembers, after the escalation line the run stored and whatever a run in
    /// the thread wrote meanwhile. Written only once the send succeeded, so a failed send
    /// is remembered when it is next sent; an answer the run itself already wrote is not
    /// added twice. A thread the store does not hold gets no record: an answer with no
    /// question before it is not a conversation. The session is the one the run used, as
    /// the record names it. A record filed before it named its session falls back to the
    /// run's footprint: a new session always wrote under the question's own id and a
    /// resumed one never did, so a record under the id is the session, and only with none
    /// there is it the wire thread; choosing afresh could pick a thread that became held
    /// after the run. No standing is re-checked here: the send that just succeeded was
    /// authorized, and an append that never creates a thread cannot undo a sweep. A record
    /// that cannot be read or saved is left as it is. The turn keeps `by`, so a later run
    /// is shown whose answer it was.
    pub(super) fn remember_human_answer(&self, record: &InboundRecord, spoken: &str, by: Closer) {
        let Some(store) = self.envoy_memory() else {
            return;
        };
        if !is_wire_id(&record.thread) {
            return;
        }
        let now = SystemTime::now();
        let thread = store.filed_thread(record, now);
        let answer = EnvoyTurn::settled_by(spoken.to_string(), by).with_correlation(&record.id);
        if let Err(err) = store.append_once(
            &record.peer_identity,
            &record.peer_destination,
            thread,
            answer,
            now,
        ) {
            warn!(
                "Mesh envoy memory for thread {thread} could not be saved; the owner's answer was not remembered: {}",
                redact_hashes(&err.to_string())
            );
        }
    }

    /// The human's `.mesh envoy answer` or `.mesh envoy dismiss` of `record`, or the model's
    /// answer to a steer, went to the peer with no live run. The reply lands in the inbox,
    /// minted like the envoy's, carrying the disposition of `reply_kind` and marked as this
    /// node's own, and the person at the keyboard gets one line saying what was done. Only
    /// an answer `by` the model is filed for the model, so it reads what the peer heard; a
    /// reply by the owner or an envoy is filed owner-only, so the model neither reads it
    /// nor gets a note about it.
    pub(super) fn record_human_reply(
        &self,
        record: &InboundRecord,
        text: &str,
        reply_kind: HumanReply,
        by: Closer,
    ) {
        let reply = self.own_reply(
            &record.peer_destination,
            text,
            &record.id,
            &record.thread,
            Some(reply_kind.disposition()),
        );
        let who = self.who(&record.peer_identity, &record.peer_destination);
        let hash = hash_after(&who, &record.peer_destination);
        let filing = match by {
            Closer::Model => Filing::Model,
            Closer::Owner | Closer::Envoy => Filing::OwnerOnly,
        };
        let text = match reply_kind {
            HumanReply::Declined => NoticeText::default()
                .frame("you declined the question from ")
                .peer(who.as_str())
                .frame(hash),
            HumanReply::Answered => {
                let lead = match by {
                    Closer::Model => "your model answered ",
                    Closer::Owner | Closer::Envoy => "you answered ",
                };
                let line = |words: String| {
                    NoticeText::default()
                        .frame(lead)
                        .peer(who.as_str())
                        .frame(format!("{hash}: "))
                        .peer(words)
                };
                let words = reply.capped_words(PEER_LINE_MAX_CHARS);
                let mut text = line(words.text);
                if words.cut {
                    text = text
                        .frame(format!(" {INBOX_FULL_TEXT_POINTER}"))
                        .with_full(line(reply.capped_words(usize::MAX).text));
                }
                text
            }
        };
        self.file_own_reply(reply, None, filing);
        self.push_idle(IdleNotify::from_peer(
            Source::Message,
            short(&record.peer_identity).to_string(),
            text,
        ));
    }

    /// A reply from this node to the message `in_reply_to` from `destination`, minted
    /// through the one sanitiser as a message from this node's destination so it reads
    /// back like any other peer message.
    fn own_reply(
        &self,
        destination: &str,
        content: &str,
        in_reply_to: &str,
        thread: &str,
        disposition: Option<Disposition>,
    ) -> PeerMessage {
        let runtime = self.get();
        PeerMessage::new(RawPeerMessage {
            source_identity: runtime
                .as_ref()
                .map(|runtime| runtime.fingerprint().to_string())
                .unwrap_or_default(),
            source_destination: runtime
                .as_ref()
                .map(|runtime| runtime.current_destination_hash())
                .unwrap_or_default(),
            destination: destination.to_string(),
            title: None,
            content: content.to_string(),
            content_lossy: false,
            fields: None,
            timestamp: unix_now(),
            message_id: uuid::Uuid::new_v4().simple().to_string(),
            in_reply_to: Some(in_reply_to.to_string()),
            kind: PeerKind::Reply,
            via: PeerVia::Direct,
            thread: Some(thread.to_string()),
            disposition,
            retry_after: None,
            parts: Vec::new(),
            dropped_parts: 0,
        })
    }

    /// Files `reply` from `own_reply`, with the message it `answered` ahead of it. The
    /// reply is marked as this node's own before either is delivered, so `is_from_self`
    /// never sees it filed unmarked.
    fn file_own_reply(&self, reply: PeerMessage, answered: Option<PeerMessage>, filing: Filing) {
        self.envoy_delivery.mark_own(&reply);
        let deliver = |message| match filing {
            Filing::Model => self.peer_inbox.deliver(message),
            Filing::OwnerOnly => self.peer_inbox.deliver_owner_only(message),
        };
        if let Some(answered) = answered {
            deliver(answered);
        }
        deliver(reply);
    }

    /// Matches a reply to the question or message of ours it answers; the reply takes the
    /// correlation's thread, whether it named none or another, on the filed answer and
    /// the delivered copy alike, but only once `answer` has taken it. A reply that answers
    /// nothing is downgraded to a message, since to this node it is one, and sheds the
    /// thread, disposition and retry hint a reply earns and a message cannot carry;
    /// `Some` says what the match did. An escalated reply matches without closing the
    /// question, so a pending access request it names stays filed for the decision that
    /// follows.
    fn answer_correlation(&self, message: &mut PeerMessage) -> Option<Answered> {
        if message.kind != PeerKind::Reply {
            return None;
        }
        let answered = match message.in_reply_to.as_deref() {
            Some(id) => {
                // A reply's thread is the thread of the message it answers, whatever the
                // reply names: a claimed thread would let a reply to one message pass for
                // a reply in any thread this session sent.
                let mut reply = message.clone();
                if let Some(opened) = self.correlations.thread_of(id) {
                    if reply
                        .thread
                        .as_deref()
                        .is_some_and(|claimed| claimed != opened)
                    {
                        debug!(
                            "Mesh reply {} from {} names another thread than {id}, which was sent in {opened}; filing it in {opened}",
                            reply.message_id,
                            short(&reply.source_identity)
                        );
                    }
                    reply.thread = Some(opened);
                }
                let thread = reply.thread.clone();
                let answered = self.correlations.answer(id, reply);
                if let Some(outcome) = answered {
                    message.thread = thread;
                    if outcome == Answered::TaskResult
                        && message.disposition() == Disposition::Refused
                    {
                        message.retry_after = None;
                    }
                    if !matches!(outcome, Answered::Escalated | Answered::Accepted)
                        && let Some(runtime) = self.get()
                    {
                        runtime.memory().settle_pending_access(id, &message.parts);
                    }
                }
                answered
            }
            None => None,
        };
        if answered.is_none() {
            debug!(
                "Mesh reply {} from {} answers no open question of ours; delivering it as a message",
                message.message_id,
                short(&message.source_identity)
            );
            message.kind = PeerKind::Message;
            message.thread = None;
            message.disposition = None;
            message.retry_after = None;
        }
        answered
    }

    /// Files every reference attachment on a received message as a path the sender
    /// offers this node to fetch. A message filed over the per-peer limit records its
    /// references all the same: the inbox shows it and its attachments are fetchable
    /// like any other.
    fn remember_references(&self, message: &PeerMessage) {
        let Some(runtime) = self.get() else {
            return;
        };
        for part in &message.parts {
            if let Part::File {
                reference: Some(path),
                staged: None,
                ..
            } = part
            {
                runtime.memory().remember_reference(
                    &message.source_destination,
                    &message.source_identity,
                    &message.message_id,
                    path,
                );
            }
        }
    }

    /// The display name the peer table filed for `destination`, as the peer announced it.
    pub(crate) fn display_name_at(&self, destination: &str) -> Option<String> {
        self.get()
            .and_then(|runtime| runtime.peers().get(destination))
            .and_then(|peer| peer.display_name)
    }

    /// `MeshRuntime::identity_at`; `None` while the mesh is off.
    pub(crate) fn identity_at(&self, destination: &str) -> Option<String> {
        self.get()
            .and_then(|runtime| runtime.identity_at(destination))
    }

    /// `sender` for the summary lines, `None` for a message that names no session, which
    /// they then name by its short destination.
    fn who_of(&self, message: &PeerMessage) -> Option<String> {
        Some(self.sender(message)).filter(|who| !who.is_empty())
    }

    /// The name the sender announces, cleaned, or the short hash of its session: what
    /// the envoy's card about a message calls the peer.
    pub(crate) fn announced_name(&self, message: &PeerMessage) -> String {
        let destination = &message.source_destination;
        self.display_name_at(destination)
            .and_then(|name| display_text(&name, DISPLAY_NAME_MAX_CHARS))
            .unwrap_or_else(|| short(destination).to_string())
    }

    /// `MeshRuntime::namer`; with the mesh off nothing is named, so every user and
    /// session reads as its short hash.
    pub(crate) fn namer(&self) -> Namer {
        self.get()
            .map(|runtime| runtime.namer())
            .unwrap_or_default()
    }

    /// `MeshRuntime::owner_namer`; with the mesh off nothing is named.
    pub(crate) fn owner_namer(&self) -> Namer {
        self.get()
            .map(|runtime| runtime.owner_namer())
            .unwrap_or_default()
    }

    /// `<user> / <session>` for the session at `destination` of `identity`; empty for a
    /// message that names no session.
    pub(crate) fn who(&self, identity: &str, destination: &str) -> String {
        if destination.is_empty() {
            return String::new();
        }
        match self.get() {
            Some(runtime) => runtime.who(identity, destination).to_string(),
            None => Namer::default()
                .who(Some(identity), destination)
                .to_string(),
        }
    }

    /// `who` for a message's sender; empty for a message with no source destination,
    /// which names no session.
    pub(crate) fn sender(&self, message: &PeerMessage) -> String {
        self.who(&message.source_identity, &message.source_destination)
    }

    /// `who` for a session known only by its destination.
    pub(crate) fn who_at(&self, destination: &str) -> String {
        match self.get() {
            Some(runtime) => runtime.who_at(destination).to_string(),
            None => Namer::default().who(None, destination).to_string(),
        }
    }

    /// `MeshRuntime::address_names`, empty while the mesh is off.
    pub(crate) fn address_names(&self) -> Vec<AddressName> {
        self.get()
            .map(|runtime| runtime.address_names())
            .unwrap_or_default()
    }

    /// `MeshRuntime::rename_session`; a no-op while the mesh is off.
    pub(crate) fn rename_session(&self, session: &str) {
        if let Some(runtime) = self.get() {
            runtime.rename_session(session);
        }
    }

    /// `MeshRuntime::note_served_by`, after the background card fetch a message from a
    /// session this node trusts over a live link prompts (`CardTrigger::Contacted`); a
    /// no-op while the mesh is off. The fetch is considered first, since it is what lifts
    /// a refusal stop and gives back the interval the refused ask took. A message a
    /// propagation node held prompts nothing: it may have been sent before that session
    /// revoked this one.
    pub(crate) fn note_served_by(&self, destination: &str, via: PeerVia) {
        if let Some(runtime) = self.get() {
            if !destination.is_empty() && via == PeerVia::Direct {
                runtime.consider_card_fetch(destination, CardTrigger::Contacted);
            }
            runtime.note_served_by(destination, via);
        }
    }

    pub(crate) fn is_from_self(&self, message: &PeerMessage) -> bool {
        self.envoy_delivery.is_from_self(message)
    }

    /// The inbox path: the message lands in the inbox, the model is told what arrived
    /// and what to call, and the person at the keyboard gets one line. The id in the
    /// model's note is as `file_in_inbox` mints it. A reply or progress notice about a
    /// task this node sent gets the `[mesh:work]` line in place of the summary.
    fn deliver_to_inbox(&self, message: PeerMessage, answered: Option<Answered>, filing: Filing) {
        let id8 = short(&message.source_identity).to_string();
        let work = self.work_notice(&message, answered);
        let progress = work.is_some() && answered.is_none();
        let text = self.file_in_inbox(message, answered, filing);
        let (source, text) = match work {
            Some(work) => (Source::Work, work.text),
            None if answered.is_some() => (Source::Reply, text),
            None => (Source::Message, text),
        };
        self.push_idle(IdleNotify {
            progress,
            ..IdleNotify::from_peer(source, id8, text)
        });
    }

    /// The work notice for `message` when it is the worker's accepted reply, result or
    /// progress notice for a task this node sent. Progress is a plain message naming a
    /// task still running, from the identity the task went to; it leaves the task as it
    /// is. An escalated reply to a task is not work and keeps its reply line.
    fn work_notice(
        &self,
        message: &PeerMessage,
        answered: Option<Answered>,
    ) -> Option<Notification> {
        let task_id = message.in_reply_to.as_deref()?;
        let worker = || {
            self.who_of(message)
                .and_then(|name| display_text(&name, WHO_MAX_CHARS))
                .unwrap_or_else(|| short(&message.source_destination).to_string())
        };
        let fields = message.fields.as_ref().unwrap_or(&serde_json::Value::Null);
        match answered {
            Some(Answered::Accepted) => {
                let accepted = AcceptedFields::read(fields);
                Some(work_requester_accepted(
                    &worker(),
                    task_id,
                    accepted.session,
                    accepted.queue_position,
                ))
            }
            Some(Answered::TaskResult) => Some(match message.disposition() {
                Disposition::Failed => {
                    work_requester_failed(&worker(), task_id, FailureReason::read(fields))
                }
                disposition @ (Disposition::Refused | Disposition::BudgetExhausted) => {
                    let reason = fields
                        .get("refusal")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or(disposition.wire_name());
                    work_requester_refused(&worker(), task_id, reason)
                }
                _ => work_requester_answered(&worker(), task_id),
            }),
            Some(_) => None,
            None => (message.kind == PeerKind::Message
                && self
                    .correlations
                    .awaits_task_progress_from(task_id, &message.source_identity))
            .then(|| {
                work_requester_progress(&worker(), task_id, ProgressFields::read(fields).percent)
            }),
        }
    }

    /// The inbox path without its idle line: the message lands in the inbox and the
    /// model is told what arrived and what to call. Returns the summary line, which
    /// `deliver_to_inbox` shows the person at the keyboard; the envoy fallback words a
    /// line of its own and drops it. The id in the model's note is minted here from the
    /// sending instance, never the peer's own: an answered question is named by our
    /// correlation id, anything else (a message, an ask or a bulletin, each its own
    /// event) by `peer:<instance>`, so no peer-chosen text reaches the note. An
    /// escalated reply has no answer to collect yet, so its note points at the inbox
    /// rather than at a `mesh__collect` that would block for its whole timeout, and so
    /// does an accepted task's and a reply to one of our messages, which nothing
    /// collects. Filed `Filing::OwnerOnly`, the model neither reads the message nor gets
    /// a note.
    fn file_in_inbox(
        &self,
        message: PeerMessage,
        answered: Option<Answered>,
        filing: Filing,
    ) -> NoticeText {
        let text = message.summary_line(self.who_of(&message).as_deref());
        if filing == Filing::OwnerOnly {
            self.peer_inbox.deliver_owner_only(message);
            return text;
        }
        let local_id = format!("peer:{}", short(&message.source_destination));
        let (event, id, next_action) = match (answered, message.kind) {
            (Some(Answered::Escalated), _) => (
                MeshNoteEvent::Escalated,
                message.in_reply_to.clone().unwrap_or_default(),
                CHECK_INBOX_NEXT_ACTION.to_string(),
            ),
            (Some(Answered::ClosedMessage | Answered::Accepted), _) => (
                MeshNoteEvent::Reply,
                message.in_reply_to.clone().unwrap_or_default(),
                CHECK_INBOX_NEXT_ACTION.to_string(),
            ),
            (Some(Answered::Collectable | Answered::TaskResult), _) => {
                let id = message.in_reply_to.clone().unwrap_or_default();
                let next_action = collect_next_action(&id);
                (MeshNoteEvent::Reply, id, next_action)
            }
            (None, kind) => (
                MeshNoteEvent::for_kind(kind),
                local_id,
                CHECK_INBOX_NEXT_ACTION.to_string(),
            ),
        };
        self.peer_inbox.deliver(message);
        self.model_notes.push(mesh_notification(
            event.as_str(),
            &id,
            "mesh",
            true,
            next_action,
        ));
        text
    }
}

/// The event names of the mesh's notes to the model about what landed in the inbox.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MeshNoteEvent {
    Message,
    Ask,
    Reply,
    Bulletin,
    Escalated,
}

impl MeshNoteEvent {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Message => "peer_message",
            Self::Ask => "peer_ask",
            Self::Reply => "peer_reply",
            Self::Bulletin => "peer_bulletin",
            Self::Escalated => "peer_escalated",
        }
    }

    /// The event for an inbox entry of `kind` that answers nothing of ours.
    pub(crate) fn for_kind(kind: PeerKind) -> Self {
        match kind {
            PeerKind::Ask => Self::Ask,
            PeerKind::Bulletin => Self::Bulletin,
            PeerKind::Message | PeerKind::Reply | PeerKind::Task => Self::Message,
        }
    }
}

/// The text `announce_expired` frames the short id and the peer's name with, per kind.
pub(crate) const EXPIRED_QUESTION_LEAD: &str = "question ";
pub(crate) const EXPIRED_QUESTION_TAIL: &str = " expired unanswered";
pub(crate) const EXPIRED_ACCESS_LEAD: &str = "access request ";
pub(crate) const EXPIRED_ACCESS_TAIL: &str = " expired";
pub(crate) const EXPIRED_FROM: &str = " from ";

/// The questions `store` holds open or answered and uncollected. A file this Coyote
/// cannot read is logged with its remedy and read as empty, so the node serves either
/// way; a late reply to one of the forgotten questions lands as an ordinary message.
pub(super) fn reopen_pending(store: &PendingStore) -> Vec<PendingRecord> {
    match store.load_pending(SystemTime::now()) {
        Ok(pending) => {
            if !pending.is_empty() {
                debug!("Reopened {} pending mesh questions", pending.len());
            }
            pending
        }
        Err(err) => {
            warn!(
                "Mesh pending questions could not be reopened, so none are waiting on a reply: {}",
                redact_hashes(&format!("{err:#}"))
            );
            Vec::new()
        }
    }
}

impl EnvoyHost for MeshSlot {
    fn deliver_to_inbox(&self, message: PeerMessage, answered: Option<Answered>) {
        MeshSlot::deliver_to_inbox(self, message, answered, Filing::Model);
    }

    fn refuse_for_envoy(&self, message: PeerMessage, refusal: PeerRefusal) {
        MeshSlot::refuse_for_envoy(self, message, refusal);
    }

    fn record_envoy_fallback(&self, original: PeerMessage, reason: &str) {
        MeshSlot::record_envoy_fallback(self, original, reason, Filing::Model);
    }

    fn concurrency_room(&self, identity: &str) -> Option<bool> {
        self.limits.concurrency_room(identity)
    }

    fn watches_releases(&self) -> bool {
        self.this.get().is_some()
    }

    fn schedule_held(&self, identity: String) {
        MeshSlot::schedule_held(self, identity);
    }
}

impl KnockSurface for MeshSlot {
    fn surface(&self, note: IdleNotify) -> bool {
        self.push_idle(note)
    }

    fn namer(&self) -> Option<Namer> {
        self.get().map(|runtime| runtime.namer())
    }
}

/// The one line the owner gets when a peer that said it left announces again, or is heard
/// over a link, while `open` questions to it still wait: `bob is back; your question from
/// 2d ago is still open; .mesh messaging sent lists it`, or, for several, how many and when the
/// oldest was asked.
/// `None` with nothing open. The name is quoted as it stands, since the peer chose it.
pub(super) fn return_line(
    name: &str,
    open: &[PendingRecord],
    now: SystemTime,
) -> Option<NoticeText> {
    let oldest = open.iter().filter_map(|record| record.sent_at.time()).min();
    let from = match oldest {
        Some(sent) => format!("{RETURN_LINE_FROM}{}", age_text(now, sent)),
        None => format!("{RETURN_LINE_FROM}an unknown time"),
    };
    let tail = match open.len() {
        0 => return None,
        1 => format!("{RETURN_LINE_LEAD}{RETURN_LINE_ONE}{from}{RETURN_LINE_ONE_TAIL}"),
        n => format!(
            "{RETURN_LINE_LEAD}{RETURN_LINE_MANY}{n}{RETURN_LINE_MANY_OLDEST}{from}{RETURN_LINE_MANY_TAIL}"
        ),
    };
    Some(NoticeText::default().peer(name).frame(tail))
}

/// The pieces `return_line` builds a returning peer's open-questions line from.
pub(crate) const RETURN_LINE_LEAD: &str = " is back; ";
pub(crate) const RETURN_LINE_ONE: &str = "your question ";
pub(crate) const RETURN_LINE_ONE_TAIL: &str = " is still open; .mesh messaging sent lists it";
pub(crate) const RETURN_LINE_MANY: &str = "your ";
pub(crate) const RETURN_LINE_MANY_OLDEST: &str = " questions, the oldest ";
pub(crate) const RETURN_LINE_MANY_TAIL: &str = ", are still open; .mesh messaging sent lists them";
pub(crate) const RETURN_LINE_FROM: &str = "from ";

impl PeerSurface for MeshSlot {
    /// A reply to a question this Coyote asked, or to a message it sent, is admitted
    /// without being counted: a session past its limit must still be able to answer a
    /// `mesh__ask` or a `mesh__send`, and the correlation only accepts the one reply (one
    /// escalation, then the answer), from the identity it was sent to, so the exemption
    /// is spent with it. On a link, a message or question the envoy would run is refused
    /// before the hourly count is consulted when the sender already has a run in flight,
    /// when its token or cost window for the hour is already spent, or when the envoy's
    /// queue is full: the link caller's code is the refusal, nothing is filed, and the
    /// refused message is not counted. A
    /// bulletin, an interim notice (a message carrying `in_reply_to`), a reply to a
    /// question nobody here asked, and anything that arrived store-and-forward see the
    /// hourly count alone; what the envoy then refuses is handled where it is offered.
    /// A refusal on the store-and-forward path also earns the peer one typed reply per
    /// identity, per reason, per hour, since no link carries a code back. A refused
    /// reply neither earns nor spends one: a reply to a reply is the loop the envoy
    /// guards against. The REPL line is folded on its own count, so it prints whether
    /// or not the peer is told.
    fn admit_peer_message(&self, request: &PeerAdmission) -> Result<(), PeerRefusal> {
        if request.kind == PeerKind::Reply
            && let Some(id) = request.in_reply_to
            && self.correlations.accepts_reply_from(
                id,
                request.source_identity,
                request.disposition.unwrap_or_default(),
            )
        {
            return Ok(());
        }
        let identity = request.source_identity;
        let who = || self.who(identity, request.source_destination);
        let now = Instant::now();
        let admitted = self
            .link_run_admissible(request, now)
            .and_then(|()| self.limits.admit_message(identity, now));
        match admitted {
            Ok(()) => {
                self.surface_fold_reports(identity, who);
                Ok(())
            }
            Err(refusal) => {
                let path = match request.via {
                    PeerVia::Direct => RefusalPath::Link,
                    PeerVia::StoreAndForward => RefusalPath::Filed(PeerVia::StoreAndForward),
                };
                self.surface_refusal(identity, &refusal, who, path, Instant::now());
                if request.via == PeerVia::StoreAndForward
                    && request.in_reply_to.is_none()
                    && self
                        .limits
                        .claim_peer_reply(identity, refusal.reason, refusal.window, now)
                {
                    self.send_refusal_reply(
                        request.source_destination,
                        identity,
                        request.message_id,
                        request.thread,
                        &refusal,
                    );
                }
                Err(refusal)
            }
        }
    }

    fn deliver_peer(&self, message: PeerMessage) {
        self.note_served_by(&message.source_destination, message.via);
        MeshSlot::deliver_peer(self, message);
    }

    fn file_peer(&self, mut message: PeerMessage) {
        self.note_served_by(&message.source_destination, message.via);
        let answered = self.answer_correlation(&mut message);
        self.remember_references(&message);
        self.remember_received_thread(message.thread());
        self.deliver_to_inbox(message, answered, Filing::Model);
    }

    /// Marks the sending instance `left` in the peer table and fires
    /// `mesh.bulletin.received` with its presence. Its trust, the questions open with it
    /// and the grants it holds are left as they are: the mark is advisory and its next
    /// announce, or any other request from it over a link, lifts it. A farewell no later
    /// than that instance's latest presence (an announce or a request over a link),
    /// timed by its arrival when it came over a link and by its stamp when it was held
    /// at a propagation node, changes nothing and fires nothing; nor does one
    /// from an instance the table does not hold, or a repeat while the mark stands.
    fn note_farewell(&self, farewell: Farewell) {
        let Some(runtime) = self.get() else {
            return;
        };
        let dest8 = short(&farewell.source_destination).to_string();
        if farewell
            .source_destination
            .eq_ignore_ascii_case(&runtime.current_destination_hash())
        {
            if !self.own_farewell_told.swap(true, Ordering::AcqRel) {
                debug!(
                    "Mesh farewell {} for this session's own destination {dest8} ignored: this session is running",
                    farewell.message_id
                );
            }
            return;
        }
        let time = match farewell.via {
            PeerVia::Direct => FarewellTime::Arrived(farewell.received_at),
            PeerVia::StoreAndForward => FarewellTime::Stamped(farewell.sent_at),
        };
        let why_ignored = match runtime
            .peers()
            .mark_left(&farewell.source_destination, time)
        {
            LeftMark::Marked => None,
            LeftMark::Unknown => Some("no row is held for it"),
            LeftMark::AlreadyLeft => Some("it is already marked left"),
            LeftMark::HeardSince => Some("it was heard since it left"),
        };
        if let Some(why) = why_ignored {
            debug!(
                "Mesh farewell {} from instance {dest8} ignored: {}",
                farewell.message_id,
                redact_hashes(why)
            );
            return;
        }
        debug!(
            "Mesh instance {dest8} said it is leaving the mesh; marked left until it announces again or is heard over a link"
        );
        runtime
            .card_cadence()
            .drop_deferred(&farewell.source_destination);
        self.hooks.fire(MeshEvent::BulletinReceived {
            id: farewell.message_id,
            identity: farewell.source_identity,
            destination: farewell.source_destination,
            title: None,
            via: farewell.via,
            presence: Some(PRESENCE_LEAVING),
        });
    }

    fn note_return(&self, destination: &str) {
        let Some(destination) = canonical_hash(destination) else {
            return;
        };
        let now = SystemTime::now();
        let open: Vec<PendingRecord> = self
            .correlations()
            .list()
            .into_iter()
            .map(|correlation| correlation.record)
            .filter(|record| {
                record.state.awaits_reply()
                    && record.kind == CorrelationKind::Ask
                    && record.peer_destination.eq_ignore_ascii_case(&destination)
            })
            .collect();
        let who = match open.first() {
            Some(record) => self.who(&record.peer_identity, &destination),
            None => self.who_at(&destination),
        };
        let Some(text) = return_line(&who, &open, now) else {
            return;
        };
        let id8 = open
            .first()
            .map(|record| short(&record.peer_identity).to_string())
            .unwrap_or_default();
        self.push_idle(IdleNotify::from_peer(Source::Reply, id8, text));
    }

    fn local_destination(&self) -> Option<String> {
        self.get().map(|runtime| runtime.current_destination_hash())
    }

    fn part_limits(&self) -> PartLimits {
        self.get()
            .map(|runtime| runtime.part_limits())
            .unwrap_or_default()
    }

    /// The running instance's inbox; with the mesh off there is nowhere to stage a file.
    fn inbox_staging(&self) -> Option<InboxStaging> {
        self.get().map(|runtime| runtime.inbox_staging())
    }

    fn work_inbox(&self) -> Option<Arc<dyn WorkInbox>> {
        self.work.load_full().map(|inbox| Arc::clone(&*inbox))
    }

    fn send_work_followup(self: Arc<Self>, requester: WorkRequester, followup: Followup) {
        self.send_work_followup_at(requester, followup, Instant::now());
    }
}

impl ReplySender for MeshSlot {
    fn send(&self, destination: &str, reply: OutboundPeer) -> Result<()> {
        let runtime = self.get().context("mesh is off")?;
        let handle = tokio::runtime::Handle::try_current()?;
        handle
            .block_on(runtime.send_peer_first_contact(destination, &reply, false))
            .map(drop)
            .map_err(|err| anyhow!(err.log_text()))
    }
}

#[async_trait]
impl InputFetcher for MeshSlot {
    async fn fetch(&self, destination: &str, path: &str) -> Result<FetchReply> {
        let runtime = self.get().context("mesh is off")?;
        let path = match WirePath::parse(path) {
            Ok(path) => path,
            Err(invalid) => {
                return Ok(FetchReply::InvalidPath {
                    rule: invalid.rule.to_string(),
                });
            }
        };
        let route = runtime
            .resolve_route(destination)
            .await
            .context("no route to the requester")?;
        runtime
            .fetch_reply(route, &path, None)
            .await
            .map_err(|err| anyhow!(err.log_text()))
    }
}

impl ShareSource for MeshSlot {
    /// The snapshot's `cwd` is `std::env::current_dir()` at capture (the session's
    /// snapshot publisher), so in production it is absolute or, when that call failed,
    /// empty. An empty or relative root names nothing: the share set
    /// resolves against its root, and the process's own directory is not the session's.
    /// A hand-built snapshot with a relative `cwd` is refused by the same check.
    /// A worker publishes no snapshot, so its node's work root is its share root.
    fn share_root(&self) -> Option<PathBuf> {
        self.snapshot()
            .map(|snapshot| snapshot.cwd.clone())
            .filter(|cwd| cwd.is_absolute())
            .or_else(|| {
                self.get()
                    .and_then(|runtime| runtime.worker_work_root().map(Path::to_path_buf))
            })
    }

    fn serving(&self) -> Option<Arc<FetchServing>> {
        self.get().map(|runtime| Arc::clone(runtime.serving()))
    }
}

impl MeshSlot {
    /// The share root, the published snapshot's `cwd`, and where its two share files
    /// live; `None` before a snapshot exists. With a running node this is the node's own
    /// `FetchServing::share_locations`, cache dir and configured inbox protected and work
    /// root closed, and neither closure is called; while the mesh is off it is built from
    /// `MeshPaths::from_env()` with the directory `inbox_dir` resolves, the configured
    /// `mesh.fetch.inbox_dir`, protected the same way, and the work root `work_root`
    /// resolves against the cache dir, the configured `mesh.worker.work_root`, so
    /// `.mesh files list` and the `.mesh on` preview see exactly what the node will serve.
    pub(crate) fn share_locations(
        &self,
        inbox_dir: impl FnOnce() -> Option<PathBuf>,
        work_root: impl FnOnce(&Path) -> PathBuf,
    ) -> Option<(PathBuf, ShareLocations)> {
        let root = ShareSource::share_root(self)?;
        let locations = match self.get() {
            Some(runtime) => runtime.serving().share_locations(&root),
            None => {
                let paths = MeshPaths::from_env();
                let locations = ShareLocations::new(&paths.config_dir, &root)
                    .with_cache_dir(&paths.cache_dir)
                    .with_work_root(&work_root(&paths.cache_dir));
                match inbox_dir() {
                    Some(inbox_dir) => locations.with_protected(&inbox_dir),
                    None => locations,
                }
            }
        };
        Some((root, locations))
    }
}

/// An envoy that keeps every job it is offered, or refuses them all with one reason
/// (a full queue unless told otherwise); answers are consumed or not as configured, and
/// it reports a hold on whichever question `held` names. A consumed answer's close is
/// dropped, filing the question again as a run cut off before its reply would, unless
/// `keep_closes` is set: then it stays in `taken` as a live run keeps it.
#[cfg(test)]
pub(crate) struct RecordingEnvoy {
    refusal: Option<PeerRefusal>,
    consume_answers: bool,
    pub(crate) jobs: parking_lot::Mutex<Vec<PeerMessage>>,
    pub(crate) answers: parking_lot::Mutex<Vec<(String, String)>>,
    pub(crate) keep_closes: AtomicBool,
    pub(crate) taken: parking_lot::Mutex<Vec<ClosedQuestion>>,
    pub(crate) interrupts: std::sync::atomic::AtomicUsize,
    pub(crate) held: parking_lot::Mutex<Option<String>>,
}

#[cfg(test)]
impl RecordingEnvoy {
    pub(crate) fn new(accept: bool, consume_answers: bool) -> Arc<Self> {
        let refusal = (!accept).then(|| PeerRefusal::capacity(RefusalReason::EnvoyBusy));
        Self::with_refusal(refusal, consume_answers)
    }

    pub(crate) fn refusing(reason: RefusalReason) -> Arc<Self> {
        Self::with_refusal(Some(PeerRefusal::capacity(reason)), false)
    }

    fn with_refusal(refusal: Option<PeerRefusal>, consume_answers: bool) -> Arc<Self> {
        Arc::new(Self {
            refusal,
            consume_answers,
            jobs: parking_lot::Mutex::new(Vec::new()),
            answers: parking_lot::Mutex::new(Vec::new()),
            keep_closes: AtomicBool::new(false),
            taken: parking_lot::Mutex::new(Vec::new()),
            interrupts: std::sync::atomic::AtomicUsize::new(0),
            held: parking_lot::Mutex::new(None),
        })
    }

    pub(crate) fn job_ids(&self) -> Vec<String> {
        self.jobs
            .lock()
            .iter()
            .map(|message| message.message_id.clone())
            .collect()
    }
}

#[cfg(test)]
impl EnvoySink for RecordingEnvoy {
    fn accept(&self, job: EnvoyJob) -> Result<(), PeerRefusal> {
        if let Some(refusal) = &self.refusal {
            return Err(refusal.clone());
        }
        self.jobs.lock().push(job.message);
        Ok(())
    }

    fn answer_closed(&self, closed: ClosedQuestion, text: &str) -> Result<(), ClosedQuestion> {
        self.answers
            .lock()
            .push((closed.record().id.clone(), text.to_string()));
        if !self.consume_answers {
            return Err(closed);
        }
        if self.keep_closes.load(Ordering::SeqCst) {
            self.taken.lock().push(closed);
        }
        Ok(())
    }

    fn holds(&self, id: &str) -> bool {
        self.held.lock().as_deref() == Some(id)
    }

    fn interrupt(&self) {
        self.interrupts.fetch_add(1, Ordering::SeqCst);
    }
}

/// An envoy whose queue reads as full before anything is offered to it. Used only by the
/// loopback runtime tests, which run on unix alone.
#[cfg(all(test, unix))]
pub(crate) struct FullEnvoy;

#[cfg(all(test, unix))]
impl EnvoySink for FullEnvoy {
    fn accept(&self, _job: EnvoyJob) -> Result<(), PeerRefusal> {
        Err(PeerRefusal::capacity(RefusalReason::EnvoyBusy))
    }

    fn has_room(&self) -> bool {
        false
    }

    fn answer_closed(&self, closed: ClosedQuestion, _text: &str) -> Result<(), ClosedQuestion> {
        Err(closed)
    }

    fn holds(&self, _id: &str) -> bool {
        false
    }

    fn interrupt(&self) {}
}

#[cfg(test)]
mod input_fetcher_tests {
    use super::*;

    #[tokio::test]
    async fn an_input_fetch_with_the_mesh_off_is_an_error() {
        let err = MeshSlot::default()
            .fetch("cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd", "shared/a.txt")
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "mesh is off");
    }
}

#[cfg(test)]
mod join_tests {
    use super::*;
    use tokio::sync::oneshot;

    fn joined(line: &str) -> JoinedNode {
        JoinedNode {
            instance_id: None,
            lines: vec![line.to_string()],
            warnings: Vec::new(),
        }
    }

    #[tokio::test]
    async fn take_joined_is_none_while_the_join_runs_and_its_result_exactly_once() {
        let slot = MeshSlot::default();
        let (open, gate) = oneshot::channel::<()>();
        slot.begin_join(tokio::spawn(async move {
            gate.await?;
            Ok(joined("join-probe"))
        }));

        assert!(slot.take_joined().is_none());
        assert!(slot.take_joined().is_none());
        open.send(()).unwrap();
        slot.await_join(Duration::from_secs(5)).await;

        let node = slot.take_joined().expect("the finished join").unwrap();
        assert_eq!(node.lines, ["join-probe"]);
        assert!(slot.take_joined().is_none());
    }

    #[tokio::test]
    async fn take_joined_hands_out_a_task_that_finished_without_being_awaited() {
        let slot = MeshSlot::default();
        slot.begin_join(tokio::spawn(async { Ok(joined("join-probe")) }));

        let mut taken = slot.take_joined();
        while taken.is_none() {
            tokio::task::yield_now().await;
            taken = slot.take_joined();
        }

        assert_eq!(taken.unwrap().unwrap().lines, ["join-probe"]);
        assert!(slot.take_joined().is_none());
    }

    #[tokio::test]
    async fn join_parked_holds_for_a_running_or_landed_join_until_it_is_taken() {
        let slot = MeshSlot::default();
        assert!(!slot.join_parked());
        let (open, gate) = oneshot::channel::<()>();
        slot.begin_join(tokio::spawn(async move {
            gate.await?;
            Ok(joined("join-probe"))
        }));
        assert!(slot.join_parked(), "running");
        open.send(()).unwrap();
        slot.await_join(Duration::from_secs(5)).await;
        assert!(slot.join_parked(), "landed");
        assert!(slot.take_joined().is_some());
        assert!(!slot.join_parked(), "taken");

        slot.begin_join(tokio::spawn(async { Err(anyhow!("refused")) }));
        slot.await_join(Duration::from_secs(5)).await;
        assert!(!slot.join_parked(), "failed");
    }

    #[tokio::test]
    async fn a_join_task_that_panicked_comes_back_as_an_error() {
        fn explode() -> Result<JoinedNode> {
            panic!("join-panic-probe")
        }
        let slot = MeshSlot::default();
        slot.begin_join(tokio::spawn(async { explode() }));

        slot.await_join(Duration::from_secs(5)).await;

        let err = slot.take_joined().expect("the ended join").err().unwrap();
        assert_eq!(err.to_string(), "The mesh join stopped before it finished");
    }

    #[tokio::test(start_paused = true)]
    async fn await_join_aborts_a_join_past_its_budget_and_drops_what_it_held() {
        let slot = MeshSlot::default();
        let (_open, gate) = oneshot::channel::<()>();
        let held = Arc::new(());
        let in_task = Arc::clone(&held);
        slot.begin_join(tokio::spawn(async move {
            let _held = in_task;
            gate.await?;
            Ok(joined("late"))
        }));
        let started = tokio::time::Instant::now();

        slot.await_join(Duration::from_secs(30)).await;

        assert!(started.elapsed() >= Duration::from_secs(30));
        assert_eq!(Arc::strong_count(&held), 1);
        let err = slot.take_joined().expect("the aborted join").err().unwrap();
        assert_eq!(
            err.to_string(),
            "The mesh join did not finish within 30s; this run goes on without the mesh."
        );
        assert!(slot.take_joined().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn await_join_with_nothing_parked_returns_at_once() {
        let slot = MeshSlot::default();
        let started = tokio::time::Instant::now();

        slot.await_join(Duration::from_secs(30)).await;

        assert_eq!(started.elapsed(), Duration::ZERO);
        assert!(slot.take_joined().is_none());
    }

    #[tokio::test]
    async fn a_new_join_aborts_the_one_still_running() {
        let slot = MeshSlot::default();
        let (_open, gate) = oneshot::channel::<()>();
        let (held, dropped) = oneshot::channel::<()>();
        slot.begin_join(tokio::spawn(async move {
            let _held = held;
            gate.await?;
            Ok(joined("stale"))
        }));

        slot.begin_join(tokio::spawn(async { Ok(joined("fresh")) }));

        assert!(dropped.await.is_err(), "the stale join was aborted");
        slot.await_join(Duration::from_secs(5)).await;
        let node = slot.take_joined().expect("the fresh join").unwrap();
        assert_eq!(node.lines, ["fresh"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_dropped_wait_leaves_the_join_parked_and_running() {
        let slot = MeshSlot::default();
        let (open, gate) = oneshot::channel::<()>();
        slot.begin_join(tokio::spawn(async move {
            gate.await?;
            Ok(joined("after-the-wait"))
        }));

        let cut_short = timeout(
            Duration::from_secs(1),
            slot.await_join(Duration::from_secs(30)),
        )
        .await;

        assert!(cut_short.is_err());
        assert!(slot.take_joined().is_none(), "the join is still running");
        open.send(()).unwrap();
        slot.await_join(Duration::from_secs(5)).await;
        let node = slot
            .take_joined()
            .expect("the join outlived the dropped wait")
            .unwrap();
        assert_eq!(node.lines, ["after-the-wait"]);
    }
}
