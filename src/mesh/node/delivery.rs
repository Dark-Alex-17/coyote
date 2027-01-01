use super::*;
use crate::mesh::bounded_fifo::BoundedFifo;

/// Registers the destination for `instance_id`, with `request_handler` serving every known
/// path on it, and attaches `app_data` to its announces; each transport wait gives up at
/// `deadline`. A destination registered but left without its announce data is
/// deregistered again, best effort, and the error says whether that worked. The
/// destination's caps come from `arm_destination_caps`.
pub(super) async fn register_destination(
    transport: &Transport,
    identity: &TransportIdentity,
    instance_id: &str,
    app_data: &[u8],
    request_handler: &Arc<LibraryHandler>,
    deadline: tokio::time::Instant,
) -> Result<(Arc<Mutex<SingleInputDestination>>, AddressHash, OriginName)> {
    let name = session_destination_name(instance_id);
    let mut destination = SingleInputDestination::new(identity.clone(), name);
    arm_destination_caps(&mut destination);
    let registered = register_request_paths(&mut destination, request_handler)?;
    let hash = destination.desc.address_hash;
    let origin = OriginName::of(&destination.desc.name);
    let dest = timeout_at(deadline, transport.register_destination(destination))
        .await
        .map_err(|_| {
            anyhow!(
                "The mesh transport did not register session address {} in time",
                hash.to_hex_string()
            )
        })?;
    registered.record();
    let app_data = transport.set_destination_announce_app_data(&dest, Some(app_data.to_vec()));
    if timeout_at(deadline, app_data).await.is_err() {
        let released = timeout_at(deadline, transport.deregister_destination(&hash))
            .await
            .is_ok();
        bail!(
            "The mesh transport registered session address {} but did not attach the details other sessions see in time; {}",
            hash.to_hex_string(),
            if released {
                "it was deregistered again"
            } else {
                "it could not be deregistered either, so the session serves it without those details"
            }
        );
    }
    Ok((dest, hash, origin))
}

/// Puts `request_handler` behind every path in `KNOWN_PATHS` before the destination is
/// registered, so no request can arrive at a destination without its handlers. Every path
/// is open to any peer at this layer (`RequestAllow::All`); who is served is the
/// dispatcher's verdict, taken on the proven identity. The handlers live on the destination
/// and go with it when it is deregistered, so nothing deregisters them separately. The
/// paths it registered come back for the caller to record once the transport holds the
/// destination.
fn register_request_paths(
    destination: &mut SingleInputDestination,
    request_handler: &Arc<LibraryHandler>,
) -> Result<RegisteredRequestPaths> {
    #[cfg(all(test, unix))]
    let mut paths = Vec::new();
    for path in KNOWN_PATHS {
        destination
            .register_request_handler(path, request_handler.clone(), RequestAllow::All, true)
            .map_err(|err| anyhow!("Failed to register the mesh request path {path}: {err}"))?;
        #[cfg(all(test, unix))]
        paths.push((destination.desc.address_hash, path));
    }
    Ok(RegisteredRequestPaths {
        #[cfg(all(test, unix))]
        paths,
    })
}

