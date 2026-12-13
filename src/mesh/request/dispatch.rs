use crate::mesh::hex_lower;
use crate::mesh::protocol::{VersionRefusal, describe_version};
use crate::mesh::request::error::RefusalCode;
#[cfg(test)]
use crate::mesh::request::frame::RequestId;
use crate::mesh::request::frame::{Envelope, EnvelopeError, PathHash};
use crate::mesh::request::handler::{Admission, InboundRequest, Reply, RequestHandler};
use crate::mesh::request::short;
use crate::mesh::trust::{
    Decision, DropReason, IdentityStanding, Mark, OriginJudgement, Rule, TrustStore,
};
use crate::mesh::wire::{Dupes, MapReader};

use async_trait::async_trait;
use parking_lot::RwLock;
use rmpv::Value;
use rns_transport::destination::link::LinkId;
use rns_transport::hash::{ADDRESS_HASH_SIZE, AddressHash};
use rns_transport::identity::Identity;
use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, OnceLock};
use std::time::SystemTime;

pub(crate) const KNOCK_PATH: &str = "/knock";
pub(crate) const STATUS_PATH: &str = "/status";
pub(crate) const MESSAGE_PATH: &str = "/message";
pub(crate) const LIST_PATH: &str = "/list";
pub(crate) const FETCH_PATH: &str = "/fetch";
pub(crate) const ACCESS_PATH: &str = "/access";
/// Every path this dispatcher knows by name: `/knock` served by the dispatcher itself, the
/// rest pre-seeded without a provider until the slot registers one. The one list every
/// path check and generator reads, so none of them can drift from the routes.
pub(crate) const KNOWN_PATHS: [&str; 6] = [
    KNOCK_PATH,
    STATUS_PATH,
    MESSAGE_PATH,
    LIST_PATH,
    FETCH_PATH,
    ACCESS_PATH,
];

/// Frames above this are refused: outbound before anything touches the wire, inbound by the
/// node's destination, which is armed with it, so the library refuses an oversize request
/// at advertisement time before any of it transfers and drops an oversize packet-form one
/// before any handler runs.
pub(crate) const MAX_REQUEST_PAYLOAD_BYTES: usize = 256 * 1024;

/// The bound on a `/fetch` RESPONSE alone: the largest file a node serves plus room for the
/// frame and the reply's other keys. Every other path, and every request, keeps
/// `MAX_REQUEST_PAYLOAD_BYTES`. The requester arms the bound on each request through the
/// library's `max_response_size`, which refuses a response at its advertisement, packet or
/// Resource, before any of it transfers, or after assembly when the assembled bytes exceed
/// it.
pub(crate) const MAX_FETCH_RESPONSE_BYTES: usize =
    (crate::config::mesh_config::MAX_FETCH_FILE_BYTES as usize) + 4096;

// Every non-fetch reply is bounded by its requester at MAX_REQUEST_PAYLOAD_BYTES, so the
// responder cap only refuses a reply no requester would accept.
const _: () = assert!(MAX_REQUEST_PAYLOAD_BYTES < MAX_FETCH_RESPONSE_BYTES);

fn path_name(path_hash: PathHash) -> Option<&'static str> {
    KNOWN_PATHS
        .into_iter()
        .find(|path| PathHash::of(path) == path_hash)
}

/// One request the dispatcher has let through. `identity` is proven on the link and
/// `destination_hash` is the requester's own instance, derived from the origin it named and
/// that identity. The test recorders also see the request id and the path, so a test can
/// tell which request arrived.
pub(crate) struct AdmittedRequest {
    pub link_id: LinkId,
    pub identity: Identity,
    pub destination_hash: AddressHash,
    #[cfg(test)]
    pub request_id: RequestId,
    #[cfg(test)]
    pub path_hash: PathHash,
    pub body: Value,
    /// The bytes `body` arrived as inside the request data.
    pub body_bytes: Vec<u8>,
}

/// Everything about who may ask has been settled before a handler runs.
#[async_trait]
pub(crate) trait Handler: Send + Sync {
    async fn handle(&self, request: AdmittedRequest) -> Reply;
}

/// Where knocks go: an identity the user trusts asking from an instance the user has not
/// trusted yet, or introducing itself on `/knock` outright.
pub(crate) trait KnockSink: Send + Sync {
    fn knock(&self, knock: KnockEvent);
}

/// Told of every request the trust gate let through, before it is routed: `destination`
/// is the requester's own instance, proven on a live link, and `body` is the envelope's,
/// not yet read by any handler, with `body_bytes` the bytes it arrived as. Runs on the
/// request path, so it must not block.
pub(crate) trait AllowObserver: Send + Sync {
    fn allowed(
        &self,
        destination: &AddressHash,
        path_hash: PathHash,
        body: &Value,
        body_bytes: &[u8],
    );
}

