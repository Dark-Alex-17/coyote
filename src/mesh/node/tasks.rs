use super::*;

pub(super) fn log_aged_out_peers(aged_out: &[String]) {
    for hash in aged_out {
        debug!("Aged out mesh peer {}", short(hash));
    }
}

pub(super) async fn sweep_peers(runtime: Weak<MeshRuntime>, cancel: CancellationToken) {
    spawn_periodic(
        Duration::from_secs(HEARTBEAT_SECS),
        // The first tick of an interval fires immediately; the table was already swept on load.
        FirstTick::Skip,
        runtime,
        cancel,
        |runtime| async move {
            sweep_peers_once(&runtime.peers, &runtime.card_cadence, SystemTime::now());
        },
    )
    .await;
}

/// One heartbeat's sweep of the peer table, then of the card-fetch stops of the sessions
/// no longer in it, so the refusals list keeps no session the table forgot.
pub(super) fn sweep_peers_once(peers: &PeerTable, cadence: &CardCadence, now: SystemTime) {
    log_aged_out_peers(&peers.sweep(now));
    cadence.prune_refusals(|destination| peers.get(destination).is_some());
}

/// One sweep of the envoy's memory. Memory is best-effort: a store that cannot be pruned
/// is logged and the node serves on without it being swept.
pub(super) fn prune_envoy_memory(store: &EnvoySessions) {
    match store.prune(SystemTime::now()) {
        Ok(0) => {}
        Ok(removed) => debug!("Forgot {removed} remembered envoy conversation(s)"),
        Err(err) => warn!(
            "Failed to prune the envoy's conversation memory: {}",
            redact_hashes(&err.to_string())
        ),
    }
}

/// Prunes whatever store `current` hands back on each heartbeat, so a re-key that
/// re-points the node's memory moves the sweep with it.
pub(super) async fn sweep_envoy_memory(
    current: impl Fn() -> Option<Arc<EnvoySessions>> + Send + 'static,
    cancel: CancellationToken,
) {
    run_periodic(
        Duration::from_secs(HEARTBEAT_SECS),
        // The first tick of an interval fires immediately; the store was already pruned at start.
        FirstTick::Skip,
        cancel,
        || {
            if let Some(store) = current() {
                prune_envoy_memory(&store);
            }
            std::future::ready(ControlFlow::Continue(()))
        },
    )
    .await;
}

/// Deletes every instance's envoy memory store left unused for `days` days, once at join
/// (the interval's first tick fires at once) and every `ENVOY_STORE_SWEEP_SECS` after.
/// `current` names the instance this node serves at each tick, since a re-key moves it;
/// that store and every store whose session the instance registry says is running are
/// kept. `now` is the time each tick judges by. Stops when `current` has no node left or
/// `cancel` fires.
pub(super) async fn sweep_unused_envoy_stores(
    cache_dir: PathBuf,
    config: EnvoyMemoryConfig,
    days: u64,
    current: impl Fn() -> Option<String> + Send + 'static,
    now: impl Fn() -> SystemTime + Send + 'static,
    cancel: CancellationToken,
) {
    run_periodic(
        Duration::from_secs(ENVOY_STORE_SWEEP_SECS),
        FirstTick::Run,
        cancel.clone(),
        move || {
            let sweep = current().map(|instance_id| {
                let cache_dir = cache_dir.clone();
                let config = config.clone();
                let now = now();
                let stopping = cancel.clone();
                tokio::task::spawn_blocking(move || {
                    prune_unused_envoy_stores(&cache_dir, &config, days, now, instance_id, &|| {
                        stopping.is_cancelled()
                    })
                })
            });
            async move {
                let Some(sweep) = sweep else {
                    return ControlFlow::Break(());
                };
                log_unused_envoy_stores(sweep.await, days);
                ControlFlow::Continue(())
            }
        },
    )
    .await;
}

pub(super) struct UnusedStoreSweep {
    pub(super) unused: Result<UnusedStores, EnvoyMemoryError>,
    pub(super) registry_read: bool,
}