/// The paths `register_request_paths` put a handler behind, with the destination that
/// carries them, held until that destination is the transport's.
struct RegisteredRequestPaths {
    #[cfg(all(test, unix))]
    paths: Vec<(AddressHash, &'static str)>,
}

impl RegisteredRequestPaths {
    /// Files the paths where a test reads them; nothing is kept outside tests.
    fn record(self) {
        #[cfg(all(test, unix))]
        REGISTERED_REQUEST_PATHS.lock().extend(self.paths);
    }
}

/// Every path a request handler was registered behind, with the destination it was
/// registered on, filed once the transport holds that destination. The library keeps its
/// handler table private, so this is what a test reads to pin them.
#[cfg(all(test, unix))]
pub(super) static REGISTERED_REQUEST_PATHS: parking_lot::Mutex<Vec<(AddressHash, &'static str)>> =
    parking_lot::Mutex::new(Vec::new());

/// How many abandoned starts saw their request handlers drained before the grace window
/// ran out, summed over the process. A start's handler is fresh, so its own drain count
/// is 0 or 1 when the start is abandoned.
#[cfg(all(test, unix))]
pub(crate) static DRAINED_ON_ABANDON: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Unwinds a start that failed once the transport existed: the transport is stopped with
/// the joined interfaces, which cancels its own tasks and aborts the request handlers of
/// any destination it came to hold, and those handlers are waited for before the caller
/// releases the locks they may still touch. The transport's own stop, the client joins
/// and the handler drain share one window opened before the transport stops, so a stop
/// that uses it up leaves the joins and the drain only their warnings. A handler nothing
/// ran on drains at once, so every arm with a handler in hand passes it;
/// `request_handler` is `None` only before one exists.
pub(super) async fn abandon_start(
    transport: Arc<Transport>,
    joined: Vec<JoinedInterface>,
    request_handler: Option<&Arc<LibraryHandler>>,
) {
    let deadline = tokio::time::Instant::now() + SHUTDOWN_GRACE;
    let deadline = stop_transport(transport, joined, deadline).await;
    if let Some(handler) = request_handler {
        drain_request_handlers(handler, deadline).await;
        #[cfg(all(test, unix))]
        DRAINED_ON_ABANDON.fetch_add(handler.drained_count(), Ordering::SeqCst);
    }
}

/// Waits until no request handler the transport aborted is still running, giving up at
/// `deadline` with a warning: past it the caller releases what a handler's drop may still
/// touch.
pub(super) async fn drain_request_handlers(
    handler: &LibraryHandler,
    deadline: tokio::time::Instant,
) {
    if timeout_at(deadline, handler.drained()).await.is_err() {
        warn!(
            "Mesh request handlers did not stop within the shutdown window; the node releases its locks with them still running"
        );
    }
}

/// What a request the trust gate let through tells this node about its sender.
///
/// It counts as the sender's presence, so a farewell it sent earlier is discarded, and it
/// lifts the sender's left mark: a request arrives over a live link, so the instance
/// is back as surely as if it had announced, and a reply to it must not be routed as if
/// it were gone. Its farewell is the one request that does neither, since it is what
/// sets the mark. Held mail never reaches here: a held message can be older than the
/// farewell. Requests on concurrent links are not ordered against each other, so one the
/// instance sent just before its farewell can still be let through after it and lift the
/// fresh mark; the mark is advisory and the instance was alive a moment ago.
///
/// A status request also says the sender trusts this node, so its card is fetched in the
/// background as `CardTrigger::Contacted` allows; the fetch is only spawned, and the
/// dispatcher waits on nothing here. A message prompts the same fetch once it is taken
/// in, through `MeshSlot::note_served_by`, which held mail reaches too.
pub(super) struct AllowedRequestHook {
    pub(super) peers: Arc<PeerTable>,
    pub(super) runtime: Weak<MeshRuntime>,
}

impl AllowObserver for AllowedRequestHook {
    fn allowed(
        &self,
        destination: &AddressHash,
        path_hash: PathHash,
        body: &rmpv::Value,
        body_bytes: &[u8],
    ) {
        let destination = destination.to_hex_string();
        let farewell = path_hash == PathHash::of(MESSAGE_PATH)
            && from_received_body(&ReceivedBody::received(body, body_bytes)).is_ok_and(
                |(body, sizes)| is_farewell_as_kept(body.kind, body.fields, sizes.fields),
            );
        if !farewell {
            self.peers.note_presence(&destination, SystemTime::now());
            if self.peers.clear_left(&destination) {
                debug!(
                    "Mesh instance {} was heard over a link; no longer marked left",
                    short(&destination)
                );
                note_return(&self.runtime, &destination);
            }
        }
        if path_hash == PathHash::of(STATUS_PATH)
            && let Some(runtime) = self.runtime.upgrade()
        {
            runtime.consider_card_fetch(&destination, CardTrigger::Contacted);
        }
    }
}

/// The (sending identity, message id) pairs handed to the envoy within
/// `BODY_DEDUP_HORIZON`, at most `BODY_DEDUP_CAPACITY` of them with the oldest forgotten
/// first. Consulted on the envoy path alone: a reply, a bulletin or a body arriving while
/// no envoy is attached never enters it. A pair the envoy refused is forgotten at once,
/// since the envoy never had that body: its repeat is offered afresh, and a second
/// refusal is bounded by the refusal path's own per-identity, per-reason, per-hour gate.
/// A pair the envoy accepted but could not run (the node went off, the run timed out,
/// was interrupted or failed) stays remembered: the envoy had the body, and the human
/// already has the fallback line in the inbox, so its repeat is filed and not run again.
/// A pair parked for its sender's run in flight counts as accepted: refused or filed when
/// it leaves the queue, it stays remembered the same way, so a re-fetch of that one
/// message with the same id is filed rather than run (a fresh send carries a new id).
#[derive(Default)]
pub(super) struct BodyDedup {
    pub(super) at: BTreeMap<(String, String), SystemTime>,
    pub(super) by_age: BTreeSet<(SystemTime, (String, String))>,
}

impl BodyDedup {
    pub(super) fn key(message: &PeerMessage) -> (String, String) {
        (message.source_identity.clone(), message.message_id.clone())
    }

    /// `true` when the pair is new to the window, `false` when it was recorded within the
    /// horizon.
    pub(super) fn insert_at(&mut self, key: (String, String), now: SystemTime) -> bool {
        self.expire(now);
        if self.at.contains_key(&key) {
            return false;
        }
        self.at.insert(key.clone(), now);
        self.by_age.insert((now, key));
        while self.at.len() > BODY_DEDUP_CAPACITY {
            let (_, oldest) = self
                .by_age
                .pop_first()
                .expect("a window over its capacity is not empty");
            self.at.remove(&oldest);
            debug!(
                "Forgot envoy body {} from {} to stay within {BODY_DEDUP_CAPACITY} remembered",
                oldest.1,
                short(&oldest.0)
            );
        }
        true
    }

    pub(super) fn forget(&mut self, key: &(String, String)) {
        if let Some(recorded_at) = self.at.remove(key) {
            self.by_age.remove(&(recorded_at, key.clone()));
        }
    }

    fn expire(&mut self, now: SystemTime) {
        while let Some((recorded_at, key)) = self.by_age.first()
            && now.duration_since(*recorded_at).unwrap_or_default() >= BODY_DEDUP_HORIZON
        {
            self.at.remove(key);
            debug!(
                "Forgot envoy body {} from {} older than {} s",
                key.1,
                short(&key.0),
                BODY_DEDUP_HORIZON.as_secs()
            );
            self.by_age.pop_first();
        }
    }
}

/// The (source destination, message id) pairs of the inbox entries this node filed
/// itself, at most `OWN_ENTRY_MARKS` of them with the oldest forgotten first. Marked by
/// the two producers of such entries as they mint the reply, so provenance never
/// depends on the destination the node has at read time: a bare slot's reply has an
/// empty source and is marked all the same, while a peer's message never matches, since
/// both ingress paths overwrite its source from the verified identity. The pair, not
/// the id alone, is the key: a peer echoing one of our ids under its own source is not
/// this node.
#[derive(Default)]
pub(super) struct OwnEntryMarks {
    marks: HashSet<(String, String)>,
    by_age: VecDeque<(String, String)>,
}

impl OwnEntryMarks {
    fn key(message: &PeerMessage) -> (String, String) {
        (
            message.source_destination.clone(),
            message.message_id.clone(),
        )
    }

    /// Re-marking a key already held keeps its original age; keys are fresh UUIDs, so
    /// this does not arise in practice.
    pub(super) fn mark(&mut self, message: &PeerMessage) {
        let key = Self::key(message);
        if !self.marks.insert(key.clone()) {
            return;
        }
        self.by_age.push_back(key);
        while self.by_age.len() > OWN_ENTRY_MARKS {
            let oldest = self
                .by_age
                .pop_front()
                .expect("a mark set over its capacity is not empty");
            self.marks.remove(&oldest);
        }
    }

    pub(super) fn contains(&self, message: &PeerMessage) -> bool {
        self.marks.contains(&Self::key(message))
    }
}

/// What `MeshSlot::open_correlation` files: the question sent to one peer and when its
/// reply is due. `question` and `profile` are raw text; the opener shortens them for
/// display.
pub(crate) struct CorrelationOpen<'a> {
    pub kind: CorrelationKind,
    pub sent_by: SentBy,
    pub destination: &'a str,
    pub identity: &'a str,
    pub id: &'a str,
    pub thread: &'a str,
    pub question: &'a str,
    pub now: SystemTime,
    pub timeout: Duration,
    pub profile: Option<&'a str>,
}

/// How `MeshSlot::send_tracked` puts a message on the wire; `Error` is what the send
/// fails with, for the caller to map into its own refusal.
pub(crate) trait SendMode {
    type Error;

