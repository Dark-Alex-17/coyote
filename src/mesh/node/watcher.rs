use super::interfaces::{CONNECTION_ENDED, disconnect_sentence};
use super::*;

/// The next event on the transport's interface events, or `Err(n)` once the watcher fell
/// `n` events behind and they are gone. Never resolves once the stream is closed, so the
/// watcher's `select!` keeps serving the `local` arm.
async fn next_interface_event(
    events: &mut broadcast::Receiver<InterfaceEvent>,
) -> Result<InterfaceEvent, u64> {
    match events.recv().await {
        Ok(event) => Ok(event),
        Err(broadcast::error::RecvError::Lagged(missed)) => Err(missed),
        Err(broadcast::error::RecvError::Closed) => std::future::pending().await,
    }
}

/// The next state event of the attached `local` rnsd's client, `None` once its stream has
/// ended. Never resolves while no stream is open.
async fn next_shared_instance_event(local: &mut Option<LocalWatch>) -> Option<SharedInstanceEvent> {
    match local {
        Some(local) => local.events.recv().await,
        None => std::future::pending().await,
    }
}

/// The greetings of one kind sent within the last hour: rnsd's upstream reconnects, up to
/// `RECONNECT_GREETINGS_PER_HOUR` (the default), or this host's moves, up to
/// `MOVE_GREETINGS_PER_HOUR` (`GreetingBudget::moves`). Holds at most `cap` instants, read
/// against the `now` each call is given.
#[derive(Debug)]
pub(super) struct GreetingBudget {
    pub(super) greeted_at: VecDeque<Instant>,
    cap: usize,
}

impl Default for GreetingBudget {
    fn default() -> Self {
        Self {
            greeted_at: VecDeque::new(),
            cap: RECONNECT_GREETINGS_PER_HOUR,
        }
    }
}

impl GreetingBudget {
    /// The budget for moves of this host's network.
    pub(super) fn moves() -> Self {
        Self {
            greeted_at: VecDeque::new(),
            cap: MOVE_GREETINGS_PER_HOUR,
        }
    }

    /// The window the budget counts greetings over.
    const WINDOW: Duration = Duration::from_secs(3600);

    /// Takes one greeting at `now` and returns `true`, or returns `false` and takes
    /// nothing when the hour before `now` already holds `cap` greetings. A greeting stops
    /// counting a full hour after it was taken.
    pub(super) fn take(&mut self, now: Instant) -> bool {
        while self
            .greeted_at
            .front()
            .is_some_and(|at| now.saturating_duration_since(*at) >= Self::WINDOW)
        {
            self.greeted_at.pop_front();
        }
        if self.greeted_at.len() >= self.cap {
            return false;
        }
        self.greeted_at.push_back(now);
        true
    }
}

/// What became of the greeting announce for an upstream change, as its idle line tells.
#[derive(Debug)]
pub(super) enum ReconnectGreeting {
    Announced,
    Failed(anyhow::Error),
    /// The budget for this kind of change is used up; nothing was sent.
    PastCap,
    /// The node is configured not to announce; nothing was sent.
    NodeDoesNotAnnounce,
}

/// The watcher's own copy of the attached `local` rnsd. A transport attaches at most one
/// shared instance, so the watcher holds at most one of these.
struct LocalWatch {
    index: usize,
    label: String,
    endpoint: LocalEndpoint,
    events: mpsc::Receiver<SharedInstanceEvent>,
    /// The dial failure last logged for the row, so a client redialing into the same
    /// failure logs it once; cleared on `Connected`.
    logged_dial_failure: Option<String>,
    /// Whether the row's loss was told, so a drop before the first connect, which tells
    /// nothing, is not followed by a line saying the rnsd is back.
    lost_told: bool,
}

impl LocalWatch {
    /// `None` once the start receiver has been taken.
    fn of(watched: &WatchedInterface) -> Option<Self> {
        let WatchedInterface::Local {
            index,
            label,
            endpoint,
            events,
        } = watched;
        // The start receiver is taken one-shot, the way `watch_interfaces` takes the
        // interface events: the first watcher is its only reader.
        let events = events.lock().take()?;
        Some(Self {
            index: *index,
            label: label.clone(),
            endpoint: endpoint.clone(),
            events,
            logged_dial_failure: None,
            lost_told: false,
        })
    }
}