/// One tick of `sweep_unused_envoy_stores`. While the instance registry cannot be read,
/// which sessions are running is unknown, so the tick only stamps and deletes nothing.
/// `stop` is asked before each store, so a node leaving the mesh ends the walk early.
pub(super) fn prune_unused_envoy_stores(
    cache_dir: &Path,
    config: &EnvoyMemoryConfig,
    days: u64,
    now: SystemTime,
    instance_id: String,
    stop: &dyn Fn() -> bool,
) -> UnusedStoreSweep {
    let sessions = instances::try_sessions_by_instance(cache_dir);
    let registry_read = sessions.is_ok();
    let mut keep: HashSet<String> = sessions
        .unwrap_or_default()
        .into_iter()
        .filter(|(_, session)| matches!(session, InstanceSession::Running(_)))
        .map(|(id, _)| id)
        .collect();
    keep.insert(instance_id);
    let unused = if registry_read {
        EnvoySessions::prune_unused_everywhere(cache_dir, config, days, now, &keep, stop)
    } else {
        EnvoySessions::stamp_unstamped_everywhere(cache_dir, config, now, &keep, stop)
    };
    UnusedStoreSweep {
        unused,
        registry_read,
    }
}

fn log_unused_envoy_stores(swept: Result<UnusedStoreSweep, tokio::task::JoinError>, days: u64) {
    match swept {
        Ok(UnusedStoreSweep {
            unused: Ok(unused),
            registry_read,
        }) => {
            if !registry_read {
                warn!(
                    "The mesh instance registry could not be read, so no envoy memory store was removed this time; {} store(s) were stamped as used now",
                    unused.stamped
                );
            }
            if unused.removed > 0 {
                info!(
                    "Removed {} envoy memory store(s) unused for {days} day(s)",
                    unused.removed
                );
            }
            if unused.stamped > 0 {
                debug!(
                    "Stamped {} envoy memory store(s) seen for the first time as used now",
                    unused.stamped
                );
            }
            if unused.unreadable_stores > 0 {
                warn!(
                    "{} envoy memory store(s) could not be read, so whether they are unused is unknown; they were left as they are",
                    unused.unreadable_stores
                );
            }
        }
        Ok(UnusedStoreSweep {
            unused: Err(err), ..
        }) => warn!(
            "Failed to sweep unused envoy memory stores: {}",
            redact_hashes(&err.to_string())
        ),
        Err(err) => warn!(
            "Failed to sweep unused envoy memory stores: {}",
            redact_hashes(&err.to_string())
        ),
    }
}

/// Lets the slot's expired escalations go on each heartbeat, so a question nobody
/// answers is reported while the node runs and not only when `.mesh envoy questions` is next
/// typed. The slot is held weakly, since it owns the node that owns this task.
pub(super) async fn sweep_pending(slot: Weak<MeshSlot>, cancel: CancellationToken) {
    spawn_periodic(
        Duration::from_secs(HEARTBEAT_SECS),
        // The first tick of an interval fires immediately, which would put expiry lines in
        // the middle of `.mesh on`'s output; the first heartbeat or `.mesh envoy questions` sweeps.
        FirstTick::Skip,
        slot,
        cancel,
        |slot| async move { slot.sweep_expired_pending(SystemTime::now()) },
    )
    .await;
}

/// A node loaded from the persisted table may have no path yet, and a link needs one: this
/// transport does not rebroadcast announces, so the path comes only from an answered
/// request. One request, waited on for `PATH_REQUEST_TIMEOUT`; without an answer the link
/// fails as it would have. Stopping the node ends the wait with `cancelled`, the caller's
/// own error for a stop. Whether a request was sent: the post or fetch that follows opens
/// its link as one whose path was already asked for when it was, so it never waits again
/// outside this cancellable wait.
/// Whether a fetch moves the pinned rotation on: a rotating fetch does unless it left
/// more to come there, which the drain that follows takes from the same node; a fetch
/// from a named node, as a typed sync makes, never does.
pub(super) fn moves_fetch_turn(rotating: bool, outcome: &Result<FetchReport, SyncError>) -> bool {
    rotating && !outcome.as_ref().is_ok_and(FetchReport::more_to_come)
}