    async fn send(
        &self,
        runtime: &MeshRuntime,
        to: &str,
        out: &OutboundPeer,
    ) -> Result<SendOutcome, Self::Error>;
}

/// `MeshRuntime::send_peer_first_contact`: a send the model asked for. `first_contact`
/// says the call just asked the mesh for the unheard peer.
pub(crate) struct Background {
    pub(crate) first_contact: bool,
}

impl SendMode for Background {
    type Error = SendError;

    async fn send(
        &self,
        runtime: &MeshRuntime,
        to: &str,
        out: &OutboundPeer,
    ) -> Result<SendOutcome, SendError> {
        runtime
            .send_peer_first_contact(to, out, self.first_contact)
            .await
    }
}

/// `MeshRuntime::send_peer_lending_reference`: a send the user typed, which may lend the
/// file it carries. `first_contact` says the command just asked the mesh for the unheard
/// peer.
pub(crate) struct ForegroundLending {
    pub(crate) first_contact: bool,
}

impl SendMode for ForegroundLending {
    type Error = anyhow::Error;

    async fn send(
        &self,
        runtime: &MeshRuntime,
        to: &str,
        out: &OutboundPeer,
    ) -> Result<SendOutcome> {
        runtime
            .send_peer_lending_reference(to, out, self.first_contact, None)
            .await
    }
}

/// The correlation `MeshSlot::send_tracked` opens before the send.
pub(crate) enum TrackedOpen<'a> {
    /// `MeshSlot::open_message_correlation`: a store that cannot be written is logged and
    /// the send goes ahead, so this open never fails the call.
    Message {
        destination: &'a str,
        identity: &'a str,
    },
    /// `MeshSlot::open_correlation`: a failed open is returned and nothing is sent.
    Required(CorrelationOpen<'a>),
}

/// What `MeshSlot::send_tracked` sends: `out` goes to `to`, and a send that succeeds
/// remembers `thread`.
pub(crate) struct TrackedSend<'a> {
    pub open: Option<TrackedOpen<'a>>,
    pub sent_by: SentBy,
    pub to: &'a str,
    pub out: &'a OutboundPeer,
    pub thread: Option<&'a str>,
}

