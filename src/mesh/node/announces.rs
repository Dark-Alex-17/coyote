use super::*;

/// Sends one announce and records the moment in `last_announce_at`, so every path that
/// announces (start, connect, reconnect, heartbeat, re-key) is counted there.
pub(super) async fn announce_destination(
    transport: &Transport,
    dest: &Arc<Mutex<SingleInputDestination>>,
    hash: &AddressHash,
    app_data: &[u8],
    last_announce_at: &ArcSwapOption<SystemTime>,
) -> Result<Instant> {
    #[cfg(all(test, unix))]
    if FAIL_NEXT_ANNOUNCE_OF.lock().remove(hash) {
        bail!(
            "Telling the mesh that session address {} is online failed for the test",
            hash.to_hex_string()
        );
    }
    #[cfg(all(test, unix))]
    {
        let delay = DELAY_NEXT_ANNOUNCE_OF.lock().remove(hash);
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
    }
    match transport.try_send_announce(dest, Some(app_data)).await {
        Ok(()) => {}
        // The transport defers an announce made in the same second as the last one and
        // throttles any other while that one waits; the waiting one carries the same
        // app data, so this request is met by it rather than failed. It is not stored in
        // `last_announce_at`, which then still holds the moment the pending one was made.
        Err(RnsError::AnnounceThrottled) => {
            debug!(
                "Mesh announce for destination {} coalesced into the one already pending",
                short(&hash.to_hex_string())
            );
            return Ok(Instant::now());
        }
        Err(err) => bail!(
            "Failed to show session address {} online on the mesh: {err}",
            hash.to_hex_string()
        ),
    }
    last_announce_at.store(Some(Arc::new(SystemTime::now())));
    debug!(
        "Sent mesh announce for destination {}",
        short(&hash.to_hex_string())
    );
    Ok(Instant::now())
}

/// The destinations whose next announce, whichever path sends it, fails instead of being
/// built; that announce consumes its own entry. Keyed by destination so tests arming it
/// at once in the same process neither fail nor disarm each other's announce.
#[cfg(all(test, unix))]
static FAIL_NEXT_ANNOUNCE_OF: std::sync::LazyLock<parking_lot::Mutex<HashSet<AddressHash>>> =
    std::sync::LazyLock::new(Default::default);

/// Makes the next announce of destination `hash` fail; the one after it is sent as usual.
/// Armed before a start, that is the start's first announce.
#[cfg(all(test, unix))]
pub(crate) fn fail_next_announce_of(hash: AddressHash) {
    FAIL_NEXT_ANNOUNCE_OF.lock().insert(hash);
}

/// How long the next announce of each destination waits before it is built, standing in
/// for a stamp that takes that long to grind; that announce consumes its own entry.
#[cfg(all(test, unix))]
static DELAY_NEXT_ANNOUNCE_OF: std::sync::LazyLock<
    parking_lot::Mutex<HashMap<AddressHash, Duration>>,
> = std::sync::LazyLock::new(Default::default);

#[cfg(all(test, unix))]
pub(crate) fn delay_next_announce_of(hash: AddressHash, delay: Duration) {
    DELAY_NEXT_ANNOUNCE_OF.lock().insert(hash, delay);
}

/// What `record_announce` read off a Coyote announce and did with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FiledAnnounce {
    pub(super) change: PeerChange,
    display_name: Option<String>,
    protocol_version: u16,
    compatibility: Compatibility,
}

/// The app data of a received announce; `None`, logged, when it is not a Coyote announce.
fn decode_announce(destination_hash: &str, app_data: &[u8], hops: u8) -> Option<AnnounceAppData> {
    let Some(decoded) = AnnounceAppData::decode(app_data) else {
        debug!(
            "Ignored announce from {} ({hops} hops): not a Coyote node",
            short(destination_hash)
        );
        return None;
    };
    debug!(
        "Received mesh announce from {} ({hops} hops, protocol version {})",
        short(destination_hash),
        decoded.version
    );
    Some(decoded)
}