pub(crate) struct KnockEvent {
    pub identity_hash: String,
    /// The knocking instance: the requester's destination, bound to its proven identity.
    pub destination_hash: String,
    /// Lower-hex, the origin name hash that with `identity_hash` derives
    /// `destination_hash`; kept so the derivation can be checked again later.
    pub name_hash: String,
    pub link_id: LinkId,
    pub path_hash: PathHash,
    /// The request body, carried only for `/knock`, where it is the knocker's introduction.
    /// It is attacker-controlled: a sink that renders it must length-cap it and strip
    /// control characters first.
    pub data: Option<Value>,
}

/// Notes each knock in the debug log and nothing more.
#[cfg(all(test, unix))]
pub(crate) struct LoggingKnockSink;

#[cfg(all(test, unix))]
impl KnockSink for LoggingKnockSink {
    fn knock(&self, knock: KnockEvent) {
        debug!(
            "Mesh knock from {} for destination {} on link {} via {}{}",
            short(&knock.identity_hash),
            short(&knock.destination_hash),
            knock.link_id.to_hex_string(),
            describe_path(knock.path_hash),
            if knock.data.is_some() {
                " with an introduction"
            } else {
                ""
            }
        );
    }
}

/// An answer to an allowed request that no handler could give. It travels as a msgpack
/// map, which no reading of the wire can confuse with a refusal code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DispatchError {
    UnknownPath { path_hash: String },
    NoProvider { path: String },
}

impl DispatchError {
    pub(crate) fn to_value(&self) -> Value {
        let (kind, key, detail) = match self {
            Self::UnknownPath { path_hash } => ("unknown_path", "path_hash", path_hash),
            Self::NoProvider { path } => ("no_provider", "path", path),
        };
        Value::Map(vec![
            (Value::from("error"), Value::from(kind)),
            (Value::from(key), Value::from(detail.as_str())),
        ])
    }

    /// Reads a dispatch error off the wire. The detail is peer-controlled and ends up in
    /// user-facing text, so only a path this node knows is accepted. The retired
    /// `unknown_path` answer is read only in its exact shape, the `error` and `path_hash`
    /// keys and nothing else with a lowercase 16-byte hex hash; anything else reads as
    /// no dispatch error at all.
    pub(crate) fn from_value(value: &Value) -> Option<Self> {
        let reader = MapReader::of(value, Dupes::FirstWins)?;
        let field = |name: &str| reader.str(name).and_then(Result::ok);
        match field("error")? {
            "unknown_path" => {
                let path_hash = field("path_hash")?;
                let exact_shape = reader.entries().len() == 2
                    && path_hash.len() == 2 * ADDRESS_HASH_SIZE
                    && path_hash
                        .bytes()
                        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
                exact_shape.then(|| Self::UnknownPath {
                    path_hash: path_hash.to_string(),
                })
            }
            "no_provider" => {
                let path = field("path")?;
                let known = KNOWN_PATHS.contains(&path);
                known.then(|| Self::NoProvider {
                    path: path.to_string(),
                })
            }
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReservedPath(pub String);

impl fmt::Display for ReservedPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "The mesh path {} is served by the dispatcher itself and cannot be registered",
            self.0
        )
    }
}

impl std::error::Error for ReservedPath {}

enum Route {
    Provided(Arc<dyn Handler>),
    /// A path this node knows but nothing serves yet.
    NoProvider(&'static str),
}

/// The trust gate in front of every handler. A path with no route is dropped before
/// anything else, whoever asks and whatever the envelope holds: it is a path the node does
/// not register, and the transport drops those before any stage runs.
///
/// Identity comes next: a peer the trust list does not name gets no reply and the envelope
/// is never read, and `handle` reads the identity's standing again so a peer untrusted or
/// blocked after `admit` let it through still gets no reply.
///
/// The protocol version follows, before the body is read: an envelope naming a version
/// this node does not speak is answered with the version refusal and nothing else is
/// judged, on every routed path alike, so a peer on another version learns that and only
/// that.
///
/// Destination is judged after that, and it is the requester's own: each request names
/// the instance asking, the destination judged is derived from that name and the identity
/// proven on the link, so a peer can only claim instances that are its own. A body that
/// names no instance is refused without a knock. A known identity asking from an instance
/// it is not trusted on is refused, and knocks when that is only because nobody trusted it
/// there yet; when the instance it names is one the list binds to another identity, the
/// store marks that record instead and no knock is filed. Both verdicts are the store's;
/// nothing here reads the trust file or ranks rules itself. Under
/// `mesh.collision_protection` an identity trusted for all destinations is refused the
/// same way when the peer table holds its instance under another such identity: no
/// record to mark, the human told once, verdict and owner line judged at one instant.
pub(crate) struct Dispatcher {
    trust: Arc<TrustStore>,
    knocks: Arc<dyn KnockSink>,
    /// Read for the length of a lookup only; a handler runs with the lock released.
    routes: RwLock<HashMap<PathHash, Route>>,
    observer: OnceLock<Arc<dyn AllowObserver>>,
}

impl Dispatcher {
    pub(crate) fn new(trust: Arc<TrustStore>, knocks: Arc<dyn KnockSink>) -> Self {
        let mut routes = HashMap::new();
        routes.insert(
            PathHash::of(KNOCK_PATH),
            Route::Provided(Arc::new(KnockHandler)),
        );
        for path in KNOWN_PATHS.into_iter().filter(|path| *path != KNOCK_PATH) {
            routes.insert(PathHash::of(path), Route::NoProvider(path));
        }
        Self {
            trust,
            knocks,
            routes: RwLock::new(routes),
            observer: OnceLock::new(),
        }
    }