/// The correlated reply that closes a peer's message `id` with a typed refusal:
/// `budget_exhausted` whatever the budget, `retry_after` how long to wait, and `fields`
/// naming the reason and repeating the wait for readers of the old shape. A loop-guard
/// refusal is built `refused` with its wait, since it is never sent. Profile and parameter
/// refusals are `refused` with no wait at all, in `retry_after` or in `fields`: waiting
/// does not change the outcome of the same request. The reply inherits `thread`, or names
/// the original as its own root.
pub(crate) fn refusal_reply(
    id: &str,
    thread: Option<&str>,
    refusal: &PeerRefusal,
) -> Result<OutboundPeer, SendError> {
    let retry_after = u32::try_from(refusal.retry_after_secs()).unwrap_or(u32::MAX);
    let (disposition, retry_after, fields) = match refusal.reason {
        RefusalReason::NoProfile | RefusalReason::InvalidParams => (
            Disposition::Refused,
            None,
            serde_json::json!({"refusal": refusal.reason.as_str()}),
        ),
        RefusalReason::LoopGuard => (Disposition::Refused, Some(retry_after), refusal.fields()),
        RefusalReason::RateLimited
        | RefusalReason::EnvoyBusy
        | RefusalReason::EnvoyStopping
        | RefusalReason::PeerConcurrency
        | RefusalReason::TokenCeiling
        | RefusalReason::CostCeiling
        | RefusalReason::WorkQueueFull => (
            Disposition::BudgetExhausted,
            Some(retry_after),
            refusal.fields(),
        ),
    };
    let text = refusal.reason.peer_text(refusal.window);
    OutboundPeer::new(PeerKind::Reply, text, None, Some(id), Some(fields))?
        .with_thread(Some(thread.unwrap_or(id).to_string()))
        .map(|out| out.with_disposition(disposition, retry_after))
}

/// Takes `record` out of `store` before anything is sent for it, so two processes
/// closing the same question cannot both tell the peer.
fn take_question(store: &InboundStore, record: &InboundRecord) -> Result<()> {
    if !store.remove(&record.id)? {
        bail!(already_closed(&record.id));
    }
    Ok(())
}

const CLOSES_REMEMBERED: usize = 256;

/// Who closed a filed question in this process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Closer {
    /// The person at the keyboard, through `.mesh envoy answer` or `.mesh envoy dismiss`.
    Owner,
    /// The session's model, answering for its user.
    Model,
    /// The envoy run that escalated the question, settling it with its own last words.
    Envoy,
}

/// Why a close was not won.
#[derive(Debug)]
pub(crate) enum CloseError {
    /// The question was gone when the close came. `by` names the closer in this process
    /// that took it; `None` when another process did, or the close is no longer
    /// remembered.
    AlreadyClosed { by: Option<Closer> },
    /// The question could not be read or taken, or the answer could not be sent.
    Failed(anyhow::Error),
}

impl CloseError {
    /// The error `loser` is shown. A close lost to another closer in this process names
    /// it; one lost to the same closer, or to another process, reads as `already_closed`.
    /// Either way a lost close downcasts to `AlreadyClosed`; a failure comes back as it
    /// was.
    pub(crate) fn into_error(self, id: &str, loser: Closer) -> anyhow::Error {
        match self {
            Self::AlreadyClosed { by: Some(by) } if by != loser => {
                anyhow::Error::new(already_answered(id, by))
            }
            Self::AlreadyClosed { .. } => anyhow::Error::new(already_closed(id)),
            Self::Failed(err) => err,
        }
    }
}

/// The closes this process made, oldest first, each numbered so a token can tell
/// whether a later close took the same id. A close in another process leaves no entry.
#[derive(Default)]
pub(super) struct CloseLog {
    closes: BoundedFifo<String, (Closer, u64), CLOSES_REMEMBERED>,
    next: u64,
}

impl CloseLog {
    pub(super) fn closer_of(&self, id: &str) -> Option<Closer> {
        self.closes.get(id).map(|&(by, _)| by)
    }

