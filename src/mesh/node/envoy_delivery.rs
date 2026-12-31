use super::*;

/// The slot that owns an `EnvoyDelivery`, lent to it for one call.
pub(super) trait EnvoyHost {
    fn deliver_to_inbox(&self, message: PeerMessage, answered: Option<Answered>);
    fn refuse_for_envoy(&self, message: PeerMessage, refusal: PeerRefusal);
    fn record_envoy_fallback(&self, original: PeerMessage, reason: &str);
    fn concurrency_room(&self, identity: &str) -> Option<bool>;
    fn watches_releases(&self) -> bool;
    fn schedule_held(&self, identity: String);
}

/// The envoy a slot hands peer messages to, and the messages waiting on it.
///
/// `envoy_bodies` is the window of bodies already handed to the envoy, so one that comes
/// back by store-and-forward after a lost link acknowledgement is filed and not run again.
///
/// `held` parks store-and-forward messages the envoy refused only because their sender
/// already has `peer_max_concurrent` runs in flight, in the order they were fetched, so
/// several held messages from one sender that arrive in one sync run one after another
/// instead of all but the first being throttled. `held_count` is how many are parked
/// across every sender; with the jobs waiting in the envoy's queue it may never pass
/// `ENVOY_QUEUE_MAX` node-wide. `envoy_admission` is taken by every change that could
/// raise that total, so the check and the change are one step; the lock order is
/// `held_turn`, then `envoy_admission`, then `held` or the limits. `held_turn` lets one
/// dispatch or filing of them run at a time.
///
/// `own_entries` marks the inbox entries this node filed itself, written as they are
/// filed and read by `is_from_self`; `stop` and `rekey` leave it alone, so an entry filed
/// before a `.mesh off` or a re-key still reads as this node's.
///
/// The inbox and refusal paths, the sender limits and the scheduling of parked messages
/// belong to the owning slot, which passes them in as an `EnvoyHost` with its hooks.
#[derive(Default)]
pub(super) struct EnvoyDelivery {
    pub(super) envoy: ArcSwapOption<Arc<dyn EnvoySink>>,
    envoy_bodies: parking_lot::Mutex<BodyDedup>,
    pub(super) held: parking_lot::Mutex<HashMap<String, VecDeque<HeldMessage>>>,
    pub(super) held_count: AtomicUsize,
    pub(super) held_turn: parking_lot::Mutex<()>,
    pub(super) envoy_admission: parking_lot::Mutex<()>,
    own_entries: parking_lot::Mutex<OwnEntryMarks>,
}

impl EnvoyDelivery {
    pub(super) fn envoy(&self) -> Option<Arc<Arc<dyn EnvoySink>>> {
        self.envoy.load_full()
    }

    pub(super) fn set_envoy(&self, sink: Arc<dyn EnvoySink>) {
        self.envoy.store(Some(Arc::new(sink)));
    }

    pub(super) fn clear_envoy(&self, host: &dyn EnvoyHost, hooks: &MeshHooks) {
        self.envoy.store(None);
        self.file_held(HeldEnd::EnvoyStopping, host, hooks);
    }

    pub(super) fn has_held(&self) -> bool {
        self.held_count.load(Ordering::SeqCst) > 0
    }

    pub(super) fn deliver(
        &self,
        message: PeerMessage,
        answered: Option<Answered>,
        now: SystemTime,
        host: &dyn EnvoyHost,
        hooks: &MeshHooks,
    ) {
        let for_envoy =
            answered.is_none() && envoy_bound(message.kind, message.in_reply_to.as_deref());
        let envoy = for_envoy.then(|| self.envoy.load_full()).flatten();
        let received = ReceivedFacts::of(&message);
        let routed = match envoy {
            None => {
                host.deliver_to_inbox(message, answered);
                Routed::Inbox
            }
            Some(sink) => {
                let (kind, id) = (message.kind, message.message_id.clone());
                let id8 = short(&message.source_identity).to_string();
                let key = BodyDedup::key(&message);
                if !self.envoy_bodies.lock().insert_at(key.clone(), now) {
                    debug!(
                        "Mesh {kind} {id} from {id8} already handed to the envoy; delivering the repeat to the inbox"
                    );
                    host.deliver_to_inbox(message, answered);
                    Routed::Inbox
                } else {
                    match self.hand_to_envoy(sink.as_ref().as_ref(), message, &received, host) {
                        EnvoyOffer::Taken => {
                            debug!("Mesh {kind} {id} from {id8} handed to the envoy");
                            Routed::Envoy
                        }
                        EnvoyOffer::Parked => {
                            debug!(
                                "Mesh {kind} {id} from {id8} parked until the sender's run in flight ends"
                            );
                            return;
                        }
                        EnvoyOffer::Refused(message, refusal) => {
                            self.envoy_bodies.lock().forget(&key);
                            debug!(
                                "Mesh {kind} {id} from {id8} refused by the envoy: {}; delivering it to the inbox",
                                refusal.reason.as_str()
                            );
                            host.refuse_for_envoy(*message, refusal);
                            Routed::Inbox
                        }
                    }
                }
            }
        };
        hooks.fire(received.event(routed));
    }