    /// Sets the one observer every allowed request is shown to. `false`, and the first
    /// observer kept, when one was already set.
    pub(crate) fn set_observer(&self, observer: Arc<dyn AllowObserver>) -> bool {
        self.observer.set(observer).is_ok()
    }

    /// Serves `path` with `handler`, returning the handler it displaces, if any. A
    /// placeholder counts as nothing displaced. `/knock` is the dispatcher's own: registering
    /// it is refused and the routes are left as they were.
    pub(crate) fn register(
        &self,
        path: &str,
        handler: Arc<dyn Handler>,
    ) -> Result<Option<Arc<dyn Handler>>, ReservedPath> {
        let path_hash = PathHash::of(path);
        if path_hash == PathHash::of(KNOCK_PATH) {
            return Err(ReservedPath(path.to_string()));
        }
        let displaced = match self
            .routes
            .write()
            .insert(path_hash, Route::Provided(handler))
        {
            Some(Route::Provided(previous)) => Some(previous),
            Some(Route::NoProvider(_)) | None => None,
        };
        Ok(displaced)
    }

    /// Answers a verdict the store refused, its rule and the records the origin re-derives
    /// under another identity both read off `judgement`. A default-closed refusal knocks
    /// first, since nobody has trusted the instance yet. A blocked identity hears nothing,
    /// as it would have from `admit`: the block may have landed after `handle` read its
    /// standing, and the refusal taxonomy promises blocked peers silence either way. An
    /// identity naming an instance bound to another identity does not knock: the store's
    /// key-change error to the human replaces the knock, told once the refusal is logged. A
    /// denied requester over a colliding record is refused for the deny and still marks the
    /// record: the human is told in every case. An identity-changed refusal over no record
    /// is a presence collision, told the same way with nothing marked.
    pub(super) fn refusal(
        &self,
        judgement: OriginJudgement<'_>,
        knock: KnockEvent,
        log: &dyn Fn(&str, &str),
    ) -> Reply {
        debug_assert_eq!(
            judgement.origin.verdict.decision,
            Decision::Refuse,
            "only a refused judgement takes the refusal path"
        );
        let id8 = short(&knock.identity_hash).to_string();
        let rule = judgement.origin.verdict.rule;
        match rule {
            Rule::IdentityBlocked => {
                log(&id8, "dropped: blocked identity");
                Reply::Silent
            }
            Rule::DefaultClosed => {
                self.knocks.knock(knock);
                log(&id8, &format!("refused: {rule:?} (knocked)"));
                self.refuse()
            }
            Rule::IdentityChanged | Rule::DestinationDenied => {
                log(&id8, &format!("refused: {rule:?}"));
                judgement.mark(&knock.identity_hash, &knock.name_hash);
                self.refuse()
            }
            Rule::DestinationTrusted | Rule::IdentityTrusted => {
                log(&id8, &format!("refused: {rule:?}"));
                self.refuse()
            }
        }
    }

    /// The one place a refusal is built, so every refusal is the same bytes on the wire
    /// whichever rule produced it.
    fn refuse(&self) -> Reply {
        Reply::Code(RefusalCode::NoAccess)
    }