    fn note(&mut self, id: &str, by: Closer) -> u64 {
        self.next += 1;
        self.closes.remove(id);
        self.closes.insert(id.to_string(), (by, self.next));
        self.next
    }

    fn serial_of(&self, id: &str) -> Option<u64> {
        self.closes.get(id).map(|&(_, serial)| serial)
    }
}

pub(super) type SharedCloseLog = Arc<parking_lot::Mutex<CloseLog>>;

/// A filed question taken out of the store by a close only one caller can win, and the
/// right to send its one reply. Not `Clone`, so the reply cannot be sent twice. A send
/// that succeeds `settle`s it and one that fails puts it back. Dropped unsettled (a run
/// cut off, a panic) it files the question again, so a close never loses a question.
pub(crate) struct ClosedQuestion {
    // Boxed so the token stays small enough to hand back in an `Err`.
    record: Box<InboundRecord>,
    by: Closer,
    serial: u64,
    store: Arc<InboundStore>,
    log: SharedCloseLog,
    settled: bool,
}

impl ClosedQuestion {
    pub(crate) fn record(&self) -> &InboundRecord {
        &self.record
    }

    pub(crate) fn by(&self) -> Closer {
        self.by
    }

    /// Whether a close after this one took the same id: the question was filed again
    /// and closed by someone else, so a reply under this token would be a second one.
    pub(crate) fn superseded(&self) -> bool {
        self.log
            .lock()
            .serial_of(&self.record.id)
            .is_some_and(|serial| serial != self.serial)
    }

    /// The question is answered: nothing goes back on file.
    pub(crate) fn settle(mut self) {
        self.settled = true;
    }

    /// Files the question again after `err` stopped its reply, worded as
    /// `access::put_back` words it, and forgets who closed it.
    pub(crate) fn put_back(mut self, slot: &MeshSlot, err: anyhow::Error) -> anyhow::Error {
        self.settled = true;
        self.forget_closer();
        put_back(slot, &self.store, &self.record, err)
    }

    fn forget_closer(&self) {
        let mut log = self.log.lock();
        if log.serial_of(&self.record.id) == Some(self.serial) {
            log.closes.remove(&self.record.id);
        }
    }
}

impl fmt::Debug for ClosedQuestion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClosedQuestion")
            .field("id", &self.record.id)
            .field("by", &self.by)
            .field("settled", &self.settled)
            .finish()
    }
}

impl Drop for ClosedQuestion {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        // A later close of the same id owns the question now; filing it again would
        // reopen one the peer may already have its reply for.
        let mut log = self.log.lock();
        match log.serial_of(&self.record.id) {
            Some(serial) if serial != self.serial => return,
            Some(_) => {
                log.closes.remove(&self.record.id);
            }
            None => {}
        }
        if let Err(err) = self.store.upsert((*self.record).clone(), SystemTime::now()) {
            warn!(
                "Mesh question {} was closed but never answered, and could not be filed again: {}",
                self.record.id,
                redact_hashes(&format!("{err:#}"))
            );
        }
    }
}

/// Closes `record` for `by`. The close is noted under the log's lock, held across the
/// store's remove, so a close that loses in this process always finds the winner.
pub(super) fn close_question(
    store: &Arc<InboundStore>,
    record: InboundRecord,
    by: Closer,
    log: &SharedCloseLog,
) -> Result<ClosedQuestion, CloseError> {
    let mut held = log.lock();
    match take_question(store, &record) {
        Ok(()) => {}
        Err(err) if err.is::<AlreadyClosed>() => {
            return Err(CloseError::AlreadyClosed {
                by: held.closer_of(&record.id),
            });
        }
        Err(err) => return Err(CloseError::Failed(err)),
    }
    let serial = held.note(&record.id, by);
    drop(held);
    Ok(ClosedQuestion {
        record: Box::new(record),
        by,
        serial,
        store: Arc::clone(store),
        log: Arc::clone(log),
        settled: false,
    })
}

/// A question or access request another process closed under a verb that had found it
/// open: nothing was sent and nothing is left to retry. Typed so a loop over many ids
/// can tell this apart from a failure that left the row filed. It carries its sentence
/// as runs, so the id is quoted as typed wherever the error is shown.
#[derive(Debug)]
pub(crate) struct AlreadyClosed(NoticeText);

impl AlreadyClosed {
    pub(crate) fn notice(&self) -> &NoticeText {
        &self.0
    }
}

impl fmt::Display for AlreadyClosed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for AlreadyClosed {}

pub(crate) fn already_closed(id: &str) -> AlreadyClosed {
    AlreadyClosed(NoticeText::from_template(
        "`{id}` was already closed by another process, so nothing more was done. .mesh envoy questions and .mesh files requests show what is still open.",
        &[],
        &[("id", id)],
    ))
}

