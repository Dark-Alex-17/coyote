use super::*;
use crate::mesh::artifact_grants::{ArtifactGrants, ArtifactServing, own_artifact_exists};

pub(super) struct DestinationState {
    dest: Arc<Mutex<SingleInputDestination>>,
    hash: AddressHash,
    /// The name hash requests claim as their origin; moves with `dest` on a rekey.
    pub(super) origin: OriginName,
    instance_id: String,
    /// `None` only once the runtime has stopped and released it.
    lock: Option<InstanceLock>,
    pub(super) last_announce: Option<Instant>,
}

/// The files one mesh instance id owns under the cache dir: its lock, its stores, its
/// pending questions and its registry row. A key, not an owner: what it opens is handed
/// back to the caller, which holds it.
#[derive(Debug, Clone)]
pub(super) struct InstanceScope {
    cache_dir: PathBuf,
    instance_id: String,
}

struct InstanceStores {
    grants: GrantStore,
    artifact_grants: ArtifactGrants,
    sent_threads: SentThreads,
    card_cadence: CardCadence,
    envoy_memory: Option<Arc<EnvoySessions>>,
}

pub(super) struct InstanceQuestions {
    pub(super) store: PendingStore,
    pub(super) inbound: InboundStore,
    pub(super) pending: Vec<PendingRecord>,
}

/// The stores a fork rebind has taken off the runtime so far, in the order taken: a
/// re-key that fails puts back exactly these.
pub(super) struct Rebinding<'a> {
    scope: &'a InstanceScope,
    runtime: &'a MeshRuntime,
    grants: Option<Arc<GrantStore>>,
    artifact_grants: Option<Arc<ArtifactGrants>>,
    sent_threads: Option<Arc<SentThreads>>,
    card_cadence: Option<BoundRefusals>,
    /// The outer `None` means the envoy memory was not rebound; the inner one is the
    /// runtime's memory while `mesh.envoy_memory` is off.
    envoy_memory: Option<Option<Arc<EnvoySessions>>>,
}

impl Rebinding<'_> {
    /// Serves the runtime's file shares and artifacts from the scope's grant stores, so a
    /// fork honours its own grants and lends; either store failing to open leaves both
    /// current ones in place.
    pub(super) fn rebind_grants(&mut self, now: SystemTime) -> Result<()> {
        let grants = GrantStore::open(&self.scope.cache_dir, &self.scope.instance_id, now)
            .context(
                "The fork's grant store could not be opened, so the session still serves the original instance",
            )?;
        let cache_dir = &self.scope.cache_dir;
        let artifact_grants =
            ArtifactGrants::open(cache_dir, &self.scope.instance_id, now, |id| {
                own_artifact_exists(cache_dir, id)
            })
            .context(
                "The fork's artifact grant store could not be opened, so the session still serves the original instance",
            )?;
        self.grants = Some(self.runtime.serving().swap_grants(Arc::new(grants)));
        self.artifact_grants = Some(
            self.runtime
                .artifacts
                .swap_grants(Arc::new(artifact_grants)),
        );
        Ok(())
    }

    /// Records the runtime's threads into the scope's sent-threads list, so a fork
    /// continues only the threads it sends or receives itself. A list that cannot be
    /// opened puts back what was taken so far before the error is returned.
    pub(super) fn rebind_sent_threads(&mut self) -> Result<()> {
        match SentThreads::open(&self.scope.cache_dir, &self.scope.instance_id) {
            Ok(threads) => {
                self.sent_threads = Some(self.runtime.sent_threads.swap(Arc::new(threads)));
                Ok(())
            }
            Err(err) => {
                self.restore();
                Err(err.context(
                    "The fork's sent-threads list could not be opened, so the session still serves the original instance and its grants. Move the fork's sent-threads file named below aside, then fork again.",
                ))
            }
        }
    }

    /// Holds the runtime's background card fetches to the scope's card-refusal list,
    /// pruned as `start` would, so a fork stops asking only the peers that refused it;
    /// the rest of the cadence carries on. A list that cannot be opened puts back what
    /// was taken so far before the error is returned.
    pub(super) fn rebind_card_cadence(&mut self) -> Result<()> {
        let peers = &self.runtime.peers;
        match self.runtime.card_cadence.rebind_refusals(
            card_refusals_path(&self.scope.cache_dir, &self.scope.instance_id),
            |destination| peers.get(destination).is_some(),
        ) {
            Ok(original) => {
                self.card_cadence = Some(original);
                Ok(())
            }
            Err(err) => {
                self.restore();
                Err(err.context(
                    "The fork's card-refusal list could not be opened, so the session still serves the original instance, its grants and its sent threads. Move the fork's card-refusals file named below aside, then fork again.",
                ))
            }
        }
    }

    /// Remembers the runtime's envoy conversations into the scope's memory, pruned as
    /// `start` would; the last rebind, which cannot fail. The displaced store's directory
    /// is left as it is: the fork never reads it. A no-op while `mesh.envoy_memory` is off.
    pub(super) fn rebind_envoy_memory(&mut self) {
        let store = EnvoySessions::open(
            &self.scope.cache_dir,
            &self.scope.instance_id,
            &self.runtime.envoy_memory_config,
        )
        .map(Arc::new);
        if let Some(store) = &store {
            prune_envoy_memory(store);
        }
        self.envoy_memory = Some(self.runtime.envoy_memory.swap(store));
    }

    /// Puts back what was taken, in the order it was taken, without touching the disk.
    /// Each store goes back once, so a later call puts back nothing.
    pub(super) fn restore(&mut self) {
        if let Some(grants) = self.grants.take() {
            self.runtime.serving().swap_grants(grants);
        }
        if let Some(grants) = self.artifact_grants.take() {
            self.runtime.artifacts.swap_grants(grants);
        }
        if let Some(threads) = self.sent_threads.take() {
            self.runtime.sent_threads.store(threads);
        }
        if let Some(refusals) = self.card_cadence.take() {
            self.runtime.card_cadence.restore_refusals(refusals);
        }
        if let Some(store) = self.envoy_memory.take() {
            self.runtime.envoy_memory.store(store);
        }
    }
}

impl InstanceScope {
    pub(super) fn new(cache_dir: &Path, instance_id: &str) -> Self {
        Self {
            cache_dir: cache_dir.to_path_buf(),
            instance_id: instance_id.to_string(),
        }
    }

    fn acquire_lock(&self) -> Result<InstanceLock> {
        InstanceLock::acquire(&self.cache_dir, &self.instance_id)
    }

    /// Opens the stores a start serves from. The order is load-bearing: a store that
    /// refuses ends the start with every later one unopened, so the disk changes a later
    /// open makes (the shared sent-threads leftover deleted, the envoy memory pruned)
    /// never happen. `known_peer` says which card refusals are kept.
    fn open_stores(
        &self,
        config: &MeshConfig,
        known_peer: impl Fn(&str) -> bool,
        #[cfg(all(test, unix))] pending_grants: PendingGrants,
    ) -> Result<InstanceStores> {
        let grants = GrantStore::open(&self.cache_dir, &self.instance_id, SystemTime::now())?;
        let artifact_grants = ArtifactGrants::open(
            &self.cache_dir,
            &self.instance_id,
            SystemTime::now(),
            |id| own_artifact_exists(&self.cache_dir, id),
        )?;
        let sent_threads = SentThreads::open(&self.cache_dir, &self.instance_id)?;
        let card_cadence =
            CardCadence::persisted(card_refusals_path(&self.cache_dir, &self.instance_id))?;
        #[cfg(all(test, unix))]
        let card_cadence = card_cadence.with_pending_grants(pending_grants);
        card_cadence.prune_refusals(known_peer);
        let envoy_memory =
            EnvoySessions::open(&self.cache_dir, &self.instance_id, &config.envoy_memory)
                .map(Arc::new);
        if let Some(store) = &envoy_memory {
            prune_envoy_memory(store);
        }
        Ok(InstanceStores {
            grants,
            artifact_grants,
            sent_threads,
            card_cadence,
            envoy_memory,
        })
    }

    /// The instance's pending and inbound stores, with the questions the pending file
    /// holds reopened as `reopen_pending` says.
    pub(super) fn open_questions(&self) -> InstanceQuestions {
        let store = PendingStore::new(&self.cache_dir, &self.instance_id);
        let inbound = InboundStore::new(&self.cache_dir, &self.instance_id);
        let pending = reopen_pending(&store);
        InstanceQuestions {
            store,
            inbound,
            pending,
        }
    }

    /// Starts moving `runtime`'s stores onto this instance, with nothing taken yet.
    pub(super) fn rebinding<'a>(&'a self, runtime: &'a MeshRuntime) -> Rebinding<'a> {
        Rebinding {
            scope: self,
            runtime,
            grants: None,
            artifact_grants: None,
            sent_threads: None,
            card_cadence: None,
            envoy_memory: None,
        }
    }

    fn register(&self, row: InstanceRow) {
        instances::register(&self.cache_dir, &self.instance_id, row);
    }

    fn unregister(&self) {
        instances::unregister(&self.cache_dir, &self.instance_id);
    }
}

/// The instance and destination the node speaks for, readable without waiting on the
/// `destination` mutex: the peer surface and the pending store are asked for them on
/// paths that cannot `.await`.
struct CurrentIds {
    instance_id: String,
    destination_hash: String,
}

/// Who typed the destination a contact is for, which decides whether one the peer table
/// lacks is asked of the network. The two differ on purpose: a destination whose trust
/// record is bound to a blocked identity is asked for when the user types it, so the
/// refusal can name the identity that answers, and never for a model, since no grant
/// could cover it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AskPolicy {
    /// A model's tool call: the network is asked only when
    /// `TrustStore::may_be_asked_for` allows it, meaning a grant could cover the
    /// destination, or, through `MeshRuntime::ask_refusal`, when it is one of your own
    /// running sessions, so a model cannot send path requests at will.
    ModelCalled,
    /// A command the user typed: the network is asked unless the trust list denies the
    /// destination outright, whatever identity answers for it.
    HumanTyped,
}

/// Why an `AskPolicy` will not ask the network for a destination the peer table lacks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AskRefusal {
    /// No grant could cover the destination.
    NoGrant,
    /// The trust list denies the destination; the verdict says so.
    Denied(Verdict),
}

impl AskPolicy {
    /// `None` when this policy asks the network for `destination`, unheard.
    pub(crate) fn ask_refusal(self, trust: &TrustStore, destination: &str) -> Option<AskRefusal> {
        match self {
            Self::ModelCalled => {
                (!trust.may_be_asked_for(destination)).then_some(AskRefusal::NoGrant)
            }
            Self::HumanTyped => {
                let verdict = trust.authorize("", destination);
                (verdict.rule == Rule::DestinationDenied).then_some(AskRefusal::Denied(verdict))
            }
        }
    }
}

/// Why `MeshRuntime::contact` refused a destination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ContactRefusal {
    /// Not a full session hash, not to be asked for, or not allowed for the identity
    /// heard at it: one refusal for all, so a caller learns nothing about which.
    NotTrusted,
    /// The network was asked for the destination and no row was filed.
    Unheard {
        destination: String,
        miss: FirstContactMiss,
    },
    /// The destination is this session's own, `own`.
    OwnSession { own: String },
}

/// Why `MeshRuntime::contact_row` hands no row on.
#[derive(Debug, Clone)]
pub(crate) enum RowRefusal {
    /// The destination is this session's own, `own`.
    OwnSession { own: String },
    /// The peer table lacks the destination and the policy does not ask for it.
    Unasked(AskRefusal),
}

/// A destination `MeshRuntime::trusted_contact` allowed, with the row it was allowed on.
/// Only that gate makes one, so a request carrying it has been judged.
#[derive(Debug)]
pub(crate) struct TrustedContact {
    destination: String,
    peer: PeerRecord,
}

impl TrustedContact {
    pub(crate) fn destination(&self) -> &str {
        &self.destination
    }

    pub(in crate::mesh) fn into_parts(self) -> (String, PeerRecord) {
        (self.destination, self.peer)
    }
}