/// Follows the local rnsd for the node's lifetime. Its shared-instance client's state
/// events drive its row, see `follow_local_event`. That client re-announces and redials
/// by itself, so no announce is sent for it; losing it and having it back are each told
/// once, and its redials are not told at all. The transport's interface events feed the
/// route book: an interface that connects marks the paths over it. The watcher holds no
/// peer-controlled state: the rnsd from the node's own config and one dial failure for
/// it. Ends when the node or its slot is gone.
///
/// Every `UPSTREAM_POLL` the watcher also reads the local rnsd's TCP interfaces and this
/// host's addresses (`UpstreamPoll`): an rnsd upstream that came back online, or a change
/// of the host's addresses, leaves everyone who knew this session unable to reach it.
/// What it sees is settled into one transition (`TransitionSettle`, reading every
/// `SETTLE_READ` until `GREETING_DEBOUNCE` passes with nothing new), which is greeted
/// once: an upstream reconnect through `greet`, every one sharing one budget of
/// `RECONNECT_GREETINGS_PER_HOUR`, and a change of the host's addresses outside it
/// (`greet_upstream_change`). Each sighting marks the paths over what changed and
/// asks for no route itself: which route a destination takes is rnsd's choice. Each
/// transition is recorded on the node (`interface_transitions`).
pub(super) async fn watch_interfaces(
    slot: Weak<MeshSlot>,
    runtime: Weak<MeshRuntime>,
    cancel: CancellationToken,
) {
    let Some((mut local, events)) = runtime.upgrade().map(|runtime| {
        (
            runtime.watched_interfaces().iter().find_map(LocalWatch::of),
            runtime.interface_events.lock().take(),
        )
    }) else {
        return;
    };
    let Some(mut events) = events else {
        return;
    };
    let mut upstream = UpstreamPoll::new(host_addresses());
    let mut upstream_greetings = GreetingBudget::default();
    let mut move_greetings = GreetingBudget::moves();
    // A node attached to an rnsd holds a network change back a poll, so one move greets
    // once (`MoveGreeting`).
    let defers_moves = runtime
        .upgrade()
        .is_some_and(|runtime| runtime.rnsd_reader().is_some());
    let mut move_greeting = MoveGreeting::default();
    let mut settle = TransitionSettle::default();
    loop {
        tokio::select! {
            () = cancel.cancelled() => return,
            () = upstream.tick_for(settle.is_open()) => {
                let (Some(slot), Some(runtime)) = (slot.upgrade(), runtime.upgrade()) else {
                    return;
                };
                let change = tokio::select! {
                    () = cancel.cancelled() => return,
                    change = upstream.read(
                        runtime.rnsd_reader(),
                        host_addresses,
                        runtime.interface_transitions(),
                    ) => change,
                };
                // The paths over what changed are marked at each sighting, whether or not
                // the greeting waits for the transition to settle.
                let step = settle.observe(&change, tokio::time::Instant::now());
                if step.opens {
                    debug!("Mesh saw a network transition begin: {change:?}");
                }
                if !change.is_empty() {
                    runtime.after_upstream_change(&change);
                }
                // While a transition settles nothing is greeted; once it has, it is one
                // greeting, which a network change held back a poll may still join.
                if settle.is_open() {
                    continue;
                }
                let settled = step
                    .settled
                    .map(|(_, settled)| settled)
                    .unwrap_or_default();
                let change = move_greeting.decide(settled, defers_moves);
                if change.is_empty() {
                    continue;
                }
                tokio::select! {
                    () = cancel.cancelled() => return,
                    () = greet_upstream_change(&runtime, &slot, &mut upstream_greetings, &mut move_greetings, &change) => {}
                }
            }
            received = next_interface_event(&mut events) => match received {
                Ok(event) => {
                    if let Some(runtime) = runtime.upgrade()
                        && runtime
                            .route_book()
                            .note_interface_event(event.iface(), event.kind())
                    {
                        runtime.after_interface_back(event.iface());
                    }
                }
                Err(missed) => {
                    // The route book missed the same events: until each interface reports
                    // again, a path over it cannot be told sound.
                    if let Some(runtime) = runtime.upgrade() {
                        runtime.route_book().note_lag();
                    }
                    warn!(
                        "Mesh interface watcher fell behind and missed {missed} interface event(s)"
                    );
                }
            },
            // The `local` row reads its client's own state stream, not the interface
            // events: the shared-instance client exposes no state to re-read, so an event
            // lost to a broadcast `Lagged` could not be caught up. This stream drops when
            // full too, which `LOCAL_EVENT_CAPACITY` is sized to keep out of reach.
            event = next_shared_instance_event(&mut local) => {
                let (Some(slot), Some(runtime)) = (slot.upgrade(), runtime.upgrade()) else {
                    return;
                };
                if let Some(line) = follow_local_event(&runtime, &mut local, event) {
                    slot.push_idle(IdleNotify::local(Source::Relay, line.into()));
                }
            }
        }
    }
}