    /// Offers `message` to the envoy. A store-and-forward message whose sender is at
    /// `peer_max_concurrent` (any run in flight counts, direct or held) is parked behind
    /// that sender's earlier parked messages instead of being refused, and so is one
    /// arriving while any are parked, so they run in the order they were fetched; past
    /// `ENVOY_QUEUE_MAX` parked and waiting in the envoy's queue, across every sender,
    /// it is refused. A message sent directly is offered once and refused
    /// when there is no room, since its sender is waiting on the answer. Parks only once
    /// the host watches releases, since nothing else would ever run a parked message.
    /// Nothing is offered while `held` is locked: a refused offer gives its reservation
    /// back, and the release hook that runs then must find these locks free.
    fn hand_to_envoy(
        &self,
        sink: &dyn EnvoySink,
        message: PeerMessage,
        received: &ReceivedFacts,
        host: &dyn EnvoyHost,
    ) -> EnvoyOffer {
        let offer = |message: PeerMessage| {
            sink.accept(EnvoyJob {
                message,
                reservation: None,
            })
        };
        if message.via != PeerVia::StoreAndForward || !host.watches_releases() {
            return match offer(message.clone()) {
                Ok(()) => EnvoyOffer::Taken,
                Err(refusal) => EnvoyOffer::Refused(Box::new(message), refusal),
            };
        }
        let identity = message.source_identity.clone();
        let behind_others = self
            .held
            .lock()
            .get(&identity)
            .is_some_and(|queue| !queue.is_empty());
        if !behind_others {
            match offer(message.clone()) {
                Ok(()) => return EnvoyOffer::Taken,
                Err(refusal)
                    if refusal.reason == RefusalReason::PeerConcurrency
                        && host.concurrency_room(&identity).is_some() => {}
                Err(refusal) => return EnvoyOffer::Refused(Box::new(message), refusal),
            }
        }
        let admission = self.envoy_admission.lock();
        if self.bound_full(sink.waiting()) {
            return EnvoyOffer::Refused(
                Box::new(message),
                PeerRefusal::capacity(RefusalReason::PeerConcurrency),
            );
        }
        let mut held = self.held.lock();
        held.entry(identity.clone())
            .or_default()
            .push_back(HeldMessage {
                message,
                received: received.clone(),
            });
        self.held_count.fetch_add(1, Ordering::SeqCst);
        drop(held);
        drop(admission);
        // A run that ended between the refusal and the count above found nothing parked
        // and scheduled nothing, so the room it left is looked at here.
        if host.concurrency_room(&identity) != Some(false) {
            host.schedule_held(identity);
        }
        EnvoyOffer::Parked
    }

    /// Whether the parked messages and the `waiting` jobs in the envoy's queue leave no
    /// place under the node-wide `ENVOY_QUEUE_MAX`.
    pub(super) fn bound_full(&self, waiting: usize) -> bool {
        self.held_count.load(Ordering::SeqCst) + waiting >= ENVOY_QUEUE_MAX
    }

    /// Runs `send`, which must add one job to the envoy's queue, only if the node-wide
    /// bound has a place for it, judged and taken under `envoy_admission` so no park or
    /// other admission can claim the same place.
    pub(super) fn admit(
        &self,
        waiting: impl FnOnce() -> usize,
        send: impl FnOnce() -> Result<(), PeerRefusal>,
    ) -> Result<(), PeerRefusal> {
        let _admission = self.envoy_admission.lock();
        if self.bound_full(waiting()) {
            return Err(PeerRefusal::capacity(RefusalReason::EnvoyBusy));
        }
        send()
    }