/// A question `by` closed in this process before the caller's close came.
fn already_answered(id: &str, by: Closer) -> AlreadyClosed {
    let who = match by {
        Closer::Owner => "your user",
        Closer::Model => "your model",
        Closer::Envoy => "the envoy",
    };
    AlreadyClosed(NoticeText::from_template(
        "`{id}` was already answered by {who}, so nothing more was sent.",
        &[("who", who)],
        &[("id", id)],
    ))
}

/// An answer with a file refused while the envoy holds `id`, quoting the id as
/// `dismiss_held_by_envoy` does.
pub(super) fn answer_held_by_envoy(id: &str) -> anyhow::Error {
    QuotingError::wrap(NoticeText::from_template(
        "`{id}` is being answered by the envoy right now, so no file can go with an answer yet; answer without `--attach`, or wait for its hold to lapse, then .mesh envoy answer {id} --attach <path>.",
        &[],
        &[("id", id)],
    ))
}

/// A decline the asker did not hear, `err` saying why. The asker's name and the id are
/// quoted as they stand, since a peer chose them, and so are the parts `err` quotes.
pub(super) fn decline_not_told(name: &str, id: &str, err: &anyhow::Error) -> anyhow::Error {
    QuotingError::wrap(
        NoticeText::from_template(DECLINE_NOT_TOLD_LEAD, &[], &[("name", name)])
            .then(error_notice(err))
            .then(NoticeText::from_template(
                DECLINE_NOT_TOLD_TAIL,
                &[],
                &[("short", short(id)), ("id", id)],
            )),
    )
}

/// `NoticeText::from_template` templates, not printable text: `decline_not_told` fills
/// their `{name}`, `{short}` and `{id}` there.
pub(crate) const DECLINE_NOT_TOLD_LEAD: &str = "Could not tell {name} that you declined (";
pub(crate) const DECLINE_NOT_TOLD_TAIL: &str = "); {short} stays pending. Retry, or remove it without a message with .mesh envoy dismiss {id} --silent.";

/// A dismiss refused while the envoy holds `id`; the id is quoted as it stands, since a
/// peer chose it.
pub(crate) fn dismiss_held_by_envoy(id: &str) -> anyhow::Error {
    QuotingError::wrap(NoticeText::from_template(
        "`{id}` is being answered by the envoy right now; wait for its hold to lapse, then .mesh envoy dismiss {id}.",
        &[],
        &[("id", id)],
    ))
}

/// What `mesh.message.received` and `mesh.bulletin.received` say about a message, taken
/// before it is handed on, since that consumes it. Never its content or fields.
#[derive(Clone)]
pub(super) struct ReceivedFacts {
    kind: PeerKind,
    id: String,
    in_reply_to: Option<String>,
    identity: String,
    destination: String,
    title: Option<String>,
    via: PeerVia,
}

impl ReceivedFacts {
    pub(super) fn of(message: &PeerMessage) -> Self {
        Self {
            kind: message.kind,
            id: message.message_id.clone(),
            in_reply_to: message.in_reply_to.clone(),
            identity: message.source_identity.clone(),
            destination: message.source_destination.clone(),
            title: message.title.clone(),
            via: message.via,
        }
    }

    pub(super) fn event(self, routed: Routed) -> MeshEvent {
        match self.kind {
            PeerKind::Bulletin => MeshEvent::BulletinReceived {
                id: self.id,
                identity: self.identity,
                destination: self.destination,
                title: self.title,
                via: self.via,
                presence: None,
            },
            PeerKind::Message | PeerKind::Ask | PeerKind::Reply | PeerKind::Task => {
                MeshEvent::MessageReceived {
                    kind: self.kind,
                    id: self.id,
                    in_reply_to: self.in_reply_to,
                    identity: self.identity,
                    destination: self.destination,
                    title: self.title,
                    via: self.via,
                    routed,
                }
            }
        }
    }
}

/// A store-and-forward message waiting for its sender's run in flight to end, with what
/// its received hook will say once it is run or filed.
pub(super) struct HeldMessage {
    pub(super) message: PeerMessage,
    pub(super) received: ReceivedFacts,
}

/// Where `hand_to_envoy` put a message.
pub(super) enum EnvoyOffer {
    Taken,
    /// Parked behind its sender's runs in flight; its hook fires when it leaves.
    Parked,
    Refused(Box<PeerMessage>, PeerRefusal),
}

/// Why parked messages are filed to the inbox rather than run.
#[derive(Clone, Copy)]
pub(super) enum HeldEnd {
    EnvoyStopping,
    NodeOff,
    Rekeyed,
}

pub(super) fn envoy_bound(kind: PeerKind, in_reply_to: Option<&str>) -> bool {
    in_reply_to.is_none() && matches!(kind, PeerKind::Message | PeerKind::Ask)
}