/// Who a received announce says it is: its destination, identity and name hashes, and
/// the identity's key as `Identity::to_hex_string` writes it. The transport verified
/// that these derive one another before handing the announce over.
pub(super) struct AnnouncedDestination {
    pub(super) destination_hash: String,
    pub(super) identity_hash: String,
    pub(super) name_hash: String,
    pub(super) public_key: Option<String>,
}

#[cfg(test)]
impl AnnouncedDestination {
    pub(super) fn without_key(
        destination_hash: impl Into<String>,
        identity_hash: impl Into<String>,
        name_hash: impl Into<String>,
    ) -> Self {
        Self {
            destination_hash: destination_hash.into(),
            identity_hash: identity_hash.into(),
            name_hash: name_hash.into(),
            public_key: None,
        }
    }
}

/// Files one received announce in the peer table; `None` when it is not a Coyote announce.
pub(super) fn record_announce(
    peers: &PeerTable,
    announced: AnnouncedDestination,
    app_data: &[u8],
    hops: u8,
    now: SystemTime,
) -> Option<FiledAnnounce> {
    let AnnouncedDestination {
        destination_hash,
        identity_hash,
        name_hash,
        public_key,
    } = announced;
    let decoded = decode_announce(&destination_hash, app_data, hops)?;
    let compatibility = Compatibility::of(decoded.version);
    if let Compatibility::Incompatible { found } = compatibility {
        debug!(
            "Mesh peer {} is incompatible: it speaks protocol {found}, this Coyote supports {MESH_PROTOCOL_MIN_SUPPORTED}..={MESH_PROTOCOL_VERSION}",
            short(&destination_hash)
        );
    }
    let change = peers.observe(
        PeerSighting {
            destination_hash: destination_hash.clone(),
            identity_hash,
            name_hash,
            public_key,
            display_name: decoded.display_name.clone(),
            protocol_version: decoded.version,
        },
        now,
    );
    match change {
        PeerChange::Added => debug!("Added mesh peer {}", short(&destination_hash)),
        PeerChange::Refreshed => debug!("Refreshed mesh peer {}", short(&destination_hash)),
    }
    Some(FiledAnnounce {
        change,
        display_name: decoded.display_name,
        protocol_version: decoded.version,
        compatibility,
    })
}

/// Fires of `mesh.peer.discovered` per second across all peers, and the most the bucket
/// holds. A filer that has spent its tokens drops the fire rather than queueing it.
pub(super) const DISCOVERED_FIRES_PER_SEC: f64 = 16.0;

/// A destination's last `mesh.peer.discovered` fire and the facts it carried.
struct DiscoveredFire {
    at: SystemTime,
    display_name: Option<String>,
    protocol_version: u16,
    hops: u8,
}

/// Which `mesh.peer.discovered` fires get through. A peer's first sighting is always due;
/// a refresh only when its name, protocol version or hop count differ from what was last
/// fired for it, or that fire is at least `HEARTBEAT_SECS` old. On top of that a token
/// bucket caps the rate across all peers and may drop a due fire, in which case the peer's
/// next refresh fires with `COYOTE_MESH_FIRST_SEEN=false`. The map forgets destinations
/// whose last fire is older than two heartbeats and is capped at the peer table's size,
/// so a flood of distinct destinations cannot grow it without bound.
#[derive(Default)]
pub(super) struct DiscoveredThrottle {
    fired: HashMap<String, DiscoveredFire>,
    tokens: f64,
    refilled_at: Option<SystemTime>,
    dropping: bool,
}