/// One in-process Reticulum node: a transport over the configured interfaces, one destination
/// derived from the session's mesh instance id, and the tasks that announce it and track peers.
pub(crate) struct MeshRuntime {
    pub(super) fingerprint: String,
    /// The start gave this node's existing identity its `this node` grant, which the
    /// caller tells the user about once; a key minted by the start is granted silently.
    self_trust_seeded_on_upgrade: bool,
    pub(super) transport_identity: TransportIdentity,
    app_data: Vec<u8>,
    pub(super) announce: bool,
    display_name: Option<String>,
    about: Option<String>,
    person_name: Option<String>,
    share_session_name: bool,
    steering_enabled: bool,
    peer_limits: PeerLimitConfig,
    request_timeouts: RequestTimeouts,
    inline_max_bytes: u64,
    /// The directory `mesh.fetch.inbox_dir` resolved to at node start; `None` stages
    /// under the cache dir.
    inbox_dir: Option<PathBuf>,
    pub(super) cache_dir: PathBuf,
    serving: Arc<FetchServing>,
    /// The lends artifact requests are answered from, bound to the instance the node
    /// currently serves like the grants: a re-key's `Rebinding` re-points it at the
    /// fork's file.
    pub(super) artifacts: ArtifactServing,
    /// The work root a worker started the node with; `None` for every other node.
    worker_work_root: Option<PathBuf>,
    /// What the envoy remembers of each peer thread; `None` while `mesh.envoy_memory`
    /// is off. Bound to the instance the node currently serves: a re-key's `Rebinding`
    /// re-points it at the fork's store.
    envoy_memory: ArcSwapOption<EnvoySessions>,
    envoy_memory_config: EnvoyMemoryConfig,
    /// The threads this instance has sent or received, which the tools accept as a
    /// thread to continue. Bound to the instance the node currently serves, like the
    /// grants: a re-key's `Rebinding` re-points it at the fork's file.
    sent_threads: ArcSwap<SentThreads>,
    memory: PeerMemory,
    card_memory: CardMemory,
    pub(super) card_cadence: CardCadence,
    /// The local rnsd's row with what it is doing.
    pub(super) interface_states: RwLock<Vec<InterfaceStatus>>,
    /// The local rnsd the node attached to.
    watched_interfaces: Vec<WatchedInterface>,
    /// The transport's interface events, subscribed before any interface joined; `None`
    /// once the interface watcher has taken them.
    pub(super) interface_events: parking_lot::Mutex<Option<broadcast::Receiver<InterfaceEvent>>>,
    hooks: MeshHooks,
    /// `None` once `shutdown` has released this owner. `shutdown` stops the transport
    /// explicitly, which cancels its tasks; the clones requests hold only keep the memory
    /// alive until the last of them finishes. The request handler holds only a `Weak`
    /// reference: an inbound request still being handled ends with the transport.
    transport: Mutex<Option<Arc<Transport>>>,
    interfaces: Mutex<Vec<JoinedInterface>>,
    /// The reader of the local rnsd's interface stats; every started node has one.
    rnsd_lan: Option<RnsdLanReader>,
    /// The rnsd TCP interfaces that went offline or came back and the host interfaces
    /// whose addresses changed, with when, as the interface watcher saw them.
    pub(super) interface_transitions: InterfaceTransitions,
    /// This node's own interfaces' state and the paths a network change made suspect.
    pub(super) route_book: RouteBook,
    pub(super) destination: Mutex<DestinationState>,
    /// Held shared for the node's lifetime so no process rotates the key it announces
    /// under; `None` once `shutdown` has released it. Outside `DestinationState` because a
    /// rekey replaces that whole value and the identity does not change with it.
    identity_lock: parking_lot::Mutex<Option<IdentityLock>>,
    ids: RwLock<CurrentIds>,
    /// This node's row in the instance registry, as filed under the current instance id:
    /// `rekey` moves it to the fork's id and destination and `shutdown` removes it.
    instance_row: parking_lot::Mutex<InstanceRow>,
    pub(super) peers: Arc<PeerTable>,
    pub(super) last_failures: LastFailures,
    pending_connects: crate::mesh::connects::PendingConnects,
    propagation_nodes: Arc<PropagationNodeTable>,
    pub(super) configured_propagation_nodes: Arc<ConfiguredPropagationNodes>,
    pub(super) trust: Arc<TrustStore>,
    request_handler: Arc<LibraryHandler>,
    dispatcher: Arc<Dispatcher>,
    knock_gate: Arc<KnockGate>,
    /// Where fetched peer messages go; attached by the slot the node is installed into.
    pub(super) peer_surface: parking_lot::Mutex<Option<Weak<dyn PeerSurface>>>,
    /// Where access requests are admitted; attached by the same slot.
    access_surface: parking_lot::Mutex<Option<Weak<dyn AccessSurface>>>,
    /// When `start` finished joining; the heartbeat's ticks are counted from here.
    joined_at: SystemTime,
    /// When this node last sent an announce, whichever destination and whatever the
    /// cause: the start announce, a connect or reconnect, the heartbeat or a re-key.
    /// Readable without the `destination` lock, unlike the floor `DestinationState` keeps.
    last_announce_at: ArcSwapOption<SystemTime>,
    /// Held for the length of one propagation fetch; a second caller is refused, never
    /// queued behind the first.
    fetching: Mutex<()>,
    /// The automatic propagation sync's interval, `None` while it is off, which a fetch
    /// that failed names as when it is tried again. Read from the same config, through
    /// the same `propagation_sync_every`, as the idle driver's `SyncSchedule`.
    pub(super) sync_every: Option<Duration>,
    /// The held messages this process left on the propagation node for another session
    /// of the identity, which later fetches neither ask for again nor name as read.
    left_for_sessions: parking_lot::Mutex<propagation_fetch::LeftIds>,
    /// Held across one knock's or message's propagation-node post. `propagate` needs calls
    /// for the same node serialised, so a second poster waits here rather than sharing
    /// the out-link.
    posting: Mutex<()>,
    cancel: CancellationToken,
    tasks: parking_lot::Mutex<Vec<JoinHandle<()>>>,
    /// Every request's path and deadlines in the order they were made, for the tests
    /// that pin which deadline a path hands the client; those tests drive a live node,
    /// which the loopback fixtures only do on unix.
    #[cfg(all(test, unix))]
    requests_made: parking_lot::Mutex<Vec<(String, RequestOptions)>>,
    /// An error the next request ends with before it touches the wire, for the tests that
    /// pin how a caller routes a failure loopback cannot stage.
    #[cfg(all(test, unix))]
    next_request_error: parking_lot::Mutex<Option<RequestError>>,
}

impl MeshRuntime {
    /// Brings a node up for `session` and returns it running. Validation comes first so a bad
    /// config touches nothing on disk; the instance lock is taken before the identity is minted
    /// so a refused start never creates a key. A trust list that does not load refuses the
    /// start outright: the node never serves against a partial list.
    pub(crate) async fn start(
        config: &MeshConfig,
        function_calling_support: bool,
        session: &mut Session,
        paths: MeshPaths,
        options: NodeOptions,
    ) -> Result<Arc<Self>> {
        // `validate` is a no-op while `enabled` is false, and the caller is about to turn the
        // mesh on, so the checks have to run against the enabled view of the config.
        let mut enabled_view = config.clone();
        enabled_view.enabled = true;
        enabled_view.validate(function_calling_support)?;
        let endpoint = config.rnsd.endpoint();
        let app_data = announce_app_data(config, options.agent.as_deref())?;
        let trust = Arc::new(TrustStore::open(&paths.config_dir)?);
        let (grants, granted) = mpsc::unbounded_channel();
        #[cfg(all(test, unix))]
        let pending_grants = PendingGrants::default();
        trust.set_observer(Arc::new(CadenceTrustObserver {
            inner: Arc::new(TrustHookObserver(options.hooks.clone())),
            grants,
            #[cfg(all(test, unix))]
            pending: pending_grants.clone(),
        }));
        trust.set_collision_protection(config.collision_protection);

        let instance_id = session.ensure_mesh_instance_id().to_string();
        let scope = InstanceScope::new(&paths.cache_dir, &instance_id);
        let lock = scope.acquire_lock()?;
        let identity_lock = IdentityLock::share(&paths.identity_path)?;
        let minted = !paths.identity_path.exists();
        let core_identity = identity::load_or_mint_identity(&paths.identity_path)?;
        let fingerprint = identity::fingerprint(&core_identity);
        trust.set_own_identity(&fingerprint)?;
        let transport_identity = to_transport_private_identity(&core_identity);
        let peers = Arc::new(PeerTable::load(
            mesh_cache_dir(&paths.cache_dir).join("peers.json"),
            SystemTime::now(),
        )?);
        peers.claim_served(&instance_id);
        let propagation_nodes = Arc::new(PropagationNodeTable::load_pinned(
            mesh_cache_dir(&paths.cache_dir).join(PROPAGATION_NODE_TABLE_FILE),
            SystemTime::now(),
            &config.propagation_node_addresses(),
        )?);
        let InstanceStores {
            grants,
            artifact_grants,
            sent_threads,
            card_cadence,
            envoy_memory,
        } = scope.open_stores(
            config,
            |destination| peers.get(destination).is_some(),
            #[cfg(all(test, unix))]
            pending_grants,
        )?;
        let inbox_dir = config
            .fetch
            .inbox_dir_with(|configured| (options.translate_inbox_dir)(configured));
        if let (Some(configured), Some(resolved)) =
            (config.fetch.inbox_dir.as_deref(), inbox_dir.as_deref())
            && resolved != configured
        {
            info!(
                "mesh.fetch.inbox_dir '{}' not found; resolved to sandboxed path '{}'",
                configured.display(),
                resolved.display()
            );
        }
        let serving = FetchServing::new(
            paths.config_dir,
            paths.cache_dir.clone(),
            inbox_dir.clone(),
            config.fetch.max_bytes,
            grants,
            options.hooks.clone(),
        );
        // Only a worker hands the node its work root, so only a worker serves artifacts.
        let worker_work_root = options.work_root.clone();
        let serving = Arc::new(match worker_work_root.clone() {
            Some(work_root) => serving.with_worker_work_root(work_root),
            None => serving.with_work_root(config.worker.work_root_in(&paths.cache_dir)),
        });

        let transport = Transport::new(transport_config_with(
            SCOPE_APP_NAME,
            &transport_identity,
            false,
            options.stamp_policy(),
        ));
        // Every stream is subscribed before an interface is joined so nothing is missed.
        let announces = transport.recv_announces().await;
        let interface_events = transport.interface_events();
        let (label, events) = match join_local(&transport, &endpoint, options.connect_timeout).await
        {
            Joined::Attached { label, events } => (label, events),
            Joined::NotReached { message } => {
                abandon_start(Arc::new(transport), Vec::new(), None).await;
                bail!(message);
            }
        };
        debug!("Joined mesh interface {label}");
        info!("Mesh interface {label} connected");
        let states = vec![InterfaceStatus {
            label: label.clone(),
            endpoint: endpoint.to_string(),
            state: InterfaceState::Connected,
        }];
        let watched = vec![WatchedInterface::Local {
            index: 0,
            label: label.clone(),
            endpoint,
            events: parking_lot::Mutex::new(Some(events)),
        }];
        let joined = vec![JoinedInterface::Local { label }];
        let transport = Arc::new(transport);
        let (knock_sink, knock_rx) = ChannelKnockSink::new(KNOCK_QUEUE_CAPACITY);
        let dispatcher = Arc::new(Dispatcher::new(trust.clone(), knock_sink));
        let request_handler = Arc::new(LibraryHandler::new(dispatcher.clone()));
        let deadline = tokio::time::Instant::now() + SHUTDOWN_GRACE;
        let (dest, hash, origin) = match register_destination(
            &transport,
            &transport_identity,
            &instance_id,
            &app_data,
            &request_handler,
            deadline,
        )
        .await
        {
            Ok(registered) => registered,
            Err(err) => {
                abandon_start(transport, joined, Some(&request_handler)).await;
                return Err(err.context(format!(
                    "The mesh session's address could not be registered within {}s",
                    SHUTDOWN_GRACE.as_secs()
                )));
            }
        };
        let mut last_announce = None;
        let last_announce_at = ArcSwapOption::empty();
        if config.announce {
            match timeout(
                ANNOUNCE_STAMP_GRACE,
                announce_destination(&transport, &dest, &hash, &app_data, &last_announce_at),
            )
            .await
            {
                Ok(Ok(sent_at)) => last_announce = Some(sent_at),
                Ok(Err(err)) => {
                    abandon_start(transport, joined, Some(&request_handler)).await;
                    return Err(err);
                }
                Err(_) => {
                    abandon_start(transport, joined, Some(&request_handler)).await;
                    bail!(
                        "The mesh session did not show session address {} online within {}s",
                        hash.to_hex_string(),
                        ANNOUNCE_STAMP_GRACE.as_secs()
                    );
                }
            }
        }
        let self_trust_granted = seed_own_grant(&trust, &fingerprint, minted);
        // A sibling session sharing this home may have filed the farewell of this
        // session's previous run; this session is here, so its own row is never left.
        if peers.clear_left(&hash.to_hex_string()) {
            debug!(
                "Mesh cleared the farewell filed for this session's own destination {}; it has joined again",
                short(&hash.to_hex_string())
            );
        }
        debug!(
            "Started mesh node {} (instance {instance_id}) as destination {}",
            short(&fingerprint),
            short(&hash.to_hex_string())
        );
        let instance_row = InstanceRow::started_now(
            hash.to_hex_string(),
            session.name().to_string(),
            options.agent.clone(),
        );
        scope.register(instance_row.clone());

        // Nothing fallible may follow: a failure once the tasks exist would leak them.
        let knock_gate = Arc::new(KnockGate::new(
            trust.clone(),
            peers.clone(),
            KnockCache::new(&paths.cache_dir, config.knock_retention_hours),
            options.hooks.clone(),
        ));
        let pending_connects = crate::mesh::connects::PendingConnects::load(&paths.cache_dir);
        let rnsd_lan = Some(RnsdLanReader::new(
            options.rnsd.clone(),
            config.rnsd.instance(),
        ));
        let runtime = Arc::new(Self {
            fingerprint,
            self_trust_seeded_on_upgrade: self_trust_granted && !minted,
            transport_identity,
            app_data,
            announce: config.announce,
            display_name: config.display_name.clone(),
            about: config.about.clone(),
            person_name: config.person_name.clone(),
            share_session_name: config.share_session_name,
            steering_enabled: config.steering.enabled,
            peer_limits: PeerLimitConfig::from(config),
            request_timeouts: RequestTimeouts::from(config),
            inline_max_bytes: config.fetch.inline_max_bytes,
            inbox_dir,
            cache_dir: paths.cache_dir,
            serving,
            artifacts: ArtifactServing::new(artifact_grants),
            worker_work_root,
            envoy_memory: ArcSwapOption::new(envoy_memory),
            envoy_memory_config: config.envoy_memory.clone(),
            sent_threads: ArcSwap::from_pointee(sent_threads),
            memory: PeerMemory::default(),
            card_memory: CardMemory::default(),
            card_cadence,
            interface_states: RwLock::new(states),
            watched_interfaces: watched,
            interface_events: parking_lot::Mutex::new(Some(interface_events)),
            hooks: options.hooks,
            transport: Mutex::new(Some(transport.clone())),
            interfaces: Mutex::new(joined),
            rnsd_lan,
            interface_transitions: InterfaceTransitions::default(),
            route_book: RouteBook::default(),
            destination: Mutex::new(DestinationState {
                dest,
                hash,
                origin,
                instance_id: instance_id.clone(),
                lock: Some(lock),
                last_announce,
            }),
            identity_lock: parking_lot::Mutex::new(Some(identity_lock)),
            ids: RwLock::new(CurrentIds {
                instance_id,
                destination_hash: hash.to_hex_string(),
            }),
            instance_row: parking_lot::Mutex::new(instance_row),
            peers,
            last_failures: LastFailures::default(),
            pending_connects,
            propagation_nodes,
            configured_propagation_nodes: Arc::new(ConfiguredPropagationNodes::new(
                config.propagation_node_addresses(),
            )),
            trust,
            request_handler,
            dispatcher,
            knock_gate,
            peer_surface: parking_lot::Mutex::new(None),
            access_surface: parking_lot::Mutex::new(None),
            joined_at: SystemTime::now(),
            last_announce_at,
            fetching: Mutex::new(()),
            sync_every: config.propagation_sync_every(),
            left_for_sessions: parking_lot::Mutex::default(),
            posting: Mutex::new(()),
            cancel: CancellationToken::new(),
            tasks: parking_lot::Mutex::new(Vec::new()),
            #[cfg(all(test, unix))]
            requests_made: parking_lot::Mutex::new(Vec::new()),
            #[cfg(all(test, unix))]
            next_request_error: parking_lot::Mutex::new(None),
        });
        runtime
            .dispatcher
            .set_observer(Arc::new(AllowedRequestHook {
                peers: runtime.peers.clone(),
                runtime: Arc::downgrade(&runtime),
            }));
        runtime.register_task(tokio::spawn(receive_announces(
            announces,
            runtime.peers.clone(),
            runtime.trust.clone(),
            runtime.propagation_nodes.clone(),
            runtime.hooks.clone(),
            Arc::downgrade(&runtime),
            runtime.cancellation_token(),
        )));
        runtime.register_task(tokio::spawn(drain_knocks(
            knock_rx,
            runtime.knock_gate.clone(),
            runtime.cancellation_token(),
        )));
        runtime.register_task(tokio::spawn(sweep_peers(
            Arc::downgrade(&runtime),
            runtime.cancellation_token(),
        )));
        runtime.register_task(tokio::spawn(persist_tables_periodically(
            runtime.peers.clone(),
            runtime.propagation_nodes.clone(),
            runtime.cancellation_token(),
        )));
        runtime.register_task(tokio::spawn(drive_card_cadence(
            granted,
            Arc::downgrade(&runtime),
            runtime.cancellation_token(),
        )));
        runtime
            .trust()
            .attach_envoy_memory(Arc::downgrade(&runtime) as Weak<dyn EnvoyMemorySink>);
        runtime
            .trust()
            .attach_sibling_trust(Arc::new(CardStopsOnSiblingTrust(Arc::downgrade(&runtime))));
        runtime.trust().attach_instance_registry(&runtime.cache_dir);
        if config.envoy_memory.enabled {
            let swept = Arc::downgrade(&runtime);
            runtime.register_task(tokio::spawn(sweep_envoy_memory(
                move || swept.upgrade().and_then(|runtime| runtime.envoy_memory()),
                runtime.cancellation_token(),
            )));
        }
        if let Some(days) = config.envoy_memory.prune_unused_after_days {
            let swept = Arc::downgrade(&runtime);
            runtime.register_task(tokio::spawn(sweep_unused_envoy_stores(
                runtime.cache_dir.clone(),
                config.envoy_memory.clone(),
                days,
                move || swept.upgrade().map(|runtime| runtime.current_instance_id()),
                SystemTime::now,
                runtime.cancellation_token(),
            )));
        }
        if config.announce {
            runtime.register_task(tokio::spawn(announce_periodically(
                Arc::downgrade(&runtime),
                runtime.cancellation_token(),
            )));
        }
        Ok(runtime)
    }

