use super::*;

/// Depth of the channel a `local` rnsd's shared-instance client reports its connection
/// state on; the client drops an event when it is full. A client failing its dial sends
/// one event every `LOCAL_RECONNECT_WAIT`, so 64 slots outlast the start's later joins and
/// the watcher's announce waits by minutes before a `Connected` could be dropped.
const LOCAL_EVENT_CAPACITY: usize = 64;

fn local_label(endpoint: &LocalEndpoint) -> String {
    format!("mesh service at {endpoint}")
}

/// Where the node dials rnsd's shared instance. rnsd binds it to an abstract socket on
/// Linux and Android, which no other OS has, and to loopback TCP everywhere else; a
/// configured port always means loopback TCP. The node label prints it through `Display`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LocalEndpoint {
    Tcp(SocketAddr),
    /// The socket's config spelling, `@rns/<instance>`.
    Abstract(String),
}

impl LocalEndpoint {
    pub(crate) fn of(port: Option<u16>, instance: Option<&str>) -> Self {
        Self::on_platform(
            cfg!(any(target_os = "linux", target_os = "android")),
            port,
            instance,
        )
    }

    fn on_platform(abstract_sockets: bool, port: Option<u16>, instance: Option<&str>) -> Self {
        match port {
            Some(port) => Self::Tcp(SocketAddr::from((Ipv4Addr::LOCALHOST, port))),
            None if abstract_sockets => Self::Abstract(format!(
                "@rns/{}",
                instance.unwrap_or(DEFAULT_LOCAL_RNSD_INSTANCE)
            )),
            None => Self::Tcp(SocketAddr::from((
                Ipv4Addr::LOCALHOST,
                DEFAULT_LOCAL_RNSD_PORT,
            ))),
        }
    }
}

impl fmt::Display for LocalEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Tcp(addr) => write!(f, "{addr}"),
            Self::Abstract(name) => f.write_str(name),
        }
    }
}

/// What the local rnsd's client is doing.
/// `Connecting` is an rnsd not connected yet: with the client's last dial failure,
/// without one while no dial has failed;
/// `Disconnected` one that dropped the socket after the node attached, which the
/// transport is redialing. An attached rnsd's row follows the shared-instance client's
/// state events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InterfaceState {
    Connected,
    Connecting { dial_failure: Option<DialFailure> },
    Disconnected { reason: String },
}

/// What a `local` rnsd's failed dial leaves to the user. `StartRnsd`: nothing answered
/// at the endpoint, so no rnsd runs there. `Redialing`: the dial failed another way
/// (no answer in time, an I/O error) and the client's next redial may get past it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DialAdvice {
    StartRnsd,
    Redialing,
}

/// A `local` rnsd client's last failed dial: the row's sentence for it and the advice
/// its kind carries, both read off the transport's typed `DialFailureKind`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DialFailure {
    pub reason: String,
    pub advice: DialAdvice,
}

impl DialFailure {
    pub(super) fn of(kind: DialFailureKind, endpoint: &LocalEndpoint) -> Self {
        let advice = match kind {
            DialFailureKind::Refused | DialFailureKind::NotFound => DialAdvice::StartRnsd,
            _ => DialAdvice::Redialing,
        };
        Self {
            reason: dial_failure_sentence(kind, endpoint),
            advice,
        }
    }
}

/// The state words `.mesh status` and the `.mesh config show` `rnsd` row both print.
impl fmt::Display for InterfaceState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Connected => f.write_str("connected"),
            Self::Connecting { dial_failure: None } => f.write_str("connecting"),
            Self::Connecting {
                dial_failure:
                    Some(DialFailure {
                        reason,
                        advice: DialAdvice::StartRnsd,
                    }),
            } => write!(f, "not running, retrying: {reason}"),
            Self::Connecting {
                dial_failure:
                    Some(DialFailure {
                        reason,
                        advice: DialAdvice::Redialing,
                    }),
            } => write!(f, "connecting, retrying: {reason}"),
            Self::Disconnected { reason } => write!(f, "lost, retrying: {reason}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InterfaceStatus {
    pub label: String,
    pub endpoint: String,
    pub state: InterfaceState,
}