/// Greets after a transition that leaves this session unreachable until it announces:
/// one announce through `announce_on_connect`, skipping the floor and leaving its
/// reference and the heartbeat clock alone, while `budget` has a greeting left this hour.
/// A node that does not announce sends nothing and takes nothing from the budget.
pub(super) async fn greet(
    runtime: &MeshRuntime,
    budget: &mut GreetingBudget,
    now: Instant,
) -> ReconnectGreeting {
    if !runtime.announce {
        return ReconnectGreeting::NodeDoesNotAnnounce;
    }
    if !budget.take(now) {
        return ReconnectGreeting::PastCap;
    }
    match runtime.announce_on_connect().await {
        Ok(()) => ReconnectGreeting::Announced,
        Err(err) => ReconnectGreeting::Failed(err),
    }
}

/// Greets once for one settled transition's `change`, however many interfaces it holds,
/// and tells the user on one idle line; a node that does not announce sends and tells
/// nothing. An upstream reconnect takes from `reconnects`; a change of this host's
/// addresses is a move and takes from `moves` instead, so relay flaps never use up the
/// greeting a roam needs.
pub(super) async fn greet_upstream_change(
    runtime: &MeshRuntime,
    slot: &MeshSlot,
    reconnects: &mut GreetingBudget,
    moves: &mut GreetingBudget,
    change: &UpstreamChange,
) {
    let budget = if change.network_changed.is_empty() {
        reconnects
    } else {
        moves
    };
    let greeting = greet(runtime, budget, Instant::now()).await;
    let Some(line) = upstream_line(change, &greeting) else {
        debug!("Mesh saw {change:?}; this session does not announce, so nothing was sent");
        return;
    };
    match &greeting {
        ReconnectGreeting::Failed(err) => {
            warn!("Mesh {line} Cause: {}", redact_hashes(&format!("{err:#}")))
        }
        _ => info!("Mesh {line}"),
    }
    slot.push_idle(IdleNotify::local(Source::Relay, line.into()));
}

/// The idle line for an upstream reconnect of the local rnsd or a change of this host's
/// network, worded as `reconnect_line` is; a network change names itself when both came
/// in one poll. `None` for a node that does not announce: nothing changed for its user.
pub(super) fn upstream_line(
    change: &UpstreamChange,
    greeting: &ReconnectGreeting,
) -> Option<String> {
    let (subject, cap) = if change.network_changed.is_empty() {
        (
            format!(
                "{}{UPSTREAM_RECONNECTED_TAIL}",
                change.reconnected.join(" and ")
            ),
            RECONNECT_GREETINGS_PER_HOUR,
        )
    } else {
        (
            UPSTREAM_NETWORK_CHANGED.to_string(),
            MOVE_GREETINGS_PER_HOUR,
        )
    };
    Some(match greeting {
        ReconnectGreeting::Announced => format!("{subject}{UPSTREAM_ANNOUNCED_TAIL}"),
        ReconnectGreeting::PastCap => {
            format!("{subject}{UPSTREAM_PAST_CAP_LEAD}{cap}{UPSTREAM_PAST_CAP_TAIL}")
        }
        ReconnectGreeting::Failed(_) => format!("{subject}{UPSTREAM_FAILED_TAIL}"),
        ReconnectGreeting::NodeDoesNotAnnounce => return None,
    })
}

/// What `upstream_line` names the change by, and appends to that name per greeting.
pub(crate) const UPSTREAM_RECONNECTED_TAIL: &str = " reconnected upstream";
pub(crate) const UPSTREAM_NETWORK_CHANGED: &str = "This host's network changed";
pub(crate) const UPSTREAM_ANNOUNCED_TAIL: &str =
    "; announced so other sessions can find this one again";
pub(crate) const UPSTREAM_PAST_CAP_LEAD: &str = "; this session already sent its ";
pub(crate) const UPSTREAM_PAST_CAP_TAIL: &str = " greetings for this hour, so it waits for its next heartbeat, within about an hour, to announce; .mesh off then .mesh on announces now";
pub(crate) const UPSTREAM_FAILED_TAIL: &str =
    ", but announcing failed; the next heartbeat will announce this session (details in the log).";