    /// Test oracle: `instance_id` read under the destination lock, checked against the cache.
    #[cfg(all(test, unix))]
    pub(crate) async fn instance_id(&self) -> String {
        self.destination.lock().await.instance_id.clone()
    }

    /// `instance_id` without the wait, from the cache `start` fills and `rekey` moves.
    pub(crate) fn current_instance_id(&self) -> String {
        self.ids.read().instance_id.clone()
    }

    /// `destination_hash` without the wait, from the cache `start` fills and `rekey` moves.
    pub(crate) fn current_destination_hash(&self) -> String {
        self.ids.read().destination_hash.clone()
    }

    /// The peer table as this session shows and resolves it: every row but its own. A
    /// sibling session sharing the home files this one as a peer in the shared table, and
    /// the row stays there for the sibling; this session lists, offers and names from the
    /// rest, as it would alone.
    pub(crate) fn listed_peers(&self) -> Vec<PeerRecord> {
        let own = self.current_destination_hash();
        let mut rows = self.peers.snapshot();
        rows.retain(|peer| !peer.destination_hash.eq_ignore_ascii_case(&own));
        rows
    }

    /// `listed_peers`' row for `destination`: none for this session's own.
    pub(crate) fn listed_peer(&self, destination: &str) -> Option<PeerRecord> {
        if self.is_own_destination(destination) {
            return None;
        }
        self.peers.get(destination)
    }

    /// Whether `destination` is this session's own destination hash, in any case.
    pub(crate) fn is_own_destination(&self, destination: &str) -> bool {
        destination.eq_ignore_ascii_case(&self.current_destination_hash())
    }

    /// The one trust gate for contacting `destination`: it must be a full session hash
    /// other than this session's own, and its peer-table row, or the row `policy` lets
    /// the network be asked for when the table has none, must belong to an identity the
    /// trust list allows there. Every miss but this session's own and an unanswered ask
    /// is the same `NotTrusted`. Returns the canonical hash with the row, and whether
    /// this call sent the path request that filed it, so the link that follows is a
    /// first contact. `contact_row`, `peer_asking_if_unheard` and `trusted_contact` are
    /// its parts, for a caller that has to speak between them.
    pub(crate) async fn contact(
        &self,
        destination: &str,
        policy: AskPolicy,
    ) -> Result<(String, PeerRecord, bool), ContactRefusal> {
        let destination = canonical_hash(destination).ok_or(ContactRefusal::NotTrusted)?;
        let (record, first_contact) = match self.contact_row(&destination, policy) {
            Ok(Some(record)) => (record, false),
            Ok(None) => match self.peer_asking_if_unheard(&destination).await {
                Ok(found) => found,
                Err(miss) => return Err(ContactRefusal::Unheard { destination, miss }),
            },
            Err(RowRefusal::OwnSession { own }) => return Err(ContactRefusal::OwnSession { own }),
            Err(RowRefusal::Unasked(_)) => return Err(ContactRefusal::NotTrusted),
        };
        let (destination, record) = self
            .trusted_contact(&destination, &record)
            .map_err(|_| ContactRefusal::NotTrusted)?
            .into_parts();
        Ok((destination, record, first_contact))
    }

    /// The row a contact with `destination` starts from: this session's own hash is
    /// refused, a listed row is taken, and a destination the table lacks is `Ok(None)`
    /// when `policy` asks the network for it. `destination` is canonical. The detailed
    /// refusal is for a person who typed the destination; a model-facing caller goes
    /// through `contact`, which collapses it into one refusal.
    pub(crate) fn contact_row(
        &self,
        destination: &str,
        policy: AskPolicy,
    ) -> Result<Option<PeerRecord>, RowRefusal> {
        if self.is_own_destination(destination) {
            return Err(RowRefusal::OwnSession {
                own: destination.to_string(),
            });
        }
        if let Some(record) = self.listed_peer(destination) {
            return Ok(Some(record));
        }
        match self.ask_refusal(policy, destination) {
            Some(refusal) => Err(RowRefusal::Unasked(refusal)),
            None => Ok(None),
        }
    }

    /// `AskPolicy::ask_refusal`, except that a model may also ask for one of your own
    /// sessions the registry lists as running: that set is bounded, so the self-trust
    /// seed still cannot send path requests for arbitrary destinations.
    pub(crate) fn ask_refusal(&self, policy: AskPolicy, destination: &str) -> Option<AskRefusal> {
        match policy.ask_refusal(&self.trust(), destination) {
            Some(AskRefusal::NoGrant)
                if policy == AskPolicy::ModelCalled
                    && self.own_sessions().contains_key(destination) =>
            {
                None
            }
            refusal => refusal,
        }
    }

    /// `contact`'s trust gate: the trust list's one verdict on `peer`'s identity at
    /// `destination`, which must allow it. The verdict is for a person who typed the
    /// destination; a model-facing caller goes through `contact`, which collapses it into
    /// one refusal.
    pub(crate) fn trusted_contact(
        &self,
        destination: &str,
        peer: &PeerRecord,
    ) -> Result<TrustedContact, Verdict> {
        let verdict = self.trust().authorize(&peer.identity_hash, destination);
        if verdict.decision != Decision::Allow {
            return Err(verdict);
        }
        Ok(TrustedContact {
            destination: destination.to_string(),
            peer: peer.clone(),
        })
    }

    /// The sessions of yours running on this cache dir, this one included, by the
    /// destination each serves, as the instance registry lists them. A session that has
    /// gone is never among them; `address_names` still resolves its name while the
    /// registry keeps its tombstone.
    pub(crate) fn own_sessions(&self) -> HashMap<String, String> {
        instances::live(&self.cache_dir)
            .into_iter()
            .map(|(destination, row)| (destination, row.session))
            .collect()
    }

    /// The registry's sessions of yours on this cache dir by the destination each
    /// serves, the running ones and the gone ones whose tombstones it still keeps, from
    /// one read.
    pub(crate) fn registered_sessions(&self) -> instances::Sessions {
        instances::by_destination(&self.cache_dir)
    }

    /// Whether `destination` is one of your own sessions that the registry keeps only as
    /// gone: its process on this computer has stopped, so nothing can answer at it.
    pub(crate) fn own_session_ended(&self, destination: &str) -> bool {
        let sessions = self.registered_sessions();
        sessions.gone.contains_key(destination) && !sessions.running.contains_key(destination)
    }

    /// The questions the other sessions on this cache dir asked and still wait on or
    /// have yet to collect, newest first, each with what the instance registry says of
    /// the session that asked it (`None` once its tombstone is pruned, or when it never
    /// had a row).
    pub(crate) fn other_sessions_asked(
        &self,
        now: SystemTime,
    ) -> Vec<(OtherSessionAsk, Option<InstanceSession>)> {
        let sessions = instances::sessions_by_instance(&self.cache_dir);
        other_sessions_asked(&self.cache_dir, &self.current_instance_id(), now)
            .into_iter()
            .map(|ask| {
                let session = sessions.get(&ask.instance_id).cloned();
                (ask, session)
            })
            .collect()
    }

    /// Files this node's registry row under `session`, the name the context now serves
    /// it for: a fork's name differs from the session the node started for.
    pub(crate) fn rename_session(&self, session: &str) {
        let mut row = self.instance_row.lock();
        row.session = session.to_string();
        instances::register(&self.cache_dir, &self.current_instance_id(), row.clone());
    }