/// The two replies a human sends to a peer's question by hand: `.mesh envoy answer` and
/// `.mesh envoy dismiss`. Narrower than `Disposition` so the wording that files them does
/// not have to speak for the envoy's outcomes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HumanReply {
    Answered,
    Declined,
}

impl HumanReply {
    pub(super) fn disposition(self) -> Disposition {
        match self {
            Self::Answered => Disposition::Answered,
            Self::Declined => Disposition::Refused,
        }
    }
}

/// What became of a refused message, for the REPL line: refused on its link before the
/// acknowledgement with nothing filed, filed in the inbox after arriving by `via`, or a
/// task arriving by `via` that the work queue answered with a refusal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RefusalPath {
    Link,
    Filed(PeerVia),
    Task(PeerVia),
}

/// The REPL lines for one refusal of `reason` from `who`, as `note_refusal` folds it:
/// the rolled-over counts first, then the one line the first refusal of the hour earns.
/// `who` is the peer as `<user> / <session>`, printed as it is.
pub(super) fn fold_lines(
    who: &str,
    reason: RefusalReason,
    path: RefusalPath,
    notice: &FoldNotice,
) -> Vec<NoticeText> {
    let mut lines = fold_report_lines(who, &notice.reports);
    if notice.surface {
        lines.push(NoticeText::default().peer(who).frame(format!(
            ": {}; further {} refusals from this session are folded for the hour",
            refusal_phrase(reason, path),
            reason.as_str()
        )));
    }
    lines
}

pub(super) fn fold_report_lines(who: &str, reports: &[(RefusalReason, u32)]) -> Vec<NoticeText> {
    reports
        .iter()
        .map(|(reason, count)| {
            let (plural, verb) = if *count == 1 {
                ("", "was")
            } else {
                ("s", "were")
            };
            NoticeText::default()
                .frame(format!(
                    "{count} more {} refusal{plural} from ",
                    reason.as_str()
                ))
                .peer(who)
                .frame(format!(" {verb} folded in the last hour"))
        })
        .collect()
}

fn refusal_phrase(reason: RefusalReason, path: RefusalPath) -> &'static str {
    use PeerVia::{Direct, StoreAndForward};
    use RefusalPath::{Filed, Link, Task};
    match (reason, path) {
        (RefusalReason::WorkQueueFull, Task(StoreAndForward)) => {
            "a task was refused, the work queue is full; arrived through a mailbox server, the sender is told once per window"
        }
        (RefusalReason::WorkQueueFull, Task(Direct)) => {
            "a task was refused, the work queue is full; the sender is told by reply"
        }
        (RefusalReason::NoProfile, Task(StoreAndForward)) => {
            "a task named a profile it may not use; arrived through a mailbox server, the sender is told once per window"
        }
        (RefusalReason::NoProfile, Task(Direct)) => {
            "a task named a profile it may not use; the sender is told by reply"
        }
        (RefusalReason::InvalidParams, Task(StoreAndForward)) => {
            "a task sent parameters the profile does not accept; arrived through a mailbox server, the sender is told once per window"
        }
        (RefusalReason::InvalidParams, Task(Direct)) => {
            "a task sent parameters the profile does not accept; the sender is told by reply"
        }
        (RefusalReason::TokenCeiling, Task(StoreAndForward)) => {
            "a task was refused, over its daily token ceiling; arrived through a mailbox server, the sender is told once per window"
        }
        (RefusalReason::TokenCeiling, Task(Direct)) => {
            "a task was refused, over its daily token ceiling; the sender is told by reply"
        }
        (RefusalReason::CostCeiling, Task(StoreAndForward)) => {
            "a task was refused, over its daily cost ceiling; arrived through a mailbox server, the sender is told once per window"
        }
        (RefusalReason::CostCeiling, Task(Direct)) => {
            "a task was refused, over its daily cost ceiling; the sender is told by reply"
        }
        (_, Task(StoreAndForward)) => {
            "a task was refused; arrived through a mailbox server, the sender is told once per window"
        }
        (_, Task(Direct)) => "a task was refused; the sender is told by reply",
        (RefusalReason::RateLimited, Filed(PeerVia::StoreAndForward)) => {
            "over the hourly message limit; arrived through a mailbox server, the sender is told once an hour"
        }
        (RefusalReason::RateLimited, Link) => {
            "over the hourly message limit, refused on its connection"
        }
        (RefusalReason::RateLimited, Filed(PeerVia::Direct)) => {
            "over the hourly message limit, filed in the inbox"
        }
        (RefusalReason::EnvoyBusy, Link) => "the envoy queue is full, refused on its connection",
        (RefusalReason::EnvoyBusy, Filed(_)) => "the envoy queue is full, filed in the inbox",
        (RefusalReason::EnvoyStopping, Link) => "the envoy is stopping, refused on its connection",
        (RefusalReason::EnvoyStopping, Filed(_)) => "the envoy is stopping, filed in the inbox",
        (RefusalReason::PeerConcurrency, Link) => {
            "already has a message with the envoy, refused on its connection"
        }
        (RefusalReason::PeerConcurrency, Filed(_)) => {
            "already has a message with the envoy, filed in the inbox"
        }
        (RefusalReason::TokenCeiling, Link) => {
            "over its hourly token ceiling, refused on its connection"
        }
        (RefusalReason::TokenCeiling, Filed(_)) => {
            "over its hourly token ceiling, filed in the inbox"
        }
        (RefusalReason::CostCeiling, Link) => {
            "over its hourly cost ceiling, refused on its connection"
        }
        (RefusalReason::CostCeiling, Filed(_)) => {
            "over its hourly cost ceiling, filed in the inbox"
        }
        (RefusalReason::LoopGuard, Link) => {
            "sent a reply the envoy will not answer, refused on its connection"
        }
        (RefusalReason::LoopGuard, Filed(_)) => {
            "sent a reply the envoy will not answer, filed in the inbox"
        }
        (RefusalReason::WorkQueueFull, Link) => "the work queue is full, refused on its connection",
        (RefusalReason::WorkQueueFull, Filed(_)) => "the work queue is full, filed in the inbox",
        (RefusalReason::NoProfile, Link) => {
            "named a profile it may not use, refused on its connection"
        }
        (RefusalReason::NoProfile, Filed(_)) => {
            "named a profile it may not use, filed in the inbox"
        }
        (RefusalReason::InvalidParams, Link) => {
            "sent parameters the profile does not accept, refused on its connection"
        }
        (RefusalReason::InvalidParams, Filed(_)) => {
            "sent parameters the profile does not accept, filed in the inbox"
        }
    }
}