/// What the local rnsd's latest reading says for the silent-LAN note: whether a relay is
/// online and whether it has a LAN. `None`, no read having reached rnsd, reads as no relay
/// and a LAN, so an empty answer gets the hint rather than nothing.
pub(super) fn rnsd_note_inputs(reading: Option<RnsdReading>) -> (bool, bool) {
    reading.map_or((false, true), |reading| {
        (reading.relay_online, reading.lan.is_some())
    })
}

/// `LAN_SILENT_NOTE`, for an empty result the user asked for, when the node knows no peer
/// and sits on no relay, and the local rnsd runs an AutoInterface that could have found one.
pub(super) fn lan_silent_note(
    knows_peers: bool,
    relay_online: bool,
    has_lan: bool,
) -> Option<&'static str> {
    (!knows_peers && !relay_online && has_lan).then_some(LAN_SILENT_NOTE)
}

/// Whether the peer table holds a row heard within `PEER_TTL` of `now`, from `last_seen`
/// of every row, the ones loaded from disk included.
pub(super) fn knows_peers(
    last_seen: impl IntoIterator<Item = SystemTime>,
    now: SystemTime,
) -> bool {
    last_seen
        .into_iter()
        .any(|seen| now.duration_since(seen).map_or(true, |age| age <= PEER_TTL))
}

/// Folds one state event of the attached `local` rnsd's client into its row. `Connected`
/// is the row's `connected`, logged at info when it moved the row (a client that
/// connected during start had its `Connected` read there). A drop is `lost, retrying`
/// with the sentence for the client's reason; a plain `Disconnected`, which the attach
/// does not ask for, reads as an orderly close. `Connecting` leaves the row alone: the
/// client sends it right after every drop, before a redial has landed, and the drop stays
/// the row's until a stream is back. A `DialFailed` puts its sentence on a row that is
/// still `connecting` and leaves a lost or connected row alone; it is logged at debug
/// only when its sentence differs from the last one logged since the last `Connected`,
/// as the client redials every `LOCAL_RECONNECT_WAIT`. Returns the idle line for a row
/// that went from connected to lost or from lost back to connected, see
/// `local_rnsd_line`; nothing is announced, as the client re-announces over a restored
/// socket itself. `None` is the end of the stream, which the detach at stop brings, and
/// the receiver is let go.
fn follow_local_event(
    runtime: &MeshRuntime,
    local: &mut Option<LocalWatch>,
    event: Option<SharedInstanceEvent>,
) -> Option<String> {
    let watch = local.as_mut()?;
    let Some(event) = event else {
        debug!(
            "Mesh interface {} stopped reporting; its client is detached",
            watch.label
        );
        *local = None;
        return None;
    };
    let LocalWatch {
        index,
        label,
        endpoint,
        logged_dial_failure,
        lost_told,
        ..
    } = watch;
    let index = *index;
    let row = || {
        runtime
            .interface_states
            .read()
            .get(index)
            .map(|status| status.state.clone())
    };
    let before = row();
    let lose = |reason: String| {
        let state = InterfaceState::Disconnected { reason };
        if runtime.mark_interface_state(index, state).is_some() {
            warn!("Mesh interface {label} lost rnsd; the transport is redialing it");
        }
    };
    match event {
        SharedInstanceEvent::Connected => {
            *logged_dial_failure = None;
            if runtime.mark_interface_connected(index).is_some() {
                info!("Mesh interface {label} connected");
            } else {
                debug!("Mesh interface {label} reported its connection to rnsd");
            }
        }
        SharedInstanceEvent::DisconnectedWithReason { reason } => {
            lose(disconnect_sentence(reason));
        }
        // The attach opts in to reasoned drops, so a plain one names no cause.
        SharedInstanceEvent::Disconnected => lose(CONNECTION_ENDED.to_string()),
        SharedInstanceEvent::Connecting => {}
        SharedInstanceEvent::DialFailed { reason } => {
            let failure = DialFailure::of(reason, endpoint);
            let sentence = failure.reason.clone();
            let connecting = matches!(
                runtime
                    .interface_states
                    .read()
                    .get(index)
                    .map(|status| &status.state),
                Some(InterfaceState::Connecting { .. })
            );
            if connecting {
                runtime.mark_interface_state(
                    index,
                    InterfaceState::Connecting {
                        dial_failure: Some(failure),
                    },
                );
            }
            if logged_dial_failure.as_deref() != Some(sentence.as_str()) {
                debug!("Mesh interface {label} could not dial rnsd: {sentence}");
                *logged_dial_failure = Some(sentence);
            }
        }
        // Guard for future variants.
        other => debug!("Mesh interface {label} reported {other:?}"),
    }
    local_rnsd_line(endpoint, &before?, &row()?, lost_told)
}