    /// A trusted session at `destination` sent this node a message it filed: it served
    /// this node, which the background card fetch asks before it asks anything. Only a
    /// message that came over a live link lifts a refusal stop: one a propagation node
    /// held may predate the session's revoke, so it says nothing about its trust now.
    pub(crate) fn note_served_by(&self, destination: &str, via: PeerVia) {
        if !destination.is_empty() {
            self.peers.mark_served(destination);
            if via == PeerVia::Direct {
                self.card_cadence.lift(destination);
            }
            self.card_cadence.note_heard(destination);
        }
    }

    /// What every human-facing line names peers from; see `SessionDirectory::namer`.
    pub(crate) fn namer(&self) -> Namer {
        SessionDirectory::of(self).namer()
    }

    /// `namer` without the names peers advertised; see `SessionDirectory::owner_namer`.
    pub(crate) fn owner_namer(&self) -> Namer {
        SessionDirectory::of(self).owner_namer()
    }

    /// The identity the session at `destination` belongs to, for display: the one the
    /// peer table hears it under when the destination re-derives from it, else the one its
    /// trust record is bound to. A row's identity column is never taken on its word.
    pub(crate) fn identity_at(&self, destination: &str) -> Option<String> {
        self.peers()
            .get(destination)
            .filter(row_derives)
            .map(|peer| peer.identity_hash)
            .or_else(|| {
                self.trust()
                    .records()
                    .into_iter()
                    .find(|record| {
                        record.tier == Tier::Destination
                            && record.hash.eq_ignore_ascii_case(destination)
                    })
                    .and_then(|record| record.identity)
            })
    }

    /// `<user> / <session>` for the session at `destination`.
    pub(crate) fn who_at(&self, destination: &str) -> Who {
        self.namer()
            .who(self.identity_at(destination).as_deref(), destination)
    }

    /// `<user> / <session>` for the session at `destination` of `identity`.
    pub(crate) fn who(&self, identity: &str, destination: &str) -> Who {
        self.namer().who(Some(identity), destination)
    }

    /// Every session whose user is proven; see `SessionDirectory::known_sessions`.
    pub(crate) fn known_sessions(&self) -> Vec<(String, String)> {
        SessionDirectory::of(self).known_sessions()
    }

    /// Every name the human verbs resolve; see `SessionDirectory::address_names`.
    pub(crate) fn address_names(&self) -> Vec<AddressName> {
        SessionDirectory::of(self).address_names()
    }

    /// A peer's `NoAccess`, or its silence after the link came up, as every request path
    /// reports it: the peer as `<user> / <session>`, this node by its current
    /// destination. The sentence reaches tools' results unfenced, so the peer is named by
    /// your aliases or its hashes, never by a name it advertised.
    pub(crate) fn decline(&self, kind: DeclineKind, destination: &str) -> PeerDecline {
        let who = self
            .owner_namer()
            .who(self.identity_at(destination).as_deref(), destination)
            .to_string();
        match kind {
            DeclineKind::Refused => {
                PeerDecline::refused(destination, Some(&who), self.current_destination_hash())
            }
            DeclineKind::Silent => {
                PeerDecline::silent(destination, self.current_destination_hash()).named(Some(&who))
            }
        }
    }

    pub(crate) fn cache_dir(&self) -> &Path {
        &self.cache_dir
    }

    /// The envoy's conversation memory for the instance the node currently serves; a
    /// re-key re-points it to the fork's store, so a fork never reads the original's
    /// conversations. `None` while `mesh.envoy_memory` is off.
    pub(crate) fn envoy_memory(&self) -> Option<Arc<EnvoySessions>> {
        self.envoy_memory.load_full()
    }

    pub(crate) fn sent_threads(&self) -> Arc<SentThreads> {
        self.sent_threads.load_full()
    }

    /// The share root's serving state: the local size limit, the grant store and the
    /// case probe the `/list` and `/fetch` providers read.
    pub(crate) fn serving(&self) -> &Arc<FetchServing> {
        &self.serving
    }

    pub(crate) fn worker_work_root(&self) -> Option<&Path> {
        self.worker_work_root.as_deref()
    }

    /// What this node last heard from each peer: listing pages and claims.
    pub(crate) fn memory(&self) -> &PeerMemory {
        &self.memory
    }

    /// The last status card heard from each peer.
    pub(crate) fn card_memory(&self) -> &CardMemory {
        &self.card_memory
    }

    /// When the background card fetch last asked each session, and which refused it.
    pub(crate) fn card_cadence(&self) -> &CardCadence {
        &self.card_cadence
    }

    /// How the last direct request to `destination` in this run failed; `None` when none
    /// has, or the latest was answered.
    pub(crate) fn last_failure(&self, destination: &str) -> Option<LastFailure> {
        self.last_failures.get(destination)
    }

    /// The invite of session `destination` you replied to with `.mesh connect` and whose
    /// inviter has not accepted the reply code yet, as far as this node can tell: the
    /// row clears once that session answers a request.
    pub(crate) fn pending_connect(
        &self,
        destination: &str,
    ) -> Option<crate::mesh::connects::ConnectRecord> {
        self.pending_connects.get(destination)
    }

    /// Every `pending_connect`, by session.
    pub(crate) fn pending_connects(&self) -> HashMap<String, crate::mesh::connects::ConnectRecord> {
        self.pending_connects.all()
    }

    /// Where a file fetched from a peer is staged: under the directory
    /// `mesh.fetch.inbox_dir` resolved to at node start when set, else under the cache
    /// dir, keyed by the instance this node speaks for right now.
    pub(crate) fn inbox_staging(&self) -> InboxStaging {
        InboxStaging::for_instance_under(
            self.inbox_dir.as_deref(),
            &self.cache_dir,
            &self.current_instance_id(),
        )
    }

    pub(crate) fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    /// A sighting of another session of this node's own identity at instance `instance`,
    /// whose destination re-derives from the identity as a real announce's does.
    #[cfg(all(test, unix))]
    pub(crate) fn own_session_sighting(&self, instance: &str, display_name: &str) -> PeerSighting {
        let name = session_destination_name(instance);
        let announced = SingleInputDestination::new(self.transport_identity.clone(), name);
        PeerSighting {
            destination_hash: announced.desc.address_hash.to_hex_string(),
            identity_hash: self.fingerprint.clone(),
            name_hash: hex_lower(name.as_name_hash_slice()),
            public_key: None,
            display_name: Some(display_name.to_string()),
            protocol_version: 1,
        }
    }

    /// Takes `destination` as this session's own hash, so a test can make a row the
    /// transport holds a path to read as the own row: the transport files no path to a
    /// destination it serves, whoever announces it.
    #[cfg(all(test, unix))]
    pub(crate) fn take_as_own_destination(&self, destination: &str) {
        self.ids.write().destination_hash = destination.to_string();
    }

    pub(crate) fn self_trust_seeded_on_upgrade(&self) -> bool {
        self.self_trust_seeded_on_upgrade
    }

    /// The configured display name, as the status card carries it to trusted peers.
    pub(crate) fn display_name(&self) -> Option<&str> {
        self.display_name.as_deref()
    }

    /// The name this node's announces carry, label included, as a peer decodes it.
    #[cfg(all(test, unix))]
    pub(crate) fn announced_name(&self) -> Option<String> {
        AnnounceAppData::decode(&self.app_data)?.display_name
    }

    /// The configured `mesh.about` line, carried on the status card and nowhere else.
    pub(crate) fn about(&self) -> Option<&str> {
        self.about.as_deref()
    }

    /// The configured `mesh.person_name`, carried on the status card and, through it, on
    /// the envoy's brief, and nowhere else.
    pub(crate) fn person_name(&self) -> Option<&str> {
        self.person_name.as_deref()
    }

    /// `mesh.steering.enabled` as it stood when the node started: the node opt-in the
    /// steering policy reads.
    pub(crate) fn steering_enabled(&self) -> bool {
        self.steering_enabled
    }

    /// The name the session this node serves goes by, while `mesh.share_session_name` is
    /// on; it goes on the status card and, through it, on the envoy's brief, and in
    /// `mesh__whoami`'s answer to this session's own model.
    pub(crate) fn shared_session_name(&self) -> Option<String> {
        self.share_session_name
            .then(|| self.instance_row.lock().session.clone())
    }

    /// The label you gave the session this node serves, from any of your sessions on this
    /// config dir, while `mesh.share_session_name` is on; it goes on the status card in
    /// place of the session name, and in `mesh__whoami`'s answer the same way.
    pub(crate) fn shared_session_label(&self) -> Option<String> {
        if !self.share_session_name {
            return None;
        }
        self.namer().own_label(&self.current_destination_hash())
    }

    /// The per-peer ceilings the node was started with, for the slot that installs it.
    pub(crate) fn peer_limits(&self) -> PeerLimitConfig {
        self.peer_limits
    }

    /// The configured deadlines, for the paths that raise their own by them.
    pub(crate) fn request_timeouts(&self) -> RequestTimeouts {
        self.request_timeouts
    }

    #[cfg(all(test, unix))]
    pub(crate) fn requests_made(&self) -> Vec<(String, RequestOptions)> {
        self.requests_made.lock().clone()
    }

    #[cfg(all(test, unix))]
    pub(crate) fn fail_next_request(&self, err: RequestError) {
        *self.next_request_error.lock() = Some(err);
    }

    /// The ceilings an inbound message's parts are admitted under.
    pub(crate) fn part_limits(&self) -> PartLimits {
        PartLimits {
            inline_max_bytes: self.inline_max_bytes,
        }
    }

    /// `send_peer_foreground` for a message the human typed, which may carry a file they
    /// attached: a file carried by reference is first lent to the peer as a one-off grant
    /// under the message's id, so the peer may fetch it once within the default TTL. A
    /// send that then fails takes the grant back: the peer never heard of the file. A
    /// message with no reference part is sent as it is. `first_contact` and
    /// `proven_identity` are passed on to `send_peer_foreground`.
    pub(crate) async fn send_peer_lending_reference(
        &self,
        destination_hex: &str,
        message: &OutboundPeer,
        first_contact: bool,
        proven_identity: Option<&str>,
    ) -> Result<SendOutcome> {
        let references: Vec<String> = message
            .parts
            .iter()
            .filter_map(|part| match part {
                RawPart::File {
                    reference: Some(reference),
                    ..
                } => Some(reference.clone()),
                _ => None,
            })
            .collect();
        let grants = self.serving().grants();
        if !references.is_empty() {
            grants.grant(
                &message.id,
                destination_hex,
                &references,
                None,
                crate::mesh::grants::DEFAULT_GRANT_USES,
                SystemTime::now(),
            )?;
        }
        match self
            .send_peer_foreground(destination_hex, message, first_contact, proven_identity)
            .await
        {
            Ok(outcome) => Ok(outcome),
            Err(err) => {
                if !references.is_empty()
                    && let Err(revoke) = grants.revoke(&message.id, destination_hex)
                {
                    bail!(
                        "{err}; and the one-off grant lent to {} for it could not be taken back: {revoke:#}",
                        short(destination_hex)
                    );
                }
                Err(err.into())
            }
        }
    }

    /// Test oracle: `destination_hash` read under the destination lock, checked against the cache.
    #[cfg(all(test, unix))]
    pub(crate) async fn destination_hash(&self) -> String {
        self.destination.lock().await.hash.to_hex_string()
    }

    /// Human labels of the connected interfaces, in config order. A pending interface
    /// joins the list when the interface watcher sees it come up.
    #[cfg(all(test, unix))]
    pub(crate) fn interfaces(&self) -> Vec<String> {
        self.connected_interfaces()
            .map(|status| status.label)
            .collect()
    }

    #[cfg(all(test, unix))]
    fn connected_interfaces(&self) -> impl Iterator<Item = InterfaceStatus> {
        self.interface_states()
            .into_iter()
            .filter(|status| status.state == InterfaceState::Connected)
    }

    /// Every configured interface with its current state, in config order.
    pub(crate) fn interface_states(&self) -> Vec<InterfaceStatus> {
        self.interface_states.read().clone()
    }

    /// The interface transitions the watcher recorded this run, newest last.
    pub(crate) fn interface_transitions(&self) -> &InterfaceTransitions {
        &self.interface_transitions
    }

    /// The reader of the local rnsd's interface stats: the upstream watch reads through it.
    pub(crate) fn rnsd_reader(&self) -> Option<&RnsdLanReader> {
        self.rnsd_lan.as_ref()
    }

    /// The latest reading that reached the local rnsd, with no call; `None` with no reader
    /// or before any read has reached it.
    pub(crate) fn rnsd_reading_seen(&self) -> Option<RnsdReading> {
        self.rnsd_reader()?.reading_seen()
    }

    /// The reader as everything that judges by rnsd's state takes it (routes, the LAN row,
    /// the silent-LAN note).
    fn rnsd_known(&self) -> Option<&RnsdLanReader> {
        self.rnsd_lan.as_ref()
    }