#[cfg(test)]
mod held_and_declined_quoting_tests {
    use super::*;
    use crate::config::CommandPrefix;
    use crate::mesh::notify::{MeshVerbError, command_error_text};

    fn shown(err: anyhow::Error, prefix: CommandPrefix) -> String {
        command_error_text(&MeshVerbError::wrap(err), prefix)
    }

    /// A send that failed with a sentence quoting the peer's `.vault`.
    fn send_failure() -> anyhow::Error {
        QuotingError::wrap(
            NoticeText::default()
                .frame("No path to ")
                .peer(".vault")
                .frame(" is known; `.mesh people list` lists what this node has heard from"),
        )
    }

    #[test]
    fn under_dot_the_hold_and_decline_errors_read_as_they_did() {
        assert_eq!(
            shown(answer_held_by_envoy(".vault"), CommandPrefix::Dot),
            "Error: `.vault` is being answered by the envoy right now, so no file can go with an answer yet; answer without `--attach`, or wait for its hold to lapse, then .mesh envoy answer .vault --attach <path>."
        );
        let declined = decline_not_told(".session", ".vault", &send_failure());
        assert_eq!(
            declined.to_string(),
            "Could not tell .session that you declined (No path to .vault is known; `.mesh people list` lists what this node has heard from); .vault stays pending. Retry, or remove it without a message with .mesh envoy dismiss .vault --silent."
        );
        assert_eq!(
            shown(declined, CommandPrefix::Dot),
            format!(
                "Error: {}",
                decline_not_told(".session", ".vault", &send_failure())
            )
        );
    }

    #[test]
    fn under_slash_the_hold_and_decline_errors_keep_peer_text_and_slash_their_hints() {
        assert_eq!(
            shown(answer_held_by_envoy(".vault"), CommandPrefix::Slash),
            "Error: `.vault` is being answered by the envoy right now, so no file can go with an answer yet; answer without `--attach`, or wait for its hold to lapse, then /mesh envoy answer .vault --attach <path>."
        );
        assert_eq!(
            shown(
                decline_not_told(".session", ".vault", &send_failure()),
                CommandPrefix::Slash
            ),
            "Error: Could not tell .session that you declined (No path to .vault is known; `/mesh people list` lists what this node has heard from); .vault stays pending. Retry, or remove it without a message with /mesh envoy dismiss .vault --silent."
        );
    }

    #[test]
    fn a_decline_keeps_each_link_of_an_unquoted_send_failure() {
        let err =
            anyhow!("`.mesh people list` shows when it was last heard").context("The link failed");
        assert_eq!(
            shown(decline_not_told("Tia", "p1", &err), CommandPrefix::Slash),
            "Error: Could not tell Tia that you declined (The link failed: `/mesh people list` shows when it was last heard); p1 stays pending. Retry, or remove it without a message with /mesh envoy dismiss p1 --silent."
        );
    }
}