/// The idle line for the `local` rnsd's row moving from `before` to `after`: one when a
/// connected row was lost and one when a lost row is back after that loss was told
/// (`lost_told`), none for the first connect or anything the redials do to a row that
/// is still lost or connecting.
fn local_rnsd_line(
    endpoint: &LocalEndpoint,
    before: &InterfaceState,
    after: &InterfaceState,
    lost_told: &mut bool,
) -> Option<String> {
    match (before, after) {
        (InterfaceState::Connected, InterfaceState::Disconnected { .. }) => {
            *lost_told = true;
            Some(format!(
                "Lost the local rnsd ({endpoint}); redialing every {} s. Other sessions read \"no route\" until it is back.",
                LOCAL_RECONNECT_WAIT.as_secs()
            ))
        }
        (InterfaceState::Disconnected { .. }, InterfaceState::Connected)
            if std::mem::take(lost_told) =>
        {
            Some(format!(
                "Back on the local rnsd ({endpoint}); this session announced again, and routes return as other sessions announce or when you address one."
            ))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::mesh::test_support::started_runtime;

    /// A `local` client's events fold into the row with the renderers' sentences: a
    /// `DialFailed` puts its reason on a `connecting` row and leaves a connected or lost
    /// row alone, a drop is `lost, retrying` with its reason's sentence and a plain
    /// `Disconnected` reads as a connection that ended, never as rnsd closing it,
    /// `Connecting` never moves a lost row, and the end of the stream lets the client go.
    /// No watcher runs, since the slot is never installed, so the started node's one row
    /// stands in for the `local` one.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_local_clients_reasoned_events_fold_like_their_plain_counterparts() {
        let started = started_runtime("node-local-reasoned-events").await;
        let runtime = &started.runtime;
        let (_sender, events) = mpsc::channel(1);
        let mut local = Some(LocalWatch {
            index: 0,
            label: "local rnsd at 127.0.0.1:37428".to_string(),
            endpoint: LocalEndpoint::Tcp("127.0.0.1:37428".parse().unwrap()),
            events,
            logged_dial_failure: None,
            lost_told: false,
        });
        let row = |runtime: &MeshRuntime| runtime.interface_states()[0].state.clone();
        let refused = || {
            Some(SharedInstanceEvent::DialFailed {
                reason: DialFailureKind::Refused,
            })
        };
        let lost = |reason: &str| InterfaceState::Disconnected {
            reason: reason.to_string(),
        };
        runtime.mark_interface_state(0, InterfaceState::Connecting { dial_failure: None });

        follow_local_event(runtime, &mut local, refused());
        assert_eq!(
            row(runtime),
            InterfaceState::Connecting {
                dial_failure: Some(DialFailure {
                    reason: "nothing is listening at 127.0.0.1:37428".to_string(),
                    advice: DialAdvice::StartRnsd,
                }),
            }
        );

        follow_local_event(
            runtime,
            &mut local,
            Some(SharedInstanceEvent::DialFailed {
                reason: DialFailureKind::Timeout,
            }),
        );
        assert_eq!(
            row(runtime),
            InterfaceState::Connecting {
                dial_failure: Some(DialFailure {
                    reason: "rnsd did not answer".to_string(),
                    advice: DialAdvice::Redialing,
                }),
            },
            "a later dial failure of another kind replaces the reason and its advice"
        );

        follow_local_event(runtime, &mut local, Some(SharedInstanceEvent::Connected));
        assert_eq!(row(runtime), InterfaceState::Connected);

        follow_local_event(runtime, &mut local, refused());
        assert_eq!(row(runtime), InterfaceState::Connected);

        follow_local_event(
            runtime,
            &mut local,
            Some(SharedInstanceEvent::DisconnectedWithReason {
                reason: DisconnectReason::Reset,
            }),
        );
        assert_eq!(row(runtime), lost("the connection was reset"));

        follow_local_event(runtime, &mut local, Some(SharedInstanceEvent::Connecting));
        assert_eq!(row(runtime), lost("the connection was reset"));
        follow_local_event(runtime, &mut local, refused());
        assert_eq!(row(runtime), lost("the connection was reset"));

        follow_local_event(runtime, &mut local, Some(SharedInstanceEvent::Connected));
        follow_local_event(runtime, &mut local, Some(SharedInstanceEvent::Disconnected));
        assert_eq!(row(runtime), lost("the connection ended"));

        follow_local_event(runtime, &mut local, Some(SharedInstanceEvent::Connected));
        follow_local_event(
            runtime,
            &mut local,
            Some(SharedInstanceEvent::DisconnectedWithReason {
                reason: DisconnectReason::PeerClosed,
            }),
        );
        assert_eq!(row(runtime), lost("rnsd closed the socket"));

        follow_local_event(runtime, &mut local, None);
        assert!(local.is_none());

        runtime.shutdown().await.unwrap();
        started.relay_handle.abort();
    }

    /// Losing the `local` rnsd and having it back are told once each, in order; the first
    /// connect, the redial attempt and its dial failures in between tell nothing, and so
    /// does a drop while the row was still connecting and the connect after it.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_local_rnsd_lost_and_back_is_told_once_per_transition() {
        let started = started_runtime("node-local-lost-and-back").await;
        let runtime = &started.runtime;
        let (_sender, events) = mpsc::channel(1);
        let mut local = Some(LocalWatch {
            index: 0,
            label: "local rnsd at @rns/default".to_string(),
            endpoint: LocalEndpoint::Abstract("@rns/default".to_string()),
            events,
            logged_dial_failure: None,
            lost_told: false,
        });
        runtime.mark_interface_state(0, InterfaceState::Connecting { dial_failure: None });
        let refused = || SharedInstanceEvent::DialFailed {
            reason: DialFailureKind::Refused,
        };
        let sequence = [
            SharedInstanceEvent::DisconnectedWithReason {
                reason: DisconnectReason::Reset,
            },
            SharedInstanceEvent::Connected,
            SharedInstanceEvent::DisconnectedWithReason {
                reason: DisconnectReason::Reset,
            },
            SharedInstanceEvent::Connecting,
            refused(),
            refused(),
            refused(),
            SharedInstanceEvent::Connected,
        ];

        let lines: Vec<(usize, String)> = sequence
            .into_iter()
            .enumerate()
            .filter_map(|(at, event)| {
                follow_local_event(runtime, &mut local, Some(event)).map(|line| (at, line))
            })
            .collect();

        assert_eq!(
            lines,
            vec![
                (
                    2,
                    "Lost the local rnsd (@rns/default); redialing every 2 s. Other sessions read \"no route\" until it is back.".to_string()
                ),
                (
                    7,
                    "Back on the local rnsd (@rns/default); this session announced again, and routes return as other sessions announce or when you address one.".to_string()
                ),
            ]
        );

        runtime.shutdown().await.unwrap();
        started.relay_handle.abort();
    }

    #[test]
    fn the_local_rnsd_line_is_only_for_a_row_lost_or_back() {
        let endpoint = LocalEndpoint::Tcp("127.0.0.1:37428".parse().unwrap());
        let lost = InterfaceState::Disconnected {
            reason: "the connection was reset".to_string(),
        };
        let connecting = InterfaceState::Connecting { dial_failure: None };
        let connected = InterfaceState::Connected;
        let mut told = false;
        assert_eq!(
            local_rnsd_line(&endpoint, &lost, &connected, &mut told),
            None
        );
        assert!(local_rnsd_line(&endpoint, &connected, &lost, &mut told).is_some());
        assert!(told);
        assert_eq!(local_rnsd_line(&endpoint, &lost, &lost, &mut told), None);
        assert_eq!(
            local_rnsd_line(&endpoint, &lost, &connecting, &mut told),
            None
        );
        assert!(local_rnsd_line(&endpoint, &lost, &connected, &mut told).is_some());
        assert!(!told);
        assert_eq!(
            local_rnsd_line(&endpoint, &lost, &connected, &mut told),
            None
        );
        assert_eq!(
            local_rnsd_line(&endpoint, &connecting, &connected, &mut told),
            None
        );
        assert_eq!(
            local_rnsd_line(&endpoint, &connected, &connected, &mut told),
            None
        );
    }
}