impl DiscoveredThrottle {
    fn admits(
        &mut self,
        destination: &str,
        filed: &FiledAnnounce,
        hops: u8,
        now: SystemTime,
    ) -> bool {
        let due = match (filed.change, self.fired.get(destination)) {
            (PeerChange::Added, _) | (PeerChange::Refreshed, None) => true,
            (PeerChange::Refreshed, Some(last)) => {
                last.display_name != filed.display_name
                    || last.protocol_version != filed.protocol_version
                    || last.hops != hops
                    || now
                        .duration_since(last.at)
                        .is_ok_and(|since| since.as_secs() >= HEARTBEAT_SECS)
            }
        };
        if !due {
            return false;
        }
        self.refill(now);
        if self.tokens < 1.0 {
            if !self.dropping {
                debug!(
                    "Mesh peer discovery is firing hooks faster than {DISCOVERED_FIRES_PER_SEC} a second; dropping fires until the rate falls"
                );
                self.dropping = true;
            }
            return false;
        }
        self.tokens -= 1.0;
        self.dropping = false;
        self.remember(destination, filed, hops, now);
        true
    }

    fn refill(&mut self, now: SystemTime) {
        self.tokens = match self.refilled_at {
            None => DISCOVERED_FIRES_PER_SEC,
            Some(at) => {
                let elapsed = now.duration_since(at).unwrap_or_default();
                (self.tokens + elapsed.as_secs_f64() * DISCOVERED_FIRES_PER_SEC)
                    .min(DISCOVERED_FIRES_PER_SEC)
            }
        };
        self.refilled_at = Some(now);
    }

    fn remember(&mut self, destination: &str, filed: &FiledAnnounce, hops: u8, now: SystemTime) {
        if !self.fired.contains_key(destination) {
            if let Some(forgotten_before) = now.checked_sub(PEER_STALE_AFTER) {
                self.fired.retain(|_, last| last.at > forgotten_before);
            }
            if self.fired.len() >= PEER_TABLE_MAX_ENTRIES {
                let oldest = self
                    .fired
                    .iter()
                    .min_by_key(|(_, last)| last.at)
                    .map(|(hash, _)| hash.clone());
                if let Some(oldest) = oldest {
                    self.fired.remove(&oldest);
                }
            }
        }
        self.fired.insert(
            destination.to_string(),
            DiscoveredFire {
                at: now,
                display_name: filed.display_name.clone(),
                protocol_version: filed.protocol_version,
                hops,
            },
        );
    }
}

/// Where a heard announce goes: the peer table, the trust list's sightings, and
/// `mesh.peer.discovered`, trusted or not, compatible or not, as far as the throttle
/// lets it through. An announce the peer sent as a path response goes to the peer table's
/// route facts only, unless it is newer than anything the row's instance said this run.
pub(super) struct AnnounceFiler<'a> {
    pub(super) peers: &'a PeerTable,
    pub(super) trust: &'a TrustStore,
    pub(super) hooks: &'a MeshHooks,
    pub(super) throttle: DiscoveredThrottle,
}