    /// This node's routes over `transport`, for reading and replacing a stale path.
    pub(crate) fn routes<'a>(&'a self, transport: &'a Transport) -> Routes<'a> {
        Routes {
            transport,
            rnsd: self.rnsd_known(),
            transitions: &self.interface_transitions,
            book: &self.route_book,
        }
    }

    pub(crate) fn route_book(&self) -> &RouteBook {
        &self.route_book
    }

    /// The local rnsd the interface watcher follows, with its endpoint.
    pub(crate) fn watched_interfaces(&self) -> &[WatchedInterface] {
        &self.watched_interfaces
    }

    pub(crate) fn joined_at(&self) -> SystemTime {
        self.joined_at
    }

    /// What the local rnsd's AutoInterfaces read now, one caller at a time (no count when
    /// it runs none), and whether it has a TCP client interface online. `effort` says how
    /// long the rnsd read may take.
    pub(crate) async fn lan_reading(&self, effort: ReadEffort) -> RnsdReading {
        lan_reading(self.rnsd_known(), effort).await
    }

    /// `LAN_SILENT_NOTE` for an empty result the user asked for: when the peer table holds
    /// no row within `PEER_TTL` at `now`, the ones loaded from disk included, and the node
    /// is known to sit on no relay: no TCP client the local rnsd's latest reading had
    /// online (no call is made; a read at join and every later one keep that reading).
    /// The node must also have a LAN to be silent: a local rnsd whose latest reading had
    /// an AutoInterface; a node on relays alone never gets the multicast advice. `None`
    /// otherwise.
    ///
    /// When no read has reached the local rnsd yet (the read at join raced an rnsd still
    /// binding its RPC listener, and the quick read did not reach it either), what rnsd
    /// would say is unknown and reads as no relay and a LAN: the user asked why the
    /// answer is empty, and the multicast hint is the safer reply. A peer on disk still
    /// takes the note away.
    pub(crate) fn silent_lan_note(&self, now: SystemTime) -> Option<&'static str> {
        self.silent_lan_note_for(now, "an unresolved name", None)
    }

    fn silent_lan_note_for(
        &self,
        now: SystemTime,
        asked: &str,
        quick: Option<QuickRead>,
    ) -> Option<&'static str> {
        let reading = self.rnsd_known().map(RnsdLanReader::reading_seen);
        let (relay_online, has_lan) = reading.map_or((false, false), rnsd_note_inputs);
        let known = knows_peers(self.listed_peers().iter().map(|peer| peer.last_seen), now);
        let note = lan_silent_note(known, relay_online, has_lan);
        debug!(
            "Mesh silent-LAN note for {asked}: knows_peers {known}, on_relay {relay_online}, has_lan {has_lan}; rnsd {}{}; {}",
            match reading {
                None => "not attached".to_string(),
                Some(None) => "never reached (read as no relay and a LAN)".to_string(),
                Some(Some(seen)) => format!(
                    "read relay_online {}, LAN {}",
                    seen.relay_online,
                    match seen.lan {
                        None => "none (no AutoInterface)".to_string(),
                        Some(LanReading::Count(hosts)) => format!("{hosts} host(s)"),
                        Some(LanReading::Unknown) => "an AutoInterface with no count".to_string(),
                    }
                ),
            },
            match quick {
                Some(QuickRead::Reached) => ", the quick read reached it",
                Some(QuickRead::Failed) => ", the quick read did not reach it",
                Some(QuickRead::Skipped) =>
                    ", the quick read was skipped: another read was asking it",
                None => "",
            },
            if note.is_some() { "shown" } else { "not shown" }
        );
        note
    }

    /// `silent_lan_note` after a quick read of the local rnsd, for `.mesh people list`:
    /// one call on the short budget. A quick read that does not reach rnsd leaves the
    /// latest reading that did, the patient read at join or a later one, to decide.
    pub(crate) async fn silent_lan_note_now(&self, now: SystemTime) -> Option<&'static str> {
        let quick = match self.rnsd_lan.as_ref() {
            Some(reader) => Some(reader.read_quick_outcome().await.1),
            None => None,
        };
        self.silent_lan_note_for(now, "an empty people list", quick)
    }

    /// One patient read of the local rnsd, so its relay state is known before anyone asks;
    /// started once the node has joined. Nothing is told.
    pub(super) async fn read_rnsd_once(&self) {
        if let Some(reader) = &self.rnsd_lan {
            reader.read().await;
        }
    }

    /// When this node last sent an announce of any kind; `None` until it has sent one.
    pub(crate) fn last_announce_at(&self) -> Option<SystemTime> {
        self.last_announce_at.load().as_deref().copied()
    }

    /// Whether the node announces at all (`mesh.announce`).
    pub(crate) fn announces(&self) -> bool {
        self.announce
    }

    /// Records that the interface at `index` came up and returns its label; `None` when
    /// it was already connected or there is no such interface.
    pub(crate) fn mark_interface_connected(&self, index: usize) -> Option<String> {
        let mut states = self.interface_states.write();
        let status = states.get_mut(index)?;
        if status.state == InterfaceState::Connected {
            return None;
        }
        status.state = InterfaceState::Connected;
        Some(status.label.clone())
    }

    /// Records `state` for the interface at `index` and returns its label; `None` when it
    /// was already in that state or there is no such interface.
    pub(crate) fn mark_interface_state(
        &self,
        index: usize,
        state: InterfaceState,
    ) -> Option<String> {
        let mut states = self.interface_states.write();
        let status = states.get_mut(index)?;
        if status.state == state {
            return None;
        }
        status.state = state;
        Some(status.label.clone())
    }

    pub(crate) fn hooks(&self) -> &MeshHooks {
        &self.hooks
    }

    /// The shared peer table itself. Outside the mesh a row is read through
    /// `listed_peer`, `peer_row` or `contact_row`, each saying which view it takes.
    #[cfg(not(test))]
    pub(in crate::mesh) fn peers(&self) -> Arc<PeerTable> {
        self.peers.clone()
    }

    /// `peers` for the tests outside the mesh, which seed and read the table directly.
    #[cfg(test)]
    pub(crate) fn peers(&self) -> Arc<PeerTable> {
        self.peers.clone()
    }

    /// How many rows of the shared table, this session's own included, `keep` picks;
    /// nothing is copied, so a redraw can afford it.
    pub(crate) fn count_peers_matching(&self, keep: impl FnMut(&PeerRecord) -> bool) -> usize {
        self.peers.count_matching(keep)
    }

    /// The shared table's row for `destination` as heard, this session's own included
    /// when a sibling session filed it, for describing what was heard; a contact starts
    /// from `contact_row` instead.
    pub(crate) fn peer_row(&self, destination: &str) -> Option<PeerRecord> {
        self.peers.get(destination)
    }

    /// The LXMF propagation nodes heard so far, as `fetch_propagated` chooses among them.
    pub(crate) fn propagation_nodes(&self) -> Arc<PropagationNodeTable> {
        self.propagation_nodes.clone()
    }

    /// The propagation nodes `mesh.propagation_nodes` lists.
    pub(crate) fn configured_propagation_nodes(&self) -> &ConfiguredPropagationNodes {
        &self.configured_propagation_nodes
    }

    /// One round of `resolve_configured_nodes`, waited on. Whether a node was filed.
    #[cfg(all(test, unix))]
    pub(crate) async fn resolve_configured_propagation_nodes(&self) -> bool {
        let Some(transport) = self.transport_handle().await else {
            return false;
        };
        resolve_configured_nodes(
            &transport,
            &self.configured_propagation_nodes,
            &self.propagation_nodes,
            &self.cancel,
        )
        .await
    }

    /// The propagation node a post goes to (`select_for_posting`), or a fetch asks
    /// (`select`). While any configured node is not filed, whatever else is, one round of
    /// path requests for the ones the table lacks starts in the background (at most one
    /// per `CONFIGURED_NODE_ASK_GAP`), so the next post or sync finds it: on a public hub
    /// strangers' nodes are filed and would otherwise mask a pin that has not answered
    /// yet. Nothing waits on the round: this pick is made from the table as it stands.
    pub(crate) async fn propagation_node_for(
        &self,
        purpose: NodePurpose,
    ) -> Result<PropagationNode, NodeSelectionError> {
        let selected = match purpose {
            NodePurpose::Posting => self.propagation_nodes.select_for_posting(),
            NodePurpose::Fetching => self.propagation_nodes.select(),
        };
        self.resolve_configured_propagation_nodes_in_background(|| {})
            .await;
        selected
    }

    /// One round of `resolve_configured_nodes` in the background, with `filed` run when it
    /// filed a node. Nothing starts while the table holds every configured node.
    pub(crate) async fn resolve_configured_propagation_nodes_in_background(
        &self,
        filed: impl FnOnce() + Send + 'static,
    ) {
        if self
            .configured_propagation_nodes
            .missing(&self.propagation_nodes, SystemTime::now())
            .is_empty()
        {
            return;
        }
        let Some(transport) = self.transport_handle().await else {
            return;
        };
        let configured = self.configured_propagation_nodes.clone();
        let table = self.propagation_nodes.clone();
        let cancel = self.cancellation_token();
        tokio::spawn(async move {
            if resolve_configured_nodes(&transport, &configured, &table, &cancel).await {
                filed();
            }
        });
    }

    /// Open to the rest of the crate because more than the mesh reads the list: the
    /// `.mesh access` verbs edit it, the views and completion render it, and the envoy
    /// asks it whether it knows an identity. A contact is judged by `trusted_contact`.
    pub(crate) fn trust(&self) -> Arc<TrustStore> {
        self.trust.clone()
    }

    /// The gate every inbound request passes; providers register their paths on it.
    /// `register` returns the provider it displaced, a placeholder counting as nothing
    /// displaced; `/knock` is owned by the dispatcher itself and registering it is refused.
    pub(crate) fn dispatcher(&self) -> Arc<Dispatcher> {
        self.dispatcher.clone()
    }

    /// Where every knock lands, from a link or from a propagation node.
    #[cfg(not(test))]
    pub(in crate::mesh) fn knock_gate(&self) -> Arc<KnockGate> {
        self.knock_gate.clone()
    }

    /// `knock_gate` for the tests outside the mesh, which plant knocks and read the gate.
    #[cfg(test)]
    pub(crate) fn knock_gate(&self) -> Arc<KnockGate> {
        self.knock_gate.clone()
    }

    /// The cached knocks not yet expired at `now`, newest first.
    pub(crate) fn pending_knocks(&self, now: SystemTime) -> anyhow::Result<Vec<KnockRecord>> {
        self.knock_gate.cache().list(now)
    }

    /// Drops what the knock gate holds of `identity`; see `KnockGate::forget_identity`.
    pub(crate) fn forget_knocks_from(&self, identity: &str) -> anyhow::Result<usize> {
        self.knock_gate.forget_identity(identity)
    }

    /// The identities whose knocks the rate limit dropped; see `KnockGate::dropped_knocks`.
    pub(crate) fn dropped_knocks(&self, now: Instant) -> Vec<DroppedKnocks> {
        self.knock_gate.dropped_knocks(now)
    }

    /// Lets each instance of `identity` surface its knock again; see
    /// `KnockGate::reset_surfaced`.
    pub(crate) fn reset_knocks_surfaced(&self, identity: &str) {
        self.knock_gate.reset_surfaced(identity);
    }

    /// Sheds the cached knocks past their retention or caps as of `now`, returning how
    /// many went.
    pub(crate) fn prune_knocks(&self, now: SystemTime) -> anyhow::Result<usize> {
        self.knock_gate.cache().prune(now)
    }

    /// Drops the cached knocks of session `destination` of `identity`, returning how many
    /// went. Unlike `forget_knocks_from`, the identity's rate-limit state stays.
    pub(crate) fn remove_knocks(&self, identity: &str, destination: &str) -> anyhow::Result<usize> {
        self.knock_gate.cache().remove(identity, destination)
    }

    /// Where peer messages fetched from a propagation node land. Held weakly: the slot
    /// owns the runtime.
    pub(crate) fn attach_peer_surface(&self, surface: Weak<dyn PeerSurface>) {
        *self.peer_surface.lock() = Some(surface);
    }

    /// Where access requests are admitted, from a link or a propagation node. Held
    /// weakly for the same reason as the peer surface.
    pub(crate) fn attach_access_surface(&self, surface: Weak<dyn AccessSurface>) {
        *self.access_surface.lock() = Some(surface);
    }

    pub(crate) fn access_surface(&self) -> Option<Arc<dyn AccessSurface>> {
        self.access_surface.lock().as_ref().and_then(Weak::upgrade)
    }

    #[cfg(all(test, unix))]
    pub(crate) async fn has_destination(&self, hex: &str) -> bool {
        let hash = AddressHash::new_from_hex_string(hex).unwrap();
        match self.transport.lock().await.as_ref() {
            Some(transport) => transport.has_destination(&hash).await,
            None => false,
        }
    }

    #[cfg(all(test, unix))]
    pub(crate) async fn transport(&self) -> Option<Arc<Transport>> {
        self.transport.lock().await.clone()
    }

    #[cfg(all(test, unix))]
    pub(crate) async fn max_request_size(&self) -> Option<usize> {
        let state = self.destination.lock().await;
        state.dest.lock().await.max_request_size()
    }

    /// The paths the node's current destination was given a request handler for, in
    /// registration order.
    #[cfg(all(test, unix))]
    pub(crate) async fn registered_request_paths(&self) -> Vec<&'static str> {
        let hash = self.destination.lock().await.hash;
        REGISTERED_REQUEST_PATHS
            .lock()
            .iter()
            .filter(|(destination, _)| *destination == hash)
            .map(|(_, path)| *path)
            .collect()
    }

    /// The node's private key as hex, for tests that prove no hook env carries it.
    #[cfg(all(test, unix))]
    pub(crate) fn private_key_hex(&self) -> String {
        to_core_private_identity(&self.transport_identity).to_hex_string()
    }

    /// A token cancelled when the node stops; every task the node owns should watch it.
    pub(crate) fn cancellation_token(&self) -> CancellationToken {
        self.cancel.child_token()
    }

    /// Adopts a task so `stop` waits for it to finish.
    pub(crate) fn register_task(&self, handle: JoinHandle<()>) {
        let mut tasks = self.tasks.lock();
        // Short route tasks come and go; only the running ones need stopping.
        tasks.retain(|task| !task.is_finished());
        tasks.push(handle);
    }

    /// A handle on the running transport, `None` once the node has stopped. Taken so the
    /// `transport` guard is not held across the caller's waits.
    pub(in crate::mesh) async fn transport_handle(&self) -> Option<Arc<Transport>> {
        self.transport.lock().await.clone()
    }

    /// Hands `build(origin)` to `node` for `recipient`, queued behind `posting` since
    /// `propagate` needs one caller per node at a time. `build` gets this node's current
    /// origin so the stored message names the instance sending it.
    pub(in crate::mesh) async fn post_to_node(
        &self,
        recipient: &Identity,
        node: &PropagationNode,
        build: impl FnOnce(&OriginName) -> OutboundMessage,
        options: &PropagationOptions,
    ) -> Result<(), PropagationError> {
        let _posting = self.posting.lock().await;
        let transport = self
            .transport_handle()
            .await
            .ok_or(PropagationError::Link(RequestError::NotRunning))?;
        let sender = to_core_private_identity(&self.transport_identity);
        let origin = self.destination.lock().await.origin;
        let cancel = self.cancellation_token();
        let asked =
            request_path_to_node(&transport, node, &cancel, PropagationError::Cancelled).await?;
        let options = PropagationOptions {
            path_requested: options.path_requested || asked,
            ..*options
        };
        let message = build(&origin);
        let node_hex = node.destination.address_hash.to_hex_string();
        let label = self.propagation_node_label(&node_hex);
        self.routes(&transport)
            .recovering(
                &node.destination.address_hash,
                || label.clone(),
                LinkTry {
                    link_timeout: options.link_timeout,
                    path_requested: options.path_requested,
                    asked: options.path_requested,
                    foreground: options.foreground,
                    recovers: true,
                },
                |link| {
                    let options = PropagationOptions {
                        link_timeout: link.link_timeout,
                        path_requested: link.path_requested,
                        ..options
                    };
                    let cancel = cancel.clone();
                    let transport = &transport;
                    let sender = &sender;
                    let message = &message;
                    async move {
                        propagation::propagate(
                            transport, sender, recipient, node, message, cancel, &options,
                        )
                        .await
                    }
                },
                crate::mesh::routes::post_link_error,
            )
            .await
            .map_err(|err| err.naming_node(&node_hex, &label))?;
        Ok(())
    }

    /// A propagation node as every line names it: `propagation node <hash8>`, with
    /// `(configured)` when `mesh.propagation_nodes` pins it. Never the bare hash.
    pub(crate) fn propagation_node_label(&self, node_hex: &str) -> String {
        let configured = self
            .configured_propagation_nodes()
            .hashes()
            .iter()
            .any(|hash| hash.to_hex_string().eq_ignore_ascii_case(node_hex));
        format!(
            "mailbox server {}{}",
            short(node_hex),
            if configured { " (configured)" } else { "" }
        )
    }

    /// Sends one request to `destination` over a link, proving this node's identity first
    /// and naming its current instance as the origin.
    pub(crate) async fn request(
        &self,
        destination: &DestinationDesc,
        path: &str,
        data: rmpv::Value,
        options: RequestOptions,
    ) -> Result<rmpv::Value, RequestError> {
        let envelope = self.envelope(data).await;
        self.request_envelope(destination, path, envelope, options, true)
            .await
    }

    /// `request` whose link is tried once: a link that fails or never comes up is
    /// reported as it is, with no path dropped, asked for or tried again.
    pub(crate) async fn request_without_recovery(
        &self,
        destination: &DestinationDesc,
        path: &str,
        data: rmpv::Value,
        options: RequestOptions,
    ) -> Result<rmpv::Value, RequestError> {
        let envelope = self.envelope(data).await;
        self.request_envelope(destination, path, envelope, options, false)
            .await
    }

    /// `request` with the envelope already built. Every request to a peer passes here: a peer
    /// the table knows speaks another protocol is refused before any link is opened, and a
    /// peer that refuses this node's version over the wire is marked so the next request is
    /// refused here. A request to a peer that said it left still runs when the transport
    /// holds a path to it. When none is held a path request is sent. A background
    /// request does not wait on it and fails at once, so a peer that is back is reached on
    /// the next attempt. A foreground request, one the user typed, waits on it for up to
    /// `GONE_PATH_GRACE` (never past its link timeout), fails only if no path arrives in
    /// that time, and otherwise links over the path that came back. A link that then
    /// fails is recovered alike for both kinds, as `Routes::recovering` says, so a
    /// background request too may drop its path, ask once and try again; only the wait
    /// for a gone peer's path is the foreground's. Without `recovers` a failed link is
    /// not recovered at all.
    pub(super) async fn request_envelope(
        &self,
        destination: &DestinationDesc,
        path: &str,
        envelope: Envelope,
        options: RequestOptions,
        recovers: bool,
    ) -> Result<rmpv::Value, RequestError> {
        #[cfg(all(test, unix))]
        self.requests_made.lock().push((path.to_string(), options));
        #[cfg(all(test, unix))]
        if let Some(err) = self.next_request_error.lock().take() {
            return Err(err);
        }
        let dest_hex = destination.address_hash.to_hex_string();
        refuse_incompatible_peer(&self.peers, &dest_hex, path)?;
        // A session of yours whose process stopped without a farewell leaves no mark on
        // its row, and the shared relay may still hold its path, so only the registry
        // says that a link would wait out its whole timeout for nothing.
        if options.foreground && self.own_session_ended(&dest_hex) {
            return Err(RequestError::LinkNotOpened(
                "that session of yours has ended (its process on this computer is gone), so nothing can answer; .mesh people list shows your running sessions".into(),
            ));
        }
        let transport = self
            .transport
            .lock()
            .await
            .clone()
            .ok_or(RequestError::NotRunning)?;
        let sent = envelope.version;
        // A peer that said it left is sent a path request. A foreground request, one the
        // user typed, waits up to `GONE_PATH_GRACE` for the path; a background request
        // does not wait and fails at once without one. This grace is the foreground's
        // alone: the recovery below runs for both.
        let gone = self
            .peers
            .get(&dest_hex)
            .is_some_and(|row| row.left_at.is_some());
        // Whether a path request went out just before this request's link: the resolve
        // sent one, the caller asked for the unheard peer (`first_contact`), or the
        // request below does. Only then is a link that does not come up a first contact,
        // tried once more as it is rather than asked for a second time.
        let mut asked = options.path_requested || options.first_contact;
        if gone && !transport.has_path(&destination.address_hash).await {
            asked = true;
            transport
                .request_path(&destination.address_hash, None, None)
                .await;
            if options.foreground {
                let wait = GONE_PATH_GRACE.min(options.link_timeout);
                let found = tokio::select! {
                    () = self.cancel.cancelled() => return Err(RequestError::Shutdown),
                    found = transport.await_path(&destination.address_hash, wait, None) => found,
                };
                debug!(
                    "Mesh asked the network for a path to {}, which said it left, and {} within {:.1} s",
                    short(&dest_hex),
                    if found { "heard one" } else { "heard none" },
                    wait.as_secs_f64()
                );
            } else {
                debug!(
                    "Mesh asked the network for a path to {} without waiting: it said it left, and it has not linked or announced since",
                    short(&dest_hex)
                );
            }
        }
        let options = RequestOptions {
            path_requested: options.path_requested || gone,
            ..options
        };
        let routes = self.routes(&transport);
        let request = routes.recovering(
            &destination.address_hash,
            || self.who_at(&dest_hex).to_string(),
            LinkTry {
                link_timeout: options.link_timeout,
                path_requested: options.path_requested,
                asked,
                foreground: options.foreground,
                recovers,
            },
            |link| {
                link_request(
                    &transport,
                    &self.transport_identity,
                    destination,
                    path,
                    envelope.clone(),
                    RequestOptions {
                        link_timeout: link.link_timeout,
                        path_requested: link.path_requested,
                        ..options
                    },
                )
            },
            crate::mesh::routes::the_error,
        );
        // Dropping the request future does not cancel it in the library: the responder
        // still serves it and the library's own timer retires the entry.
        let outcome = tokio::select! {
            () = self.cancel.cancelled() => Err(RequestError::Shutdown),
            outcome = request => outcome,
        };
        let now = SystemTime::now();
        note_version_refusal(&self.peers, &dest_hex, path, sent, &outcome);
        self.last_failures.note(&dest_hex, &outcome, now);
        // Only an answer ends the wait on a reply code: a refusal or silence says
        // nothing about whether the inviter accepted it.
        if outcome.is_ok() {
            self.pending_connects.on_answered(&dest_hex);
        }
        note_recently_seen(&self.peers, &dest_hex, outcome, now)
    }

    /// `body` in the envelope naming the instance this node speaks for right now, read per
    /// request so a rekeyed node claims its new instance and never a cached one.
    pub(super) async fn envelope(&self, body: rmpv::Value) -> Envelope {
        Envelope::new(self.destination.lock().await.origin, body)
    }

    /// Asks the peer `route` leads to to trust this node's current instance, with `intro`
    /// as the words. The link is tried first; a peer that cannot be reached gets the knock
    /// held by a propagation node until it next fetches.
    pub(crate) async fn knock(
        &self,
        route: Route,
        intro: &KnockIntro,
    ) -> Result<KnockOutcome, KnockError> {
        let mut options = KnockOptions::default();
        options.request = route.options(self.request_timeouts.raise(options.request));
        self.knock_with(&route.desc, intro, options).await
    }

    /// `knock` with its timeouts chosen. The dispatcher answers a knock with `NoAccess` by
    /// design, so that refusal (or an answer) means the knock landed. Only the
    /// peer-unreachable errors fall back to store-and-forward: any other refusal code did
    /// not file the knock and is not unreachability; a peer that refuses this node's
    /// protocol version heard the knock and a stored one would meet the same peer; an
    /// oversize or undecodable frame is this node's fault and storing it would not help.
    /// A link that came up and drew no reply is kept apart from one that never came up:
    /// a peer that does not trust this identity answers a knock with silence, so that
    /// outcome is reported as unanswered, never as the peer being unreachable.
    /// A knock whose upload ran out before the peer had all of it is unanswered too: the
    /// peer never filed it, so the stored copy cannot land twice.
    /// A wait that ran out on this node's side, or with the peer's answer still
    /// arriving, is neither: it is reported with the retry and not stored.
    /// Posts to the propagation node queue behind `posting`, since `propagate` needs one
    /// caller per node at a time.
    pub(crate) async fn knock_with(
        &self,
        destination: &DestinationDesc,
        intro: &KnockIntro,
        options: KnockOptions,
    ) -> Result<KnockOutcome, KnockError> {
        let dest_hex = destination.address_hash.to_hex_string();
        let dest8 = short(&dest_hex);
        let (fallback, failure) = match self
            .request(
                destination,
                KNOCK_PATH,
                intro.to_request_body(),
                options.request,
            )
            .await
        {
            Ok(_) | Err(RequestError::Refused(RefusalCode::NoAccess)) => {
                return Ok(KnockOutcome {
                    via: KnockVia::Direct,
                    fallback: None,
                });
            }
            Err(err @ (RequestError::Timeout { .. } | RequestError::RequestIncomplete { .. })) => {
                (KnockFallback::Unanswered, err)
            }
            Err(
                err @ (RequestError::LinkActivationTimeout { .. }
                | RequestError::LinkFailed(_)
                | RequestError::LinkDropped
                | RequestError::LinkNotOpened(_)
                | RequestError::LinkClosed),
            ) => (KnockFallback::Unreachable, err),
            Err(RequestError::NotRunning | RequestError::Shutdown) => {
                return Err(KnockError::NotRunning);
            }
            Err(err @ RequestError::UnsupportedVersion { .. }) => {
                return Err(KnockError::Direct(err));
            }
            Err(err) => {
                debug!(
                    "Mesh knock to {dest8} was not filed over the link: {}",
                    redact_hashes(&err.to_string())
                );
                return Err(KnockError::Direct(err));
            }
        };
        // Selected before queueing behind another post: a knocker with no node to fall
        // back on is told so at once rather than after someone else's transfer.
        let node = self
            .propagation_node_for(NodePurpose::Posting)
            .await
            .map_err(|_| match fallback {
                KnockFallback::Unanswered => KnockError::Unanswered {
                    who: self.who_at(&dest_hex).to_string(),
                },
                KnockFallback::Unreachable => KnockError::NoPropagationNode,
            })?;
        let node_hex = node.destination.address_hash.to_hex_string();
        match fallback {
            KnockFallback::Unanswered => debug!(
                "Mesh knock to {dest8} drew no answer over the link ({}); storing it with propagation node {}",
                redact_hashes(&failure.to_string()),
                short(&node_hex)
            ),
            KnockFallback::Unreachable => debug!(
                "Mesh knock to {dest8} could not be delivered over a link ({}); storing it with propagation node {}",
                redact_hashes(&failure.to_string()),
                short(&node_hex)
            ),
        }
        self.post_to_node(
            &destination.identity,
            &node,
            |origin| knock_message(intro, origin),
            &PropagationOptions {
                foreground: options.request.foreground,
                ..options.propagation
            },
        )
        .await
        .map_err(|err| match err {
            PropagationError::Cancelled
            | PropagationError::Link(RequestError::Shutdown | RequestError::NotRunning) => {
                KnockError::NotRunning
            }
            other => KnockError::Propagation {
                fallback,
                err: other,
            },
        })?;
        Ok(KnockOutcome {
            via: KnockVia::StoreAndForward,
            fallback: Some(fallback),
        })
    }

    /// Fetches the messages the propagation node `PropagationNodeTable::select` picks holds
    /// for this node (the pinned node whose turn it is, else the nearest filed one),
    /// handing the ones that pass every check to `sink`; knocks, access requests and peer
    /// messages go to the knock gate and the access and peer surfaces instead. The dedup
    /// store is read from disk for each fetch and written back before the node is told to
    /// delete anything, so a message survives a restart between the two as a remembered id
    /// rather than a second delivery. One fetch runs at a time across every Coyote process
    /// of this identity; stopping the node cancels it. A fetch that leaves nothing more to
    /// come there moves the pinned rotation on, so the next asks the next pinned node;
    /// one that left more (a deferred body or a full page) keeps the turn, so the drain
    /// that follows asks the same node. A failed fetch moves the turn on too, so one dead
    /// pinned node does not hold the others' mail back; the schedule's backoff is shared.
    pub(crate) async fn fetch_propagated(
        &self,
        sink: &dyn InboundSink,
    ) -> Result<FetchReport, SyncError> {
        self.fetch_propagated_from(sink, None, false).await
    }

    /// `fetch_propagated` from `node` when given, which moves no rotation, `foreground`
    /// for a typed sync, which asks each pinned node once this way.
    pub(crate) async fn fetch_propagated_from(
        &self,
        sink: &dyn InboundSink,
        node: Option<PropagationNode>,
        foreground: bool,
    ) -> Result<FetchReport, SyncError> {
        let Ok(_fetching) = self.fetching.try_lock() else {
            return Err(SyncError::AlreadyRunning);
        };
        let lock = propagation_fetch::FetchLock::acquire(&self.cache_dir)?;
        let transport = self
            .transport
            .lock()
            .await
            .clone()
            .ok_or(SyncError::Link(RequestError::NotRunning))?;
        let rotating = node.is_none();
        let node = match node {
            Some(node) => node,
            None => self.propagation_node_for(NodePurpose::Fetching).await?,
        };
        let outcome = self
            .fetch_from_node(sink, &transport, &node, lock, foreground)
            .await;
        if moves_fetch_turn(rotating, &outcome) {
            self.propagation_nodes.advance_fetch_turn();
        }
        outcome
    }

    async fn fetch_from_node(
        &self,
        sink: &dyn InboundSink,
        transport: &Arc<Transport>,
        node: &PropagationNode,
        lock: propagation_fetch::FetchLock,
        foreground: bool,
    ) -> Result<FetchReport, SyncError> {
        let store = propagation_fetch::FetchStore::open_locked(lock, SystemTime::now())?;
        let cancel = self.cancellation_token();
        let asked = request_path_to_node(transport, node, &cancel, SyncError::Cancelled).await?;
        let peers = PeerRouting {
            trust: &self.trust,
            surface: self.peer_surface.lock().as_ref().and_then(Weak::upgrade),
            inner: sink,
        };
        let access = AccessRouting {
            trust: &self.trust,
            surface: self.access_surface(),
            inner: &peers,
        };
        let routing = KnockRouting {
            gate: &self.knock_gate,
            inner: &access,
        };
        let hold = RepliesForOtherSessions {
            cache_dir: self.cache_dir.clone(),
            instance_id: self.current_instance_id(),
        };
        // The store is taken by each try in turn; a mutex keeps the retry's future `Send`.
        let store = tokio::sync::Mutex::new(store);
        let defaults = FetchOptions {
            path_requested: asked,
            retry_every: self.sync_every,
            ..FetchOptions::default()
        };
        let node_hex = node.destination.address_hash.to_hex_string();
        let label = self.propagation_node_label(&node_hex);
        self.routes(transport)
            .recovering(
                &node.destination.address_hash,
                || label.clone(),
                LinkTry {
                    link_timeout: defaults.link_timeout,
                    path_requested: defaults.path_requested,
                    asked: defaults.path_requested,
                    foreground,
                    recovers: true,
                },
                |link| {
                    let options = FetchOptions {
                        link_timeout: link.link_timeout,
                        path_requested: link.path_requested,
                        ..defaults
                    };
                    let cancel = cancel.clone();
                    let (store, routing, hold) = (&store, &routing, &hold);
                    async move {
                        let mut store = store.lock().await;
                        propagation_fetch::fetch(
                            transport,
                            &self.transport_identity,
                            node,
                            &self.peers,
                            &self.trust,
                            &mut store,
                            routing,
                            hold,
                            &self.left_for_sessions,
                            &options,
                            cancel,
                        )
                        .await
                    }
                },
                crate::mesh::routes::fetch_link_error,
            )
            .await
            .map_err(|err| err.naming_node(&node_hex, &label))
    }

    /// Replaces the dispatcher `start` installed, so a test can watch requests directly.
    #[cfg(all(test, unix))]
    pub(crate) fn set_request_handler(&self, handler: Arc<dyn RequestHandler>) {
        self.request_handler.set_handler(handler);
    }

    /// Handler slots not in use; every one of them once `shutdown` has returned.
    #[cfg(all(test, unix))]
    pub(crate) fn free_request_handler_slots(&self) -> usize {
        self.request_handler.available_permits()
    }

    /// Announces the current destination unless it was announced within
    /// `REANNOUNCE_FLOOR_SECS`, in which case nothing is sent and `Ok(false)` is returned.
    pub(crate) async fn announce_now(&self) -> Result<bool> {
        let mut state = self.destination.lock().await;
        if state
            .last_announce
            .is_some_and(|at| at.elapsed() < Duration::from_secs(REANNOUNCE_FLOOR_SECS))
        {
            return Ok(false);
        }
        let transport = self.running_transport().await?;
        timeout(ANNOUNCE_STAMP_GRACE, self.send_announce(&mut state, &transport))
            .await
            .map_err(|_| {
                anyhow!(
                    "The mesh transport did not show session address {} online within {}s; run `.mesh off` and then `.mesh on` to restart the mesh",
                    state.hash.to_hex_string(),
                    ANNOUNCE_STAMP_GRACE.as_secs()
                )
            })??;
        Ok(true)
    }

    /// Greets an interface that has just connected with an announce of the current
    /// destination, skipping the floor on `REANNOUNCE_FLOOR_SECS`: a pending interface's
    /// first connect, whose relay has never heard this destination, and a TCP client's
    /// reconnect, whose relay dropped every path it held for the closed socket and answers
    /// path requests only from its own table. Either way the next heartbeat is up to
    /// `HEARTBEAT_PERIOD_SECS` away. The caller bounds the reconnect greetings, see
    /// `GreetingBudget`. Sends nothing when the node is configured not to announce. Leaves
    /// `last_announce` untouched, so a greeting neither delays the heartbeat nor shortens
    /// the floor the heartbeat honours.
    pub(crate) async fn announce_on_connect(&self) -> Result<()> {
        if !self.announce {
            return Ok(());
        }
        let state = self.destination.lock().await;
        let transport = self.running_transport().await?;
        timeout(
            ANNOUNCE_STAMP_GRACE,
            announce_destination(
                &transport,
                &state.dest,
                &state.hash,
                &self.app_data,
                &self.last_announce_at,
            ),
        )
        .await
        .map_err(|_| {
            anyhow!(
                "The mesh transport did not show session address {} online within {}s; run `.mesh off` and then `.mesh on` to restart the mesh",
                state.hash.to_hex_string(),
                ANNOUNCE_STAMP_GRACE.as_secs()
            )
        })??;
        Ok(())
    }

    /// A handle on the transport, taken so the `transport` guard is not held across the
    /// caller's waits and a concurrent `request` or `shutdown` does not queue behind them.
    async fn running_transport(&self) -> Result<Arc<Transport>> {
        self.transport
            .lock()
            .await
            .clone()
            .context("This session left the mesh; run `.mesh on` to join again")
    }

    async fn send_announce(
        &self,
        state: &mut DestinationState,
        transport: &Transport,
    ) -> Result<()> {
        state.last_announce = Some(
            announce_destination(
                transport,
                &state.dest,
                &state.hash,
                &self.app_data,
                &self.last_announce_at,
            )
            .await?,
        );
        Ok(())
    }

    /// Moves the live destination from the original session to its fork. An `Err` always
    /// leaves the original destination, instance id and lock in place and served: every
    /// fallible step (instance-id check, stopped-transport check, fork lock acquisition,
    /// registering the fork's destination) happens before the swap, and the fork's
    /// destination is registered before the original is released so a transport that stalls
    /// on the registration leaves the node serving exactly what it served before. The two
    /// hashes differ (`session.{instance_id}`), so both may be registered at once; a release of
    /// the original that does not finish within `REKEY_GRACE` is logged and the swap goes
    /// ahead, leaving the original registered until the node stops. Each transport wait is
    /// bounded because a stalled one would otherwise hold `destination` for good.
    pub(crate) async fn rekey(&self, rekey: ForkRekey) -> Result<()> {
        let mut state = self.destination.lock().await;
        if rekey.original_instance_id.as_deref() != Some(state.instance_id.as_str()) {
            bail!(
                "The mesh session is serving instance {} rather than the forked session's instance {}, so the fork cannot take over its session address. Run `.mesh off` and then `.mesh on` in the fork to join the mesh with the fork's own session address.",
                state.instance_id,
                rekey.original_instance_id.as_deref().unwrap_or("(none)")
            );
        }
        let transport = self.running_transport().await?;
        let lock = InstanceLock::acquire(&self.cache_dir, &rekey.fork_instance_id)?;

        let deadline = tokio::time::Instant::now() + REKEY_GRACE;
        let (dest, hash, origin) = register_destination(
            &transport,
            &self.transport_identity,
            &rekey.fork_instance_id,
            &self.app_data,
            &self.request_handler,
            deadline,
        )
        .await
        .with_context(|| {
            format!(
                "The fork's session address could not be registered within {}s, so the session still serves session address {}. Run `.mesh off` and then `.mesh on` in the fork to join the mesh with the fork's own session address.",
                REKEY_GRACE.as_secs(),
                state.hash.to_hex_string(),
            )
        })?;
        if timeout_at(deadline, transport.deregister_destination(&state.hash))
            .await
            .is_err()
        {
            warn!(
                "The mesh transport did not release destination {} within {}s; it stays registered until the node stops",
                short(&state.hash.to_hex_string()),
                REKEY_GRACE.as_secs()
            );
        }
        debug!(
            "Re-keyed mesh node {} from instance {} to fork instance {} (destination {})",
            short(&self.fingerprint),
            state.instance_id,
            rekey.fork_instance_id,
            short(&hash.to_hex_string())
        );
        let original_instance_id = std::mem::take(&mut state.instance_id);
        *state = DestinationState {
            dest,
            hash,
            origin,
            instance_id: rekey.fork_instance_id,
            lock: Some(lock),
            last_announce: None,
        };
        *self.ids.write() = CurrentIds {
            instance_id: state.instance_id.clone(),
            destination_hash: hash.to_hex_string(),
        };
        self.peers.claim_served(&state.instance_id);
        {
            let mut row = self.instance_row.lock();
            row.destination = hash.to_hex_string();
            instances::unregister(&self.cache_dir, &original_instance_id);
            instances::register(&self.cache_dir, &state.instance_id, row.clone());
        }
        if self.announce {
            // With `last_announce` still `None`, the next heartbeat tick announces the fork.
            match timeout(
                ANNOUNCE_STAMP_GRACE,
                self.send_announce(&mut state, &transport),
            )
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(err)) => warn!(
                    "Failed to announce mesh node {} for fork instance {} after re-keying; the heartbeat will announce it: {}",
                    short(&self.fingerprint),
                    state.instance_id,
                    redact_hashes(&format!("{err:#}"))
                ),
                Err(_) => warn!(
                    "Mesh node {} did not announce fork instance {} within {}s of re-keying; the heartbeat will announce it",
                    short(&self.fingerprint),
                    state.instance_id,
                    ANNOUNCE_STAMP_GRACE.as_secs()
                ),
            }
        }
        Ok(())
    }

    /// Cancels and joins the node's tasks, stops the transport with its interfaces, waits
    /// for the request handlers it aborted to be gone and releases the instance and
    /// identity locks, in that order so nothing outlives what it depends on: a handler
    /// still winding down may settle a reply against files the locks guard. A settled
    /// resource reply's transfer confirmation runs on a detached task outside the handler
    /// slot, so the drain does not cover it; it only touches the settlement, whose store
    /// has its own lock, and the same holds for the blocking drop of an unsent settlement,
    /// which the slot leaves behind the same way. The task joins share one grace window;
    /// a second one, opened before the transport stops, bounds the transport's own stop,
    /// the client joins and the handler drain, which keep at least `POST_STOP_GRACE` after
    /// the stop returns; past that the clients are aborted and the drain gives up, each
    /// with its warning.
    pub(super) async fn shutdown(&self) -> Result<()> {
        self.cancel.cancel();
        let tasks = std::mem::take(&mut *self.tasks.lock());
        let deadline = tokio::time::Instant::now() + SHUTDOWN_GRACE;
        for mut handle in tasks {
            if timeout_at(deadline, &mut handle).await.is_err() {
                handle.abort();
                warn!(
                    "Mesh task did not stop within {}s; aborted it",
                    SHUTDOWN_GRACE.as_secs()
                );
            }
        }

        let interfaces = std::mem::take(&mut *self.interfaces.lock().await);
        let mut state = self.destination.lock().await;
        let Some(transport) = self.transport.lock().await.take() else {
            return Ok(());
        };
        let deadline = tokio::time::Instant::now() + SHUTDOWN_GRACE;
        let deadline = stop_transport(transport, interfaces, deadline).await;
        drain_request_handlers(&self.request_handler, deadline).await;
        InstanceScope::new(&self.cache_dir, &state.instance_id).unregister();
        state.lock = None;
        *self.identity_lock.lock() = None;
        let instance_id = state.instance_id.clone();
        let destination_hex = state.hash.to_hex_string();
        drop(state);
        persist_tables(&self.peers, &self.propagation_nodes, PersistTrigger::Stop).await;
        debug!(
            "Stopped mesh node {} (instance {instance_id}, destination {})",
            short(&self.fingerprint),
            short(&destination_hex)
        );
        Ok(())
    }
}