pub(super) enum JoinedInterface {
    /// The shared-instance client; the transport holds it and stops it with the rest.
    Local { label: String },
}

pub(super) enum Joined {
    /// The rnsd the transport attached to, whose client reported its first `Connected`
    /// within the start wait; `events` is where that client reports its connection state
    /// from here on.
    Attached {
        label: String,
        events: mpsc::Receiver<SharedInstanceEvent>,
    },
    /// The transport could not attach to the rnsd, or its client did not connect within
    /// the start wait; the start is refused with `message`.
    NotReached { message: String },
}

/// The local rnsd the watcher follows for the node's lifetime, whose shared-instance
/// client reports its connection state.
pub(crate) enum WatchedInterface {
    Local {
        /// Position in `interface_states`.
        index: usize,
        label: String,
        endpoint: LocalEndpoint,
        /// The state events of a shared-instance client attached when `start` returned;
        /// `None` once the watcher has taken them.
        events: parking_lot::Mutex<Option<mpsc::Receiver<SharedInstanceEvent>>>,
    },
}

/// Attaches the transport to rnsd's shared instance at `endpoint` as a shared-instance
/// client and waits up to `connect_timeout` for that client's first `Connected`. The
/// attach returns once the client task is spawned, not once it has a stream, so the
/// client's own event is what decides `Connected` at start. From there the client's
/// state events drive the row, and the transport owns redialing and re-announcing. The
/// first dial failure ends the wait: the start is refused on it, as quickly as the
/// failed dial, rather than after the whole `connect_timeout`.
pub(super) async fn join_local(
    transport: &Transport,
    endpoint: &LocalEndpoint,
    connect_timeout: Duration,
) -> Joined {
    let not_reached = |reason: &str| Joined::NotReached {
        message: format!(
            "{LOCAL_JOIN_FAILURE_LEAD}{endpoint}{LOCAL_JOIN_FAILURE_REASON}{reason}{LOCAL_JOIN_FAILURE_TAIL}"
        ),
    };
    let mut events = match attach_local(transport, endpoint).await {
        Ok(events) => events,
        Err(reason) => return not_reached(&reason),
    };
    let deadline = tokio::time::Instant::now() + connect_timeout;
    match await_local_start(&mut events, deadline, endpoint).await {
        LocalStart::Connected => Joined::Attached {
            label: local_label(endpoint),
            events,
        },
        LocalStart::NotConnected {
            dial_failure: Some(failure),
        } => not_reached(&failure.reason),
        LocalStart::NotConnected { dial_failure: None } => not_reached(&format!(
            "the client did not connect within {connect_timeout:?}"
        )),
        LocalStart::StoppedReporting => {
            not_reached("the connection to the mesh service stopped reporting")
        }
    }
}

/// The text `join_local` puts around the endpoint and the reason rnsd did not answer.
pub(crate) const LOCAL_JOIN_FAILURE_LEAD: &str = "The mesh service at ";
pub(crate) const LOCAL_JOIN_FAILURE_REASON: &str = " is not reachable: ";
pub(crate) const LOCAL_JOIN_FAILURE_TAIL: &str = ". This session cannot join the mesh until the mesh service answers there; start the mesh service (`rnsd`) or fix `mesh.rnsd`.";

/// How a `local` client's start wait ended.
#[derive(Debug, PartialEq, Eq)]
enum LocalStart {
    Connected,
    /// The wait ran out, or the first dial failed; `dial_failure` is that dial, `None`
    /// when none had.
    NotConnected {
        dial_failure: Option<DialFailure>,
    },
    /// The client's state stream ended before it connected.
    StoppedReporting,
}