impl AnnounceFiler<'_> {
    /// Files a heard announce by its emission against the newest one this run holds for
    /// the row, and notes it. A copy of one already heard follows the route and reads
    /// `None`, so the callers start nothing they start for a filed announce: one emitted
    /// before the newest held, as a relay sends a stored copy long after the instance
    /// left, a path response no newer than it, or, on a row marked left, any announce no
    /// newer than it once a sighting carried it. Any other announce made no later than the
    /// row's farewell, which a relay may forward after it, follows the route and keeps the
    /// mark. Otherwise a plain announce files as `file`, and so does a path response for a
    /// destination without a row or one newer than the newest held. A path response for a
    /// known row with no emission held, as after a restart, only follows the route and is
    /// no presence, since a relay may answer from a copy it stored.
    pub(super) fn file_stamped(
        &mut self,
        announced: AnnouncedDestination,
        app_data: &[u8],
        hops: u8,
        path_response: bool,
        stamp: AnnounceStamp,
        now: SystemTime,
    ) -> Option<PeerChange> {
        let destination_hash = announced.destination_hash.clone();
        let latest = self.peers.latest_emitted(&destination_hash);
        let left = self
            .peers
            .get(&destination_hash)
            .is_some_and(|row| row.left_at.is_some());
        let counted = self.peers.counted_emission(&destination_hash);
        let (change, sighting) = if left && counted.is_some_and(|held| stamp.emitted <= held) {
            self.follow_stored_copy(&announced, app_data, hops);
            return None;
        } else if self.peers.emitted_before_left(&destination_hash, &stamp) {
            self.follow_or_file(announced, app_data, hops, now)?
        } else if !path_response {
            if latest.is_some_and(|latest| stamp.emitted < latest) {
                self.follow_stored_copy(&announced, app_data, hops);
                return None;
            }
            (self.file(announced, app_data, hops, now)?, true)
        } else if self.peers.get(&destination_hash).is_none()
            || latest.is_some_and(|latest| stamp.emitted > latest)
        {
            (self.file(announced, app_data, hops, now)?, true)
        } else if latest.is_some() {
            self.follow_stored_copy(&announced, app_data, hops);
            return None;
        } else {
            self.follow_or_file(announced, app_data, hops, now)?
        };
        self.peers.note_emitted(&destination_hash, stamp, sighting);
        Some(change)
    }

    /// Route facts and the key-change check only, for an announce that is no sighting of a
    /// known row. Keyed on the announced destination, never on the identity, so it moves
    /// no sighting time and fires no discovery, while a rotated key is still a rotated key.
    /// A destination without a row, swept meanwhile or never filed, files as a first
    /// sighting through `file`. The flag says whether it filed a sighting.
    pub(super) fn follow_or_file(
        &mut self,
        announced: AnnouncedDestination,
        app_data: &[u8],
        hops: u8,
        now: SystemTime,
    ) -> Option<(PeerChange, bool)> {
        let decoded = decode_announce(&announced.destination_hash, app_data, hops)?;
        if !self.follow_route(&announced, decoded) {
            return Some((self.file(announced, app_data, hops, now)?, true));
        }
        debug!(
            "Followed the route to session {} from an announce it may not have made now",
            short(&announced.destination_hash)
        );
        self.note_key_change(&announced.identity_hash, &announced.name_hash, now);
        Some((PeerChange::Refreshed, false))
    }

    fn follow_stored_copy(&self, announced: &AnnouncedDestination, app_data: &[u8], hops: u8) {
        if let Some(decoded) = decode_announce(&announced.destination_hash, app_data, hops)
            && self.follow_route(announced, decoded)
        {
            debug!(
                "Followed the route to session {} from a stored copy of an announce",
                short(&announced.destination_hash)
            );
        }
    }

    fn follow_route(&self, announced: &AnnouncedDestination, decoded: AnnounceAppData) -> bool {
        self.peers.follow_route(PeerSighting {
            destination_hash: announced.destination_hash.clone(),
            identity_hash: announced.identity_hash.clone(),
            name_hash: announced.name_hash.clone(),
            public_key: announced.public_key.clone(),
            display_name: decoded.display_name,
            protocol_version: decoded.version,
        })
    }

    pub(super) fn file(
        &mut self,
        announced: AnnouncedDestination,
        app_data: &[u8],
        hops: u8,
        now: SystemTime,
    ) -> Option<PeerChange> {
        let destination_hash = announced.destination_hash.clone();
        let identity_hash = announced.identity_hash.clone();
        let name_hash = announced.name_hash.clone();
        let filed = record_announce(self.peers, announced, app_data, hops, now)?;
        self.trust
            .mark_seen(&destination_hash, &identity_hash, &name_hash, now);
        self.note_key_change(&identity_hash, &name_hash, now);
        if self.throttle.admits(&destination_hash, &filed, hops, now) {
            self.hooks.fire(MeshEvent::PeerDiscovered {
                destination: destination_hash,
                identity: identity_hash,
                name: filed.display_name,
                hops,
                protocol_version: filed.protocol_version,
                compatibility: filed.compatibility,
                change: filed.change,
            });
        }
        Some(filed.change)
    }

    fn note_key_change(&self, identity_hash: &str, name_hash: &str, now: SystemTime) {
        let (Some(identity), Some(name_hash_bytes)) =
            (parse_hash(identity_hash), decode_name_hash(name_hash))
        else {
            return;
        };
        self.trust
            .judge_origin(&identity, &name_hash_bytes, now, Mark::Always)
            .mark(identity_hash, name_hash);
    }
}