pub(super) const SCOPE_APP_NAME: &str = "scope";

/// The Reticulum destination name `scope.session.<instance_id>` a node with
/// `instance_id` registers, announces and is reached at. `SCOPE_APP_NAME` also labels the
/// transport's logs (`TransportConfig::new`), which puts nothing on the wire.
pub(crate) fn session_destination_name(instance_id: &str) -> DestinationName {
    DestinationName::new(SCOPE_APP_NAME, &format!("session.{instance_id}"))
}

/// The stamps a node's transport emits and requires outside tests: Python RNS 1.6.2's, so
/// announces and link requests are stamped and unstamped ones are refused, as a 1.6.2
/// peer refuses ours without them.
pub(crate) fn production_stamp_policy() -> StampPolicy {
    StampPolicy::python_1_6_2()
}

/// The stamp policy of transports built in tests. Nothing is stamped or required: an
/// emitting policy grinds every announce stamp to at least value 25 (the transport clamps a
/// destination's target value there), which unit tests cannot afford per node. Tests that
/// talk to the Python reference start their nodes with `production_stamp_policy`.
#[cfg(test)]
pub(crate) fn test_stamp_policy() -> StampPolicy {
    StampPolicy::disabled()
}

/// Every transport this program builds, stamping as `policy` says.
pub(crate) fn transport_config_with(
    name: &str,
    identity: &TransportIdentity,
    broadcast: bool,
    policy: StampPolicy,
) -> TransportConfig {
    let mut config = TransportConfig::new(name, identity, broadcast);
    config.set_stamp_policy(policy);
    config
}