    /// `handle` with the instant the verdict and the owner line are judged at. One instant
    /// decides which peer table rows have expired for both, so a presence collision at
    /// the edge of `PEER_TTL` is never refused without its line or told without being
    /// refused.
    pub(super) async fn handle_at(&self, request: InboundRequest, now: SystemTime) -> Reply {
        let path = describe_path(request.path_hash);
        let (request_id, link_id) = (request.request_id, request.link_id);
        let log = |id8: &str, outcome: &str| {
            debug!(
                "Mesh request {request_id} for {path} from {id8} on link {}: {outcome}",
                link_id.to_hex_string()
            );
        };
        let route = self
            .routes
            .read()
            .get(&request.path_hash)
            .map(|route| match route {
                Route::Provided(handler) => Route::Provided(handler.clone()),
                Route::NoProvider(path) => Route::NoProvider(path),
            });
        let Some(route) = route else {
            let identity_hex = request
                .identity
                .map(|identity| identity.address_hash.to_hex_string());
            log(
                identity_hex.as_deref().map_or("anonymous", short),
                "dropped: no route",
            );
            return Reply::Silent;
        };
        let Some(identity) = request.identity else {
            log("anonymous", "dropped: unauthenticated");
            return Reply::Silent;
        };
        let identity_hex = identity.address_hash.to_hex_string();
        if let Some(outcome) = dropped_for(self.trust.identity_standing(&identity_hex)) {
            log(short(&identity_hex), outcome);
            return Reply::Silent;
        }
        let (envelope, body_bytes) =
            match Envelope::from_received(request.data, &request.data_bytes) {
                Ok(received) => received,
                Err(EnvelopeError::UnsupportedVersion { found }) => {
                    log(
                        short(&identity_hex),
                        &format!(
                            "refused: unsupported protocol version {}",
                            describe_version(found)
                        ),
                    );
                    return Reply::Value(VersionRefusal::current(found).to_value());
                }
                Err(EnvelopeError::Malformed) => {
                    log(short(&identity_hex), "refused: unverifiable origin");
                    return self.refuse();
                }
            };
        let judgement = self.trust.judge_origin(
            &identity.address_hash,
            &envelope.origin.0,
            now,
            Mark::OnKeyChange,
        );
        let destination_hash = judgement.origin.destination;
        let rule = judgement.origin.verdict.rule;
        match judgement.origin.verdict.decision {
            Decision::Refuse => {
                let data = (request.path_hash == PathHash::of(KNOCK_PATH)).then_some(envelope.body);
                self.refusal(
                    judgement,
                    KnockEvent {
                        identity_hash: identity_hex,
                        destination_hash: destination_hash.to_hex_string(),
                        name_hash: hex_lower(&envelope.origin.0),
                        link_id,
                        path_hash: request.path_hash,
                        data,
                    },
                    &log,
                )
            }
            Decision::Allow => {
                // Only an identity trusted for all destinations can be admitted over a
                // colliding record; the human hears of it as a warning, the record is
                // marked, and the request is served all the same. With no colliding record,
                // an identity allow under collision protection has already paid the memo
                // lookup and, on a miss, the peer-table scan; no other allow reads the
                // table. A served request pays nothing more here.
                judgement.mark(&identity_hex, &hex_lower(&envelope.origin.0));
                if let Some(observer) = self.observer.get() {
                    observer.allowed(
                        &destination_hash,
                        request.path_hash,
                        &envelope.body,
                        &body_bytes,
                    );
                }
                match route {
                    Route::NoProvider(path) => {
                        log(short(&identity_hex), &format!("no provider: {rule:?}"));
                        Reply::Value(
                            DispatchError::NoProvider {
                                path: path.to_string(),
                            }
                            .to_value(),
                        )
                    }
                    Route::Provided(handler) => {
                        let over = if judgement.origin.collisions.is_empty() {
                            ""
                        } else {
                            " (over a colliding record)"
                        };
                        log(short(&identity_hex), &format!("served: {rule:?}{over}"));
                        handler
                            .handle(AdmittedRequest {
                                link_id,
                                identity,
                                destination_hash,
                                #[cfg(test)]
                                request_id,
                                #[cfg(test)]
                                path_hash: request.path_hash,
                                body: envelope.body,
                                body_bytes,
                            })
                            .await
                    }
                }
            }
        }
    }
}

#[async_trait]
impl RequestHandler for Dispatcher {
    fn admit(&self, link_id: LinkId, identity: Option<&Identity>) -> Admission {
        let (id8, outcome) = match identity {
            None => ("anonymous".to_string(), "dropped: unauthenticated"),
            Some(identity) => {
                let identity_hex = identity.address_hash.to_hex_string();
                let Some(outcome) = dropped_for(self.trust.identity_standing(&identity_hex)) else {
                    return Admission::Admit;
                };
                (short(&identity_hex).to_string(), outcome)
            }
        };
        debug!(
            "Mesh request (envelope not yet read) from {id8} on link {}: {outcome}",
            link_id.to_hex_string()
        );
        Admission::Drop
    }

    async fn handle(&self, request: InboundRequest) -> Reply {
        self.handle_at(request, SystemTime::now()).await
    }
}

/// The whole outcome `admit` and `handle` log for a request dropped on its identity's
/// standing alone; `None` when the request goes on to be judged.
fn dropped_for(standing: IdentityStanding) -> Option<&'static str> {
    standing.drop_reason().map(|reason| match reason {
        DropReason::Unknown => "dropped: unknown identity",
        DropReason::Blocked => "dropped: blocked identity",
    })
}

pub(crate) fn describe_path(path_hash: PathHash) -> String {
    match path_name(path_hash) {
        Some(name) => name.to_string(),
        None => format!("hash {path_hash}"),
    }
}

/// `/knock` itself. Reaching here means the knocking instance is already trusted, so
/// there is nothing to knock for: the request is acknowledged with nil and never reaches
/// the knock sink, where a trusted peer looping on `/knock` would push out real knocks.
struct KnockHandler;