    /// Offers `identity`'s parked messages to the envoy in order until one does not fit
    /// under the sender's cap, which waits for the next release. One the envoy refuses
    /// for another reason (it already holds its place under the node-wide bound, so
    /// the sender is over a ceiling or the envoy is stopping) takes the inbox path with
    /// the typed refusal, as it would have on arrival; with no envoy attached any more
    /// they are filed as the envoy stopping. The received hook of each fires as it
    /// leaves. One dispatch or filing runs at a time (`held_turn`), and the message
    /// offered stays at the front of its queue until the offer is decided, so a message
    /// arriving meanwhile parks behind it; `held` itself is never locked across an
    /// offer.
    pub(super) fn dispatch_held(&self, identity: &str, host: &dyn EnvoyHost, hooks: &MeshHooks) {
        let _turn = self.held_turn.lock();
        loop {
            let Some(message) = self
                .held
                .lock()
                .get(identity)
                .and_then(VecDeque::front)
                .map(|next| next.message.clone())
            else {
                return;
            };
            let admission = self.envoy_admission.lock();
            let offered = match self.envoy.load_full() {
                Some(sink) => sink.accept_parked(EnvoyJob {
                    message,
                    reservation: None,
                }),
                None => Err(PeerRefusal::capacity(RefusalReason::EnvoyStopping)),
            };
            if let Err(refusal) = &offered
                && refusal.reason == RefusalReason::PeerConcurrency
                && host.concurrency_room(identity).is_some()
            {
                return;
            }
            let next = {
                let mut held = self.held.lock();
                let Some(queue) = held.get_mut(identity) else {
                    return;
                };
                let next = queue.pop_front();
                if queue.is_empty() {
                    held.remove(identity);
                }
                next
            };
            let Some(next) = next else {
                return;
            };
            self.held_count.fetch_sub(1, Ordering::SeqCst);
            drop(admission);
            match offered {
                Ok(()) => {
                    debug!(
                        "Mesh {} {} from {} handed to the envoy after waiting for the sender's run in flight",
                        next.message.kind,
                        next.message.message_id,
                        short(identity)
                    );
                    hooks.fire(next.received.event(Routed::Envoy));
                }
                Err(refusal) => {
                    debug!(
                        "Mesh {} {} from {} refused by the envoy after waiting: {}; delivering it to the inbox",
                        next.message.kind,
                        next.message.message_id,
                        short(identity),
                        refusal.reason.as_str()
                    );
                    host.refuse_for_envoy(next.message, refusal);
                    hooks.fire(next.received.event(Routed::Inbox));
                }
            }
        }
    }

    /// Files every parked message to the inbox: the propagation node already handed
    /// them over, so they are not left for a run that will not come. A stopping envoy
    /// refuses them as it refuses its own queued jobs; `.mesh off` and a re-key file them
    /// with one idle line each, as a job the node went away under. Waits for a dispatch
    /// in progress, so a message is never both offered and filed.
    pub(super) fn file_held(&self, end: HeldEnd, host: &dyn EnvoyHost, hooks: &MeshHooks) {
        let _turn = self.held_turn.lock();
        let parked: Vec<HeldMessage> = {
            let mut held = self.held.lock();
            let parked: Vec<HeldMessage> = held.drain().flat_map(|(_, queue)| queue).collect();
            self.held_count.fetch_sub(parked.len(), Ordering::SeqCst);
            parked
        };
        for next in parked {
            match end {
                HeldEnd::EnvoyStopping => host.refuse_for_envoy(
                    next.message,
                    PeerRefusal::capacity(RefusalReason::EnvoyStopping),
                ),
                HeldEnd::NodeOff => host.record_envoy_fallback(next.message, LEFT_BEFORE_ENVOY_RAN),
                HeldEnd::Rekeyed => host.record_envoy_fallback(
                    next.message,
                    "the session forked before the envoy could run",
                ),
            }
            hooks.fire(next.received.event(Routed::Inbox));
        }
    }

    pub(super) fn mark_own(&self, reply: &PeerMessage) {
        self.own_entries.lock().mark(reply);
    }

    /// Whether this node put `message` in its own inbox: its envoy's reply, or one the
    /// person typed with `.mesh envoy answer`. Read from the marks those two producers set as
    /// they filed, keyed on the entry's source destination and message id, which `stop`
    /// and `rekey` leave alone, so an entry filed before a `.mesh off` or a re-key still
    /// reads as its own and a bare slot's reply does too. Only the newest
    /// `OWN_ENTRY_MARKS` filings are remembered.
    pub(super) fn is_from_self(&self, message: &PeerMessage) -> bool {
        self.own_entries.lock().contains(message)
    }
}