/// `transport_config_with` under `test_stamp_policy`.
#[cfg(test)]
pub(crate) fn transport_config(
    name: &str,
    identity: &TransportIdentity,
    broadcast: bool,
) -> TransportConfig {
    transport_config_with(name, identity, broadcast, test_stamp_policy())
}

/// Arms a session destination with the responder's caps on what it accepts and what it
/// sends. With `MAX_REQUEST_PAYLOAD_BYTES`, coyote-rns-transport 0.19.3 refuses an oversize
/// request at the advertisement, before it reaches a handler (a request that travels as a
/// resource; a packet-form one over the cap is dropped). With `MAX_FETCH_RESPONSE_BYTES`,
/// the widest bound any requester accepts, a reply no peer could take is refused before it
/// costs a transfer.
pub(crate) fn arm_destination_caps(destination: &mut SingleInputDestination) {
    destination
        .set_max_request_size(MAX_REQUEST_PAYLOAD_BYTES)
        .expect("the cap setter is infallible");
    destination
        .set_max_response_size(MAX_FETCH_RESPONSE_BYTES)
        .expect("the cap setter is infallible");
}

/// Seeds this node's own grant once the start can no longer fail, so a refused start
/// writes none. A seed that fails leaves the node running without the grant, warned
/// about with the trust file to fix and the command that gives it, and reads as not
/// granted. The own hash is logged short, as every hash in a log line is; the remedy
/// names where the whole one is shown.
pub(super) fn seed_own_grant(trust: &TrustStore, fingerprint: &str, minted: bool) -> bool {
    match trust.seed_self_trust(fingerprint, minted, SystemTime::now()) {
        Ok(granted) => granted,
        Err(err) => {
            warn!(
                "The mesh is on, but your user ({}) could not be trusted for your other sessions ({}). Your sessions on this config dir are treated like a stranger until it is: make '{}' readable and writable again (fix or move it), then run `.mesh access trust user you`.",
                short(fingerprint),
                redact_hashes(&format!("{err:#}")),
                trust.path().display()
            );
            false
        }
    }
}