/// Reads a `local` client's state events until its first `Connected`, its first dial
/// failure or `deadline`.
async fn await_local_start(
    events: &mut mpsc::Receiver<SharedInstanceEvent>,
    deadline: tokio::time::Instant,
    endpoint: &LocalEndpoint,
) -> LocalStart {
    loop {
        match timeout_at(deadline, events.recv()).await {
            Ok(Some(SharedInstanceEvent::Connected)) => return LocalStart::Connected,
            Ok(Some(SharedInstanceEvent::DialFailed { reason })) => {
                return LocalStart::NotConnected {
                    dial_failure: Some(DialFailure::of(reason, endpoint)),
                };
            }
            Ok(Some(_)) => {}
            Ok(None) => return LocalStart::StoppedReporting,
            Err(_) => return LocalStart::NotConnected { dial_failure: None },
        }
    }
}

/// Attaches the transport to rnsd's shared instance at `endpoint` and returns the stream
/// its client reports `SharedInstanceEvent`s on, the first `Connecting` already queued.
async fn attach_local(
    transport: &Transport,
    endpoint: &LocalEndpoint,
) -> Result<mpsc::Receiver<SharedInstanceEvent>, String> {
    let shared = match endpoint {
        LocalEndpoint::Tcp(addr) => SharedInstanceEndpoint::Tcp(*addr),
        #[cfg(unix)]
        LocalEndpoint::Abstract(value) => {
            SharedInstanceEndpoint::Unix(LocalUnixEndpoint::from_config_value(value))
        }
        #[cfg(not(unix))]
        LocalEndpoint::Abstract(value) => {
            return Err(format!(
                "{value} is an abstract socket, which only Linux and Android have"
            ));
        }
    };
    let (events, receiver) = mpsc::channel(LOCAL_EVENT_CAPACITY);
    let options = SharedInstanceOptions::default()
        .with_reconnect_wait(LOCAL_RECONNECT_WAIT)
        .with_disconnect_reasons(true)
        .with_state_events(events);
    transport
        .attach_shared_instance(shared, options)
        .await
        .map(|_| receiver)
        .map_err(|err| redact_hashes(&format!("connecting to the mesh service failed: {err}")))
}

/// The row's reason for a `local` rnsd whose established stream ended with `reason`.
pub(super) fn disconnect_sentence(reason: DisconnectReason) -> String {
    match reason {
        DisconnectReason::PeerClosed => "the mesh service closed the connection".to_string(),
        DisconnectReason::Reset => "the connection was reset".to_string(),
        DisconnectReason::Timeout => "the connection timed out".to_string(),
        DisconnectReason::Io(kind) => kind.to_string(),
        _ => CONNECTION_ENDED.to_string(),
    }
}

/// The row's reason for a `local` rnsd whose stream ended for a reason the client did
/// not name: a kind this build does not know, or a plain `Disconnected`. It claims no
/// cause, as nothing says rnsd was the side that closed.
pub(super) const CONNECTION_ENDED: &str = "the connection ended";