#[async_trait]
impl Handler for KnockHandler {
    async fn handle(&self, request: AdmittedRequest) -> Reply {
        let identity_hex = request.identity.address_hash.to_hex_string();
        let destination_hex = request.destination_hash.to_hex_string();
        debug!(
            "Mesh knock from {} on link {} is not a knock: already trusted from {}",
            short(&identity_hex),
            request.link_id.to_hex_string(),
            short(&destination_hex)
        );
        Reply::Value(Value::Nil)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::destination_address;
    use crate::mesh::request::frame::{NAME_HASH_LEN, OriginName};
    use crate::mesh::test_support::TrustList;
    use crate::testing::{debug_snapshot, install_log_collector};
    use rns_transport::identity::PrivateIdentity;
    use rns_transport::rand_core::OsRng;
    use std::sync::Mutex;

    #[test]
    fn unknown_path_is_read_only_in_its_exact_shape() {
        let hash = PathHash::of(STATUS_PATH).to_string();
        let exact = Value::Map(vec![
            (Value::from("error"), Value::from("unknown_path")),
            (Value::from("path_hash"), Value::from(hash.as_str())),
        ]);
        assert_eq!(
            DispatchError::from_value(&exact),
            Some(DispatchError::UnknownPath {
                path_hash: hash.clone()
            })
        );

        let extra_key = Value::Map(vec![
            (Value::from("error"), Value::from("unknown_path")),
            (Value::from("path_hash"), Value::from(hash.as_str())),
            (Value::from("path"), Value::from(STATUS_PATH)),
        ]);
        assert_eq!(DispatchError::from_value(&extra_key), None, "extra key");

        let duplicate_key = Value::Map(vec![
            (Value::from("error"), Value::from("unknown_path")),
            (Value::from("path_hash"), Value::from(hash.as_str())),
            (Value::from("path_hash"), Value::from(hash.as_str())),
        ]);
        assert_eq!(
            DispatchError::from_value(&duplicate_key),
            None,
            "repeated key"
        );

        let upper = hash.to_ascii_uppercase();
        assert_ne!(upper, hash, "the hash has a hex letter to upper-case");
        let uppercase = Value::Map(vec![
            (Value::from("error"), Value::from("unknown_path")),
            (Value::from("path_hash"), Value::from(upper.as_str())),
        ]);
        assert_eq!(DispatchError::from_value(&uppercase), None, "uppercase hex");
    }

    #[test]
    fn no_provider_with_an_unknown_path_is_not_a_dispatch_error() {
        let value = DispatchError::NoProvider {
            path: "\u{1b}]0;x\u{07}/status".to_string(),
        }
        .to_value();
        assert_eq!(DispatchError::from_value(&value), None);
    }

    #[test]
    fn unknown_path_with_a_malformed_hash_is_not_a_dispatch_error() {
        let value = DispatchError::UnknownPath {
            path_hash: "z".repeat(300),
        }
        .to_value();
        assert_eq!(DispatchError::from_value(&value), None);
    }

    #[test]
    fn unknown_path_counts_a_non_str_keyed_entry_against_its_exact_shape() {
        let hash = PathHash::of(STATUS_PATH).to_string();
        let value = Value::Map(vec![
            (Value::from("error"), Value::from("unknown_path")),
            (Value::from("path_hash"), Value::from(hash.as_str())),
            (Value::from(7), Value::from("extra")),
        ]);
        assert_eq!(DispatchError::from_value(&value), None);
    }

    #[test]
    fn a_first_error_key_that_is_not_text_is_not_read_past() {
        let value = Value::Map(vec![
            (Value::from("error"), Value::from(7)),
            (Value::from("error"), Value::from("no_provider")),
            (Value::from("path"), Value::from(STATUS_PATH)),
        ]);
        assert_eq!(DispatchError::from_value(&value), None);
    }

    #[test]
    fn a_nil_first_path_is_not_read_past() {
        let value = Value::Map(vec![
            (Value::from("error"), Value::from("no_provider")),
            (Value::from("path"), Value::Nil),
            (Value::from("path"), Value::from(STATUS_PATH)),
        ]);
        assert_eq!(DispatchError::from_value(&value), None);
    }

    #[test]
    fn a_repeated_error_key_is_read_as_its_first_occurrence() {
        let no_provider_first = Value::Map(vec![
            (Value::from("error"), Value::from("no_provider")),
            (Value::from("error"), Value::from("unknown_path")),
            (Value::from("path"), Value::from(STATUS_PATH)),
        ]);
        assert_eq!(
            DispatchError::from_value(&no_provider_first),
            Some(DispatchError::NoProvider {
                path: STATUS_PATH.to_string()
            })
        );

        let unknown_path_first = Value::Map(vec![
            (Value::from("error"), Value::from("unknown_path")),
            (Value::from("error"), Value::from("no_provider")),
            (Value::from("path"), Value::from(STATUS_PATH)),
        ]);
        assert_eq!(DispatchError::from_value(&unknown_path_first), None);
    }

    #[test]
    fn well_formed_dispatch_errors_round_trip() {
        for error in [
            DispatchError::NoProvider {
                path: STATUS_PATH.to_string(),
            },
            DispatchError::UnknownPath {
                path_hash: PathHash::of(STATUS_PATH).to_string(),
            },
        ] {
            assert_eq!(DispatchError::from_value(&error.to_value()), Some(error));
        }
    }

    /// `/list` and `/fetch` are paths this node knows by name alongside the first three:
    /// each is named in the log, and a `no_provider` refusal naming any of them decodes
    /// to the typed error the client maps to "that session does not share files", while a path
    /// outside the list is logged by hash and refused as a dispatch error.
    #[test]
    fn every_known_path_is_named_and_its_no_provider_refusal_round_trips() {
        assert_eq!(
            KNOWN_PATHS,
            [
                KNOCK_PATH,
                STATUS_PATH,
                MESSAGE_PATH,
                LIST_PATH,
                FETCH_PATH,
                ACCESS_PATH
            ]
        );
        for path in KNOWN_PATHS {
            assert_eq!(describe_path(PathHash::of(path)), path);
            let error = DispatchError::NoProvider {
                path: path.to_string(),
            };
            assert_eq!(
                DispatchError::from_value(&error.to_value()),
                Some(error),
                "{path}"
            );
        }
        let unknown = "/shares";
        assert_eq!(
            describe_path(PathHash::of(unknown)),
            format!("hash {}", PathHash::of(unknown))
        );
        let error = DispatchError::NoProvider {
            path: unknown.to_string(),
        };
        assert_eq!(DispatchError::from_value(&error.to_value()), None);
    }

    struct NoKnocks;

    impl KnockSink for NoKnocks {
        fn knock(&self, _: KnockEvent) {}
    }

    #[derive(Default)]
    struct Recorder(Mutex<Option<AdmittedRequest>>);

    #[async_trait]
    impl Handler for Recorder {
        async fn handle(&self, request: AdmittedRequest) -> Reply {
            *self.0.lock().unwrap() = Some(request);
            Reply::Value(Value::Nil)
        }
    }

    fn packed(value: &Value) -> Vec<u8> {
        let mut bytes = Vec::new();
        rmpv::encode::write_value(&mut bytes, value).unwrap();
        bytes
    }

    /// The handler is given the body's bytes as the peer sent them, so a body behind a
    /// wider header than a re-encoding would pick still arrives at its received size.
    #[tokio::test]
    async fn a_served_request_carries_the_body_bytes_as_received() {
        const ORIGIN: [u8; NAME_HASH_LEN] = [8; NAME_HASH_LEN];
        let identity = *PrivateIdentity::new_from_rand(OsRng).as_identity();
        let (store, _tmp) = TrustList::default()
            .identity(&identity.address_hash.to_hex_string(), true)
            .open("dispatch-body-bytes");
        let dispatcher = Dispatcher::new(store, Arc::new(NoKnocks));
        let recorder = Arc::new(Recorder::default());
        dispatcher.register(STATUS_PATH, recorder.clone()).unwrap();

        let bin32_body = [0xc6, 0, 0, 0, 3, 1, 2, 3];
        let mut data_bytes = packed(&Envelope::new(OriginName(ORIGIN), Value::Nil).into_value());
        assert_eq!(data_bytes.pop(), Some(0xc0), "the body is the last value");
        data_bytes.extend(bin32_body);
        let data = rmpv::decode::read_value(&mut &data_bytes[..]).unwrap();
        let reply = RequestHandler::handle(
            &dispatcher,
            InboundRequest {
                link_id: LinkId::new_from_rand(OsRng),
                identity: Some(identity),
                request_id: RequestId::from([8u8; 16]),
                path_hash: PathHash::of(STATUS_PATH),
                data,
                data_bytes,
            },
        )
        .await;

        assert!(matches!(reply, Reply::Value(Value::Nil)));
        let admitted = recorder.0.lock().unwrap().take().unwrap();
        assert_eq!(admitted.body, Value::Binary(vec![1, 2, 3]));
        assert_eq!(admitted.body_bytes, bin32_body);
    }

    /// A served request reaches its handler as it arrived: the request id and the path
    /// hash are the inbound request's own, the body is the envelope's and the identity is
    /// the one proven on the link.
    #[tokio::test]
    async fn a_served_request_reaches_its_handler_as_it_arrived() {
        const ORIGIN: [u8; NAME_HASH_LEN] = [7; NAME_HASH_LEN];
        let identity = *PrivateIdentity::new_from_rand(OsRng).as_identity();
        let identity_hex = identity.address_hash.to_hex_string();
        let destination = destination_address(&ORIGIN, &identity.address_hash);
        let (store, _tmp) = TrustList::default()
            .identity(&identity_hex, true)
            .open("dispatch-forwarding");
        let dispatcher = Dispatcher::new(store, Arc::new(NoKnocks));
        let recorder = Arc::new(Recorder::default());
        dispatcher.register(STATUS_PATH, recorder.clone()).unwrap();

        let link_id = LinkId::new_from_rand(OsRng);
        let request_id = RequestId::from([7u8; 16]);
        let body = Value::from("body");
        let data = Envelope::new(OriginName(ORIGIN), body.clone()).into_value();
        let reply = RequestHandler::handle(
            &dispatcher,
            InboundRequest {
                link_id,
                identity: Some(identity),
                request_id,
                path_hash: PathHash::of(STATUS_PATH),
                data_bytes: packed(&data),
                data,
            },
        )
        .await;

        assert!(matches!(reply, Reply::Value(Value::Nil)));
        let admitted = recorder.0.lock().unwrap().take().unwrap();
        assert_eq!(admitted.request_id, request_id);
        assert_eq!(admitted.path_hash, PathHash::of(STATUS_PATH));
        assert_eq!(admitted.body, body);
        assert_eq!(admitted.link_id, link_id);
        assert_eq!(admitted.identity.address_hash, identity.address_hash);
        assert_eq!(admitted.destination_hash, destination);
    }

    /// Every path the destination registers is seeded as a route, so a request for a path
    /// with no route is one the node does not register. It is served nothing and logged by
    /// hash before the peer is judged.
    #[tokio::test]
    async fn a_trusted_request_for_a_path_without_a_route_is_dropped_silently() {
        install_log_collector();
        const ORIGIN: [u8; NAME_HASH_LEN] = [9; NAME_HASH_LEN];
        let identity = *PrivateIdentity::new_from_rand(OsRng).as_identity();
        let identity_hex = identity.address_hash.to_hex_string();
        let (store, _tmp) = TrustList::default()
            .identity(&identity_hex, true)
            .open("dispatch-no-route");
        let dispatcher = Dispatcher::new(store, Arc::new(NoKnocks));

        let link_id = LinkId::new_from_rand(OsRng);
        let request_id = RequestId::from([9u8; 16]);
        let path_hash = PathHash::of("/shares");
        let data = Envelope::new(OriginName(ORIGIN), Value::Nil).into_value();
        let reply = RequestHandler::handle(
            &dispatcher,
            InboundRequest {
                link_id,
                identity: Some(identity),
                request_id,
                path_hash,
                data_bytes: packed(&data),
                data,
            },
        )
        .await;

        assert!(matches!(reply, Reply::Silent));
        let line = format!(
            "Mesh request {request_id} for hash {path_hash} from {} on link {}: dropped: no route",
            short(&identity_hex),
            link_id.to_hex_string()
        );
        assert!(
            debug_snapshot().contains(&line),
            "the no-route drop must be logged: {line:?}"
        );
    }

    #[derive(Default)]
    struct CountedKnocks(Mutex<usize>);

    impl KnockSink for CountedKnocks {
        fn knock(&self, _: KnockEvent) {
            *self.0.lock().unwrap() += 1;
        }
    }

    /// The envelope a fully trusted peer would send at a version this node does not speak.
    fn envelope_at_version(origin: [u8; NAME_HASH_LEN], version: u64) -> Value {
        Value::Map(vec![
            (Value::from("v"), Value::from(version)),
            (Value::from("name_hash"), Value::Binary(origin.to_vec())),
            (Value::from("body"), Value::Nil),
        ])
    }

    /// A path the node does not register is dropped before the envelope is read, so a
    /// trusted peer naming a version this node does not speak hears no version refusal on
    /// it, and nothing knocks.
    #[tokio::test]
    async fn a_wrong_version_on_an_unregistered_path_from_a_trusted_identity_is_silent() {
        const ORIGIN: [u8; NAME_HASH_LEN] = [12; NAME_HASH_LEN];
        let identity = *PrivateIdentity::new_from_rand(OsRng).as_identity();
        let (store, _tmp) = TrustList::default()
            .identity(&identity.address_hash.to_hex_string(), true)
            .open("dispatch-unregistered-version");
        let knocks = Arc::new(CountedKnocks::default());
        let dispatcher = Dispatcher::new(store, knocks.clone());

        let data = envelope_at_version(ORIGIN, 2);
        let reply = RequestHandler::handle(
            &dispatcher,
            InboundRequest {
                link_id: LinkId::new_from_rand(OsRng),
                identity: Some(identity),
                request_id: RequestId::from([12u8; 16]),
                path_hash: PathHash::of("/shares"),
                data_bytes: packed(&data),
                data,
            },
        )
        .await;

        assert!(matches!(reply, Reply::Silent));
        assert_eq!(*knocks.0.lock().unwrap(), 0, "silence files no knock");
    }

    /// An unregistered path is silent whatever the requester's standing and whatever its
    /// envelope holds: no refusal of any kind, no knock, no handler and no observer.
    #[tokio::test]
    async fn an_unregistered_path_is_silent_for_every_standing_and_envelope() {
        const ORIGIN: [u8; NAME_HASH_LEN] = [13; NAME_HASH_LEN];
        let trusted = *PrivateIdentity::new_from_rand(OsRng).as_identity();
        let known = *PrivateIdentity::new_from_rand(OsRng).as_identity();
        let denied = *PrivateIdentity::new_from_rand(OsRng).as_identity();
        let blocked = *PrivateIdentity::new_from_rand(OsRng).as_identity();
        let stranger = *PrivateIdentity::new_from_rand(OsRng).as_identity();
        let denied_destination = destination_address(&ORIGIN, &denied.address_hash);
        let (store, _tmp) = TrustList::default()
            .identity(&trusted.address_hash.to_hex_string(), true)
            .identity(&known.address_hash.to_hex_string(), false)
            .identity(&denied.address_hash.to_hex_string(), true)
            .deny(&denied_destination.to_hex_string())
            .block(&blocked.address_hash.to_hex_string())
            .open("dispatch-unregistered-matrix");
        let knocks = Arc::new(CountedKnocks::default());
        let dispatcher = Dispatcher::new(store, knocks.clone());
        let seen = Arc::new(SeenAllowed::default());
        assert!(dispatcher.set_observer(seen.clone()));
        let recorder = Arc::new(Recorder::default());
        dispatcher.register(STATUS_PATH, recorder.clone()).unwrap();

        let standings = [
            ("trusted", Some(trusted)),
            ("known", Some(known)),
            ("denied", Some(denied)),
            ("blocked", Some(blocked)),
            ("stranger", Some(stranger)),
            ("anonymous", None),
        ];
        let envelopes = [
            (
                "valid",
                Envelope::new(OriginName(ORIGIN), Value::Nil).into_value(),
            ),
            ("wrong version", envelope_at_version(ORIGIN, 2)),
            ("malformed", Value::from("not a map")),
        ];
        for (standing, identity) in standings {
            for (envelope, data) in &envelopes {
                let reply = RequestHandler::handle(
                    &dispatcher,
                    InboundRequest {
                        link_id: LinkId::new_from_rand(OsRng),
                        identity,
                        request_id: RequestId::from([13u8; 16]),
                        path_hash: PathHash::of("/shares"),
                        data_bytes: packed(data),
                        data: data.clone(),
                    },
                )
                .await;
                assert!(
                    matches!(reply, Reply::Silent),
                    "{standing} requester, {envelope} envelope"
                );
            }
        }
        assert_eq!(*knocks.0.lock().unwrap(), 0, "silence files no knock");
        assert!(
            seen.0.lock().unwrap().is_empty(),
            "nothing is shown to the observer"
        );
        assert!(recorder.0.lock().unwrap().is_none());
    }

    #[derive(Default)]
    struct SeenAllowed(Mutex<Vec<(AddressHash, PathHash, Value)>>);

    impl AllowObserver for SeenAllowed {
        fn allowed(
            &self,
            destination: &AddressHash,
            path_hash: PathHash,
            body: &Value,
            _body_bytes: &[u8],
        ) {
            self.0
                .lock()
                .unwrap()
                .push((*destination, path_hash, body.clone()));
        }
    }

    /// The observer sees each request the trust gate lets through, before its handler and
    /// whether or not a provider serves the path, with the requester's own instance and the
    /// envelope's body. A refused, unauthenticated or unknown requester is never shown to
    /// it. Only one observer can be set.
    #[tokio::test]
    async fn the_observer_sees_only_the_requests_the_trust_gate_allowed() {
        const ORIGIN: [u8; NAME_HASH_LEN] = [11; NAME_HASH_LEN];
        let trusted = *PrivateIdentity::new_from_rand(OsRng).as_identity();
        let known = *PrivateIdentity::new_from_rand(OsRng).as_identity();
        let stranger = *PrivateIdentity::new_from_rand(OsRng).as_identity();
        let (store, _tmp) = TrustList::default()
            .identity(&trusted.address_hash.to_hex_string(), true)
            .identity(&known.address_hash.to_hex_string(), false)
            .open("dispatch-observer");
        let dispatcher = Dispatcher::new(store, Arc::new(NoKnocks));
        let seen = Arc::new(SeenAllowed::default());
        assert!(dispatcher.set_observer(seen.clone()));
        assert!(
            !dispatcher.set_observer(Arc::new(SeenAllowed::default())),
            "the first observer is kept"
        );
        let recorder = Arc::new(Recorder::default());
        dispatcher.register(STATUS_PATH, recorder.clone()).unwrap();
        let ask = |identity: Option<Identity>, path: &str, body: Value| {
            let data = Envelope::new(OriginName(ORIGIN), body).into_value();
            InboundRequest {
                link_id: LinkId::new_from_rand(OsRng),
                identity,
                request_id: RequestId::from([11u8; 16]),
                path_hash: PathHash::of(path),
                data_bytes: packed(&data),
                data,
            }
        };

        for refused in [
            ask(Some(known), STATUS_PATH, Value::from("known")),
            ask(Some(stranger), STATUS_PATH, Value::from("stranger")),
            ask(None, STATUS_PATH, Value::from("anonymous")),
        ] {
            let reply = RequestHandler::handle(&dispatcher, refused).await;
            assert!(!matches!(reply, Reply::Value(Value::Nil)));
        }
        assert!(seen.0.lock().unwrap().is_empty(), "nothing refused is seen");
        assert!(recorder.0.lock().unwrap().is_none());

        let served = RequestHandler::handle(
            &dispatcher,
            ask(Some(trusted), STATUS_PATH, Value::from("served")),
        )
        .await;
        let unserved = RequestHandler::handle(
            &dispatcher,
            ask(Some(trusted), LIST_PATH, Value::from("no provider")),
        )
        .await;

        assert!(matches!(served, Reply::Value(Value::Nil)));
        assert!(matches!(unserved, Reply::Value(_)));
        let destination = destination_address(&ORIGIN, &trusted.address_hash);
        assert_eq!(
            *seen.0.lock().unwrap(),
            [
                (
                    destination,
                    PathHash::of(STATUS_PATH),
                    Value::from("served")
                ),
                (
                    destination,
                    PathHash::of(LIST_PATH),
                    Value::from("no provider")
                ),
            ]
        );
    }
}