/// The pre-flight half of the version gate: a peer the table knows speaks a protocol this
/// node does not is refused before any link is opened. A peer the table does not know
/// proceeds; the wire decides.
pub(super) fn refuse_incompatible_peer(
    peers: &PeerTable,
    dest_hex: &str,
    path: &str,
) -> Result<(), RequestError> {
    match peers.get(dest_hex).map(|record| record.compatibility) {
        Some(Compatibility::Incompatible { found }) => {
            debug!(
                "Mesh request for {path} to {} was not sent: the peer speaks protocol {found}, this Coyote supports {MESH_PROTOCOL_MIN_SUPPORTED}..={MESH_PROTOCOL_VERSION}",
                short(dest_hex)
            );
            Err(RequestError::UnsupportedVersion {
                found: Some(found),
                min: MESH_PROTOCOL_MIN_SUPPORTED,
                max: MESH_PROTOCOL_VERSION,
            })
        }
        Some(Compatibility::Compatible) | None => Ok(()),
    }
}

/// The other half: a peer that refused this node's version over the wire is marked so the
/// next request stops at `refuse_incompatible_peer`. The peer's `max` is the newest
/// protocol it speaks, which is what the record names. A refusal whose window is empty or
/// contains the version this node sent is not a version mismatch, and marks nothing: the
/// peer's word alone does not get to cut a compatible peer off.
pub(super) fn note_version_refusal(
    peers: &PeerTable,
    dest_hex: &str,
    path: &str,
    sent: u16,
    outcome: &Result<rmpv::Value, RequestError>,
) {
    let Err(RequestError::UnsupportedVersion { min, max, .. }) = outcome else {
        return;
    };
    if min > max || (*min..=*max).contains(&sent) {
        debug!(
            "Mesh request for {path} to {} was refused for protocol version {sent} with an inconsistent window {min}..={max}; the peer is not marked",
            short(dest_hex)
        );
        return;
    }
    peers.mark_incompatible(dest_hex, *max);
    debug!(
        "Mesh request for {path} to {} was refused for its protocol version; the peer speaks protocol {max} and is marked incompatible",
        short(dest_hex)
    );
}

/// A link to `dest_hex` that did not come up says the peer may have left the mesh when its
/// row was heard within `PEER_STALE_AFTER` of `now`; every other outcome is returned as it
/// is.
pub(super) fn note_recently_seen(
    peers: &PeerTable,
    dest_hex: &str,
    mut outcome: Result<rmpv::Value, RequestError>,
    now: SystemTime,
) -> Result<rmpv::Value, RequestError> {
    // A link tried again over a route just asked for, or right after a path request, is
    // the far-session case and never reads as the session having left, unless its row
    // said it left.
    if let Err(RequestError::LinkActivationTimeout {
        recently_seen,
        retried_to,
        ..
    }) = &mut outcome
    {
        let row = peers.get(dest_hex);
        if row.as_ref().is_some_and(|row| row.left_at.is_some()) {
            *retried_to = None;
        }
        *recently_seen = retried_to.is_none() && row.is_some_and(|peer| !peer.is_stale(now));
    }
    outcome
}

/// How the last direct request to a session failed on the far side of this session's own
/// connection to the mesh.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FailedContact {
    /// The request went out, or a connection came up, and no answer came back.
    NoAnswer,
    /// No connection to the session came up.
    NoConnection,
    /// The session declined to serve this one.
    Refused,
    /// The session refused this session's protocol version.
    VersionRefused,
}