/// The row's reason for a `local` rnsd whose last dial to `endpoint` failed with `kind`.
pub(super) fn dial_failure_sentence(kind: DialFailureKind, endpoint: &LocalEndpoint) -> String {
    match kind {
        DialFailureKind::Refused => format!("nothing is listening at {endpoint}"),
        DialFailureKind::NotFound => format!("no mesh service socket at {endpoint}"),
        DialFailureKind::Timeout => "the mesh service did not answer".to_string(),
        DialFailureKind::Io(kind) => kind.to_string(),
        _ => "the dial failed".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rns_transport::rand_core::OsRng;

    #[test]
    fn interface_state_display_names_each_state() {
        assert_eq!(InterfaceState::Connected.to_string(), "connected");
        assert_eq!(
            InterfaceState::Connecting { dial_failure: None }.to_string(),
            "connecting"
        );
        for (advice, words) in [
            (DialAdvice::StartRnsd, "not running, retrying: x"),
            (DialAdvice::Redialing, "connecting, retrying: x"),
        ] {
            assert_eq!(
                InterfaceState::Connecting {
                    dial_failure: Some(DialFailure {
                        reason: "x".to_string(),
                        advice,
                    }),
                }
                .to_string(),
                words
            );
        }
        assert_eq!(
            InterfaceState::Disconnected {
                reason: "x".to_string(),
            }
            .to_string(),
            "lost, retrying: x"
        );
    }

    #[test]
    fn local_endpoints_print_the_socket_they_dial() {
        assert_eq!(
            LocalEndpoint::on_platform(true, None, None).to_string(),
            "@rns/default"
        );
        assert_eq!(
            LocalEndpoint::on_platform(true, None, Some("lab")).to_string(),
            "@rns/lab"
        );
        assert_eq!(
            LocalEndpoint::on_platform(false, None, None).to_string(),
            "127.0.0.1:37428"
        );
        assert_eq!(
            LocalEndpoint::on_platform(false, Some(37429), Some("lab")).to_string(),
            "127.0.0.1:37429"
        );
    }

    #[test]
    fn a_configured_rnsd_port_dials_loopback_tcp_even_where_abstract_sockets_exist() {
        assert_eq!(
            LocalEndpoint::on_platform(true, Some(4242), None),
            LocalEndpoint::Tcp(SocketAddr::from((Ipv4Addr::LOCALHOST, 4242)))
        );
    }

    #[test]
    fn a_config_without_an_rnsd_block_dials_the_standard_shared_instance() {
        assert_eq!(
            LocalEndpoint::on_platform(true, None, None).to_string(),
            "@rns/default"
        );
        assert_eq!(
            LocalEndpoint::on_platform(false, None, None).to_string(),
            "127.0.0.1:37428"
        );
        let expected = if cfg!(any(target_os = "linux", target_os = "android")) {
            "@rns/default"
        } else {
            "127.0.0.1:37428"
        };
        assert_eq!(LocalEndpoint::of(None, None).to_string(), expected);
    }

    #[test]
    fn disconnect_sentence_names_each_reason() {
        assert_eq!(
            disconnect_sentence(DisconnectReason::PeerClosed),
            "the mesh service closed the connection"
        );
        assert_eq!(
            disconnect_sentence(DisconnectReason::Reset),
            "the connection was reset"
        );
        assert_eq!(
            disconnect_sentence(DisconnectReason::Timeout),
            "the connection timed out"
        );
        assert_eq!(
            disconnect_sentence(DisconnectReason::Io(std::io::ErrorKind::BrokenPipe)),
            "broken pipe"
        );
    }

    #[test]
    fn dial_failure_sentence_names_each_kind() {
        let endpoint = LocalEndpoint::Tcp("127.0.0.1:37428".parse().unwrap());
        assert_eq!(
            dial_failure_sentence(DialFailureKind::Refused, &endpoint),
            "nothing is listening at 127.0.0.1:37428"
        );
        assert_eq!(
            dial_failure_sentence(
                DialFailureKind::NotFound,
                &LocalEndpoint::Abstract("@rns/default".to_string())
            ),
            "no mesh service socket at @rns/default"
        );
        assert_eq!(
            dial_failure_sentence(DialFailureKind::Timeout, &endpoint),
            "the mesh service did not answer"
        );
        assert_eq!(
            dial_failure_sentence(
                DialFailureKind::Io(std::io::ErrorKind::PermissionDenied),
                &endpoint
            ),
            "permission denied"
        );
    }

    /// The advice follows the dial failure's typed kind, never its sentence: a refusal or
    /// a missing socket means no rnsd runs at the endpoint, a timeout or an I/O error is
    /// left to the client's redials.
    #[test]
    fn a_dial_failures_advice_follows_its_kind() {
        let endpoint = LocalEndpoint::Tcp("127.0.0.1:37428".parse().unwrap());
        for (kind, advice) in [
            (DialFailureKind::Refused, DialAdvice::StartRnsd),
            (DialFailureKind::NotFound, DialAdvice::StartRnsd),
            (DialFailureKind::Timeout, DialAdvice::Redialing),
            (
                DialFailureKind::Io(std::io::ErrorKind::PermissionDenied),
                DialAdvice::Redialing,
            ),
        ] {
            let failure = DialFailure::of(kind, &endpoint);
            assert_eq!(failure.advice, advice, "{kind:?}");
            assert_eq!(
                failure.reason,
                dial_failure_sentence(kind, &endpoint),
                "{kind:?}"
            );
        }
    }

    fn start_wait_endpoint() -> LocalEndpoint {
        LocalEndpoint::Tcp("127.0.0.1:37428".parse().unwrap())
    }

    #[tokio::test]
    async fn a_local_start_wait_with_only_connecting_runs_to_the_deadline_without_a_reason() {
        let endpoint = start_wait_endpoint();
        let (sender, mut events) = mpsc::channel(4);
        sender.send(SharedInstanceEvent::Connecting).await.unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_millis(100);

        let outcome = await_local_start(&mut events, deadline, &endpoint).await;

        assert_eq!(outcome, LocalStart::NotConnected { dial_failure: None });
        assert!(tokio::time::Instant::now() >= deadline);
        drop(sender);
    }

    #[tokio::test]
    async fn a_local_start_wait_ends_on_the_first_dial_failure() {
        let endpoint = start_wait_endpoint();
        let (sender, mut events) = mpsc::channel(4);
        sender
            .send(SharedInstanceEvent::DialFailed {
                reason: DialFailureKind::NotFound,
            })
            .await
            .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);

        let outcome = tokio::time::timeout(
            Duration::from_secs(1),
            await_local_start(&mut events, deadline, &endpoint),
        )
        .await
        .expect("the first dial failure ends the wait");

        assert_eq!(
            outcome,
            LocalStart::NotConnected {
                dial_failure: Some(DialFailure {
                    reason: "no mesh service socket at 127.0.0.1:37428".to_string(),
                    advice: DialAdvice::StartRnsd,
                }),
            }
        );
        drop(sender);
    }

    #[tokio::test]
    async fn a_local_start_wait_ends_connected_on_the_clients_connected() {
        let endpoint = start_wait_endpoint();
        let (sender, mut events) = mpsc::channel(4);
        for event in [
            SharedInstanceEvent::Connecting,
            SharedInstanceEvent::Connected,
        ] {
            sender.send(event).await.unwrap();
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);

        let outcome = await_local_start(&mut events, deadline, &endpoint).await;

        assert_eq!(outcome, LocalStart::Connected);
        drop(sender);
    }

    #[tokio::test]
    async fn a_local_start_wait_on_a_closed_stream_reads_stopped_reporting() {
        let endpoint = start_wait_endpoint();
        let (sender, mut events) = mpsc::channel(4);
        sender.send(SharedInstanceEvent::Connecting).await.unwrap();
        drop(sender);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);

        let outcome = await_local_start(&mut events, deadline, &endpoint).await;

        assert_eq!(outcome, LocalStart::StoppedReporting);
    }

    /// Attaching a second shared instance is refused by the transport, and the start is
    /// refused with the attach's reason.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_local_rnsd_the_transport_cannot_attach_is_not_reached() {
        let identity = TransportIdentity::new_from_rand(OsRng);
        let transport = Transport::new(transport_config(SCOPE_APP_NAME, &identity, false));
        let first = LocalEndpoint::Tcp(SocketAddr::from((Ipv4Addr::LOCALHOST, 1)));
        let _held = attach_local(&transport, &first).await.unwrap();
        let endpoint = LocalEndpoint::Tcp(SocketAddr::from((Ipv4Addr::LOCALHOST, 2)));

        let joined = join_local(&transport, &endpoint, Duration::from_millis(300)).await;

        let Joined::NotReached { message } = &joined else {
            panic!("a second attach must not reach");
        };
        assert!(
            message.starts_with(
                "The mesh service at 127.0.0.1:2 is not reachable: connecting to the mesh service failed: "
            ),
            "{message}"
        );
        transport.stop().await;
    }
}