/// Stops `transport` with every interface joined to it; `Transport::stop` detaches the
/// shared-instance client. `deadline` is taken by the caller before the transport stops
/// and is returned at least `POST_STOP_GRACE` after the stop, for whatever the caller
/// still bounds after it.
pub(super) async fn stop_transport(
    transport: Arc<Transport>,
    interfaces: Vec<JoinedInterface>,
    deadline: tokio::time::Instant,
) -> tokio::time::Instant {
    transport.stop().await;
    drop(transport);
    for JoinedInterface::Local { label } in interfaces {
        debug!("Left mesh interface {label}");
    }
    deadline.max(tokio::time::Instant::now() + POST_STOP_GRACE)
}

/// A revoked identity's conversations go with its trust, out of every instance's store
/// under the cache directory and not only the one the node currently serves: trust is
/// per config directory, the stores per instance. The sweep runs whether or not the
/// memory is on, since records may remain from a time it was.
impl EnvoyMemorySink for MeshRuntime {
    fn forget_identity(&self, identity: &str) {
        match EnvoySessions::delete_identity_everywhere(
            &self.cache_dir,
            &self.envoy_memory_config,
            identity,
        ) {
            Ok(Forgotten {
                removed: 0,
                unreadable_stores: 0,
            }) => {}
            Ok(Forgotten {
                removed,
                unreadable_stores,
            }) => debug!(
                "Mesh forgot {removed} remembered envoy conversation(s) of {}; {unreadable_stores} store(s) could not be swept",
                short(identity)
            ),
            Err(err) => warn!(
                "Mesh could not forget the remembered envoy conversations of {}: {}",
                short(identity),
                redact_hashes(&err.to_string())
            ),
        }
    }

    fn remembered_of(&self, identity: &str) -> Result<RememberedOf, EnvoyMemoryError> {
        let identity = canonical_hash(identity)
            .ok_or_else(|| EnvoyMemoryError::NotAnIdentity(identity.to_string()))?;
        let all = EnvoySessions::remembered_everywhere(&self.cache_dir, &self.envoy_memory_config)?;
        Ok(RememberedOf {
            threads: all.by_identity.get(&identity).map_or(0, Vec::len),
            unreadable_stores: all.unreadable_stores,
        })
    }
}

pub(super) fn non_blank(value: Option<String>) -> Option<Arc<String>> {
    value
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .map(Arc::new)
}

pub(super) fn node_facts(runtime: &MeshRuntime) -> NodeFacts {
    NodeFacts {
        instance_id: runtime.current_instance_id(),
        destination: runtime.current_destination_hash(),
        identity: runtime.fingerprint().to_string(),
    }
}

#[cfg(test)]
mod no_answer_tests {
    #[cfg(unix)]
    use super::*;
    #[cfg(unix)]
    use crate::mesh::test_support::beside_a_stub_that_does_not_know_it;

    /// A knock whose wait ran out on this node's side, or with the peer's answer still
    /// arriving, is told as the retry, neither unreachable nor unanswered.
    #[test]
    fn a_knock_wait_short_of_silence_reads_as_the_retry() {
        use super::KnockError;
        use crate::mesh::request::{RequestError, request_remedy};
        use std::time::Duration;

        let (path, after) = ("/knock".to_string(), Duration::from_secs(15));
        for err in [
            RequestError::LocalTimeout {
                path: path.clone(),
                after,
            },
            RequestError::IdentifyTimeout {
                path: path.clone(),
                after,
            },
            RequestError::ResponseIncomplete { path, after },
        ] {
            let remedy = request_remedy(&err);
            let text = KnockError::Direct(err).to_string();
            assert!(text.ends_with(remedy), "{text}");
            assert!(!text.contains("unreachable"), "{text}");
            assert!(!text.contains("no answer"), "{text}");
        }
    }

    /// A knock on a peer gone before the link could come up was never heard, so with no
    /// propagation node known it is reported unreachable rather than unanswered.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_knock_whose_link_never_comes_up_is_unreachable_not_unanswered() {
        let (stub, started, slot) = beside_a_stub_that_does_not_know_it("knock-never-linked").await;
        let runtime = &started.runtime;
        let desc = runtime
            .resolve_destination(&stub.destination_hex())
            .await
            .unwrap();
        stub.stop().await;
        let options = KnockOptions {
            request: RequestOptions {
                request_timeout: Duration::from_secs(2),
                link_timeout: Duration::from_secs(2),
                path_requested: false,
                foreground: false,
                first_contact: false,
            },
            propagation: PropagationOptions::default(),
        };

        let err = runtime
            .knock_with(&desc, &KnockIntro::new("hello").unwrap(), options)
            .await
            .unwrap_err();

        assert_eq!(err, KnockError::NoPropagationNode);
        assert!(slot.stop().await.unwrap());
    }
}

#[cfg(all(test, unix))]
mod rnsd_reading_tests {
    use super::*;
    use crate::mesh::test_support::{FakeRnsd, TempDir, TestNode, loopback_relay};

    /// A node outside a slot makes no read of its own, so the reading stays unknown until
    /// one is asked for, and then it is that read's reading.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_reading_seen_is_none_until_a_read_reaches_the_local_rnsd() {
        let (addr, relay, _) = loopback_relay().await;
        let rnsd = FakeRnsd::holding(Vec::new()).await;
        let rnsd_dir = TempDir::new("runtime-reading-seen-rnsd");
        let node = TestNode::new("runtime-reading-seen")
            .rnsd_port(addr.port())
            .options(NodeOptions {
                rnsd: rnsd.locator(&rnsd_dir),
                ..NodeOptions::default()
            })
            .start()
            .await;

        assert_eq!(node.runtime.rnsd_reading_seen(), None);
        let reading = node.runtime.lan_reading(ReadEffort::Patient).await;
        assert_eq!(node.runtime.rnsd_reading_seen(), Some(reading));

        node.runtime.shutdown().await.unwrap();
        relay.abort();
    }
}