impl FailedContact {
    /// `None` for an error that says nothing about the other session: this side's own
    /// limits and stops, and a refusal that faults what was sent rather than who sent it.
    pub(crate) fn of(err: &RequestError) -> Option<Self> {
        match err {
            RequestError::LinkActivationTimeout { .. } | RequestError::LinkNotOpened(_) => {
                Some(Self::NoConnection)
            }
            RequestError::Timeout { .. }
            | RequestError::LateLinkUnanswered { .. }
            | RequestError::IdentifyTimeout { .. }
            | RequestError::ResponseIncomplete { .. }
            | RequestError::RequestIncomplete { .. }
            | RequestError::LinkFailed(_)
            | RequestError::LinkDropped
            | RequestError::LinkClosed => Some(Self::NoAnswer),
            RequestError::Refused(code) if code.declines_the_requester() => Some(Self::Refused),
            RequestError::UnsupportedVersion { .. } => Some(Self::VersionRefused),
            RequestError::Refused(_)
            | RequestError::LocalTimeout { .. }
            | RequestError::Oversize { .. }
            | RequestError::ResponseOversize { .. }
            | RequestError::Decode(_)
            | RequestError::Send(_)
            | RequestError::NotRunning
            | RequestError::Shutdown => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LastFailure {
    pub kind: FailedContact,
    pub at: SystemTime,
}

/// The last failed direct request to each session in this run, cleared by the next one
/// that is answered. Held in memory only, and kept to the sessions the peer table holds.
#[derive(Default)]
pub(crate) struct LastFailures(parking_lot::Mutex<HashMap<String, LastFailure>>);

impl LastFailures {
    /// An answer clears `dest_hex`'s record; a failure that says something about the
    /// other session replaces it; any other failure leaves it as it was.
    pub(super) fn note(
        &self,
        dest_hex: &str,
        outcome: &Result<rmpv::Value, RequestError>,
        now: SystemTime,
    ) {
        let mut failures = self.0.lock();
        match outcome {
            Ok(_) => {
                failures.remove(dest_hex);
            }
            Err(err) => {
                if let Some(kind) = FailedContact::of(err) {
                    failures.insert(dest_hex.to_string(), LastFailure { kind, at: now });
                }
            }
        }
    }

    pub(crate) fn get(&self, dest_hex: &str) -> Option<LastFailure> {
        self.0.lock().get(dest_hex).copied()
    }

    pub(super) fn prune(&self, keep: impl Fn(&str) -> bool) {
        self.0.lock().retain(|destination, _| keep(destination));
    }
}

pub(super) async fn receive_announces(
    mut announces: broadcast::Receiver<AnnounceEvent>,
    peers: Arc<PeerTable>,
    trust: Arc<TrustStore>,
    propagation_nodes: Arc<PropagationNodeTable>,
    hooks: MeshHooks,
    runtime: Weak<MeshRuntime>,
    cancel: CancellationToken,
) {
    let mut filer = AnnounceFiler {
        peers: &peers,
        trust: &trust,
        hooks: &hooks,
        throttle: DiscoveredThrottle::default(),
    };
    loop {
        let event = tokio::select! {
            () = cancel.cancelled() => break,
            event = announces.recv() => match event {
                Ok(event) => event,
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    debug!("Mesh announce receiver fell behind and skipped {skipped} announces");
                    continue;
                }
                Err(broadcast::error::RecvError::Closed) => break,
            },
        };
        let desc = event.destination.lock().await.desc;
        let now = SystemTime::now();
        if propagation_nodes.observe_announce(
            &desc,
            event.app_data.as_slice(),
            event.hops,
            event.is_path_response,
            now,
        ) {
            continue;
        }
        let announced = AnnouncedDestination {
            destination_hash: desc.address_hash.to_hex_string(),
            identity_hash: desc.identity.address_hash.to_hex_string(),
            name_hash: hex_lower(&event.name_hash),
            public_key: Some(desc.identity.to_hex_string()),
        };
        let app_data = event.app_data.as_slice();
        let destination = announced.destination_hash.clone();
        let known = peers.get(&destination);
        let had_left = known.as_ref().is_some_and(|row| row.left_at.is_some());
        let stamp = AnnounceStamp {
            emitted: event.emitted,
        };
        let filed = filer
            .file_stamped(
                announced,
                app_data,
                event.hops,
                event.is_path_response,
                stamp,
                now,
            )
            .is_some();
        let still_left = peers
            .get(&destination)
            .is_some_and(|row| row.left_at.is_some());
        if had_left && filed && !still_left {
            note_return(&runtime, &destination);
        }
        if filed && let Some(runtime) = runtime.upgrade() {
            // Your own sessions are named from the registry, never a card, so only another
            // user's session is heard again; that test reads nothing from disk.
            let reheard = known.as_ref().is_some_and(|row| {
                !row.identity_hash
                    .eq_ignore_ascii_case(runtime.fingerprint())
            }) && (had_left || !runtime.card_cadence().heard_in_run(&destination));
            let trigger = if reheard {
                CardTrigger::Reheard
            } else if event.is_path_response {
                CardTrigger::Answered
            } else {
                CardTrigger::Heard
            };
            runtime.consider_card_fetch(&destination, trigger);
        }
    }
}

/// Tells the slot that `destination`, marked left, is back: it announced again or was
/// heard over a link.
pub(super) fn note_return(runtime: &Weak<MeshRuntime>, destination: &str) {
    let surface = runtime
        .upgrade()
        .and_then(|runtime| runtime.peer_surface.lock().as_ref().and_then(Weak::upgrade));
    if let Some(surface) = surface {
        surface.note_return(destination);
    }
}

pub(super) async fn announce_periodically(runtime: Weak<MeshRuntime>, cancel: CancellationToken) {
    spawn_periodic(
        Duration::from_secs(HEARTBEAT_PERIOD_SECS),
        // The first tick fires immediately; `start` already sent that announce.
        FirstTick::Skip,
        runtime,
        cancel,
        |runtime| async move {
            if let Err(err) = runtime.announce_now().await {
                warn!(
                    "Failed to send the mesh heartbeat announce: {}",
                    redact_hashes(&format!("{err:#}"))
                );
            }
        },
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use rns_transport::rand_core::OsRng;

    #[test]
    fn a_failed_contact_is_read_only_from_errors_about_the_other_session() {
        let after = Duration::from_secs(5);
        let path = || "/status".to_string();
        for (err, kind) in [
            (
                RequestError::LinkActivationTimeout {
                    path: path(),
                    after,
                    recently_seen: false,
                    retried_to: None,
                },
                Some(FailedContact::NoConnection),
            ),
            (
                RequestError::LinkNotOpened("no path".into()),
                Some(FailedContact::NoConnection),
            ),
            (
                RequestError::Timeout {
                    path: path(),
                    after,
                },
                Some(FailedContact::NoAnswer),
            ),
            (RequestError::LinkDropped, Some(FailedContact::NoAnswer)),
            (RequestError::LinkClosed, Some(FailedContact::NoAnswer)),
            (
                RequestError::Refused(RefusalCode::NoAccess),
                Some(FailedContact::Refused),
            ),
            (
                RequestError::Refused(RefusalCode::NoIdentity),
                Some(FailedContact::Refused),
            ),
            (
                RequestError::UnsupportedVersion {
                    found: Some(1),
                    min: 2,
                    max: 3,
                },
                Some(FailedContact::VersionRefused),
            ),
            (RequestError::Refused(RefusalCode::Throttled), None),
            (
                RequestError::LocalTimeout {
                    path: path(),
                    after,
                },
                None,
            ),
            (RequestError::Oversize { len: 9, max: 8 }, None),
            (RequestError::Send("busy".into()), None),
            (RequestError::NotRunning, None),
            (RequestError::Shutdown, None),
        ] {
            assert_eq!(FailedContact::of(&err), kind, "{err:?}");
        }
    }

    #[test]
    fn an_answer_clears_the_last_failure_and_an_error_about_this_side_keeps_it() {
        let failures = LastFailures::default();
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let later = t0 + Duration::from_secs(60);
        failures.note("aa", &Err(RequestError::LinkNotOpened("x".into())), t0);
        assert_eq!(
            failures.get("aa"),
            Some(LastFailure {
                kind: FailedContact::NoConnection,
                at: t0
            })
        );

        failures.note("aa", &Err(RequestError::Shutdown), later);
        assert_eq!(failures.get("aa").map(|failure| failure.at), Some(t0));

        failures.note("aa", &Err(RequestError::LinkClosed), later);
        assert_eq!(
            failures.get("aa"),
            Some(LastFailure {
                kind: FailedContact::NoAnswer,
                at: later
            })
        );

        failures.note("aa", &Ok(rmpv::Value::Nil), later);
        assert_eq!(failures.get("aa"), None);
    }

    #[test]
    fn pruning_keeps_only_the_sessions_asked_for() {
        let failures = LastFailures::default();
        let now = SystemTime::UNIX_EPOCH;
        for destination in ["aa", "bb"] {
            failures.note(destination, &Err(RequestError::LinkDropped), now);
        }
        failures.prune(|destination| destination == "bb");
        assert_eq!(failures.get("aa"), None);
        assert!(failures.get("bb").is_some());
    }

    #[test]
    fn peer_discovered_throttle_forgets_stale_destinations_and_caps_its_map() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let mut throttle = DiscoveredThrottle::default();
        let filed = FiledAnnounce {
            change: PeerChange::Added,
            display_name: None,
            protocol_version: MESH_PROTOCOL_VERSION,
            compatibility: Compatibility::Compatible,
        };
        let destination = |n: usize| hex_lower(&(n as u32).to_be_bytes()).repeat(4);
        let file_at = |throttle: &mut DiscoveredThrottle, n: usize, at: SystemTime| {
            // Keep the bucket out of the way: this test is about the map, not the rate.
            throttle.tokens = DISCOVERED_FIRES_PER_SEC;
            throttle.refilled_at = Some(at);
            assert!(throttle.admits(&destination(n), &filed, 1, at));
        };

        for n in 0..=PEER_TABLE_MAX_ENTRIES {
            file_at(&mut throttle, n, now);
        }
        assert_eq!(
            throttle.fired.len(),
            PEER_TABLE_MAX_ENTRIES,
            "one more destination than the cap evicts the oldest"
        );

        let later = now + PEER_STALE_AFTER + Duration::from_secs(1);
        file_at(&mut throttle, PEER_TABLE_MAX_ENTRIES + 1, later);
        assert_eq!(
            throttle.fired.len(),
            1,
            "every destination last fired over two heartbeats ago is forgotten"
        );
        assert!(
            throttle
                .fired
                .contains_key(&destination(PEER_TABLE_MAX_ENTRIES + 1))
        );
    }

    /// A stopped transport refuses an announce with `StampUnavailable`, the error an
    /// announce whose stamp could not be ground gets too; it reads as any other announce
    /// that could not be built.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_announce_without_a_stamp_fails_as_an_unbuilt_announce() {
        let identity = TransportIdentity::new_from_rand(OsRng);
        let transport = Transport::new(transport_config(SCOPE_APP_NAME, &identity, false));
        let dest = transport
            .register_destination(SingleInputDestination::new(
                identity,
                session_destination_name("unstamped"),
            ))
            .await;
        let hash = dest.lock().await.desc.address_hash;
        transport.stop().await;

        let err = announce_destination(&transport, &dest, &hash, b"", &ArcSwapOption::empty())
            .await
            .unwrap_err();

        assert_eq!(
            err.to_string(),
            format!(
                "Failed to show session address {} online on the mesh: stamp unavailable",
                hash.to_hex_string()
            )
        );
    }
}