pub(super) async fn request_path_to_node<E>(
    transport: &Transport,
    node: &PropagationNode,
    cancel: &CancellationToken,
    cancelled: E,
) -> Result<bool, E> {
    let hash = node.destination.address_hash;
    if transport.has_path(&hash).await {
        return Ok(false);
    }
    debug!(
        "Mesh has no path to propagation node {}; asking the mesh for one",
        short(&hash.to_hex_string())
    );
    tokio::select! {
        () = cancel.cancelled() => return Err(cancelled),
        found = transport.await_path(&hash, PATH_REQUEST_TIMEOUT, None) => {
            if !found {
                debug!(
                    "Mesh heard no path to propagation node {} within {}s; the link to it \
                     will likely fail for want of one, and the next attempt asks again",
                    short(&hash.to_hex_string()),
                    PATH_REQUEST_TIMEOUT.as_secs()
                );
            }
        }
    }
    Ok(true)
}

/// Asks for the configured propagation nodes the table lacks at join and then every
/// `every` while any is not filed, whatever else is filed: a first path request can go
/// unanswered (a sibling session on the same rnsd asked within the same moment, or the
/// node was briefly unreachable), and no other trigger is sure to come within the hour.
/// A round that files one starts a sync. Ends with the node.
pub(super) async fn ask_for_configured_nodes(
    slot: Weak<MeshSlot>,
    runtime: Weak<MeshRuntime>,
    cancel: CancellationToken,
    every: Duration,
) {
    loop {
        let Some(node) = runtime.upgrade() else {
            return;
        };
        let slot = slot.clone();
        node.resolve_configured_propagation_nodes_in_background(move || {
            if let Some(slot) = slot.upgrade() {
                slot.request_sync();
            }
        })
        .await;
        let configured = node.configured_propagation_nodes.clone();
        drop(node);
        tokio::select! {
            () = cancel.cancelled() => return,
            () = sleep(every) => {}
        }
        // A round stamps its start inside the task it spawned, a moment after this one
        // began, and a post may have begun one since: the tick waits out the gap from the
        // latest stamp, looking again at most every `every`, so it is never refused by it.
        while let Some(left) = configured
            .until_next_round(Instant::now())
            .filter(|left| !left.is_zero())
        {
            tokio::select! {
                () = cancel.cancelled() => return,
                () = sleep(left.min(every)) => {}
            }
        }
    }
}

/// Asks the mesh for a path to each configured propagation node `table` does not hold and
/// files the announce each path response carries through
/// `PropagationNodeTable::file_configured`, by the path-response rules (a node not on
/// file is filed, an aged-out record stays aged out until the node announces),
/// waiting up to `PATH_REQUEST_TIMEOUT` for them all. A hash answered by an
/// announce that is not a usable propagation node's, or not answered at all, is logged
/// once per run and not filed. Whether a node was filed; `false` at once while another
/// round is out or one began within `CONFIGURED_NODE_ASK_GAP`, and as soon as `cancel`
/// fires.
pub(super) async fn resolve_configured_nodes(
    transport: &Transport,
    configured: &ConfiguredPropagationNodes,
    table: &PropagationNodeTable,
    cancel: &CancellationToken,
) -> bool {
    let mut pending: HashSet<AddressHash> = configured
        .missing(table, SystemTime::now())
        .into_iter()
        .collect();
    if pending.is_empty() {
        return false;
    }
    let Some(_round) = configured.begin_round(Instant::now()) else {
        return false;
    };
    let mut announces = transport.recv_announces().await;
    for address in &pending {
        debug!(
            "Mesh asking for a path to configured propagation node {}",
            short(&address.to_hex_string())
        );
        transport.request_path(address, None, None).await;
    }
    let mut filed = false;
    let deadline = sleep(PATH_REQUEST_TIMEOUT);
    tokio::pin!(deadline);
    while !pending.is_empty() {
        let event = tokio::select! {
            () = cancel.cancelled() => return filed,
            () = &mut deadline => break,
            event = announces.recv() => match event {
                Ok(event) => event,
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
            },
        };
        let desc = event.destination.lock().await.desc;
        if !pending.remove(&desc.address_hash) {
            continue;
        }
        let hash = desc.address_hash.to_hex_string();
        let now = SystemTime::now();
        match table.file_configured(&desc, event.app_data.as_slice(), event.hops, now) {
            Ok(true) => {
                debug!(
                    "Mesh filed configured propagation node {} from its path response",
                    short(&hash)
                );
                filed = true;
            }
            Ok(false) => {
                if configured.first_telling(&format!("aged out {hash}")) {
                    debug!(
                        "Mesh configured propagation node {} answered its path request, but its record \
                         has aged out and a path response does not renew it; it waits for its next announce",
                        short(&hash)
                    );
                }
            }
            Err(PropagationNodeError::NotAPropagationNode) => {
                if configured.first_telling(&hash) {
                    info!(
                        "Mesh configured propagation node {} answered its path request, but not as a propagation node; it is not filed",
                        short(&hash)
                    );
                }
            }
            Err(err) => {
                if configured.first_telling(&hash) {
                    info!(
                        "Mesh configured propagation node {} answered its path request with an announce it could not use ({}); it is not filed",
                        short(&hash),
                        redact_hashes(&err.to_string())
                    );
                }
            }
        }
    }
    for address in pending {
        let hash = address.to_hex_string();
        if configured.first_telling(&hash) {
            info!(
                "Mesh configured propagation node {} did not answer its path request within {} s; it is not filed",
                short(&hash),
                PATH_REQUEST_TIMEOUT.as_secs()
            );
        }
    }
    filed
}

/// Writes both tables, peers first, on a blocking thread, since a write may wait on
/// another process's file lock.
pub(super) async fn persist_tables(
    peers: &Arc<PeerTable>,
    propagation_nodes: &Arc<PropagationNodeTable>,
    trigger: PersistTrigger,
) {
    let persisted = tokio::task::spawn_blocking({
        let peers = Arc::clone(peers);
        let propagation_nodes = Arc::clone(propagation_nodes);
        move || {
            let persisted = peers.persist_if_dirty();
            propagation_nodes.persist_if_dirty_or_warn(trigger);
            persisted
        }
    })
    .await;
    match (persisted, trigger) {
        (Ok(Ok(())), _) => {}
        (Ok(Err(err)), PersistTrigger::Timer) => warn!(
            "Failed to persist the mesh peer table: {}",
            redact_hashes(&format!("{err:#}"))
        ),
        (Ok(Err(err)), PersistTrigger::Stop) => warn!(
            "Failed to persist the mesh peer table on stop: {}",
            redact_hashes(&format!("{err:#}"))
        ),
        (Err(err), PersistTrigger::Timer) => warn!(
            "Mesh peer table write did not finish: {}",
            redact_hashes(&err.to_string())
        ),
        (Err(err), PersistTrigger::Stop) => warn!(
            "Mesh peer table write on stop did not finish: {}",
            redact_hashes(&err.to_string())
        ),
    }
}

pub(super) async fn persist_tables_periodically(
    peers: Arc<PeerTable>,
    propagation_nodes: Arc<PropagationNodeTable>,
    cancel: CancellationToken,
) {
    run_periodic(
        Duration::from_secs(PEER_PERSIST_INTERVAL_SECS),
        // The first tick of an interval fires immediately; nothing has changed since load.
        FirstTick::Skip,
        cancel,
        move || {
            let peers = Arc::clone(&peers);
            let propagation_nodes = Arc::clone(&propagation_nodes);
            async move {
                persist_tables(&peers, &propagation_nodes, PersistTrigger::Timer).await;
                ControlFlow::Continue(())
            }
        },
    )
    .await;
}
